package pangea

import (
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// Value is a typed Terraform value: a literal, an expression, or unset.
type Value interface {
	Terraform() (any, bool)
}

func escapeTemplate(s string) string {
	s = strings.ReplaceAll(s, "${", "$${")
	return strings.ReplaceAll(s, "%{", "%%{")
}

func interpolation(expr string) string { return "${" + expr + "}" }

// String is a Terraform string; the zero value is unset.
type String struct {
	set      bool
	text     string
	template bool
}

// Str is a literal string; `${` and `%{` in it are escaped.
func Str(s string) String { return String{set: true, text: s} }

// Template is a string written as a Terraform template, interpolations kept.
func Template(t string) String { return String{set: true, text: t, template: true} }

// RefString is the string at a Terraform expression, `${expr}`.
func RefString(expr string) String { return Template(interpolation(expr)) }

// Concat joins Strings and Go strings into one template; Go strings are literals.
func Concat(parts ...any) String {
	var b strings.Builder
	for _, p := range parts {
		switch v := p.(type) {
		case String:
			b.WriteString(v.templateText())
		case string:
			b.WriteString(escapeTemplate(v))
		default:
			panic(fmt.Sprintf("pangea.Concat: %T is not a String or string", p))
		}
	}
	return Template(b.String())
}

func (s String) templateText() string {
	if s.template {
		return s.text
	}
	return escapeTemplate(s.text)
}

// IsSet reports whether the string carries a value.
func (s String) IsSet() bool { return s.set }

// Terraform implements Value.
func (s String) Terraform() (any, bool) {
	if !s.set {
		return nil, false
	}
	return s.templateText(), true
}

// Number is a Terraform number; the zero value is unset.
type Number struct {
	set  bool
	text string
	expr bool
}

// Int is a literal integer.
func Int(n int64) Number { return Number{set: true, text: strconv.FormatInt(n, 10)} }

// Float is a literal number.
func Float(f float64) Number { return Number{set: true, text: strconv.FormatFloat(f, 'g', -1, 64)} }

// RefNumber is the number at a Terraform expression.
func RefNumber(expr string) Number { return Number{set: true, text: interpolation(expr), expr: true} }

// Terraform implements Value.
func (n Number) Terraform() (any, bool) {
	if !n.set {
		return nil, false
	}
	if n.expr {
		return n.text, true
	}
	return json.Number(n.text), true
}

// Bool is a Terraform bool; the zero value is unset.
type Bool struct {
	set  bool
	val  bool
	expr string
}

// B is a literal bool.
func B(b bool) Bool { return Bool{set: true, val: b} }

// RefBool is the bool at a Terraform expression.
func RefBool(expr string) Bool { return Bool{set: true, expr: interpolation(expr)} }

// Terraform implements Value.
func (b Bool) Terraform() (any, bool) {
	if !b.set {
		return nil, false
	}
	if b.expr != "" {
		return b.expr, true
	}
	return b.val, true
}

// Any is a value of any Terraform type, for object, tuple and dynamic types.
type Any struct {
	set bool
	val any
}

// AnyOf wraps a Go value; Values nested in it lower as themselves.
func AnyOf(v any) Any { return Any{set: true, val: v} }

// RefAny is the value at a Terraform expression.
func RefAny(expr string) Any { return Any{set: true, val: interpolation(expr)} }

// Terraform implements Value.
func (a Any) Terraform() (any, bool) {
	if !a.set {
		return nil, false
	}
	return lower(a.val)
}

// List is a Terraform list or set of T; the zero value is unset.
type List[T Value] struct {
	set   bool
	items []T
	expr  string
}

// Set is a Terraform set; it lowers exactly as a list.
type Set[T Value] = List[T]

// ListOf is a literal list; an empty call is an explicit empty list.
func ListOf[T Value](items ...T) List[T] { return List[T]{set: true, items: items} }

// Strings is a literal list of literal strings.
func Strings(items ...string) List[String] {
	out := make([]String, len(items))
	for i, s := range items {
		out[i] = Str(s)
	}
	return ListOf(out...)
}

// RefList is the list at a Terraform expression.
func RefList[T Value](expr string) List[T] { return List[T]{set: true, expr: interpolation(expr)} }

// Terraform implements Value.
func (l List[T]) Terraform() (any, bool) {
	if !l.set {
		return nil, false
	}
	if l.expr != "" {
		return l.expr, true
	}
	out := make([]any, 0, len(l.items))
	for _, it := range l.items {
		v, ok := it.Terraform()
		if !ok {
			v = nil
		}
		out = append(out, v)
	}
	return out, true
}

// Map is a Terraform map of T; the zero value is unset.
type Map[T Value] struct {
	set     bool
	entries map[string]T
	expr    string
}

// MapOf is a literal map.
func MapOf[T Value](entries map[string]T) Map[T] { return Map[T]{set: true, entries: entries} }

// StringMap is a literal map of literal strings.
func StringMap(entries map[string]string) Map[String] {
	out := make(map[string]String, len(entries))
	for k, v := range entries {
		out[k] = Str(v)
	}
	return MapOf(out)
}

// RefMap is the map at a Terraform expression.
func RefMap[T Value](expr string) Map[T] { return Map[T]{set: true, expr: interpolation(expr)} }

// Terraform implements Value.
func (m Map[T]) Terraform() (any, bool) {
	if !m.set {
		return nil, false
	}
	if m.expr != "" {
		return m.expr, true
	}
	out := make(map[string]any, len(m.entries))
	for k, it := range m.entries {
		v, ok := it.Terraform()
		if !ok {
			v = nil
		}
		out[k] = v
	}
	return out, true
}

func lower(v any) (any, bool) {
	switch t := v.(type) {
	case nil:
		return nil, true
	case Value:
		return t.Terraform()
	case Attrs:
		return body(t), true
	case map[string]any:
		return body(Attrs(t)), true
	case []any:
		out := make([]any, 0, len(t))
		for _, it := range t {
			l, ok := lower(it)
			if !ok {
				l = nil
			}
			out = append(out, l)
		}
		return out, true
	case []Attrs:
		out := make([]any, 0, len(t))
		for _, it := range t {
			out = append(out, body(it))
		}
		return out, true
	}
	return v, true
}

// Bodier is a nested block or object a generated type lowers to a body.
type Bodier interface {
	TerraformBody() (Attrs, error)
}

// Body collects a block's attributes and the required ones left unset.
type Body struct {
	attrs   Attrs
	missing []string
	errs    []error
}

// NewBody starts an empty body.
func NewBody() *Body { return &Body{attrs: Attrs{}} }

// Attr sets an attribute when v is set and records it missing when required.
func (b *Body) Attr(name string, v Value, required bool) {
	if val, ok := v.Terraform(); ok {
		b.attrs[name] = val
	} else if required {
		b.missing = append(b.missing, name)
	}
}

func (b *Body) nested(name string, n Bodier) (Attrs, bool) {
	a, err := n.TerraformBody()
	if err != nil {
		b.errs = append(b.errs, fmt.Errorf("%s: %w", name, err))
		return nil, false
	}
	return a, true
}

// Single sets one nested block or object; nil leaves it unset.
func Single[T any, P interface {
	*T
	Bodier
}](b *Body, name string, v *T, required bool) {
	if v == nil {
		if required {
			b.missing = append(b.missing, name)
		}
		return
	}
	if a, ok := b.nested(name, P(v)); ok {
		b.attrs[name] = a
	}
}

// Blocks sets a repeated nested block: one item lowers as an object, more as a list.
func Blocks[T any, P interface {
	*T
	Bodier
}](b *Body, name string, items []T, minItems int) {
	if len(items) < minItems {
		b.missing = append(b.missing, fmt.Sprintf("%s (at least %d)", name, minItems))
	}
	if len(items) == 0 {
		return
	}
	out := make([]any, 0, len(items))
	for i := range items {
		a, ok := b.nested(fmt.Sprintf("%s[%d]", name, i), P(&items[i]))
		if !ok {
			return
		}
		out = append(out, a)
	}
	if len(out) == 1 {
		b.attrs[name] = out[0]
		return
	}
	b.attrs[name] = out
}

// Objects sets a list or set attribute of nested objects; it is always a list.
func Objects[T any, P interface {
	*T
	Bodier
}](b *Body, name string, items []T, required bool) {
	if items == nil {
		if required {
			b.missing = append(b.missing, name)
		}
		return
	}
	out := make([]any, 0, len(items))
	for i := range items {
		a, ok := b.nested(fmt.Sprintf("%s[%d]", name, i), P(&items[i]))
		if !ok {
			return
		}
		out = append(out, a)
	}
	b.attrs[name] = out
}

// Keyed sets a map of nested blocks or objects.
func Keyed[T any, P interface {
	*T
	Bodier
}](b *Body, name string, items map[string]T, required bool) {
	if items == nil {
		if required {
			b.missing = append(b.missing, name)
		}
		return
	}
	keys := make([]string, 0, len(items))
	for k := range items {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	out := make(map[string]any, len(items))
	for _, k := range keys {
		it := items[k]
		a, ok := b.nested(name+"."+k, P(&it))
		if !ok {
			return
		}
		out[k] = a
	}
	b.attrs[name] = out
}

// Done returns the attributes, or an error naming every required one left unset.
func (b *Body) Done() (Attrs, error) {
	if len(b.missing) > 0 {
		b.errs = append(b.errs, fmt.Errorf("required and unset: %s", strings.Join(b.missing, ", ")))
	}
	if len(b.errs) > 0 {
		return nil, errors.Join(b.errs...)
	}
	return b.attrs, nil
}

// Addresser is anything with a Terraform address.
type Addresser interface {
	Address() string
}

// Lifecycle is a resource's lifecycle block.
type Lifecycle struct {
	CreateBeforeDestroy bool
	PreventDestroy      bool
	IgnoreChanges       []string
	ReplaceTriggeredBy  []Addresser
}

// Meta carries the meta-arguments of a resource or data source.
type Meta struct {
	DependsOn []Addresser
	Provider  string
	Count     Number
	ForEach   Any
	Lifecycle *Lifecycle
}

func addresses(as []Addresser) []any {
	out := make([]any, 0, len(as))
	for _, a := range as {
		out = append(out, a.Address())
	}
	return out
}

// Apply adds the meta-arguments to a body.
func (m Meta) Apply(a Attrs) Attrs {
	if len(m.DependsOn) > 0 {
		a["depends_on"] = addresses(m.DependsOn)
	}
	if m.Provider != "" {
		a["provider"] = m.Provider
	}
	if v, ok := m.Count.Terraform(); ok {
		a["count"] = v
	}
	if v, ok := m.ForEach.Terraform(); ok {
		a["for_each"] = v
	}
	if l := m.Lifecycle; l != nil {
		lc := Attrs{}
		if l.CreateBeforeDestroy {
			lc["create_before_destroy"] = true
		}
		if l.PreventDestroy {
			lc["prevent_destroy"] = true
		}
		if len(l.IgnoreChanges) > 0 {
			ic := make([]any, len(l.IgnoreChanges))
			for i, s := range l.IgnoreChanges {
				ic[i] = s
			}
			lc["ignore_changes"] = ic
		}
		if len(l.ReplaceTriggeredBy) > 0 {
			lc["replace_triggered_by"] = addresses(l.ReplaceTriggeredBy)
		}
		a["lifecycle"] = lc
	}
	return a
}

// AsString is the variable as a typed string expression.
func (v *VariableBlock) AsString() String { return RefString("var." + v.Name) }

// AsNumber is the variable as a typed number expression.
func (v *VariableBlock) AsNumber() Number { return RefNumber("var." + v.Name) }

// AsBool is the variable as a typed bool expression.
func (v *VariableBlock) AsBool() Bool { return RefBool("var." + v.Name) }

// Address is the variable's address, `var.<name>`.
func (v *VariableBlock) Address() string { return "var." + v.Name }

// ImportBlock adopts an existing object into a resource address.
type ImportBlock struct {
	To       Addresser
	ID       String
	Provider string
}

// Import declares `import { to, id }` for an existing object.
func Import(to Addresser, id String) *ImportBlock { return &ImportBlock{To: to, ID: id} }

// WithProvider names the provider configuration the import reads through.
func (i *ImportBlock) WithProvider(provider string) *ImportBlock {
	return &ImportBlock{To: i.To, ID: i.ID, Provider: provider}
}

func (i *ImportBlock) Place(d *Document) error {
	if i.To == nil {
		return fmt.Errorf("pangea: import has no target")
	}
	id, ok := i.ID.Terraform()
	if !ok {
		return fmt.Errorf("pangea: import into %s has no id", i.To.Address())
	}
	entry := map[string]any{"to": i.To.Address(), "id": id}
	if i.Provider != "" {
		entry["provider"] = i.Provider
	}
	list, _ := d.root["import"].([]any)
	for _, prior := range list {
		if prior.(map[string]any)["to"] == entry["to"] {
			return fmt.Errorf("pangea: import into %s is declared twice", i.To.Address())
		}
	}
	d.root["import"] = append(list, entry)
	return nil
}
