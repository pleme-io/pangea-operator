package main

import (
	"encoding/json"
	"fmt"
	"go/format"
	"path"
	"sort"
	"strings"
)

const pangeaImport = "github.com/pleme-io/pangea-operator/go/pangea"

func sortedKeys[V any](m map[string]V) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

type goType struct {
	expr string
	ref  string
}

func valueType(raw json.RawMessage) goType {
	var prim string
	if json.Unmarshal(raw, &prim) == nil {
		switch prim {
		case "string":
			return goType{"pangea.String", "pangea.RefString"}
		case "number":
			return goType{"pangea.Number", "pangea.RefNumber"}
		case "bool":
			return goType{"pangea.Bool", "pangea.RefBool"}
		}
		return goType{"pangea.Any", "pangea.RefAny"}
	}
	var pair []json.RawMessage
	if json.Unmarshal(raw, &pair) != nil || len(pair) != 2 {
		return goType{"pangea.Any", "pangea.RefAny"}
	}
	var kind string
	_ = json.Unmarshal(pair[0], &kind)
	switch kind {
	case "list", "set":
		el := valueType(pair[1])
		return goType{"pangea.List[" + el.expr + "]", "pangea.RefList[" + el.expr + "]"}
	case "map":
		el := valueType(pair[1])
		return goType{"pangea.Map[" + el.expr + "]", "pangea.RefMap[" + el.expr + "]"}
	}
	return goType{"pangea.Any", "pangea.RefAny"}
}

func attrType(a attribute) goType {
	if a.NestedType != nil {
		return goType{"pangea.Any", "pangea.RefAny"}
	}
	return valueType(a.Type)
}

type file struct {
	pkg   *scope
	body  strings.Builder
	usesF bool
}

func (f *file) p(format string, args ...any) {
	fmt.Fprintf(&f.body, format, args...)
	f.body.WriteByte('\n')
}

func (f *file) structFor(name, prefix, what string, attrs map[string]attribute, blocks map[string]blockType, dropID bool) {
	fields := newScope("TerraformBody")
	type line struct{ field, decl, lower string }
	var lines []line
	var nested []func()
	for _, an := range sortedKeys(attrs) {
		a := attrs[an]
		if !a.settable() || (dropID && an == "id") {
			continue
		}
		fn := fields.claim(camel(an))
		if nt := a.NestedType; nt != nil {
			childAttrs := nt.Attributes
			child, alias := f.pkg.shape(prefix+camel(an), block{Attributes: childAttrs})
			cpath := what + "." + an
			nested = append(nested, func() { f.nestedType(child, alias, cpath, childAttrs, nil) })
			switch nt.NestingMode {
			case "single":
				lines = append(lines, line{fn, "*" + child, fmt.Sprintf("pangea.Single(b, %q, x.%s, %t)", an, fn, a.Required)})
			case "map":
				lines = append(lines, line{fn, "map[string]" + child, fmt.Sprintf("pangea.Keyed(b, %q, x.%s, %t)", an, fn, a.Required)})
			default:
				lines = append(lines, line{fn, "[]" + child, fmt.Sprintf("pangea.Objects(b, %q, x.%s, %t)", an, fn, a.Required)})
			}
			continue
		}
		lines = append(lines, line{fn, attrType(a).expr, fmt.Sprintf("b.Attr(%q, x.%s, %t)", an, fn, a.Required)})
	}
	for _, bn := range sortedKeys(blocks) {
		bt := blocks[bn]
		fn := fields.claim(camel(bn))
		inner := bt.Block
		child, alias := f.pkg.shape(prefix+camel(bn), inner)
		cpath := what + "." + bn
		nested = append(nested, func() { f.nestedType(child, alias, cpath, inner.Attributes, inner.BlockTypes) })
		switch bt.NestingMode {
		case "single", "group":
			lines = append(lines, line{fn, "*" + child, fmt.Sprintf("pangea.Single(b, %q, x.%s, %t)", bn, fn, bt.MinItems > 0)})
		case "map":
			lines = append(lines, line{fn, "map[string]" + child, fmt.Sprintf("pangea.Keyed(b, %q, x.%s, %t)", bn, fn, bt.MinItems > 0)})
		default:
			lines = append(lines, line{fn, "[]" + child, fmt.Sprintf("pangea.Blocks(b, %q, x.%s, %d)", bn, fn, bt.MinItems)})
		}
	}
	f.p("// %s is the body of %s.", name, what)
	f.p("type %s struct {", name)
	for _, l := range lines {
		f.p("\t%s %s", l.field, l.decl)
	}
	f.p("}")
	f.p("")
	f.p("// TerraformBody lowers %s to Terraform JSON.", name)
	f.p("func (x *%s) TerraformBody() (pangea.Attrs, error) {", name)
	f.p("\tb := pangea.NewBody()")
	for _, l := range lines {
		f.p("\t%s", l.lower)
	}
	f.p("\treturn b.Done()")
	f.p("}")
	f.p("")
	for _, n := range nested {
		n()
	}
}

