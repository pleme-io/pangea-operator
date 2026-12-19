use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};

use super::{Bundle, SourceError};
use crate::crd::TerraformModuleSource;

pub const MAX_DEPTH: usize = 16;
const CALL_META: [&str; 6] = [
    "source",
    "version",
    "count",
    "for_each",
    "depends_on",
    "providers",
];
const MODULE_BLOCKS: [&str; 7] = [
    "resource",
    "data",
    "variable",
    "output",
    "locals",
    "module",
    "terraform",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModuleRefusal {
    CallsOff { module: String },
    Count { module: String },
    ForEach { module: String },
    DependsOn { module: String },
    Providers { module: String },
    NoSource { module: String },
    Unpinned { module: String, source: String },
    LocalUnreachable { module: String, source: String },
    BlockUnsupported { module: String, block: String },
    InputMissing { module: String, input: String },
    InputUndeclared { module: String, input: String },
    OutputUndeclared { module: String, output: String },
    Cycle { module: String, name: String },
    TooDeep { module: String },
    ProviderConflict { provider: String },
    Reference { module: String, reference: String },
}

impl fmt::Display for ModuleRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModuleRefusal::CallsOff { module } => write!(
                f,
                "ModuleCallUnsupported: module {module:?} is a nested module call and dialects.hcl_modules is off; the engine plans one flat root, so compile the module itself (spec.source.terraformModule or its files) as the template"
            ),
            ModuleRefusal::Count { module } => write!(
                f,
                "ModuleCountUnsupported: {module} sets count; the engine expands no count on resources, so a counted module has no addresses to flatten"
            ),
            ModuleRefusal::ForEach { module } => write!(
                f,
                "ModuleForEachUnsupported: {module} sets for_each; the engine expands no for_each on resources, so the module has no addresses to flatten"
            ),
            ModuleRefusal::DependsOn { module } => write!(
                f,
                "ModuleDependsOnUnsupported: {module} sets depends_on; depend on the concrete resources inside the module instead"
            ),
            ModuleRefusal::Providers { module } => write!(
                f,
                "ModuleProvidersUnsupported: {module} maps providers; flattened resources use the root's default provider instances"
            ),
            ModuleRefusal::NoSource { module } => {
                write!(f, "ModuleSourceMissing: {module} declares no source")
            }
            ModuleRefusal::Unpinned { module, source } => write!(
                f,
                "ModuleUnpinned: {module} source {source:?} has no entry in spec.source.modules with its version and sha256"
            ),
            ModuleRefusal::LocalUnreachable { module, source } => write!(
                f,
                "ModuleLocalUnreachable: {module} source {source:?} is a local path outside the template bundle"
            ),
            ModuleRefusal::BlockUnsupported { module, block } => write!(
                f,
                "ModuleBlockUnsupported: {module} declares a {block} block, which a flattened module cannot carry"
            ),
            ModuleRefusal::InputMissing { module, input } => write!(
                f,
                "ModuleInputMissing: {module} variable {input:?} has no default and the call sets none"
            ),
            ModuleRefusal::InputUndeclared { module, input } => write!(
                f,
                "ModuleInputUndeclared: {module} is called with {input:?}, which it declares no variable for"
            ),
            ModuleRefusal::OutputUndeclared { module, output } => write!(
                f,
                "ModuleOutputUndeclared: {module} has no output {output:?}"
            ),
            ModuleRefusal::Cycle { module, name } => {
                write!(f, "ModuleCycle: {module} reaches {name} through itself")
            }
            ModuleRefusal::TooDeep { module } => write!(
                f,
                "ModuleTooDeep: {module} nests deeper than {MAX_DEPTH} module calls"
            ),
            ModuleRefusal::ProviderConflict { provider } => write!(
                f,
                "ModuleProviderConflict: modules require provider {provider:?} from different sources"
            ),
            ModuleRefusal::Reference { module, reference } => write!(
                f,
                "ModuleReferenceUnsupported: {module} uses {reference:?}, which does not flatten to one address or value"
            ),
        }
    }
}

impl From<ModuleRefusal> for SourceError {
    fn from(r: ModuleRefusal) -> Self {
        SourceError::Module(r)
    }
}

#[async_trait]
pub trait ModuleFetch: Send + Sync {
    async fn fetch(&self, pin: &TerraformModuleSource) -> Result<Bundle, SourceError>;
}

