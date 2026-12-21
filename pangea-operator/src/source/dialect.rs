use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::go::GoModule;
use super::{Bundle, DialectsConfig, SourceError};
use crate::crd::{Dialect, ResolvedDialect};

const HCL_BLOCKS: [&str; 10] = [
    "resource",
    "data",
    "variable",
    "output",
    "locals",
    "provider",
    "terraform",
    "module",
    "moved",
    "import",
];

#[must_use]
pub fn looks_like_hcl(head: &str) -> bool {
    let line = head
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("//"))
        .unwrap_or("");
    let Some(word) = line
        .split(|c: char| c.is_whitespace() || c == '{' || c == '"')
        .next()
    else {
        return false;
    };
    if !HCL_BLOCKS.contains(&word) {
        return false;
    }
    let rest = line[word.len()..].trim_start();
    rest.starts_with('"') || rest.starts_with('{')
}

fn ext_dialect(path: &str) -> Option<ResolvedDialect> {
    let p = path.to_ascii_lowercase();
    if p.ends_with(".tf") || p.ends_with(".hcl") || p.ends_with(".tf.json") {
        Some(ResolvedDialect::Hcl)
    } else if p.ends_with(".rb") {
        Some(ResolvedDialect::Ruby)
    } else if p.ends_with(".tlisp") || p.ends_with(".lisp") || p.ends_with(".lava") {
        Some(ResolvedDialect::Lava)
    } else if p.ends_with(".json") {
        Some(ResolvedDialect::Json)
    } else if p.ends_with(".go") {
        Some(ResolvedDialect::Go)
    } else {
        None
    }
}

const GO_MOD: &str = "go.mod";

fn is_go_mod(path: &str) -> bool {
    path.rsplit('/').next() == Some(GO_MOD)
}

fn is_go_module_dir(dir: &Path) -> bool {
    dir.join(GO_MOD).is_file()
        && std::fs::read_dir(dir).is_ok_and(|entries| {
            !entries.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(".tf"))
            })
        })
}

fn top_level_with(b: &Bundle, dir: &str, pred: impl Fn(&str) -> bool) -> Vec<String> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    b.files
        .keys()
        .filter_map(|k| k.strip_prefix(&prefix))
        .filter(|rest| !rest.contains('/'))
        .filter(|rest| pred(rest))
        .map(|rest| format!("{prefix}{rest}"))
        .collect()
}

fn is_hcl_file(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with(".tf") || n.ends_with(".tf.json")
}

fn entry_dir(b: &Bundle) -> String {
    match &b.entrypoint {
        Some(e) if b.files.contains_key(e) => e
            .rsplit_once('/')
            .map_or(String::new(), |(d, _)| d.to_string()),
        Some(e) => e.trim_end_matches('/').to_string(),
        None => String::new(),
    }
}

pub fn detect(b: &Bundle) -> Result<ResolvedDialect, SourceError> {
    if let Some(e) = &b.entrypoint {
        if b.files.contains_key(e) {
            if let Some(d) = ext_dialect(e) {
                if d == ResolvedDialect::Hcl
                    && e.to_ascii_lowercase().ends_with(".tf.json")
                    && b.files.len() == 1
                {
                    return Ok(ResolvedDialect::Json);
                }
                return Ok(d);
            }
            let text = b.text(e)?;
            return Ok(Dialect::Auto.resolve(&text));
        }
    }
    let dir = entry_dir(b);
    let top = top_level_with(b, &dir, |_| true);
    if top.iter().any(|f| f.to_ascii_lowercase().ends_with(".tf")) {
        return Ok(ResolvedDialect::Hcl);
    }
    if top.iter().any(|f| is_go_mod(f)) {
        return Ok(ResolvedDialect::Go);
    }
    let by: Vec<ResolvedDialect> = top
        .iter()
        .filter_map(|f| ext_dialect(f))
        .filter(|d| *d != ResolvedDialect::Go)
        .collect();
    let mut kinds = by.clone();
    kinds.sort_by_key(|d| *d as u8);
    kinds.dedup();
    match kinds.as_slice() {
        [ResolvedDialect::Hcl] => Ok(ResolvedDialect::Hcl),
        [one] => Ok(*one),
        _ => Err(SourceError::Malformed(format!(
            "dialect auto cannot pick one dialect from the bundle's top-level files {top:?}; declare spec.dialect or an entrypoint"
        ))),
    }
}

