// Package pangea builds Terraform JSON for the pangea-operator go dialect.
//
// A template is a main package that declares blocks and passes them to Emit,
// which writes one canonical Terraform JSON document to stdout: object keys
// sorted, no HTML escaping, a trailing newline. The same blocks always
// produce the same bytes.
package pangea

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"strings"
)

// Attrs is a block body: attribute and nested block names to values.
type Attrs map[string]any

// Block is one top-level Terraform block.
type Block interface {
	Place(d *Document) error
}

// Document is the Terraform JSON document blocks place themselves into.
type Document struct {
	root map[string]any
}

func (d *Document) section(kind string) map[string]any {
	s, ok := d.root[kind].(map[string]any)
	if !ok {
		s = map[string]any{}
		d.root[kind] = s
	}
	return s
}

func (d *Document) labelled(kind string, labels ...string) (map[string]any, string, error) {
	at := d.section(kind)
	for _, l := range labels[:len(labels)-1] {
		next, ok := at[l].(map[string]any)
		if !ok {
			next = map[string]any{}
			at[l] = next
		}
		at = next
	}
	last := labels[len(labels)-1]
	if _, dup := at[last]; dup {
		return nil, "", fmt.Errorf("pangea: %s %s is declared twice", kind, strings.Join(labels, "."))
	}
	return at, last, nil
}

func body(a Attrs) map[string]any {
	out := make(map[string]any, len(a))
	for k, v := range a {
		if l, ok := lower(v); ok {
			out[k] = l
		}
	}
	return out
}

// ResourceBlock is a `resource "<type>" "<name>"` block.
type ResourceBlock struct {
	Type  string
	Name  string
	Attrs Attrs
}

// Resource declares a managed resource.
func Resource(typ, name string, attrs Attrs) *ResourceBlock {
	return &ResourceBlock{Type: typ, Name: name, Attrs: attrs}
}

// Address is the resource's address, `<type>.<name>`.
func (r *ResourceBlock) Address() string { return r.Type + "." + r.Name }

// Ref interpolates one of the resource's attributes, `${<type>.<name>.<attr>}`.
func (r *ResourceBlock) Ref(attr string) string { return "${" + r.Address() + "." + attr + "}" }

func (r *ResourceBlock) Place(d *Document) error {
	at, last, err := d.labelled("resource", r.Type, r.Name)
	if err != nil {
		return err
	}
	at[last] = body(r.Attrs)
	return nil
}

// DataBlock is a `data "<type>" "<name>"` block.
type DataBlock struct {
	Type  string
	Name  string
	Attrs Attrs
}

// Data declares a data source.
func Data(typ, name string, attrs Attrs) *DataBlock {
	return &DataBlock{Type: typ, Name: name, Attrs: attrs}
}

// Address is the data source's address, `data.<type>.<name>`.
func (b *DataBlock) Address() string { return "data." + b.Type + "." + b.Name }

// Ref interpolates one of the data source's attributes.
func (b *DataBlock) Ref(attr string) string { return "${" + b.Address() + "." + attr + "}" }

func (b *DataBlock) Place(d *Document) error {
	at, last, err := d.labelled("data", b.Type, b.Name)
	if err != nil {
		return err
	}
	at[last] = body(b.Attrs)
	return nil
}

// ProviderBlock is a `provider "<name>"` block; a non-empty Alias makes it an aliased configuration.
type ProviderBlock struct {
	Name  string
	Alias string
	Attrs Attrs
}

// Provider declares a provider configuration.
func Provider(name string, attrs Attrs) *ProviderBlock {
	return &ProviderBlock{Name: name, Attrs: attrs}
}

// WithAlias returns the provider configuration under an alias.
func (p *ProviderBlock) WithAlias(alias string) *ProviderBlock {
	return &ProviderBlock{Name: p.Name, Alias: alias, Attrs: p.Attrs}
}

func (p *ProviderBlock) Place(d *Document) error {
	b := body(p.Attrs)
	if p.Alias != "" {
		b["alias"] = p.Alias
	}
	s := d.section("provider")
	switch prev := s[p.Name].(type) {
	case nil:
		s[p.Name] = b
	case []any:
		s[p.Name] = append(prev, b)
	default:
		s[p.Name] = []any{prev, b}
	}
	return nil
}

