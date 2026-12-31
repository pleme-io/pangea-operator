//! Typed `IacExecutor` trait — abstraction over `tofu` CLI calls.
//!
//! Reasons this exists:
//!
//!   1. **Testability.** The reconciler can no longer be unit-tested
//!      against `tofu` because `tofu` requires a real cloud account
//!      and a populated workspace. With this trait, tests inject a
//!      `RecordingExecutor` that returns canned responses + asserts on
//!      what the controller called.
//!
//!   2. **Fault injection.** Property tests around apply atomicity,
//!      auto-import, and settling-policy escalation all need to
//!      simulate failures (network drops, OOM, exit-code-1, garbled
//!      JSON). A trait makes that injectable.
//!
//!   3. **Future swap.** Today's executor calls `tofu` (`opentofu`).
//!      A future variant could call `terraform`, or speak directly
//!      to provider APIs without tofu. The trait is the seam.
//!
//! The real implementation (`TofuExecutor`) lives in `executor/tofu.rs`
//! and matches this trait surface 1:1. The unit-test mock
//! (`RecordingExecutor`) lives in `executor/recording.rs`.

use crate::error::Result;
use crate::executor::cycle_artifact::CycleArtifact;
use crate::executor::plan_change::PlannedChange;
use crate::executor::sensitive_outputs::SensitiveOutputs;
use crate::executor::tofu::TofuResult;

use async_trait::async_trait;
use std::path::Path;

/// Async trait covering every `tofu` subcommand the operator invokes.
///
/// Object-safe by design — `Arc<dyn IacExecutor>` is what
/// `ControllerState` holds. New methods MUST be added here whenever
/// a new tofu subcommand becomes load-bearing for any controller.
///
/// Idempotency contract: implementations are expected to be safe
/// against duplicate invocations within a reconcile cycle. Operators
/// retry on transient failures; double-apply, double-import, and
/// double-init must not corrupt state.
/// What can be asked of an executor **without credentials**.
///
/// ── ★★ WHY THIS TRAIT EXISTS — it is a capability boundary, not tidiness ──
///
/// Every other method on [`IacExecutor`] reaches a provider over RPC, and a
/// provider reached without `spec.providerCredentials` does not fail loudly:
/// terraform providers configure themselves from an all-null config object and
/// fall back to ambient env credentials, which in this daemon are deliberately
/// absent. The observable result is an ANONYMOUS request — for GitHub that is
/// `403 API rate limit of 60` against a URL whose owner segment is empty,
/// retried unpaced because the shared pacer keys off a provider entry the empty
/// config never created.
///
/// Before this split, `ControllerState::executor_for` handed back a full
/// `Arc<dyn IacExecutor>` with no credentials resolved, and the credential-aware
/// sibling returned **the same type**. Choosing wrong therefore compiled, and
/// three independent call sites did choose wrong — two of them in files whose
/// neighbouring functions chose correctly:
///
/// | site | what it did blind |
/// |---|---|
/// | `handle_ready`'s drift plan | planned; starved the shared reconcile loop |
/// | `conflict::gather_attrs` | planned AND discarded the error (`let _ =`) |
/// | `run_import_prepass` | `planned_changes()` + read the plan JSON |
///
/// None of them was a careless author: the Ready-phase plan was genuinely
/// credential-free when it was written, and only became a provider path when
/// `plan()` started refreshing. A comment cannot catch a change like that, and
/// an enum parameter would not have either — the caller would simply have named
/// the wrong variant. **A narrower return type catches all three at compile
/// time**, which is why `executor_for` now yields `Arc<dyn ExecutorInfo>` and
/// anything that talks to a provider must go through the credential-aware
/// accessor and cannot be obtained otherwise.
///
/// Adding a method here is a deliberate act: it must be answerable from the
/// executor's own construction, never from a remote call.
pub trait ExecutorInfo: Send + Sync + 'static {
    /// Stable identifier for THIS executor — `"tofu"` for the
    /// subprocess executor, `"magma"` for the typed-native executor,
    /// `"recording"` for the test mock. Surfaced into CR status as
    /// `status.executor` so observers can answer "what's actually
    /// running here?" via a single `kubectl get` instead of grepping
    /// the operator's startup logs. Stable enough to use as a metric
    /// label.
    fn name(&self) -> &'static str;

    /// Short human-readable identifier for the state backend this
    /// executor reads/writes. `"pg/<db_name>"` for Postgres-backed
    /// state (the magma path's canonical case via the shared
    /// `StateBackend` trait), `"local"` for filesystem-backed,
    /// `None` for stateless executors (the test mock). Surfaced into
    /// `status.backend`.
    fn backend_descriptor(&self) -> Option<String>;
}

#[async_trait]
pub trait IacExecutor: ExecutorInfo {
    /// `tofu init` — initialize backend + provider plugins.
    async fn init(&self, work_dir: &Path, extra_args: &[&str]) -> Result<TofuResult>;

    /// `tofu plan` — compute the diff between desired and current state.
    /// `plan_file`, when Some, instructs tofu to write the binary plan
    /// to that path so a subsequent `apply` can consume it
    /// deterministically.
    async fn plan(
        &self,
        work_dir: &Path,
        plan_file: Option<&Path>,
        extra_args: &[&str],
    ) -> Result<TofuResult>;

