use std::path::Path;

use chrono::{DateTime, Utc};

use crate::controller::import::ImportTarget;
use crate::crd::{PolicyDecision, ProofReceipt};
use crate::error::Result;
use crate::executor::{IacExecutor, ProofPlan};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProofRoute {
    Unsupported,
    Proved(ProofPlan),
}

pub(crate) async fn prove(
    executor: &dyn IacExecutor,
    work_dir: &Path,
    targets: &[ImportTarget],
) -> Result<ProofRoute> {
    let imports: Vec<(String, String)> = targets
        .iter()
        .map(|t| (t.address.clone(), t.id.clone()))
        .collect();
    Ok(match executor.proof_plan(work_dir, &imports).await? {
        Some(plan) => ProofRoute::Proved(plan),
        None => ProofRoute::Unsupported,
    })
}

pub(crate) fn decision(
    aggregate: PolicyDecision,
    proof: &ProofPlan,
    clean_proof_applies: bool,
) -> PolicyDecision {
    match aggregate {
        PolicyDecision::Refuse => PolicyDecision::Refuse,
        PolicyDecision::AutoApply if clean_proof_applies && adopts_without_change(proof) => {
            PolicyDecision::AutoApply
        }
        PolicyDecision::AutoApply | PolicyDecision::RequireApproval => {
            PolicyDecision::RequireApproval
        }
    }
}

pub(crate) fn adopts_without_change(proof: &ProofPlan) -> bool {
    proof.not_imported.is_empty() && proof.artifact.drift_details(1).is_empty()
}

pub(crate) fn plan_content_with_imports(plan_content: String, imported: &[String]) -> String {
    if imported.is_empty() {
        return plan_content;
    }
    let mut lines: Vec<String> = imported.iter().map(|a| format!("{a}|import|")).collect();
    lines.sort();
    if !plan_content.is_empty() {
        lines.insert(0, plan_content);
    }
    lines.join("\n")
}

pub(crate) fn receipt(
    proof: &ProofPlan,
    plan_hash: &str,
    proved_at: DateTime<Utc>,
) -> ProofReceipt {
    let d = &proof.artifact.action_distribution;
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    ProofReceipt {
        imported: count(proof.imported.len()),
        not_imported: count(proof.not_imported.len()),
        add: d.create.saturating_add(d.replace),
        change: d.update,
        destroy: d.delete.saturating_add(d.replace),
        plan_hash: plan_hash.to_string(),
        proved_at,
        not_imported_addresses: proof.not_imported.clone(),
    }
}

