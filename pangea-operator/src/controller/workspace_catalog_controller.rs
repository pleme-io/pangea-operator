//! WorkspaceCatalog reconciler.
//!
//! Workspace-level reconciler. For each `WorkspaceCatalog`:
//!   1. Resolve `spec.requiredGems` to `ArchitectureGem` CRs and check
//!      that every one has `status.phase == Loaded`. Aggregate result
//!      becomes the `GemsLoaded` condition.
//!   2. Count `InfrastructureTemplate` CRs labeled
//!      `pangea.pleme.io/workspace=<catalog name>` across every
//!      namespace. That count is `status.templateCount`.
//!   3. Mark `Verified=True` iff every required gem is loaded AND the
//!      catalog itself is reachable (we treat reachability as "the
//!      reconciler has run at least once" — Phase 1 honest semantics;
//!      M2 will add a real source-fetch reachability probe).
//!
//! Same content-equality patch gating as `architecture_gem_controller`
//! to avoid the watch hot-loop: we only patch status when the
//! observable content actually changed. Conditions preserve their
//! transition timestamps when their content didn't transition.
//!
//! The policy cascade has four levels; this controller owns the workspace level (cascade level 2).

use chrono::Utc;
use kube::ResourceExt;
use kube::{
    api::{Api, ListParams, Patch, PatchParams},
    runtime::controller::Action,
    Client,
};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info, warn};

use crate::crd::architecture_gem::{ArchitectureGem, Condition, Phase as GemPhase};
use crate::crd::workspace_catalog::{WorkspaceCatalog, WorkspaceCatalogStatus};
use crate::crd::InfrastructureTemplate;
use futures::StreamExt;

/// Label key used by `InfrastructureTemplate` resources to declare
/// their parent workspace. The catalog controller counts templates
/// matching this key against its own `metadata.name`.
pub const WORKSPACE_LABEL: &str = "pangea.pleme.io/workspace";

/// Wire WorkspaceCatalog reconciliation into the operator's runtime.
pub fn run(
    client: Client,
    operator_policy: Arc<crate::controller::operator_policy_cache::OperatorPolicyCache>,
    metrics: Arc<crate::observability::Metrics>,
    artifact_store: Option<Arc<crate::backend::ArtifactStore>>,
) -> impl std::future::Future<Output = ()> {
    let context = Arc::new(Context {
        client: client.clone(),
        operator_policy,
        metrics,
        artifact_store,
        events: Arc::new(crate::controller::event_sink::EventSink::for_client(
            client.clone(),
        )),
    });

    crate::controller::generation_filter::filtered_controller::<WorkspaceCatalog>(client)
        .run(reconcile, error_policy, context)
        .for_each(|res| async move {
            match res {
                Ok((obj, _)) => debug!("WorkspaceCatalog reconciled: {:?}", obj.name),
                Err(e) => error!("WorkspaceCatalog reconcile error: {:?}", e),
            }
        })
}

struct Context {
    client: Client,
    operator_policy: Arc<crate::controller::operator_policy_cache::OperatorPolicyCache>,
    metrics: Arc<crate::observability::Metrics>,
    artifact_store: Option<Arc<crate::backend::ArtifactStore>>,
    events: Arc<crate::controller::event_sink::EventSink>,
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("kube API error: {0}")]
    Kube(#[from] kube::Error),
    #[error("missing metadata.name on WorkspaceCatalog")]
    MissingName,
}

impl crate::controller::error_policy::ErrorReason for Error {
    fn reason(&self) -> &'static str {
        match self {
            Error::Kube(_) => "kube",
            Error::MissingName => "missing_name",
        }
    }
}

