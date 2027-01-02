//! OpenTofu executor for infrastructure operations.
//!
//! Manages the execution of OpenTofu commands (init, plan, apply, destroy)
//! in isolated workspaces with proper credential and state handling.

pub mod apply_width;
pub mod backend_select;
pub mod destroy_posture;
pub mod iac_executor;
pub mod input_variables;
// Typed, executor-agnostic, disk-free import-discovery border. Not
// feature-gated — the `IacExecutor::planned_changes` method + the tofu
// path reference it regardless of `executor_magma`. See module docs.
pub mod pacer_lane;
pub mod packer;
mod plan;
pub mod plan_change;
pub mod policy;
pub mod provider_guard;
pub mod recording;
pub mod sensitive_outputs;
pub mod stopping;
mod tofu;
pub mod variable_resolver;
mod workspace;
// Magma-backed alternative IacExecutor (feature-gated). Both
// `TofuExecutor` and
// `MagmaExecutor` ship side-by-side; the controller selects at
// startup or per-CR.
#[cfg(feature = "executor_magma")]
pub mod creates;
#[cfg(feature = "executor_magma")]
pub mod magma;
#[cfg(feature = "executor_magma")]
pub mod part_finder;
// Bundle reader — NOT feature-gated. The CR-status fields it produces
// (`ActionDistribution`, `BundleRef`) are always part of the schema so
// YAML consumers / dashboards don't have a feature-conditional shape;
// in non-magma builds the reader simply returns None on every call
// (no magma-bundle.json on disk). See memory/project_operator_
// observability_backlog.md for why this lives here.
pub mod magma_bundle;
// Unified cycle artifact — the typed "what just happened" shape both
// executors populate. Slice 2 of the observability program. Not
// feature-gated; the type system stays uniform whether or not magma
// is linked in. See module docs for the per-backend capability map.
pub mod cycle_artifact;
// WorkspaceRunner — the typed, executor-agnostic abstraction the
// controller's phase handlers speak. Layered ON TOP of IacExecutor
// (not a replacement). See module docs for the migration story.
pub mod workspace_runner;

pub use backend_select::ExecutorBackend;
pub use iac_executor::{AdoptionProbe, IacExecutor, ProbedAdoption, ProofPlan};
pub use packer::{
    parse_packer_manifest, parse_packer_manifest_region, PackerCommand, PackerExecutor,
    PackerResult,
};
pub use plan::{ChangeType, Plan, PlanSummary, ResourceChange, NO_CHANGES};
pub use plan_change::{PlanAction, PlannedChange, ResourceKindClass};
pub use policy::{
    evaluate as evaluate_policy, evaluate_destroy_posture, evaluate_posture,
    is_configured as policy_is_configured, DestroyAttribution, DestroyPosture, PolicyOutcome,
};
pub use recording::{RecordedCall, RecordingExecutor};
pub use tofu::{FailedChangeRecord, ImportEvidence, TofuCommand, TofuExecutor, TofuResult};
pub use workspace::{Workspace, WorkspaceManager};

#[cfg(feature = "executor_magma")]
pub use magma::{MagmaExecutor, MagmaExecutorConfig, StateBackendAsync};

use std::path::PathBuf;

/// Configuration for the executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutorConfig {
    /// Path to the OpenTofu binary.
    pub tofu_binary: PathBuf,

    /// Path to the Packer binary.
    pub packer_binary: PathBuf,

    /// Base directory for workspaces.
    pub workspace_base: PathBuf,

    /// Command execution timeout in seconds.
    pub timeout_secs: u64,

    /// Packer command execution timeout in seconds.
    pub packer_timeout_secs: u64,

    /// Path to Ruby binary for compilation.
    pub ruby_binary: Option<PathBuf>,

    /// Whether to enable verbose output.
    pub verbose: bool,
}

impl Default for ExecutorConfig {
    fn default() -> Self {
        Self {
            tofu_binary: PathBuf::from("tofu"),
            packer_binary: PathBuf::from("packer"),
            workspace_base: PathBuf::from("/tmp/pangea-workspaces"),
            timeout_secs: 600,         // 10 minutes
            packer_timeout_secs: 2700, // 45 minutes
            ruby_binary: None,
            verbose: false,
        }
    }
}

impl ExecutorConfig {
    /// Create from environment variables.
    pub fn from_env() -> Self {
        let tofu_binary = std::env::var("TOFU_BINARY")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("tofu"));

        let packer_binary = std::env::var("PACKER_BINARY")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("packer"));

        let workspace_base = std::env::var("PANGEA_WORKSPACE_BASE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/tmp/pangea-workspaces"));

        let timeout_secs = std::env::var("PANGEA_TIMEOUT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(600);

        let packer_timeout_secs = std::env::var("PACKER_TIMEOUT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(2700);

        let ruby_binary = std::env::var("RUBY_BINARY").map(PathBuf::from).ok();

        let verbose = std::env::var("PANGEA_VERBOSE")
            .map(|s| s == "1" || s.to_lowercase() == "true")
            .unwrap_or(false);

        Self {
            tofu_binary,
            packer_binary,
            workspace_base,
            timeout_secs,
            packer_timeout_secs,
            ruby_binary,
            verbose,
        }
    }

    /// Build from the typed [`crate::config::OperatorConfig`] executor
    /// section. Byte-identical to [`Self::from_env`] for any given
    /// environment (pinned by `config::tests::boot_parity_executor_config_*`);
    /// this is the migrated startup path, `from_env` stays for back-compat +
    /// tests.
    #[must_use]
    pub fn from_operator_config(cfg: &crate::config::OperatorConfig) -> Self {
        let e = &cfg.executor;
        Self {
            tofu_binary: PathBuf::from(&e.tofu_binary),
            packer_binary: PathBuf::from(&e.packer_binary),
            workspace_base: PathBuf::from(&e.workspace_base),
            timeout_secs: e.timeout_secs,
            packer_timeout_secs: e.packer_timeout_secs,
            ruby_binary: e.ruby_binary.as_ref().map(PathBuf::from),
            verbose: e.verbose,
        }
    }
}
