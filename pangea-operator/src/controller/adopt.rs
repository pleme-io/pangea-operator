use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::crd::{ConflictKind, InfrastructureTemplate};
use crate::executor::cycle_artifact::PlanAction;
use crate::executor::plan_change::{PlanAction as PlannedAction, PlannedChange, ResourceKindClass};
use crate::executor::FailedChangeRecord;
use crate::executor::IacExecutor;

pub const ADOPTION_CONFLICT_CONDITION: &str = "AdoptionConflict";
pub const ADOPTION_CONFLICT_REASON: &str = "ExistingObjectDiffers";
pub const ADOPTED_EXISTING_EVENT: &str = "AdoptedExisting";
pub const KMS_KEY_TYPE: &str = "aws_kms_key";
pub const KMS_ALIAS_TYPE: &str = "aws_kms_alias";
pub const PENDING_DELETION: &str = "PendingDeletion";

#[must_use]
pub fn adopts_on_already_exists(template: &InfrastructureTemplate) -> bool {
    template
        .spec
        .import_policy
        .as_ref()
        .is_some_and(|p| p.adopt_on_already_exists)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub address: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Adopted { address: String, id: String },
    Conflict { address: String, action: PlanAction, differing: Vec<String> },
    Absent { address: String },
    ImportFailed { address: String, reason: String },
}