async fn reconcile(wsc: Arc<WorkspaceCatalog>, ctx: Arc<Context>) -> Result<Action, Error> {
    let name = wsc.metadata.name.clone().ok_or(Error::MissingName)?;

    ctx.metrics
        .record_reconcile(crate::crd::ControllerKind::WorkspaceCatalog, "ok");

    // Cluster-wide kill-switch — honor `OperatorPolicy/default`.
    // Routed through policy_pipeline (cache-only variant) so future
    // fleet-wide gates added to the pipeline apply uniformly.
    if let Some(action) = crate::controller::policy_pipeline::run_for_controller_with_cache(
        &ctx.operator_policy,
        crate::crd::ControllerKind::WorkspaceCatalog,
    )
    .into_skip_action()
    {
        return Ok(action);
    }

    // Per-workspace pause: `OperatorPolicy.spec.workspaceSuspend.catalogs[<name>]`.
    // Tri-state precedence ladder (catalog entry → controllerSuspend
    // → globalSuspend) — `Active` carves this catalog out of a more-
    // general pause; `Paused` freezes it regardless. Cache-only
    // variant (no metrics handle in this context).
    if let Some(action) =
        crate::controller::policy_pipeline::run_for_catalog_with_cache(&ctx.operator_policy, &name)
            .into_skip_action()
    {
        return Ok(action);
    }

    if wsc.spec.suspend {
        info!(workspace = %name, "WorkspaceCatalog suspended; skipping reconcile");
        return Ok(Action::requeue(Duration::from_secs(300)));
    }

    info!(workspace = %name, "reconciling WorkspaceCatalog");

    // Resolve required gems → check phase == Loaded for each.
    let gem_api: Api<ArchitectureGem> = Api::all(ctx.client.clone());
    let mut missing_gems: Vec<String> = Vec::new();
    let mut not_loaded_gems: Vec<String> = Vec::new();
    for gem_name in &wsc.spec.required_gems {
        match gem_api.get_opt(gem_name).await? {
            None => missing_gems.push(gem_name.clone()),
            Some(g) => {
                let loaded = g
                    .status
                    .as_ref()
                    .and_then(|s| s.phase.as_ref())
                    .map(|p| matches!(p, GemPhase::Loaded))
                    .unwrap_or(false);
                if !loaded {
                    not_loaded_gems.push(gem_name.clone());
                }
            }
        }
    }
    let gems_loaded = missing_gems.is_empty() && not_loaded_gems.is_empty();

    // Count templates labeled with this workspace.
    let tmpl_api: Api<InfrastructureTemplate> = Api::all(ctx.client.clone());
    let label_selector = format!("{}={}", WORKSPACE_LABEL, name);
    let lp = ListParams::default().labels(&label_selector);
    let mut templates = tmpl_api.list(&lp).await?;
    if crate::controller::template::leaf::settings().adopt {
        let mut patches =
            crate::controller::template::leaf::adoption_patches(&wsc, &templates.items);
        patches.extend(crate::controller::template::leaf::release_patches(
            &wsc,
            &templates.items,
        ));
        if !patches.is_empty() {
            for (ns, leaf, patch) in &patches {
                let api: Api<InfrastructureTemplate> = Api::namespaced(ctx.client.clone(), ns);
                if let Err(e) = api
                    .patch(leaf, &PatchParams::default(), &Patch::Merge(patch))
                    .await
                {
                    warn!(workspace = %name, leaf = %leaf, error = %e, "reconciling a declared leaf's catalog ownership failed");
                }
            }
            info!(workspace = %name, patched = patches.len(), "reconciled declared leaves' catalog ownership");
            templates = tmpl_api.list(&lp).await?;
        }
    }
    let template_count = templates.items.len() as u32;
    request_changed_leaves(&ctx.client, &wsc, &templates.items).await;

    let now = Utc::now();
    let conditions = vec![
        Condition {
            condition_type: "Reachable".to_string(),
            status: "True".to_string(),
            reason: "ReconciledOnce".to_string(),
            message: "Catalog reconciler has run; source reachability probe lands in M2."
                .to_string(),
            last_transition_time: now,
        },
        Condition {
            condition_type: "GemsLoaded".to_string(),
            status: if gems_loaded { "True" } else { "False" }.to_string(),
            reason: gems_loaded_reason(&missing_gems, &not_loaded_gems).to_string(),
            message: gems_loaded_message(&wsc.spec.required_gems, &missing_gems, &not_loaded_gems),
            last_transition_time: now,
        },
        Condition {
            condition_type: "Verified".to_string(),
            status: if gems_loaded { "True" } else { "False" }.to_string(),
            reason: if gems_loaded {
                "AllRequiredGemsLoaded"
            } else {
                "GemsNotReady"
            }
            .to_string(),
            message: if gems_loaded {
                format!(
                    "{} required gem(s) loaded; {} template(s) under reconciliation",
                    wsc.spec.required_gems.len(),
                    template_count
                )
            } else {
                "Verified gate blocked — see GemsLoaded condition".to_string()
            },
            last_transition_time: now,
        },
    ];

    let mut conditions = conditions;
    if let Some(c) = leaf_migration_condition(&ctx, &wsc, &templates.items, now).await {
        conditions.push(c);
    }
    let leaves = crate::controller::template::leaf::catalog_rollup(&templates.items);
    let views = crate::controller::template::leaf::leaf_views(&templates.items);
    let recent_events = record_leaf_transitions(
        &ctx.events,
        &wsc,
        &crate::controller::template::leaf::leaf_transitions(&wsc, &views),
    )
    .await;
    let settled = leaves.as_ref().map_or(true, |l| {
        l.verdict == pangea_leaf::rollup::Verdict::Converged
    });
    let new_status = WorkspaceCatalogStatus {
        template_count,
        verified: gems_loaded,
        last_reconcile_time: Some(now),
        conditions,
        leaves,
        recent_events,
    };

    patch_status_if_changed(&ctx.client, &name, wsc.status.as_ref(), new_status).await?;

    if !gems_loaded {
        warn!(
            workspace = %name,
            missing = ?missing_gems,
            not_loaded = ?not_loaded_gems,
            "WorkspaceCatalog blocked: required gems not ready"
        );
    } else {
        info!(
            workspace = %name,
            template_count,
            "WorkspaceCatalog reconcile complete"
        );
    }

    // 5-min default cadence — same shape as ArchitectureGem reconciler.
    if !settled {
        return Ok(Action::requeue(Duration::from_secs(30)));
    }
    Ok(Action::requeue(Duration::from_secs(300)))
}

