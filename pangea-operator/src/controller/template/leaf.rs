use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kube::runtime::events::EventType;
use kube::ResourceExt;
use pangea_leaf::address::AddressError;
use pangea_leaf::admission::{
    decide_with, skip_declaration, Admission, AdmissionMode, Fix, SKIP_LEAF_ANNOTATION,
};
use pangea_leaf::classify::{classify, Classification};
use pangea_leaf::ratchet::{next_status, CycleWindow, LeafStatus};
use pangea_leaf::schedule::{blocked_by, inputs_digest, Upstream};
use pangea_leaf::sources::normalize_address;
use tracing::warn;

use crate::config::LeafConfig;
use crate::controller::template::events::record_event;
use crate::controller::ControllerState;

use crate::crd::{InfrastructureTemplate, InfrastructureTemplateStatus, WorkspaceCatalog};
use crate::executor::cycle_artifact::CycleArtifact;
use crate::executor::Plan;

static SETTINGS: Mutex<Option<LeafConfig>> = Mutex::new(None);
static WINDOWS: Mutex<BTreeMap<String, CycleWindow>> = Mutex::new(BTreeMap::new());

pub fn configure(cfg: &LeafConfig) {
    *SETTINGS.lock().expect("leaf settings mutex poisoned") = Some(cfg.clone());
}

#[must_use]
pub fn settings() -> LeafConfig {
    SETTINGS
        .lock()
        .expect("leaf settings mutex poisoned")
        .clone()
        .unwrap_or_default()
}

pub const MIN_SAMPLES: usize = 5;

fn observe_cycle(key: &str, ms: u64) -> Option<u64> {
    let mut windows = WINDOWS.lock().expect("leaf windows mutex poisoned");
    let w = windows.entry(key.to_string()).or_default();
    w.push(ms);
    if w.samples_ms.len() < MIN_SAMPLES {
        return None;
    }
    w.p95_ms()
}

#[must_use]
pub fn never_reconciled(status: Option<&InfrastructureTemplateStatus>) -> bool {
    status.map_or(true, |s| s.cycle_count == 0 && s.last_applied_at.is_none())
}

#[must_use]
pub fn plan_addresses(
    raw_show_json: &str,
    artifact: Option<&CycleArtifact>,
) -> Option<Vec<String>> {
    if !raw_show_json.is_empty() {
        let plan = Plan::from_json(raw_show_json).ok()?;
        return Some(
            plan.resource_changes
                .iter()
                .map(|c| c.address.clone())
                .collect(),
        );
    }
    let art = artifact?;
    art.resource_changes
        .iter()
        .map(|c| normalize_address(&c.address).ok())
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Assessment {
    pub classification: Classification,
    pub admission: Admission,
}

pub fn assess(
    template: &InfrastructureTemplate,
    mode: AdmissionMode,
    addresses: &[String],
    cycle_p95_ms: Option<u64>,
    budget_ms: Option<u64>,
) -> Result<Assessment, AddressError> {
    assess_with(template, mode, true, addresses, cycle_p95_ms, budget_ms)
}

pub fn assess_with(
    template: &InfrastructureTemplate,
    mode: AdmissionMode,
    catalog_addresses: bool,
    addresses: &[String],
    cycle_p95_ms: Option<u64>,
    budget_ms: Option<u64>,
) -> Result<Assessment, AddressError> {
    let classification = classify(
        addresses.iter().map(String::as_str),
        cycle_p95_ms,
        budget_ms,
    )?;
    let annotation = template
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(SKIP_LEAF_ANNOTATION))
        .map(String::as_str);
    let fix = Fix {
        workspace: Some(
            template
                .metadata
                .labels
                .as_ref()
                .and_then(|l| {
                    l.get(crate::controller::workspace_catalog_controller::WORKSPACE_LABEL)
                })
                .cloned()
                .unwrap_or_else(|| template.name_any()),
        ),
        draft: (mode == AdmissionMode::Generate).then(|| draft_entry(template)),
    };
    let declared = catalog_addresses
        .then(|| catalog_leaf_admission(template, addresses))
        .flatten();
    let admission = match declared {
        Some(declared) => declared,
        None => decide_with(
            mode,
            never_reconciled(template.status.as_ref()),
            &classification,
            &skip_declaration(annotation),
            &fix,
        ),
    };
    Ok(Assessment {
        classification,
        admission,
    })
}

#[must_use]
pub fn declared_leaf_addresses(template: &InfrastructureTemplate) -> Vec<String> {
    template
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(LEAF_ADDRESSES_ANNOTATION))
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn catalog_leaf_admission(
    template: &InfrastructureTemplate,
    addresses: &[String],
) -> Option<Admission> {
    if !matches!(membership(template, true), Membership::Leaf { .. }) && !awaits_adoption(template)
    {
        return None;
    }
    let declared = declared_leaf_addresses(template);
    if declared.is_empty() {
        return None;
    }
    let undeclared: Vec<&str> = addresses
        .iter()
        .filter(|a| !declared.iter().any(|d| d == *a))
        .map(String::as_str)
        .collect();
    Some(if undeclared.is_empty() {
        Admission::Admit
    } else {
        Admission::Refuse(format!(
            "catalog leaf `{}` plans addresses its catalog does not declare in {}: {}",
            template.name_any(),
            LEAF_ADDRESSES_ANNOTATION,
            undeclared.join(", ")
        ))
    })
}

fn collection_guess(template: &InfrastructureTemplate) -> Option<(String, String)> {
    let vars = template.spec.variables.as_ref()?;
    let (name, rows) = vars
        .iter()
        .filter_map(|(k, v)| v.as_array().map(|a| (k, a)))
        .max_by_key(|(_, a)| a.len())?;
    let first = rows.first()?.as_object()?;
    let field = ["slug", "name", "key", "id"]
        .into_iter()
        .find(|f| first.get(*f).is_some_and(serde_json::Value::is_string))
        .or_else(|| {
            first
                .iter()
                .find(|(_, v)| v.is_string())
                .map(|(k, _)| k.as_str())
        })?;
    Some((name.clone(), field.to_string()))
}

