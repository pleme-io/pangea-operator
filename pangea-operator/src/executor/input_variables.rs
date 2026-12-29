use std::collections::{BTreeMap, BTreeSet};

pub const REDACTED: &str = "(sensitive value)";

#[derive(Clone, Default)]
pub struct InputVariables {
    pub values: BTreeMap<String, serde_json::Value>,
    pub sensitive: BTreeSet<String>,
    pub optional: BTreeSet<String>,
    pub masked: Vec<serde_json::Value>,
}

impl std::fmt::Debug for InputVariables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputVariables")
            .field("names", &self.values.keys().collect::<Vec<_>>())
            .field("sensitive", &self.sensitive)
            .finish()
    }
}

impl InputVariables {
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn bindable(&self, declared: impl Fn(&str) -> bool) -> BTreeMap<String, serde_json::Value> {
        self.values
            .iter()
            .filter(|(k, _)| !self.optional.contains(*k) || declared(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn fill_optional(&mut self, params: BTreeMap<String, serde_json::Value>) {
        for (k, v) in params {
            if !self.values.contains_key(&k) {
                self.optional.insert(k.clone());
                self.values.insert(k, v);
            }
        }
    }
}

#[cfg(test)]
mod optional_tests {
    use super::*;

    #[test]
    fn a_parameter_binds_only_where_the_body_declares_it_and_never_overrides() {
        let mut iv = InputVariables {
            values: BTreeMap::from([("a".to_string(), serde_json::json!(1))]),
            ..InputVariables::default()
        };
        iv.fill_optional(BTreeMap::from([
            ("a".to_string(), serde_json::json!(9)),
            ("b".to_string(), serde_json::json!(2)),
            ("c".to_string(), serde_json::json!(3)),
        ]));
        let bound = iv.bindable(|k| k != "c");
        assert_eq!(bound.get("a"), Some(&serde_json::json!(1)));
        assert_eq!(bound.get("b"), Some(&serde_json::json!(2)));
        assert!(!bound.contains_key("c"));
        assert!(iv.bindable(|_| false).contains_key("a"));
    }
}

#[derive(Clone, Default)]
pub struct Redactor {
    needles: Vec<String>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("needles", &self.needles.len())
            .finish()
    }
}

impl Redactor {
    pub fn new<'a>(values: impl IntoIterator<Item = &'a serde_json::Value>) -> Self {
        let mut needles: Vec<String> = Vec::new();
        for v in values {
            collect_needles(v, &mut needles);
        }
        needles.sort_by_key(|n| std::cmp::Reverse(n.len()));
        needles.dedup();
        Self { needles }
    }

    pub fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    pub fn value(&self, v: &mut serde_json::Value) {
        if self.is_empty() {
            return;
        }
        match v {
            serde_json::Value::String(s) => {
                if self.needles.iter().any(|n| s.contains(n.as_str())) {
                    *s = REDACTED.to_string();
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(|x| self.value(x)),
            serde_json::Value::Object(map) => map.values_mut().for_each(|x| self.value(x)),
            _ => {}
        }
    }

    pub fn redacted(&self, v: Option<&serde_json::Value>) -> Option<serde_json::Value> {
        v.map(|v| {
            let mut out = v.clone();
            self.value(&mut out);
            out
        })
    }

    pub fn text(&self, s: &str) -> String {
        let mut out = s.to_string();
        for n in &self.needles {
            out = out.replace(n.as_str(), REDACTED);
            let escaped = serde_json::Value::String(n.clone()).to_string();
            let inner = &escaped[1..escaped.len() - 1];
            if inner != n {
                out = out.replace(inner, REDACTED);
            }
        }
        out
    }
}

fn collect_needles(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) if !s.is_empty() => out.push(s.clone()),
        serde_json::Value::Array(items) => items.iter().for_each(|x| collect_needles(x, out)),
        serde_json::Value::Object(map) => map.values().for_each(|x| collect_needles(x, out)),
        _ => {}
    }
}
