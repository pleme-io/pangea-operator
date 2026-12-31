//! The one contract of the operator's API, generated from the CRD structs.
//!
//! `pangea-operator --generate-api-contract` prints it, and the committed copy is
//! `contracts/operator-api.json`. Whoever serves or uses the API reads that file: REST,
//! GraphQL, MCP, the command line, the OpenAPI document and every client come out of it.
//! So a field added to a struct is in the API with the next generation, everywhere.
//!
//! Numbers, truth values, times and closed sets of words are exposed by themselves. A field
//! that can hold free text is not: it can carry an account name or a secret, so somebody
//! says for each one whether it is `SHOWN` or `KEPT`, and a test fails until they did.
//!
//! An action is declared as data too: what refuses it, and the one patch it makes.

use crate::controller::generation_filter::RECONCILE_REQUESTED_ANNOTATION;
use crate::crd::crd_definitions;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const CONTRACT_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub struct Contract {
    pub name: &'static str,
    pub version: u32,
    pub entities: BTreeMap<String, Entity>,
    pub actions: Vec<Action>,
}

/// One kind of the operator, as rows.
#[derive(Debug, Serialize)]
pub struct Entity {
    pub says: String,
    pub api: String,
    pub plural: String,
    /// More than one of it, as a path or a query names them.
    pub many: String,
    pub namespaced: bool,
    pub fields: BTreeMap<String, Field>,
}

#[derive(Debug, Serialize)]
pub struct Field {
    #[serde(rename = "type")]
    pub kind: FieldType,
    pub path: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub says: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub one_of: Vec<String>,
    /// A list can be asked for one value of it.
    pub filter: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    Text,
    Timestamp,
    Bool,
    Int,
}

#[derive(Debug, Serialize)]
pub struct Action {
    pub name: &'static str,
    pub entity: &'static str,
    pub says: &'static str,
    pub args: BTreeMap<&'static str, &'static str>,
    pub refuses: Vec<Refusal>,
    /// The subresource the patch goes to, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<&'static str>,
    pub writes: Write,
}

#[derive(Debug, Serialize)]
pub struct Refusal {
    pub when: When,
    pub says: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    Absent(&'static [&'static str]),
    Is(&'static [&'static str], bool),
    IsNot(&'static [&'static str], bool),
    /// The field is not what the argument says. The patch holds the object to it as well.
    DiffersFromArg(&'static [&'static str], &'static str),
    /// Something else keeps this object as a file and would put it back.
    DeclaredElsewhere,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Write {
    Arg(&'static [&'static str], &'static str),
    Value(&'static [&'static str], bool),
    /// An annotation with a new mark each time: the time and the caller.
    Mark(&'static str),
}

const TEMPLATE: &str = "infrastructure_template";
const SUSPEND: &[&str] = &["spec", "suspend"];
const PENDING: &[&str] = &["status", "pendingPlanHash"];

pub fn actions() -> Vec<Action> {
    let suspending = |name, says, wanted| {
        Action {
        name,
        entity: TEMPLATE,
        says,
        args: BTreeMap::new(),
        refuses: vec![
            Refusal {
                when: When::DeclaredElsewhere,
                says: "this template is declared elsewhere, which would put it back; change the declaration",
            },
            Refusal {
                when: if wanted {
                    When::Is(SUSPEND, true)
                } else {
                    When::IsNot(SUSPEND, true)
                },
                says: "it already is so",
            },
        ],
        part: None,
        writes: Write::Value(SUSPEND, wanted),
    }
    };
    vec![
        Action {
            name: "approve",
            entity: TEMPLATE,
            says: "Approve the one plan that waits and has this hash.",
            args: BTreeMap::from([(
                "plan_hash",
                "The hash of the plan that waits, as pending_plan_hash shows it.",
            )]),
            refuses: vec![
                Refusal {
                    when: When::Absent(PENDING),
                    says: "no plan waits for approval",
                },
                Refusal {
                    when: When::DiffersFromArg(PENDING, "plan_hash"),
                    says: "another plan waits now; read it before you approve",
                },
            ],
            part: Some("status"),
            writes: Write::Arg(&["status", "approvedPlanHash"], "plan_hash"),
        },
        Action {
            name: "retry",
            entity: TEMPLATE,
            says: "Ask the operator to look at a template again now.",
            args: BTreeMap::new(),
            refuses: vec![Refusal {
                when: When::Is(SUSPEND, true),
                says: "the template is paused; resume it first",
            }],
            part: None,
            writes: Write::Mark(RECONCILE_REQUESTED_ANNOTATION),
        },
        suspending(
            "pause",
            "Stop the operator from working on a template.",
            true,
        ),
        suspending(
            "resume",
            "Let the operator work on a paused template again.",
            false,
        ),
    ]
}