pub(crate) fn receipt_to_write(
    prev: Option<&ProofReceipt>,
    next: ProofReceipt,
) -> Option<ProofReceipt> {
    match prev {
        Some(p)
            if ProofReceipt {
                proved_at: next.proved_at,
                ..p.clone()
            } == next =>
        {
            None
        }
        _ => Some(next),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::ActionDistribution;
    use crate::executor::cycle_artifact::{CycleArtifact, PlanAction, TypedResourceChange};
    use crate::executor::RecordingExecutor;

    fn target(address: &str, id: &str) -> ImportTarget {
        ImportTarget {
            address: address.into(),
            id: id.into(),
            source: "importHints".into(),
        }
    }

    fn proof_with(distribution: ActionDistribution, imported: &[&str]) -> ProofPlan {
        ProofPlan {
            artifact: CycleArtifact {
                action_distribution: distribution,
                ..CycleArtifact::default()
            },
            imported: imported.iter().map(|s| s.to_string()).collect(),
            not_imported: vec!["openwrt_uci_section.absent".into()],
        }
    }

    #[tokio::test]
    async fn proof_issues_one_proof_call_and_never_apply_import_or_destroy() {
        let exec = RecordingExecutor::new();
        exec.set_proof_plan(proof_with(ActionDistribution::default(), &["a.b"]));
        let route = prove(
            &exec,
            Path::new("/tmp/proof"),
            &[target("a.b", "id-b"), target("a.c", "id-c")],
        )
        .await
        .unwrap();

        assert!(matches!(route, ProofRoute::Proved(_)));
        let calls = exec.recorded_calls();
        let commands: Vec<&str> = calls.iter().map(|c| c.command).collect();
        assert_eq!(commands, vec!["proof"]);
        assert_eq!(calls[0].args_vec, vec!["a.b=id-b", "a.c=id-c"]);
        for forbidden in ["apply", "import", "destroy"] {
            assert!(!commands.contains(&forbidden), "proof reached {forbidden}");
        }
    }

    #[tokio::test]
    async fn an_executor_without_proof_support_is_unsupported_and_still_applies_nothing() {
        let exec = RecordingExecutor::new();
        let route = prove(&exec, Path::new("/tmp/proof"), &[target("a.b", "id")])
            .await
            .unwrap();
        assert_eq!(route, ProofRoute::Unsupported);
        let commands: Vec<&str> = exec.recorded_calls().iter().map(|c| c.command).collect();
        assert_eq!(commands, vec!["proof"]);
    }

    fn change(address: &str, action: PlanAction) -> TypedResourceChange {
        TypedResourceChange {
            address: address.into(),
            severity: crate::executor::cycle_artifact::action_to_severity(&action),
            action,
        }
    }

    fn proof_of(
        changes: Vec<TypedResourceChange>,
        imported: &[&str],
        absent: &[&str],
    ) -> ProofPlan {
        ProofPlan {
            artifact: CycleArtifact {
                action_distribution: CycleArtifact::action_distribution_from(&changes),
                resource_changes: changes,
                ..CycleArtifact::default()
            },
            imported: imported.iter().map(|s| s.to_string()).collect(),
            not_imported: absent.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn a_proof_with_a_change_never_auto_applies_and_keeps_a_refusal() {
        let changed = proof_of(
            vec![
                change("a.a", PlanAction::NoOp),
                change("a.b", PlanAction::Update),
            ],
            &["a.a", "a.b"],
            &[],
        );
        assert_eq!(
            decision(PolicyDecision::AutoApply, &changed, true),
            PolicyDecision::RequireApproval
        );
        assert_eq!(
            decision(PolicyDecision::RequireApproval, &changed, true),
            PolicyDecision::RequireApproval
        );
        assert_eq!(
            decision(PolicyDecision::Refuse, &changed, true),
            PolicyDecision::Refuse
        );
    }

    #[test]
    fn an_import_only_proof_with_no_change_needs_no_approval() {
        let clean = proof_of(
            vec![
                change("tailscale_acl.fleet", PlanAction::NoOp),
                change("tailscale_device_tags.plo", PlanAction::NoOp),
            ],
            &["tailscale_acl.fleet", "tailscale_device_tags.plo"],
            &[],
        );
        assert!(clean.has_changes());
        assert!(adopts_without_change(&clean));
        assert_eq!(
            decision(PolicyDecision::AutoApply, &clean, true),
            PolicyDecision::AutoApply
        );
        assert_eq!(
            decision(PolicyDecision::RequireApproval, &clean, true),
            PolicyDecision::RequireApproval
        );
        assert_eq!(
            decision(PolicyDecision::Refuse, &clean, true),
            PolicyDecision::Refuse
        );
    }

    #[test]
    fn with_clean_proof_applies_off_every_proof_waits_for_approval() {
        let clean = proof_of(
            vec![change("tailscale_acl.fleet", PlanAction::NoOp)],
            &["tailscale_acl.fleet"],
            &[],
        );
        assert_eq!(
            decision(PolicyDecision::AutoApply, &clean, false),
            PolicyDecision::RequireApproval
        );
        assert_eq!(
            decision(PolicyDecision::AutoApply, &clean, true),
            PolicyDecision::AutoApply
        );
        assert_eq!(
            decision(PolicyDecision::Refuse, &clean, false),
            PolicyDecision::Refuse
        );
    }

    #[test]
    fn an_unimportable_target_keeps_the_proof_behind_approval() {
        let partial = proof_of(vec![change("a.a", PlanAction::NoOp)], &["a.a"], &["a.b"]);
        assert!(!adopts_without_change(&partial));
        assert_eq!(
            decision(PolicyDecision::AutoApply, &partial, true),
            PolicyDecision::RequireApproval
        );
    }

    #[test]
    fn a_replace_counts_as_one_add_and_one_destroy() {
        let proof = proof_with(
            ActionDistribution {
                create: 1,
                update: 2,
                delete: 3,
                replace: 4,
                ..ActionDistribution::default()
            },
            &["a.b"],
        );
        let r = receipt(&proof, "abc", Utc::now());
        assert_eq!((r.imported, r.not_imported), (1, 1));
        assert_eq!((r.add, r.change, r.destroy), (5, 2, 7));
        assert_eq!(r.plan_hash, "abc");
        assert_eq!(r.not_imported_addresses, vec!["openwrt_uci_section.absent"]);
    }

    #[test]
    fn imports_enter_the_hashed_content_so_an_import_only_proof_is_not_empty() {
        assert_eq!(
            plan_content_with_imports("x|update|".into(), &[]),
            "x|update|"
        );
        assert_eq!(
            plan_content_with_imports(String::new(), &["b.b".into(), "a.a".into()]),
            "a.a|import|\nb.b|import|"
        );
        assert_ne!(
            plan_content_with_imports("x|update|".into(), &["a.a".into()]),
            plan_content_with_imports("x|update|".into(), &["a.b".into()])
        );
    }

    #[test]
    fn an_unchanged_receipt_is_not_rewritten_and_keeps_its_first_proof_time() {
        let proof = proof_with(ActionDistribution::default(), &["a.b"]);
        let first = receipt(&proof, "h1", Utc::now() - chrono::Duration::minutes(5));
        assert!(receipt_to_write(Some(&first), receipt(&proof, "h1", Utc::now())).is_none());
        assert!(receipt_to_write(Some(&first), receipt(&proof, "h2", Utc::now())).is_some());
        assert!(receipt_to_write(None, first.clone()).is_some());
    }
}