pub async fn record_leaf_transitions(
    events: &crate::controller::event_sink::EventSink,
    wsc: &WorkspaceCatalog,
    transitions: &[pangea_leaf::rollup::Transition],
) -> Vec<crate::crd::live_status::RecordedEvent> {
    use kube::Resource;
    let obj_ref = wsc.object_ref(&());
    let key = crate::controller::event_sink::reference_key(&obj_ref);
    let prior = wsc
        .status
        .as_ref()
        .map(|s| s.recent_events.as_slice())
        .unwrap_or(&[]);
    events.seed_ring(&key, prior);
    for t in transitions {
        let note = ["leaf ", t.leaf.as_str(), ": ", t.detail.as_str()].concat();
        let event = kube::runtime::events::Event {
            type_: kube::runtime::events::EventType::Warning,
            reason: t.held.reason().into(),
            note: Some(note),
            action: t.held.reason().into(),
            secondary: None,
        };
        events.record(&obj_ref, &event).await;
    }
    events.ring(&key)
}

async fn request_changed_leaves(
    client: &Client,
    wsc: &WorkspaceCatalog,
    templates: &[InfrastructureTemplate],
) {
    if !crate::controller::generation_filter::honors_reconcile_requests() {
        return;
    }
    let catalog_vars = wsc
        .spec
        .variables
        .as_ref()
        .and_then(|v| serde_json::to_value(v).ok());
    let current: Vec<(String, String)> = templates
        .iter()
        .map(|t| {
            (
                format!("{}/{}", t.namespace().unwrap_or_default(), t.name_any()),
                crate::controller::template::leaf::digest_of(t, catalog_vars.as_ref()),
            )
        })
        .collect();
    let recorded: Vec<Option<&str>> = templates
        .iter()
        .map(|t| {
            t.status
                .as_ref()
                .and_then(|s| s.leaf.as_ref())
                .and_then(|l| l.inputs_digest.as_deref())
        })
        .collect();
    let stale = pangea_leaf::schedule::stale_leaves(
        current
            .iter()
            .zip(&recorded)
            .map(|((name, digest), rec)| (name.as_str(), *rec, digest.as_str())),
    );
    for t in templates {
        let key = format!("{}/{}", t.namespace().unwrap_or_default(), t.name_any());
        if !stale.contains(&key) {
            continue;
        }
        let digest = &current
            .iter()
            .find(|(n, _)| *n == key)
            .expect("listed above")
            .1;
        let already = t.metadata.annotations.as_ref().and_then(|a| {
            a.get(crate::controller::generation_filter::RECONCILE_REQUESTED_ANNOTATION)
        });
        if already == Some(digest) {
            continue;
        }
        let api: Api<InfrastructureTemplate> =
            Api::namespaced(client.clone(), &t.namespace().unwrap_or_default());
        let patch = serde_json::json!({"metadata": {"annotations": {
            crate::controller::generation_filter::RECONCILE_REQUESTED_ANNOTATION: digest
        }}});
        if let Err(e) = api
            .patch(
                &t.name_any(),
                &kube::api::PatchParams::default(),
                &kube::api::Patch::Merge(&patch),
            )
            .await
        {
            warn!(template = %key, error = %e, "leaf reconcile request could not be written");
        }
    }
}