#[derive(Debug)]
pub struct ModuleRoot {
    pub json: Value,
    pub bundle: Option<Bundle>,
    pub dir: String,
}

#[derive(Debug)]
struct Node {
    body: Map<String, Value>,
    dir: String,
    children: BTreeMap<String, (Map<String, Value>, Node)>,
}

#[derive(Clone)]
struct Loc {
    bundle: Option<Arc<Bundle>>,
    dir: String,
}

fn render(path: &[String]) -> String {
    path.iter()
        .map(|m| format!("module.{m}"))
        .collect::<Vec<_>>()
        .join(".")
}

fn join(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

fn is_local(source: &str) -> bool {
    source.starts_with("./") || source.starts_with("../")
}

fn files_in(bundle: &Bundle, dir: &str) -> Result<Vec<(String, String)>, SourceError> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    bundle
        .files
        .keys()
        .filter_map(|k| k.strip_prefix(&prefix).map(|rest| (k, rest)))
        .filter(|(_, rest)| !rest.contains('/'))
        .filter(|(_, rest)| {
            let n = rest.to_ascii_lowercase();
            n.ends_with(".tf") || n.ends_with(".tf.json")
        })
        .map(|(k, _)| bundle.text(k).map(|t| (k.clone(), t)))
        .collect()
}

fn find_pin<'p>(
    pins: &'p [TerraformModuleSource],
    source: &str,
    version: Option<&str>,
) -> Option<&'p TerraformModuleSource> {
    pins.iter()
        .find(|p| p.source == source && version.is_none_or(|v| v == p.version))
}

type Boxed<'a, T> = Pin<Box<dyn Future<Output = Result<T, SourceError>> + Send + 'a>>;

fn load<'a>(
    body: Map<String, Value>,
    loc: Loc,
    path: Vec<String>,
    pins: &'a [TerraformModuleSource],
    fetch: &'a dyn ModuleFetch,
) -> Boxed<'a, Node> {
    Box::pin(async move {
        let mut children = BTreeMap::new();
        let calls = match body.get("module") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        for (name, call) in calls {
            let mut child_path = path.clone();
            child_path.push(name.clone());
            let module = render(&child_path);
            if child_path.len() > MAX_DEPTH {
                return Err(ModuleRefusal::TooDeep { module }.into());
            }
            let Value::Object(call) = call else {
                return Err(ModuleRefusal::NoSource { module }.into());
            };
            for (arg, refusal) in [
                (
                    "count",
                    ModuleRefusal::Count {
                        module: module.clone(),
                    },
                ),
                (
                    "for_each",
                    ModuleRefusal::ForEach {
                        module: module.clone(),
                    },
                ),
                (
                    "depends_on",
                    ModuleRefusal::DependsOn {
                        module: module.clone(),
                    },
                ),
            ] {
                if call.contains_key(arg) {
                    return Err(refusal.into());
                }
            }
            if call
                .get("providers")
                .is_some_and(|p| p.as_object().is_none_or(|o| !o.is_empty()))
            {
                return Err(ModuleRefusal::Providers { module }.into());
            }
            let Some(Value::String(source)) = call.get("source") else {
                return Err(ModuleRefusal::NoSource { module }.into());
            };
            let version = call.get("version").and_then(Value::as_str);
            let child_loc = if is_local(source) {
                let unreachable = || ModuleRefusal::LocalUnreachable {
                    module: module.clone(),
                    source: source.clone(),
                };
                let bundle = loc.bundle.clone().ok_or_else(unreachable)?;
                let dir = join(&loc.dir, source).ok_or_else(unreachable)?;
                Loc {
                    bundle: Some(bundle),
                    dir,
                }
            } else {
                let pin =
                    find_pin(pins, source, version).ok_or_else(|| ModuleRefusal::Unpinned {
                        module: module.clone(),
                        source: source.clone(),
                    })?;
                Loc {
                    bundle: Some(Arc::new(fetch.fetch(pin).await?)),
                    dir: String::new(),
                }
            };
            let bundle = child_loc
                .bundle
                .as_deref()
                .expect("a child location holds a bundle");
            let files = files_in(bundle, &child_loc.dir)?;
            if files.is_empty() {
                return Err(SourceError::NotFound(format!(
                    "{module} source {source:?} holds no .tf or .tf.json file"
                )));
            }
            let child_body = match super::dialect::hcl_to_json(&files)? {
                Value::Object(o) => o,
                _ => Map::new(),
            };
            let node = load(child_body, child_loc, child_path, pins, fetch).await?;
            children.insert(name, (call, node));
        }
        Ok(Node {
            body,
            dir: loc.dir,
            children,
        })
    })
}