#[must_use]
pub fn draft_entry(template: &InfrastructureTemplate) -> String {
    let name = template.name_any();
    let (collection, key) =
        collection_guess(template).unwrap_or_else(|| ("<collection>".into(), "<key>".into()));
    let dialect = serde_json::to_value(&template.spec.dialect)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "auto".into());
    let architecture = template
        .spec
        .template_name
        .clone()
        .unwrap_or_else(|| name.clone());
    let credentials: Vec<String> = template
        .spec
        .provider_credentials
        .as_ref()
        .and_then(|c| serde_json::to_value(c).ok())
        .and_then(|v| v.as_object().cloned())
        .map(|m| {
            m.iter()
                .map(|(provider, v)| {
                    let secret = v
                        .pointer("/secretRef/name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("<secret>");
                    [provider.as_str(), "(\"", secret, "\")"].concat()
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = String::new();
    out.push_str("leaves(\"");
    out.push_str(&name);
    out.push_str("\",\n  from: data(\"<source>\", :");
    out.push_str(&collection);
    out.push_str("), key: :");
    out.push_str(&key);
    out.push_str(",\n  architecture: ");
    out.push_str(&dialect);
    out.push_str("(\"");
    out.push_str(&architecture);
    out.push_str("\"),\n  namespace: \"");
    out.push_str(&template.spec.pangea_namespace);
    out.push('"');
    if !credentials.is_empty() {
        out.push_str(", credentials: ");
        out.push_str(&credentials.join(", "));
    }
    out.push_str(",\n  policy: {destroyProtection: ");
    out.push_str(if template.spec.destroy_protection {
        "true"
    } else {
        "false"
    });
    out.push_str("})");
    out
}

const CATALOG_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
pub struct CatalogView {
    pub max_concurrent_leaves: Option<u32>,
    pub variables: Option<serde_json::Value>,
}

static CATALOGS: Mutex<BTreeMap<String, (Instant, CatalogView)>> = Mutex::new(BTreeMap::new());

pub async fn catalog_view(
    state: &ControllerState,
    template: &InfrastructureTemplate,
) -> CatalogView {
    let Some(name) = template
        .metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(crate::controller::workspace_catalog_controller::WORKSPACE_LABEL))
    else {
        return CatalogView::default();
    };
    if let Some((at, v)) = CATALOGS
        .lock()
        .expect("leaf catalog mutex poisoned")
        .get(name)
    {
        if at.elapsed() < CATALOG_TTL {
            return v.clone();
        }
    }
    let api: kube::Api<WorkspaceCatalog> = kube::Api::all(state.client.clone());
    let view = match api.get_opt(name).await {
        Ok(Some(wsc)) => CatalogView {
            max_concurrent_leaves: wsc.spec.max_concurrent_leaves,
            variables: wsc
                .spec
                .variables
                .as_ref()
                .and_then(|v| serde_json::to_value(v).ok()),
        },
        Ok(None) => CatalogView::default(),
        Err(e) => {
            warn!(error = %e, catalog = %name, "WorkspaceCatalog lookup failed; leaf cap unset");
            return CatalogView::default();
        }
    };
    CATALOGS
        .lock()
        .expect("leaf catalog mutex poisoned")
        .insert(name.clone(), (Instant::now(), view.clone()));
    view
}

const SIBLINGS_TTL: Duration = Duration::from_secs(60);

static SIBLINGS: Mutex<BTreeMap<String, (Instant, Vec<String>)>> = Mutex::new(BTreeMap::new());

#[must_use]
pub fn drift_lane(template: &InfrastructureTemplate) -> Option<pangea_leaf::admit::Share> {
    if !matches!(membership(template, true), Membership::Leaf { .. }) {
        return None;
    }
    Some(settings().drift_share).filter(|s| s.permille() > 0)
}

async fn sibling_names(state: &ControllerState, catalog: &str) -> Vec<String> {
    if let Some((at, names)) = SIBLINGS
        .lock()
        .expect("leaf siblings mutex poisoned")
        .get(catalog)
    {
        if at.elapsed() < SIBLINGS_TTL {
            return names.clone();
        }
    }
    let api: kube::Api<InfrastructureTemplate> = kube::Api::all(state.client.clone());
    let selector = [
        crate::controller::workspace_catalog_controller::WORKSPACE_LABEL,
        catalog,
    ]
    .join("=");
    let names: Vec<String> = match api
        .list_metadata(&kube::api::ListParams::default().labels(&selector))
        .await
    {
        Ok(list) => list.items.iter().map(ResourceExt::name_any).collect(),
        Err(e) => {
            warn!(error = %e, %catalog, "leaf siblings could not be listed; drift placed alone");
            return Vec::new();
        }
    };
    SIBLINGS
        .lock()
        .expect("leaf siblings mutex poisoned")
        .insert(catalog.to_string(), (Instant::now(), names.clone()));
    names
}

pub async fn drift_wait(
    state: &ControllerState,
    template: &InfrastructureTemplate,
    interval: Duration,
) -> Duration {
    let Membership::Leaf { catalog } = membership(template, true) else {
        return Duration::ZERO;
    };
    let siblings = sibling_names(state, &catalog).await;
    let now = chrono::Utc::now();
    let last = template
        .status
        .as_ref()
        .and_then(|s| s.last_drift_check_at)
        .and_then(|t| u64::try_from(t.timestamp()).ok());
    let leaf = pangea_leaf::drift::DriftLeaf {
        name: template.name_any(),
        last_check: last,
    };
    let secs = crate::leaf_engine::engine().drift_wait(
        &leaf,
        &siblings,
        u64::try_from(now.timestamp()).unwrap_or(0),
        interval.as_secs().max(1),
    );
    Duration::from_secs(secs)
}

#[must_use]
pub fn settled_requeue(
    next_slot_in: Option<Duration>,
    interval: Duration,
    to_slot: bool,
) -> Duration {
    match next_slot_in {
        Some(wait) if to_slot && !wait.is_zero() => wait.min(interval),
        _ => interval,
    }
}

pub async fn drift_requeue_after_check(
    state: &ControllerState,
    template: &InfrastructureTemplate,
    interval: Duration,
) -> Duration {
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0);
    drift_requeue_with(
        template,
        interval,
        settings().drift_to_slot,
        now,
        |catalog| async move { sibling_names(state, &catalog).await },
    )
    .await
}

pub async fn drift_requeue_with<F, Fut>(
    template: &InfrastructureTemplate,
    interval: Duration,
    to_slot: bool,
    now: u64,
    siblings: F,
) -> Duration
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Vec<String>>,
{
    if !to_slot || drift_lane(template).is_none() {
        return interval;
    }
    let Membership::Leaf { catalog } = membership(template, true) else {
        return interval;
    };
    let names = siblings(catalog).await;
    let next = crate::leaf_engine::engine().drift_wait(
        &pangea_leaf::drift::DriftLeaf {
            name: template.name_any(),
            last_check: Some(now),
        },
        &names,
        now,
        interval.as_secs().max(1),
    );
    settled_requeue(Some(Duration::from_secs(next)), interval, to_slot)
}

#[must_use]
pub fn digest_of(
    template: &InfrastructureTemplate,
    catalog_variables: Option<&serde_json::Value>,
) -> String {
    let vars = template
        .spec
        .variables
        .as_ref()
        .and_then(|v| serde_json::to_value(v).ok());
    let refs = template
        .spec
        .variable_refs
        .as_ref()
        .and_then(|v| serde_json::to_value(v).ok());
    inputs_digest(catalog_variables, vars.as_ref(), refs.as_ref())
}

pub const LEAF_CATALOG_MISSING: &str = "LeafCatalogMissing";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Membership {
    Standalone,
    Leaf { catalog: String },
    Orphan { catalog: String },
}

#[must_use]
pub fn membership(template: &InfrastructureTemplate, catalog_found: bool) -> Membership {
    let Some(catalog) = template
        .metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(crate::controller::workspace_catalog_controller::WORKSPACE_LABEL))
    else {
        return Membership::Standalone;
    };
    let owned = template
        .metadata
        .owner_references
        .as_ref()
        .is_some_and(|o| {
            o.iter()
                .any(|r| r.kind == "WorkspaceCatalog" && &r.name == catalog)
        });
    if !owned && !(template.spec.lifecycle.is_persistent() && catalog_found) {
        return Membership::Standalone;
    }
    if catalog_found {
        Membership::Leaf {
            catalog: catalog.clone(),
        }
    } else {
        Membership::Orphan {
            catalog: catalog.clone(),
        }
    }
}

pub const MIGRATE_FROM_ANNOTATION: &str = "pangea.pleme.io/migrate-from";
pub use pangea_leaf::slice::LEAF_ADDRESSES_ANNOTATION;
pub const LEAF_MIGRATION_CONDITION: &str = "LeafMigration";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationStep {
    NotDeclared,
    Off,
    Done,
    Wait(String),
    Refuse(String),
    Run {
        fat: String,
        pangea_namespace: String,
        leaves: Vec<pangea_leaf::migrate::LeafClaim>,
    },
}

#[must_use]
pub fn migrate_from(catalog: &WorkspaceCatalog) -> Option<(Option<String>, String)> {
    let raw = catalog
        .metadata
        .annotations
        .as_ref()?
        .get(MIGRATE_FROM_ANNOTATION)?
        .trim();
    if raw.is_empty() {
        return None;
    }
    Some(match raw.split_once('/') {
        Some((ns, name)) => (Some(ns.to_string()), name.to_string()),
        None => (None, raw.to_string()),
    })
}

#[must_use]
pub fn migration_done(catalog: &WorkspaceCatalog) -> bool {
    catalog.status.as_ref().is_some_and(|s| {
        s.conditions
            .iter()
            .any(|c| c.condition_type == LEAF_MIGRATION_CONDITION && c.status == "True")
    })
}

#[must_use]
pub fn held_for_migration(catalog: &WorkspaceCatalog) -> bool {
    migrate_from(catalog).is_some() && !migration_done(catalog)
}

#[must_use]
pub fn migration_step(
    catalog: &WorkspaceCatalog,
    switch: bool,
    fat: Option<&InfrastructureTemplate>,
    templates: &[InfrastructureTemplate],
) -> MigrationStep {
    let Some((_, fat_name)) = migrate_from(catalog) else {
        return MigrationStep::NotDeclared;
    };
    if migration_done(catalog) {
        return MigrationStep::Done;
    }
    if !switch {
        return MigrationStep::Off;
    }
    let Some(fat) = fat else {
        return MigrationStep::Refuse(format!("fat template `{fat_name}` does not exist"));
    };
    if !fat.spec.suspend {
        return MigrationStep::Wait(format!(
            "fat template `{fat_name}` is not suspended; suspend it so it stops applying before its state moves"
        ));
    }
    let leaves: Vec<&InfrastructureTemplate> = templates
        .iter()
        .filter(|t| matches!(membership(t, true), Membership::Leaf { .. }))
        .collect();
    if leaves.is_empty() {
        return MigrationStep::Wait("no declared leaf exists yet".into());
    }
    let mut out = Vec::with_capacity(leaves.len());
    for l in leaves {
        if l.spec.pangea_namespace != fat.spec.pangea_namespace {
            return MigrationStep::Refuse(format!(
                "leaf `{}` is in pangeaNamespace `{}`, the fat template in `{}`",
                l.name_any(),
                l.spec.pangea_namespace,
                fat.spec.pangea_namespace
            ));
        }
        let Some(key) = l
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(pangea_leaf::slice::LEAF_KEY_ANNOTATION))
        else {
            return MigrationStep::Refuse(format!(
                "leaf `{}` has no {} annotation",
                l.name_any(),
                pangea_leaf::slice::LEAF_KEY_ANNOTATION
            ));
        };
        let addresses = declared_leaf_addresses(l);
        out.push(pangea_leaf::migrate::LeafClaim {
            leaf: l.name_any(),
            key: key.clone(),
            addresses,
        });
    }
    MigrationStep::Run {
        fat: fat.name_any(),
        pangea_namespace: fat.spec.pangea_namespace.clone(),
        leaves: out,
    }
}