fn entry_for(b: &Bundle, dialect: ResolvedDialect) -> Result<String, SourceError> {
    if let Some(e) = &b.entrypoint {
        if b.files.contains_key(e) {
            return Ok(e.clone());
        }
    }
    let dir = entry_dir(b);
    let (mains, ext): (&[&str], fn(&str) -> bool) = match dialect {
        ResolvedDialect::Ruby => (&["main.rb"], |f| f.ends_with(".rb")),
        ResolvedDialect::Lava => (&["main.tlisp"], |f| {
            f.ends_with(".tlisp") || f.ends_with(".lisp")
        }),
        ResolvedDialect::Json => (&["main.tf.json", "main.json"], |f| f.ends_with(".json")),
        ResolvedDialect::Hcl => (&["main.tf"], is_hcl_file),
        ResolvedDialect::Go => (&["main.go"], |f| f.ends_with(".go")),
    };
    for m in mains {
        let p = if dir.is_empty() {
            (*m).to_string()
        } else {
            format!("{dir}/{m}")
        };
        if b.files.contains_key(&p) {
            return Ok(p);
        }
    }
    let candidates = top_level_with(b, &dir, ext);
    match candidates.as_slice() {
        [one] => Ok(one.clone()),
        [] if b.files.len() == 1 => Ok(b.files.keys().next().cloned().unwrap_or_default()),
        _ => Err(SourceError::NotFound(format!(
            "the bundle has no single entrypoint for this dialect (candidates {candidates:?}); set the source's entrypoint"
        ))),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lowered {
    Json(String),
    Text {
        dialect: ResolvedDialect,
        source: String,
    },
    RubyTree {
        dir: PathBuf,
        entry: PathBuf,
    },
}

impl Lowered {
    #[must_use]
    pub fn front_end(&self) -> ResolvedDialect {
        match self {
            Lowered::Json(_) => ResolvedDialect::Json,
            Lowered::Text { dialect, .. } => *dialect,
            Lowered::RubyTree { .. } => ResolvedDialect::Ruby,
        }
    }
}

#[derive(Debug)]
pub enum Lowering {
    Done(Lowered),
    Modules(super::module::ModuleRoot),
    Go(GoModule),
}

fn hcl_root(json: Value, bundle: Option<&Bundle>, dir: String) -> Lowering {
    if json.get("module").is_some() {
        Lowering::Modules(super::module::ModuleRoot {
            json,
            bundle: bundle.cloned(),
            dir,
        })
    } else {
        Lowering::Done(Lowered::Json(json.to_string()))
    }
}

pub enum Acquired {
    Text(String),
    Bundle(Bundle),
    Tree { dir: PathBuf, entry: String },
}

pub fn resolve_dialect(
    declared: Dialect,
    acquired: &Acquired,
) -> Result<ResolvedDialect, SourceError> {
    match (declared, acquired) {
        (Dialect::Auto, Acquired::Text(t)) => Ok(Dialect::Auto.resolve(t)),
        (Dialect::Auto, Acquired::Bundle(b)) => detect(b),
        (Dialect::Auto, Acquired::Tree { dir, entry }) => {
            let full = dir.join(entry);
            if full.is_dir() {
                return Ok(if is_go_module_dir(&full) {
                    ResolvedDialect::Go
                } else {
                    ResolvedDialect::Hcl
                });
            }
            if let Some(d) = ext_dialect(entry) {
                return Ok(d);
            }
            let text = std::fs::read_to_string(&full)
                .map_err(|e| SourceError::NotFound(format!("{}: {e}", full.display())))?;
            Ok(Dialect::Auto.resolve(&text))
        }
        (d, _) => Ok(d.resolve("")),
    }
}

pub fn lower(
    declared: Dialect,
    acquired: Acquired,
    scratch: &Path,
    limit: u64,
    cfg: &DialectsConfig,
) -> Result<Lowering, SourceError> {
    let dialect = resolve_dialect(declared, &acquired)?;
    let resolved_name = match dialect {
        ResolvedDialect::Ruby => Dialect::Ruby,
        ResolvedDialect::Lava => Dialect::Lava,
        ResolvedDialect::Json => Dialect::Json,
        ResolvedDialect::Hcl => Dialect::Hcl,
        ResolvedDialect::Go => Dialect::Go,
    };
    cfg.admit(resolved_name)?;
    match (dialect, acquired) {
        (ResolvedDialect::Ruby, Acquired::Tree { dir, entry }) => {
            Ok(Lowering::Done(Lowered::RubyTree {
                entry: dir.join(&entry),
                dir,
            }))
        }
        (ResolvedDialect::Ruby, Acquired::Bundle(b)) if b.files.len() > 1 => {
            let entry = entry_for(&b, ResolvedDialect::Ruby)?;
            let dir = b.materialize(&scratch.join("_bundle"))?;
            Ok(Lowering::Done(Lowered::RubyTree {
                entry: dir.join(entry),
                dir,
            }))
        }
        (d, Acquired::Tree { dir, entry }) => {
            let full = dir.join(&entry);
            let bundle = if full.is_dir() {
                Bundle::from_dir(&full, limit)?
            } else {
                Bundle::from_dir(&dir, limit)?.with_entrypoint(Some(&entry))
            };
            lower_bundle(d, &bundle, cfg)
        }
        (d, Acquired::Bundle(b)) => lower_bundle(d, &b, cfg),
        (ResolvedDialect::Hcl, Acquired::Text(t)) => Ok(hcl_root(
            hcl_to_json(&[("main.tf".to_string(), t)])?,
            None,
            String::new(),
        )),
        (ResolvedDialect::Json, Acquired::Text(t)) => {
            Ok(Lowering::Done(Lowered::Json(normalize_json_text(&t, cfg)?)))
        }
        (ResolvedDialect::Go, Acquired::Text(_)) => Err(SourceError::Malformed(
            "dialect go needs a module bundle (go.mod beside main.go, dependencies vendored) from gitRepository, ociArtifact, https, s3 or gcs; a single text body cannot carry one".to_string(),
        )),
        (d, Acquired::Text(t)) => Ok(Lowering::Done(Lowered::Text {
            dialect: d,
            source: t,
        })),
    }
}

fn lower_bundle(
    dialect: ResolvedDialect,
    b: &Bundle,
    cfg: &DialectsConfig,
) -> Result<Lowering, SourceError> {
    match dialect {
        ResolvedDialect::Hcl => {
            let dir = entry_dir(b);
            let files: Vec<(String, String)> = top_level_with(b, &dir, is_hcl_file)
                .into_iter()
                .map(|f| b.text(&f).map(|t| (f, t)))
                .collect::<Result<_, _>>()?;
            if files.is_empty() {
                return Err(SourceError::NotFound(format!(
                    "dialect hcl found no .tf or .tf.json file in {:?}",
                    if dir.is_empty() { "/" } else { dir.as_str() }
                )));
            }
            Ok(hcl_root(hcl_to_json(&files)?, Some(b), dir))
        }
        ResolvedDialect::Go => go_module(b).map(Lowering::Go),
        ResolvedDialect::Json => {
            let entry = entry_for(b, dialect)?;
            Ok(Lowering::Done(Lowered::Json(normalize_json_text(
                &b.text(&entry)?,
                cfg,
            )?)))
        }
        d => {
            let entry = entry_for(b, d)?;
            Ok(Lowering::Done(Lowered::Text {
                dialect: d,
                source: b.text(&entry)?,
            }))
        }
    }
}

fn go_module(b: &Bundle) -> Result<GoModule, SourceError> {
    let dir = entry_dir(b);
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    if !b.files.contains_key(&format!("{prefix}{GO_MOD}")) {
        return Err(SourceError::NotFound(format!(
            "dialect go found no go.mod in {:?}; the entry directory must be the module root",
            if dir.is_empty() { "/" } else { dir.as_str() }
        )));
    }
    let files = b
        .files
        .keys()
        .filter_map(|k| k.strip_prefix(&prefix).map(|rel| (k, rel)))
        .map(|(k, rel)| b.text(k).map(|t| (rel.to_string(), t)))
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let entry = match &b.entrypoint {
        Some(e) if b.files.contains_key(e) => e.strip_prefix(&prefix).unwrap_or(e).to_string(),
        _ => "main.go".to_string(),
    };
    Ok(GoModule { entry, files })
}

pub fn normalize_json_text(text: &str, cfg: &DialectsConfig) -> Result<String, SourceError> {
    let mut v: Value = serde_json::from_str(text)
        .map_err(|e| SourceError::Compile(format!("dialect json: body is not JSON: {e}")))?;
    refuse_cloudformation(&v)?;
    if !cfg.json_strip_comment_keys || !has_comment_keys(&v) {
        return Ok(text.to_string());
    }
    strip_comment_keys(&mut v);
    Ok(v.to_string())
}

fn refuse_cloudformation(v: &Value) -> Result<(), SourceError> {
    let Some(o) = v.as_object() else {
        return Ok(());
    };
    if o.contains_key("AWSTemplateFormatVersion")
        || (o.contains_key("Resources") && !o.contains_key("resource"))
    {
        return Err(SourceError::Compile(
            "CloudFormationTemplate: the body is AWS CDK or CloudFormation output, which no Terraform engine plans; synthesize with CDK for Terraform (cdk.tf.json) instead".to_string(),
        ));
    }
    Ok(())
}

fn has_comment_keys(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.contains_key("//") || o.values().any(has_comment_keys),
        Value::Array(a) => a.iter().any(has_comment_keys),
        _ => false,
    }
}

fn strip_comment_keys(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.remove("//");
            o.values_mut().for_each(strip_comment_keys);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_comment_keys),
        _ => {}
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Value,
    Raw,
}