func (f *file) nestedType(name, alias, what string, attrs map[string]attribute, blocks map[string]blockType) {
	if alias != "" {
		f.p("// %s is the body of %s, the same shape as %s.", name, what, alias)
		f.p("type %s = %s", name, alias)
		f.p("")
		return
	}
	f.structFor(name, name, what, attrs, blocks, false)
}

type topNames struct {
	typ, args, ctor string
}

func (f *file) accessors(recv, typ string, attrs map[string]attribute) {
	methods := newScope("Address", "Place", "Args", "Meta")
	for _, an := range sortedKeys(attrs) {
		t := attrType(attrs[an])
		m := methods.claimWith(camel(an), "Attr")
		f.p("// %s is the %s attribute.", m, an)
		f.p("func (r *%s) %s() %s { return %s(r.Address() + %q) }", typ, m, t.expr, t.ref, "."+an)
		f.p("")
	}
	_ = recv
}

func (f *file) resource(kind, tfType string, s schema, n topNames) {
	f.usesF = true
	label := "resource"
	addr := fmt.Sprintf("%q + r.name", tfType+".")
	ctor := "pangea.Resource"
	if kind == "data" {
		label = "data source"
		addr = fmt.Sprintf("%q + r.name", "data."+tfType+".")
		ctor = "pangea.Data"
	}
	f.p("// %s is the %s %s.", n.typ, tfType, label)
	f.p("type %s struct {", n.typ)
	f.p("\tArgs %s", n.args)
	f.p("\tMeta pangea.Meta")
	f.p("\tname string")
	f.p("}")
	f.p("")
	f.p("// %s declares %s.<name>.", n.ctor, tfType)
	f.p("func %s(name string, args %s) *%s { return &%s{Args: args, name: name} }", n.ctor, n.args, n.typ, n.typ)
	f.p("")
	f.p("// Address is the %s's Terraform address.", label)
	f.p("func (r *%s) Address() string { return %s }", n.typ, addr)
	f.p("")
	f.p("// Place implements pangea.Block.")
	f.p("func (r *%s) Place(d *pangea.Document) error {", n.typ)
	f.p("\ta, err := r.Args.TerraformBody()")
	f.p("\tif err != nil {")
	f.p("\t\treturn fmt.Errorf(\"%%s: %%w\", r.Address(), err)")
	f.p("\t}")
	f.p("\treturn %s(%q, r.name, r.Meta.Apply(a)).Place(d)", ctor, tfType)
	f.p("}")
	f.p("")
	f.accessors("r", n.typ, s.Block.Attributes)
	f.structFor(n.args, n.typ, tfType, s.Block.Attributes, s.Block.BlockTypes, kind == "resource")
}

func (f *file) source(pkg, header string) ([]byte, error) {
	var out strings.Builder
	out.WriteString(header)
	out.WriteString("\n\npackage " + pkg + "\n\nimport (\n")
	if f.usesF {
		out.WriteString("\t\"fmt\"\n\n")
	}
	out.WriteString("\t\"" + pangeaImport + "\"\n)\n\n")
	out.WriteString(f.body.String())
	src, err := format.Source([]byte(out.String()))
	if err != nil {
		return nil, fmt.Errorf("gofmt %s: %w", pkg, err)
	}
	return src, nil
}

type entry struct {
	kind   string
	tfType string
	schema schema
	file   string
	names  topNames
}

func split(prefix, tfType string) (string, string) {
	rest := strings.TrimPrefix(tfType, prefix)
	tok, tail, found := strings.Cut(rest, "_")
	if !found || tail == "" {
		return tok, tok
	}
	return tok, tail
}

func included(pc providerConfig, tfType string) bool {
	if len(pc.Include) == 0 {
		return true
	}
	for _, pat := range pc.Include {
		if ok, _ := path.Match(pat, tfType); ok {
			return true
		}
	}
	return false
}