fn gems_loaded_reason(missing: &[String], not_loaded: &[String]) -> &'static str {
    if !missing.is_empty() {
        "GemNotFound"
    } else if !not_loaded.is_empty() {
        "GemNotLoaded"
    } else {
        "AllGemsLoaded"
    }
}

fn gems_loaded_message(required: &[String], missing: &[String], not_loaded: &[String]) -> String {
    if !missing.is_empty() {
        format!(
            "{} required gem(s) have no ArchitectureGem CR: {}",
            missing.len(),
            missing.join(", ")
        )
    } else if !not_loaded.is_empty() {
        format!(
            "{} gem(s) present but not phase=Loaded: {}",
            not_loaded.len(),
            not_loaded.join(", ")
        )
    } else {
        format!("all {} required gem(s) loaded", required.len())
    }
}

/// Patch status only when the computed content differs from what's
/// already on the resource. Same shape as
/// `architecture_gem_controller::patch_status_if_changed` — every
/// WorkspaceCatalog reconcile would otherwise bump
/// `lastReconcileTime` + every condition's `lastTransitionTime`,
/// trigger our own watch, and tighten into a hot loop.
async fn leaf_migration_condition(
    ctx: &Context,
    wsc: &WorkspaceCatalog,
    templates: &[InfrastructureTemplate],
    now: chrono::DateTime<Utc>,
) -> Option<Condition> {
    use crate::controller::template::leaf::{
        migrate_from, migration_step, MigrationStep, LEAF_MIGRATION_CONDITION,
    };
    let (fat_ns, fat_name) = migrate_from(wsc)?;
    let fat_ns = fat_ns.or_else(|| templates.iter().find_map(ResourceExt::namespace));
    let fat = match fat_ns.as_deref() {
        Some(ns) => Api::<InfrastructureTemplate>::namespaced(ctx.client.clone(), ns)
            .get_opt(&fat_name)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let switch = crate::controller::template::leaf::settings().migrate;
    let cond = |status: &str, reason: &str, message: String| Condition {
        condition_type: LEAF_MIGRATION_CONDITION.to_string(),
        status: status.to_string(),
        reason: reason.to_string(),
        message,
        last_transition_time: now,
    };
    match migration_step(wsc, switch, fat.as_ref(), templates) {
        MigrationStep::NotDeclared => None,
        MigrationStep::Done => wsc
            .status
            .as_ref()
            .and_then(|s| {
                s.conditions
                    .iter()
                    .find(|c| c.condition_type == LEAF_MIGRATION_CONDITION)
            })
            .cloned(),
        MigrationStep::Off => Some(cond(
            "False",
            "Off",
            "leaf.migrate is false: the fat row is untouched and the leaves wait".into(),
        )),
        MigrationStep::Wait(m) => Some(cond("False", "Waiting", m)),
        MigrationStep::Refuse(m) => Some(cond("False", "Refused", m)),
        MigrationStep::Run {
            fat,
            pangea_namespace,
            leaves,
        } => {
            let Some(store) = ctx.artifact_store.as_ref() else {
                return Some(cond(
                    "False",
                    "NoDatabase",
                    "no Postgres pool is wired; the move cannot run".into(),
                ));
            };
            let schema = crate::crd::schema_name_for_namespace(&pangea_namespace);
            let outcome = crate::backend::leaf_migration::forward_by_claims(
                store.pool(),
                &schema,
                &fat,
                &pangea_namespace,
                &leaves,
            )
            .await;
            use crate::backend::leaf_migration::Outcome;
            Some(match outcome {
                Ok(Outcome::Migrated(r)) | Ok(Outcome::AlreadyMigrated(r)) => cond(
                    "True",
                    "Migrated",
                    format!(
                        "{} addresses moved into {} leaves; bijection {}",
                        r.count_after,
                        r.leaves.len(),
                        r.hash_after
                    ),
                ),
                Ok(Outcome::Refused(m)) => cond("False", "Refused", m),
                Ok(Outcome::Reversed(_)) => {
                    cond("False", "Reversed", "the move was reversed".into())
                }
                Err(e) => cond("False", "Error", e.to_string()),
            })
        }
    }
}

async fn patch_status_if_changed(
    client: &Client,
    name: &str,
    old: Option<&WorkspaceCatalogStatus>,
    mut new_status: WorkspaceCatalogStatus,
) -> Result<(), Error> {
    if let Some(prev) = old {
        new_status.conditions = crate::controller::status::merge_condition_transitions(
            &prev.conditions,
            new_status.conditions,
        );
        if status_content_equal(prev, &new_status) {
            debug!(workspace = %name, "WorkspaceCatalog status unchanged; skipping patch");
            return Ok(());
        }
    }
    crate::controller::status::patch_status::<WorkspaceCatalog, _>(client, name, &new_status)
        .await?;
    Ok(())
}

fn status_content_equal(a: &WorkspaceCatalogStatus, b: &WorkspaceCatalogStatus) -> bool {
    if a.template_count != b.template_count
        || a.verified != b.verified
        || a.leaves != b.leaves
        || a.recent_events != b.recent_events
    {
        return false;
    }
    if a.conditions.len() != b.conditions.len() {
        return false;
    }
    let _: HashSet<_> = a.conditions.iter().map(|c| &c.condition_type).collect();
    for (ac, bc) in a.conditions.iter().zip(b.conditions.iter()) {
        if ac.condition_type != bc.condition_type
            || ac.status != bc.status
            || ac.reason != bc.reason
            || ac.message != bc.message
        {
            return false;
        }
    }
    true
}

fn error_policy(obj: Arc<WorkspaceCatalog>, err: &Error, ctx: Arc<Context>) -> Action {
    crate::controller::error_policy::run_error_policy(
        &ctx.metrics,
        crate::crd::ControllerKind::WorkspaceCatalog,
        &*obj,
        err,
        Duration::from_secs(60),
    )
}

/// Look up the parent `WorkspaceCatalog` for an
/// `InfrastructureTemplate` via its `pangea.pleme.io/workspace` label.
/// Returns `Ok(None)` if the template carries no workspace label OR
/// the named catalog doesn't exist (templates without a parent
/// catalog continue to reconcile with no workspace-level cascade).
pub async fn parent_catalog_for_template(
    client: &Client,
    template: &InfrastructureTemplate,
) -> Result<Option<WorkspaceCatalog>, kube::Error> {
    let labels = match template.metadata.labels.as_ref() {
        Some(l) => l,
        None => return Ok(None),
    };
    let workspace_name = match labels.get(WORKSPACE_LABEL) {
        Some(n) => n.clone(),
        None => return Ok(None),
    };
    let api: Api<WorkspaceCatalog> = Api::all(client.clone());
    api.get_opt(&workspace_name).await
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoEventApi;

    #[async_trait::async_trait]
    impl crate::controller::event_sink::EventTransport for NoEventApi {
        async fn served(&self) -> crate::controller::event_sink::Served {
            crate::controller::event_sink::Served {
                events_v1: Some(false),
                core_v1: Some(false),
            }
        }

        async fn publish(
            &self,
            _api: crate::controller::event_sink::EventApi,
            _reference: &k8s_openapi::api::core::v1::ObjectReference,
            _event: &kube::runtime::events::Event,
        ) -> Result<(), crate::controller::event_sink::TransportError> {
            Err(crate::controller::event_sink::TransportError::NotServed(
                "none".into(),
            ))
        }
    }

    fn leaf_named(name: &str, phase: crate::crd::Phase) -> InfrastructureTemplate {
        let mut t: InfrastructureTemplate = serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "InfrastructureTemplate",
            "metadata": {
                "name": name, "namespace": "n",
                "labels": {"pangea.pleme.io/workspace": "events-org"},
                "ownerReferences": [{"apiVersion": "pangea.pleme.io/v1alpha1", "kind": "WorkspaceCatalog", "name": "events-org", "uid": "u"}]
            },
            "spec": {"source": {}, "pangeaNamespace": "ns"}
        }))
        .unwrap();
        t.status = Some(crate::crd::InfrastructureTemplateStatus {
            phase: Some(phase),
            last_error: Some("ImportAbsent".into()),
            ..Default::default()
        });
        t
    }

    #[tokio::test]
    async fn the_catalog_records_one_leaf_failed_event_per_transition_into_its_status_ring() {
        use crate::crd::Phase;
        let sink = crate::controller::event_sink::EventSink::new(Arc::new(NoEventApi));
        let mut wsc: WorkspaceCatalog = serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "WorkspaceCatalog",
            "metadata": {"name": "events-org"},
            "spec": {"source": {}}
        }))
        .unwrap();
        let failed = vec![
            leaf_named("events-org-a", Phase::Failed),
            leaf_named("events-org-b", Phase::Ready),
        ];
        for _ in 0..3 {
            let views = crate::controller::template::leaf::leaf_views(&failed);
            let t = crate::controller::template::leaf::leaf_transitions(&wsc, &views);
            let ring = record_leaf_transitions(&sink, &wsc, &t).await;
            wsc.status = Some(WorkspaceCatalogStatus {
                recent_events: ring,
                leaves: crate::controller::template::leaf::catalog_rollup(&failed),
                ..Default::default()
            });
        }
        let ring = &wsc.status.as_ref().unwrap().recent_events;
        assert_eq!(ring.len(), 1);
        assert_eq!(ring[0].reason, "LeafFailed");
        assert!(ring[0].message.contains("events-org-a"));
        let healed = vec![
            leaf_named("events-org-a", Phase::Ready),
            leaf_named("events-org-b", Phase::Ready),
        ];
        let t = crate::controller::template::leaf::leaf_transitions(
            &wsc,
            &crate::controller::template::leaf::leaf_views(&healed),
        );
        assert!(t.is_empty());
        let t = crate::controller::template::leaf::leaf_transitions(
            &wsc,
            &crate::controller::template::leaf::leaf_views(&failed),
        );
        assert_eq!(t.len(), 1);
    }

    fn cond(t: &str, s: &str, r: &str, m: &str, ts: chrono::DateTime<Utc>) -> Condition {
        Condition {
            condition_type: t.to_string(),
            status: s.to_string(),
            reason: r.to_string(),
            message: m.to_string(),
            last_transition_time: ts,
        }
    }

    #[test]
    fn merge_keeps_old_timestamp_when_condition_unchanged() {
        let old_ts = Utc::now() - chrono::Duration::hours(2);
        let new_ts = Utc::now();
        let prev = vec![cond("Verified", "True", "AllGemsLoaded", "msg", old_ts)];
        let new = vec![cond("Verified", "True", "AllGemsLoaded", "msg", new_ts)];
        let merged = crate::controller::status::merge_condition_transitions(&prev, new);
        assert_eq!(merged[0].last_transition_time, old_ts);
    }

    #[test]
    fn merge_uses_new_timestamp_on_transition() {
        let old_ts = Utc::now() - chrono::Duration::hours(2);
        let new_ts = Utc::now();
        let prev = vec![cond("Verified", "False", "GemsNotReady", "blocked", old_ts)];
        let new = vec![cond("Verified", "True", "AllGemsLoaded", "ok", new_ts)];
        let merged = crate::controller::status::merge_condition_transitions(&prev, new);
        assert_eq!(merged[0].last_transition_time, new_ts);
    }

    fn mk_status(
        template_count: u32,
        verified: bool,
        conds: Vec<Condition>,
    ) -> WorkspaceCatalogStatus {
        WorkspaceCatalogStatus {
            template_count,
            verified,
            last_reconcile_time: Some(Utc::now()),
            conditions: conds,
            leaves: None,
            recent_events: Vec::new(),
        }
    }

    #[test]
    fn unequal_when_the_leaf_rollup_moves() {
        let a = mk_status(2, true, vec![]);
        let mut b = mk_status(2, true, vec![]);
        b.leaves = Some(pangea_leaf::rollup::LeavesRollup::default());
        assert!(!status_content_equal(&a, &b));
    }

    #[test]
    fn equal_when_only_last_reconcile_time_differs() {
        let now = Utc::now();
        let cs = vec![cond("Verified", "True", "AllGemsLoaded", "ok", now)];
        let mut a = mk_status(3, true, cs.clone());
        let mut b = mk_status(3, true, cs);
        a.last_reconcile_time = Some(now - chrono::Duration::hours(1));
        b.last_reconcile_time = Some(now);
        assert!(status_content_equal(&a, &b));
    }

    #[test]
    fn unequal_when_template_count_differs() {
        let cs = vec![cond("Verified", "True", "AllGemsLoaded", "ok", Utc::now())];
        let a = mk_status(3, true, cs.clone());
        let b = mk_status(4, true, cs);
        assert!(!status_content_equal(&a, &b));
    }

    #[test]
    fn unequal_when_verified_flips() {
        let cs = vec![cond("Verified", "True", "AllGemsLoaded", "ok", Utc::now())];
        let a = mk_status(3, true, cs.clone());
        let b = mk_status(3, false, cs);
        assert!(!status_content_equal(&a, &b));
    }

    #[test]
    fn unequal_when_condition_message_differs() {
        let now = Utc::now();
        let a = mk_status(3, true, vec![cond("Verified", "True", "OK", "msg-a", now)]);
        let b = mk_status(3, true, vec![cond("Verified", "True", "OK", "msg-b", now)]);
        assert!(!status_content_equal(&a, &b));
    }

    #[test]
    fn gems_loaded_reason_picks_missing_first() {
        assert_eq!(
            gems_loaded_reason(&["x".into()], &["y".into()]),
            "GemNotFound"
        );
        assert_eq!(gems_loaded_reason(&[], &["y".into()]), "GemNotLoaded");
        assert_eq!(gems_loaded_reason(&[], &[]), "AllGemsLoaded");
    }

    #[test]
    fn gems_loaded_message_lists_missing() {
        let m = gems_loaded_message(&["a".into(), "b".into()], &["a".into()], &[]);
        assert!(m.contains("a"));
        assert!(m.contains("1 required gem"));
    }

    #[test]
    fn gems_loaded_message_lists_not_loaded() {
        let m = gems_loaded_message(&["a".into(), "b".into()], &[], &["b".into()]);
        assert!(m.contains("b"));
        assert!(m.contains("not phase=Loaded"));
    }

    #[test]
    fn gems_loaded_message_all_ok() {
        let m = gems_loaded_message(&["a".into(), "b".into()], &[], &[]);
        assert!(m.contains("all 2 required gem"));
    }
}
