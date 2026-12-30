use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::core::v1::ConfigMap;
use chrono::{DateTime, Utc};
use kube::api::{DeleteParams, ListParams, Preconditions};
use kube::runtime::events::EventType;
use kube::{Api, Client, ResourceExt};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use super::destroy_receipt::{DestroyOutcome, DestroyReceipt, RECEIPT_KEY, RECEIPT_LABEL};
use crate::backend::forget::{ForgetOutcome, ForgetStore, Kept, Proof, RecordedState, Remembered};
use crate::controller::ControllerState;
use crate::crd::{template_schema_name, InfrastructureTemplate, LeafLifecycle};
use crate::error::Result;
use crate::scope::WatchScope;

pub const FORGET_AFTER_DESTROY_ENV: &str = "PANGEA_FORGET_AFTER_DESTROY";
pub const FORGET_SWEEP_INTERVAL_ENV: &str = "PANGEA_FORGET_SWEEP_INTERVAL_SECS";
pub const FORGET_GRACE_ENV: &str = "PANGEA_FORGET_GRACE_SECS";
pub const RECEIPT_KEEP_ENV: &str = "PANGEA_DESTROY_RECEIPT_KEEP_SECS";
pub const MIN_SWEEP_INTERVAL_SECS: u64 = 60;
pub const MAX_SWEEP_INTERVAL_SECS: u64 = 86_400;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgetAfterDestroy {
    #[default]
    Never,
    Ephemeral,
    Always,
}

impl ForgetAfterDestroy {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "never" => Some(Self::Never),
            "ephemeral" => Some(Self::Ephemeral),
            "always" => Some(Self::Always),
            _ => None,
        }
    }

    #[must_use]
    pub fn admits(self, lifecycle: LeafLifecycle) -> bool {
        match self {
            Self::Never => false,
            Self::Ephemeral => lifecycle.is_ephemeral(),
            Self::Always => true,
        }
    }
}

fn default_sweep_interval_secs() -> u64 {
    3_600
}