#[derive(Default)]
struct Flat {
    scoped: Map<String, Value>,
    required: Map<String, Value>,
}

enum Resolved {
    Same,
    Ref(String),
    Value(Value, String),
}

fn traversal_end(chars: &[char], start: usize) -> usize {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut i = start;
    while i < chars.len() && ident(chars[i]) {
        i += 1;
    }
    loop {
        if i + 1 < chars.len() && chars[i] == '.' && (ident(chars[i + 1])) {
            i += 1;
            while i < chars.len() && ident(chars[i]) {
                i += 1;
            }
        } else if i < chars.len() && chars[i] == '[' {
            match chars[i..].iter().position(|c| *c == ']') {
                Some(off) => i += off + 1,
                None => return i,
            }
        } else {
            return i;
        }
    }
}

fn is_traversal(e: &str) -> bool {
    let e = e.trim();
    let chars: Vec<char> = e.chars().collect();
    !chars.is_empty()
        && (chars[0].is_ascii_alphabetic() || chars[0] == '_')
        && traversal_end(&chars, 0) == chars.len()
        && e.contains('.')
}

fn head_segments(t: &str) -> Vec<&str> {
    t.split(['.', '[']).collect()
}

fn suffix_after(t: &str, n: usize) -> String {
    let chars: Vec<char> = t.chars().collect();
    let mut seen = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '.' || chars[i] == '[' {
            seen += 1;
            if seen == n {
                return chars[i..].iter().collect();
            }
        }
        if chars[i] == '[' {
            while i < chars.len() && chars[i] != ']' {
                i += 1;
            }
        }
        i += 1;
    }
    String::new()
}

fn split_template(s: &str) -> Vec<(bool, String)> {
    let mut out: Vec<(bool, String)> = Vec::new();
    let mut lit = String::new();
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < b.len() {
        if b[i] == '$' && i + 2 < b.len() && b[i + 1] == '$' && b[i + 2] == '{' {
            lit.push_str("$${");
            i += 3;
            continue;
        }
        if b[i] == '$' && i + 1 < b.len() && b[i + 1] == '{' {
            let mut depth = 1;
            let mut j = i + 2;
            let mut quoted = false;
            while j < b.len() && depth > 0 {
                match b[j] {
                    '"' if b[j - 1] != '\\' => quoted = !quoted,
                    '{' if !quoted => depth += 1,
                    '}' if !quoted => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth != 0 {
                lit.extend(&b[i..]);
                break;
            }
            if !lit.is_empty() {
                out.push((false, std::mem::take(&mut lit)));
            }
            out.push((true, b[i + 2..j - 1].iter().collect()));
            i = j;
            continue;
        }
        lit.push(b[i]);
        i += 1;
    }
    if !lit.is_empty() {
        out.push((false, lit));
    }
    out
}

fn single_interp(s: &str) -> Option<String> {
    match split_template(s).as_slice() {
        [(true, e)] => Some(e.trim().to_string()),
        _ => None,
    }
}

fn navigate(v: &Value, suffix: &str) -> Option<Value> {
    let mut cur = v.clone();
    for seg in suffix.split(['.', '[']).filter(|s| !s.is_empty()) {
        let seg = seg.trim_end_matches(']').trim_matches('"');
        cur = match seg.parse::<usize>() {
            Ok(i) if cur.is_array() => cur.get(i)?.clone(),
            _ => cur.get(seg)?.clone(),
        };
    }
    Some(cur)
}

fn expr_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => match single_interp(s) {
            Some(e) if is_traversal(&e) => Some(e),
            Some(e) => Some(format!("({e})")),
            None if s.contains("${") => Some(format!("\"{s}\"")),
            None => Some(serde_json::to_string(&Value::String(s.replace("${", "$${"))).ok()?),
        },
        other => serde_json::to_string(other).ok(),
    }
}