/// Free text that is safe to show: names, revisions and hashes the operator itself makes or
/// checks. `KIND.part.field`.
const SHOWN: &[&str] = &[
    "AmiTest.status.amiRegion",
    "ArchitectureGem.spec.gemName",
    "ArchitectureGem.spec.refreshInterval",
    "ArchitectureGem.spec.version",
    "ArchitectureGem.status.observedVersion",
    "ComplianceBinding.status.complianceHash",
    "ComplianceSchedule.spec.schedule",
    "ComplianceSchedule.status.complianceHash",
    "InfrastructureFlow.spec.pangeaNamespace",
    "InfrastructureTemplate.spec.approvedPlanHash",
    "InfrastructureTemplate.spec.executor",
    "InfrastructureTemplate.spec.pangeaNamespace",
    "InfrastructureTemplate.spec.refreshInterval",
    "InfrastructureTemplate.spec.templateName",
    "InfrastructureTemplate.status.approvedPlanHash",
    "InfrastructureTemplate.status.backend",
    "InfrastructureTemplate.status.compiledRevision",
    "InfrastructureTemplate.status.driftFingerprint",
    "InfrastructureTemplate.status.executor",
    "InfrastructureTemplate.status.lastAppliedRevision",
    "InfrastructureTemplate.status.observedHeadRevision",
    "InfrastructureTemplate.status.observedSpecDigest",
    "InfrastructureTemplate.status.pendingPlanHash",
    "PackerBuild.spec.timeout",
    "PackerBuild.status.amiRegion",
    "PackerBuild.status.buildDuration",
    "PangeaDashboard.spec.folder",
    "PangeaDashboard.status.dashboardUid",
    "PangeaDashboard.status.grafanaDashboardName",
    "PangeaDashboard.status.sourceHash",
    "PangeaNamespace.status.schemaName",
    "ReconciliationLoop.spec.cadence",
];

/// Free text that stays with whoever may read the object in the cluster.
const KEPT: &[&str] = &[
    "AmiTest.spec.testRunnerImage",
    "AmiTest.status.amiId",
    "AmiTest.status.suiteSummary",
    "ComplianceSchedule.spec.runnerImage",
    "ComplianceSchedule.status.controlSummary",
    "InfrastructureFlow.status.lastError",
    "InfrastructureTemplate.status.lastError",
    "InfrastructureTemplate.status.lastEscalationReason",
    "InfrastructureTemplate.status.lastReconcileRequestHandled",
    "InfrastructureTemplate.status.planSummary",
    "InfrastructureTemplate.status.stateKey",
    "OperatorPolicy.spec.globalSuspendReason",
    "PackerBuild.spec.manifestPath",
    "PackerBuild.spec.onError",
    "PackerBuild.status.amiId",
    "PackerBuild.status.errorMessage",
    "PackerBuild.status.packerManifest",
    "PangeaDashboard.spec.message",
    "PangeaDashboard.status.configMapName",
    "PangeaDashboard.status.error",
    "PangeaNamespace.spec.description",
    "PangeaNamespace.status.error",
    "SynthesizerFormat.spec.compileEndpoint",
    "SynthesizerFormat.spec.description",
    "SynthesizerFormat.spec.preamble",
    "SynthesizerFormat.status.error",
    "SynthesizerFormat.status.sectionSummary",
];

/// Free text a list can be asked by, beside the truth values and the closed sets of words.
const FILTERS: &[&str] = &["pangeaNamespace"];

