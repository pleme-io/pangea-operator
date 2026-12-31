//! Kubernetes controller components for the Pangea Operator.
//!
//! This module contains the reconciliation logic for all custom resources:
//! InfrastructureTemplate, PangeaNamespace, InfrastructureFlow, PackerBuild,
//! AmiTest, and ImagePipeline.

pub mod adopt;
pub mod anomaly;
pub mod anomaly_emitter;
pub mod anomaly_tracker;
pub mod architecture_gem_controller;
pub mod config_cascade;
pub mod conflict;
pub mod error_policy;
pub mod escalation;
pub mod escalation_handlers;
pub mod event_sink;
pub mod finalizer;
pub mod fleet_status_controller;
mod flow_controller;
pub mod flow_scheduler;
pub mod generation_filter;
pub mod import;
pub mod lifecycle;
pub mod operator_policy_cache;
pub mod operator_policy_controller;
pub mod policy_cascade;
pub mod policy_gate;
pub mod policy_pipeline;
pub mod post_reconcile_pipeline;
pub mod progress;
pub mod reactive;
pub mod reconcile_scheduler;
mod reconciler;
pub mod reconciliation_loop_controller;
pub mod routing;
pub mod scheduling;
pub mod settling;
pub mod shard_lifecycle;
pub mod status;
pub mod status_patch;
pub use pangea_leaf::dag as template_dag;
pub mod template_dependency;
pub mod template_phase;
pub mod workspace_budget;
pub mod workspace_catalog_controller;
pub mod workspace_lifecycle;
// `pub` (superset of `pub(crate)`): magma reuses template::provider_creds AND
// the staleness_honesty integration test drives template::freshness.
mod ami_test_controller;
mod compliance_binding_controller;
mod compliance_schedule_controller;
mod dashboard_controller;
mod image_pipeline_controller;
mod namespace_controller;
mod packer_build_controller;
mod synthesizer_format_controller;
pub mod template;
mod template_controller;

pub use ami_test_controller::AmiTestController;
pub use compliance_binding_controller::ComplianceBindingController;
pub use compliance_schedule_controller::ComplianceScheduleController;
pub use dashboard_controller::DashboardController;
pub use flow_controller::FlowController;
pub use image_pipeline_controller::ImagePipelineController;
pub use namespace_controller::NamespaceController;
pub use operator_policy_controller::OperatorPolicyController;
pub use packer_build_controller::PackerBuildController;
pub use reconciler::*;
pub use synthesizer_format_controller::SynthesizerFormatController;
pub use template_controller::TemplateController;

use crate::backend::StateBackend;
use crate::error::Result;
use crate::executor::{
    ExecutorBackend, ExecutorConfig, IacExecutor, PackerExecutor, TofuExecutor, WorkspaceManager,
};
use kube::Client;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

/// Marker error: an executor selection resolved (directly, or via a
/// feature-gated degrade) to an EFFECTIVE `Tofu` backend while
/// `PANGEA_FORBID_TOFU` is set. Carries no template name — the call
/// site (which has the CR in hand) attaches that when converting to
/// [`crate::error::Error::TofuForbidden`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TofuForbiddenSelection;

/// Pure executor-routing decision, extracted from `executor_for_checked`
/// / `executor_for_checked_with_creds` so the chokepoint is
/// unit-testable without constructing a `ControllerState` (which needs
/// a live `kube::Client`) — mirrors the pure-logic-extraction
/// convention in `controller::policy_gate::evaluate`.
///
/// `chosen` is the CR/env-resolved backend (`ExecutorBackend::resolve`).
/// `magma_available` reflects whether THIS build was compiled with the
/// `executor_magma` feature (pass `cfg!(feature = "executor_magma")`).
/// When it's off, a resolved `Magma` choice silently DEGRADES to tofu
/// at the call site (`magma_executor_for`'s
/// `#[cfg(not(feature = "executor_magma"))]` arm always returns the
/// tofu executor), so the EFFECTIVE backend that will actually run is
/// tofu even though `chosen` reads `Magma`. `forbid_tofu` must
/// therefore gate on the EFFECTIVE backend, not the pre-degrade
/// `chosen` value — checking `chosen == Tofu` alone let a
/// `spec.executor=magma` CR on an executor_magma-less build silently
/// run forbidden tofu (a live bug: `PANGEA_FORBID_TOFU` never fired
/// because `chosen` read `Magma`, not `Tofu`).
///
/// Per the org ★★ MAGMA-NATIVE directive: an effective `Tofu`
/// selection while `PANGEA_FORBID_TOFU` is set must fail loud, never
/// silently build/run a tofu executor.
pub fn resolve_and_check(
    chosen: ExecutorBackend,
    magma_available: bool,
    forbid_tofu: bool,
) -> std::result::Result<ExecutorBackend, TofuForbiddenSelection> {
    let effective = if chosen == ExecutorBackend::Magma && !magma_available {
        ExecutorBackend::Tofu
    } else {
        chosen
    };
    if effective == ExecutorBackend::Tofu && forbid_tofu {
        return Err(TofuForbiddenSelection);
    }
    Ok(chosen)
}

/// What to do when a template with a finalizer is being deleted.
///
/// A closed enum rather than two booleans threaded through the controller, so a
/// third case cannot be added later without every match arm being revisited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionDecision {
    /// Destroy the infrastructure, then release the finalizer. The normal path.
    Destroy,
    /// Refuse to destroy and keep the finalizer. Correct ONLY while the escape
    /// hatch (edit the spec, re-delete) is reachable.
    BlockAndRequeue,
    /// Refuse to destroy but RELEASE the finalizer, leaving the infrastructure
    /// intact and unmanaged. The namespace is terminating, so blocking would
    /// deadlock it forever.
    OrphanAndRelease,
}

/// The deletion decision, as a pure function of the two facts that matter.
///
/// Extracted from the controller so it is exhaustively testable: this is a
/// destructive path, and the case that bit us was invisible precisely because it
/// was inline in an async reconcile that needs a live apiserver to exercise.
/// Whether a break-glass destroy authorization is present, valid, and for THIS
/// template. Computed by the caller (it needs the CR's name and the clock);
/// this module keeps the decision pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyAuthority {
    /// No authorization block, or one that is expired, or one naming a
    /// different template. All three are the same answer: not authorized.
    Absent,
    /// A present, unexpired authorization naming this template.
    Granted,
}