fn raw_attribute(block_path: &[String], key: &str) -> bool {
    let top = block_path.first().map(String::as_str);
    let last = block_path.last().map(String::as_str);
    matches!(key, "depends_on")
        || (key == "type" && top == Some("variable") && block_path.len() == 1)
        || (key == "provider" && matches!(top, Some("resource" | "data")) && block_path.len() == 1)
        || (key == "providers" && top == Some("module"))
        || (matches!(key, "ignore_changes" | "replace_triggered_by") && last == Some("lifecycle"))
        || (matches!(key, "from" | "to") && top == Some("moved"))
        || (key == "to" && top == Some("import"))
}

fn expr_text(e: &hcl::Expression) -> Result<String, SourceError> {
    hcl::format::to_string(e).map_err(|err| SourceError::Compile(format!("dialect hcl: {err}")))
}

fn expr_json(e: &hcl::Expression, ctx: Ctx) -> Result<Value, SourceError> {
    use hcl::Expression as E;
    Ok(match e {
        E::Null => Value::Null,
        E::Bool(b) => Value::Bool(*b),
        E::Number(n) => {
            serde_json::to_value(n).map_err(|err| SourceError::Compile(err.to_string()))?
        }
        E::String(s) => Value::String(s.clone()),
        E::Array(items) => Value::Array(
            items
                .iter()
                .map(|i| expr_json(i, ctx))
                .collect::<Result<_, _>>()?,
        ),
        E::Object(obj) => {
            let mut m = Map::new();
            for (k, v) in obj {
                let key = match k {
                    hcl::ObjectKey::Identifier(id) => id.as_str().to_string(),
                    hcl::ObjectKey::Expression(E::String(s)) => s.clone(),
                    hcl::ObjectKey::Expression(other) => format!("${{{}}}", expr_text(other)?),
                    other => format!("{other:?}"),
                };
                m.insert(key, expr_json(v, ctx)?);
            }
            Value::Object(m)
        }
        E::TemplateExpr(t) => match t.as_ref() {
            hcl::TemplateExpr::QuotedString(s) => Value::String(s.clone()),
            hcl::TemplateExpr::Heredoc(h) => Value::String(h.template.clone()),
        },
        other => {
            let text = expr_text(other)?;
            if ctx == Ctx::Raw {
                Value::String(text)
            } else {
                Value::String(format!("${{{text}}}"))
            }
        }
    })
}