struct Frame<'n> {
    node: &'n Node,
    path: Vec<String>,
    vars: Map<String, Value>,
    locals: HashMap<String, Value>,
    locals_visiting: HashSet<String>,
    children: HashMap<String, Map<String, Value>>,
    children_visiting: HashSet<String>,
}

impl<'n> Frame<'n> {
    fn new(node: &'n Node, path: Vec<String>, vars: Map<String, Value>) -> Self {
        Self {
            node,
            path,
            vars,
            locals: HashMap::new(),
            locals_visiting: HashSet::new(),
            children: HashMap::new(),
            children_visiting: HashSet::new(),
        }
    }

    fn root(&self) -> bool {
        self.path.is_empty()
    }

    fn module(&self) -> String {
        if self.root() {
            "root".to_string()
        } else {
            render(&self.path)
        }
    }

    fn declares(&self, table: &str, ty: &str, name: &str) -> bool {
        self.node
            .body
            .get(table)
            .and_then(|t| t.get(ty))
            .and_then(|by| by.get(name))
            .is_some()
    }

    fn refuse(&self, reference: &str) -> SourceError {
        ModuleRefusal::Reference {
            module: self.module(),
            reference: reference.to_string(),
        }
        .into()
    }

    fn local(&mut self, flat: &mut Flat, name: &str) -> Result<Value, SourceError> {
        if let Some(v) = self.locals.get(name) {
            return Ok(v.clone());
        }
        if !self.locals_visiting.insert(name.to_string()) {
            return Err(ModuleRefusal::Cycle {
                module: self.module(),
                name: format!("local.{name}"),
            }
            .into());
        }
        let raw = self
            .node
            .body
            .get("locals")
            .and_then(|l| l.get(name))
            .cloned()
            .ok_or_else(|| self.refuse(&format!("local.{name}")))?;
        let v = self.rewrite(flat, &raw)?;
        self.locals_visiting.remove(name);
        self.locals.insert(name.to_string(), v.clone());
        Ok(v)
    }

    fn child(&mut self, flat: &mut Flat, name: &str) -> Result<Map<String, Value>, SourceError> {
        if let Some(o) = self.children.get(name) {
            return Ok(o.clone());
        }
        let tree: &'n Node = self.node;
        let Some((call, node)) = tree.children.get(name) else {
            return Err(self.refuse(&format!("module.{name}")));
        };
        if !self.children_visiting.insert(name.to_string()) {
            return Err(ModuleRefusal::Cycle {
                module: self.module(),
                name: format!("module.{name}"),
            }
            .into());
        }
        let mut path = self.path.clone();
        path.push(name.to_string());
        let module = render(&path);
        let mut inputs = Map::new();
        for (k, v) in call {
            if !CALL_META.contains(&k.as_str()) {
                inputs.insert(k.clone(), self.rewrite(flat, v)?);
            }
        }
        let mut vars = Map::new();
        if let Some(Value::Object(decls)) = node.body.get("variable") {
            for (var, decl) in decls {
                let value = inputs
                    .remove(var)
                    .or_else(|| decl.get("default").cloned())
                    .ok_or_else(|| ModuleRefusal::InputMissing {
                        module: module.clone(),
                        input: var.clone(),
                    })?;
                vars.insert(var.clone(), value);
            }
        }
        if let Some(input) = inputs.keys().next() {
            return Err(ModuleRefusal::InputUndeclared {
                module,
                input: input.clone(),
            }
            .into());
        }
        let outputs = Frame::new(node, path, vars).emit(flat)?;
        self.children_visiting.remove(name);
        self.children.insert(name.to_string(), outputs.clone());
        Ok(outputs)
    }