#[must_use]
pub fn awaits_adoption(template: &InfrastructureTemplate) -> bool {
    let labelled = template
        .metadata
        .labels
        .as_ref()
        .is_some_and(|l| l.contains_key(crate::controller::workspace_catalog_controller::WORKSPACE_LABEL));
    let keyed = template
        .metadata
        .annotations
        .as_ref()
        .is_some_and(|a| a.contains_key(pangea_leaf::slice::LEAF_KEY_ANNOTATION));
    labelled && keyed && matches!(membership(template, true), Membership::Standalone)
}

#[must_use]
pub fn adoption_patches(
    catalog: &WorkspaceCatalog,
    templates: &[InfrastructureTemplate],
) -> Vec<(String, String, serde_json::Value)> {
    let Some(uid) = catalog.metadata.uid.clone() else {
        return Vec::new();
    };
    let name = catalog.name_any();
    templates
        .iter()
        .filter(|t| {
            t.metadata.labels.as_ref().and_then(|l| {
                l.get(crate::controller::workspace_catalog_controller::WORKSPACE_LABEL)
            }) == Some(&name)
        })
        .filter(|t| awaits_adoption(t))
        .map(|t| {
            let mut owners: Vec<serde_json::Value> = t
                .metadata
                .owner_references
                .iter()
                .flatten()
                .map(|o| serde_json::to_value(o).unwrap_or_default())
                .collect();
            owners.insert(
                0,
                serde_json::json!({
                    "apiVersion": "pangea.pleme.io/v1alpha1",
                    "kind": "WorkspaceCatalog",
                    "name": name,
                    "uid": uid,
                    "controller": false,
                    "blockOwnerDeletion": false
                }),
            );
            (
                t.namespace().unwrap_or_default(),
                t.name_any(),
                serde_json::json!({"metadata": {"ownerReferences": owners}}),
            )
        })
        .collect()
}

#[must_use]
pub fn release_patches(
    catalog: &WorkspaceCatalog,
    templates: &[InfrastructureTemplate],
) -> Vec<(String, String, serde_json::Value)> {
    let name = catalog.name_any();
    templates
        .iter()
        .filter(|t| t.spec.lifecycle.is_persistent())
        .filter_map(|t| {
            let owners = t.metadata.owner_references.as_ref()?;
            let held = owners
                .iter()
                .any(|o| o.kind == "WorkspaceCatalog" && o.name == name);
            if !held {
                return None;
            }
            let kept: Vec<serde_json::Value> = owners
                .iter()
                .filter(|o| !(o.kind == "WorkspaceCatalog" && o.name == name))
                .map(|o| serde_json::to_value(o).unwrap_or_default())
                .collect();
            Some((
                t.namespace().unwrap_or_default(),
                t.name_any(),
                serde_json::json!({"metadata": {"ownerReferences": kept}}),
            ))
        })
        .collect()
}

fn first_line(s: &str) -> String {
    s.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect()
}

#[must_use]
pub fn leaf_view(t: &InfrastructureTemplate) -> pangea_leaf::rollup::LeafView {
    use crate::crd::Phase;
    use pangea_leaf::rollup::{LeafState, LeafView};
    let status = t.status.as_ref();
    let since = status
        .and_then(|s| s.phase_entered_at)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let stall = status
        .and_then(|s| s.pass.as_ref())
        .and_then(|p| p.stall.as_ref())
        .map(|st| {
            serde_json::to_value(st)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| format!("{st:?}"))
        });
    let phase = status.and_then(|s| s.phase).unwrap_or(Phase::Pending);
    let limited = status
        .and_then(|s| s.rate_limited_until)
        .filter(|until| *until > chrono::Utc::now())
        .map(|until| until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let state = match (phase, stall) {
        (Phase::Failed | Phase::CompileBlocked | Phase::Refused, _) if limited.is_none() => LeafState::Failed {
            reason: status
                .and_then(|s| s.last_error.as_deref())
                .map(first_line)
                .unwrap_or_else(|| phase.to_string()),
            since,
        },
        _ if limited.is_some() => LeafState::RateLimited {
            until: limited.clone().unwrap_or_default(),
        },
        (_, Some(state)) => LeafState::Stalled { state, since },
        (Phase::Ready, None) => LeafState::Ready,
        (Phase::Applying | Phase::Destroying, None) => LeafState::Applying,
        _ => LeafState::Planning,
    };
    let upstreams = t
        .spec
        .variable_refs
        .as_ref()
        .map(|r| {
            let mut v: Vec<String> = r.values().map(|x| x.template_ref.name.clone()).collect();
            v.sort();
            v.dedup();
            v
        })
        .unwrap_or_default();
    LeafView {
        name: t.name_any(),
        state,
        upstreams,
    }
}

#[must_use]
pub fn leaf_views(templates: &[InfrastructureTemplate]) -> Vec<pangea_leaf::rollup::LeafView> {
    templates
        .iter()
        .filter(|t| matches!(membership(t, true), Membership::Leaf { .. }))
        .map(leaf_view)
        .collect()
}

static HELD: Mutex<BTreeMap<String, BTreeMap<String, pangea_leaf::rollup::Held>>> =
    Mutex::new(BTreeMap::new());

#[must_use]
pub fn leaf_transitions(
    catalog: &WorkspaceCatalog,
    views: &[pangea_leaf::rollup::LeafView],
) -> Vec<pangea_leaf::rollup::Transition> {
    let name = catalog.name_any();
    let mut held = HELD.lock().expect("leaf held mutex poisoned");
    let prev = held.remove(&name).unwrap_or_else(|| {
        catalog
            .status
            .as_ref()
            .and_then(|s| s.leaves.as_ref())
            .map(pangea_leaf::rollup::seed)
            .unwrap_or_default()
    });
    let out = crate::leaf_engine::engine().transitions(&prev, views);
    held.insert(name, pangea_leaf::rollup::held(views));
    out
}

