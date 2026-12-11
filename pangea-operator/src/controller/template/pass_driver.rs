use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::Utc;
use futures::StreamExt;
use kube::api::{Api, ListParams, Patch, PatchParams};
use kube::runtime::events::EventType;
use kube::runtime::reflector::Store;
use kube::ResourceExt;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::events::record_event;
use super::pass::{projection_patch, stored_pass, Deadlines, PassPhase};
use super::pass_registry::{pass_key, PassRegistry};
use crate::controller::ControllerState;
use crate::crd::{InfrastructureTemplate, PassKind, PassStatus, Phase, StallState};

pub const HEARTBEAT_PERIOD: StdDuration = StdDuration::from_secs(30);
pub const WATCHDOG_TICK: StdDuration = StdDuration::from_secs(15);

pub async fn fresh_template(
    template: &InfrastructureTemplate,
    state: &ControllerState,
) -> Option<InfrastructureTemplate> {
    let api: Api<InfrastructureTemplate> = Api::namespaced(
        state.client.clone(),
        &template.namespace().unwrap_or_default(),
    );
    match api.get_opt(&template.name_any()).await {
        Ok(found) => found,
        Err(e) => {
            warn!(error = %e, "live template read failed; using the reconcile-start snapshot");
            None
        }
    }
}

pub async fn live_generation(template: &InfrastructureTemplate, state: &ControllerState) -> i64 {
    let snapshot = template.metadata.generation.unwrap_or(0);
    fresh_template(template, state)
        .await
        .and_then(|f| f.metadata.generation)
        .unwrap_or(snapshot)
        .max(snapshot)
}

pub fn requested_value(template: &InfrastructureTemplate) -> Option<&str> {
    if !crate::controller::generation_filter::honors_reconcile_requests() {
        return None;
    }
    template
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(crate::controller::generation_filter::RECONCILE_REQUESTED_ANNOTATION))
        .map(String::as_str)
}

pub fn unhandled_request(template: &InfrastructureTemplate) -> Option<&str> {
    let handled = template
        .status
        .as_ref()
        .and_then(|s| s.last_reconcile_request_handled.as_deref());
    requested_value(template).filter(|v| Some(*v) != handled)
}

pub fn reconcile_request_pending(template: &InfrastructureTemplate) -> bool {
    unhandled_request(template).is_some()
}