    fn resolve(&mut self, flat: &mut Flat, t: &str) -> Result<Resolved, SourceError> {
        let segs = head_segments(t);
        let head = segs[0];
        let second = segs.get(1).copied().unwrap_or("");
        if head == "module" {
            let output = segs.get(2).copied().unwrap_or("");
            if output.is_empty() || t.chars().nth("module.".len() + second.len()) != Some('.') {
                return Err(self.refuse(t));
            }
            let outputs = self.child(flat, second)?;
            let v =
                outputs
                    .get(output)
                    .cloned()
                    .ok_or_else(|| ModuleRefusal::OutputUndeclared {
                        module: render(&[self.path.clone(), vec![second.to_string()]].concat()),
                        output: output.to_string(),
                    })?;
            return Ok(Resolved::Value(v, suffix_after(t, 3)));
        }
        if self.root() {
            return Ok(Resolved::Same);
        }
        let prefix = render(&self.path);
        Ok(match head {
            "var" => {
                let v = self
                    .vars
                    .get(second)
                    .cloned()
                    .ok_or_else(|| self.refuse(t))?;
                Resolved::Value(v, suffix_after(t, 2))
            }
            "local" => Resolved::Value(self.local(flat, second)?, suffix_after(t, 2)),
            "path" => Resolved::Value(
                Value::String(match second {
                    "module" if !self.node.dir.is_empty() => self.node.dir.clone(),
                    _ => ".".to_string(),
                }),
                suffix_after(t, 2),
            ),
            "data" => {
                let name = segs.get(2).copied().unwrap_or("");
                if self.declares("data", second, name) {
                    Resolved::Ref(format!("{prefix}.{t}"))
                } else {
                    Resolved::Same
                }
            }
            "count" | "each" | "self" | "terraform" => Resolved::Same,
            ty if self.declares("resource", ty, second) => Resolved::Ref(format!("{prefix}.{t}")),
            _ => Resolved::Same,
        })
    }

    fn rewrite_expr(&mut self, flat: &mut Flat, e: &str) -> Result<String, SourceError> {
        let chars: Vec<char> = e.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        let mut quoted = false;
        while i < chars.len() {
            let c = chars[i];
            if c == '"' && (i == 0 || chars[i - 1] != '\\') {
                quoted = !quoted;
            }
            let starts = !quoted
                && (c.is_ascii_alphabetic() || c == '_')
                && (i == 0 || {
                    let p = chars[i - 1];
                    !(p.is_ascii_alphanumeric() || p == '_' || p == '-' || p == '.' || p == ']')
                });
            if !starts {
                out.push(c);
                i += 1;
                continue;
            }
            let end = traversal_end(&chars, i);
            let t: String = chars[i..end].iter().collect();
            let call = chars[end..].iter().find(|c| !c.is_whitespace()) == Some(&'(');
            if !t.contains('.') || call {
                out.push_str(&t);
                i = end;
                continue;
            }
            match self.resolve(flat, &t)? {
                Resolved::Same => out.push_str(&t),
                Resolved::Ref(r) => out.push_str(&r),
                Resolved::Value(v, suffix) => {
                    let text = expr_of(&v).ok_or_else(|| self.refuse(&t))?;
                    out.push_str(&text);
                    out.push_str(&suffix);
                }
            }
            i = end;
        }
        Ok(out)
    }

    fn rewrite_string(&mut self, flat: &mut Flat, s: &str) -> Result<Value, SourceError> {
        let parts = split_template(s);
        if !parts.iter().any(|(interp, _)| *interp) {
            return Ok(Value::String(s.to_string()));
        }
        if let [(true, e)] = parts.as_slice() {
            let e = e.trim();
            if is_traversal(e) {
                return Ok(match self.resolve(flat, e)? {
                    Resolved::Same => Value::String(s.to_string()),
                    Resolved::Ref(r) => Value::String(format!("${{{r}}}")),
                    Resolved::Value(v, suffix) if suffix.is_empty() => v,
                    Resolved::Value(v, suffix) => match v.as_str().and_then(single_interp) {
                        Some(inner) if is_traversal(&inner) => {
                            Value::String(format!("${{{inner}{suffix}}}"))
                        }
                        Some(_) => return Err(self.refuse(e)),
                        None => navigate(&v, &suffix).ok_or_else(|| self.refuse(e))?,
                    },
                });
            }
        }
        let mut out = String::new();
        for (interp, text) in parts {
            if !interp {
                out.push_str(&text);
                continue;
            }
            let e = text.trim();
            if is_traversal(e) {
                if let Resolved::Value(v, suffix) = self.resolve(flat, e)? {
                    let v = match v.as_str().and_then(single_interp) {
                        Some(inner) if is_traversal(&inner) => {
                            Value::String(format!("${{{inner}{suffix}}}"))
                        }
                        Some(_) if !suffix.is_empty() => return Err(self.refuse(e)),
                        _ => navigate(&v, &suffix).ok_or_else(|| self.refuse(e))?,
                    };
                    match v {
                        Value::String(s) if s.contains("${") => out.push_str(&s),
                        Value::String(s) => out.push_str(&s.replace("${", "$${")),
                        Value::Number(n) => out.push_str(&n.to_string()),
                        Value::Bool(b) => out.push_str(&b.to_string()),
                        _ => return Err(self.refuse(e)),
                    }
                    continue;
                }
            }
            out.push_str("${");
            out.push_str(&self.rewrite_expr(flat, &text)?);
            out.push('}');
        }
        Ok(Value::String(out))
    }