fn snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// The plural of a kind as words, from the one the cluster has without them.
fn many(kind: &str, plural: &str) -> String {
    let one = snake(kind);
    let lower = kind.to_ascii_lowercase();
    let same = lower
        .chars()
        .zip(plural.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let cut = lower.len() - same;
    format!("{}{}", &one[..one.len() - cut], &plural[same..])
}

/// The first sentence of a doc comment.
fn first_sentence(schema: &Value) -> String {
    let text = schema["description"].as_str().unwrap_or_default();
    let line = text
        .split("\n\n")
        .next()
        .unwrap_or_default()
        .replace('\n', " ");
    line.find(". ")
        .map_or(line.clone(), |i| line[..=i].to_string())
        .trim()
        .to_string()
}

fn words(schema: &Value) -> Vec<String> {
    schema["enum"]
        .as_array()
        .map(|all| {
            all.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// What a property is in a row, or none for what has no place in one.
fn field_type(schema: &Value) -> Option<FieldType> {
    match schema["type"].as_str()? {
        "boolean" => Some(FieldType::Bool),
        "integer" => Some(FieldType::Int),
        "string" if schema["format"] == "date-time" => Some(FieldType::Timestamp),
        "string" => Some(FieldType::Text),
        _ => None,
    }
}

fn is_free_text(schema: &Value) -> bool {
    field_type(schema) == Some(FieldType::Text) && words(schema).is_empty()
}

struct Property {
    key: String,
    part: &'static str,
    name: String,
    schema: Value,
}

fn properties(crd: &Value) -> Vec<Property> {
    let kind = crd["spec"]["names"]["kind"].as_str().unwrap_or_default();
    let schema = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"];
    ["spec", "status"]
        .into_iter()
        .flat_map(|part| {
            let all = schema[part]["properties"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            all.into_iter().map(move |(name, schema)| Property {
                key: format!("{kind}.{part}.{name}"),
                part,
                name,
                schema,
            })
        })
        .collect()
}

fn entity(crd: &Value) -> (String, Entity) {
    let names = &crd["spec"]["names"];
    let version = &crd["spec"]["versions"][0];
    let mut fields = BTreeMap::new();
    let all = properties(crd);
    for p in &all {
        let Some(kind) = field_type(&p.schema) else {
            continue;
        };
        if is_free_text(&p.schema) && !SHOWN.contains(&p.key.as_str()) {
            continue;
        }
        // The same name in both halves is two facts: what is wanted, and what is.
        let twice = all.iter().filter(|o| o.name == p.name).count() > 1;
        let name = if twice {
            format!("{}_{}", p.part, snake(&p.name))
        } else {
            snake(&p.name)
        };
        fields.insert(
            name,
            Field {
                kind,
                path: vec![p.part.into(), p.name.clone()],
                says: first_sentence(&p.schema),
                one_of: words(&p.schema),
                filter: kind == FieldType::Bool
                    || !words(&p.schema).is_empty()
                    || FILTERS.contains(&p.name.as_str()),
            },
        );
    }
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    (
        snake(&text(&names["kind"])),
        Entity {
            says: first_sentence(&version["schema"]["openAPIV3Schema"]),
            api: format!(
                "/apis/{}/{}",
                text(&crd["spec"]["group"]),
                text(&version["name"])
            ),
            plural: text(&names["plural"]),
            many: many(&text(&names["kind"]), &text(&names["plural"])),
            namespaced: crd["spec"]["scope"] == "Namespaced",
            fields,
        },
    )
}

fn definitions() -> Vec<Value> {
    crd_definitions().iter().map(|c| json!(c)).collect()
}

pub fn contract() -> Contract {
    Contract {
        name: "pangea-operator",
        version: CONTRACT_VERSION,
        entities: definitions().iter().map(entity).collect(),
        actions: actions(),
    }
}

pub fn generate_api_contract() -> String {
    let mut text = serde_json::to_string_pretty(&contract()).expect("a contract serializes");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_free_text_field_is_decided_once() {
        let free: BTreeSet<String> = definitions()
            .iter()
            .flat_map(properties)
            .filter(|p| is_free_text(&p.schema))
            .map(|p| p.key)
            .collect();
        let decided: Vec<&str> = SHOWN.iter().chain(KEPT).copied().collect();
        let open: Vec<_> = free
            .iter()
            .filter(|k| !decided.contains(&k.as_str()))
            .collect();
        assert!(
            open.is_empty(),
            "these fields can hold free text; put each in SHOWN or in KEPT: {open:#?}"
        );
        let once: BTreeSet<&str> = decided.iter().copied().collect();
        assert_eq!(
            once.len(),
            decided.len(),
            "a field stands in both lists or twice"
        );
        let gone: Vec<_> = once.iter().filter(|k| !free.contains(**k)).collect();
        assert!(
            gone.is_empty(),
            "no such free-text field any more: {gone:?}"
        );
    }

    #[test]
    fn what_is_kept_is_in_no_entity() {
        let shown: BTreeSet<String> = definitions()
            .iter()
            .flat_map(|crd| {
                let kind = crd["spec"]["names"]["kind"].as_str().unwrap().to_string();
                let (_, e) = entity(crd);
                e.fields
                    .into_values()
                    .map(move |f| format!("{kind}.{}", f.path.join(".")))
            })
            .collect();
        for kept in KEPT {
            assert!(!shown.contains(*kept), "{kept} is served");
        }
        assert!(SHOWN.iter().all(|s| shown.contains(*s)));
    }

    #[test]
    fn a_field_has_the_type_and_the_words_of_its_struct() {
        let c = contract();
        let t = &c.entities[TEMPLATE].fields;
        assert_eq!(t["suspend"].kind, FieldType::Bool);
        assert_eq!(t["failure_count"].kind, FieldType::Int);
        assert_eq!(t["last_applied_at"].kind, FieldType::Timestamp);
        assert!(t["phase"].one_of.iter().any(|w| w == "Ready"));
        assert_eq!(t["pending_plan_hash"].path, ["status", "pendingPlanHash"]);
        assert!(t.contains_key("spec_approved_plan_hash"));
        assert!(t.contains_key("status_approved_plan_hash"));
        assert!(!t.contains_key("last_error") && !t.contains_key("outputs"));
        assert_eq!(c.entities["operator_policy"].many, "operator_policies");
        assert_eq!(c.entities[TEMPLATE].many, "infrastructure_templates");
        assert_eq!(c.entities.len(), crd_definitions().len());
    }

    #[test]
    fn every_action_speaks_of_fields_that_are_there() {
        let c = contract();
        let field = |entity: &str, path: &[&str]| {
            c.entities[entity]
                .fields
                .values()
                .find(|f| f.path == path)
                .unwrap_or_else(|| panic!("{entity} has no {path:?}"))
                .kind
        };
        let mut names = BTreeSet::new();
        for a in &c.actions {
            assert!(names.insert((a.entity, a.name)), "{} twice", a.name);
            assert!(c.entities[a.entity].namespaced);
            for r in &a.refuses {
                match &r.when {
                    When::Absent(p) => {
                        field(a.entity, p);
                    }
                    When::Is(p, _) | When::IsNot(p, _) => {
                        assert_eq!(field(a.entity, p), FieldType::Bool);
                    }
                    When::DiffersFromArg(p, arg) => {
                        assert_eq!(field(a.entity, p), FieldType::Text);
                        assert!(a.args.contains_key(arg));
                    }
                    When::DeclaredElsewhere => {}
                }
            }
            let part = match &a.writes {
                Write::Arg(p, arg) => {
                    assert_eq!(field(a.entity, p), FieldType::Text);
                    assert!(a.args.contains_key(arg));
                    Some(p[0])
                }
                Write::Value(p, _) => {
                    assert_eq!(field(a.entity, p), FieldType::Bool);
                    Some(p[0])
                }
                Write::Mark(_) => None,
            };
            assert_eq!(a.part, part.filter(|p| *p == "status"), "{}", a.name);
        }
    }

    #[test]
    fn the_committed_contract_is_the_generated_one() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../contracts/operator-api.json"
        );
        assert!(
            std::fs::read_to_string(path).unwrap_or_default() == generate_api_contract(),
            "write it again: pangea-operator --generate-api-contract > contracts/operator-api.json"
        );
    }
}
