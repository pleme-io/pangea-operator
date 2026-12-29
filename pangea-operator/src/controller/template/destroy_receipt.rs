use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use k8s_openapi::api::core::v1::ConfigMap;
use kube::api::{ObjectMeta, Patch, PatchParams};
use kube::{Api, Client, ResourceExt};
use serde::{Deserialize, Serialize};

use crate::crd::{DestroyPlan, InfrastructureTemplate, LeafLifecycle};

pub const RECEIPT_LABEL: &str = "pangea.pleme.io/destroy-receipt";
pub const RECEIPT_KEY: &str = "receipt.json";
pub const EVENT_SAMPLE: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DestroyOutcome {
    Destroyed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DestroyReceipt {
    pub template_namespace: String,
    pub template_name: String,
    pub template_uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<LeafLifecycle>,
    pub executor: String,
    pub outcome: DestroyOutcome,
    pub authorized_by: Option<String>,
    pub reason: Option<String>,
    pub planned_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub state_observed: bool,
    pub planned: Vec<String>,
    pub destroyed: Vec<String>,
    pub remaining: Vec<String>,
    pub error: Option<String>,
}

#[must_use]
pub fn destroy_plan(
    executor: &str,
    addresses: Option<Vec<String>>,
    now: DateTime<Utc>,
) -> DestroyPlan {
    let observed = addresses.is_some();
    let resources: Vec<String> = addresses
        .unwrap_or_default()
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    DestroyPlan {
        planned_at: now,
        executor: executor.to_string(),
        observed,
        count: u32::try_from(resources.len()).unwrap_or(u32::MAX),
        resources,
    }
}

#[must_use]
pub fn planned_message(plan: &DestroyPlan) -> String {
    if !plan.observed {
        return format!(
            "Destroy plan: the {} executor cannot list its state, so the resources to be destroyed are not known before the destroy",
            plan.executor
        );
    }
    let sample: Vec<&str> = plan
        .resources
        .iter()
        .take(EVENT_SAMPLE)
        .map(String::as_str)
        .collect();
    let more = plan.resources.len().saturating_sub(sample.len());
    let tail = if more > 0 {
        format!(" (+{more} more in status.destroyPlan)")
    } else {
        String::new()
    };
    format!(
        "Destroy plan: {} resource(s) will be destroyed: {}{tail}",
        plan.count,
        sample.join(", ")
    )
}

#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn receipt(
    template: &InfrastructureTemplate,
    plan: &DestroyPlan,
    remaining: Option<Vec<String>>,
    succeeded: bool,
    error: Option<String>,
    authorized_by: Option<String>,
    reason: Option<String>,
    now: DateTime<Utc>,
) -> DestroyReceipt {
    let state_observed = plan.observed && remaining.is_some();
    let remaining: BTreeSet<String> = remaining.unwrap_or_default().into_iter().collect();
    let destroyed = if state_observed {
        plan.resources
            .iter()
            .filter(|a| !remaining.contains(*a))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let outcome = if succeeded && (!state_observed || remaining.is_empty()) {
        DestroyOutcome::Destroyed
    } else {
        DestroyOutcome::Failed
    };
    DestroyReceipt {
        template_namespace: template.namespace().unwrap_or_default(),
        template_name: template.name_any(),
        template_uid: template.uid().unwrap_or_default(),
        schema_name: Some(crate::crd::template_schema_name(template)),
        lifecycle: Some(template.spec.lifecycle),
        executor: plan.executor.clone(),
        outcome,
        authorized_by,
        reason,
        planned_at: plan.planned_at,
        completed_at: now,
        state_observed,
        planned: plan.resources.clone(),
        destroyed,
        remaining: remaining.into_iter().collect(),
        error,
    }
}

#[must_use]
pub fn config_map_name(r: &DestroyReceipt) -> String {
    let uid: String = r
        .template_uid
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    let raw = format!(
        "destroy-receipt-{}-{}-{uid}",
        r.template_namespace, r.template_name
    );
    let mut name: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    if name.len() > 253 {
        let keep = 253 - uid.len() - 1;
        name = format!("{}-{uid}", &name[..keep]);
    }
    name.trim_end_matches('-').to_string()
}

pub fn to_config_map(r: &DestroyReceipt, namespace: &str) -> serde_json::Result<ConfigMap> {
    let body = serde_json::to_string_pretty(r)?;
    let outcome = match r.outcome {
        DestroyOutcome::Destroyed => "destroyed",
        DestroyOutcome::Failed => "failed",
    };
    let labels = BTreeMap::from([
        (
            "app.kubernetes.io/name".to_string(),
            "pangea-operator".to_string(),
        ),
        (RECEIPT_LABEL.to_string(), "true".to_string()),
        (
            "pangea.pleme.io/destroy-outcome".to_string(),
            outcome.to_string(),
        ),
    ]);
    let annotations = BTreeMap::from([
        (
            "pangea.pleme.io/template".to_string(),
            format!("{}/{}", r.template_namespace, r.template_name),
        ),
        (
            "pangea.pleme.io/template-uid".to_string(),
            r.template_uid.clone(),
        ),
    ]);
    Ok(ConfigMap {
        metadata: ObjectMeta {
            name: Some(config_map_name(r)),
            namespace: Some(namespace.to_string()),
            labels: Some(labels),
            annotations: Some(annotations),
            ..Default::default()
        },
        data: Some(BTreeMap::from([(RECEIPT_KEY.to_string(), body)])),
        ..Default::default()
    })
}

pub async fn publish(r: &DestroyReceipt, client: Client, namespace: &str) -> crate::error::Result<String> {
    let cm = to_config_map(r, namespace).map_err(crate::error::Error::Serialization)?;
    let name = config_map_name(r);
    let api: Api<ConfigMap> = Api::namespaced(client, namespace);
    match api.create(&Default::default(), &cm).await {
        Ok(_) => Ok(name),
        Err(kube::Error::Api(ae)) if ae.code == 409 => api
            .patch(&name, &PatchParams::apply("pangea-operator"), &Patch::Merge(&cm))
            .await
            .map(|_| name)
            .map_err(crate::error::Error::Kube),
        Err(e) => Err(crate::error::Error::Kube(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template() -> InfrastructureTemplate {
        serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "InfrastructureTemplate",
            "metadata": {"name": "env-42-db", "namespace": "environments", "uid": "0f3a9c2e-aaaa-bbbb-cccc-ddddeeeeffff"},
            "spec": {"source": {"inline": "{}"}, "pangeaNamespace": "environments"}
        }))
        .unwrap()
    }

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-19T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn addrs(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_plan_lists_every_address_in_state_once_and_sorted() {
        let plan = destroy_plan(
            "magma",
            Some(addrs(&["aws_db_instance.db", "aws_db_proxy.proxy", "aws_db_instance.db"])),
            at(),
        );
        assert!(plan.observed);
        assert_eq!(plan.count, 2);
        assert_eq!(plan.resources, addrs(&["aws_db_instance.db", "aws_db_proxy.proxy"]));
        assert!(planned_message(&plan).contains("2 resource(s) will be destroyed: aws_db_instance.db, aws_db_proxy.proxy"));
    }

    #[test]
    fn an_executor_that_cannot_list_state_says_so_rather_than_planning_nothing() {
        let plan = destroy_plan("tofu", None, at());
        assert!(!plan.observed);
        assert!(planned_message(&plan).contains("not known"));
        let r = receipt(&template(), &plan, None, true, None, None, None, at());
        assert!(!r.state_observed);
        assert!(r.destroyed.is_empty());
        assert_eq!(r.outcome, DestroyOutcome::Destroyed);
    }

    #[test]
    fn the_receipt_names_what_was_destroyed_and_what_remains() {
        let plan = destroy_plan(
            "magma",
            Some(addrs(&["aws_db_instance.db", "aws_db_proxy.proxy"])),
            at(),
        );
        let r = receipt(
            &template(),
            &plan,
            Some(addrs(&["aws_db_proxy.proxy"])),
            false,
            Some("destroy failed".into()),
            Some("alice".into()),
            Some("environment env-42 deleted".into()),
            at(),
        );
        assert_eq!(r.outcome, DestroyOutcome::Failed);
        assert_eq!(r.destroyed, addrs(&["aws_db_instance.db"]));
        assert_eq!(r.remaining, addrs(&["aws_db_proxy.proxy"]));
        let ok = receipt(&template(), &plan, Some(vec![]), true, None, None, None, at());
        assert_eq!(ok.outcome, DestroyOutcome::Destroyed);
        assert_eq!(ok.destroyed, plan.resources);
    }

    #[test]
    fn a_successful_destroy_that_leaves_state_behind_is_a_failure() {
        let plan = destroy_plan("magma", Some(addrs(&["aws_db_instance.db"])), at());
        let r = receipt(&template(), &plan, Some(addrs(&["aws_db_instance.db"])), true, None, None, None, at());
        assert_eq!(r.outcome, DestroyOutcome::Failed);
    }

    #[test]
    fn the_receipt_config_map_outlives_the_template() {
        let plan = destroy_plan("magma", Some(addrs(&["aws_db_instance.db"])), at());
        let r = receipt(&template(), &plan, Some(vec![]), true, None, None, None, at());
        let cm = to_config_map(&r, "pangea-system").unwrap();
        assert_eq!(cm.metadata.namespace.as_deref(), Some("pangea-system"));
        assert!(cm.metadata.owner_references.is_none());
        assert_eq!(
            cm.metadata.name.as_deref(),
            Some("destroy-receipt-environments-env-42-db-0f3a9c2e")
        );
        assert_eq!(
            cm.metadata.labels.as_ref().unwrap().get(RECEIPT_LABEL).map(String::as_str),
            Some("true")
        );
        let back: DestroyReceipt =
            serde_json::from_str(&cm.data.unwrap()[RECEIPT_KEY]).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn a_long_name_is_cut_to_a_legal_object_name_that_keeps_the_uid() {
        let mut t = template();
        t.metadata.name = Some("x".repeat(250));
        let plan = destroy_plan("magma", Some(vec![]), at());
        let r = receipt(&t, &plan, Some(vec![]), true, None, None, None, at());
        let name = config_map_name(&r);
        assert!(name.len() <= 253, "{}", name.len());
        assert!(name.ends_with("-0f3a9c2e"));
    }
}