    /// `tofu apply` — converge cloud state to plan. Pass `auto_approve`
    /// for non-interactive operation.
    async fn apply(
        &self,
        work_dir: &Path,
        plan_file: Option<&Path>,
        auto_approve: bool,
    ) -> Result<TofuResult>;

    /// `tofu destroy` — tear down all resources in the workspace.
    async fn destroy(&self, work_dir: &Path, auto_approve: bool) -> Result<TofuResult>;

    /// `tofu show -json <plan_file>` — emit the parsed plan as JSON.
    /// Critical input to drift-detail population + auto-import.
    async fn show_plan(&self, work_dir: &Path, plan_file: &Path) -> Result<TofuResult>;

    /// `tofu output -json` — emit workspace outputs as JSON.
    async fn output(&self, work_dir: &Path) -> Result<TofuResult>;

    async fn sensitive_outputs(
        &self,
        _work_dir: &Path,
        _names: &std::collections::BTreeSet<String>,
    ) -> Result<SensitiveOutputs> {
        Ok(SensitiveOutputs::default())
    }

    /// `tofu refresh` — read cloud state into local state without
    /// applying any changes.
    async fn refresh(&self, work_dir: &Path) -> Result<TofuResult>;

    /// `tofu import <address> <id>` — adopt an out-of-band cloud
    /// resource into state without recreating it. The auto-import
    /// path drives this for every create-action whose natural-id
    /// can be substituted from plan attributes.
    async fn import(&self, work_dir: &Path, address: &str, id: &str) -> Result<TofuResult>;

    /// Magma-native, **disk-free**, **tofu-format-free** plan readback
    /// for import discovery.
    ///
    /// Carries **no `&Path`** — the whole point is that the default
    /// (magma) surface names no filesystem path. The prepass calls this
    /// FIRST; only when it returns `Ok(None)` does the caller fall back
    /// to the legacy `show_plan(&Path)` + tofu-format string parse.
    ///
    /// Contract:
    ///   * `Ok(Some(changes))` — this executor produced the typed plan
    ///     in-process / from the DB (magma DB-backed, or the recording
    ///     mock). On the magma DB path this reaches **ZERO filesystem**.
    ///   * `Ok(None)` — this executor does not produce typed changes
    ///     here (tofu; or disk-fallback magma with no artifact store —
    ///     the interim unit-test path). The caller routes to the legacy
    ///     `show_plan` path. This is the object-safe default.
    ///   * `Err(..)` — a DB-backed magma executor with no persisted plan
    ///     row (the plan phase must persist it before discovery) is a
    ///     **LOUD typed error**, never a silent empty — the silent empty
    ///     is the exact ~17-day-wedge shape this method exists to kill.
    ///
    /// Per the org ★★ MAGMA-NATIVE EXECUTION directive: the default path
    /// reaches no filesystem, and tofu-format string parsing is off the
    /// magma path entirely. Object-safe (no generics / `Self` / `&Path`),
    /// so `Arc<dyn IacExecutor>` still compiles — see
    /// `iac_executor_is_object_safe`.
    async fn planned_changes(&self) -> Result<Option<Vec<PlannedChange>>> {
        Ok(None)
    }

    async fn state_addresses(&self, _work_dir: &Path) -> Result<Option<Vec<String>>> {
        Ok(None)
    }

    async fn proof_plan(
        &self,
        _work_dir: &Path,
        _imports: &[(String, String)],
    ) -> Result<Option<ProofPlan>> {
        Ok(None)
    }

    async fn adoption_probe(
        &self,
        _work_dir: &Path,
        _imports: &[(String, String)],
    ) -> Result<Option<AdoptionProbe>> {
        Ok(None)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProbedAdoption {
    pub address: String,
    pub imported: bool,
    pub action: crate::executor::cycle_artifact::PlanAction,
    pub differing: Vec<String>,
    pub attributes: Option<serde_json::Value>,
}

impl ProbedAdoption {
    pub fn is_clean(&self) -> bool {
        matches!(self.action, crate::executor::cycle_artifact::PlanAction::NoOp)
            && self.differing.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AdoptionProbe {
    pub entries: Vec<ProbedAdoption>,
}

impl AdoptionProbe {
    pub fn entry(&self, address: &str) -> Option<&ProbedAdoption> {
        self.entries.iter().find(|e| e.address == address)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProofPlan {
    pub artifact: CycleArtifact,
    pub imported: Vec<String>,
    pub not_imported: Vec<String>,
}

impl ProofPlan {
    pub fn has_changes(&self) -> bool {
        !self.imported.is_empty() || !self.artifact.drift_details(1).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Object-safety check — `Arc<dyn IacExecutor>` must compile.
    /// If this fails, someone added a method that broke object-safety
    /// (e.g., generic params, `Self` return type).
    #[test]
    fn iac_executor_is_object_safe() {
        fn _accepts_dyn(_e: std::sync::Arc<dyn IacExecutor>) {}
        // The real test is that this compiles. No runtime assertion
        // needed — Rust enforces the property.
    }
}
