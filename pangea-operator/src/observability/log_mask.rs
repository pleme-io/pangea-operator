use std::collections::BTreeSet;
use std::sync::{PoisonError, RwLock};

use serde_json::Value;

use crate::executor::input_variables::Redactor;

pub const MIN_LEN: usize = 6;

static VALUES: RwLock<BTreeSet<String>> = RwLock::new(BTreeSet::new());

pub fn add(values: &[Value]) {
    let known = VALUES.read().unwrap_or_else(PoisonError::into_inner);
    let new: Vec<String> = values
        .iter()
        .filter_map(Value::as_str)
        .filter(|v| v.len() >= MIN_LEN && !known.contains(*v))
        .map(str::to_string)
        .collect();
    drop(known);
    if !new.is_empty() {
        VALUES
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(new);
    }
}

#[must_use]
pub fn masked(record: &[u8]) -> Option<Vec<u8>> {
    let known = VALUES.read().unwrap_or_else(PoisonError::into_inner);
    if known.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(record);
    let hits: Vec<Value> = known
        .iter()
        .filter(|v| text.contains(v.as_str()))
        .map(|v| Value::String(v.clone()))
        .collect();
    (!hits.is_empty()).then(|| Redactor::new(&hits).text(&text).into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_known_value_is_masked_and_every_other_record_is_left_alone() {
        add(&[json!("log-mask-value-1"), json!("tiny"), json!(7)]);
        let out = masked(b"denied for log-mask-value-1, tiny").unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("log-mask-value-1"), "{out}");
        assert!(
            out.ends_with(", tiny"),
            "a short value would mask everything"
        );
        assert_eq!(masked(b"an ordinary record"), None);
    }
}