    fn rewrite(&mut self, flat: &mut Flat, v: &Value) -> Result<Value, SourceError> {
        Ok(match v {
            Value::String(s) => self.rewrite_string(flat, s)?,
            Value::Array(a) => Value::Array(
                a.iter()
                    .map(|x| self.rewrite(flat, x))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Object(o) => {
                let mut m = Map::new();
                for (k, x) in o {
                    let key = match self.rewrite_string(flat, k)? {
                        Value::String(s) => s,
                        other => other.to_string(),
                    };
                    m.insert(key, self.rewrite(flat, x)?);
                }
                Value::Object(m)
            }
            other => other.clone(),
        })
    }

    fn qualify(&self, entry: &str) -> Result<Value, SourceError> {
        let segs = head_segments(entry);
        let (table, ty, name) = match segs.as_slice() {
            ["data", ty, name, ..] => ("data", *ty, *name),
            ["module", ..] => return Err(self.refuse(entry)),
            [ty, name, ..] => ("resource", *ty, *name),
            _ => return Ok(Value::String(entry.to_string())),
        };
        Ok(Value::String(if self.declares(table, ty, name) {
            format!("{}.{entry}", render(&self.path))
        } else {
            entry.to_string()
        }))
    }

    fn rewrite_block(&mut self, flat: &mut Flat, body: &Value) -> Result<Value, SourceError> {
        let Value::Object(o) = body else {
            return self.rewrite(flat, body);
        };
        let mut m = Map::new();
        for (k, v) in o {
            let out = match (k.as_str(), v) {
                ("depends_on", Value::Array(entries)) => Value::Array(
                    entries
                        .iter()
                        .map(|e| e.as_str().map_or(Ok(e.clone()), |s| self.qualify(s)))
                        .collect::<Result<_, _>>()?,
                ),
                ("provider", _) => v.clone(),
                ("lifecycle", Value::Object(l)) => {
                    let mut lm = Map::new();
                    for (lk, lv) in l {
                        let x = match (lk.as_str(), lv) {
                            ("replace_triggered_by", Value::Array(entries)) => Value::Array(
                                entries
                                    .iter()
                                    .map(|e| e.as_str().map_or(Ok(e.clone()), |s| self.qualify(s)))
                                    .collect::<Result<_, _>>()?,
                            ),
                            ("ignore_changes", _) => lv.clone(),
                            _ => self.rewrite(flat, lv)?,
                        };
                        lm.insert(lk.clone(), x);
                    }
                    Value::Object(lm)
                }
                _ => self.rewrite(flat, v)?,
            };
            m.insert(k.clone(), out);
        }
        Ok(Value::Object(m))
    }

    fn require_providers(&self, flat: &mut Flat) -> Result<(), SourceError> {
        let Some(Value::Object(req)) = self
            .node
            .body
            .get("terraform")
            .and_then(|t| t.get("required_providers"))
        else {
            return Ok(());
        };
        for (name, spec) in req {
            let source = |v: &Value| match v {
                Value::String(s) => s.clone(),
                other => other
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_string(),
            };
            match flat.required.get(name) {
                Some(existing) if source(existing) != source(spec) => {
                    return Err(ModuleRefusal::ProviderConflict {
                        provider: name.clone(),
                    }
                    .into())
                }
                Some(_) => {}
                None => {
                    flat.required.insert(name.clone(), spec.clone());
                }
            }
        }
        Ok(())
    }

    fn emit(mut self, flat: &mut Flat) -> Result<Map<String, Value>, SourceError> {
        let node: &'n Node = self.node;
        let module = render(&self.path);
        if let Some(block) = node
            .body
            .keys()
            .find(|k| !MODULE_BLOCKS.contains(&k.as_str()))
        {
            return Err(ModuleRefusal::BlockUnsupported {
                module,
                block: block.clone(),
            }
            .into());
        }
        self.require_providers(flat)?;
        let mut tables = Map::new();
        for table in ["resource", "data"] {
            let Some(Value::Object(by_type)) = node.body.get(table) else {
                continue;
            };
            let mut out_types = Map::new();
            for (ty, by_name) in by_type {
                let Value::Object(by_name) = by_name else {
                    continue;
                };
                let mut out_names = Map::new();
                for (name, body) in by_name {
                    out_names.insert(name.clone(), self.rewrite_block(flat, body)?);
                }
                out_types.insert(ty.clone(), Value::Object(out_names));
            }
            tables.insert(table.to_string(), Value::Object(out_types));
        }
        if !tables.is_empty() {
            flat.scoped.insert(module, Value::Object(tables));
        }
        for name in node.children.keys() {
            self.child(flat, name)?;
        }
        let mut outputs = Map::new();
        if let Some(Value::Object(decls)) = node.body.get("output") {
            for (name, decl) in decls {
                let raw = decl.get("value").cloned().unwrap_or(Value::Null);
                outputs.insert(name.clone(), self.rewrite(flat, &raw)?);
            }
        }
        Ok(outputs)
    }
}

pub async fn flatten(
    root: ModuleRoot,
    pins: &[TerraformModuleSource],
    fetch: &dyn ModuleFetch,
    enabled: bool,
) -> Result<Value, SourceError> {
    let Value::Object(body) = root.json else {
        return Ok(root.json);
    };
    let calls: Vec<String> = match body.get("module") {
        Some(Value::Object(m)) if !m.is_empty() => m.keys().cloned().collect(),
        _ => return Ok(Value::Object(body)),
    };
    if !enabled {
        return Err(ModuleRefusal::CallsOff {
            module: calls[0].clone(),
        }
        .into());
    }
    let loc = Loc {
        bundle: root.bundle.map(Arc::new),
        dir: root.dir,
    };
    let node = load(body, loc, Vec::new(), pins, fetch).await?;
    let mut flat = Flat::default();
    let mut frame = Frame::new(&node, Vec::new(), Map::new());
    let mut out = Map::new();
    for (k, v) in &node.body {
        if k == "module" {
            continue;
        }
        out.insert(k.clone(), frame.rewrite(&mut flat, v)?);
    }
    for name in node.children.keys() {
        frame.child(&mut flat, name)?;
    }
    if !flat.required.is_empty() {
        let terraform = out
            .entry("terraform")
            .or_insert_with(|| Value::Object(Map::new()));
        let required = terraform.as_object_mut().map(|t| {
            t.entry("required_providers")
                .or_insert_with(|| Value::Object(Map::new()))
        });
        if let Some(Value::Object(required)) = required {
            for (name, spec) in flat.required {
                required.entry(name).or_insert(spec);
            }
        }
    }
    if !flat.scoped.is_empty() {
        out.insert("module_scoped".to_string(), Value::Object(flat.scoped));
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct NoFetch;

    #[async_trait]
    impl ModuleFetch for NoFetch {
        async fn fetch(&self, pin: &TerraformModuleSource) -> Result<Bundle, SourceError> {
            Err(SourceError::NotFound(pin.source.clone()))
        }
    }

    fn bundle(files: &[(&str, &str)]) -> Bundle {
        Bundle {
            files: files
                .iter()
                .map(|(p, t)| ((*p).to_string(), t.as_bytes().to_vec()))
                .collect(),
            entrypoint: None,
        }
    }

    async fn flat_of(files: &[(&str, &str)], enabled: bool) -> Result<Value, SourceError> {
        let b = bundle(files);
        let root = super::super::dialect::hcl_to_json(&files_in(&b, "").unwrap()).unwrap();
        flatten(
            ModuleRoot {
                json: root,
                bundle: Some(b),
                dir: String::new(),
            },
            &[],
            &NoFetch,
            enabled,
        )
        .await
    }

    const ROOT: &str = r#"
module "app" {
  source = "./modules/app"
  name   = "web"
}

output "seed" {
  value = module.app.seed
}
"#;

    const APP: &str = r#"
variable "name" {}

variable "size" {
  default = 8
}

locals {
  label = "${var.name}-app"
}

resource "random_id" "a" {
  byte_length = var.size
  keepers = {
    label = local.label
  }
}

module "db" {
  source = "./db"
  seed   = random_id.a.hex
}

output "seed" {
  value = module.db.result
}
"#;

    const DB: &str = r#"
variable "seed" {}

resource "random_string" "b" {
  length = 12
  keepers = {
    seed = var.seed
  }
  depends_on = [random_string.c]
}

resource "random_string" "c" {
  length = 4
}

output "result" {
  value = random_string.b.result
}
"#;

    #[tokio::test]
    async fn a_two_level_local_tree_flattens_to_module_scoped_tables_with_rewritten_references() {
        let v = flat_of(
            &[
                ("main.tf", ROOT),
                ("modules/app/main.tf", APP),
                ("modules/app/db/main.tf", DB),
            ],
            true,
        )
        .await
        .unwrap();
        assert!(v.get("module").is_none());
        assert_eq!(
            v["output"]["seed"]["value"],
            json!("${module.app.module.db.random_string.b.result}")
        );
        let app = &v["module_scoped"]["module.app"]["resource"]["random_id"]["a"];
        assert_eq!(app["byte_length"], json!(8));
        assert_eq!(app["keepers"]["label"], json!("web-app"));
        let b = &v["module_scoped"]["module.app.module.db"]["resource"]["random_string"]["b"];
        assert_eq!(b["keepers"]["seed"], json!("${module.app.random_id.a.hex}"));
        assert_eq!(
            b["depends_on"],
            json!(["module.app.module.db.random_string.c"])
        );
    }

    #[tokio::test]
    async fn off_a_module_call_is_refused_as_before() {
        let e = flat_of(&[("main.tf", ROOT)], false).await.unwrap_err();
        assert!(
            e.to_string()
                .contains("ModuleCallUnsupported: module \"app\""),
            "{e}"
        );
    }

    #[tokio::test]
    async fn count_and_for_each_on_a_module_are_refused_with_their_reason() {
        for (arg, reason) in [
            ("count = 2", "ModuleCountUnsupported"),
            ("for_each = {}", "ModuleForEachUnsupported"),
        ] {
            let root = format!("module \"app\" {{\n  source = \"./app\"\n  {arg}\n}}\n");
            let e = flat_of(
                &[
                    ("main.tf", &root),
                    ("app/main.tf", "resource \"random_id\" \"a\" {}"),
                ],
                true,
            )
            .await
            .unwrap_err();
            assert_eq!(
                e,
                SourceError::Module(match reason {
                    "ModuleCountUnsupported" => ModuleRefusal::Count {
                        module: "module.app".into()
                    },
                    _ => ModuleRefusal::ForEach {
                        module: "module.app".into()
                    },
                })
            );
            assert!(e.to_string().starts_with(reason), "{e}");
        }
    }

    #[tokio::test]
    async fn missing_inputs_unpinned_remotes_and_escaping_paths_are_refused_by_name() {
        let e = flat_of(
            &[
                ("main.tf", "module \"db\" {\n source = \"./db\"\n}\n"),
                ("db/main.tf", DB),
            ],
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(
            e,
            SourceError::Module(ModuleRefusal::InputMissing {
                module: "module.db".into(),
                input: "seed".into()
            })
        );
        let e = flat_of(
            &[(
                "main.tf",
                "module \"x\" {\n source = \"acme/x/aws\"\n version = \"1.0.0\"\n}\n",
            )],
            true,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(e, SourceError::Module(ModuleRefusal::Unpinned { .. })),
            "{e}"
        );
        let e = flat_of(
            &[("main.tf", "module \"x\" {\n source = \"../../x\"\n}\n")],
            true,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                e,
                SourceError::Module(ModuleRefusal::LocalUnreachable { .. })
            ),
            "{e}"
        );
    }

    #[tokio::test]
    async fn a_root_without_module_calls_is_returned_unchanged() {
        let v = flat_of(
            &[(
                "main.tf",
                "resource \"random_id\" \"a\" {\n byte_length = 8\n}\n",
            )],
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            v,
            json!({"resource": {"random_id": {"a": {"byte_length": 8}}}})
        );
    }
}