func generate(pc providerConfig, ps providerSchema, version, generator string) (map[string][]byte, error) {
	header := fmt.Sprintf("// Code generated by %s from %s %s. DO NOT EDIT.", generator, pc.Source, version)
	prefix := pc.Name + "_"
	byPkg := map[string][]*entry{}
	add := func(kind string, schemas map[string]schema) {
		for _, t := range sortedKeys(schemas) {
			if !included(pc, t) {
				continue
			}
			tok, tail := split(prefix, t)
			pkg := packageName(tok)
			fileStem := strings.ToLower(strings.ReplaceAll(tail, "-", "_"))
			if kind == "data" {
				fileStem = "data_" + fileStem
			}
			byPkg[pkg] = append(byPkg[pkg], &entry{kind: kind, tfType: t, schema: schemas[t], file: fileStem + "_gen.go"})
		}
	}
	add("resource", ps.ResourceSchemas)
	add("data", ps.DataSourceSchemas)

	files := map[string][]byte{}
	for _, pkg := range sortedKeys(byPkg) {
		entries := byPkg[pkg]
		sc := newScope()
		for _, e := range entries {
			_, tail := split(prefix, e.tfType)
			base := camel(tail)
			if e.kind == "data" {
				base = "Data" + base
			}
			e.names.typ = sc.claim(base)
		}
		for _, e := range entries {
			e.names.args = sc.claim(e.names.typ + "Args")
			e.names.ctor = sc.claim("New" + e.names.typ)
		}
		seen := map[string]bool{}
		for _, e := range entries {
			name := e.file
			for seen[name] {
				name = strings.TrimSuffix(name, "_gen.go") + "_x_gen.go"
			}
			seen[name] = true
			f := &file{pkg: sc}
			f.resource(e.kind, e.tfType, e.schema, e.names)
			src, err := f.source(pkg, header)
			if err != nil {
				return nil, fmt.Errorf("%s: %w", e.tfType, err)
			}
			files[path.Join(pc.Name, pkg, name)] = src
		}
		doc := fmt.Sprintf("%s\n\n// Package %s holds typed constructors for the %s %s types of %s.\npackage %s\n", header, pkg, pc.Name, pkg, pc.Source, pkg)
		files[path.Join(pc.Name, pkg, "doc_gen.go")] = []byte(doc)
	}

	root := newScope("Source", "SchemaVersion", "RequiredProvider", "Provider", "NewProvider")
	f := &file{pkg: root}
	f.usesF = true
	f.p("// Source is the provider's registry source.")
	f.p("const Source = %q", pc.Source)
	f.p("")
	f.p("// SchemaVersion is the provider version these constructors were generated from.")
	f.p("const SchemaVersion = %q", version)
	f.p("")
	f.p("// RequiredProvider pins %s under the local name %s.", pc.Source, pc.Name)
	f.p("func RequiredProvider(version string) *pangea.RequiredProviderBlock {")
	f.p("\treturn pangea.RequiredProvider(%q, Source, version)", pc.Name)
	f.p("}")
	f.p("")
	f.p("// Provider is a %s provider configuration.", pc.Name)
	f.p("type Provider struct {")
	f.p("\tArgs  ProviderArgs")
	f.p("\tAlias string")
	f.p("}")
	f.p("")
	f.p("// NewProvider declares the default %s provider configuration.", pc.Name)
	f.p("func NewProvider(args ProviderArgs) *Provider { return &Provider{Args: args} }")
	f.p("")
	f.p("// WithAlias returns the configuration under an alias.")
	f.p("func (p *Provider) WithAlias(alias string) *Provider { c := *p; c.Alias = alias; return &c }")
	f.p("")
	f.p("// Ref is the configuration's reference for a meta-argument, `%s` or `%s.<alias>`.", pc.Name, pc.Name)
	f.p("func (p *Provider) Ref() string {")
	f.p("\tif p.Alias == \"\" {")
	f.p("\t\treturn %q", pc.Name)
	f.p("\t}")
	f.p("\treturn %q + p.Alias", pc.Name+".")
	f.p("}")
	f.p("")
	f.p("// Place implements pangea.Block.")
	f.p("func (p *Provider) Place(d *pangea.Document) error {")
	f.p("\ta, err := p.Args.TerraformBody()")
	f.p("\tif err != nil {")
	f.p("\t\treturn fmt.Errorf(\"provider %s: %%w\", err)", pc.Name)
	f.p("\t}")
	f.p("\tb := pangea.Provider(%q, a)", pc.Name)
	f.p("\tif p.Alias != \"\" {")
	f.p("\t\tb = b.WithAlias(p.Alias)")
	f.p("\t}")
	f.p("\treturn b.Place(d)")
	f.p("}")
	f.p("")
	root.claim("ProviderArgs")
	f.structFor("ProviderArgs", "Provider", "provider "+pc.Name, ps.Provider.Block.Attributes, ps.Provider.Block.BlockTypes, false)
	src, err := f.source(pc.Name, header)
	if err != nil {
		return nil, err
	}
	files[path.Join(pc.Name, "provider_gen.go")] = src
	return files, nil
}
