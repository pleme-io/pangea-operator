use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::crd::DriftAction;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Declaration {
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub addresses: BTreeSet<String>,
    #[serde(default)]
    pub non_replaceable: BTreeSet<String>,
}

impl Declaration {
    pub fn from_rendered(rendered: &serde_json::Value, revision: Option<&str>) -> Self {
        let mut addresses = BTreeSet::new();
        let mut non_replaceable = BTreeSet::new();
        if let Some(types) = rendered.get("resource").and_then(serde_json::Value::as_object) {
            for (resource_type, blocks) in types {
                for (name, body) in named_blocks(blocks) {
                    let address = format!("{resource_type}.{name}");
                    if bodies(body).any(marks_non_replaceable) {
                        non_replaceable.insert(address.clone());
                    }
                    addresses.insert(address);
                }
            }
        }
        Self {
            revision: revision.map(str::to_string),
            addresses,
            non_replaceable,
        }
    }

    pub fn declares(&self, address: &str) -> bool {
        self.addresses.contains(declared_address(address))
    }

    pub fn marks_non_replaceable(&self, address: &str) -> bool {
        self.non_replaceable.contains(declared_address(address))
    }
}

fn named_blocks(blocks: &serde_json::Value) -> Vec<(&String, &serde_json::Value)> {
    match blocks {
        serde_json::Value::Object(map) => map.iter().collect(),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(serde_json::Value::as_object)
            .flat_map(|m| m.iter())
            .collect(),
        _ => Vec::new(),
    }
}

fn bodies(value: &serde_json::Value) -> Box<dyn Iterator<Item = &serde_json::Value> + '_> {
    match value {
        serde_json::Value::Array(items) => Box::new(items.iter()),
        other => Box::new(std::iter::once(other)),
    }
}

fn is_true(value: Option<&serde_json::Value>) -> bool {
    matches!(value, Some(serde_json::Value::Bool(true)))
        || matches!(value, Some(serde_json::Value::String(s)) if s == "true")
}

fn marks_non_replaceable(body: &serde_json::Value) -> bool {
    body.get("lifecycle")
        .is_some_and(|l| bodies(l).any(|b| is_true(b.get("prevent_destroy"))))
}

