use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Clone, Default, PartialEq)]
pub struct SensitiveOutputs(BTreeMap<String, Value>);

impl std::fmt::Debug for SensitiveOutputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SensitiveOutputs")
            .field(&self.0.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl SensitiveOutputs {
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<(String, Value)> for SensitiveOutputs {
    fn from_iter<I: IntoIterator<Item = (String, Value)>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn its_debug_form_names_the_outputs_and_never_their_values() {
        let held: SensitiveOutputs = [("key".to_string(), json!("hunter2"))]
            .into_iter()
            .collect();
        assert_eq!(format!("{held:?}"), "SensitiveOutputs([\"key\"])");
    }
}