impl Verdict {
    #[must_use]
    pub fn address(&self) -> &str {
        match self {
            Verdict::Adopted { address, .. }
            | Verdict::Conflict { address, .. }
            | Verdict::Absent { address }
            | Verdict::ImportFailed { address, .. } => address,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub verdicts: Vec<Verdict>,
    pub cancelled_deletions: Vec<String>,
}

impl Report {
    #[must_use]
    pub fn adopted(&self) -> Vec<&str> {
        self.verdicts
            .iter()
            .filter(|v| matches!(v, Verdict::Adopted { .. }))
            .map(Verdict::address)
            .collect()
    }

    #[must_use]
    pub fn conflicts(&self) -> Vec<&Verdict> {
        self.verdicts
            .iter()
            .filter(|v| matches!(v, Verdict::Conflict { .. }))
            .collect()
    }
}

#[must_use]
pub fn conflict_message(conflicts: &[&Verdict]) -> String {
    let parts: Vec<String> = conflicts
        .iter()
        .filter_map(|v| match v {
            Verdict::Conflict {
                address,
                action,
                differing,
            } => Some(format!(
                "{address} ({}; differs in: {})",
                crate::executor::cycle_artifact::plan_action_to_terraform_str(action),
                if differing.is_empty() {
                    "unknown".to_string()
                } else {
                    differing.join(", ")
                }
            )),
            _ => None,
        })
        .collect();
    format!(
        "{ADOPTION_CONFLICT_CONDITION}: an object that already exists differs from its declaration, \
         so it was not adopted and nothing was destroyed or replaced: {}",
        parts.join("; ")
    )
}

#[must_use]
pub fn conflict_condition(conflicts: &[&Verdict]) -> crate::crd::Condition {
    crate::crd::Condition {
        r#type: ADOPTION_CONFLICT_CONDITION.to_string(),
        status: "True".to_string(),
        last_transition_time: chrono::Utc::now(),
        reason: ADOPTION_CONFLICT_REASON.to_string(),
        message: conflict_message(conflicts),
        observed_generation: None,
    }
}

#[must_use]
pub fn already_exists_failures(failed: &[FailedChangeRecord]) -> Vec<String> {
    let mut out: Vec<String> = failed
        .iter()
        .filter(|f| f.action.eq_ignore_ascii_case("create"))
        .filter(|f| {
            crate::controller::conflict::classify_kind(&f.reason) == ConflictKind::AlreadyExists
        })
        .map(|f| f.address.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

#[must_use]
pub fn candidate_for(
    address: &str,
    template: &InfrastructureTemplate,
    planned: &[PlannedChange],
) -> Option<Candidate> {
    if let Some(hint) = template.spec.import_hints.get(address) {
        return Some(Candidate {
            address: address.to_string(),
            id: hint.clone(),
        });
    }
    let change = planned.iter().find(|c| c.address == address);
    let user_ids = template
        .spec
        .import_policy
        .as_ref()
        .map(|p| p.natural_ids.clone())
        .unwrap_or_default();
    if let Some(id_template) = crate::controller::import::resolve_natural_id(address, &user_ids) {
        let attrs = change.and_then(|c| c.after.clone()).unwrap_or(Value::Null);
        let variables = template.spec.variables.clone().unwrap_or_default();
        if let Ok(id) =
            crate::controller::import::substitute_with_planned(&id_template, &attrs, &variables)
        {
            return Some(Candidate {
                address: address.to_string(),
                id,
            });
        }
    }
    change
        .and_then(|c| c.import_id.as_ref())
        .map(|i| Candidate {
            address: address.to_string(),
            id: i.id.clone(),
        })
}

pub async fn adopt(
    executor: &Arc<dyn IacExecutor>,
    work_dir: &Path,
    candidates: &[Candidate],
) -> crate::error::Result<Vec<Verdict>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let imports: Vec<(String, String)> = candidates
        .iter()
        .map(|c| (c.address.clone(), c.id.clone()))
        .collect();
    let Some(probe) = executor.adoption_probe(work_dir, &imports).await? else {
        return Ok(candidates
            .iter()
            .map(|c| Verdict::ImportFailed {
                address: c.address.clone(),
                reason: "this executor cannot prove an adoption".into(),
            })
            .collect());
    };
    let mut verdicts = Vec::new();
    let all_clean = candidates.iter().all(|c| {
        probe
            .entry(&c.address)
            .is_some_and(|e| e.imported && e.is_clean())
    });
    for c in candidates {
        let Some(entry) = probe.entry(&c.address) else {
            verdicts.push(Verdict::Absent {
                address: c.address.clone(),
            });
            continue;
        };
        if !entry.imported {
            verdicts.push(Verdict::Absent {
                address: c.address.clone(),
            });
            continue;
        }
        if !entry.is_clean() {
            verdicts.push(Verdict::Conflict {
                address: c.address.clone(),
                action: entry.action.clone(),
                differing: entry.differing.clone(),
            });
            continue;
        }
        if !all_clean {
            continue;
        }
        match executor.import(work_dir, &c.address, &c.id).await {
            Ok(r) if r.success => verdicts.push(Verdict::Adopted {
                address: c.address.clone(),
                id: c.id.clone(),
            }),
            Ok(r) => verdicts.push(Verdict::ImportFailed {
                address: c.address.clone(),
                reason: format!("{}{}", r.stdout, r.stderr).trim().to_string(),
            }),
            Err(e) => verdicts.push(Verdict::ImportFailed {
                address: c.address.clone(),
                reason: e.to_string(),
            }),
        }
    }
    Ok(verdicts)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KmsKeyFacts {
    pub key_id: String,
    pub key_state: String,
    pub description: String,
    pub tags: BTreeMap<String, String>,
}

#[async_trait]
pub trait KmsKeys: Send + Sync {
    async fn describe(&self, key_id: &str) -> Result<KmsKeyFacts, String>;
    async fn cancel_deletion(&self, key_id: &str) -> Result<(), String>;
    async fn enable(&self, key_id: &str) -> Result<(), String>;
}

fn declared_tags(after: Option<&Value>) -> BTreeMap<String, String> {
    after
        .and_then(|a| a.get("tags"))
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn declared_description(after: Option<&Value>) -> String {
    after
        .and_then(|a| a.get("description"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

#[must_use]
pub fn matches_declaration(facts: &KmsKeyFacts, declared: Option<&Value>) -> bool {
    facts.key_state == PENDING_DELETION
        && facts.description == declared_description(declared)
        && facts.tags == declared_tags(declared)
}

fn referenced_key(alias_after: Option<&Value>) -> Option<String> {
    let target = alias_after?.get("target_key_id")?.as_str()?;
    let inner = target.trim().strip_prefix("${")?.strip_suffix('}')?;
    let mut segs = inner.split('.');
    let ty = segs.next()?;
    let name = segs.next()?;
    (ty == KMS_KEY_TYPE).then(|| format!("{KMS_KEY_TYPE}.{name}"))
}

fn planned_create<'a>(planned: &'a [PlannedChange], address: &str) -> Option<&'a PlannedChange> {
    planned.iter().find(|c| {
        c.address == address
            && c.action == PlannedAction::Create
            && c.kind == ResourceKindClass::Managed
    })
}

pub async fn rescue_pending_deletion_keys(
    executor: &Arc<dyn IacExecutor>,
    kms: &dyn KmsKeys,
    work_dir: &Path,
    planned: &[PlannedChange],
) -> crate::error::Result<Report> {
    let mut report = Report::default();
    for alias in planned.iter().filter(|c| {
        c.action == PlannedAction::Create
            && c.kind == ResourceKindClass::Managed
            && c.address.starts_with(&format!("{KMS_ALIAS_TYPE}."))
    }) {
        let Some(name) = alias
            .after
            .as_ref()
            .and_then(|a| a.get("name"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(key_address) = referenced_key(alias.after.as_ref()) else {
            continue;
        };
        let Some(key) = planned_create(planned, &key_address) else {
            continue;
        };
        let probe = executor
            .adoption_probe(work_dir, &[(alias.address.clone(), name.to_string())])
            .await?;
        let Some(target) = probe
            .as_ref()
            .and_then(|p| p.entry(&alias.address))
            .filter(|e| e.imported)
            .and_then(|e| e.attributes.as_ref())
            .and_then(|a| a.get("target_key_id"))
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let Ok(facts) = kms.describe(&target).await else {
            continue;
        };
        if !matches_declaration(&facts, key.after.as_ref()) {
            continue;
        }
        if let Err(e) = kms.cancel_deletion(&facts.key_id).await {
            report.verdicts.push(Verdict::ImportFailed {
                address: key_address.clone(),
                reason: format!("CancelKeyDeletion {}: {e}", facts.key_id),
            });
            continue;
        }
        report.cancelled_deletions.push(facts.key_id.clone());
        let enabled = key
            .after
            .as_ref()
            .and_then(|a| a.get("is_enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if enabled {
            if let Err(e) = kms.enable(&facts.key_id).await {
                report.verdicts.push(Verdict::ImportFailed {
                    address: key_address.clone(),
                    reason: format!("EnableKey {}: {e}", facts.key_id),
                });
                continue;
            }
        }
        let verdicts = adopt(
            executor,
            work_dir,
            &[
                Candidate {
                    address: key_address.clone(),
                    id: facts.key_id.clone(),
                },
                Candidate {
                    address: alias.address.clone(),
                    id: name.to_string(),
                },
            ],
        )
        .await?;
        report.verdicts.extend(verdicts);
    }
    Ok(report)
}

pub enum Disposition {
    Continue,
    Replan,
    Refused,
}

async fn planned_changes(executor: &Arc<dyn IacExecutor>) -> Vec<PlannedChange> {
    match executor.planned_changes().await {
        Ok(Some(changes)) => changes,
        Ok(None) => Vec::new(),
        Err(e) => {
            tracing::warn!(error = %e, "adoption: planned changes unreadable");
            Vec::new()
        }
    }
}

async fn kms_for(
    template: &InfrastructureTemplate,
    state: &crate::controller::ControllerState,
) -> Option<SignedKms> {
    let creds = template.spec.provider_credentials.as_ref()?;
    let configs =
        crate::controller::template::provider_creds::resolve_provider_configs(creds, template, state)
            .await
            .map_err(|e| tracing::warn!(error = %e, "adoption: aws credentials unresolved"))
            .ok()?;
    SignedKms::from_provider_config(configs.get("aws")?)
}

async fn settle(
    template: &InfrastructureTemplate,
    state: &crate::controller::ControllerState,
    verdicts: &[Verdict],
) -> crate::error::Result<Disposition> {
    use kube::runtime::events::EventType;
    let conflicts: Vec<&Verdict> = verdicts
        .iter()
        .filter(|v| matches!(v, Verdict::Conflict { .. }))
        .collect();
    if !conflicts.is_empty() {
        enter_adoption_conflict(template, state, &conflicts).await?;
        return Ok(Disposition::Refused);
    }
    let adopted: Vec<&str> = verdicts
        .iter()
        .filter(|v| matches!(v, Verdict::Adopted { .. }))
        .map(Verdict::address)
        .collect();
    if adopted.is_empty() {
        return Ok(Disposition::Continue);
    }
    crate::controller::template::events::record_event(
        template,
        state,
        EventType::Normal,
        ADOPTED_EXISTING_EVENT,
        &format!(
            "adopted {} existing object(s) whose scratch plan proved 0 change: {}",
            adopted.len(),
            adopted.join(", ")
        ),
    )
    .await;
    Ok(Disposition::Replan)
}

pub async fn enter_adoption_conflict(
    template: &InfrastructureTemplate,
    state: &crate::controller::ControllerState,
    conflicts: &[&Verdict],
) -> crate::error::Result<()> {
    use kube::runtime::events::EventType;
    use kube::ResourceExt;
    let msg = conflict_message(conflicts);
    crate::controller::template::status::update_phase_with_error(
        template,
        crate::crd::Phase::Refused,
        &msg,
        state,
    )
    .await?;
    let api: kube::Api<InfrastructureTemplate> = kube::Api::namespaced(
        state.client.clone(),
        &template.namespace().unwrap_or_default(),
    );
    let mut conditions = api
        .get(&template.name_any())
        .await
        .ok()
        .and_then(|t| t.status)
        .map(|s| s.conditions)
        .unwrap_or_default();
    conditions.retain(|c| c.r#type != ADOPTION_CONFLICT_CONDITION);
    conditions.push(conflict_condition(conflicts));
    crate::controller::status_patch::patch_status(
        template,
        &state.client,
        serde_json::json!({ "status": { "conditions": conditions } }),
    )
    .await?;
    crate::controller::template::events::record_event(
        template,
        state,
        EventType::Warning,
        ADOPTION_CONFLICT_CONDITION,
        &msg,
    )
    .await;
    Ok(())
}

pub async fn before_apply(
    template: &InfrastructureTemplate,
    state: &crate::controller::ControllerState,
    executor: &Arc<dyn IacExecutor>,
    work_dir: &Path,
) -> crate::error::Result<Disposition> {
    if !adopts_on_already_exists(template) {
        return Ok(Disposition::Continue);
    }
    let planned = planned_changes(executor).await;
    if !planned
        .iter()
        .any(|c| c.address.starts_with(&format!("{KMS_ALIAS_TYPE}.")))
    {
        return Ok(Disposition::Continue);
    }
    let Some(kms) = kms_for(template, state).await else {
        return Ok(Disposition::Continue);
    };
    let report = rescue_pending_deletion_keys(executor, &kms, work_dir, &planned).await?;
    settle(template, state, &report.verdicts).await
}

pub async fn after_failed_apply(
    template: &InfrastructureTemplate,
    state: &crate::controller::ControllerState,
    executor: &Arc<dyn IacExecutor>,
    work_dir: &Path,
    result: &crate::executor::TofuResult,
) -> crate::error::Result<Disposition> {
    if !adopts_on_already_exists(template) || result.success {
        return Ok(Disposition::Continue);
    }
    let mut addresses = already_exists_failures(&result.failed_changes);
    let text = format!("{}\n{}", result.stdout, result.stderr);
    addresses.extend(
        crate::controller::conflict::classify_apply_conflicts(&text)
            .into_iter()
            .filter(|(_, k)| *k == ConflictKind::AlreadyExists)
            .map(|(a, _)| a),
    );
    addresses.sort();
    addresses.dedup();
    if addresses.is_empty() {
        return Ok(Disposition::Continue);
    }
    let planned = planned_changes(executor).await;
    let candidates: Vec<Candidate> = addresses
        .iter()
        .filter_map(|a| candidate_for(a, template, &planned))
        .collect();
    let verdicts = adopt(executor, work_dir, &candidates).await?;
    settle(template, state, &verdicts).await
}

const AWS_CONFIG_FIELDS: [&str; 4] = ["access_key", "secret_key", "token", "region"];

pub struct SignedKms {
    pub credentials: roles_anywhere::eks::StaticCredentials,
    pub region: String,
}

#[must_use]
pub fn aws_keys(aws: &Value) -> Option<roles_anywhere::eks::StaticCredentials> {
    let [access, key, session, _] = AWS_CONFIG_FIELDS.map(|k| {
        aws.get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    });
    Some(crate::source::remote::AwsSession::new(access?, key?, session).signing())
}

impl SignedKms {
    #[must_use]
    pub fn from_provider_config(aws: &Value) -> Option<Self> {
        let region = aws.get("region").and_then(Value::as_str)?.to_string();
        Some(Self {
            credentials: aws_keys(aws)?,
            region,
        })
    }

    async fn call(&self, action: &str, body: Value) -> Result<Value, String> {
        roles_anywhere::kms::call(&self.credentials, &self.region, action, &body)
            .await
            .map_err(|e| e.to_string())
    }
}

#[async_trait]
impl KmsKeys for SignedKms {
    async fn describe(&self, key_id: &str) -> Result<KmsKeyFacts, String> {
        let meta = self
            .call("DescribeKey", serde_json::json!({ "KeyId": key_id }))
            .await?;
        let meta = meta.get("KeyMetadata").cloned().unwrap_or(Value::Null);
        let tags = self
            .call("ListResourceTags", serde_json::json!({ "KeyId": key_id }))
            .await?;
        Ok(KmsKeyFacts {
            key_id: meta
                .get("KeyId")
                .and_then(Value::as_str)
                .unwrap_or(key_id)
                .to_string(),
            key_state: meta
                .get("KeyState")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            description: meta
                .get("Description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            tags: tags
                .get("Tags")
                .and_then(Value::as_array)
                .map(|ts| {
                    ts.iter()
                        .filter_map(|t| {
                            Some((
                                t.get("TagKey")?.as_str()?.to_string(),
                                t.get("TagValue")?.as_str()?.to_string(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    async fn cancel_deletion(&self, key_id: &str) -> Result<(), String> {
        self.call("CancelKeyDeletion", serde_json::json!({ "KeyId": key_id }))
            .await
            .map(|_| ())
    }

    async fn enable(&self, key_id: &str) -> Result<(), String> {
        self.call("EnableKey", serde_json::json!({ "KeyId": key_id }))
            .await
            .map(|_| ())
    }
}

#[cfg(all(test, feature = "executor_magma"))]
mod tests {
    use super::*;
    use crate::backend::state_backend::InMemoryStateBackend;
    use crate::executor::{MagmaExecutor, MagmaExecutorConfig};
    use magma_apply::engine::RoutingProviderFactory;
    use magma_cty::{CtyType, DynamicValue};
    use magma_operator_backend::BackendShape;
    use magma_plugin::provider::{
        PlannedChange as ProviderChange, Provider, ProviderError, ProviderSchema,
    };
    use serde_json::json;
    use std::sync::Mutex;

    const ALIAS: &str = "aws_kms_alias.main";
    const KEY: &str = "aws_kms_key.main";

    type Live = Arc<Mutex<BTreeMap<String, Value>>>;

    fn key_type() -> CtyType {
        CtyType::Object(BTreeMap::from([
            ("id".to_string(), CtyType::String),
            ("key_id".to_string(), CtyType::String),
            ("description".to_string(), CtyType::String),
            ("tags".to_string(), CtyType::map(CtyType::String)),
        ]))
    }

    fn alias_type() -> CtyType {
        CtyType::Object(BTreeMap::from([
            ("id".to_string(), CtyType::String),
            ("name".to_string(), CtyType::String),
            ("target_key_id".to_string(), CtyType::String),
        ]))
    }

    fn type_of(name: &str) -> CtyType {
        if name == KMS_KEY_TYPE {
            key_type()
        } else {
            alias_type()
        }
    }

    struct FakeAws {
        live: Live,
        mutations: Arc<Mutex<Vec<String>>>,
    }

    impl FakeAws {
        fn lookup(&self, ty: &str, id: &str) -> Option<DynamicValue> {
            self.live
                .lock()
                .unwrap()
                .get(&format!("{ty}/{id}"))
                .map(|v| DynamicValue::from_json(v, &type_of(ty)).unwrap())
        }
    }

    #[async_trait::async_trait]
    impl Provider for FakeAws {
        async fn get_schema(&mut self) -> std::result::Result<ProviderSchema, ProviderError> {
            Ok(ProviderSchema {
                provider_config: CtyType::Object(BTreeMap::from([(
                    "region".to_string(),
                    CtyType::String,
                )])),
                resources: BTreeMap::from([
                    (KMS_KEY_TYPE.to_string(), key_type()),
                    (KMS_ALIAS_TYPE.to_string(), alias_type()),
                ]),
                data_sources: BTreeMap::new(),
                resource_versions: BTreeMap::new(),
            })
        }
        async fn configure(
            &mut self,
            _: &DynamicValue,
            _: &str,
        ) -> std::result::Result<(), ProviderError> {
            Ok(())
        }
        async fn plan_resource_change(
            &mut self,
            _: &str,
            _: &DynamicValue,
            _: &DynamicValue,
            _: &DynamicValue,
        ) -> std::result::Result<ProviderChange, ProviderError> {
            Err(ProviderError::NoNewState)
        }
        async fn apply_resource_change(
            &mut self,
            ty: &str,
            _: &DynamicValue,
            _: &DynamicValue,
            _: &DynamicValue,
        ) -> std::result::Result<DynamicValue, ProviderError> {
            self.mutations.lock().unwrap().push(format!("apply {ty}"));
            Err(ProviderError::NoNewState)
        }
        async fn read_resource(
            &mut self,
            ty: &str,
            current: &DynamicValue,
        ) -> std::result::Result<Option<DynamicValue>, ProviderError> {
            let seen = current.to_json(&type_of(ty)).unwrap();
            Ok(seen["id"].as_str().and_then(|id| self.lookup(ty, id)))
        }
        async fn read_data_source(
            &mut self,
            _: &str,
            _: &DynamicValue,
        ) -> std::result::Result<Option<DynamicValue>, ProviderError> {
            Ok(None)
        }
        async fn import_resource_state(
            &mut self,
            ty: &str,
            id: &str,
        ) -> std::result::Result<Option<DynamicValue>, ProviderError> {
            Ok(self.lookup(ty, id))
        }
        async fn upgrade_resource_state(
            &mut self,
            _: &str,
            _: i64,
            _: &[u8],
        ) -> std::result::Result<DynamicValue, ProviderError> {
            Err(ProviderError::NoNewState)
        }
    }

    struct Estate {
        exec: Arc<dyn IacExecutor>,
        dir: tempfile::TempDir,
        mutations: Arc<Mutex<Vec<String>>>,
    }

    async fn estate(resources: Value, live: BTreeMap<String, Value>) -> Estate {
        let live: Live = Arc::new(Mutex::new(live));
        let mutations = Arc::new(Mutex::new(Vec::new()));
        let (l, m) = (Arc::clone(&live), Arc::clone(&mutations));
        let factory = RoutingProviderFactory::new().with_native("aws", move || {
            Box::new(FakeAws {
                live: Arc::clone(&l),
                mutations: Arc::clone(&m),
            }) as Box<dyn Provider>
        });
        let exec = MagmaExecutor::new(MagmaExecutorConfig {
            structural_apply: false,
            state_backend: Arc::new(InMemoryStateBackend::new()),
            schema_name: "adopt_schema".into(),
            template_name: "adopt_template".into(),
            state_name: "default".into(),
            backend_shape: BackendShape::Magma,
            plan_checkpoint: true,
            apply_quantum_secs: None,
            stop: None,
            preflight_laws: false,
            drift_policy: magma_drift::DriftPolicy::conservative_default(),
            audit_log_path: None,
            artifact_store: None,
            provider_configs: BTreeMap::new(),
            provider_guard: crate::executor::provider_guard::ProviderGuardConfig::default(),
            provider_factory: Some(Arc::new(factory)),
            input_variables: Default::default(),
            declared_outputs: false,
            creates: None,
            finder: None,
        });
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(
            dir.path().join("main.tf.json"),
            json!({
                "provider": { "aws": { "region": "us-east-1" } },
                "resource": resources,
            })
            .to_string(),
        )
        .await
        .unwrap();
        Estate {
            exec: Arc::new(exec),
            dir,
            mutations,
        }
    }

    fn live_alias(target: &str) -> (String, Value) {
        (
            format!("{KMS_ALIAS_TYPE}/alias/env"),
            json!({ "id": "alias/env", "name": "alias/env", "target_key_id": target }),
        )
    }

    fn live_key(id: &str) -> (String, Value) {
        (
            format!("{KMS_KEY_TYPE}/{id}"),
            json!({
                "id": id,
                "key_id": id,
                "description": "env state key",
                "tags": { "env": "a" },
            }),
        )
    }

    async fn plan_exit(e: &Estate) -> i32 {
        e.exec.plan(e.dir.path(), None, &[]).await.unwrap().exit_code
    }

    fn alias_candidate() -> Candidate {
        Candidate {
            address: ALIAS.into(),
            id: "alias/env".into(),
        }
    }

    #[tokio::test]
    async fn a_planted_alias_is_adopted_at_zero_change() {
        let e = estate(
            json!({ "aws_kms_alias": { "main": { "name": "alias/env", "target_key_id": "k-live" } } }),
            BTreeMap::from([live_alias("k-live")]),
        )
        .await;
        assert_eq!(plan_exit(&e).await, 2, "before adoption the alias is a create");

        let verdicts = adopt(&e.exec, e.dir.path(), &[alias_candidate()]).await.unwrap();

        assert_eq!(
            verdicts,
            vec![Verdict::Adopted {
                address: ALIAS.into(),
                id: "alias/env".into()
            }]
        );
        assert_eq!(plan_exit(&e).await, 0, "the re-plan proves 0 change");
        assert!(e.mutations.lock().unwrap().is_empty());
    }

    struct FakeKms {
        facts: Mutex<KmsKeyFacts>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl KmsKeys for FakeKms {
        async fn describe(&self, key_id: &str) -> Result<KmsKeyFacts, String> {
            self.calls.lock().unwrap().push(format!("DescribeKey {key_id}"));
            Ok(self.facts.lock().unwrap().clone())
        }
        async fn cancel_deletion(&self, key_id: &str) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("CancelKeyDeletion {key_id}"));
            self.facts.lock().unwrap().key_state = "Disabled".into();
            Ok(())
        }
        async fn enable(&self, key_id: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("EnableKey {key_id}"));
            self.facts.lock().unwrap().key_state = "Enabled".into();
            Ok(())
        }
    }

    fn pending_key(description: &str) -> FakeKms {
        FakeKms {
            facts: Mutex::new(KmsKeyFacts {
                key_id: "k-old".into(),
                key_state: PENDING_DELETION.into(),
                description: description.into(),
                tags: BTreeMap::from([("env".to_string(), "a".to_string())]),
            }),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn planned_key_and_alias() -> (Value, Vec<PlannedChange>) {
        let key = json!({ "description": "env state key", "tags": { "env": "a" } });
        let alias = json!({ "name": "alias/env", "target_key_id": "${aws_kms_key.main.key_id}" });
        let planned = vec![
            PlannedChange {
                address: KEY.into(),
                action: PlannedAction::Create,
                after: Some(key.clone()),
                kind: ResourceKindClass::Managed,
                import_id: None,
            },
            PlannedChange {
                address: ALIAS.into(),
                action: PlannedAction::Create,
                after: Some(alias.clone()),
                kind: ResourceKindClass::Managed,
                import_id: None,
            },
        ];
        (
            json!({ "aws_kms_key": { "main": key }, "aws_kms_alias": { "main": alias } }),
            planned,
        )
    }

    #[tokio::test]
    async fn a_planted_pending_deletion_key_is_cancelled_and_adopted() {
        let (resources, planned) = planned_key_and_alias();
        let e = estate(
            resources,
            BTreeMap::from([live_alias("k-old"), live_key("k-old")]),
        )
        .await;
        let kms = pending_key("env state key");

        let report = rescue_pending_deletion_keys(&e.exec, &kms, e.dir.path(), &planned)
            .await
            .unwrap();

        assert_eq!(report.cancelled_deletions, vec!["k-old".to_string()]);
        assert_eq!(
            *kms.calls.lock().unwrap(),
            vec![
                "DescribeKey k-old".to_string(),
                "CancelKeyDeletion k-old".to_string(),
                "EnableKey k-old".to_string(),
            ]
        );
        assert_eq!(report.adopted(), vec![KEY, ALIAS], "{report:?}");
        assert!(report.conflicts().is_empty());
        assert_eq!(plan_exit(&e).await, 0, "the re-plan proves 0 change");
        assert!(e.mutations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_pending_deletion_key_that_differs_from_its_declaration_is_left_alone() {
        let (resources, planned) = planned_key_and_alias();
        let e = estate(
            resources,
            BTreeMap::from([live_alias("k-old"), live_key("k-old")]),
        )
        .await;
        let kms = pending_key("some other key");

        let report = rescue_pending_deletion_keys(&e.exec, &kms, e.dir.path(), &planned)
            .await
            .unwrap();

        assert!(report.cancelled_deletions.is_empty());
        assert!(report.verdicts.is_empty());
        assert_eq!(*kms.calls.lock().unwrap(), vec!["DescribeKey k-old".to_string()]);
        assert_eq!(plan_exit(&e).await, 2);
    }

    #[tokio::test]
    async fn a_conflicting_existing_object_is_a_typed_bad_state_with_no_destroy_and_no_replace() {
        let e = estate(
            json!({ "aws_kms_alias": { "main": { "name": "alias/env", "target_key_id": "k-declared" } } }),
            BTreeMap::from([live_alias("k-other")]),
        )
        .await;

        let verdicts = adopt(&e.exec, e.dir.path(), &[alias_candidate()]).await.unwrap();

        assert_eq!(
            verdicts,
            vec![Verdict::Conflict {
                address: ALIAS.into(),
                action: PlanAction::Update,
                differing: vec!["target_key_id".into()],
            }]
        );
        let conflicts: Vec<&Verdict> = verdicts.iter().collect();
        let condition = conflict_condition(&conflicts);
        assert_eq!(condition.r#type, ADOPTION_CONFLICT_CONDITION);
        assert_eq!(condition.reason, ADOPTION_CONFLICT_REASON);
        assert!(condition.message.contains(ALIAS), "{}", condition.message);
        assert!(condition.message.contains("target_key_id"), "{}", condition.message);
        assert_eq!(
            plan_exit(&e).await,
            2,
            "nothing was imported: the real state still plans a create, never a delete or replace"
        );
        assert!(e.mutations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_absent_object_is_not_adopted() {
        let e = estate(
            json!({ "aws_kms_alias": { "main": { "name": "alias/env", "target_key_id": "k" } } }),
            BTreeMap::new(),
        )
        .await;
        let verdicts = adopt(&e.exec, e.dir.path(), &[alias_candidate()]).await.unwrap();
        assert_eq!(
            verdicts,
            vec![Verdict::Absent {
                address: ALIAS.into()
            }]
        );
    }

    #[test]
    fn an_already_exists_create_failure_is_an_adoption_candidate() {
        let failed = vec![
            FailedChangeRecord {
                address: ALIAS.into(),
                action: "create".into(),
                reason: "AlreadyExistsException: An alias with the name arn:aws:kms:us-east-1:1:alias/env already exists".into(),
            },
            FailedChangeRecord {
                address: "aws_iam_role.r".into(),
                action: "create".into(),
                reason: "EntityAlreadyExists: Role with name r".into(),
            },
            FailedChangeRecord {
                address: "aws_iam_role.u".into(),
                action: "update".into(),
                reason: "already exists".into(),
            },
            FailedChangeRecord {
                address: "aws_s3_bucket.b".into(),
                action: "create".into(),
                reason: "AccessDenied".into(),
            },
        ];
        assert_eq!(
            already_exists_failures(&failed),
            vec!["aws_iam_role.r".to_string(), ALIAS.to_string()]
        );
    }

    #[test]
    fn adoption_is_off_unless_the_template_selects_it() {
        let mut t = InfrastructureTemplate::new(
            "t",
            serde_json::from_value(json!({
                "source": {"inline": "{}"},
                "pangeaNamespace": "p",
            }))
            .unwrap(),
        );
        assert!(!adopts_on_already_exists(&t));
        t.spec.import_policy = Some(
            serde_json::from_value(json!({ "adoptOnAlreadyExists": true })).unwrap(),
        );
        assert!(adopts_on_already_exists(&t));
    }

    #[test]
    fn an_adopted_existing_object_replans_from_applying() {
        assert_eq!(
            crate::crd::Phase::Applying
                .advance(crate::controller::lifecycle::Trigger::ExistingAdopted)
                .unwrap(),
            crate::crd::Phase::Planning
        );
    }
}