fn default_grace_secs() -> u64 {
    86_400
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateConfig {
    #[serde(default)]
    pub forget_after_destroy: ForgetAfterDestroy,
    #[serde(default = "default_sweep_interval_secs")]
    pub forget_sweep_interval_secs: u64,
    #[serde(default = "default_grace_secs")]
    pub forget_grace_secs: u64,
    #[serde(default)]
    pub destroy_receipt_keep_secs: u64,
}

impl Default for StateConfig {
    fn default() -> Self {
        Self {
            forget_after_destroy: ForgetAfterDestroy::Never,
            forget_sweep_interval_secs: default_sweep_interval_secs(),
            forget_grace_secs: default_grace_secs(),
            destroy_receipt_keep_secs: 0,
        }
    }
}

impl StateConfig {
    #[must_use]
    pub fn sweep_interval(&self) -> Duration {
        Duration::from_secs(
            self.forget_sweep_interval_secs
                .clamp(MIN_SWEEP_INTERVAL_SECS, MAX_SWEEP_INTERVAL_SECS),
        )
    }
}

pub struct Forget {
    pub config: StateConfig,
    pub store: Arc<dyn ForgetStore>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    Off,
    NotProven,
    Shared(String),
    Kept(Kept),
    Forgotten { artifacts: u64 },
}

impl Settled {
    #[must_use]
    pub fn event(&self) -> Option<(EventType, &'static str, String)> {
        match self {
            Self::Off => None,
            Self::NotProven => Some((
                EventType::Warning,
                "NotForgotten",
                "The destroy did not prove an empty state, so the stored plan, render and state stay in the database".into(),
            )),
            Self::Shared(other) => Some((
                EventType::Warning,
                "NotForgotten",
                format!("{other} stores its artifacts and state under the same key, so they stay in the database"),
            )),
            Self::Kept(kept) => Some((
                EventType::Warning,
                "NotForgotten",
                format!("The stored plan, render and state stay in the database: {kept}"),
            )),
            Self::Forgotten { artifacts } => Some((
                EventType::Normal,
                "Forgotten",
                format!("Deleted {artifacts} stored artifact(s) and the state schema of this template"),
            )),
        }
    }
}

#[must_use]
pub fn proven(receipt: &DestroyReceipt) -> bool {
    receipt.outcome == DestroyOutcome::Destroyed
        && receipt.state_observed
        && receipt.remaining.is_empty()
}

fn same_object(a: &InfrastructureTemplate, b: &InfrastructureTemplate) -> bool {
    a.name_any() == b.name_any() && a.namespace() == b.namespace()
}

pub async fn after_destroy(
    template: &InfrastructureTemplate,
    receipt: &DestroyReceipt,
    state: &ControllerState,
) -> Result<Settled> {
    let Some(forget) = state.forget.as_ref() else {
        return Ok(Settled::Off);
    };
    if !forget
        .config
        .forget_after_destroy
        .admits(template.spec.lifecycle)
    {
        return Ok(Settled::Off);
    }
    if !proven(receipt) {
        return Ok(Settled::NotProven);
    }
    let schema = template_schema_name(template);
    let name = template.name_any();
    let namesakes: Vec<InfrastructureTemplate> = crate::scope::list_every_page(
        &state.client,
        &crate::scope::watch_scope(),
        &ListParams::default().fields(&format!("metadata.name={name}")),
    )
    .await?;
    if let Some(other) = namesakes.iter().find(|t| {
        t.name_any() == name && template_schema_name(t) == schema && !same_object(t, template)
    }) {
        return Ok(Settled::Shared(format!(
            "{}/{name}",
            other.namespace().unwrap_or_default()
        )));
    }
    Ok(
        match forget
            .store
            .forget(&schema, &name, Proof::Destroyed)
            .await?
        {
            ForgetOutcome::Forgotten { artifacts } => Settled::Forgotten { artifacts },
            ForgetOutcome::Kept(kept) => Settled::Kept(kept),
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spared {
    Kept(Kept),
    LifecycleUnknown,
    Persistent,
    OwnerUnknown,
    NoArtifacts,
    Failed(String),
}

impl std::fmt::Display for Spared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Kept(kept) => write!(f, "{kept}"),
            Self::LifecycleUnknown => f.write_str("no destroy receipt says that it was ephemeral"),
            Self::Persistent => f.write_str("its destroy receipt says that it was persistent"),
            Self::OwnerUnknown => {
                f.write_str("no destroy receipt places it in a watched namespace")
            }
            Self::NoArtifacts => {
                f.write_str("a state schema with no artifact row, so its age is unknown")
            }
            Self::Failed(e) => write!(f, "the delete failed and is tried again: {e}"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub forgotten: Vec<String>,
    pub spared: Vec<(String, Spared)>,
    pub receipts_dropped: Vec<String>,
    pub receipts_failed: Vec<(String, String)>,
}

#[derive(Debug, Default)]
pub struct Live {
    keys: BTreeSet<(String, String)>,
    names: BTreeSet<String>,
    state_schemas: BTreeSet<String>,
}

fn state_schema(schema: &str, template: &str) -> String {
    pangea_leaf::pg_ident::tofu_state_schema(schema, template)
        .as_str()
        .to_owned()
}

impl Live {
    #[must_use]
    pub fn of(templates: &[InfrastructureTemplate]) -> Self {
        let keys: BTreeSet<(String, String)> = templates
            .iter()
            .map(|t| (template_schema_name(t), t.name_any()))
            .collect();
        let state_schemas = keys.iter().map(|(s, t)| state_schema(s, t)).collect();
        let names = keys.iter().map(|(_, t)| t.clone()).collect();
        Self {
            keys,
            names,
            state_schemas,
        }
    }

    fn owns(&self, r: &Remembered) -> bool {
        self.keys.contains(&(r.schema.clone(), r.template.clone()))
            || self
                .state_schemas
                .contains(&state_schema(&r.schema, &r.template))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Receipts {
    latest: BTreeMap<(String, String), DestroyReceipt>,
    by_name: BTreeMap<String, Vec<DestroyReceipt>>,
    unreadable: usize,
}

fn covers(receipt: &DestroyReceipt, orphan: &Remembered) -> bool {
    orphan.updated_at <= receipt.completed_at
}

impl Receipts {
    #[must_use]
    pub fn with_unreadable(mut self, unreadable: usize) -> Self {
        self.unreadable = unreadable;
        self
    }

    fn of(&self, orphan: &Remembered) -> Option<&DestroyReceipt> {
        self.latest
            .get(&(orphan.schema.clone(), orphan.template.clone()))
            .filter(|r| covers(r, orphan))
    }

    fn placing_by_name(
        &self,
        orphan: &Remembered,
        scope: &WatchScope,
        remembered: &[Remembered],
        live: &Live,
    ) -> Option<&DestroyReceipt> {
        let namesakes = self.by_name.get(&orphan.template)?;
        let latest = namesakes
            .iter()
            .filter(|r| r.schema_name.is_none())
            .max_by_key(|r| r.completed_at)?;
        let only_one_namespace = namesakes
            .iter()
            .all(|r| r.template_namespace == latest.template_namespace);
        let only_one_key = remembered
            .iter()
            .filter(|r| r.template == orphan.template)
            .count()
            == 1;
        (self.unreadable == 0
            && only_one_namespace
            && only_one_key
            && !live.names.contains(&orphan.template)
            && scope.admits(&latest.template_namespace)
            && proven(latest)
            && covers(latest, orphan))
        .then_some(latest)
    }
}

#[must_use]
pub fn latest_receipts(receipts: impl IntoIterator<Item = DestroyReceipt>) -> Receipts {
    let mut out = Receipts::default();
    for r in receipts {
        out.by_name
            .entry(r.template_name.clone())
            .or_default()
            .push(r.clone());
        let Some(schema) = r.schema_name.clone() else {
            continue;
        };
        let key = (schema, r.template_name.clone());
        if out
            .latest
            .get(&key)
            .is_none_or(|have| have.completed_at < r.completed_at)
        {
            out.latest.insert(key, r);
        }
    }
    out
}

fn refusal(
    policy: ForgetAfterDestroy,
    scope: &WatchScope,
    receipt: Option<&DestroyReceipt>,
) -> Option<Spared> {
    if let WatchScope::Namespaces(_) = scope {
        if !receipt.is_some_and(|r| scope.admits(&r.template_namespace)) {
            return Some(Spared::OwnerUnknown);
        }
    }
    match policy {
        ForgetAfterDestroy::Always => None,
        ForgetAfterDestroy::Never => Some(Spared::LifecycleUnknown),
        ForgetAfterDestroy::Ephemeral => match receipt.and_then(|r| r.lifecycle) {
            Some(LeafLifecycle::Ephemeral) => None,
            Some(LeafLifecycle::Persistent) => Some(Spared::Persistent),
            None => Some(Spared::LifecycleUnknown),
        },
    }
}

async fn settle_orphan(
    forget: &Forget,
    scope: &WatchScope,
    orphan: &Remembered,
    receipt: Option<&DestroyReceipt>,
) -> Result<Option<Spared>> {
    if !orphan.past_grace {
        return Ok(Some(Spared::Kept(Kept::Young)));
    }
    let store = forget.store.as_ref();
    let recorded = store
        .recorded_state(&orphan.schema, &orphan.template)
        .await?;
    if let RecordedState::Resources(names) = recorded {
        return Ok(Some(Spared::Kept(Kept::Resources(names))));
    }
    if let Some(spared) = refusal(forget.config.forget_after_destroy, scope, receipt) {
        return Ok(Some(spared));
    }
    let proof = Proof::Orphaned {
        grace_secs: forget.config.forget_grace_secs,
    };
    Ok(
        match store
            .forget(&orphan.schema, &orphan.template, proof)
            .await?
        {
            ForgetOutcome::Forgotten { .. } => None,
            ForgetOutcome::Kept(kept) => Some(Spared::Kept(kept)),
        },
    )
}

pub async fn sweep(
    forget: &Forget,
    scope: &WatchScope,
    remembered: &[Remembered],
    state_schemas: &[String],
    live: &Live,
    receipts: &Receipts,
) -> SweepReport {
    let mut report = SweepReport::default();
    for orphan in remembered.iter().filter(|r| !live.owns(r)) {
        let name = format!("{}/{}", orphan.schema, orphan.template);
        let receipt = receipts
            .of(orphan)
            .or_else(|| receipts.placing_by_name(orphan, scope, remembered, live));
        match settle_orphan(forget, scope, orphan, receipt).await {
            Ok(None) => report.forgotten.push(name),
            Ok(Some(spared)) => report.spared.push((name, spared)),
            Err(e) => report.spared.push((name, Spared::Failed(e.to_string()))),
        }
    }
    let known: BTreeSet<String> = remembered
        .iter()
        .map(|r| state_schema(&r.schema, &r.template))
        .collect();
    for schema in state_schemas {
        if !known.contains(schema) && !live.state_schemas.contains(schema) {
            report.spared.push((schema.clone(), Spared::NoArtifacts));
        }
    }
    report
}

fn parse_receipt(cm: &ConfigMap) -> Option<DestroyReceipt> {
    serde_json::from_str(cm.data.as_ref()?.get(RECEIPT_KEY)?).ok()
}

fn parse_receipts(maps: &[ConfigMap]) -> Receipts {
    let parsed: Vec<DestroyReceipt> = maps.iter().filter_map(parse_receipt).collect();
    let unreadable = maps.len() - parsed.len();
    latest_receipts(parsed).with_unreadable(unreadable)
}

fn spent<'a>(
    maps: &'a [ConfigMap],
    keep_secs: u64,
    now: DateTime<Utc>,
    scope: &WatchScope,
    remembered: &[Remembered],
) -> Vec<&'a ConfigMap> {
    let Some(before) = i64::try_from(keep_secs)
        .ok()
        .filter(|s| *s > 0)
        .and_then(chrono::Duration::try_seconds)
        .and_then(|keep| now.checked_sub_signed(keep))
    else {
        return Vec::new();
    };
    let wanted: BTreeSet<&str> = remembered.iter().map(|r| r.template.as_str()).collect();
    maps.iter()
        .filter(|cm| {
            parse_receipt(cm).is_some_and(|r| {
                proven(&r)
                    && r.completed_at < before
                    && scope.admits(&r.template_namespace)
                    && !wanted.contains(r.template_name.as_str())
            })
        })
        .collect()
}

async fn drop_receipts(api: &Api<ConfigMap>, spent: Vec<&ConfigMap>, report: &mut SweepReport) {
    for cm in spent {
        let name = cm.name_any();
        let only_this_one = DeleteParams {
            preconditions: Some(Preconditions {
                uid: cm.uid(),
                resource_version: cm.resource_version(),
            }),
            ..DeleteParams::default()
        };
        match api.delete(&name, &only_this_one).await {
            Ok(_) => report.receipts_dropped.push(name),
            Err(kube::Error::Api(e)) if e.code == 404 => {}
            Err(e) => report.receipts_failed.push((name, e.to_string())),
        }
    }
}

pub async fn sweep_once(
    client: &Client,
    forget: &Forget,
    scope: &WatchScope,
    operator_namespace: &str,
) -> Result<SweepReport> {
    let remembered = forget
        .store
        .remembered(forget.config.forget_grace_secs)
        .await?;
    let state_schemas = forget.store.state_schemas().await?;
    let templates: Vec<InfrastructureTemplate> =
        crate::scope::list_every_page(client, scope, &ListParams::default()).await?;
    let api: Api<ConfigMap> = Api::namespaced(client.clone(), operator_namespace);
    let labelled = ListParams::default().labels(&format!("{RECEIPT_LABEL}=true"));
    let maps = crate::scope::every_page(&api, &labelled).await?;
    let mut report = sweep(
        forget,
        scope,
        &remembered,
        &state_schemas,
        &Live::of(&templates),
        &parse_receipts(&maps),
    )
    .await;
    let keep = forget.config.destroy_receipt_keep_secs;
    let spent = spent(&maps, keep, Utc::now(), scope, &remembered);
    drop_receipts(&api, spent, &mut report).await;
    Ok(report)
}

fn log(report: &SweepReport) {
    for name in &report.forgotten {
        info!(orphan = %name, "forgot the artifacts and the empty state of a template that no longer exists");
    }
    for (name, spared) in &report.spared {
        match spared {
            Spared::Kept(Kept::Young) => debug!(orphan = %name, "orphan kept: {spared}"),
            Spared::Kept(Kept::Resources(_)) | Spared::Failed(_) => {
                warn!(orphan = %name, "orphan kept: {spared}");
            }
            _ => info!(orphan = %name, "orphan kept: {spared}"),
        }
    }
    for (name, why) in &report.receipts_failed {
        warn!(receipt = %name, "destroy receipt kept, it is tried again: {why}");
    }
    info!(
        receipts_dropped = report.receipts_dropped.len(),
        forgotten = report.forgotten.len(),
        kept = report.spared.len(),
        "orphan sweep finished"
    );
}

pub async fn run(state: ControllerState) {
    let Some(forget) = state.forget.clone() else {
        return;
    };
    let mut tick = tokio::time::interval(forget.config.sweep_interval());
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let scope = crate::scope::watch_scope();
        let home = crate::config::operator_namespace();
        match sweep_once(&state.client, &forget, &scope, &home).await {
            Ok(report) => log(&report),
            Err(e) => warn!(error = %e, "orphan sweep failed; nothing was deleted, it runs again"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_parses_and_admits_by_lifecycle() {
        use ForgetAfterDestroy::{Always, Ephemeral, Never};
        use LeafLifecycle as L;
        assert_eq!(ForgetAfterDestroy::default(), Never);
        assert_eq!(ForgetAfterDestroy::parse(" Always "), Some(Always));
        assert_eq!(ForgetAfterDestroy::parse("sometimes"), None);
        assert!(!Never.admits(L::Ephemeral) && !Never.admits(L::Persistent));
        assert!(Ephemeral.admits(L::Ephemeral) && !Ephemeral.admits(L::Persistent));
        assert!(Always.admits(L::Ephemeral) && Always.admits(L::Persistent));
    }

    #[test]
    fn the_sweep_interval_is_bounded() {
        let every = |forget_sweep_interval_secs| {
            StateConfig {
                forget_sweep_interval_secs,
                ..StateConfig::default()
            }
            .sweep_interval()
            .as_secs()
        };
        assert_eq!((every(0), every(600), every(u64::MAX)), (60, 600, 86_400));
    }

    const OLD: &str = "2026-12-01T00:00:00Z";
    const DESTROYED: &str = "2026-12-02T00:00:00Z";
    const LATER: &str = "2026-12-03T00:00:00Z";

    fn row(schema: &str, updated_at: &str) -> Remembered {
        Remembered {
            schema: schema.into(),
            template: "db".into(),
            past_grace: true,
            updated_at: updated_at.parse().unwrap(),
        }
    }

    fn receipt(extra: serde_json::Value) -> DestroyReceipt {
        let mut r = serde_json::json!({
            "templateNamespace": "apps", "templateName": "db", "templateUid": "u",
            "executor": "magma", "outcome": "destroyed", "authorizedBy": null, "reason": null,
            "plannedAt": DESTROYED, "completedAt": DESTROYED, "stateObserved": true,
            "planned": ["a.b"], "destroyed": ["a.b"], "remaining": [], "error": null,
        });
        r.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(r).unwrap()
    }

    fn cr(name: &str) -> InfrastructureTemplate {
        serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1", "kind": "InfrastructureTemplate",
            "metadata": {"name": name, "namespace": "apps"},
            "spec": {"source": {"inline": "{}"}, "pangeaNamespace": "elsewhere"},
        }))
        .unwrap()
    }

    #[test]
    fn a_receipt_without_a_schema_name_places_an_orphan_only_when_every_condition_holds() {
        use serde_json::json;
        let watched = WatchScope::Namespaces(vec!["apps".into(), "more".into()]);
        let placed = |rows: &[Remembered], receipts: Receipts, live: &[InfrastructureTemplate]| {
            receipts
                .of(&rows[0])
                .or_else(|| receipts.placing_by_name(&rows[0], &watched, rows, &Live::of(live)))
                .is_some()
        };
        let rows = [row("pangea_env", OLD)];
        let plain = || receipt(json!({}));
        assert!(placed(&rows, latest_receipts([plain()]), &[cr("other")]));

        for (why, bad) in [
            ("another name", json!({"templateName": "cache"})),
            (
                "an unwatched namespace",
                json!({"templateNamespace": "secret-ns"}),
            ),
            ("a failed destroy", json!({"outcome": "failed"})),
            ("a state nobody read", json!({"stateObserved": false})),
            ("something remaining", json!({"remaining": ["a.b"]})),
        ] {
            assert!(
                !placed(&rows, latest_receipts([receipt(bad)]), &[]),
                "{why}"
            );
        }
        for (why, second) in [
            (
                "a later failed destroy",
                json!({"completedAt": LATER, "outcome": "failed"}),
            ),
            (
                "a namesake in another namespace",
                json!({"templateNamespace": "more"}),
            ),
            (
                "a namesake that has a schema name",
                json!({"templateNamespace": "more", "schemaName": "pangea_two"}),
            ),
        ] {
            let both = latest_receipts([plain(), receipt(second)]);
            assert!(!placed(&rows, both, &[]), "{why}");
        }
        assert!(
            !placed(&[row("pangea_env", LATER)], latest_receipts([plain()]), &[]),
            "rows newer than the receipt"
        );
        assert!(
            !placed(&rows, latest_receipts([plain()]), &[cr("db")]),
            "a CR of the same name"
        );
        assert!(
            !placed(
                &[row("pangea_env", OLD), row("pangea_two", OLD)],
                latest_receipts([plain()]),
                &[]
            ),
            "two stored keys of the same name"
        );
        assert!(
            !placed(&rows, latest_receipts([plain()]).with_unreadable(1), &[]),
            "a receipt that cannot be read may be the namesake"
        );
    }

    #[test]
    fn an_unreadable_receipt_is_counted_and_an_old_one_never_proves_ephemeral() {
        let map = |body: &str| ConfigMap {
            data: Some(BTreeMap::from([(
                RECEIPT_KEY.to_string(),
                body.to_string(),
            )])),
            ..Default::default()
        };
        let good = serde_json::to_string(&receipt(serde_json::json!({}))).unwrap();
        let parsed = parse_receipts(&[map(&good), map("{"), ConfigMap::default()]);
        assert_eq!((parsed.by_name.len(), parsed.unreadable), (1, 2));
        let scope = WatchScope::Namespaces(vec!["apps".into()]);
        let old = receipt(serde_json::json!({}));
        assert_eq!(
            refusal(ForgetAfterDestroy::Always, &scope, Some(&old)),
            None
        );
        assert_eq!(
            refusal(ForgetAfterDestroy::Ephemeral, &scope, Some(&old)),
            Some(Spared::LifecycleUnknown)
        );
    }
}

#[cfg(all(test, feature = "executor_magma"))]
mod destroy_tests {
    use super::super::test_rig;
    use super::*;
    use crate::backend::InMemoryStateBackend;
    use crate::controller::template_controller::handle_destroying_internal;
    use crate::error::Error;
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const NAME: &str = "env-1-db";
    const SCHEMA: &str = "pangea_env";
    const TEMPLATE_PATH: &str =
        "/apis/pangea.pleme.io/v1alpha1/namespaces/apps/infrastructuretemplates/env-1-db";

    #[derive(Default)]
    struct Memory {
        rows: Mutex<BTreeSet<(String, String)>>,
        fails: Mutex<bool>,
        remembered: Vec<Remembered>,
    }

    #[async_trait::async_trait]
    impl ForgetStore for Memory {
        async fn remembered(&self, _: u64) -> Result<Vec<Remembered>> {
            Ok(self.remembered.clone())
        }
        async fn state_schemas(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        async fn recorded_state(&self, _: &str, _: &str) -> Result<RecordedState> {
            Ok(RecordedState::Empty)
        }
        async fn forget(&self, schema: &str, template: &str, _: Proof) -> Result<ForgetOutcome> {
            if *self.fails.lock().unwrap() {
                return Err(Error::StateBackend("the database is away".into()));
            }
            let gone = self
                .rows
                .lock()
                .unwrap()
                .remove(&(schema.to_string(), template.to_string()));
            Ok(ForgetOutcome::Forgotten {
                artifacts: u64::from(gone),
            })
        }
    }

    fn template(namespace: &str, lifecycle: &str) -> Value {
        json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "InfrastructureTemplate",
            "metadata": {
                "name": NAME, "namespace": namespace, "uid": format!("{namespace}-uid"),
                "resourceVersion": "7", "generation": 2,
                "finalizers": [super::super::finalizer::FINALIZER_NAME],
            },
            "spec": {
                "source": {"inline": "{}"}, "dialect": "json", "pangeaNamespace": "env",
                "executor": "magma", "destroyProtection": false, "lifecycle": lifecycle,
            },
            "status": {"phase": "Destroying"},
        })
    }

    struct Rig {
        server: MockServer,
        state: ControllerState,
        store: Arc<Memory>,
        template: InfrastructureTemplate,
        _dir: tempfile::TempDir,
    }

    impl Rig {
        async fn new(policy: ForgetAfterDestroy, lifecycle: &str, namesakes: Vec<Value>) -> Self {
            let server = MockServer::start().await;
            let reply = template("apps", lifecycle);
            Mock::given(wiremock::matchers::any())
                .respond_with(move |r: &Request| {
                    let path = r.url.path();
                    match r.method.as_str() {
                        "PATCH" if path.starts_with(TEMPLATE_PATH) => {
                            ResponseTemplate::new(200).set_body_json(&reply)
                        }
                        "GET" if path.ends_with("/infrastructuretemplates") => {
                            let mut items = vec![reply.clone()];
                            items.extend(namesakes.clone());
                            ResponseTemplate::new(200).set_body_json(json!({
                                "apiVersion": "pangea.pleme.io/v1alpha1",
                                "kind": "InfrastructureTemplateList",
                                "metadata": {}, "items": items,
                            }))
                        }
                        "POST" => ResponseTemplate::new(201)
                            .set_body_json(serde_json::from_slice::<Value>(&r.body).unwrap()),
                        _ => test_rig::not_found(),
                    }
                })
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let mut state = test_rig::state(&server, dir.path()).await;
            state.state_backend = Some(Arc::new(InMemoryStateBackend::new()));
            let store = Arc::new(Memory::default());
            store
                .rows
                .lock()
                .unwrap()
                .insert((SCHEMA.to_string(), NAME.to_string()));
            state.forget = Some(Arc::new(Forget {
                config: StateConfig {
                    forget_after_destroy: policy,
                    ..StateConfig::default()
                },
                store: store.clone(),
            }));
            Self {
                server,
                state,
                store,
                template: serde_json::from_value(template("apps", lifecycle)).unwrap(),
                _dir: dir,
            }
        }

        async fn destroy(&self) {
            handle_destroying_internal(&self.template, &self.state)
                .await
                .unwrap();
        }

        fn remembers(&self) -> bool {
            !self.store.rows.lock().unwrap().is_empty()
        }

        async fn bodies(&self, method: &str, path: &str) -> Vec<String> {
            self.server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method.as_str() == method && r.url.path() == path)
                .map(|r| String::from_utf8_lossy(&r.body).into_owned())
                .collect()
        }

        async fn released(&self) -> bool {
            !self.bodies("PATCH", TEMPLATE_PATH).await.is_empty()
        }
    }

    #[tokio::test]
    async fn a_full_destroy_forgets_before_the_finalizer_goes_when_the_policy_says_so() {
        for (policy, lifecycle, forgets) in [
            (ForgetAfterDestroy::Never, "ephemeral", false),
            (ForgetAfterDestroy::Ephemeral, "ephemeral", true),
            (ForgetAfterDestroy::Always, "ephemeral", true),
        ] {
            let rig = Rig::new(policy, lifecycle, vec![]).await;
            rig.destroy().await;
            assert_eq!(rig.remembers(), !forgets, "{policy:?}");
            assert!(rig.released().await, "{policy:?}");
        }
    }

    #[tokio::test]
    async fn a_forget_that_fails_keeps_the_finalizer_and_the_next_pass_finishes() {
        let rig = Rig::new(ForgetAfterDestroy::Always, "ephemeral", vec![]).await;
        *rig.store.fails.lock().unwrap() = true;
        rig.destroy().await;
        assert!(rig.remembers());
        assert!(!rig.released().await, "the finalizer must stay");
        let status = rig
            .bodies("PATCH", &format!("{TEMPLATE_PATH}/status"))
            .await
            .concat();
        assert!(status.contains("could not be deleted"), "{status}");
        assert!(status.contains("the database is away"), "{status}");

        *rig.store.fails.lock().unwrap() = false;
        rig.destroy().await;
        assert!(!rig.remembers());
        assert!(rig.released().await);
    }

    #[tokio::test]
    async fn a_destroy_that_leaves_a_resource_forgets_nothing() {
        let rig = Rig::new(ForgetAfterDestroy::Always, "ephemeral", vec![]).await;
        let left = json!({
            "version": 4, "terraform_version": "1.7.0", "serial": 1,
            "lineage": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "outputs": {},
            "resources": [{
                "mode": "managed", "type": "nosuchprovider_db", "name": "db",
                "provider": "provider[\"registry.terraform.io/example/nosuchprovider\"]",
                "instances": [{"schema_version": 0, "attributes": {"id": "db-1"}}],
            }],
        });
        rig.state
            .state_backend
            .as_ref()
            .unwrap()
            .save_state(SCHEMA, NAME, "default", left.to_string().as_bytes())
            .await
            .unwrap();
        rig.destroy().await;
        assert!(rig.remembers());
        assert!(!rig.released().await);
    }

    #[tokio::test]
    async fn a_template_of_another_namespace_under_the_same_key_keeps_the_rows() {
        let namesake = template("other", "ephemeral");
        let rig = Rig::new(ForgetAfterDestroy::Always, "ephemeral", vec![namesake]).await;
        rig.destroy().await;
        assert!(rig.remembers());
        assert!(rig.released().await);
    }

    #[tokio::test]
    async fn a_receipt_that_does_not_prove_an_empty_state_forgets_nothing() {
        let rig = Rig::new(ForgetAfterDestroy::Always, "ephemeral", vec![]).await;
        let plan = super::super::destroy_receipt::destroy_plan(
            "tofu",
            Some(vec!["a.b".into()]),
            chrono::Utc::now(),
        );
        for (remaining, succeeded) in [
            (None, true),
            (Some(vec!["a.b".to_string()]), true),
            (Some(vec![]), false),
        ] {
            let receipt = super::super::destroy_receipt::receipt(
                &rig.template,
                &plan,
                remaining,
                succeeded,
                None,
                None,
                None,
                chrono::Utc::now(),
            );
            let settled = after_destroy(&rig.template, &receipt, &rig.state)
                .await
                .unwrap();
            assert_eq!(settled, Settled::NotProven);
        }
        assert!(rig.remembers());
    }

    #[test]
    fn the_receipt_records_the_key_and_the_lifecycle_a_later_sweep_needs() {
        let t: InfrastructureTemplate =
            serde_json::from_value(template("apps", "persistent")).unwrap();
        let plan =
            super::super::destroy_receipt::destroy_plan("magma", Some(vec![]), chrono::Utc::now());
        let r = super::super::destroy_receipt::receipt(
            &t,
            &plan,
            Some(vec![]),
            true,
            None,
            None,
            None,
            chrono::Utc::now(),
        );
        assert_eq!(r.schema_name.as_deref(), Some(SCHEMA));
        assert_eq!(r.lifecycle, Some(LeafLifecycle::Persistent));
    }

    type Pages = BTreeMap<String, Vec<ResponseTemplate>>;

    const HOME: &str = "/api/v1/namespaces/pangea-system/configmaps";

    fn crs_in(namespace: &str) -> String {
        format!("/apis/pangea.pleme.io/v1alpha1/namespaces/{namespace}/infrastructuretemplates")
    }

    fn page(kind: &str, items: Vec<Value>, metadata: Value) -> ResponseTemplate {
        let version = match kind {
            "ConfigMapList" => "v1",
            _ => "pangea.pleme.io/v1alpha1",
        };
        ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": version, "kind": kind, "metadata": metadata, "items": items,
        }))
    }

    fn cr(namespace: &str, name: &str) -> Value {
        let mut t = template(namespace, "ephemeral");
        t["metadata"]["name"] = json!(name);
        t
    }

    fn receipt_map(template_name: &str) -> Value {
        let body = json!({
            "templateNamespace": "a", "templateName": template_name, "templateUid": "u",
            "schemaName": SCHEMA, "lifecycle": "ephemeral", "executor": "magma",
            "outcome": "destroyed", "authorizedBy": null, "reason": null,
            "plannedAt": chrono::Utc::now(), "completedAt": chrono::Utc::now(),
            "stateObserved": true, "planned": [], "destroyed": [], "remaining": [], "error": null,
        });
        json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": format!("destroy-receipt-{template_name}")},
            "data": {RECEIPT_KEY: body.to_string()},
        })
    }

    fn two_pages(kind: &str, first: Value, second: Value) -> Vec<ResponseTemplate> {
        vec![
            page(
                kind,
                vec![first],
                json!({"continue": "1", "remainingItemCount": 1}),
            ),
            page(kind, vec![second], json!({"continue": ""})),
        ]
    }

    fn whole_cluster() -> Pages {
        let list = "InfrastructureTemplateList";
        Pages::from([
            (crs_in("a"), two_pages(list, cr("a", "a-1"), cr("a", "a-2"))),
            (crs_in("b"), two_pages(list, cr("b", "b-1"), cr("b", "b-2"))),
            (
                HOME.to_string(),
                two_pages(
                    "ConfigMapList",
                    receipt_map("gone-1"),
                    receipt_map("gone-2"),
                ),
            ),
        ])
    }

    async fn sweep_over(pages: Pages) -> (Result<SweepReport>, Vec<String>, Vec<String>) {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(move |r: &Request| {
                let nth = r
                    .url
                    .query_pairs()
                    .find(|(k, _)| k == "continue")
                    .map_or(0, |(_, v)| v.parse().unwrap());
                pages
                    .get(r.url.path())
                    .and_then(|p: &Vec<ResponseTemplate>| p.get(nth))
                    .cloned()
                    .unwrap_or_else(test_rig::not_found)
            })
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let state = test_rig::state(&server, dir.path()).await;
        let names = ["a-1", "a-2", "b-1", "b-2", "gone-1", "gone-2", "unplaced"];
        let day = chrono::Duration::days(1);
        let store = Arc::new(Memory {
            rows: Mutex::new(
                names
                    .iter()
                    .map(|n| (SCHEMA.to_string(), n.to_string()))
                    .collect(),
            ),
            fails: Mutex::new(false),
            remembered: names
                .iter()
                .map(|n| Remembered {
                    schema: SCHEMA.into(),
                    template: (*n).into(),
                    past_grace: true,
                    updated_at: chrono::Utc::now() - day - day,
                })
                .collect(),
        });
        let forget = Forget {
            config: StateConfig {
                forget_after_destroy: ForgetAfterDestroy::Always,
                ..StateConfig::default()
            },
            store: store.clone(),
        };
        let scope = WatchScope::Namespaces(vec!["a".into(), "b".into()]);
        let report = sweep_once(&state.client, &forget, &scope, "pangea-system").await;
        let left = store
            .rows
            .lock()
            .unwrap()
            .iter()
            .map(|(_, t)| t.clone())
            .collect();
        let asked = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.to_string())
            .collect();
        (report, left, asked)
    }

    #[tokio::test]
    async fn a_sweep_reads_every_page_of_every_watched_namespace_and_of_the_receipts() {
        let (report, left, asked) = sweep_over(whole_cluster()).await;
        let report = report.unwrap();
        assert_eq!(
            report.forgotten,
            vec!["pangea_env/gone-1", "pangea_env/gone-2"]
        );
        assert_eq!(
            report.spared,
            vec![("pangea_env/unplaced".to_string(), Spared::OwnerUnknown)]
        );
        assert_eq!(left, vec!["a-1", "a-2", "b-1", "b-2", "unplaced"]);
        assert!(
            asked
                .iter()
                .any(|u| u.contains("/pangea-system/configmaps") && u.contains("destroy-receipt")),
            "only labelled receipts are asked for: {asked:?}"
        );
    }

    #[tokio::test]
    async fn a_list_that_fails_or_is_incomplete_deletes_nothing() {
        let status = |code: u16, reason: &str| {
            ResponseTemplate::new(code).set_body_json(json!({
                "kind": "Status", "apiVersion": "v1", "status": "Failure",
                "reason": reason, "message": "refused", "code": code,
            }))
        };
        let list = "InfrastructureTemplateList";
        let cut = |metadata: Value| page(list, vec![cr("b", "b-1")], metadata);
        let broken = |path: String, nth: usize, answer: ResponseTemplate| {
            let mut pages = whole_cluster();
            pages.get_mut(&path).unwrap()[nth] = answer;
            pages
        };
        for (why, pages) in [
            (
                "first list fails",
                broken(crs_in("a"), 0, status(500, "InternalError")),
            ),
            (
                "a second namespace is forbidden",
                broken(crs_in("b"), 0, status(403, "Forbidden")),
            ),
            (
                "the kind is not served",
                broken(crs_in("a"), 0, status(404, "NotFound")),
            ),
            (
                "the second page fails",
                broken(crs_in("b"), 1, status(500, "InternalError")),
            ),
            (
                "the continue token expired",
                broken(crs_in("b"), 1, status(410, "Expired")),
            ),
            (
                "items remain with no token",
                broken(crs_in("b"), 0, cut(json!({"remainingItemCount": 1}))),
            ),
            (
                "the token repeats",
                broken(crs_in("b"), 1, cut(json!({"continue": "1"}))),
            ),
            (
                "a CR does not parse",
                broken(
                    crs_in("b"),
                    1,
                    page(
                        list,
                        vec![json!({"metadata": {"name": "b-2"}, "spec": 7})],
                        json!({}),
                    ),
                ),
            ),
            (
                "the body is not a list",
                broken(crs_in("a"), 0, ResponseTemplate::new(200)),
            ),
            (
                "the receipts fail",
                broken(HOME.to_string(), 1, status(500, "InternalError")),
            ),
        ] {
            let (report, left, _) = sweep_over(pages).await;
            assert!(report.is_err(), "{why}: {report:?}");
            assert_eq!(left.len(), 7, "{why}: {left:?}");
        }
    }

    #[test]
    fn a_receipt_goes_only_when_it_is_old_proven_ours_and_no_stored_state_needs_it() {
        let now = Utc::now();
        let map = |name: &str, change: Value| {
            let mut cm = receipt_map(name);
            let mut body: Value =
                serde_json::from_str(cm["data"][RECEIPT_KEY].as_str().unwrap()).unwrap();
            body["completedAt"] = json!(now - chrono::Duration::seconds(101));
            body.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            cm["data"][RECEIPT_KEY] = json!(body.to_string());
            serde_json::from_value::<ConfigMap>(cm).unwrap()
        };
        let mut unreadable = map("unreadable", json!({}));
        unreadable.data = None;
        let maps = [
            map("old", json!({})),
            map(
                "young",
                json!({"completedAt": now - chrono::Duration::seconds(99)}),
            ),
            map("failed", json!({"outcome": "failed"})),
            map("partial", json!({"remaining": ["a.b"]})),
            map("unseen", json!({"stateObserved": false})),
            map("elsewhere", json!({"templateNamespace": "other"})),
            map("db", json!({})),
            unreadable,
        ];
        let scope = WatchScope::Namespaces(vec!["a".into()]);
        let stored = [Remembered {
            schema: SCHEMA.into(),
            template: "db".into(),
            past_grace: true,
            updated_at: now,
        }];
        let gone = |keep| {
            spent(&maps, keep, now, &scope, &stored)
                .iter()
                .map(|cm| cm.name_any())
                .collect::<Vec<_>>()
        };
        assert_eq!(gone(100), vec!["destroy-receipt-old"]);
        for forever in [0, u64::MAX] {
            assert!(gone(forever).is_empty(), "{forever}");
        }
    }

    #[tokio::test]
    async fn a_dropped_receipt_is_the_one_that_was_read_and_a_refusal_is_told() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(|r: &Request| {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                assert_eq!(
                    body["preconditions"],
                    json!({"uid": "u1", "resourceVersion": "7"})
                );
                if r.url.path().ends_with("changed") {
                    return ResponseTemplate::new(409).set_body_json(json!({
                        "kind": "Status", "apiVersion": "v1", "status": "Failure",
                        "reason": "Conflict", "message": "changed", "code": 409,
                    }));
                }
                if r.url.path().ends_with("missing") {
                    return test_rig::not_found();
                }
                ResponseTemplate::new(200)
                    .set_body_json(json!({"kind": "Status", "apiVersion": "v1", "status": "Success"}))
            })
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let state = test_rig::state(&server, dir.path()).await;
        let maps: Vec<ConfigMap> = ["old", "changed", "missing"]
            .iter()
            .map(|n| {
                let mut cm = receipt_map(n);
                cm["metadata"]["uid"] = json!("u1");
                cm["metadata"]["resourceVersion"] = json!("7");
                serde_json::from_value(cm).unwrap()
            })
            .collect();
        let api = Api::namespaced(state.client.clone(), "pangea-system");
        let mut report = SweepReport::default();
        drop_receipts(&api, maps.iter().collect(), &mut report).await;
        assert_eq!(report.receipts_dropped, vec!["destroy-receipt-old"]);
        assert_eq!(report.receipts_failed.len(), 1);
        assert_eq!(report.receipts_failed[0].0, "destroy-receipt-changed");
    }
}