pub fn declared_address(address: &str) -> &str {
    match address.find('[') {
        Some(i) => &address[..i],
        None => address,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NoDeclaration,
    NoBaseline,
    StillDeclared,
    NotInBaseline,
    NonReplaceable,
}

impl Refusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoDeclaration => "no-declaration",
            Self::NoBaseline => "no-baseline",
            Self::StillDeclared => "still-declared",
            Self::NotInBaseline => "not-in-baseline",
            Self::NonReplaceable => "non-replaceable",
        }
    }

    pub fn why(self) -> &'static str {
        match self {
            Self::NoDeclaration => "the current declaration could not be read",
            Self::NoBaseline => "no declaration is recorded for the last successful apply",
            Self::StillDeclared => {
                "the current declaration still declares it (drift, provider-side or state change)"
            }
            Self::NotInBaseline => "the last successfully applied declaration did not declare it",
            Self::NonReplaceable => {
                "its declaration sets lifecycle.prevent_destroy = true"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    AttributedDelete {
        from: Option<String>,
        to: Option<String>,
    },
    Replace,
    Refused(Refusal),
}

pub fn judge(
    action: &str,
    address: &str,
    current: Option<&Declaration>,
    baseline: Option<&Declaration>,
) -> Option<Verdict> {
    match DriftAction::parse_wire(action)? {
        DriftAction::Replace => Some(match current {
            None => Verdict::Refused(Refusal::NoDeclaration),
            Some(c) if c.marks_non_replaceable(address) => Verdict::Refused(Refusal::NonReplaceable),
            Some(_) => Verdict::Replace,
        }),
        DriftAction::Delete => Some(match (current, baseline) {
            (None, _) => Verdict::Refused(Refusal::NoDeclaration),
            (Some(c), _) if c.declares(address) => Verdict::Refused(Refusal::StillDeclared),
            (Some(_), None) => Verdict::Refused(Refusal::NoBaseline),
            (Some(c), Some(b)) if b.declares(address) => Verdict::AttributedDelete {
                from: b.revision.clone(),
                to: c.revision.clone(),
            },
            (Some(_), Some(_)) => Verdict::Refused(Refusal::NotInBaseline),
        }),
        DriftAction::Create | DriftAction::Update => None,
    }
}

pub fn short_revision(revision: Option<&str>) -> String {
    match revision {
        Some(r) if r.len() > 12 => r[..12].to_string(),
        Some(r) => r.to_string(),
        None => "unknown".to_string(),
    }
}

pub const ATTRIBUTED_PREFIX: &str = "<destroy-posture:attributed ";
pub const REFUSED_PREFIX: &str = "<destroy-posture:refused ";
pub const REPLACE_MARK: &str = "<destroy-posture:replace>";

pub fn attributed_mark(from: Option<&str>, to: Option<&str>) -> String {
    format!(
        "{ATTRIBUTED_PREFIX}{} -> {}>",
        short_revision(from),
        short_revision(to)
    )
}

pub fn refused_mark(refusal: Refusal) -> String {
    format!("{REFUSED_PREFIX}{}>", refusal.as_str())
}

pub fn is_refused_mark(matched_policy: Option<&str>) -> bool {
    matched_policy.is_some_and(|m| m.starts_with(REFUSED_PREFIX))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DestroyRefusal {
    pub address: String,
    pub action: String,
    pub reason: String,
}

impl DestroyRefusal {
    pub fn new(address: &str, action: &str, refusal: Refusal) -> Self {
        Self {
            address: address.to_string(),
            action: action.to_string(),
            reason: refusal.as_str().to_string(),
        }
    }
}

pub fn strip_prevent_destroy(rendered: &mut serde_json::Value) -> usize {
    let mut stripped = 0;
    let Some(types) = rendered.get_mut("resource").and_then(serde_json::Value::as_object_mut) else {
        return 0;
    };
    for blocks in types.values_mut() {
        let named: Vec<&mut serde_json::Value> = match blocks {
            serde_json::Value::Object(map) => map.values_mut().collect(),
            serde_json::Value::Array(items) => items
                .iter_mut()
                .filter_map(serde_json::Value::as_object_mut)
                .flat_map(|m| m.values_mut())
                .collect(),
            _ => Vec::new(),
        };
        for body in named {
            let entries: Vec<&mut serde_json::Value> = match body {
                serde_json::Value::Array(items) => items.iter_mut().collect(),
                other => vec![other],
            };
            for entry in entries {
                let Some(obj) = entry.as_object_mut() else { continue };
                let drop_lifecycle = match obj.get_mut("lifecycle") {
                    Some(serde_json::Value::Object(l)) => {
                        stripped += usize::from(l.remove("prevent_destroy").is_some());
                        l.is_empty()
                    }
                    Some(serde_json::Value::Array(ls)) => {
                        for l in ls.iter_mut().filter_map(serde_json::Value::as_object_mut) {
                            stripped += usize::from(l.remove("prevent_destroy").is_some());
                        }
                        ls.retain(|l| l.as_object().map_or(true, |o| !o.is_empty()));
                        ls.is_empty()
                    }
                    _ => false,
                };
                if drop_lifecycle {
                    obj.remove("lifecycle");
                }
            }
        }
    }
    stripped
}

pub fn withholds(refusals: &[DestroyRefusal], address: &str, destructive: bool) -> bool {
    destructive && refusals.iter().any(|r| r.address == address)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rendered(resources: serde_json::Value) -> serde_json::Value {
        json!({ "resource": resources })
    }

    #[test]
    fn a_declaration_lists_every_resource_address_and_the_non_replaceable_ones() {
        let d = Declaration::from_rendered(
            &rendered(json!({
                "github_repository": {
                    "kept": {"name": "kept"},
                    "vault": {"name": "vault", "lifecycle": {"prevent_destroy": true}}
                },
                "aws_db_instance": {"main": {"deletion_protection": true}},
                "aws_s3_bucket": [{"logs": {"lifecycle": [{"prevent_destroy": false}]}}]
            })),
            Some("rev-b"),
        );
        assert_eq!(d.revision.as_deref(), Some("rev-b"));
        assert!(d.declares("github_repository.kept"));
        assert!(d.declares("aws_s3_bucket.logs"));
        assert!(d.declares("github_repository.kept[\"x\"]"));
        assert!(d.marks_non_replaceable("github_repository.vault"));
        assert!(!d.marks_non_replaceable("aws_db_instance.main"));
        assert!(!d.marks_non_replaceable("github_repository.kept"));
        assert!(!d.marks_non_replaceable("aws_s3_bucket.logs"));
    }

    fn decl(rev: &str, addrs: &[&str]) -> Declaration {
        Declaration {
            revision: Some(rev.to_string()),
            addresses: addrs.iter().map(|a| a.to_string()).collect(),
            non_replaceable: BTreeSet::new(),
        }
    }

    #[test]
    fn a_delete_removed_between_the_last_applied_and_current_declaration_is_attributed() {
        let baseline = decl("rev-a", &["github_repository.old", "github_repository.kept"]);
        let current = decl("rev-b", &["github_repository.kept"]);
        assert_eq!(
            judge("delete", "github_repository.old", Some(&current), Some(&baseline)),
            Some(Verdict::AttributedDelete {
                from: Some("rev-a".into()),
                to: Some("rev-b".into())
            })
        );
    }

    #[test]
    fn every_other_delete_is_unattributed() {
        let baseline = decl("rev-a", &["github_repository.kept"]);
        let current = decl("rev-a", &["github_repository.kept"]);
        assert_eq!(
            judge("delete", "github_repository.kept", Some(&current), Some(&baseline)),
            Some(Verdict::Refused(Refusal::StillDeclared))
        );
        assert_eq!(
            judge("delete", "github_repository.stray", Some(&current), Some(&baseline)),
            Some(Verdict::Refused(Refusal::NotInBaseline))
        );
        assert_eq!(
            judge("delete", "github_repository.old", Some(&current), None),
            Some(Verdict::Refused(Refusal::NoBaseline))
        );
        assert_eq!(
            judge("delete", "github_repository.old", None, Some(&baseline)),
            Some(Verdict::Refused(Refusal::NoDeclaration))
        );
    }

    #[test]
    fn a_replace_applies_unless_the_declaration_marks_it_non_replaceable() {
        let mut current = decl("rev-a", &["github_repository.r", "github_repository.vault"]);
        current.non_replaceable.insert("github_repository.vault".into());
        assert_eq!(
            judge("replace", "github_repository.r", Some(&current), None),
            Some(Verdict::Replace)
        );
        assert_eq!(
            judge("replace", "github_repository.vault", Some(&current), None),
            Some(Verdict::Refused(Refusal::NonReplaceable))
        );
        assert_eq!(judge("update", "github_repository.r", Some(&current), None), None);
        assert_eq!(judge("create", "github_repository.r", None, None), None);
    }

    #[test]
    fn prevent_destroy_is_stripped_for_the_executor_and_kept_in_the_declaration() {
        let mut value = rendered(json!({
            "github_repository": {
                "vault": {"name": "vault", "lifecycle": {"prevent_destroy": true}},
                "notes": {"name": "notes", "lifecycle": {"prevent_destroy": true, "ignore_changes": ["topics"]}},
                "plain": {"name": "plain"}
            }
        }));
        let declared = Declaration::from_rendered(&value, None);
        assert_eq!(strip_prevent_destroy(&mut value), 2);
        assert!(value["resource"]["github_repository"]["vault"].get("lifecycle").is_none());
        assert_eq!(
            value["resource"]["github_repository"]["notes"]["lifecycle"],
            json!({"ignore_changes": ["topics"]})
        );
        assert!(declared.marks_non_replaceable("github_repository.vault"));
        assert!(declared.marks_non_replaceable("github_repository.notes"));
    }

    #[test]
    fn a_withheld_entry_is_only_a_destructive_change_at_a_refused_address() {
        let refusals = vec![DestroyRefusal::new("a.b", "delete", Refusal::StillDeclared)];
        assert!(withholds(&refusals, "a.b", true));
        assert!(!withholds(&refusals, "a.b", false));
        assert!(!withholds(&refusals, "a.c", true));
    }
}