#[must_use]
pub fn catalog_rollup(
    templates: &[InfrastructureTemplate],
) -> Option<pangea_leaf::rollup::LeavesRollup> {
    let views = leaf_views(templates);
    if views.is_empty() {
        return None;
    }
    Some(crate::leaf_engine::engine().judge(&views, pangea_leaf::rollup::NAME_CAP))
}

pub fn isolate_slice(
    template: &InfrastructureTemplate,
    variables: &mut BTreeMap<String, serde_json::Value>,
) -> Result<(), pangea_leaf::slice::SliceError> {
    let Some(contract) = template
        .metadata
        .annotations
        .as_ref()
        .and_then(pangea_leaf::slice::SliceContract::from_annotations)
    else {
        return Ok(());
    };
    let own = template.spec.variables.clone().unwrap_or_default();
    pangea_leaf::slice::isolate(variables, &own, &contract)
}

pub async fn blocked_upstreams(
    state: &ControllerState,
    template: &InfrastructureTemplate,
    applying: bool,
) -> Vec<String> {
    let Some(refs) = template
        .spec
        .variable_refs
        .as_ref()
        .filter(|r| !r.is_empty())
    else {
        return Vec::new();
    };
    let own_ns = template.namespace().unwrap_or_default();
    let mut upstreams = Vec::new();
    let mut ready = BTreeSet::new();
    let mut missing = BTreeSet::new();
    for r in refs.values() {
        let name = r.template_ref.name.clone();
        let ns = r
            .template_ref
            .namespace
            .clone()
            .unwrap_or_else(|| own_ns.clone());
        let api: kube::Api<InfrastructureTemplate> =
            kube::Api::namespaced(state.client.clone(), &ns);
        let has_output = match api.get_opt(&name).await {
            Ok(Some(up)) => up
                .status
                .as_ref()
                .and_then(|s| s.outputs.as_ref())
                .is_some_and(|o| o.contains_key(&r.output_key)),
            _ => false,
        };
        if has_output {
            ready.insert(name.clone());
        } else {
            missing.insert(name.clone());
        }
        upstreams.push(Upstream {
            template: name,
            has_mock: r.mock_output.is_some(),
        });
    }
    ready.retain(|n| !missing.contains(n));
    blocked_by(&template.name_any(), &upstreams, &ready, applying)
}

pub enum Judgement {
    Admitted,
    Refused(String),
}

fn skip_reason_of(admission: &Admission) -> Option<String> {
    match admission {
        Admission::AdmitSkipped(r) => Some(r.as_str().to_string()),
        _ => None,
    }
}

#[must_use]
pub fn parse_status_kb(status: &str, field: &str) -> Option<u64> {
    status.lines().find_map(|l| {
        let rest = l.strip_prefix(field)?.strip_prefix(':')?;
        let kb: u64 = rest.trim().trim_end_matches("kB").trim().parse().ok()?;
        Some(kb * 1024)
    })
}

pub struct RssProbe {
    base: u64,
}

impl RssProbe {
    #[must_use]
    pub fn finish(self) -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        parse_status_kb(&status, "VmHWM").map(|hwm| hwm.saturating_sub(self.base))
    }
}

#[must_use]
pub fn calibration_probe(template: &InfrastructureTemplate) -> Option<RssProbe> {
    if !settings().calibrate || !matches!(membership(template, true), Membership::Leaf { .. }) {
        return None;
    }
    std::fs::write("/proc/self/clear_refs", "5").ok()?;
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_status_kb(&status, "VmRSS").map(|base| RssProbe { base })
}

pub async fn judge(
    template: &InfrastructureTemplate,
    state: &ControllerState,
    addresses: &[String],
    plan_ms: u64,
    peak_rss: Option<u64>,
) -> Judgement {
    let cfg = settings();
    let key = format!(
        "{}/{}",
        template.namespace().unwrap_or_default(),
        template.name_any()
    );
    let p95 = observe_cycle(&key, plan_ms);
    if let Membership::Leaf { catalog } = membership(template, true) {
        state
            .metrics
            .projection
            .leaf_plan_seconds
            .with_label_values(&[catalog.as_str()])
            .observe(plan_ms as f64 / 1000.0);
    }
    let budget_ms = cfg.cycle_budget_secs.map(|s| s.saturating_mul(1_000));
    let assessment = match assess_with(
        template,
        cfg.admission,
        cfg.catalog_addresses,
        addresses,
        p95,
        budget_ms,
    ) {
        Ok(a) => a,
        Err(e) => {
            warn!(error = %e, "leaf classification skipped: a plan address did not parse");
            return Judgement::Admitted;
        }
    };
    let prev = template.status.as_ref().and_then(|s| s.leaf.as_ref());
    if let Admission::Refuse(msg) = &assessment.admission {
        if cfg.hold_refusals {
            let next = refused_status(template, &cfg, prev, &assessment.classification, msg);
            if prev != Some(&next) {
                write_status(template, state, &next, prev).await;
            }
        }
        return Judgement::Refused(msg.clone());
    }
    let mut next = next_status(
        prev,
        u32::try_from(assessment.classification.leaf_keys).unwrap_or(u32::MAX),
        assessment.classification.fat,
        p95,
        cfg.ratchet_tolerance_percent,
        skip_reason_of(&assessment.admission),
        Some(digest_of(
            template,
            catalog_view(state, template).await.variables.as_ref(),
        )),
    );
    if let Some(peak) = peak_rss {
        next.peak_rss_bytes = Some(peak);
    }
    if prev != Some(&next) {
        write_status(template, state, &next, prev).await;
    }
    Judgement::Admitted
}

#[must_use]
pub fn refusal_inputs(template: &InfrastructureTemplate, cfg: &LeafConfig) -> String {
    let annotation = |key: &str| {
        template
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(key))
            .map_or("~", String::as_str)
    };
    let generation = template.metadata.generation.unwrap_or(0).to_string();
    let settings = serde_json::to_string(cfg).unwrap_or_default();
    let membership = match membership(template, true) {
        Membership::Standalone => "standalone".to_string(),
        Membership::Leaf { catalog } => format!("leaf:{catalog}"),
        Membership::Orphan { catalog } => format!("orphan:{catalog}"),
    };
    let parts = [
        generation.as_str(),
        annotation(SKIP_LEAF_ANNOTATION),
        annotation(LEAF_ADDRESSES_ANNOTATION),
        settings.as_str(),
        crate::build_identity::current(),
        membership.as_str(),
    ];
    blake3::hash(parts.join("\u{1f}").as_bytes()).to_hex()[..32].to_string()
}

fn refused_status(
    template: &InfrastructureTemplate,
    cfg: &LeafConfig,
    prev: Option<&LeafStatus>,
    classification: &Classification,
    reason: &str,
) -> LeafStatus {
    let base = prev.cloned().unwrap_or_else(|| LeafStatus {
        leaf_keys: u32::try_from(classification.leaf_keys).unwrap_or(u32::MAX),
        fat: classification.fat,
        ..LeafStatus::default()
    });
    LeafStatus {
        refusal: Some(pangea_leaf::ratchet::Refusal {
            inputs: refusal_inputs(template, cfg),
            reason: reason.to_string(),
        }),
        ..base
    }
}

#[must_use]
pub fn after_failure<'a>(
    template: &'a InfrastructureTemplate,
    cfg: &LeafConfig,
) -> pangea_leaf::ratchet::AfterFailure<'a> {
    pangea_leaf::ratchet::after_failure(
        cfg.hold_refusals,
        template.status.as_ref().and_then(|s| s.leaf.as_ref()),
        &refusal_inputs(template, cfg),
    )
}