pub fn settled_base(
    previous: &[crate::crd::Condition],
    legacy_ready: Vec<crate::crd::Condition>,
) -> Vec<crate::crd::Condition> {
    let owned: std::collections::BTreeSet<String> =
        legacy_ready.iter().map(|c| c.r#type.clone()).collect();
    let mut base = legacy_ready;
    base.extend(
        previous
            .iter()
            .filter(|c| !owned.contains(&c.r#type) && c.r#type != "Stalled")
            .cloned(),
    );
    base
}

pub async fn finish_settled_pass(template: &InfrastructureTemplate, state: &ControllerState) {
    let now = Utc::now();
    let generation = template.metadata.generation.unwrap_or(0);
    let fresh = fresh_template(template, state).await;
    let live = fresh
        .as_ref()
        .and_then(|f| f.metadata.generation)
        .unwrap_or(generation)
        .max(generation);
    let base = fresh
        .as_ref()
        .and_then(|f| f.status.clone())
        .or_else(|| template.status.clone())
        .unwrap_or_default();
    let queued_since = base
        .pass
        .as_ref()
        .map(|p| PassPhase::from_status(p, now))
        .and_then(|p| p.queued().map(|q| q.since));
    let mut pass = PassPhase::Settled { generation };
    if live > generation {
        pass = PassPhase::Pending {
            generation: live,
            since: queued_since.unwrap_or(now),
        };
    }
    let observed = PassPhase::Settled { generation }.observed_generation(base.observed_generation);
    let legacy = crate::controller::reconciler::conditions_for_phase(
        Phase::Ready,
        None,
        super::status::source_fresh_state(template),
    );
    let conditions = super::pass::ConditionSet::project(
        settled_base(&base.conditions, legacy),
        &pass,
        observed,
        live,
        now,
    );
    let conditions = crate::controller::status::merge_condition_transitions(
        &base.conditions,
        conditions.into_vec(),
    );
    let mut status = serde_json::json!({
        "pass": pass.to_status(),
        "observedGeneration": observed,
        "conditions": conditions,
        "generationLagSince": pass.lag_since(),
    });
    if let Some(v) = unhandled_request(template) {
        status["lastReconcileRequestHandled"] = serde_json::json!(v);
    }
    let patch = serde_json::json!({ "status": status });
    if let Err(e) =
        crate::controller::status_patch::patch_status(template, &state.client, patch).await
    {
        warn!(error = %e, "could not record the completed pass");
    }
}

pub struct PassGuard {
    beat: JoinHandle<()>,
}

impl Drop for PassGuard {
    fn drop(&mut self) {
        self.beat.abort();
    }
}

impl PassGuard {
    pub async fn begin(
        template: &InfrastructureTemplate,
        state: &ControllerState,
        kind: Phase,
    ) -> Self {
        let now = Utc::now();
        let namespace = template.namespace().unwrap_or_default();
        let name = template.name_any();
        let previous = template.status.as_ref().map(|s| stored_pass(s, now));
        let generation = template.metadata.generation.unwrap_or(0);
        let live = live_generation(template, state).await;
        let pass =
            PassPhase::entering(kind, generation, None, previous.as_ref(), now).observe(live, now);
        let patch = serde_json::json!({
            "status": {
                "pass": pass.to_status(),
                "generationLagSince": pass.lag_since(),
            }
        });
        let api: Api<InfrastructureTemplate> = Api::namespaced(state.client.clone(), &namespace);
        if let Err(e) = api
            .patch_status(
                &name,
                &PatchParams::apply("pangea-operator"),
                &Patch::Merge(&patch),
            )
            .await
        {
            warn!(error = %e, %name, "could not record the pass start in status.pass");
        } else {
            state.passes.beat_landed(&pass_key(&namespace, &name), now);
        }
        let key = pass_key(&namespace, &name);
        let passes = Arc::clone(&state.passes);
        let beat_api = api.clone();
        let beat = tokio::spawn(async move {
            let mut tick = tokio::time::interval(HEARTBEAT_PERIOD);
            tick.tick().await;
            loop {
                tick.tick().await;
                let now = Utc::now();
                if beat_once(&beat_api, &name, &pass, now, resumes_on_heartbeat()).await {
                    passes.beat_landed(&key, now);
                }
            }
        });
        Self { beat }
    }
}

static RESUME_ON_HEARTBEAT: AtomicBool = AtomicBool::new(true);
static PREEMPT_STALLED_PASS: AtomicBool = AtomicBool::new(true);

pub fn set_resume_on_heartbeat(on: bool) {
    RESUME_ON_HEARTBEAT.store(on, Ordering::Relaxed);
}

#[must_use]
pub fn resumes_on_heartbeat() -> bool {
    RESUME_ON_HEARTBEAT.load(Ordering::Relaxed)
}

pub fn set_preempt_stalled_pass(on: bool) {
    PREEMPT_STALLED_PASS.store(on, Ordering::Relaxed);
}

#[must_use]
pub fn preempts_stalled_pass() -> bool {
    PREEMPT_STALLED_PASS.load(Ordering::Relaxed)
}

#[must_use]
pub fn withdraws_heartbeat_lost(stored: Option<&PassStatus>) -> bool {
    stored
        .is_some_and(|p| p.kind == PassKind::Stalled && p.stall == Some(StallState::HeartbeatLost))
}

pub async fn beat_once(
    api: &Api<InfrastructureTemplate>,
    name: &str,
    owned: &PassPhase,
    now: chrono::DateTime<Utc>,
    resume: bool,
) -> bool {
    let patch = serde_json::json!({
        "status": { "pass": { "heartbeatAt": now } }
    });
    let stored = match api
        .patch_status(
            name,
            &PatchParams::apply("pangea-operator"),
            &Patch::Merge(&patch),
        )
        .await
    {
        Ok(stored) => stored,
        Err(e) => {
            debug!(error = %e, %name, "pass heartbeat write failed");
            return false;
        }
    };
    let stored_pass = stored.status.as_ref().and_then(|s| s.pass.as_ref());
    if resume && withdraws_heartbeat_lost(stored_pass) {
        let patch = serde_json::json!({
            "metadata": { "resourceVersion": stored.resource_version() },
            "status": { "pass": owned.clone().beat(now).to_status() }
        });
        match api
            .patch_status(
                name,
                &PatchParams::apply("pangea-operator"),
                &Patch::Merge(&patch),
            )
            .await
        {
            Ok(_) => {
                info!(%name, kind = %owned.kind(), "pass heartbeat landed again; the heartbeatLost stall is withdrawn")
            }
            Err(e) => {
                debug!(error = %e, %name, "heartbeatLost withdrawal not written; the next beat retries")
            }
        }
    }
    true
}

static ADOPT_ORPHANED_PASS: AtomicBool = AtomicBool::new(true);
static PARKED_PASS_ALIVE: AtomicBool = AtomicBool::new(true);
static WATCHDOG_FROM_STORE: AtomicBool = AtomicBool::new(true);

pub fn set_parked_pass_alive(on: bool) {
    PARKED_PASS_ALIVE.store(on, Ordering::Relaxed);
}

#[must_use]
pub fn parked_pass_alive() -> bool {
    PARKED_PASS_ALIVE.load(Ordering::Relaxed)
}

pub fn set_watchdog_from_store(on: bool) {
    WATCHDOG_FROM_STORE.store(on, Ordering::Relaxed);
}

#[must_use]
pub fn watchdog_from_store() -> bool {
    WATCHDOG_FROM_STORE.load(Ordering::Relaxed)
}

static HELD_PASS_BEATS: AtomicBool = AtomicBool::new(true);

pub fn set_held_pass_beats(on: bool) {
    HELD_PASS_BEATS.store(on, Ordering::Relaxed);
}

#[must_use]
pub fn held_pass_beats() -> bool {
    HELD_PASS_BEATS.load(Ordering::Relaxed)
}

static APPROVAL_WAIT_ALIVE: AtomicBool = AtomicBool::new(true);

pub fn set_approval_wait_alive(on: bool) {
    APPROVAL_WAIT_ALIVE.store(on, Ordering::Relaxed);
}

#[must_use]
pub fn approval_wait_alive() -> bool {
    APPROVAL_WAIT_ALIVE.load(Ordering::Relaxed)
}

#[must_use]
pub fn approval_wait_holds(template: &InfrastructureTemplate, running: bool, on: bool) -> bool {
    on && !running
        && template
            .status
            .as_ref()
            .and_then(|s| s.phase)
            .is_some_and(|phase| super::reactive_policy::is_awaiting_plan_approval(template, phase))
}

#[must_use]
pub fn approval_wait_holds_at(
    template: &InfrastructureTemplate,
    running: bool,
    on: bool,
    now: chrono::DateTime<Utc>,
    no_progress: chrono::Duration,
) -> bool {
    approval_wait_holds(template, false, on)
        && (!running
            || template
                .status
                .as_ref()
                .and_then(|s| s.last_planned_at)
                .is_some_and(|planned| now - planned <= no_progress))
}

static WATCHDOG_FRESH_VIEW: AtomicBool = AtomicBool::new(true);
static WATCHDOG_WIDTH: AtomicUsize = AtomicUsize::new(16);

pub fn set_watchdog_fresh_view(on: bool) {
    WATCHDOG_FRESH_VIEW.store(on, Ordering::Relaxed);
}

#[must_use]
pub fn watchdog_fresh_view() -> bool {
    WATCHDOG_FRESH_VIEW.load(Ordering::Relaxed)
}

pub fn set_watchdog_width(width: usize) {
    WATCHDOG_WIDTH.store(width.max(1), Ordering::Relaxed);
}

#[must_use]
pub fn watchdog_width() -> usize {
    WATCHDOG_WIDTH.load(Ordering::Relaxed)
}

#[must_use]
pub fn latest_view(
    store: Option<&Store<InfrastructureTemplate>>,
    snapshot: Arc<InfrastructureTemplate>,
    on: bool,
) -> Option<Arc<InfrastructureTemplate>> {
    match store.filter(|_| on) {
        Some(store) => store.get(&kube::runtime::reflector::ObjectRef::from_obj(&*snapshot)),
        None => Some(snapshot),
    }
}

#[must_use]
pub fn guard_decision(
    mut patch: serde_json::Value,
    decides: bool,
    resource_version: Option<String>,
    on: bool,
) -> serde_json::Value {
    if let (true, true, Some(rv)) = (on, decides, resource_version) {
        patch["metadata"] = serde_json::json!({ "resourceVersion": rv });
    }
    patch
}

pub async fn sweep<T, F, Fut>(items: Vec<T>, width: usize, each: F)
where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    futures::stream::iter(items)
        .for_each_concurrent(width.max(1), each)
        .await;
}

#[must_use]
pub fn reconcile_holds(
    last_sign: Option<chrono::DateTime<Utc>>,
    now: chrono::DateTime<Utc>,
    heartbeat: chrono::Duration,
    on: bool,
) -> bool {
    on && last_sign.is_some_and(|s| now - s <= heartbeat)
}

#[must_use]
pub fn persisted_beat(
    stored: Option<&PassStatus>,
    held: bool,
    now: chrono::DateTime<Utc>,
    heartbeat: chrono::Duration,
    on: bool,
) -> Option<chrono::DateTime<Utc>> {
    let pass = stored
        .filter(|p| on && held && matches!(p.kind, PassKind::Planning | PassKind::Applying))?;
    let last = pass.heartbeat_at.or(pass.since)?;
    (now - last >= heartbeat / 2).then_some(now)
}

#[must_use]
pub fn watch_patch(
    status: &crate::crd::InfrastructureTemplateStatus,
    live: i64,
    now: chrono::DateTime<Utc>,
    d: &Deadlines,
    held: bool,
    on: bool,
) -> (super::pass::StatusProjection, Option<serde_json::Value>) {
    watch_patch_held(status, live, now, d, held, false, on)
}

#[must_use]
pub fn watch_patch_held(
    status: &crate::crd::InfrastructureTemplateStatus,
    live: i64,
    now: chrono::DateTime<Utc>,
    d: &Deadlines,
    held: bool,
    awaiting: bool,
    on: bool,
) -> (super::pass::StatusProjection, Option<serde_json::Value>) {
    let held = held || awaiting;
    let projection = super::pass::project_status_held(status, live, now, d, held, awaiting);
    let mut patch = projection_patch(status, &projection);
    let same_kind = status
        .pass
        .as_ref()
        .is_some_and(|p| p.kind == projection.pass.kind());
    if let Some(at) =
        persisted_beat(status.pass.as_ref(), held, now, d.heartbeat, on).filter(|_| same_kind)
    {
        let patch = patch.get_or_insert_with(|| serde_json::json!({ "status": {} }));
        patch["status"]["pass"]["heartbeatAt"] = serde_json::json!(at);
    }
    (projection, patch)
}

#[must_use]
pub fn parked_at_admission(state: &ControllerState, template: &InfrastructureTemplate) -> bool {
    parked_at(
        &state.leaf_gate,
        template,
        parked_pass_alive(),
        std::time::Instant::now(),
    )
}

#[must_use]
pub fn parked_at(
    gate: &super::leaf_gate::LeafGate,
    template: &InfrastructureTemplate,
    on: bool,
    now: std::time::Instant,
) -> bool {
    on && gate.is_queued(&super::leaf_gate::key_of(template), now)
}

pub async fn ready_store(
    store: Option<Store<InfrastructureTemplate>>,
    on: bool,
) -> Option<Store<InfrastructureTemplate>> {
    let mut pending = store.filter(|_| on);
    store_now(&mut pending)
}

pub fn store_now(
    pending: &mut Option<Store<InfrastructureTemplate>>,
) -> Option<Store<InfrastructureTemplate>> {
    use futures::FutureExt;
    match pending.as_ref()?.wait_until_ready().now_or_never() {
        None => None,
        Some(Ok(())) => pending.take(),
        Some(Err(e)) => {
            warn!(error = %e, "pass watchdog store closed before it was ready; listing instead");
            *pending = None;
            None
        }
    }
}

pub fn set_adopt_orphaned_pass(on: bool) {
    ADOPT_ORPHANED_PASS.store(on, Ordering::Relaxed);
}

#[must_use]
pub fn adopts_orphaned_pass() -> bool {
    ADOPT_ORPHANED_PASS.load(Ordering::Relaxed)
}

#[must_use]
pub fn orphaned_by_restart(stored: Option<&PassStatus>, own: &str) -> bool {
    stored.is_some_and(|p| {
        let foreign = p.incarnation.as_deref() != Some(own);
        match p.kind {
            PassKind::Planning | PassKind::Applying => foreign,
            PassKind::Stalled => p.stall == Some(StallState::OrphanedPhase),
            _ => false,
        }
    })
}

pub async fn adopt_orphaned_pass(
    api: &Api<InfrastructureTemplate>,
    template: &InfrastructureTemplate,
    own: &str,
    now: chrono::DateTime<Utc>,
    adopt: bool,
) -> bool {
    let stored = template.status.as_ref().and_then(|s| s.pass.as_ref());
    if !adopt || !orphaned_by_restart(stored, own) {
        return false;
    }
    let Some(stored) = stored else {
        return false;
    };
    let name = template.name_any();
    let mut pass = PassPhase::Pending {
        generation: stored.generation,
        since: now,
    }
    .to_status();
    pass.incarnation = Some(own.to_string());
    let patch = serde_json::json!({
        "metadata": { "resourceVersion": template.resource_version() },
        "status": { "pass": pass }
    });
    match api
        .patch_status(
            &name,
            &PatchParams::apply("pangea-operator"),
            &Patch::Merge(&patch),
        )
        .await
    {
        Ok(_) => {
            info!(%name, from = stored.incarnation.as_deref().unwrap_or("unrecorded"), "adopted the pass a previous incarnation left; this reconcile restarts it");
            true
        }
        Err(e) => {
            debug!(error = %e, %name, "orphaned pass not adopted; the watchdog still names it");
            false
        }
    }
}

pub async fn redispatch(
    api: &Api<InfrastructureTemplate>,
    passes: &PassRegistry,
    namespace: &str,
    name: &str,
    stall: StallState,
    now: chrono::DateTime<Utc>,
    heartbeat: chrono::Duration,
    preempt: bool,
) -> kube::Result<bool> {
    let preempted = preempt && passes.preempt(&pass_key(namespace, name), stall, now, heartbeat);
    if preempted {
        warn!(%name, %namespace, state = %stall, "stalled pass: preempting the in-process pass so the re-dispatch starts a fresh one");
    }
    let patch = serde_json::json!({
        "metadata": { "annotations": {
            crate::controller::generation_filter::RECONCILE_REQUESTED_ANNOTATION:
                format!("watchdog-{}", now.timestamp_millis())
        }}
    });
    api.patch(name, &PatchParams::default(), &Patch::Merge(&patch))
        .await?;
    Ok(preempted)
}

pub const MAX_NUDGES: u32 = 5;

pub fn nudge_backoff(attempts: u32) -> chrono::Duration {
    chrono::Duration::seconds((60i64 << attempts.min(5)).min(1800))
}

pub fn nudge_due(
    attempts: u32,
    last: Option<chrono::DateTime<Utc>>,
    now: chrono::DateTime<Utc>,
) -> bool {
    attempts < MAX_NUDGES && last.map_or(true, |l| now - l >= nudge_backoff(attempts))
}

#[derive(Default)]
pub struct Nudges(std::collections::HashMap<String, (u32, chrono::DateTime<Utc>)>);

pub async fn watched_templates(
    api: &Api<InfrastructureTemplate>,
    store: Option<&Store<InfrastructureTemplate>>,
) -> Option<Vec<Arc<InfrastructureTemplate>>> {
    if let Some(store) = store.filter(|_| watchdog_from_store()) {
        return Some(store.state());
    }
    match api.list(&ListParams::default()).await {
        Ok(list) => Some(list.items.into_iter().map(Arc::new).collect()),
        Err(e) => {
            warn!(error = %e, "pass watchdog could not list templates");
            None
        }
    }
}

pub async fn run_watchdog(
    state: Arc<ControllerState>,
    store: Option<Store<InfrastructureTemplate>>,
) {
    let deadlines = Deadlines::from_env();
    let mut pending = store.filter(|_| watchdog_from_store());
    info!(
        heartbeat_secs = deadlines.heartbeat.num_seconds(),
        pending_start_secs = deadlines.pending_start.num_seconds(),
        from_store = pending.is_some(),
        "template pass watchdog running"
    );
    let api: Api<InfrastructureTemplate> = Api::all(state.client.clone());
    let mut tick = tokio::time::interval(WATCHDOG_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let nudges = std::sync::Mutex::new(Nudges::default());
    let mut store = None;
    loop {
        tick.tick().await;
        if store.is_none() {
            store = store_now(&mut pending);
            if store.is_some() {
                info!("template pass watchdog reads the reflector store from now on");
            }
        }
        let Some(templates) = watched_templates(&api, store.as_ref()).await else {
            continue;
        };
        let fresh = watchdog_fresh_view();
        let current = store.as_ref();
        let (state, deadlines, nudges) = (&*state, &deadlines, &nudges);
        sweep(templates, watchdog_width(), |template| async move {
            if let Some(template) = latest_view(current, template, fresh) {
                watch_one(&template, state, deadlines, nudges).await;
            }
        })
        .await;
        state
            .metrics
            .live
            .publish_watchdog_tick(Utc::now(), store.is_some());
    }
}

async fn watch_one(
    template: &InfrastructureTemplate,
    state: &ControllerState,
    d: &Deadlines,
    nudges: &std::sync::Mutex<Nudges>,
) {
    if template.metadata.deletion_timestamp.is_some() || template.spec.suspend {
        return;
    }
    let Some(status) = template.status.as_ref() else {
        return;
    };
    let now = Utc::now();
    let live = template.metadata.generation.unwrap_or(0);
    let parked = parked_at_admission(state, template);
    let name = template.name_any();
    let namespace = template.namespace().unwrap_or_default();
    let beats = held_pass_beats();
    let held = parked
        || reconcile_holds(
            state.passes.last_sign(&pass_key(&namespace, &name)),
            now,
            d.heartbeat,
            beats,
        );
    let awaiting = approval_wait_holds_at(
        template,
        state.passes.holds(&pass_key(&namespace, &name)),
        approval_wait_alive(),
        now,
        d.no_progress,
    );
    let (projection, watched_patch) = watch_patch_held(status, live, now, d, held, awaiting, beats);
    let labels = [name.as_str(), namespace.as_str()];
    state.metrics.live.publish_parked(&name, &namespace, parked);
    let was_stalled = status
        .pass
        .as_ref()
        .is_some_and(|p| p.kind == PassKind::Stalled);
    let is_stalled = projection.pass.kind() == PassKind::Stalled;
    state
        .metrics
        .live
        .stalled
        .with_label_values(&labels)
        .set(i64::from(is_stalled));
    state
        .metrics
        .live
        .generation_lag_seconds
        .with_label_values(&labels)
        .set(
            projection
                .lag_since
                .map(|s| (now - s).num_seconds().max(0))
                .unwrap_or(0),
        );
    let key = format!("{namespace}/{name}");
    let stall = match &projection.pass {
        PassPhase::Stalled { state, reason, .. } => Some((*state, reason.clone())),
        _ => None,
    };
    if stall.is_none() {
        lock(nudges).0.remove(&key);
    }
    let api: Api<InfrastructureTemplate> = Api::namespaced(state.client.clone(), &namespace);
    if let Some(mut patch) = watched_patch {
        if let (Some((kind, _)), true) = (&stall, !was_stalled) {
            patch["status"]["reactions"] = ledger_with(status, *kind, now);
        }
        let patch = guard_decision(
            patch,
            projection_patch(status, &projection).is_some(),
            template.resource_version(),
            watchdog_fresh_view(),
        );
        match api
            .patch_status(
                &name,
                &PatchParams::apply("pangea-operator"),
                &Patch::Merge(&patch),
            )
            .await
        {
            Ok(_) => {}
            Err(kube::Error::Api(e)) if e.code == 409 => {
                debug!(%name, "pass watchdog decided on a view the template has since moved past; the next tick reads it again");
                return;
            }
            Err(e) => {
                warn!(error = %e, %name, "pass watchdog status write failed");
                return;
            }
        }
    }
    let Some((kind, reason)) = stall else {
        return;
    };
    if !was_stalled {
        warn!(%name, %namespace, state = %kind, %reason, "template pass stalled");
        let label = kind.to_string();
        state
            .metrics
            .live
            .stalls_total
            .with_label_values(&[name.as_str(), namespace.as_str(), label.as_str()])
            .inc();
        record_event(
            template,
            state,
            EventType::Warning,
            &format!("Stalled{}", capitalize(&label)),
            &format!("{reason}. Remedy: {}.", kind.remedy()),
        )
        .await;
    }
    if !kind.redispatches() {
        return;
    }
    let (attempts, last) = lock(nudges)
        .0
        .get(&key)
        .map(|(a, l)| (*a, Some(*l)))
        .unwrap_or((0, None));
    if nudge_due(attempts, last, now) {
        match redispatch(
            &api,
            &state.passes,
            &namespace,
            &name,
            kind,
            now,
            d.heartbeat,
            preempts_stalled_pass(),
        )
        .await
        {
            Ok(preempted) => {
                info!(%name, attempt = attempts + 1, state = %kind, preempted, "stalled pass: re-dispatching the reconcile");
                lock(nudges).0.insert(key, (attempts + 1, now));
            }
            Err(e) => warn!(error = %e, %name, "stalled pass: re-dispatch failed"),
        }
    } else if attempts == MAX_NUDGES {
        lock(nudges)
            .0
            .insert(key, (attempts, now + chrono::Duration::days(3650)));
        record_event(
            template,
            state,
            EventType::Warning,
            "StallEscalated",
            &format!(
                "{reason}. {MAX_NUDGES} re-dispatches did not move it; a human or the reactive policy must act."
            ),
        )
        .await;
    }
}

fn lock(nudges: &std::sync::Mutex<Nudges>) -> std::sync::MutexGuard<'_, Nudges> {
    nudges
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn ledger_with(
    status: &crate::crd::InfrastructureTemplateStatus,
    kind: crate::crd::StallState,
    now: chrono::DateTime<Utc>,
) -> serde_json::Value {
    let mut ledger = status.reactions.clone().unwrap_or_default();
    let trigger = format!("Stalled:{kind}");
    *ledger.counts.entry(trigger.clone()).or_insert(0) += 1;
    ledger.active_since.insert(trigger.clone(), now);
    ledger.last = Some(crate::crd::ReactionRecord {
        trigger,
        at: now,
        age_seconds: 0,
        notified: false,
    });
    serde_json::json!(ledger)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::generation_filter::{
        set_honor_reconcile_requests, RECONCILE_REQUESTED_ANNOTATION,
    };
    use std::sync::Mutex;

    static FLAG: Mutex<()> = Mutex::new(());

    fn template(requested: Option<&str>, handled: Option<&str>) -> InfrastructureTemplate {
        let mut annotations = serde_json::Map::new();
        if let Some(r) = requested {
            annotations.insert(RECONCILE_REQUESTED_ANNOTATION.into(), r.into());
        }
        let mut status = serde_json::Map::new();
        if let Some(h) = handled {
            status.insert("lastReconcileRequestHandled".into(), h.into());
        }
        serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "InfrastructureTemplate",
            "metadata": { "name": "t", "namespace": "default", "annotations": annotations },
            "spec": { "pangeaNamespace": "n", "source": { "inline": "" } },
            "status": status,
        }))
        .expect("a minimal InfrastructureTemplate parses")
    }

    #[test]
    fn a_changed_request_annotation_is_pending_until_recorded_handled() {
        let _g = FLAG.lock().unwrap_or_else(|p| p.into_inner());
        set_honor_reconcile_requests(true);
        assert!(reconcile_request_pending(&template(Some("2"), None)));
        assert!(reconcile_request_pending(&template(Some("2"), Some("1"))));
        assert!(!reconcile_request_pending(&template(Some("2"), Some("2"))));
        assert!(!reconcile_request_pending(&template(None, Some("2"))));
        assert_eq!(
            unhandled_request(&template(Some("2"), Some("1"))),
            Some("2")
        );
        set_honor_reconcile_requests(false);
    }

    #[test]
    fn the_request_annotation_is_inert_while_not_honored() {
        let _g = FLAG.lock().unwrap_or_else(|p| p.into_inner());
        set_honor_reconcile_requests(false);
        assert!(!reconcile_request_pending(&template(Some("2"), None)));
        assert_eq!(requested_value(&template(Some("2"), None)), None);
    }

    #[test]
    fn spec_variables_are_part_of_the_material_spec_digest() {
        let digest = |vars: serde_json::Value| {
            let t: InfrastructureTemplate = serde_json::from_value(serde_json::json!({
                "apiVersion": "pangea.pleme.io/v1alpha1",
                "kind": "InfrastructureTemplate",
                "metadata": { "name": "t", "namespace": "default" },
                "spec": {
                    "pangeaNamespace": "n",
                    "source": { "inline": "" },
                    "variables": vars,
                },
            }))
            .unwrap();
            crate::controller::template_controller::material_spec_digest(&t.spec)
        };
        let a = digest(serde_json::json!({ "org": "a" }));
        assert_eq!(a, digest(serde_json::json!({ "org": "a" })));
        assert_ne!(a, digest(serde_json::json!({ "org": "b" })));
    }

    #[test]
    fn the_crd_prints_phase_generation_observed_and_age_in_phase() {
        use kube::CustomResourceExt;
        let crd = InfrastructureTemplate::crd();
        let columns: Vec<(String, String)> = crd.spec.versions[0]
            .additional_printer_columns
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.name, c.json_path))
            .collect();
        for (name, path) in [
            ("Phase", ".status.phase"),
            ("Generation", ".metadata.generation"),
            ("Observed", ".status.observedGeneration"),
            ("Age-In-Phase", ".status.phaseEnteredAt"),
        ] {
            assert!(
                columns.iter().any(|(n, p)| n == name && p == path),
                "missing printer column {name} at {path}: {columns:?}"
            );
        }
    }

    #[test]
    fn the_crd_schema_carries_pass_acknowledged_and_condition_observed_generation() {
        use kube::CustomResourceExt;
        let crd = serde_json::to_value(InfrastructureTemplate::crd()).unwrap();
        let status = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]
            ["status"]["properties"];
        for field in [
            "pass",
            "acknowledgedGeneration",
            "observedGeneration",
            "lastReconcileRequestHandled",
            "generationLagSince",
        ] {
            assert!(status.get(field).is_some(), "status.{field} missing");
        }
        let cond = &status["conditions"]["items"]["properties"];
        assert!(cond.get("observedGeneration").is_some());
    }

    #[test]
    fn nudges_back_off_and_stop_at_the_cap() {
        let t0 = Utc::now();
        assert!(nudge_due(0, None, t0));
        assert!(!nudge_due(1, Some(t0), t0 + chrono::Duration::seconds(60)));
        assert!(nudge_due(1, Some(t0), t0 + chrono::Duration::seconds(120)));
        assert_eq!(nudge_backoff(0), chrono::Duration::seconds(60));
        assert_eq!(nudge_backoff(4), chrono::Duration::seconds(960));
        assert_eq!(nudge_backoff(30), chrono::Duration::seconds(1800));
        assert!(!nudge_due(
            MAX_NUDGES,
            Some(t0),
            t0 + chrono::Duration::days(1)
        ));
    }

    #[test]
    fn every_named_stall_has_a_remedy_and_only_the_redispatchable_are_nudged() {
        use crate::crd::StallState;
        for s in StallState::ALL {
            assert!(!s.remedy().is_empty());
        }
        assert!(!StallState::QueuedBehind.redispatches());
        assert!(!StallState::Unnamed.redispatches());
        assert!(StallState::OrphanedPhase.redispatches());
        assert!(StallState::HeartbeatLost.redispatches());
    }

    mod fake_api {
        use super::*;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        pub const TEMPLATE_PATH: &str =
            "/apis/pangea.pleme.io/v1alpha1/namespaces/default/infrastructuretemplates/t";

        pub fn body(pass: serde_json::Value) -> serde_json::Value {
            serde_json::json!({
                "apiVersion": "pangea.pleme.io/v1alpha1",
                "kind": "InfrastructureTemplate",
                "metadata": { "name": "t", "namespace": "default", "resourceVersion": "7", "generation": 28 },
                "spec": { "pangeaNamespace": "n", "source": { "inline": "" } },
                "status": { "pass": pass },
            })
        }

        pub async fn server(stored_pass: serde_json::Value) -> MockServer {
            let server = MockServer::start().await;
            let reply = body(stored_pass);
            Mock::given(method("PATCH"))
                .and(path(format!("{TEMPLATE_PATH}/status")))
                .respond_with(ResponseTemplate::new(200).set_body_json(reply.clone()))
                .mount(&server)
                .await;
            Mock::given(method("PATCH"))
                .and(path(TEMPLATE_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_json(reply))
                .mount(&server)
                .await;
            server
        }

        pub fn api(server: &MockServer) -> Api<InfrastructureTemplate> {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            let config = kube::Config::new(server.uri().parse().expect("a mock uri"));
            let client = kube::Client::try_from(config).expect("a client for the mock");
            Api::namespaced(client, "default")
        }

        pub async fn patches(server: &MockServer, suffix: &str) -> Vec<serde_json::Value> {
            let want = format!("{TEMPLATE_PATH}{suffix}");
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .filter(|r: &&Request| r.method.as_str() == "PATCH" && r.url.path() == want)
                .map(|r| serde_json::from_slice(&r.body).expect("a json patch body"))
                .collect()
        }
    }

    fn stalled_wire(stall: &str) -> serde_json::Value {
        serde_json::json!({
            "kind": "stalled",
            "generation": 28,
            "since": "2026-10-27T12:05:20.663013Z",
            "stall": stall,
            "reason": "Planning pass for generation 28 started 2026-10-27T11:55:39.523447+00:00 has no heartbeat for 310s",
            "heartbeatAt": "2026-10-27T12:17:44.539569Z",
            "incarnation": "operator-1793096482",
        })
    }

    fn owned_planning() -> PassPhase {
        let started = chrono::DateTime::parse_from_rfc3339("2026-10-27T11:55:39.523447Z")
            .unwrap()
            .with_timezone(&Utc);
        PassPhase::Planning {
            generation: 28,
            started_at: started,
            heartbeat: started,
            queued: None,
        }
    }

    #[tokio::test]
    async fn receipt_2026_10_27_a_landed_beat_withdraws_the_heartbeat_lost_stall_of_its_own_pass() {
        let server = fake_api::server(stalled_wire("heartbeatLost")).await;
        let api = fake_api::api(&server);
        let now = Utc::now();
        assert!(beat_once(&api, "t", &owned_planning(), now, true).await);
        let writes = fake_api::patches(&server, "/status").await;
        assert_eq!(
            writes.len(),
            2,
            "heartbeat, then the withdrawal: {writes:?}"
        );
        let restore = &writes[1];
        assert_eq!(restore["metadata"]["resourceVersion"], "7");
        assert_eq!(restore["status"]["pass"]["kind"], "planning");
        assert_eq!(restore["status"]["pass"]["generation"], 28);
        assert_eq!(
            restore["status"]["pass"]["since"],
            serde_json::json!(owned_planning().to_status().since)
        );
        assert!(restore["status"]["pass"]["stall"].is_null());
        assert!(restore["status"]["pass"]["reason"].is_null());
    }

    #[tokio::test]
    async fn a_beat_never_withdraws_a_stall_it_does_not_disprove() {
        for stall in ["noProgress", "queuedBehind", "orphanedPhase", "unnamed"] {
            let server = fake_api::server(stalled_wire(stall)).await;
            let api = fake_api::api(&server);
            assert!(beat_once(&api, "t", &owned_planning(), Utc::now(), true).await);
            assert_eq!(
                fake_api::patches(&server, "/status").await.len(),
                1,
                "{stall}"
            );
        }
    }

    #[tokio::test]
    async fn resume_off_leaves_the_stall_in_place() {
        let server = fake_api::server(stalled_wire("heartbeatLost")).await;
        let api = fake_api::api(&server);
        assert!(beat_once(&api, "t", &owned_planning(), Utc::now(), false).await);
        assert_eq!(fake_api::patches(&server, "/status").await.len(), 1);
    }

    async fn hung_pass(
        passes: &Arc<PassRegistry>,
        budgets: &Arc<crate::controller::scheduling::FairBudget>,
    ) -> tokio::task::JoinHandle<Option<()>> {
        let runner = Arc::clone(passes);
        let held = Arc::clone(budgets);
        let pass = tokio::spawn(async move {
            runner
                .run(pass_key("default", "t"), async move {
                    let _permit = held.try_acquire("ws").expect("a free slot");
                    futures::future::pending::<()>().await;
                })
                .await
        });
        while !passes.holds("default/t") || budgets.in_flight("ws") == 0 {
            tokio::task::yield_now().await;
        }
        pass
    }

    fn one_slot() -> Arc<crate::controller::scheduling::FairBudget> {
        crate::controller::scheduling::FairBudget::new(
            crate::controller::scheduling::BudgetConfig {
                per_scope: 1,
                global: 1,
            },
        )
    }

    #[tokio::test]
    async fn receipt_2026_10_27_redispatch_preempts_the_hung_pass_so_the_nudge_starts_a_fresh_one()
    {
        let server = fake_api::server(stalled_wire("heartbeatLost")).await;
        let api = fake_api::api(&server);
        let passes = Arc::new(PassRegistry::default());
        let budgets = one_slot();
        let pass = hung_pass(&passes, &budgets).await;
        let now = Utc::now() + chrono::Duration::minutes(10);
        let preempted = redispatch(
            &api,
            &passes,
            "default",
            "t",
            StallState::HeartbeatLost,
            now,
            chrono::Duration::minutes(5),
            true,
        )
        .await
        .expect("the nudge lands");
        assert!(preempted);
        let out = tokio::time::timeout(StdDuration::from_secs(5), pass)
            .await
            .expect("the hung pass returns once preempted")
            .expect("the task joins");
        assert_eq!(out, None);
        assert_eq!(budgets.in_flight("ws"), 0, "the budget slot is released");
        assert!(!passes.holds("default/t"), "the registry entry is released");
        let nudges = fake_api::patches(&server, "").await;
        assert_eq!(nudges.len(), 1);
        assert!(
            nudges[0]["metadata"]["annotations"][RECONCILE_REQUESTED_ANNOTATION]
                .as_str()
                .is_some_and(|v| v.starts_with("watchdog-"))
        );
    }

    #[tokio::test]
    async fn preempt_off_only_nudges() {
        let server = fake_api::server(stalled_wire("heartbeatLost")).await;
        let api = fake_api::api(&server);
        let passes = Arc::new(PassRegistry::default());
        let budgets = one_slot();
        let pass = hung_pass(&passes, &budgets).await;
        let now = Utc::now() + chrono::Duration::minutes(10);
        let preempted = redispatch(
            &api,
            &passes,
            "default",
            "t",
            StallState::HeartbeatLost,
            now,
            chrono::Duration::minutes(5),
            false,
        )
        .await
        .expect("the nudge lands");
        assert!(!preempted);
        assert!(passes.holds("default/t"));
        assert_eq!(budgets.in_flight("ws"), 1);
        assert_eq!(fake_api::patches(&server, "").await.len(), 1);
        pass.abort();
    }

    fn planning_wire(incarnation: &str) -> serde_json::Value {
        serde_json::json!({
            "kind": "planning",
            "generation": 29,
            "since": "2026-10-27T12:58:09.741596Z",
            "heartbeatAt": "2026-10-27T12:59:39.741596Z",
            "incarnation": incarnation,
        })
    }

    async fn adopt_against(
        stored: serde_json::Value,
        adopt: bool,
    ) -> (bool, Vec<serde_json::Value>) {
        let server = fake_api::server(stored.clone()).await;
        let api = fake_api::api(&server);
        let template: InfrastructureTemplate =
            serde_json::from_value(fake_api::body(stored)).expect("the fake template parses");
        let adopted =
            adopt_orphaned_pass(&api, &template, "operator-1793106007", Utc::now(), adopt).await;
        (adopted, fake_api::patches(&server, "/status").await)
    }

    #[tokio::test]
    async fn receipt_2026_10_27_the_new_incarnation_adopts_the_pass_its_predecessor_died_in() {
        let (adopted, writes) = adopt_against(planning_wire("operator-1793103538"), true).await;
        assert!(adopted);
        assert_eq!(writes.len(), 1, "{writes:?}");
        let pass = &writes[0]["status"]["pass"];
        assert_eq!(writes[0]["metadata"]["resourceVersion"], "7");
        assert_eq!(pass["kind"], "pending");
        assert_eq!(pass["generation"], 29);
        assert!(pass["stall"].is_null());

        let mut orphan = stalled_wire("orphanedPhase");
        orphan["incarnation"] = "operator-1793106007".into();
        let (adopted, writes) = adopt_against(orphan, true).await;
        assert!(adopted);
        assert_eq!(writes[0]["status"]["pass"]["kind"], "pending");
    }

    #[tokio::test]
    async fn a_pass_of_this_incarnation_or_a_settled_one_is_not_adopted() {
        for stored in [
            planning_wire("operator-1793106007"),
            stalled_wire("heartbeatLost"),
            serde_json::json!({ "kind": "settled", "generation": 29, "incarnation": "old" }),
        ] {
            let (adopted, writes) = adopt_against(stored.clone(), true).await;
            assert!(!adopted, "{stored}");
            assert!(writes.is_empty(), "{stored}");
        }
    }

    #[tokio::test]
    async fn adopt_off_leaves_the_orphan_to_the_watchdog() {
        let (adopted, writes) = adopt_against(planning_wire("operator-1793103538"), false).await;
        assert!(!adopted);
        assert!(writes.is_empty());
    }

    #[test]
    fn the_stall_switches_default_on() {
        assert!(adopts_orphaned_pass());
        assert!(resumes_on_heartbeat());
        assert!(preempts_stalled_pass());
        assert!(withdraws_heartbeat_lost(Some(
            &PassPhase::Stalled {
                generation: 1,
                since: Utc::now(),
                state: StallState::HeartbeatLost,
                reason: String::new(),
            }
            .to_status()
        )));
        assert!(!withdraws_heartbeat_lost(Some(
            &owned_planning().to_status()
        )));
        assert!(!withdraws_heartbeat_lost(None));
    }

    #[test]
    fn the_ledger_counts_each_named_stall_apart() {
        let status = crate::crd::InfrastructureTemplateStatus::default();
        let l = ledger_with(&status, crate::crd::StallState::OrphanedPhase, Utc::now());
        assert_eq!(l["counts"]["Stalled:orphanedPhase"], 1);
        assert_eq!(l["last"]["trigger"], "Stalled:orphanedPhase");
    }

    static STORE_SWITCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn cached(name: &str) -> InfrastructureTemplate {
        let mut t: InfrastructureTemplate =
            serde_json::from_value(fake_api::body(serde_json::json!(null))).expect("a template");
        t.metadata.name = Some(name.to_string());
        t
    }

    #[tokio::test]
    async fn receipt_2026_11_11_the_watchdog_reads_the_reflector_store_and_lists_nothing() {
        let _g = STORE_SWITCH.lock().await;
        let server = wiremock::MockServer::start().await;
        let api = fake_api::api(&server);
        let (reader, mut writer) = kube::runtime::reflector::store::<InfrastructureTemplate>();
        writer.apply_watcher_event(&kube::runtime::watcher::Event::Apply(cached("a")));
        writer.apply_watcher_event(&kube::runtime::watcher::Event::Apply(cached("b")));
        set_watchdog_from_store(true);
        let seen = watched_templates(&api, Some(&reader))
            .await
            .expect("templates");
        let mut names: Vec<String> = seen.iter().map(|t| t.name_any()).collect();
        names.sort();
        assert_eq!(names, ["a", "b"]);
        assert!(server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty());
    }

    #[tokio::test]
    async fn watchdog_from_store_off_lists_the_api_as_before() {
        let _g = STORE_SWITCH.lock().await;
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path(
                "/apis/pangea.pleme.io/v1alpha1/namespaces/default/infrastructuretemplates",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "apiVersion": "pangea.pleme.io/v1alpha1",
                    "kind": "InfrastructureTemplateList",
                    "metadata": { "resourceVersion": "9" },
                    "items": [fake_api::body(serde_json::json!(null))],
                })),
            )
            .mount(&server)
            .await;
        let api = fake_api::api(&server);
        let (reader, mut writer) = kube::runtime::reflector::store::<InfrastructureTemplate>();
        writer.apply_watcher_event(&kube::runtime::watcher::Event::Apply(cached("a")));
        let listed = watched_templates(&api, None).await.expect("listed");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name_any(), "t");
        set_watchdog_from_store(false);
        let off = watched_templates(&api, Some(&reader)).await;
        set_watchdog_from_store(true);
        let off = off.expect("listed");
        assert_eq!(off.len(), 1);
        assert_eq!(off[0].name_any(), "t");
        assert_eq!(
            server.received_requests().await.unwrap_or_default().len(),
            2
        );
    }

    #[test]
    fn parked_pass_alive_defaults_on_and_its_setter_turns_it_off() {
        assert!(parked_pass_alive());
        set_parked_pass_alive(false);
        let off = parked_pass_alive();
        set_parked_pass_alive(true);
        assert!(!off);
        assert!(parked_pass_alive());
    }

    #[test]
    fn a_template_the_gate_holds_is_parked_only_when_the_switch_is_on() {
        use crate::controller::scheduling::{BudgetConfig, FairBudget};
        use pangea_leaf::admit::{Candidate, WorkClass};
        let gate = super::super::leaf_gate::LeafGate::default();
        let budgets = FairBudget::new(BudgetConfig {
            per_scope: 1,
            global: 16,
        });
        let cfg = crate::config::LeafConfig::default();
        let now = std::time::Instant::now();
        let cand = |name: &str| Candidate {
            name: ["default", name].join("/"),
            scope: "org".into(),
            credential: None,
            class: WorkClass::Change,
            depth: 0,
            since: 0,
        };
        let _held = gate
            .try_admit(&budgets, cand("first"), None, &cfg, now)
            .expect("the only slot");
        assert!(gate
            .try_admit(&budgets, cand("t"), None, &cfg, now)
            .is_none());
        let waiting = cached("t");
        let running = cached("first");
        assert!(parked_at(&gate, &waiting, true, now));
        assert!(!parked_at(&gate, &waiting, false, now));
        assert!(!parked_at(&gate, &running, true, now));
    }

    #[tokio::test]
    async fn the_store_is_used_once_ready_and_only_when_the_switch_is_on() {
        use kube::runtime::watcher::Event;
        let (reader, mut writer) = kube::runtime::reflector::store::<InfrastructureTemplate>();
        writer.apply_watcher_event(&Event::Init);
        writer.apply_watcher_event(&Event::InitApply(cached("a")));
        writer.apply_watcher_event(&Event::InitDone);
        assert!(ready_store(Some(reader.clone()), false).await.is_none());
        assert!(ready_store(None, true).await.is_none());
        let ready = ready_store(Some(reader), true)
            .await
            .expect("a ready store");
        assert_eq!(ready.state().len(), 1);
        let (unready, dropped) = kube::runtime::reflector::store::<InfrastructureTemplate>();
        drop(dropped);
        assert!(ready_store(Some(unready), true).await.is_none());
    }

    #[tokio::test]
    async fn receipt_2026_12_03_a_store_that_never_finishes_its_initial_list_does_not_hold_the_watchdog(
    ) {
        use kube::runtime::watcher::Event;
        let (reader, mut writer) = kube::runtime::reflector::store::<InfrastructureTemplate>();
        writer.apply_watcher_event(&Event::Init);
        writer.apply_watcher_event(&Event::InitApply(cached("a")));
        let waited = tokio::time::timeout(
            StdDuration::from_secs(2),
            ready_store(Some(reader.clone()), true),
        )
        .await;
        assert!(
            matches!(waited, Ok(None)),
            "an unready store must answer at once so the tick lists instead"
        );
        let mut pending = Some(reader);
        assert!(store_now(&mut pending).is_none());
        assert!(
            pending.is_some(),
            "a store still filling is kept for the next tick"
        );
        writer.apply_watcher_event(&Event::InitDone);
        let ready = store_now(&mut pending).expect("ready once InitDone lands");
        assert_eq!(ready.state().len(), 1);
        assert!(pending.is_none());
        let (closed, dropped) = kube::runtime::reflector::store::<InfrastructureTemplate>();
        drop(dropped);
        let mut gone = Some(closed);
        assert!(store_now(&mut gone).is_none());
        assert!(
            gone.is_none(),
            "a closed store is given up, not retried every tick"
        );
    }

    fn planning_since(
        now: chrono::DateTime<Utc>,
        started_ago: i64,
        beat_ago: i64,
    ) -> crate::crd::InfrastructureTemplateStatus {
        let mut status = crate::crd::InfrastructureTemplateStatus::default();
        status.observed_generation = 3;
        let mut pass = PassPhase::Planning {
            generation: 3,
            started_at: now - chrono::Duration::seconds(started_ago),
            heartbeat: now - chrono::Duration::seconds(beat_ago),
            queued: None,
        }
        .to_status();
        pass.incarnation = Some(super::super::pass::incarnation().to_string());
        status.pass = Some(pass);
        status
    }

    fn stall_of(p: &PassPhase) -> Option<StallState> {
        match p {
            PassPhase::Stalled { state, .. } => Some(*state),
            _ => None,
        }
    }

    fn awaiting_template(
        phase: &str,
        pending: Option<&str>,
        approved: Option<&str>,
        status: crate::crd::InfrastructureTemplateStatus,
    ) -> InfrastructureTemplate {
        let mut spec = serde_json::json!({
            "source": { "inline": "ignored" },
            "pangeaNamespace": "test",
        });
        if let Some(h) = approved {
            spec["approvedPlanHash"] = serde_json::json!(h);
        }
        let mut t: InfrastructureTemplate = serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "InfrastructureTemplate",
            "metadata": { "name": "eks-kms", "namespace": "default", "generation": 3 },
            "spec": spec,
        }))
        .unwrap();
        let mut status = status;
        status.phase = Some(serde_json::from_value(serde_json::json!(phase)).unwrap());
        status.pending_plan_hash = pending.map(str::to_string);
        t.status = Some(status);
        t
    }

    #[test]
    fn receipt_2026_12_10_a_pass_awaiting_approval_is_not_heartbeat_lost_between_its_requeues() {
        let d = Deadlines::default();
        let now = Utc::now();
        let status = planning_since(now, 1830, 331);
        let waiting = awaiting_template("Planning", Some("37a08a335bc1"), None, status.clone());
        assert!(approval_wait_holds(&waiting, false, true));
        let (alive, patch) = watch_patch_held(&status, 3, now, &d, false, true, true);
        assert_eq!(alive.pass.kind(), PassKind::Planning);
        let patch = patch.expect("an approval wait with an old stored beat writes it");
        assert_eq!(
            patch["status"]["pass"]["heartbeatAt"],
            serde_json::json!(now)
        );
        assert!(
            patch["status"]["pass"]["kind"].is_null(),
            "only the beat: {patch}"
        );
        let off = approval_wait_holds(&waiting, false, false);
        let (old, _) = watch_patch_held(&status, 3, now, &d, false, off, true);
        assert_eq!(stall_of(&old.pass), Some(StallState::HeartbeatLost));
    }

    #[test]
    fn an_approval_wait_holds_only_a_planning_template_no_reconcile_owns_on_an_unapproved_hash() {
        let status = crate::crd::InfrastructureTemplateStatus::default;
        let pending = Some("37a08a335bc1");
        assert!(!approval_wait_holds(
            &awaiting_template("Planning", pending, None, status()),
            true,
            true
        ));
        assert!(!approval_wait_holds(
            &awaiting_template("Planning", pending, pending, status()),
            false,
            true
        ));
        assert!(!approval_wait_holds(
            &awaiting_template("Ready", pending, None, status()),
            false,
            true
        ));
        assert!(!approval_wait_holds(
            &awaiting_template("Planning", None, None, status()),
            false,
            true
        ));
    }

    #[test]
    fn receipt_2026_12_11_a_proof_leaf_replanning_on_an_unapproved_hash_is_not_an_unnamed_stall() {
        let d = Deadlines::default();
        let now = Utc::now();
        let mut status = planning_since(now, 7202, 20);
        status.last_planned_at = Some(now - chrono::Duration::seconds(95));
        let waiting = awaiting_template("Planning", Some("a5d755a0384a4b03"), None, status.clone());
        assert!(approval_wait_holds_at(&waiting, true, true, now, d.no_progress));
        let (alive, _) = watch_patch_held(&status, 3, now, &d, true, true, true);
        assert_eq!(alive.pass.kind(), PassKind::Planning);
        let (before, _) = watch_patch_held(&status, 3, now, &d, true, false, true);
        assert_eq!(stall_of(&before.pass), Some(StallState::Unnamed));
    }

    #[test]
    fn a_running_replan_that_stopped_finishing_plans_is_not_held_by_the_approval_wait() {
        let d = Deadlines::default();
        let now = Utc::now();
        let mut status = planning_since(now, 7202, 20);
        status.last_planned_at = Some(now - d.no_progress - chrono::Duration::seconds(1));
        let waiting = awaiting_template("Planning", Some("a5d755a0384a4b03"), None, status.clone());
        assert!(!approval_wait_holds_at(&waiting, true, true, now, d.no_progress));
        assert!(approval_wait_holds_at(&waiting, false, true, now, d.no_progress));
        assert!(!approval_wait_holds_at(&waiting, true, false, now, d.no_progress));
    }

    #[test]
    fn an_auto_apply_leaf_is_judged_as_before_by_default() {
        let d = Deadlines::default();
        let now = Utc::now();
        let status = planning_since(now, 400, 331);
        let leaf = awaiting_template("Planning", None, None, status.clone());
        let awaiting = approval_wait_holds(&leaf, false, approval_wait_alive());
        assert!(!awaiting);
        let (held, _) = watch_patch_held(&status, 3, now, &d, false, awaiting, true);
        let (before, _) = watch_patch(&status, 3, now, &d, false, true);
        assert_eq!(held.pass, before.pass);
        assert_eq!(stall_of(&held.pass), Some(StallState::HeartbeatLost));
    }

    #[test]
    fn approval_wait_alive_defaults_on_and_its_setter_turns_it_off() {
        assert!(approval_wait_alive());
        set_approval_wait_alive(false);
        let off = approval_wait_alive();
        set_approval_wait_alive(true);
        assert!(!off);
        assert!(approval_wait_alive());
    }

    #[test]
    fn receipt_2026_12_03_a_pass_whose_reconcile_is_running_is_not_heartbeat_lost() {
        let d = Deadlines::default();
        let now = Utc::now();
        let status = planning_since(now, 454, 311);
        let held = reconcile_holds(Some(now), now, d.heartbeat, true);
        assert!(held);
        let (alive, _) = watch_patch(&status, 3, now, &d, held, true);
        assert_eq!(alive.pass.kind(), PassKind::Planning);
        let off = reconcile_holds(Some(now), now, d.heartbeat, false);
        let (old, _) = watch_patch(&status, 3, now, &d, off, false);
        assert_eq!(stall_of(&old.pass), Some(StallState::HeartbeatLost));
        let quiet = now - d.heartbeat - chrono::Duration::seconds(1);
        assert!(
            !reconcile_holds(Some(quiet), now, d.heartbeat, true),
            "a reconcile with no sign for a full deadline is not alive"
        );
        assert!(!reconcile_holds(None, now, d.heartbeat, true));
    }

    #[test]
    fn receipt_2026_12_03_a_parked_pass_persists_its_beat_so_a_lapsed_park_is_not_heartbeat_lost() {
        let d = Deadlines::default();
        let now = Utc::now();
        let status = planning_since(now, 1918, 1694);
        let (parked, patch) = watch_patch(&status, 3, now, &d, true, true);
        assert_eq!(parked.pass.kind(), PassKind::Planning);
        let patch = patch.expect("a parked pass with an old stored beat writes it");
        assert_eq!(
            patch["status"]["pass"]["heartbeatAt"],
            serde_json::json!(now)
        );
        assert!(
            patch["status"]["pass"]["kind"].is_null(),
            "only the beat: {patch}"
        );
        let mut stored = status.clone();
        stored.pass.as_mut().unwrap().heartbeat_at = Some(now);
        let lapsed = now + chrono::Duration::seconds(60);
        let (after, _) = watch_patch(&stored, 3, lapsed, &d, false, true);
        assert_eq!(after.pass.kind(), PassKind::Planning);
        let dead = now + d.heartbeat + chrono::Duration::seconds(1);
        let (stalled, _) = watch_patch(&stored, 3, dead, &d, false, true);
        assert_eq!(
            stall_of(&stalled.pass),
            Some(StallState::HeartbeatLost),
            "a pass nothing holds for a full deadline is still named"
        );
        let (_, old) = watch_patch(&status, 3, now, &d, true, false);
        assert!(old.map_or(true, |p| p["status"]["pass"]["heartbeatAt"].is_null()));
        let (before, _) = watch_patch(&status, 3, lapsed, &d, false, false);
        assert_eq!(stall_of(&before.pass), Some(StallState::HeartbeatLost));
    }

    #[test]
    fn a_held_pass_writes_its_beat_at_most_once_per_half_deadline() {
        let d = Deadlines::default();
        let now = Utc::now();
        let fresh = planning_since(now, 400, 149);
        assert!(persisted_beat(fresh.pass.as_ref(), true, now, d.heartbeat, true).is_none());
        let (_, patch) = watch_patch(&fresh, 3, now, &d, true, true);
        assert!(
            patch.map_or(true, |p| p["status"]["pass"]["heartbeatAt"].is_null()),
            "a fresh stored beat is not rewritten"
        );
        let due = planning_since(now, 400, 150);
        assert_eq!(
            persisted_beat(due.pass.as_ref(), true, now, d.heartbeat, true),
            Some(now)
        );
        assert!(persisted_beat(due.pass.as_ref(), false, now, d.heartbeat, true).is_none());
        let mut settled = due.clone();
        settled.pass.as_mut().unwrap().kind = PassKind::Settled;
        assert!(persisted_beat(settled.pass.as_ref(), true, now, d.heartbeat, true).is_none());
    }

    #[test]
    fn receipt_2026_12_03_a_stall_decided_on_a_stale_view_carries_the_version_it_read() {
        let d = Deadlines::default();
        let now = Utc::now();
        let stale = planning_since(now, 545, 384);
        let (projection, patch) = watch_patch(&stale, 3, now, &d, false, true);
        assert_eq!(stall_of(&projection.pass), Some(StallState::HeartbeatLost));
        let decides = projection_patch(&stale, &projection).is_some();
        assert!(decides);
        let guarded = guard_decision(
            patch.clone().expect("a stall is written"),
            decides,
            Some("4711".into()),
            true,
        );
        assert_eq!(
            guarded["metadata"]["resourceVersion"],
            serde_json::json!("4711"),
            "a stall named from a view the template has moved past must lose to the newer write: {guarded}"
        );
        let unguarded = guard_decision(patch.unwrap(), decides, Some("4711".into()), false);
        assert!(unguarded["metadata"].is_null());
        let mut held = planning_since(now, 1918, 1694);
        held.conditions = watch_patch(&held, 3, now, &d, true, true).0.conditions;
        let (alive, beat) = watch_patch(&held, 3, now, &d, true, true);
        let beat_only = guard_decision(
            beat.expect("a held pass writes its beat"),
            projection_patch(&held, &alive).is_some(),
            Some("4711".into()),
            true,
        );
        assert!(
            beat_only["metadata"].is_null(),
            "a beat alone decides nothing and is never refused: {beat_only}"
        );
    }

    #[test]
    fn receipt_2026_12_03_the_watchdog_judges_the_store_current_object_not_the_tick_snapshot() {
        use kube::runtime::watcher::Event;
        let (reader, mut writer) = kube::runtime::reflector::store::<InfrastructureTemplate>();
        let mut snapshot = cached("akeyless-auth");
        snapshot.metadata.namespace = Some("default".into());
        snapshot.metadata.resource_version = Some("1".into());
        writer.apply_watcher_event(&Event::Apply(snapshot.clone()));
        let tick = reader.state();
        let mut settled = snapshot.clone();
        settled.metadata.resource_version = Some("2".into());
        writer.apply_watcher_event(&Event::Apply(settled));
        let judged = latest_view(Some(&reader), Arc::clone(&tick[0]), true).expect("still present");
        assert_eq!(judged.metadata.resource_version.as_deref(), Some("2"));
        let old = latest_view(Some(&reader), Arc::clone(&tick[0]), false).expect("the snapshot");
        assert_eq!(old.metadata.resource_version.as_deref(), Some("1"));
        writer.apply_watcher_event(&Event::Delete(snapshot));
        assert!(
            latest_view(Some(&reader), Arc::clone(&tick[0]), true).is_none(),
            "a template deleted since the tick began is not judged"
        );
        assert!(latest_view(None, Arc::clone(&tick[0]), true).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn receipt_2026_12_03_a_tick_of_slow_writes_finishes_inside_the_half_deadline() {
        let d = Deadlines::default();
        let held = 700usize;
        let write = StdDuration::from_millis(500);
        let started = tokio::time::Instant::now();
        sweep((0..held).collect(), 16, |_| tokio::time::sleep(write)).await;
        let wide = started.elapsed();
        assert!(
            wide < (d.heartbeat / 2).to_std().unwrap(),
            "700 held passes at 500 ms a write took {wide:?}; a beat due every half deadline lapses"
        );
        let started = tokio::time::Instant::now();
        sweep((0..held).collect(), 1, |_| tokio::time::sleep(write)).await;
        assert!(started.elapsed() >= (d.heartbeat / 2).to_std().unwrap());
    }

    #[test]
    fn watchdog_fresh_view_and_width_default_on_and_their_setters_restore_the_old_tick() {
        assert!(watchdog_fresh_view());
        assert_eq!(watchdog_width(), 16);
        set_watchdog_fresh_view(false);
        set_watchdog_width(0);
        let (off, width) = (watchdog_fresh_view(), watchdog_width());
        set_watchdog_fresh_view(true);
        set_watchdog_width(16);
        assert!(!off);
        assert_eq!(width, 1);
    }

    #[test]
    fn held_pass_beats_defaults_on_and_its_setter_turns_it_off() {
        assert!(held_pass_beats());
        set_held_pass_beats(false);
        let off = held_pass_beats();
        set_held_pass_beats(true);
        assert!(!off);
        assert!(held_pass_beats());
    }
}
