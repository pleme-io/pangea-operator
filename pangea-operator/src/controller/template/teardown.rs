use chrono::{DateTime, Utc};
use kube::ResourceExt;

use crate::controller::{deletion_decision, destroy_authority, DeletionDecision};
use crate::crd::InfrastructureTemplate;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeardownActionKind {
    Destroy,
    BlockAndRequeue,
    OrphanAndRelease,
}

impl From<DeletionDecision> for TeardownActionKind {
    fn from(d: DeletionDecision) -> Self {
        match d {
            DeletionDecision::Destroy => Self::Destroy,
            DeletionDecision::BlockAndRequeue => Self::BlockAndRequeue,
            DeletionDecision::OrphanAndRelease => Self::OrphanAndRelease,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeardownAction {
    pub leaf: String,
    pub kind: TeardownActionKind,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeardownPlan {
    pub actions: Vec<TeardownAction>,
    pub retained: Vec<String>,
}

impl TeardownPlan {
    #[must_use]
    pub fn actions_for(&self, leaf: &str) -> Vec<&TeardownAction> {
        self.actions.iter().filter(|a| a.leaf == leaf).collect()
    }
}

#[must_use]
pub fn is_member(template: &InfrastructureTemplate, catalog: &str) -> bool {
    template
        .metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(crate::controller::workspace_catalog_controller::WORKSPACE_LABEL))
        .is_some_and(|c| c == catalog)
}

fn upstreams(template: &InfrastructureTemplate) -> Vec<String> {
    template
        .spec
        .variable_refs
        .iter()
        .flatten()
        .map(|(_, r)| r.template_ref.name.clone())
        .collect()
}

#[must_use]
pub fn teardown_plan(
    catalog: &str,
    templates: &[InfrastructureTemplate],
    now: DateTime<Utc>,
) -> TeardownPlan {
    let members: Vec<&InfrastructureTemplate> =
        templates.iter().filter(|t| is_member(t, catalog)).collect();
    let mut dag = pangea_leaf::dag::TemplateDag::new();
    for t in &members {
        dag.add(&t.name_any(), &upstreams(t));
    }
    let mut order: Vec<String> = dag.destroy_order().unwrap_or_else(|_| {
        let mut names: Vec<String> = members.iter().map(|t| t.name_any()).collect();
        names.sort();
        names
    });
    order.retain(|n| members.iter().any(|t| &t.name_any() == n));
    let mut plan = TeardownPlan::default();
    for name in order {
        let Some(t) = members.iter().find(|t| t.name_any() == name) else {
            continue;
        };
        if t.spec.lifecycle.is_persistent() {
            plan.retained.push(name);
            continue;
        }
        let authority = destroy_authority(t.spec.destroy_authorization.as_ref(), &name, now);
        let decision = deletion_decision(
            crate::controller::effective_destroy_protection(
                t.spec.destroy_protection,
                t.spec.lifecycle,
            ),
            false,
            authority,
        );
        plan.actions.push(TeardownAction {
            leaf: name,
            kind: decision.into(),
        });
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::template_dependency::{published_values, resolve_dependency_vars};
    use crate::crd::LeafLifecycle;
    use serde_json::json;

    const CATALOG: &str = "env";

    fn leaf(name: &str, lifecycle: &str, refs: &[(&str, &str)]) -> InfrastructureTemplate {
        let variable_refs: serde_json::Map<String, serde_json::Value> = refs
            .iter()
            .map(|(var, up)| {
                (
                    (*var).to_string(),
                    json!({"templateRef": {"name": up}, "outputKey": var}),
                )
            })
            .collect();
        let mut spec = json!({
            "source": {"inline": "{}"},
            "dialect": "json",
            "pangeaNamespace": "env",
            "destroyProtection": false,
            "lifecycle": lifecycle,
            "destroyAuthorization": {
                "authorizedBy": "operator",
                "reason": "environment teardown",
                "template": name,
                "expiresAt": "2099-01-01T00:00:00Z",
            },
        });
        if !variable_refs.is_empty() {
            spec["variableRefs"] = serde_json::Value::Object(variable_refs);
        }
        let mut t = InfrastructureTemplate::new(name, serde_json::from_value(spec).unwrap());
        t.metadata.namespace = Some("env".into());
        t.metadata.labels = Some(
            [(
                crate::controller::workspace_catalog_controller::WORKSPACE_LABEL.to_string(),
                CATALOG.to_string(),
            )]
            .into_iter()
            .collect(),
        );
        t
    }

    fn estate(n: usize) -> Vec<InfrastructureTemplate> {
        let mut leaves = vec![leaf("env-kms", "persistent", &[])];
        leaves.push(leaf("env-network", "ephemeral", &[]));
        for i in 0..n {
            leaves.push(leaf(
                &format!("env-app-{i}"),
                "ephemeral",
                &[("vpc_id", "env-network"), ("key_arn", "env-kms")],
            ));
        }
        leaves
    }

    #[test]
    fn a_catalog_teardown_lists_zero_actions_for_its_persistent_leaf() {
        let n = 5;
        let plan = teardown_plan(CATALOG, &estate(n), Utc::now());
        assert!(plan.actions_for("env-kms").is_empty(), "{plan:?}");
        assert_eq!(plan.retained, vec!["env-kms".to_string()]);
        assert_eq!(plan.actions.len(), n + 1, "{plan:?}");
        assert!(plan
            .actions
            .iter()
            .all(|a| a.kind == TeardownActionKind::Destroy));
    }

    #[test]
    fn a_teardown_destroys_dependents_before_their_upstream() {
        let plan = teardown_plan(CATALOG, &estate(2), Utc::now());
        let pos = |leaf: &str| plan.actions.iter().position(|a| a.leaf == leaf).unwrap();
        assert!(pos("env-app-0") < pos("env-network"));
        assert!(pos("env-app-1") < pos("env-network"));
    }

    #[test]
    fn a_persistent_leaf_refuses_destroy_even_when_authorized() {
        let kms = leaf("env-kms", "persistent", &[]);
        assert_eq!(kms.spec.lifecycle, LeafLifecycle::Persistent);
        let authority = destroy_authority(
            kms.spec.destroy_authorization.as_ref(),
            "env-kms",
            Utc::now(),
        );
        let decision = deletion_decision(
            crate::controller::effective_destroy_protection(
                kms.spec.destroy_protection,
                kms.spec.lifecycle,
            ),
            false,
            authority,
        );
        assert_eq!(decision, DeletionDecision::BlockAndRequeue);
    }

    #[test]
    fn lifecycle_defaults_to_ephemeral() {
        let t: crate::crd::InfrastructureTemplateSpec = serde_json::from_value(json!({
            "source": {"inline": "{}"},
            "pangeaNamespace": "p",
        }))
        .unwrap();
        assert_eq!(t.lifecycle, LeafLifecycle::Ephemeral);
    }

    #[test]
    fn a_rebuild_resolves_the_retained_leaf_outputs_by_reference() {
        let mut leaves = estate(1);
        let plan = teardown_plan(CATALOG, &leaves, Utc::now());
        leaves.retain(|t| plan.retained.contains(&t.name_any()));
        let kms = &mut leaves[0];
        kms.status = Some(crate::crd::InfrastructureTemplateStatus {
            outputs: Some(
                [(
                    "key_arn".to_string(),
                    json!({"value": "arn:aws:kms:us-east-1:1:key/k", "sensitive": false}),
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        });
        let rebuilt = leaf(
            "env-app-0",
            "ephemeral",
            &[("key_arn", "env-kms")],
        );
        let refs = rebuilt
            .spec
            .variable_refs
            .clone()
            .unwrap()
            .into_iter()
            .map(|(k, r)| {
                (
                    k,
                    crate::controller::template_dependency::DepRef {
                        template: r.template_ref.name,
                        output_key: r.output_key,
                        mock: r.mock_output,
                    },
                )
            })
            .collect();
        let upstream = leaves
            .iter()
            .map(|t| {
                (
                    t.name_any(),
                    published_values(t.status.as_ref().unwrap().outputs.as_ref().unwrap()),
                )
            })
            .collect();
        let res = resolve_dependency_vars(&refs, &upstream);
        assert!(res.fully_satisfied(), "{res:?}");
        assert_eq!(res.resolved["key_arn"], json!("arn:aws:kms:us-east-1:1:key/k"));
    }
}