async fn write_status(
    template: &InfrastructureTemplate,
    state: &ControllerState,
    next: &LeafStatus,
    prev: Option<&LeafStatus>,
) {
    let patch = serde_json::json!({ "status": { "leaf": next } });
    if let Err(e) =
        crate::controller::status_patch::patch_status(template, &state.client, patch).await
    {
        warn!(error = %e, "status.leaf could not be written");
        return;
    }
    let prior = prev.map(|p| p.regressions.as_slice()).unwrap_or(&[]);
    if !next.regressions.is_empty() && next.regressions != prior {
        let msg = next
            .regressions
            .iter()
            .map(|r| r.describe())
            .collect::<Vec<_>>()
            .join("; ");
        record_event(
            template,
            state,
            EventType::Warning,
            "LeafRatchetRegressed",
            &msg,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn template(annotation: Option<&str>, reconciled: bool) -> InfrastructureTemplate {
        let mut t: InfrastructureTemplate = serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "InfrastructureTemplate",
            "metadata": {"name": "t", "namespace": "n"},
            "spec": {"source": {}, "pangeaNamespace": "ns"}
        }))
        .unwrap();
        if let Some(a) = annotation {
            t.metadata.annotations = Some(BTreeMap::from([(
                SKIP_LEAF_ANNOTATION.to_string(),
                a.to_string(),
            )]));
        }
        if reconciled {
            t.status = Some(InfrastructureTemplateStatus {
                cycle_count: 3,
                ..Default::default()
            });
        }
        t
    }

    fn fat() -> Vec<String> {
        vec!["a.b".into(), "c.d".into()]
    }

    fn declared_leaf(name: &str, catalog: &str, slug: &str) -> InfrastructureTemplate {
        serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "InfrastructureTemplate",
            "metadata": {
                "name": name, "namespace": "n",
                "labels": {"pangea.pleme.io/workspace": catalog},
                "annotations": {
                    "pangea.pleme.io/leaf-collection": "repos",
                    "pangea.pleme.io/leaf-key": slug,
                    "pangea.pleme.io/leaf-key-field": "slug"
                },
                "ownerReferences": [{"apiVersion": "pangea.pleme.io/v1alpha1", "kind": "WorkspaceCatalog", "name": catalog, "uid": "u"}]
            },
            "spec": {"source": {}, "pangeaNamespace": "ns", "variables": {"repos": [{"slug": slug}]}}
        }))
        .unwrap()
    }

    fn catalog_leaf_with(addresses: &str) -> InfrastructureTemplate {
        let mut t = declared_leaf("org-bm-guard", "org", "bm_guard");
        t.metadata
            .annotations
            .get_or_insert_with(BTreeMap::new)
            .insert(LEAF_ADDRESSES_ANNOTATION.into(), addresses.into());
        t
    }

    fn plan_of(addresses: &[&str]) -> Vec<String> {
        addresses.iter().map(|a| (*a).to_string()).collect()
    }

    #[test]
    fn a_catalog_leaf_planning_its_declared_addresses_is_admitted_whatever_their_names() {
        let declared =
            "github_actions_repository_permissions.bm_guard_actions,github_repository.bm_guard";
        let plan = plan_of(&[
            "github_repository.bm_guard",
            "github_actions_repository_permissions.bm_guard_actions",
        ]);
        let a = assess(
            &catalog_leaf_with(declared),
            AdmissionMode::Enforce,
            &plan,
            None,
            None,
        )
        .unwrap();
        assert_eq!(a.admission, Admission::Admit);
    }

    fn held_after_refusal(
        t: &InfrastructureTemplate,
        cfg: &LeafConfig,
        msg: &str,
    ) -> InfrastructureTemplate {
        let classification = classify(["a.b", "c.d"], None, None).unwrap();
        let mut held = t.clone();
        held.status = Some(InfrastructureTemplateStatus {
            leaf: Some(refused_status(t, cfg, None, &classification, msg)),
            ..Default::default()
        });
        held
    }

    #[test]
    fn a_refusal_made_before_the_catalog_owner_arrived_is_released_and_rejudged_as_a_leaf() {
        let cfg = LeafConfig {
            hold_refusals: true,
            ..LeafConfig::default()
        };
        let declared =
            "github_actions_repository_permissions.bm_guard_actions,github_repository.bm_guard";
        let plan = plan_of(&[
            "github_repository.bm_guard",
            "github_actions_repository_permissions.bm_guard_actions",
        ]);
        let mut unowned = catalog_leaf_with(declared);
        unowned.metadata.owner_references = None;
        let held = held_after_refusal(&unowned, &cfg, "fat");
        assert!(matches!(
            after_failure(&held, &cfg),
            pangea_leaf::ratchet::AfterFailure::Held(_)
        ));
        let mut owned = catalog_leaf_with(declared);
        owned.status = held.status.clone();
        assert_eq!(
            after_failure(&owned, &cfg),
            pangea_leaf::ratchet::AfterFailure::Retry
        );
        let again = assess(&owned, AdmissionMode::Enforce, &plan, None, None).unwrap();
        assert_eq!(again.admission, Admission::Admit);
    }

    #[test]
    fn a_leaf_still_fat_after_its_owner_arrives_is_rejudged_and_refused_again() {
        let cfg = LeafConfig {
            hold_refusals: true,
            ..LeafConfig::default()
        };
        let plan = plan_of(&["github_repository.bm_guard", "github_team.intruder"]);
        let mut unowned = catalog_leaf_with("github_repository.bm_guard");
        unowned.metadata.owner_references = None;
        let held = held_after_refusal(&unowned, &cfg, "fat");
        let mut owned = catalog_leaf_with("github_repository.bm_guard");
        owned.status = held.status.clone();
        assert_eq!(
            after_failure(&owned, &cfg),
            pangea_leaf::ratchet::AfterFailure::Retry
        );
        let again = assess(&owned, AdmissionMode::Enforce, &plan, None, None).unwrap();
        assert!(again.admission.refused(), "{:?}", again.admission);
        let rehold = held_after_refusal(&owned, &cfg, "undeclared");
        assert!(matches!(
            after_failure(&rehold, &cfg),
            pangea_leaf::ratchet::AfterFailure::Held(_)
        ));
    }

    #[test]
    fn membership_alone_moves_the_refusal_inputs() {
        let cfg = LeafConfig::default();
        let leaf = catalog_leaf_with("github_repository.bm_guard");
        let mut standalone = leaf.clone();
        standalone.metadata.owner_references = None;
        let mut other = leaf.clone();
        other.metadata.owner_references.as_mut().unwrap()[0].name = "other".into();
        other
            .metadata
            .labels
            .get_or_insert_with(BTreeMap::new)
            .insert("pangea.pleme.io/workspace".into(), "other".into());
        let all = [
            refusal_inputs(&leaf, &cfg),
            refusal_inputs(&standalone, &cfg),
            refusal_inputs(&other, &cfg),
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert_eq!(
            refusal_inputs(&leaf, &cfg),
            refusal_inputs(&leaf.clone(), &cfg)
        );
    }

    #[test]
    fn a_catalog_leaf_planning_an_undeclared_address_is_refused_by_that_address() {
        let plan = plan_of(&["github_repository.bm_guard", "github_team.intruder"]);
        let a = assess(
            &catalog_leaf_with("github_repository.bm_guard"),
            AdmissionMode::Enforce,
            &plan,
            None,
            None,
        )
        .unwrap();
        match a.admission {
            Admission::Refuse(msg) => {
                assert!(msg.contains("github_team.intruder"), "{msg}");
                assert!(!msg.contains("github_repository.bm_guard,"), "{msg}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn catalog_addresses_off_judges_a_catalog_leaf_by_its_keys_as_before() {
        let declared =
            "github_actions_repository_permissions.bm_guard_actions,github_repository.bm_guard";
        let plan = plan_of(&[
            "github_repository.bm_guard",
            "github_actions_repository_permissions.bm_guard_actions",
        ]);
        let a = assess_with(
            &catalog_leaf_with(declared),
            AdmissionMode::Enforce,
            false,
            &plan,
            None,
            None,
        )
        .unwrap();
        assert!(a.admission.refused(), "{:?}", a.admission);
    }

    #[test]
    fn the_same_plan_outside_a_catalog_is_still_judged_by_its_keys() {
        let plan = plan_of(&[
            "github_repository.bm_guard",
            "github_actions_repository_permissions.bm_guard_actions",
        ]);
        let standalone = template(None, false);
        let a = assess(&standalone, AdmissionMode::Enforce, &plan, None, None).unwrap();
        assert!(a.admission.refused(), "{:?}", a.admission);
    }

    #[test]
    fn a_leaf_with_no_catalog_is_an_orphan_by_name_and_its_sibling_is_a_leaf() {
        let orphan = declared_leaf("org-a", "gone", "a");
        let sibling = declared_leaf("org-b", "org", "b");
        assert_eq!(
            membership(&orphan, false),
            Membership::Orphan {
                catalog: "gone".into()
            }
        );
        assert_eq!(
            membership(&sibling, true),
            Membership::Leaf {
                catalog: "org".into()
            }
        );
    }

    #[test]
    fn a_skip_leaf_monolith_is_standalone_in_both_modes() {
        let mono = template(Some("shared-lifecycle"), true);
        assert_eq!(membership(&mono, false), Membership::Standalone);
        assert_eq!(membership(&mono, true), Membership::Standalone);
        let mut vars = BTreeMap::from([("repos".to_string(), serde_json::json!([1, 2, 3]))]);
        isolate_slice(&mono, &mut vars).unwrap();
        assert_eq!(vars["repos"], serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn a_label_without_an_owner_reference_is_not_a_leaf() {
        let mut t = declared_leaf("org-a", "org", "a");
        t.metadata.owner_references = None;
        assert_eq!(membership(&t, false), Membership::Standalone);
    }

    #[test]
    fn a_declared_leaf_receives_only_its_own_slice_of_the_catalog() {
        let leaf = declared_leaf("org-b", "org", "b");
        let mut effective = BTreeMap::from([
            ("owner".to_string(), serde_json::json!("pleme-io")),
            (
                "repos".to_string(),
                serde_json::json!([{"slug": "a"}, {"slug": "b"}, {"slug": "c"}]),
            ),
        ]);
        isolate_slice(&leaf, &mut effective).unwrap();
        assert_eq!(effective["repos"], serde_json::json!([{"slug": "b"}]));
        assert_eq!(effective["owner"], serde_json::json!("pleme-io"));
    }

    #[test]
    fn a_leaf_whose_slice_names_another_key_is_refused() {
        let mut leaf = declared_leaf("org-b", "org", "b");
        leaf.spec.variables = Some(BTreeMap::from([(
            "repos".to_string(),
            serde_json::json!([{"slug": "c"}]),
        )]));
        let mut effective = BTreeMap::new();
        assert!(isolate_slice(&leaf, &mut effective).is_err());
    }

    fn with_phase(
        mut t: InfrastructureTemplate,
        phase: crate::crd::Phase,
        err: Option<&str>,
    ) -> InfrastructureTemplate {
        t.status = Some(InfrastructureTemplateStatus {
            phase: Some(phase),
            last_error: err.map(str::to_string),
            ..Default::default()
        });
        t
    }

    #[test]
    fn one_failed_leaf_makes_its_catalog_partial_and_names_it_while_siblings_are_ready() {
        use crate::crd::Phase;
        use pangea_leaf::rollup::Verdict;
        let failed = with_phase(
            declared_leaf("org-estudio", "org", "estudio"),
            Phase::Failed,
            Some("ImportAbsent: github_repository.repos[\"estudio\"]\nmore"),
        );
        let ready = with_phase(
            declared_leaf("org-kensa", "org", "kensa"),
            Phase::Ready,
            None,
        );
        let mut dep = with_phase(
            declared_leaf("org-dep", "org", "dep"),
            Phase::Planning,
            None,
        );
        dep.spec.variable_refs = Some(BTreeMap::from([(
            "x".to_string(),
            serde_json::from_value(serde_json::json!({
                "templateRef": {"name": "org-estudio"}, "outputKey": "id"
            }))
            .unwrap(),
        )]));
        let stranger = with_phase(template(None, true), Phase::Failed, Some("not a leaf"));
        let r = catalog_rollup(&[failed, ready, dep, stranger]).unwrap();
        assert_eq!(r.verdict, Verdict::Partial);
        assert_eq!(r.total, 3);
        assert_eq!(r.failed.len(), 1);
        assert_eq!(r.failed[0].leaf, "org-estudio");
        assert_eq!(
            r.failed[0].reason,
            "ImportAbsent: github_repository.repos[\"estudio\"]"
        );
        assert_eq!(r.counts.ready, 1);
        assert_eq!(r.blocked.len(), 1);
        assert_eq!(r.blocked[0].leaf, "org-dep");
        assert_eq!(r.blocked[0].by, vec!["org-estudio".to_string()]);
    }

    #[test]
    fn a_rate_limited_leaf_is_named_by_its_catalog_and_an_expired_limit_is_not() {
        use crate::crd::Phase;
        let mut limited = with_phase(declared_leaf("org-a", "org", "a"), Phase::Planning, None);
        let until = chrono::Utc::now() + chrono::Duration::seconds(60);
        if let Some(s) = limited.status.as_mut() {
            s.rate_limited_until = Some(until);
        }
        let mut expired = with_phase(declared_leaf("org-b", "org", "b"), Phase::Ready, None);
        if let Some(s) = expired.status.as_mut() {
            s.rate_limited_until = Some(chrono::Utc::now() - chrono::Duration::seconds(5));
        }
        let r = catalog_rollup(&[limited, expired]).unwrap();
        assert_eq!(r.counts.rate_limited, 1);
        assert_eq!(r.rate_limited[0].leaf, "org-a");
        assert_eq!(r.counts.ready, 1);
    }

    fn catalog(migrate_from: Option<&str>, done: bool) -> WorkspaceCatalog {
        let mut c: WorkspaceCatalog = serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "WorkspaceCatalog",
            "metadata": {"name": "org"},
            "spec": {"source": {}}
        }))
        .unwrap();
        if let Some(m) = migrate_from {
            c.metadata.annotations = Some(BTreeMap::from([(
                MIGRATE_FROM_ANNOTATION.to_string(),
                m.to_string(),
            )]));
        }
        if done {
            c.status = Some(crate::crd::workspace_catalog::WorkspaceCatalogStatus {
                conditions: vec![crate::crd::architecture_gem::Condition {
                    condition_type: LEAF_MIGRATION_CONDITION.into(),
                    status: "True".into(),
                    reason: "Migrated".into(),
                    message: String::new(),
                    last_transition_time: chrono::Utc::now(),
                }],
                ..Default::default()
            });
        }
        c
    }

    fn fat_parent(suspended: bool) -> InfrastructureTemplate {
        let mut t = template(None, true);
        t.metadata.name = Some("org".into());
        t.spec.suspend = suspended;
        t
    }

    #[test]
    fn a_declared_leaf_set_meeting_its_suspended_fat_parent_runs_the_move_by_key() {
        let leaves = [
            declared_leaf("org-a", "org", "a"),
            declared_leaf("org-b", "org", "b"),
        ];
        let step = migration_step(
            &catalog(Some("org"), false),
            true,
            Some(&fat_parent(true)),
            &leaves,
        );
        assert_eq!(
            step,
            MigrationStep::Run {
                fat: "org".into(),
                pangea_namespace: "ns".into(),
                leaves: vec![claim("org-a", "a", &[]), claim("org-b", "b", &[])],
            }
        );
        assert!(held_for_migration(&catalog(Some("org"), false)));
    }

    #[test]
    fn the_move_waits_for_a_suspended_parent_and_refuses_a_missing_one() {
        let leaves = [declared_leaf("org-a", "org", "a")];
        let c = catalog(Some("org"), false);
        assert!(matches!(
            migration_step(&c, true, Some(&fat_parent(false)), &leaves),
            MigrationStep::Wait(_)
        ));
        assert!(matches!(
            migration_step(&c, true, None, &leaves),
            MigrationStep::Refuse(_)
        ));
        assert!(matches!(
            migration_step(&c, true, Some(&fat_parent(true)), &[]),
            MigrationStep::Wait(_)
        ));
    }

    #[test]
    fn the_switch_off_runs_nothing_and_still_holds_the_leaves() {
        let leaves = [declared_leaf("org-a", "org", "a")];
        let c = catalog(Some("org"), false);
        assert_eq!(
            migration_step(&c, false, Some(&fat_parent(true)), &leaves),
            MigrationStep::Off
        );
        assert!(held_for_migration(&c));
    }

    #[test]
    fn a_done_move_never_runs_twice_and_releases_the_leaves() {
        let leaves = [declared_leaf("org-a", "org", "a")];
        let c = catalog(Some("org"), true);
        assert_eq!(
            migration_step(&c, true, Some(&fat_parent(true)), &leaves),
            MigrationStep::Done
        );
        assert!(!held_for_migration(&c));
        assert_eq!(
            migration_step(&catalog(None, false), true, None, &leaves),
            MigrationStep::NotDeclared
        );
        assert!(!held_for_migration(&catalog(None, false)));
    }

    #[test]
    fn a_leaf_in_another_pangea_namespace_refuses_the_move() {
        let mut stray = declared_leaf("org-a", "org", "a");
        stray.spec.pangea_namespace = "elsewhere".into();
        assert!(matches!(
            migration_step(
                &catalog(Some("org"), false),
                true,
                Some(&fat_parent(true)),
                &[stray]
            ),
            MigrationStep::Refuse(_)
        ));
    }

    #[test]
    fn a_catalog_with_no_declared_leaves_has_no_rollup() {
        assert_eq!(catalog_rollup(&[template(None, true)]), None);
    }

    #[test]
    fn generate_refuses_with_a_leaves_entry_drafted_from_the_template() {
        let mut t = template(None, false);
        t.metadata.name = Some("pleme-io-github-repos".into());
        t.spec.variables = Some(BTreeMap::from([
            ("owner".to_string(), serde_json::json!("pleme-io")),
            (
                "repos".to_string(),
                serde_json::json!([{"slug": "kensa", "visibility": "public"}, {"slug": "tear"}]),
            ),
        ]));
        t.spec.provider_credentials = serde_json::from_value(serde_json::json!({
            "github": {"secretRef": {"name": "github-api-token", "key": "token"}}
        }))
        .ok();
        let a = assess(&t, AdmissionMode::Generate, &fat(), None, None).unwrap();
        let Admission::Refuse(msg) = a.admission else {
            panic!("generate refuses a new fat template")
        };
        assert!(msg.contains("workspaces/pleme-io-github-repos/leaves.b"));
        assert!(msg.contains("leaves(\"pleme-io-github-repos\""));
        assert!(msg.contains("from: data(\"<source>\", :repos), key: :slug"));
        assert!(msg.contains("credentials: github(\"github-api-token\")"));
        let e = assess(&t, AdmissionMode::Enforce, &fat(), None, None).unwrap();
        let Admission::Refuse(msg) = e.admission else {
            panic!("enforce refuses")
        };
        assert!(msg.contains("workspaces/pleme-io-github-repos/leaves.b"));
        assert!(!msg.contains("leaves(\""));
    }

    #[test]
    fn the_peak_rss_is_read_from_proc_status_in_bytes() {
        let status = "Name:\tpangea-operator\nVmHWM:\t   57012 kB\nVmRSS:\t   24168 kB\n";
        assert_eq!(parse_status_kb(status, "VmHWM"), Some(57_012 * 1024));
        assert_eq!(parse_status_kb(status, "VmRSS"), Some(24_168 * 1024));
        assert_eq!(parse_status_kb(status, "VmSwap"), None);
    }

    #[test]
    fn a_new_fat_template_is_refused() {
        let a = assess(
            &template(None, false),
            AdmissionMode::Enforce,
            &fat(),
            None,
            None,
        )
        .unwrap();
        assert!(a.admission.refused());
        assert!(a.classification.fat);
    }

    #[test]
    fn the_annotation_admits_it() {
        let a = assess(
            &template(Some("atomic-bootstrap"), false),
            AdmissionMode::Enforce,
            &fat(),
            None,
            None,
        )
        .unwrap();
        assert!(!a.admission.refused());
    }

    #[test]
    fn the_setting_admits_it() {
        let a = assess(
            &template(None, false),
            AdmissionMode::Off,
            &fat(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(a.admission, Admission::AdmitOff);
    }

    #[test]
    fn a_reconciled_template_is_grandfathered() {
        let a = assess(
            &template(None, true),
            AdmissionMode::Enforce,
            &fat(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(a.admission, Admission::AdmitGrandfathered);
    }

    #[test]
    fn a_leaf_template_is_admitted() {
        let one = vec!["a.b[\"x\"]".to_string(), "c.d[\"x\"]".to_string()];
        let a = assess(
            &template(None, false),
            AdmissionMode::Enforce,
            &one,
            None,
            None,
        )
        .unwrap();
        assert_eq!(a.admission, Admission::Admit);
    }

    #[test]
    fn plan_addresses_read_a_tofu_show_json() {
        let json = r#"{"format_version":"1.2","terraform_version":"1.7.0","resource_changes":[
            {"address":"a.b","type":"a","name":"b","provider_name":"p","change":{"actions":["create"]}}]}"#;
        assert_eq!(plan_addresses(json, None), Some(vec!["a.b".to_string()]));
    }

    #[test]
    fn no_plan_output_is_unobserved_not_empty() {
        assert_eq!(plan_addresses("", None), None);
    }

    #[test]
    fn configure_round_trips_the_settings() {
        let cfg = LeafConfig {
            admission: AdmissionMode::Off,
            ratchet_tolerance_percent: 3,
            cycle_budget_secs: Some(9),
            migrate: false,
            adopt: false,
            ..LeafConfig::default()
        };
        configure(&cfg);
        assert_eq!(settings(), cfg);
        configure(&LeafConfig::default());
        assert_eq!(settings().admission, AdmissionMode::Enforce);
    }

    #[test]
    fn the_window_yields_a_p95_per_template() {
        let k = "ns/window-test";
        for ms in 1..MIN_SAMPLES as u64 {
            assert_eq!(observe_cycle(k, ms), None);
        }
        for ms in MIN_SAMPLES as u64..=20 {
            observe_cycle(k, ms);
        }
        assert_eq!(observe_cycle(k, 20), Some(20));
        assert_eq!(observe_cycle("ns/other", 5), None);
    }
    fn claim(leaf: &str, key: &str, addresses: &[&str]) -> pangea_leaf::migrate::LeafClaim {
        pangea_leaf::migrate::LeafClaim {
            leaf: leaf.into(),
            key: key.into(),
            addresses: addresses.iter().map(|a| (*a).to_string()).collect(),
        }
    }

    fn rendered_leaf(name: &str, slug: &str, addresses: &str) -> InfrastructureTemplate {
        let mut t = declared_leaf(name, "org", slug);
        t.metadata.owner_references = None;
        t.metadata
            .annotations
            .get_or_insert_with(BTreeMap::new)
            .insert(LEAF_ADDRESSES_ANNOTATION.into(), addresses.into());
        t
    }

    #[test]
    fn the_move_carries_each_leafs_declared_addresses() {
        let leaves = [declared_leaf("org-a", "org", "a"), {
            let mut t = declared_leaf("org-b", "org", "b");
            t.metadata
                .annotations
                .get_or_insert_with(BTreeMap::new)
                .insert(
                    LEAF_ADDRESSES_ANNOTATION.into(),
                    "github_repository.b,github_branch_protection.b_protection".into(),
                );
            t
        }];
        let step = migration_step(
            &catalog(Some("org"), false),
            true,
            Some(&fat_parent(true)),
            &leaves,
        );
        assert_eq!(
            step,
            MigrationStep::Run {
                fat: "org".into(),
                pangea_namespace: "ns".into(),
                leaves: vec![
                    claim("org-a", "a", &[]),
                    claim(
                        "org-b",
                        "b",
                        &[
                            "github_repository.b",
                            "github_branch_protection.b_protection"
                        ]
                    ),
                ],
            }
        );
    }

    #[test]
    fn a_new_rendered_leaf_planned_before_its_catalog_adopts_it_is_judged_by_its_declared_addresses() {
        let declared =
            "github_actions_repository_permissions.uketori_actions,github_repository.uketori";
        let plan = plan_of(&[
            "github_repository.uketori",
            "github_actions_repository_permissions.uketori_actions",
        ]);
        let fresh = rendered_leaf("org-uketori", "uketori", declared);
        assert!(never_reconciled(fresh.status.as_ref()));
        assert!(awaits_adoption(&fresh));
        let a = assess(&fresh, AdmissionMode::Enforce, &plan, None, None).unwrap();
        assert_eq!(a.classification.leaf_keys, 2);
        assert_eq!(a.admission, Admission::Admit);

        let intruder = plan_of(&["github_repository.uketori", "github_team.intruder"]);
        let b = assess(&fresh, AdmissionMode::Enforce, &intruder, None, None).unwrap();
        match b.admission {
            Admission::Refuse(msg) => assert!(msg.contains("github_team.intruder"), "{msg}"),
            other => panic!("expected a refusal, got {other:?}"),
        }

        let mut unkeyed = fresh.clone();
        unkeyed
            .metadata
            .annotations
            .as_mut()
            .unwrap()
            .remove(pangea_leaf::slice::LEAF_KEY_ANNOTATION);
        assert!(!awaits_adoption(&unkeyed));
        let c = assess(&unkeyed, AdmissionMode::Enforce, &plan, None, None).unwrap();
        assert!(c.admission.refused(), "{:?}", c.admission);
    }

    #[test]
    fn a_rendered_leaf_is_adopted_by_its_catalog_and_an_owned_or_foreign_one_is_not() {
        let mut c = catalog(Some("org"), false);
        c.metadata.uid = Some("cat-uid".into());
        let rendered = rendered_leaf("org-a", "a", "github_repository.a");
        let owned = declared_leaf("org-b", "org", "b");
        let mut plain = declared_leaf("org-c", "org", "c");
        plain.metadata.owner_references = None;
        plain.metadata.annotations = None;
        let mut foreign = rendered_leaf("other-d", "d", "github_repository.d");
        foreign
            .metadata
            .labels
            .get_or_insert_with(BTreeMap::new)
            .insert(
                crate::controller::workspace_catalog_controller::WORKSPACE_LABEL.into(),
                "other".into(),
            );
        let patches = adoption_patches(&c, &[rendered, owned, plain, foreign]);
        assert_eq!(patches.len(), 1);
        let (ns, name, patch) = &patches[0];
        assert_eq!((ns.as_str(), name.as_str()), ("n", "org-a"));
        assert_eq!(
            patch["metadata"]["ownerReferences"][0],
            serde_json::json!({
                "apiVersion": "pangea.pleme.io/v1alpha1",
                "kind": "WorkspaceCatalog",
                "name": "org",
                "uid": "cat-uid",
                "controller": false,
                "blockOwnerDeletion": false
            })
        );
        let mut uidless = catalog(Some("org"), false);
        uidless.metadata.uid = None;
        assert!(adoption_patches(&uidless, &[rendered_leaf("org-a", "a", "x")]).is_empty());
    }

    #[test]
    fn a_persistent_leaf_is_never_adopted_and_its_catalog_ownership_is_released() {
        let mut c = catalog(Some("org"), false);
        c.metadata.uid = Some("cat-uid".into());
        let mut unowned = rendered_leaf("org-kms", "kms", "aws_kms_key.main");
        unowned.spec.lifecycle = crate::crd::LeafLifecycle::Persistent;
        assert!(adoption_patches(&c, &[unowned.clone()]).is_empty());
        assert!(matches!(membership(&unowned, true), Membership::Leaf { .. }));
        assert_eq!(membership(&unowned, false), Membership::Standalone);

        let mut owned = declared_leaf("org-kms", "org", "kms");
        owned.spec.lifecycle = crate::crd::LeafLifecycle::Persistent;
        let patches = release_patches(&c, &[owned]);
        assert_eq!(patches.len(), 1);
        assert_eq!(
            patches[0].2["metadata"]["ownerReferences"],
            serde_json::json!([])
        );

        let ephemeral = declared_leaf("org-a", "org", "a");
        assert!(release_patches(&c, &[ephemeral]).is_empty());
    }

    fn drift_sweep(to_slot: bool) -> Vec<u32> {
        use crate::leaf_engine::{LeafEngine, RustEngine};
        const HOUR: u64 = 3600;
        let names: Vec<String> = (0..1042)
            .map(|i| format!("pleme-io-github-repos-repo-{i:04}"))
            .collect();
        let start = 1_794_384_000_u64;
        let mut last: Vec<u64> = vec![start; names.len()];
        let mut wake: Vec<u64> = vec![start + HOUR; names.len()];
        let mut per_minute = vec![0u32; 60];
        let horizon = start + 3 * HOUR;
        loop {
            let Some((i, t)) = wake
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, t)| *t < horizon)
                .min_by_key(|(_, t)| *t)
            else {
                break;
            };
            let leaf = pangea_leaf::drift::DriftLeaf {
                name: names[i].clone(),
                last_check: Some(last[i]),
            };
            let wait = RustEngine.drift_wait(&leaf, &names, t, HOUR);
            if wait > 0 {
                wake[i] = t + wait.min(HOUR);
                continue;
            }
            last[i] = t;
            if t >= start + 2 * HOUR {
                per_minute[usize::try_from((t - start - 2 * HOUR) / 60).unwrap()] += 1;
            }
            let next = RustEngine.drift_wait(
                &pangea_leaf::drift::DriftLeaf {
                    name: names[i].clone(),
                    last_check: Some(t),
                },
                &names,
                t,
                HOUR,
            );
            wake[i] = t + settled_requeue(
                Some(Duration::from_secs(next)),
                Duration::from_secs(HOUR),
                to_slot,
            )
            .as_secs();
        }
        per_minute
    }

    #[test]
    fn receipt_2026_11_11_a_sweep_bunched_by_a_restart_spreads_over_the_hour_once_requeued_to_its_slot(
    ) {
        let spread = drift_sweep(true);
        assert_eq!(spread.iter().sum::<u32>(), 1042);
        let bound = 1042_u32.div_ceil(60) + 1;
        assert!(
            spread.iter().all(|m| *m <= bound),
            "a minute holds more than its share: {spread:?}"
        );
    }

    #[test]
    fn requeued_by_the_interval_the_bunched_sweep_stays_bunched() {
        let locked = drift_sweep(false);
        assert_eq!(locked.iter().sum::<u32>(), 1042);
        assert_eq!(locked.iter().max().copied(), Some(1042));
    }

    #[test]
    fn settled_requeue_is_the_slot_when_on_and_the_interval_otherwise() {
        let hour = Duration::from_secs(3600);
        let ten = Duration::from_secs(600);
        assert_eq!(settled_requeue(Some(ten), hour, true), ten);
        assert_eq!(settled_requeue(Some(ten), hour, false), hour);
        assert_eq!(settled_requeue(None, hour, true), hour);
        assert_eq!(settled_requeue(Some(Duration::ZERO), hour, true), hour);
        assert_eq!(settled_requeue(Some(hour * 2), hour, true), hour);
    }

    #[tokio::test]
    async fn drift_requeue_with_is_the_leafs_slot_and_the_interval_otherwise() {
        use crate::leaf_engine::{LeafEngine, RustEngine};
        let hour = Duration::from_secs(3600);
        let names: Vec<String> = (0..60).map(|i| format!("org-r{i:02}")).collect();
        let leaf = declared_leaf("org-r07", "org", "r07");
        let now = 1_794_384_017_u64;
        let expected = RustEngine.drift_wait(
            &pangea_leaf::drift::DriftLeaf {
                name: "org-r07".into(),
                last_check: Some(now),
            },
            &names,
            now,
            3600,
        );
        let listed = names.clone();
        let got = drift_requeue_with(&leaf, hour, true, now, |catalog| async move {
            assert_eq!(catalog, "org");
            listed
        })
        .await;
        assert_eq!(got, Duration::from_secs(expected));
        assert!(got < hour);
        let off = drift_requeue_with(&leaf, hour, false, now, |_| async {
            panic!("no sibling read when the switch is off")
        })
        .await;
        assert_eq!(off, hour);
        let standalone = drift_requeue_with(&template(None, false), hour, true, now, |_| async {
            panic!("no sibling read for a standalone template")
        })
        .await;
        assert_eq!(standalone, hour);
    }
}