// VariableBlock is a `variable "<name>"` block.
type VariableBlock struct {
	Name        string
	TypeExpr    string
	DefaultVal  any
	HasDefault  bool
	Desc        string
	IsSensitive bool
}

// Variable declares an input variable.
func Variable(name string) *VariableBlock { return &VariableBlock{Name: name} }

// Type sets the type constraint, written as Terraform writes it (`string`, `list(string)`).
func (v *VariableBlock) Type(expr string) *VariableBlock { v.TypeExpr = expr; return v }

// Default sets the default value.
func (v *VariableBlock) Default(value any) *VariableBlock {
	v.DefaultVal, v.HasDefault = value, true
	return v
}

// Description sets the description.
func (v *VariableBlock) Description(text string) *VariableBlock { v.Desc = text; return v }

// Sensitive marks the variable sensitive.
func (v *VariableBlock) Sensitive() *VariableBlock { v.IsSensitive = true; return v }

// Ref interpolates the variable, `${var.<name>}`.
func (v *VariableBlock) Ref() string { return "${var." + v.Name + "}" }

func (v *VariableBlock) Place(d *Document) error {
	at, last, err := d.labelled("variable", v.Name)
	if err != nil {
		return err
	}
	b := map[string]any{}
	if v.TypeExpr != "" {
		b["type"] = v.TypeExpr
	}
	if v.HasDefault {
		b["default"], _ = lower(v.DefaultVal)
	}
	if v.Desc != "" {
		b["description"] = v.Desc
	}
	if v.IsSensitive {
		b["sensitive"] = true
	}
	at[last] = b
	return nil
}

// OutputBlock is an `output "<name>"` block.
type OutputBlock struct {
	Name        string
	Value       any
	Desc        string
	IsSensitive bool
}

// Output declares an output value.
func Output(name string, value any) *OutputBlock { return &OutputBlock{Name: name, Value: value} }

// Description sets the description.
func (o *OutputBlock) Description(text string) *OutputBlock { o.Desc = text; return o }

// Sensitive marks the output sensitive.
func (o *OutputBlock) Sensitive() *OutputBlock { o.IsSensitive = true; return o }

func (o *OutputBlock) Place(d *Document) error {
	at, last, err := d.labelled("output", o.Name)
	if err != nil {
		return err
	}
	value, _ := lower(o.Value)
	b := map[string]any{"value": value}
	if o.Desc != "" {
		b["description"] = o.Desc
	}
	if o.IsSensitive {
		b["sensitive"] = true
	}
	at[last] = b
	return nil
}

// RequiredProviderBlock is one `terraform.required_providers` entry.
type RequiredProviderBlock struct {
	Name    string
	Source  string
	Version string
}

// RequiredProvider pins a provider's source and version constraint.
func RequiredProvider(name, source, version string) *RequiredProviderBlock {
	return &RequiredProviderBlock{Name: name, Source: source, Version: version}
}

func (r *RequiredProviderBlock) Place(d *Document) error {
	tf := d.section("terraform")
	rp, ok := tf["required_providers"].(map[string]any)
	if !ok {
		rp = map[string]any{}
		tf["required_providers"] = rp
	}
	if _, dup := rp[r.Name]; dup {
		return fmt.Errorf("pangea: required provider %s is declared twice", r.Name)
	}
	entry := map[string]any{"source": r.Source}
	if r.Version != "" {
		entry["version"] = r.Version
	}
	rp[r.Name] = entry
	return nil
}

// Render returns the canonical Terraform JSON for the blocks.
func Render(blocks ...Block) ([]byte, error) {
	d := &Document{root: map[string]any{}}
	for _, b := range blocks {
		if err := b.Place(d); err != nil {
			return nil, err
		}
	}
	return Canonical(d.root)
}

// Canonical encodes a value as Terraform JSON: object keys sorted, no HTML escaping, one trailing newline.
func Canonical(v any) ([]byte, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(v); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

// Write renders the blocks to w.
func Write(w io.Writer, blocks ...Block) error {
	out, err := Render(blocks...)
	if err != nil {
		return err
	}
	_, err = w.Write(out)
	return err
}

// Emit renders the blocks to stdout and exits 1 with the reason on stderr when they do not render.
func Emit(blocks ...Block) {
	if err := Write(os.Stdout, blocks...); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