fn body_json(body: &hcl::Body, path: &mut Vec<String>) -> Result<Map<String, Value>, SourceError> {
    let mut out = Map::new();
    for structure in body.iter() {
        match structure {
            hcl::Structure::Attribute(a) => {
                let key = a.key.as_str().to_string();
                let ctx = if raw_attribute(path, &key) {
                    Ctx::Raw
                } else {
                    Ctx::Value
                };
                out.insert(key, expr_json(&a.expr, ctx)?);
            }
            hcl::Structure::Block(b) => {
                let ident = b.identifier.as_str().to_string();
                path.push(ident.clone());
                let inner = Value::Object(body_json(&b.body, path)?);
                path.pop();
                let labels: Vec<String> = b.labels.iter().map(|l| l.as_str().to_string()).collect();
                insert_block(&mut out, &ident, &labels, inner, path.is_empty())?;
            }
        }
    }
    Ok(out)
}

fn insert_block(
    out: &mut Map<String, Value>,
    ident: &str,
    labels: &[String],
    body: Value,
    top: bool,
) -> Result<(), SourceError> {
    let mut slot = out
        .entry(ident.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if labels.is_empty() {
        let merge_top = top && matches!(ident, "terraform" | "locals");
        return match slot {
            Value::Object(o) if o.is_empty() => {
                *slot = body;
                Ok(())
            }
            Value::Object(o) if merge_top => {
                if let Value::Object(b) = body {
                    deep_merge(o, b, ident)?;
                }
                Ok(())
            }
            Value::Array(a) => {
                a.push(body);
                Ok(())
            }
            existing => {
                let prev = existing.take();
                *existing = Value::Array(vec![prev, body]);
                Ok(())
            }
        };
    }
    for (i, label) in labels.iter().enumerate() {
        let last = i + 1 == labels.len();
        let map = slot.as_object_mut().ok_or_else(|| {
            SourceError::Compile(format!(
                "dialect hcl: {ident} {label:?} collides with an attribute"
            ))
        })?;
        if last {
            match map.get_mut(label) {
                None => {
                    map.insert(label.clone(), body);
                }
                Some(Value::Array(a)) if ident == "provider" => a.push(body),
                Some(existing) if ident == "provider" => {
                    let prev = existing.take();
                    *existing = Value::Array(vec![prev, body]);
                }
                Some(_) if !top => {
                    let prev = map.remove(label).unwrap_or(Value::Null);
                    map.insert(label.clone(), Value::Array(vec![prev, body]));
                }
                Some(_) => {
                    return Err(SourceError::Compile(format!(
                        "dialect hcl: {ident} {} is declared twice",
                        labels.join(".")
                    )))
                }
            }
            return Ok(());
        }
        slot = map
            .entry(label.clone())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    Ok(())
}

fn deep_merge(
    into: &mut Map<String, Value>,
    from: Map<String, Value>,
    at: &str,
) -> Result<(), SourceError> {
    for (k, v) in from {
        match (into.get_mut(&k), v) {
            (None, v) => {
                into.insert(k, v);
            }
            (Some(Value::Object(a)), Value::Object(b)) => deep_merge(a, b, &format!("{at}.{k}"))?,
            (Some(_), _) => {
                return Err(SourceError::Compile(format!(
                    "dialect hcl: {at}.{k} is declared twice"
                )))
            }
        }
    }
    Ok(())
}

fn label_depth(block: &str) -> Option<usize> {
    match block {
        "resource" | "data" => Some(2),
        "variable" | "output" | "module" | "provider" => Some(1),
        "terraform" | "locals" => Some(0),
        _ => None,
    }
}

fn merge_labeled(
    into: &mut Map<String, Value>,
    from: Map<String, Value>,
    depth: usize,
    at: &str,
) -> Result<(), SourceError> {
    for (k, v) in from {
        let here = format!("{at}.{k}");
        match into.get_mut(&k) {
            None => {
                into.insert(k, v);
            }
            Some(existing) if depth == 1 && at == "provider" => {
                let prev = existing.take();
                let mut items = match prev {
                    Value::Array(a) => a,
                    other => vec![other],
                };
                match v {
                    Value::Array(a) => items.extend(a),
                    other => items.push(other),
                }
                *existing = Value::Array(items);
            }
            Some(Value::Object(a)) if depth > 1 => match v {
                Value::Object(b) => merge_labeled(a, b, depth - 1, &here)?,
                _ => {
                    return Err(SourceError::Compile(format!(
                        "dialect hcl: {here} collides"
                    )))
                }
            },
            Some(_) => {
                return Err(SourceError::Compile(format!(
                    "dialect hcl: {here} is declared twice"
                )))
            }
        }
    }
    Ok(())
}

fn merge_top(
    acc: &mut Map<String, Value>,
    block: String,
    inner: Value,
    name: &str,
) -> Result<(), SourceError> {
    let Some(existing) = acc.get_mut(&block) else {
        acc.insert(block, inner);
        return Ok(());
    };
    match (label_depth(&block), existing, inner) {
        (Some(0), Value::Object(a), Value::Object(b)) => deep_merge(a, b, &block),
        (Some(d), Value::Object(a), Value::Object(b)) => merge_labeled(a, b, d, &block),
        (None, existing, inner) => {
            let prev = existing.take();
            let mut items = match prev {
                Value::Array(a) => a,
                other => vec![other],
            };
            match inner {
                Value::Array(a) => items.extend(a),
                other => items.push(other),
            }
            *existing = Value::Array(items);
            Ok(())
        }
        _ => Err(SourceError::Compile(format!(
            "dialect hcl: {name}: {block} collides"
        ))),
    }
}

pub fn hcl_to_json(files: &[(String, String)]) -> Result<Value, SourceError> {
    let mut acc = Map::new();
    for (name, text) in files {
        let parsed: Map<String, Value> = if name.to_ascii_lowercase().ends_with(".json") {
            match serde_json::from_str::<Value>(text)
                .map_err(|e| SourceError::Compile(format!("dialect hcl: {name}: {e}")))?
            {
                Value::Object(o) => o,
                _ => {
                    return Err(SourceError::Compile(format!(
                        "dialect hcl: {name} is not an object"
                    )))
                }
            }
        } else {
            let body: hcl::Body = hcl::parse(text)
                .map_err(|e| SourceError::Compile(format!("dialect hcl: {name}: {e}")))?;
            body_json(&body, &mut Vec::new())?
        };
        for (block, inner) in parsed {
            merge_top(&mut acc, block, inner, name)?;
        }
    }
    Ok(Value::Object(acc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn one(text: &str) -> Value {
        hcl_to_json(&[("main.tf".into(), text.into())]).unwrap()
    }

    #[test]
    fn hcl_is_recognised_and_ruby_json_lava_are_not() {
        assert!(looks_like_hcl("resource \"aws_db_instance\" \"x\" {}"));
        assert!(looks_like_hcl("# c\n\nterraform {\n}"));
        assert!(looks_like_hcl("variable \"a\" {}"));
        assert!(!looks_like_hcl("resource :aws_db_instance, :x do"));
        assert!(!looks_like_hcl("template :x do\nend"));
        assert!(!looks_like_hcl("{\"resource\": {}}"));
        assert!(!looks_like_hcl("(deflava-architecture x)"));
        assert!(!looks_like_hcl("require 'pangea'"));
        assert_eq!(
            Dialect::Auto.resolve("resource \"a\" \"b\" {}"),
            ResolvedDialect::Hcl
        );
        assert_eq!(
            Dialect::Auto.resolve("template :x do\nend"),
            ResolvedDialect::Ruby
        );
    }

    #[test]
    fn hcl_lowers_to_terraform_json_with_refs_as_interpolations_and_meta_as_raw() {
        let v = one(r#"
variable "name" {
  type    = string
  default = "db"
}
resource "aws_db_instance" "main" {
  identifier        = var.name
  allocated_storage = 20
  multi_az          = false
  tags = {
    Name = "${var.name}-main"
  }
  depends_on = [aws_security_group.db]
  lifecycle {
    ignore_changes = [password]
  }
}
resource "aws_security_group" "db" {
  name = "db"
  ingress {
    from_port = 5432
    to_port   = 5432
  }
  ingress {
    from_port = 6432
    to_port   = 6432
  }
}
"#);
        assert_eq!(v["variable"]["name"]["type"], json!("string"));
        assert_eq!(v["variable"]["name"]["default"], json!("db"));
        let db = &v["resource"]["aws_db_instance"]["main"];
        assert_eq!(db["identifier"], json!("${var.name}"));
        assert_eq!(db["allocated_storage"], json!(20));
        assert_eq!(db["multi_az"], json!(false));
        assert_eq!(db["tags"]["Name"], json!("${var.name}-main"));
        assert_eq!(db["depends_on"], json!(["aws_security_group.db"]));
        assert_eq!(db["lifecycle"]["ignore_changes"], json!(["password"]));
        let ingress = &v["resource"]["aws_security_group"]["db"]["ingress"];
        assert_eq!(ingress.as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn several_files_merge_and_a_duplicate_address_is_refused() {
        let v = hcl_to_json(&[
            (
                "a.tf".into(),
                "resource \"random_id\" \"a\" {\n byte_length = 8\n}".into(),
            ),
            (
                "b.tf".into(),
                "resource \"random_id\" \"b\" {\n byte_length = 4\n}".into(),
            ),
            (
                "c.tf.json".into(),
                r#"{"resource": {"random_string": {"c": {"length": 3}}}}"#.into(),
            ),
        ])
        .unwrap();
        assert_eq!(v["resource"]["random_id"].as_object().unwrap().len(), 2);
        assert_eq!(v["resource"]["random_string"]["c"]["length"], json!(3));
        let dup = hcl_to_json(&[
            ("a.tf".into(), "resource \"random_id\" \"a\" {}".into()),
            ("b.tf".into(), "resource \"random_id\" \"a\" {}".into()),
        ]);
        assert!(matches!(dup, Err(SourceError::Compile(_))));
    }

    #[test]
    fn a_nested_module_call_lowers_with_its_block_for_the_flattener() {
        let v = hcl_to_json(&[(
            "main.tf".into(),
            "module \"rds\" {\n source = \"./rds\"\n}".into(),
        )])
        .unwrap();
        assert_eq!(v["module"]["rds"]["source"], json!("./rds"));
        assert!(matches!(
            hcl_root(v, None, String::new()),
            Lowering::Modules(_)
        ));
    }

    #[test]
    fn cdktf_synth_output_is_json_and_its_comment_keys_are_dropped() {
        let synth = json!({
            "//": {"metadata": {"backend": "local", "stackName": "db", "version": "0.20.0"}},
            "terraform": {"required_providers": {"random": {"source": "hashicorp/random"}}},
            "resource": {"random_id": {"a": {
                "//": {"metadata": {"path": "db/a", "uniqueId": "a"}},
                "byte_length": 8
            }}}
        })
        .to_string();
        let on = DialectsConfig::default();
        let out: Value = serde_json::from_str(&normalize_json_text(&synth, &on).unwrap()).unwrap();
        assert!(out.get("//").is_none());
        assert!(out["resource"]["random_id"]["a"].get("//").is_none());
        assert_eq!(out["resource"]["random_id"]["a"]["byte_length"], json!(8));
        let mut off = DialectsConfig::default();
        off.json_strip_comment_keys = false;
        assert_eq!(normalize_json_text(&synth, &off).unwrap(), synth);
    }

    #[test]
    fn aws_cdk_cloudformation_output_is_refused_with_a_reason() {
        let cfn = json!({"AWSTemplateFormatVersion": "2010-09-09", "Resources": {}}).to_string();
        let e = normalize_json_text(&cfn, &DialectsConfig::default()).unwrap_err();
        assert!(e.to_string().contains("CloudFormationTemplate"));
    }

    #[test]
    fn auto_on_a_bundle_reads_extensions_then_content() {
        let b = Bundle {
            files: [
                ("main.tf".to_string(), b"x".to_vec()),
                ("v.tf".to_string(), b"y".to_vec()),
            ]
            .into(),
            entrypoint: None,
        };
        assert_eq!(detect(&b), Ok(ResolvedDialect::Hcl));
        let b = Bundle::single("main.rb", b"template :x do\nend".to_vec());
        assert_eq!(detect(&b), Ok(ResolvedDialect::Ruby));
        let b = Bundle::single("arch", b"(deflava-architecture x)".to_vec());
        assert_eq!(detect(&b), Ok(ResolvedDialect::Lava));
        let b = Bundle::single("cdk.tf.json", b"{}".to_vec());
        assert_eq!(detect(&b), Ok(ResolvedDialect::Json));
        let b = Bundle {
            files: [
                ("a.rb".to_string(), b"x".to_vec()),
                ("b.tlisp".to_string(), b"y".to_vec()),
            ]
            .into(),
            entrypoint: None,
        };
        assert!(detect(&b).is_err());
    }

    fn bundle(files: &[(&str, &str)], entrypoint: Option<&str>) -> Bundle {
        Bundle {
            files: files
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.as_bytes().to_vec()))
                .collect(),
            entrypoint: entrypoint.map(str::to_string),
        }
    }

    const GO_MOD_TEXT: &str = "module example.com/infra\n\ngo 1.26.0\n";
    const GO_MAIN: &str = "package main\n\nfunc main() {}\n";

    fn go_configured() -> DialectsConfig {
        let mut cfg = DialectsConfig::default();
        cfg.go.backend_url = Some("http://pangea-go-compiler:3000".into());
        cfg
    }

    #[test]
    fn a_go_module_resolves_to_go_by_its_go_mod_or_its_entry() {
        let root = bundle(
            &[
                ("go.mod", GO_MOD_TEXT),
                ("main.go", GO_MAIN),
                ("vendor/modules.txt", ""),
                ("vendor/example.com/lib/lib.go", "package lib"),
            ],
            None,
        );
        assert_eq!(detect(&root), Ok(ResolvedDialect::Go));
        let mut with_entry = root.clone();
        with_entry.entrypoint = Some("main.go".into());
        assert_eq!(detect(&with_entry), Ok(ResolvedDialect::Go));
        let nested = bundle(
            &[
                ("infra/go.mod", GO_MOD_TEXT),
                ("infra/main.go", GO_MAIN),
                ("README.md", "x"),
            ],
            Some("infra"),
        );
        assert_eq!(detect(&nested), Ok(ResolvedDialect::Go));
        let nested_file = bundle(
            &[("infra/go.mod", GO_MOD_TEXT), ("infra/main.go", GO_MAIN)],
            Some("infra/main.go"),
        );
        assert_eq!(detect(&nested_file), Ok(ResolvedDialect::Go));
    }

    #[test]
    fn auto_resolves_every_body_that_predates_go_exactly_as_before() {
        let cases: Vec<(Bundle, Option<ResolvedDialect>)> = vec![
            (
                Bundle::single("main.rb", b"template :x do\nend".to_vec()),
                Some(ResolvedDialect::Ruby),
            ),
            (
                Bundle::single("main.tlisp", b"(deflava-architecture x)".to_vec()),
                Some(ResolvedDialect::Lava),
            ),
            (
                Bundle::single("main.tf.json", b"{}".to_vec()),
                Some(ResolvedDialect::Json),
            ),
            (
                Bundle::single("main.tf", b"resource \"a\" \"b\" {}".to_vec()),
                Some(ResolvedDialect::Hcl),
            ),
            (
                Bundle::single("arch", b"(deflava-architecture x)".to_vec()),
                Some(ResolvedDialect::Lava),
            ),
            (
                Bundle::single("main", b"template :x do\nend".to_vec()),
                Some(ResolvedDialect::Ruby),
            ),
            (
                Bundle::single("main", b"package main\n".to_vec()),
                Some(ResolvedDialect::Ruby),
            ),
            (
                bundle(&[("main.tf", "x"), ("v.tf", "y")], None),
                Some(ResolvedDialect::Hcl),
            ),
            (
                bundle(
                    &[
                        ("main.tf", "x"),
                        ("go.mod", GO_MOD_TEXT),
                        ("main.go", GO_MAIN),
                    ],
                    None,
                ),
                Some(ResolvedDialect::Hcl),
            ),
            (
                bundle(&[("main.rb", "x"), ("helper.go", GO_MAIN)], None),
                Some(ResolvedDialect::Ruby),
            ),
            (
                bundle(&[("a.tf.json", "{}"), ("tool.go", GO_MAIN)], None),
                Some(ResolvedDialect::Hcl),
            ),
            (bundle(&[("a.rb", "x"), ("b.tlisp", "y")], None), None),
            (
                bundle(&[("sub/go.mod", GO_MOD_TEXT), ("main.rb", "x")], None),
                Some(ResolvedDialect::Ruby),
            ),
        ];
        for (b, want) in cases {
            assert_eq!(
                detect(&b).ok(),
                want,
                "{:?}",
                b.files.keys().collect::<Vec<_>>()
            );
        }
        for body in ["package main\n\nfunc main() {}\n", "module x\n\ngo 1.26\n"] {
            assert_eq!(
                resolve_dialect(Dialect::Auto, &Acquired::Text(body.into())),
                Ok(ResolvedDialect::Ruby)
            );
        }
    }

    #[test]
    fn a_git_tree_entry_that_is_a_go_module_directory_resolves_to_go_and_one_with_tf_stays_hcl() {
        let tree = tempfile::tempdir().unwrap();
        let module = tree.path().join("infra");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("go.mod"), GO_MOD_TEXT).unwrap();
        std::fs::write(module.join("main.go"), GO_MAIN).unwrap();
        let at = |entry: &str| Acquired::Tree {
            dir: tree.path().to_path_buf(),
            entry: entry.to_string(),
        };
        assert_eq!(
            resolve_dialect(Dialect::Auto, &at("infra")),
            Ok(ResolvedDialect::Go)
        );
        assert_eq!(
            resolve_dialect(Dialect::Auto, &at("infra/main.go")),
            Ok(ResolvedDialect::Go)
        );
        std::fs::write(module.join("main.tf"), "resource \"a\" \"b\" {}").unwrap();
        assert_eq!(
            resolve_dialect(Dialect::Auto, &at("infra")),
            Ok(ResolvedDialect::Hcl)
        );
        let plain = tree.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            resolve_dialect(Dialect::Auto, &at("plain")),
            Ok(ResolvedDialect::Hcl)
        );
        match lower(
            Dialect::Auto,
            at("infra/main.go"),
            tree.path(),
            1 << 20,
            &go_configured(),
        )
        .unwrap()
        {
            Lowering::Go(m) => {
                assert_eq!(m.entry, "main.go");
                assert!(m.files.contains_key("go.mod") && m.files.contains_key("main.tf"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_go_bundle_lowers_to_its_module_files_relative_to_the_module_root() {
        let b = bundle(
            &[
                ("infra/go.mod", GO_MOD_TEXT),
                ("infra/main.go", GO_MAIN),
                ("infra/vendor/modules.txt", "# x"),
                ("other/main.go", "package other"),
            ],
            Some("infra/main.go"),
        );
        match lower(
            Dialect::Auto,
            Acquired::Bundle(b),
            Path::new("/nonexistent"),
            1 << 20,
            &go_configured(),
        )
        .unwrap()
        {
            Lowering::Go(m) => {
                assert_eq!(m.entry, "main.go");
                assert_eq!(
                    m.files.keys().map(String::as_str).collect::<Vec<_>>(),
                    ["go.mod", "main.go", "vendor/modules.txt"]
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_go_template_without_a_compiler_or_without_a_module_is_refused_with_its_reason() {
        let b = bundle(&[("go.mod", GO_MOD_TEXT), ("main.go", GO_MAIN)], None);
        let e = lower(
            Dialect::Auto,
            Acquired::Bundle(b.clone()),
            Path::new("/nonexistent"),
            1 << 20,
            &DialectsConfig::default(),
        )
        .unwrap_err();
        assert_eq!(e, SourceError::DialectUnconfigured(Dialect::Go));
        let e = lower(
            Dialect::Go,
            Acquired::Text(GO_MAIN.into()),
            Path::new("/nonexistent"),
            1 << 20,
            &go_configured(),
        )
        .unwrap_err();
        assert!(matches!(e, SourceError::Malformed(_)), "{e:?}");
        assert!(e.to_string().contains("module bundle"));
        let no_mod = bundle(&[("main.go", GO_MAIN)], None);
        let e = lower(
            Dialect::Go,
            Acquired::Bundle(no_mod),
            Path::new("/nonexistent"),
            1 << 20,
            &go_configured(),
        )
        .unwrap_err();
        assert!(e.to_string().contains("no go.mod"), "{e}");
    }

    #[test]
    fn the_hcl_twin_of_the_go_example_lowers_to_the_go_example_terraform_json() {
        let hcl = include_str!("../../../examples/go-dialect/hcl/main.tf");
        let expected = include_str!("../../../examples/go-dialect/expected.tf.json");
        let from_hcl = hcl_to_json(&[("main.tf".into(), hcl.into())]).unwrap();
        let from_go: Value = serde_json::from_str(
            &normalize_json_text(expected.trim(), &DialectsConfig::default()).unwrap(),
        )
        .unwrap();
        pretty_assertions::assert_eq!(from_hcl, from_go);
    }

    #[test]
    fn a_disabled_dialect_reached_through_auto_is_refused() {
        let mut cfg = DialectsConfig::default();
        cfg.hcl = false;
        let e = lower(
            Dialect::Auto,
            Acquired::Text("resource \"random_id\" \"a\" {}".into()),
            Path::new("/nonexistent"),
            1024,
            &cfg,
        )
        .unwrap_err();
        assert_eq!(e, SourceError::DialectDisabled(Dialect::Hcl));
    }
}