/// Resolve a destroy authorization to a yes/no, purely.
///
/// Three ways to be `Absent`, and they are deliberately indistinguishable to
/// the caller — a destroy that does not happen does not owe the caller a reason
/// to try harder:
///   * no authorization block at all (the overwhelmingly common case),
///   * one whose `template` names a DIFFERENT template (the copy-paste case a
///     templating pass produces),
///   * one whose `expires_at` has passed, or does not parse as RFC3339.
///
/// An unparseable expiry is treated as EXPIRED rather than as an error. A
/// malformed timestamp on a destroy authorization is not a reason to destroy.
#[must_use]
pub fn destroy_authority(
    auth: Option<&crate::crd::infrastructure_template::DestroyAuthorization>,
    template_name: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> DestroyAuthority {
    let Some(auth) = auth else {
        return DestroyAuthority::Absent;
    };
    if auth.template != template_name {
        return DestroyAuthority::Absent;
    }
    match chrono::DateTime::parse_from_rfc3339(&auth.expires_at) {
        Ok(expiry) if expiry.with_timezone(&chrono::Utc) > now => DestroyAuthority::Granted,
        _ => DestroyAuthority::Absent,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatchedAuthority {
    Fresh,
    Latched,
    Withdrawn,
    Absent,
}

impl LatchedAuthority {
    #[must_use]
    pub const fn authority(self) -> DestroyAuthority {
        match self {
            Self::Fresh | Self::Latched => DestroyAuthority::Granted,
            Self::Withdrawn | Self::Absent => DestroyAuthority::Absent,
        }
    }
}

#[must_use]
pub fn latched_destroy_authority(
    auth: Option<&crate::crd::infrastructure_template::DestroyAuthorization>,
    latch: Option<&crate::crd::DestroyLatch>,
    template_name: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> LatchedAuthority {
    match (destroy_authority(auth, template_name, now), latch) {
        (DestroyAuthority::Granted, _) => LatchedAuthority::Fresh,
        (DestroyAuthority::Absent, None) => LatchedAuthority::Absent,
        (DestroyAuthority::Absent, Some(l)) if l.holds(auth, template_name) => {
            LatchedAuthority::Latched
        }
        (DestroyAuthority::Absent, Some(_)) => LatchedAuthority::Withdrawn,
    }
}

/// The deletion decision, as a pure function of the three facts that matter.
///
/// ## Two keys, not one
///
/// `destroy_protection = false` alone no longer destroys. It removes the
/// REFUSAL; [`DestroyAuthority::Granted`] supplies the INTENT. A destroy needs
/// both.
///
/// The reason is the asymmetry of the mistake. Every other action this operator
/// takes is re-appliable — a wrong plan is re-planned, a wrong apply is
/// corrected on the next tick by the same loop that made it. A destroy is not:
/// the resource is gone, and the fleet posture is ABSORB, never destroy (an
/// out-of-band resource is adopted via `importHints`; a retired one is
/// configured off, per ★★ MODULARIZE, DON'T DELETE). One boolean can reach the
/// unrecoverable action through a templating accident, a bad merge, or a copied
/// example. Two, one of which must name a human, a reason, an expiry, and this
/// specific template, cannot be arrived at by drift.
///
/// Mirrors breathe's `writeIntent`, where `write` REQUIRES `authorizedBy`.
#[must_use]
pub const fn deletion_decision(
    destroy_protection: bool,
    namespace_terminating: bool,
    authority: DestroyAuthority,
) -> DeletionDecision {
    // Unprotected but UNAUTHORIZED is the case the old two-argument signature
    // could not express, and it is the common one: a template that simply never
    // mentioned destroyProtection used to be destroyable by silence.
    //
    // It orphans rather than blocks. Blocking would deadlock a terminating
    // namespace exactly the way destroyProtection did on camelot-eks
    // 2026-08-05, and the whole point of that fix was that an orphaned-but-alive
    // resource is recoverable by re-declaring the template, while a cluster
    // whose GitOps cannot apply is not.
    if matches!(authority, DestroyAuthority::Absent) {
        return DeletionDecision::OrphanAndRelease;
    }

    match (destroy_protection, namespace_terminating) {
        // Unprotected AND authorized: the only path to a destroy.
        (false, _) => DeletionDecision::Destroy,
        // Protected, namespace alive: block. The operator can flip
        // destroyProtection and re-delete, so blocking is recoverable.
        (true, false) => DeletionDecision::BlockAndRequeue,
        // Protected AND the namespace is going away: blocking is a DEADLOCK —
        // no write into a terminating namespace can ever land, so the spec can
        // never be edited and the finalizer is never released. Honour what the
        // flag MEANS (do not destroy) and drop what it merely IMPLEMENTS
        // (blocking the CR's removal).
        (true, true) => DeletionDecision::OrphanAndRelease,
    }
}

#[must_use]
pub const fn effective_destroy_protection(
    destroy_protection: bool,
    lifecycle: crate::crd::LeafLifecycle,
) -> bool {
    destroy_protection || matches!(lifecycle, crate::crd::LeafLifecycle::Persistent)
}

/// Is this namespace terminating?
///
/// Exists for exactly one decision: whether a CR's deletion was driven by its
/// NAMESPACE going away rather than by someone deleting the CR. The two look
/// identical on the object (both are just a `deletionTimestamp`), but they have
/// opposite correct behaviours when a finalizer wants to block:
///
///   * CR deleted by a human    — blocking is fine. The escape hatch (edit the
///                                spec, then re-delete) is reachable.
///   * namespace terminating    — blocking is a DEADLOCK. Every write into a
///                                terminating namespace is Forbidden, so no spec
///                                edit can ever land, so the finalizer is never
///                                released, so the namespace never finishes.
///
/// FAILS OPEN, deliberately: an unreadable namespace returns `false`, which
/// preserves today's blocking behaviour. The alternative — treating a failed
/// read as "terminating" — would release finalizers and orphan infrastructure on
/// a transient apiserver blip, and that error is unrecoverable in the direction
/// that matters.
pub async fn namespace_is_terminating(client: &kube::Client, namespace: &str) -> bool {
    use k8s_openapi::api::core::v1::Namespace;
    use kube::Api;

    let api: Api<Namespace> = Api::all(client.clone());
    match api.get(namespace).await {
        Ok(ns) => {
            ns.metadata.deletion_timestamp.is_some()
                || ns
                    .status
                    .as_ref()
                    .and_then(|s| s.phase.as_deref())
                    .is_some_and(|p| p == "Terminating")
        }
        Err(e) => {
            tracing::warn!(
                namespace = %namespace,
                error = %e,
                "namespace_is_terminating: read failed — assuming NOT terminating so finalizer \
                 behaviour is unchanged; a transient read must never orphan infrastructure",
            );
            false
        }
    }
}

/// Shared state for all controllers.
#[derive(Clone)]
pub struct ControllerState {
    /// Kubernetes client.
    pub client: Client,

    /// Metrics registry.
    pub metrics: Arc<crate::observability::Metrics>,

    /// PostgreSQL connection pool (if configured).
    pub db_pool: Option<Arc<RwLock<sqlx::PgPool>>>,

    /// IaC executor for running infrastructure commands. Polymorphic
    /// over `Arc<dyn IacExecutor>`. This field holds the always-built
    /// `TofuExecutor` (subprocess) — it is the explicit fallback when
    /// magma is the resolved backend but unavailable (feature off or
    /// no state backend). Per
    /// `docs/design/0005-autonomic-convergence-on-magma.md`. Use
    /// `executor_for(template)` to pick the per-CR backend (magma by
    /// default, tofu on explicit opt-out).
    pub executor: Arc<dyn IacExecutor>,

    /// The operator-wide default backend choice, derived from the
    /// `PANGEA_EXECUTOR` env var at startup (falls back to `Magma`).
    /// `executor_for(template)` uses this as the fallback when a CR
    /// doesn't set its own `spec.executor`.
    pub default_backend: ExecutorBackend,

    /// Shared state backend (OpenTofu state in PostgreSQL via the
    /// operator's `StateStore`). `Some` once a PG pool is wired in
    /// (`with_db_pool`); `None` otherwise. The magma executor reads
    /// and writes the SAME tofu-format state rows through this
    /// backend (keyed by the per-CR schema/template/state triple),
    /// so a per-CR magma↔tofu switch never forks state. When `None`,
    /// `executor_for` cannot build a `MagmaExecutor` and falls back
    /// to tofu.
    pub state_backend: Option<Arc<dyn StateBackend>>,

    /// Postgres-backed durable artifact store for the magma execution
    /// path (rendered config / plan / bundle, plus the atomic
    /// state+bundle apply commit). `Some` once a PG pool is wired in
    /// (`with_db_pool`); `None` otherwise. When `Some`, the
    /// `MagmaExecutor` runs fully DB-backed + zero-disk (per the org
    /// ★★ MAGMA-NATIVE EXECUTION directive); when `None`, magma falls
    /// back to its workspace-dir disk artifacts. Shares the one pool
    /// the `state_backend` derives from.
    pub artifact_store: Option<Arc<crate::backend::ArtifactStore>>,

    /// Postgres advisory-lock manager guarding per-template mutating
    /// dispatch (`handle_applying` / `handle_destroying`). `Some` once a
    /// PG pool is wired in (`with_db_pool`); `None` otherwise (a rare
    /// DB-less deployment — nothing to serialize against in that mode,
    /// since `state_backend`/`artifact_store` are also `None` then and
    /// only `TofuExecutor`'s workspace-declared backend is in play).
    ///
    /// Exists to close a real gap: the operator's only concurrency guard
    /// against two pods reconciling the SAME template at once was the
    /// Lease-based `LeaderElector` — advisory, unfenced, and explicitly
    /// designed to tolerate an overlapping pod pair during a
    /// `RollingUpdate` (see `leader.rs`'s module doc). A missed lease
    /// renewal during a long apply could let two pods both reach
    /// `handle_applying`/`handle_destroying` for the same CR and issue
    /// real, unguarded create/update/destroy provider RPCs concurrently
    /// — the same class of harm as the state-wipe/duplicate-VPC
    /// postmortem, via a different mechanism (leader-election
    /// split-brain rather than state corruption). `StateLock` itself
    /// (`backend/lock.rs`) was fully built + tested but had zero callers
    /// before this field; shared across pods via the same Postgres pool
    /// `state_backend` uses, so the lock is real cross-pod mutual
    /// exclusion, not per-process.
    pub state_lock: Option<Arc<crate::backend::StateLock>>,

    /// Packer executor for running AMI build commands.
    pub packer_executor: Arc<PackerExecutor>,

    /// Workspace manager for isolated template directories.
    pub workspace_manager: Arc<WorkspaceManager>,

    /// Compiler backend — HTTP sidecar today, embedded magnus when
    /// `embedded_ruby` is feature-on + `PANGEA_COMPILER_BACKEND=embedded`.
    pub compiler_backend: Arc<dyn crate::ruby::CompilerBackend>,

    /// Routing-delivery client — pings ntfy / Slack / GitHub when a
    /// reactive policy fires. Configured via PANGEA_NTFY_BASE_URL
    /// (defaults to https://ntfy.sh).
    pub routing_client: Arc<routing::RoutingClient>,

    /// In-memory snapshot of `OperatorPolicy/default`. Read by every
    /// reconciler via `policy_gate::check_operator_policy` to honor
    /// the fleet-wide kill-switch + per-controller suspends. Updated
    /// by the `operator_policy_watcher` task.
    pub operator_policy: Arc<operator_policy_cache::OperatorPolicyCache>,

    /// Anomaly recurrence tracker — observes (template, error_signature)
    /// pairs and counts recurrence. Per-process in v1 (lost on
    /// restart); slice-N swaps for sqlx-backed persistent impl
    /// behind the same `RecurrenceObserver` trait so the swap is
    /// local. Read by `handle_compile_failure` to surface "this
    /// error has now repeated N times" in tracing + (slice-4)
    /// `.status.anomalies[]`. See
    /// `project_controller_detection_axis.md` (known-unknowns axis).
    pub anomaly_tracker: Arc<dyn anomaly_tracker::RecurrenceObserver>,

    /// Registry of escalation-action handlers — one impl per
    /// `EscalationAction` variant. Read by `handle_compile_failure`
    /// (and future failure paths) to dispatch the recovery action
    /// behind a trait. Slice-5 RefreshSource / ReloadGems /
    /// RecycleWorkers handlers slot in by replacing the no-op impls
    /// in `EscalationHandlerRegistry::pangea_default()`; the trait
    /// shape stays so call sites don't change.
    /// See `project_escalation_ladder.md`.
    pub escalation_handlers: Arc<escalation_handlers::EscalationHandlerRegistry>,

    /// Composite anomaly emitter — fans the per-failure
    /// `AnomalySummary` to every configured sink (tracing, Prometheus,
    /// future: status field, k8s Events, GraphQL stream). Slice-4
    /// adds new emitters by appending to this composite, not by
    /// editing each call site. See `anomaly_emitter.rs` +
    /// `project_controller_detection_axis.md` (expose axis).
    pub anomaly_emitter: Arc<dyn anomaly_emitter::AnomalyEmitter>,

    /// Workspace-scoped concurrency admission budget — the no-crash
    /// bound wired into live dispatch. Before an expensive phase
    /// (Compiling|Planning|Applying) does its provider-RPC / compile
    /// work, `dispatch_template_phase` acquires a permit scoped to the
    /// template's workspace; when that workspace (or the global pool)
    /// is at cap, the phase is deferred (requeued), never dropped, and
    /// `pangea_admission_deferred_total` ticks. This bounds concurrent
    /// expensive work so the operator can hold a large pending set
    /// without crashing, and no workspace can starve the others
    /// (cross-scope isolation). Caps come from
    /// `PANGEA_BUDGET_PER_WORKSPACE` / `PANGEA_BUDGET_GLOBAL` (defaults
    /// 4 / 16 — generous, a no-op at current fleet scale, the bound for
    /// when scale grows). The generic primitive is
    /// `controller::scheduling::FairBudget` (a subset of the fleet
    /// `shigoto-budget::BudgetTree`); ordering (`shigoto-rank`) plugs
    /// in once dispatch grows a central pending set (S2/S3).
    pub workspace_budgets: Arc<workspace_budget::WorkspaceBudgets>,
    pub leaf_gate: Arc<template::leaf_gate::LeafGate>,

    /// Executor call timeout (`PANGEA_TIMEOUT`, default 600s). Applied
    /// to `TofuExecutor` at construction (the subprocess spawn already
    /// enforces it) AND threaded into `MagmaWorkspaceRunner` so its
    /// plan/apply/destroy calls are ALSO bounded — 2026-07-17, a real
    /// live incident: a magma provider RPC hung with zero timeout
    /// protection on the in-process path, silently blocking a
    /// template's reconcile for 5+ minutes per attempt with no
    /// `plan failed` / error surfaced at all — the only thing that ever
    /// moved it was a SEPARATE reactive-policy PhaseTimeout watchdog
    /// forcing a status reset, which doesn't cancel the original hung
    /// task (a zombie-task leak) and gives no typed signal of what
    /// actually happened. `Error::Timeout(u64)` already existed
    /// (typed, `FailureKind::Transient`, `is_retryable()`) but was never
    /// constructed anywhere for the magma path — this wires the
    /// existing, already-designed variant to the one gap that needed
    /// it, per ★★ UNREPRESENTABILITY: a hang is not a state a bounded
    /// executor call can be in.
    pub executor_timeout: Duration,

    pub progress: Arc<progress::ProgressRegistry>,

    pub passes: Arc<template::pass_registry::PassRegistry>,

    pub events: Arc<event_sink::EventSink>,

    pub forget: Option<Arc<template::forget::Forget>>,
}

impl ControllerState {
    /// Create new controller state with executor configuration.
    pub async fn new(
        client: Client,
        metrics: Arc<crate::observability::Metrics>,
        executor_config: ExecutorConfig,
        compiler_backend: Arc<dyn crate::ruby::CompilerBackend>,
        budget_cfg: workspace_budget::BudgetConfig,
    ) -> Result<Self> {
        // Default backend selection: env var → magma default. The
        // CR-level override happens in `executor_for(template)`.
        let default_backend =
            ExecutorBackend::resolve(None, std::env::var("PANGEA_EXECUTOR").ok().as_deref());
        let executor: Arc<dyn IacExecutor> = Arc::new(TofuExecutor::new(
            executor_config.tofu_binary.clone(),
            Duration::from_secs(executor_config.timeout_secs),
            executor_config.verbose,
        ));

        let packer_executor = Arc::new(PackerExecutor::new(
            executor_config.packer_binary.clone(),
            Duration::from_secs(executor_config.packer_timeout_secs),
            executor_config.verbose,
        ));

        let workspace_manager = Arc::new(WorkspaceManager::new(
            executor_config.workspace_base.clone(),
        ));

        // Ensure workspace base directory exists
        workspace_manager.init().await?;

        let anomaly_emitter_arc: Arc<dyn anomaly_emitter::AnomalyEmitter> = Arc::new(
            anomaly_emitter::CompositeEmitter::pangea_default(metrics.clone()),
        );

        let workspace_budgets = workspace_budget::WorkspaceBudgets::new(budget_cfg);

        let events = Arc::new(event_sink::EventSink::for_client(client.clone()));
        events.discover().await;

        Ok(Self {
            client,
            metrics,
            db_pool: None,
            executor,
            default_backend,
            state_backend: None,
            artifact_store: None,
            state_lock: None,
            packer_executor,
            workspace_manager: workspace_manager.clone(),
            compiler_backend,
            routing_client: Arc::new(routing::RoutingClient::from_env()),
            operator_policy: Arc::new(operator_policy_cache::OperatorPolicyCache::new_permissive()),
            anomaly_tracker: Arc::new(anomaly_tracker::InMemoryRecurrenceTracker::new()),
            escalation_handlers: Arc::new(
                escalation_handlers::EscalationHandlerRegistry::pangea_default(
                    workspace_manager.clone(),
                ),
            ),
            anomaly_emitter: anomaly_emitter_arc,
            workspace_budgets,
            leaf_gate: Arc::new(template::leaf_gate::LeafGate::default()),
            executor_timeout: Duration::from_secs(executor_config.timeout_secs),
            progress: Arc::new(progress::ProgressRegistry::new()),
            passes: Arc::new(template::pass_registry::PassRegistry::default()),
            events,
            forget: None,
        })
    }

    /// Resolve which `IacExecutor` impl handles a CR. Honors the
    /// CR's `spec.executor` first, then `default_backend` (which
    /// itself came from `PANGEA_EXECUTOR` or the `Magma` default).
    ///
    /// Routing:
    ///   * Resolved == `Magma`, the `executor_magma` feature is on,
    ///     AND a state backend is available → build a fresh
    ///     `MagmaExecutor` whose state backend is the operator's
    ///     `PostgresStateBackend`, encoded in `BackendShape::Tofu`
    ///     so it reads/writes the SAME state bytes tofu writes, keyed
    ///     by the per-CR `(schema, template, state)` triple.
    ///   * Otherwise (resolved == `Tofu`, feature off, or no state
    ///     backend) → the always-built shared `TofuExecutor`. Never
    ///     panics: a missing backend silently falls back to tofu.
    ///
    /// Per `docs/design/0005-autonomic-convergence-on-magma.md`.
    /// ── ★★ RETURNS `ExecutorInfo`, NOT `IacExecutor`, AND THAT IS THE POINT ──
    ///
    /// This resolves WHICH executor backs a CR. It does **not** resolve
    /// `spec.providerCredentials`, so nothing obtained here may talk to a
    /// provider — and since 2026-09-11 the type says so: the returned
    /// `ExecutorInfo` exposes only `name()` and `backend_descriptor()`.
    ///
    /// It used to return a full `Arc<dyn IacExecutor>`, identical in type to
    /// what the credential-aware accessor returns, so picking the wrong one
    /// compiled. Three call sites picked wrong — a Ready-phase drift plan, a
    /// conflict-attribute gather that discarded its own error, and the import
    /// prepass — and every one of them issued anonymous provider requests that
    /// failed as rate-limit errors rather than as auth errors, which is why it
    /// took 54 days to notice.
    ///
    /// If you need to plan, apply, import, refresh or read plan output, use
    /// [`executor_for_checked_with_creds`](Self::executor_for_checked_with_creds).
    /// You cannot get there from here, by construction.
    pub fn executor_for(
        &self,
        template: &crate::crd::InfrastructureTemplate,
    ) -> Arc<dyn crate::executor::iac_executor::ExecutorInfo> {
        let chosen = ExecutorBackend::resolve(
            template.spec.executor.as_deref(),
            Some(self.default_backend.label()),
        );

        // The upcasts are the narrowing doing its job: both arms build a full
        // `IacExecutor` (that is what routing selects), and widening the RETURN
        // to `ExecutorInfo` is what stops a caller reaching the provider methods
        // on an executor whose credentials were never resolved.
        match chosen {
            ExecutorBackend::Magma => self.magma_executor_for(template)
                as Arc<dyn crate::executor::iac_executor::ExecutorInfo>,
            ExecutorBackend::Tofu => {
                Arc::clone(&self.executor) as Arc<dyn crate::executor::iac_executor::ExecutorInfo>
            }
        }
    }

    /// Like [`executor_for`](Self::executor_for) but enforces the
    /// `PANGEA_FORBID_TOFU` config gate: when the env var is truthy AND
    /// resolution selects tofu (whether by `spec.executor=tofu` or as
    /// the fallback), this returns a typed [`Error::TofuForbidden`]
    /// naming the template instead of silently building a tofu
    /// executor.
    ///
    /// Per the org ★★ MAGMA-NATIVE directive, tofu may only run by
    /// explicit config, never a silent fallback. The reconcile path
    /// (plan / apply) resolves through this checked variant so a
    /// forbidden tofu selection surfaces as a loud cycle error
    /// (`status.lastError`) and the apply never runs tofu. The
    /// infallible `executor_for` stays for non-mutating call sites
    /// (cycle-receipt labeling) where the choice is only being read,
    /// not used to mutate infrastructure.
    ///
    /// This makes the "silently ran tofu for spec.executor=magma"
    /// class (flake.nix:358 comment, caught by the rio-health-check
    /// canary 2026-05-27) unrepresentable on the apply path — including
    /// on a build compiled WITHOUT the `executor_magma` feature, where
    /// `resolve_and_check`'s `magma_available` param makes the silent
    /// magma→tofu degrade subject to the same forbid check (see its
    /// doc comment).
    pub fn executor_for_checked(
        &self,
        template: &crate::crd::InfrastructureTemplate,
    ) -> Result<Arc<dyn IacExecutor>> {
        use kube::ResourceExt;

        let chosen = ExecutorBackend::resolve(
            template.spec.executor.as_deref(),
            Some(self.default_backend.label()),
        );

        resolve_and_check(
            chosen,
            cfg!(feature = "executor_magma"),
            crate::executor::backend_select::forbid_tofu_from_env(),
        )
        .map_err(
            |TofuForbiddenSelection| crate::error::Error::TofuForbidden {
                template: template.name_any(),
                reason: "PANGEA_FORBID_TOFU is unset or true; tofu is forbidden by default"
                    .to_string(),
            },
        )?;

        Ok(match chosen {
            ExecutorBackend::Magma => self.magma_executor_for(template),
            ExecutorBackend::Tofu => Arc::clone(&self.executor),
        })
    }

    /// Build a magma-backed `IacExecutor` for this CR, or fall back
    /// to the shared tofu executor when magma is unavailable.
    ///
    /// When the `executor_magma` feature is OFF this is a thin
    /// shim that always returns the tofu executor, so the resolver
    /// above compiles and behaves identically in a tofu-only build.
    #[cfg(feature = "executor_magma")]
    fn magma_executor_for(
        &self,
        template: &crate::crd::InfrastructureTemplate,
    ) -> Arc<dyn IacExecutor> {
        // Sync construction: no spec.providerCredentials forwarding
        // (resolving k8s Secrets is async). Non-mutating call sites
        // (cycle-receipt labeling, plan-gate, runner build for plan)
        // use this. The mutating apply/destroy path resolves creds via
        // `magma_executor_for_with_creds` and threads them in.
        self.magma_executor_with_provider_configs(
            template,
            std::collections::BTreeMap::new(),
            Default::default(),
        )
    }

    /// Build a magma-backed `IacExecutor` for this CR with
    /// `spec.providerCredentials` already resolved into per-provider
    /// config-objects (keyed by terraform provider local name).
    ///
    /// Shared by the sync `magma_executor_for` (empty map) and the
    /// async `magma_executor_for_with_creds` (resolved map). Centralizes
    /// the per-CR state-key derivation + config wiring so the two entry
    /// points can't drift.
    #[cfg(feature = "executor_magma")]
    fn magma_executor_with_provider_configs(
        &self,
        template: &crate::crd::InfrastructureTemplate,
        provider_configs: std::collections::BTreeMap<String, serde_json::Value>,
        input_variables: crate::executor::input_variables::InputVariables,
    ) -> Arc<dyn IacExecutor> {
        use crate::executor::{MagmaExecutor, MagmaExecutorConfig};
        use kube::ResourceExt;
        use magma_operator_backend::BackendShape;

        // Magma needs the shared state backend to read/write the
        // existing tofu-format state. No backend → fall back to tofu
        // (never panic).
        let Some(state_backend) = self.state_backend.clone() else {
            tracing::warn!(
                template = %template.name_any(),
                "executor=magma requested but no state backend is wired in; \
                 falling back to tofu",
            );
            return Arc::clone(&self.executor);
        };

        // Per-CR state key. MUST match the keys tofu's pg backend
        // (BackendConfigGenerator) uses so magma reads tofu's SAME live
        // rows — no data migration:
        //   * schema_name   = crd::template_schema_name(template) —
        //                     the ONE derivation (crd::schema_identity),
        //                     which is `{default prefix}{pangeaNamespace}`.
        //   * template_name = the CR name (`name_any()`).
        //   * state_name    = "default" (OpenTofu default workspace).
        // TofuPgStateBackend turns these into the live OpenTofu pg
        // table `"{schema}_{template}_states".states` (verified live).
        let schema_name = crate::crd::template_schema_name(template);
        let template_name = template.name_any();
        let state_name = "default".to_string();

        let cfg = MagmaExecutorConfig {
            // Production: real provider-RPC apply/destroy (run_plan_with_providers).
            structural_apply: false,
            state_backend,
            schema_name,
            template_name,
            state_name,
            // tofu-format bytes so magma + tofu read the same state.
            backend_shape: BackendShape::Tofu,
            plan_checkpoint: true,
            // Bounded work per apply cycle (M0.16). A cycle that spends its quantum yields and
            // durably records its frontier, so the next one resumes instead
            // of re-running the plan from the beginning and re-spending the
            // provider's rate-limit budget on work already applied.
            //
            // `PANGEA_MAGMA_APPLY_QUANTUM_SECS=0` opts out (run-to-completion,
            // the pre-M0.16 behaviour); an unparseable value falls back to the
            // default rather than failing the reconcile, because a malformed
            // env var must not be able to stop a cluster converging.
            apply_quantum_secs: std::env::var("PANGEA_MAGMA_APPLY_QUANTUM_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .or(Some(120)),
            preflight_laws: true,
            drift_policy: magma_drift::DriftPolicy::conservative_default(),
            audit_log_path: None,
            // When the artifact store is wired (DB pool live), the
            // magma path runs fully DB-backed + zero-disk: rendered
            // config / plan / bundle in Postgres, the state+bundle
            // apply commit atomic. None → workspace-dir disk fallback.
            artifact_store: self.artifact_store.clone(),
            // spec.providerCredentials resolved into ConfigureProvider
            // config-objects. Forwarded into magma's ApplyContext at
            // apply/destroy so providers whose creds live ONLY in
            // spec.providerCredentials (e.g. cloudflare on rio, which
            // renders no provider block) reach the provider with real
            // credentials instead of a null config.
            provider_configs,
            provider_guard: crate::executor::provider_guard::settings(),
            stop: Some(crate::executor::stopping::signal()),
            provider_factory: None,
            input_variables,
            declared_outputs: !template.spec.output_publication.is_state_row(),
            creates: None,
            finder: None,
        };

        Arc::new(MagmaExecutor::new(cfg)) as Arc<dyn IacExecutor>
    }

    /// Tofu-only build: magma is not compiled in, so any resolved
    /// `Magma` choice degrades to the shared tofu executor.
    #[cfg(not(feature = "executor_magma"))]
    fn magma_executor_for(
        &self,
        template: &crate::crd::InfrastructureTemplate,
    ) -> Arc<dyn IacExecutor> {
        use kube::ResourceExt;
        // Loud, not silent: a spec.executor=magma CR on an operator built
        // WITHOUT executor_magma must not quietly run tofu (that masked a
        // non-cutover during the 2026-05-27 canary). Surface it every time.
        tracing::warn!(
            template = %template.name_any(),
            "spec.executor=magma but this operator was built WITHOUT the \
             executor_magma feature — running tofu. Rebuild the image with \
             executor_magma (and regenerate Cargo.nix) to enable magma."
        );
        Arc::clone(&self.executor)
    }

    /// Tofu-only build: magma is not compiled in, so resolved provider
    /// creds are irrelevant — degrade to the shared tofu executor.
    #[cfg(not(feature = "executor_magma"))]
    fn magma_executor_with_provider_configs(
        &self,
        template: &crate::crd::InfrastructureTemplate,
        _provider_configs: std::collections::BTreeMap<String, serde_json::Value>,
        _input_variables: crate::executor::input_variables::InputVariables,
    ) -> Arc<dyn IacExecutor> {
        self.magma_executor_for(template)
    }

    async fn magma_inputs(
        &self,
        template: &crate::crd::InfrastructureTemplate,
    ) -> Result<(
        std::collections::BTreeMap<String, serde_json::Value>,
        crate::executor::input_variables::InputVariables,
    )> {
        // Resolve spec.providerCredentials → per-provider config
        // objects. On the magma path this is the ONLY place the
        // provider gets its credentials (rio renders no provider
        // block, so the rendered-config loop forwards nothing).
        let provider_configs = match template.spec.provider_credentials.as_ref() {
            Some(creds) => {
                crate::controller::template::provider_creds::resolve_provider_configs(
                    creds, template, self,
                )
                .await?
            }
            None => std::collections::BTreeMap::new(),
        };
        let mut input_variables =
            crate::controller::template::secret_variables::resolve_input_variables(
                template, self,
            )
            .await?;
        if let Some(creds) = template.spec.provider_credentials.as_ref() {
            input_variables.masked =
                crate::controller::template::provider_creds::values_to_mask(
                    creds,
                    &provider_configs,
                );
            crate::observability::log_mask::add(&input_variables.masked);
        }
        Ok((provider_configs, input_variables))
    }

    /// Async, credential-aware sibling of
    /// [`executor_for_checked`](Self::executor_for_checked) for the
    /// **mutating** apply/destroy path.
    ///
    /// When resolution selects magma, this resolves
    /// `spec.providerCredentials` into per-provider ConfigureProvider
    /// config-objects (reusing `provider_creds::resolve_provider_configs`
    /// — the same Secret-read + tolerant-key logic the tofu
    /// `providers.tf.json` path uses) and threads them into the
    /// `MagmaExecutor` so apply/destroy forward them via
    /// `with_provider_config`. For tofu the creds reach the provider via
    /// the on-disk `providers.tf.json` the init phase already wrote, so
    /// this returns the same checked tofu executor with no extra work.
    ///
    /// Enforces the same `PANGEA_FORBID_TOFU` gate as
    /// `executor_for_checked` (a forbidden tofu selection is a typed
    /// `Error::TofuForbidden`).
    pub async fn executor_for_checked_with_creds(
        &self,
        template: &crate::crd::InfrastructureTemplate,
    ) -> Result<Arc<dyn IacExecutor>> {
        use kube::ResourceExt;

        let chosen = ExecutorBackend::resolve(
            template.spec.executor.as_deref(),
            Some(self.default_backend.label()),
        );

        if resolve_and_check(
            chosen,
            cfg!(feature = "executor_magma"),
            crate::executor::backend_select::forbid_tofu_from_env(),
        )
        .is_err()
        {
            return Err(crate::error::Error::TofuForbidden {
                template: template.name_any(),
                reason: "PANGEA_FORBID_TOFU is unset or true; tofu is forbidden by default"
                    .to_string(),
            });
        }

        Ok(match chosen {
            ExecutorBackend::Magma => {
                let (provider_configs, input_variables) = self.magma_inputs(template).await?;
                self.magma_executor_with_provider_configs(
                    template,
                    provider_configs,
                    input_variables,
                )
            }
            ExecutorBackend::Tofu => Arc::clone(&self.executor),
        })
    }

    /// Async, credential-aware sibling of
    /// [`executor_runner_for`](Self::executor_runner_for).
    ///
    /// Builds the typed `WorkspaceRunner` over a magma executor that
    /// carries the resolved `spec.providerCredentials`, so the runner's
    /// `plan` (data-source reads) AND `apply` (resource create/update)
    /// both reach providers with real credentials. The plan phase needs
    /// this too: a cloudflare data-source read at plan time issues a
    /// real provider RPC that fails "channel closed" without the token.
    ///
    /// For tofu this is identical to `executor_runner_for` (creds reach
    /// the provider via the on-disk `providers.tf.json`).
    pub async fn executor_runner_for_with_creds(
        &self,
        template: &crate::crd::InfrastructureTemplate,
    ) -> Result<Arc<dyn crate::executor::workspace_runner::WorkspaceRunner>> {
        use crate::executor::workspace_runner::{
            MagmaWorkspaceRunner, TofuWorkspaceRunner, WorkspaceRunner,
        };
        let exec = self.executor_for_checked_with_creds(template).await?;
        Ok(match exec.name() {
            "magma" => Arc::new(MagmaWorkspaceRunner::new(
                exec,
                self.artifact_store.clone(),
                self.executor_timeout,
            )) as Arc<dyn WorkspaceRunner>,
            _ => Arc::new(TofuWorkspaceRunner::new(exec)) as Arc<dyn WorkspaceRunner>,
        })
    }

    // ── ★★ `executor_runner_for` WAS HERE, AND IT IS GONE ON PURPOSE ─────
    //
    // It built a full `WorkspaceRunner` — plan, apply, destroy, validate —
    // over a credential-BLIND executor, and returned the identical type to
    // its credential-aware sibling. That made "plan without credentials" a
    // legal, compiling, invisible choice, and `handle_ready` made it for 54
    // days: anonymous provider RPCs surfacing as `403 rate limit of 60`
    // rather than as an auth failure, retried unpaced because the shared
    // pacer keys off a provider entry an empty config never creates.
    //
    // It is DELETED rather than deprecated because, once its one caller was
    // corrected, it had no remaining consumer — the legitimate blind uses
    // (`.name()` checks, cycle-receipt labelling) go through `executor_for`,
    // which now yields the narrow `ExecutorInfo`. ★★ MODULARIZE-DON'T-DELETE
    // governs retiring a FEATURE behind a typed flag; this is its stated
    // exception — genuinely orphan code whose only caller was a defect.
    // Leaving it would leave the mistake constructible, which is the whole
    // thing this change exists to prevent.
    //
    // If a metadata-only *runner* is ever genuinely needed, the shape is a
    // `RunnerInfo` supertrait of `WorkspaceRunner`, mirroring what
    // `ExecutorInfo` now does for `IacExecutor` — not this function back.

    /// Set the database pool.
    ///
    /// Also constructs the shared `StateBackend` (a
    /// `PostgresStateBackend` over the operator's `StateStore`) from
    /// the same pool, so `executor_for` can build a `MagmaExecutor`
    /// that reads/writes the existing tofu-format state rows. Both
    /// the `db_pool` handle and the `state_backend` are derived from
    /// one shared `Arc<PgPool>`.
    pub fn with_db_pool(mut self, pool: sqlx::PgPool) -> Self {
        let shared = Arc::new(pool);
        // magma reads/writes tofu's LIVE OpenTofu pg-backend state in
        // place — schema "{ns}_{cr}_states", table `states`, text data —
        // so NO data migration is needed. magma is tofu state-format
        // compatible; BackendShape::Tofu (set in executor_for) decodes
        // these bytes directly. Verified vs the live pangea_state DB
        // 2026-05-27. (magma-backend has no native pg impl; the
        // operator-provided AsyncStateStore is the canonical hookup.)
        // Wrap the live tofu-format state backend in the bounded
        // connect-retry decorator. During an unsupervised CNPG
        // switchover the `pangea-database-rw` service has no ready
        // primary for a few seconds (5432 refuses); sqlx does not
        // retry the initial dial, so a bare state read/write would
        // surface a hard cycle error. The decorator retries ONLY
        // connection-level errors (refused / closed / pool timeout)
        // with bounded exponential backoff (200ms→~3s, ~10s cap) —
        // a transient refuse recovers inside the window instead of
        // becoming a cycle error. Every StateBackend op is idempotent
        // (reads, upserts, idempotent deletes) so a retry never
        // double-applies. See backend/retry.rs.
        let live_backend: Arc<dyn crate::backend::StateBackend> =
            Arc::new(crate::backend::TofuPgStateBackend::new(Arc::clone(&shared)));
        self.state_backend = Some(Arc::new(crate::backend::RetryingStateBackend::new(
            live_backend,
        )));
        // Durable artifact store on the SAME pool: rendered config /
        // plan / bundle (and the atomic state+bundle apply commit) all
        // live in Postgres, so the magma path is zero-disk. The
        // `pangea_meta.artifacts` table is ensured at startup in main.rs
        // (the caller has the async context this sync builder lacks).
        // Per the org ★★ MAGMA-NATIVE EXECUTION directive.
        self.artifact_store = Some(Arc::new(crate::backend::ArtifactStore::new(Arc::clone(
            &shared,
        ))));
        // Advisory-lock manager on the same database (a connection per lock): `handle_applying` /
        // `handle_destroying` acquire a per-template Postgres advisory
        // lock before dispatching a real create/update/destroy provider
        // RPC, so two pods (a Lease-election miss/split-brain, or an
        // overlapping `RollingUpdate` pair) can never both mutate the
        // same template's cloud resources at once. See the field doc on
        // `ControllerState::state_lock`.
        self.state_lock = Some(Arc::new(crate::backend::StateLock::new(Arc::clone(
            &shared,
        ))));
        // `db_pool` wraps the pool itself; reuse the same Arc'd pool.
        self.db_pool = Some(Arc::new(RwLock::new((*shared).clone())));
        self
    }

    pub fn with_forget(mut self, config: &template::forget::StateConfig) -> Self {
        use template::forget::{Forget, ForgetAfterDestroy};
        self.forget = match (config.forget_after_destroy, self.artifact_store.clone()) {
            (ForgetAfterDestroy::Never, _) | (_, None) => None,
            (_, Some(store)) => Some(Arc::new(Forget {
                config: config.clone(),
                store,
            })),
        };
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_external_id_a_pass_hands_to_the_provider_is_masked_in_what_it_says() {
        use template::test_rig;
        let server = test_rig::secrets(vec![("site", "external-id", test_rig::EXTERNAL_ID)]).await;
        let dir = tempfile::tempdir().unwrap();
        let state = test_rig::state(&server, dir.path()).await;
        let t = test_rig::by_reference();
        let (configs, inputs) = state.magma_inputs(&t).await.unwrap();
        assert_eq!(
            configs["aws"]["assume_role"][0]["external_id"],
            test_rig::EXTERNAL_ID
        );
        assert_eq!(inputs.masked, vec![serde_json::json!(test_rig::EXTERNAL_ID)]);
        assert!(!format!("{inputs:?}").contains(test_rig::EXTERNAL_ID));
        let record = format!("denied for {}", test_rig::EXTERNAL_ID);
        assert!(crate::observability::log_mask::masked(record.as_bytes()).is_some());
        assert!(!inputs.values.values().any(|v| v == test_rig::EXTERNAL_ID));
    }

    // ── deletion_decision ───────────────────────────────────────────
    //
    // Exhaustive over both booleans (4 cases), because this is a DESTRUCTIVE
    // path and the case that bit us was invisible: it lived inline in an async
    // reconcile that needs a live apiserver to exercise, so nothing ever ran it.
    //
    // MEASURED on camelot-eks 2026-08-05: namespace `pleme-io-opensource` was
    // deleted, its namespace GC deleted an InfrastructureTemplate carrying
    // destroyProtection=true, the operator refused to destroy and requeued
    // forever holding `pangea.pleme.io/cleanup`, and the namespace could never
    // finish terminating. That one stuck namespace failed Flux's ENTIRE
    // Kustomization ("dry-run failed (Forbidden): namespace is being
    // terminated"), so every unrelated commit stopped reaching the cluster until
    // the finalizer was removed by hand.

    // ── THE TWO-KEY GATE ──────────────────────────────────────────────
    //
    // Destroy is off by default and needs BOTH keys. These prove the gate
    // FIRES, not merely that it exists: every arm below reaches a live
    // destroy path and is refused.

    #[test]
    fn silence_does_not_destroy() {
        // The whole defect in one assertion. `#[serde(default)]` on a bool is
        // `false`, so a template that never mentioned destroyProtection was
        // destroyable BY SAYING NOTHING. It now defaults to protected, and
        // even unprotected-by-accident cannot destroy without authority.
        assert_eq!(
            deletion_decision(false, false, DestroyAuthority::Absent),
            DeletionDecision::OrphanAndRelease,
            "an unprotected template with no authorization must orphan, never destroy"
        );
    }

    #[test]
    fn authorization_alone_does_not_destroy() {
        // The other key still matters: authority without dropping protection
        // is a stated intent that has not been acted on.
        assert_eq!(
            deletion_decision(true, false, DestroyAuthority::Granted),
            DeletionDecision::BlockAndRequeue
        );
    }

    #[test]
    fn only_both_keys_destroy() {
        assert_eq!(
            deletion_decision(false, false, DestroyAuthority::Granted),
            DeletionDecision::Destroy
        );
    }

    #[test]
    fn an_unauthorized_delete_never_deadlocks_a_terminating_namespace() {
        // The camelot-eks 2026-08-05 lesson: refusing to destroy must never
        // mean holding the finalizer while the namespace terminates, because
        // no write can land there to release it. Orphan instead.
        assert_eq!(
            deletion_decision(false, true, DestroyAuthority::Absent),
            DeletionDecision::OrphanAndRelease
        );
        assert_eq!(
            deletion_decision(true, true, DestroyAuthority::Absent),
            DeletionDecision::OrphanAndRelease
        );
    }

    fn auth(
        template: &str,
        expires_at: &str,
    ) -> crate::crd::infrastructure_template::DestroyAuthorization {
        crate::crd::infrastructure_template::DestroyAuthorization {
            authorized_by: "drzzln".into(),
            reason: "superseded".into(),
            template: template.into(),
            expires_at: expires_at.into(),
        }
    }

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn authority_requires_presence_match_and_freshness() {
        let now = at("2026-08-13T00:00:00Z");
        assert_eq!(
            destroy_authority(None, "camelot-eks", now),
            DestroyAuthority::Absent
        );
        assert_eq!(
            destroy_authority(
                Some(&auth("camelot-eks", "2026-08-14T00:00:00Z")),
                "camelot-eks",
                now
            ),
            DestroyAuthority::Granted
        );
        // The copy-paste case a templating pass produces.
        assert_eq!(
            destroy_authority(
                Some(&auth("some-other-template", "2026-08-14T00:00:00Z")),
                "camelot-eks",
                now
            ),
            DestroyAuthority::Absent,
            "an authorization naming another template must not authorize this one"
        );
        // A break-glass is a moment, not a property.
        assert_eq!(
            destroy_authority(
                Some(&auth("camelot-eks", "2026-08-12T00:00:00Z")),
                "camelot-eks",
                now
            ),
            DestroyAuthority::Absent,
            "an expired authorization is no authorization"
        );
        // A malformed timestamp is not a reason to destroy.
        assert_eq!(
            destroy_authority(Some(&auth("camelot-eks", "whenever")), "camelot-eks", now),
            DestroyAuthority::Absent,
            "an unparseable expiry must read as expired, never as valid"
        );
    }

    #[test]
    fn a_destroy_started_under_authority_survives_the_authoritys_expiry() {
        let granted_at = at("2026-12-19T10:00:00Z");
        let expired_at = at("2026-12-19T12:00:00Z");
        let a = auth("env-42-db", "2026-12-19T11:00:00Z");
        let latch = crate::crd::DestroyLatch::of(&a, granted_at);

        assert_eq!(
            latched_destroy_authority(Some(&a), None, "env-42-db", granted_at),
            LatchedAuthority::Fresh
        );
        let after_expiry = latched_destroy_authority(Some(&a), Some(&latch), "env-42-db", expired_at);
        assert_eq!(after_expiry, LatchedAuthority::Latched);
        assert_eq!(
            deletion_decision(false, false, after_expiry.authority()),
            DeletionDecision::Destroy,
            "expiry during Destroying must finish the destroy, never release without it"
        );
        assert_eq!(
            deletion_decision(false, true, after_expiry.authority()),
            DeletionDecision::Destroy
        );
    }

    #[test]
    fn a_latch_never_authorizes_what_was_not_authorized() {
        let now = at("2026-12-19T12:00:00Z");
        let a = auth("env-42-db", "2026-12-19T11:00:00Z");
        assert_eq!(
            latched_destroy_authority(Some(&a), None, "env-42-db", now),
            LatchedAuthority::Absent,
            "no latch: an expired authorization is still no authorization"
        );
        let latch = crate::crd::DestroyLatch::of(&a, at("2026-12-19T10:00:00Z"));
        let mut changed = a.clone();
        changed.reason = "something else".into();
        assert_eq!(
            latched_destroy_authority(Some(&changed), Some(&latch), "env-42-db", now),
            LatchedAuthority::Withdrawn
        );
        assert_eq!(
            latched_destroy_authority(None, Some(&latch), "env-42-db", now),
            LatchedAuthority::Withdrawn
        );
        assert_eq!(
            latched_destroy_authority(Some(&a), Some(&latch), "another-template", now),
            LatchedAuthority::Withdrawn
        );
        assert_eq!(LatchedAuthority::Withdrawn.authority(), DestroyAuthority::Absent);
    }

    #[test]
    fn unprotected_always_destroys_whatever_drove_the_delete() {
        assert_eq!(
            deletion_decision(false, false, DestroyAuthority::Granted),
            DeletionDecision::Destroy
        );
        assert_eq!(
            deletion_decision(false, true, DestroyAuthority::Granted),
            DeletionDecision::Destroy
        );
    }

    #[test]
    fn protected_with_a_live_namespace_still_blocks() {
        // Unchanged behaviour, and it must stay unchanged: with the namespace
        // alive the operator CAN flip destroyProtection and re-delete, so
        // blocking protects infrastructure at no cost.
        assert_eq!(
            deletion_decision(true, false, DestroyAuthority::Granted),
            DeletionDecision::BlockAndRequeue
        );
    }

    #[test]
    fn protected_while_the_namespace_terminates_releases_instead_of_deadlocking() {
        // THE FIX. Blocking here cannot be escaped: every write into a
        // terminating namespace is Forbidden, so destroyProtection can never be
        // flipped, so the finalizer is never released, so the namespace never
        // finishes -- and one stuck namespace blocks all GitOps on the cluster.
        // Releasing without destroying keeps the infrastructure (recoverable by
        // re-declaring the template) and unblocks everything else.
        assert_eq!(
            deletion_decision(true, true, DestroyAuthority::Granted),
            DeletionDecision::OrphanAndRelease
        );
    }

    #[test]
    fn orphan_and_block_are_distinct_outcomes() {
        // Guards against a future simplification collapsing the two protected
        // cases back into one, which is exactly the shape of the original bug.
        assert_ne!(
            deletion_decision(true, true, DestroyAuthority::Granted),
            deletion_decision(true, false, DestroyAuthority::Granted),
            "the namespace-terminating case must NOT behave like the live-namespace case"
        );
    }

    // ── resolve_and_check ───────────────────────────────────────────
    //
    // Pure-function tests, no `ControllerState`/`kube::Client` needed.
    // Covers the live bug this function fixes: a `chosen == Magma`
    // selection on a build without the `executor_magma` feature
    // silently degrades to an EFFECTIVE tofu executor, so
    // `PANGEA_FORBID_TOFU` must gate on the effective backend, not
    // the pre-degrade `chosen` value.

    #[test]
    fn magma_chosen_and_available_is_allowed_even_when_tofu_forbidden() {
        // Normal case: magma_available=true means no degrade occurs,
        // so forbid_tofu never even applies to this selection.
        let result = resolve_and_check(ExecutorBackend::Magma, true, true);
        assert_eq!(result, Ok(ExecutorBackend::Magma));
    }

    #[test]
    fn magma_chosen_but_unavailable_is_forbidden_when_forbid_tofu_set() {
        // THE live bug: spec.executor=magma on a build compiled
        // without executor_magma degrades to an effective tofu run.
        // Before this fix, `chosen == Tofu` never matched (chosen
        // still reads Magma), so PANGEA_FORBID_TOFU silently never
        // fired here. Must now be rejected.
        let result = resolve_and_check(ExecutorBackend::Magma, false, true);
        assert_eq!(result, Err(TofuForbiddenSelection));
    }

    #[test]
    fn tofu_chosen_directly_is_forbidden_when_forbid_tofu_set() {
        // The original, already-working case: a direct tofu
        // selection under PANGEA_FORBID_TOFU must still be rejected.
        let result = resolve_and_check(ExecutorBackend::Tofu, true, true);
        assert_eq!(result, Err(TofuForbiddenSelection));
        // magma_available is irrelevant to a directly-chosen tofu
        // backend — confirm the same rejection holds when it's false.
        let result = resolve_and_check(ExecutorBackend::Tofu, false, true);
        assert_eq!(result, Err(TofuForbiddenSelection));
    }

    #[test]
    fn tofu_chosen_is_allowed_when_forbid_tofu_not_set() {
        // Tofu remains a legitimate, allowed backend when the
        // operator hasn't set PANGEA_FORBID_TOFU.
        let result = resolve_and_check(ExecutorBackend::Tofu, false, false);
        assert_eq!(result, Ok(ExecutorBackend::Tofu));
    }

    #[test]
    fn magma_chosen_and_available_is_allowed_when_forbid_tofu_not_set() {
        // magma always allowed regardless of forbid_tofu when it's
        // genuinely available and selected.
        let result = resolve_and_check(ExecutorBackend::Magma, true, false);
        assert_eq!(result, Ok(ExecutorBackend::Magma));
    }
}
