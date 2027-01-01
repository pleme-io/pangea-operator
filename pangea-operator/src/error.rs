//! Error types for the Pangea Operator.

use shigoto_types::failure::FailureKind;
use thiserror::Error;

/// Main error type for the Pangea Operator.
#[derive(Error, Debug)]
pub enum Error {
    /// Kubernetes API error.
    #[error("Kubernetes API error: {0}")]
    Kube(#[from] kube::Error),

    /// Serialization/deserialization error.
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// YAML serialization error.
    #[error("YAML error: {0}")]
    Yaml(#[from] serde_yaml::Error),

    /// Database error.
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),

    /// IO error.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// Template compilation error.
    #[error("Template compilation failed: {0}")]
    Compilation(String),

    /// OpenTofu execution error.
    #[error("OpenTofu execution failed: {0}")]
    TofuExecution(String),

    /// Magma in-process execution error. Parallel to `TofuExecution`
    /// for the `MagmaExecutor` IacExecutor impl. Both executors ship side
    /// by side with symmetric error variants.
    #[error("Magma execution failed: {0}")]
    MagmaExecution(String),

    #[error("stopped in order: the operator is shutting down, what was made is saved")]
    Stopped,

    /// Packer execution error.
    #[error("Packer execution failed: {0}")]
    PackerExecution(String),

    /// Packer manifest parse error.
    #[error("Packer manifest parse error: {0}")]
    PackerManifest(String),

    /// AMI test failure.
    #[error("AMI test failed: {0}")]
    AmiTestFailed(String),

    /// Image pipeline error.
    #[error("Image pipeline error: {0}")]
    ImagePipeline(String),

    /// Health check failure.
    #[error("Health check failed: {0}")]
    HealthCheckFailed(String),

    /// Assertion failure.
    #[error("Assertion failed: {0}")]
    AssertionFailed(String),

    /// State backend error.
    #[error("State backend error: {0}")]
    StateBackend(String),

    /// Tofu was selected as the executor but `PANGEA_FORBID_TOFU` is
    /// set. Per the org ★★ MAGMA-NATIVE directive tofu must only run
    /// by explicit config, never a silent fallback — so a forbidden
    /// tofu selection fails loud with the offending template named
    /// rather than quietly shelling out to tofu.
    #[error(
        "executor=tofu selected for template '{template}' but tofu is forbidden \
         ({reason}); refusing to run tofu — set spec.executor=magma (or set \
         PANGEA_FORBID_TOFU=false to allow tofu)"
    )]
    TofuForbidden { template: String, reason: String },

    /// Configuration error.
    #[error("Configuration error: {0}")]
    Config(String),

    /// The BUILD and the RUNTIME configuration disagree about a capability —
    /// e.g. `PANGEA_COMPILER_BACKEND=embedded` against a binary compiled
    /// without `embedded_ruby`.
    ///
    /// A distinct variant rather than a `Config(String)`, because this is not
    /// a malformed value: every half is individually valid and only the PAIR
    /// is wrong. Keeping it typed means a caller can match on it (and the
    /// `IncompatibleBuild` payload names both halves) instead of matching on
    /// the shape of a formatted string.
    #[error(transparent)]
    IncompatibleBuild(#[from] crate::capabilities::IncompatibleBuild),

    #[error(transparent)]
    GitHubAppToken(#[from] crate::github_app::TokenError),

    #[cfg(feature = "executor_magma")]
    #[error(transparent)]
    ProviderStalled(#[from] magma_apply::guard::Stalled),

    /// `ComplianceSchedule.spec.schedule` failed to parse as a cron
    /// expression, or the parsed expression has no future occurrences.
    /// Surfaces as `status.phase = Error` with this message rather than
    /// silently falling back to a fixed poll interval, so a typo in the
    /// cron string is visible on the CR instead of the schedule quietly
    /// never firing.
    #[error("invalid cron schedule '{schedule}': {reason}")]
    InvalidCronSchedule { schedule: String, reason: String },

    /// Secret not found.
    #[error("Secret not found: {namespace}/{name}")]
    SecretNotFound { namespace: String, name: String },

    /// Invalid template source.
    #[error("Invalid template source: {0}")]
    InvalidSource(String),

    /// Reconciliation timeout.
    #[error("Reconciliation timeout after {0} seconds")]
    Timeout(u64),

    /// Lock acquisition failed.
    #[error("Failed to acquire state lock: {0}")]
    LockFailed(String),

    /// PangeaNamespace not found.
    #[error("PangeaNamespace not found: {0}")]
    NamespaceNotFound(String),

    /// GraphQL error.
    #[cfg(feature = "graphql")]
    #[error("GraphQL error: {0}")]
    GraphQL(String),

    /// gRPC error.
    #[cfg(feature = "grpc")]
    #[error("gRPC error: {0}")]
    Grpc(String),

    /// Generic error with context.
    #[error("{context}: {source}")]
    WithContext {
        context: String,
        #[source]
        source: Box<Error>,
    },
}

impl Error {
    /// Add context to an error.
    pub fn context(self, context: impl Into<String>) -> Self {
        Error::WithContext {
            context: context.into(),
            source: Box::new(self),
        }
    }

    /// Classify this error into the fleet-canonical `FailureKind`
    /// (`shigoto_types::failure`). `Transient` failures are worth
    /// retrying; `Declarative` failures (a genuinely wrong source /
    /// config) are not. This is the TYPED classification surface;
    /// `is_retryable` is its boolean projection. pangea-operator joins the
    /// fleet `FailureKind` vocabulary so downstream consumers (drift,
    /// attestation, controller backoff) pattern-match the typed kind
    /// instead of a bare bool.
    ///
    /// Compilation errors classify `Transient`: the most common failure
    /// mode is the compiler sidecar not being ready yet at operator
    /// startup (race between operator init and compiler Bundler.setup,
    /// ~5s). Real source errors retry too, but the controller's
    /// failure_count keeps accumulating so the template eventually moves
    /// to Failed if the user's source is genuinely broken.
    ///
    /// `WithContext` recurses into the inner error so `.context(...)`
    /// preserves the classification — the wrapper adds information, not a
    /// new class. Without this, wrapping a `Transient` error with
    /// operator context (a common pattern at every reconcile boundary)
    /// silently flipped it to `Declarative` and the controller backed
    /// off ~5x longer than intended.
    pub fn failure_kind(&self) -> FailureKind {
        match self {
            Error::Kube(_)
            | Error::Database(_)
            | Error::Timeout(_)
            | Error::LockFailed(_)
            | Error::Stopped
            | Error::Io(_)
            | Error::PackerExecution(_)
            | Error::AmiTestFailed(_)
            | Error::Compilation(_) => FailureKind::Transient,
            Error::WithContext { source, .. } => source.failure_kind(),
            Error::GitHubAppToken(e) if e.is_transient() => FailureKind::Transient,
            #[cfg(feature = "executor_magma")]
            Error::ProviderStalled(_) => FailureKind::Transient,
            _ => FailureKind::Declarative,
        }
    }

    /// Check if this error is retryable — the boolean projection of
    /// [`failure_kind`](Self::failure_kind) (`Transient` ⇒ retry,
    /// `Declarative` ⇒ give up).
    pub fn is_retryable(&self) -> bool {
        self.failure_kind().is_transient()
    }
}

impl Error {
    /// A Secret that could not be read. Only the API server's own 404 says
    /// that it is missing; a timeout says nothing about it and is retried.
    pub fn secret_read(
        error: kube::Error,
        namespace: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        match error {
            kube::Error::Api(answer) if answer.code == 404 => Error::SecretNotFound {
                namespace: namespace.into(),
                name: name.into(),
            },
            other => Error::Kube(other),
        }
    }

    pub fn reason(&self) -> &'static str {
        match self {
            Error::Kube(kube::Error::Api(ae)) => match ae.code {
                404 => "kube_not_found",
                409 => "kube_conflict",
                422 => "kube_invalid",
                429 => "kube_throttled",
                401 | 403 => "kube_forbidden",
                500..=599 => "kube_server",
                _ => "kube_api",
            },
            Error::Kube(_) => "kube",
            Error::Serialization(_) => "serialization",
            Error::Yaml(_) => "yaml",
            Error::Database(_) => "database",
            Error::Io(_) => "io",
            Error::Compilation(_) => "compilation",
            Error::TofuExecution(_) => "tofu_execution",
            Error::MagmaExecution(_) => "magma_execution",
            Error::Stopped => "stopped",
            Error::PackerExecution(_) => "packer_execution",
            Error::PackerManifest(_) => "packer_manifest",
            Error::AmiTestFailed(_) => "ami_test_failed",
            Error::ImagePipeline(_) => "image_pipeline",
            Error::HealthCheckFailed(_) => "health_check_failed",
            Error::AssertionFailed(_) => "assertion_failed",
            Error::StateBackend(_) => "state_backend",
            Error::TofuForbidden { .. } => "tofu_forbidden",
            Error::Config(_) => "config",
            Error::IncompatibleBuild(_) => "incompatible_build",
            Error::GitHubAppToken(_) => "github_app_token",
            #[cfg(feature = "executor_magma")]
            Error::ProviderStalled(_) => "provider_stalled",
            Error::InvalidCronSchedule { .. } => "invalid_cron_schedule",
            Error::SecretNotFound { .. } => "secret_not_found",
            Error::InvalidSource(_) => "invalid_source",
            Error::Timeout(_) => "timeout",
            Error::LockFailed(_) => "lock_failed",
            Error::NamespaceNotFound(_) => "namespace_not_found",
            #[cfg(feature = "graphql")]
            Error::GraphQL(_) => "graphql",
            #[cfg(feature = "grpc")]
            Error::Grpc(_) => "grpc",
            Error::WithContext { source, .. } => source.reason(),
        }
    }
}

impl crate::controller::error_policy::ErrorReason for Error {
    fn reason(&self) -> &'static str {
        Error::reason(self)
    }
}

/// Result type alias for Pangea operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Extension trait for adding context to results.
pub trait ResultExt<T> {
    /// Add context to an error result.
    fn context(self, context: impl Into<String>) -> Result<T>;
}

impl<T> ResultExt<T> for Result<T> {
    fn context(self, context: impl Into<String>) -> Result<T> {
        self.map_err(|e| e.context(context))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_error(code: u16) -> Error {
        Error::Kube(kube::Error::Api(kube::core::ErrorResponse {
            status: "Failure".into(),
            message: "m".into(),
            reason: "r".into(),
            code,
        }))
    }

    #[test]
    fn reason_names_the_variant() {
        assert_eq!(Error::Compilation("x".into()).reason(), "compilation");
        assert_eq!(
            Error::MagmaExecution("x".into()).reason(),
            "magma_execution"
        );
        assert_eq!(Error::Timeout(1).reason(), "timeout");
        assert_eq!(Error::Config("x".into()).reason(), "config");
    }

    #[test]
    fn reason_classifies_kube_api_errors_by_status_code() {
        assert_eq!(api_error(404).reason(), "kube_not_found");
        assert_eq!(api_error(409).reason(), "kube_conflict");
        assert_eq!(api_error(422).reason(), "kube_invalid");
        assert_eq!(api_error(429).reason(), "kube_throttled");
        assert_eq!(api_error(403).reason(), "kube_forbidden");
        assert_eq!(api_error(503).reason(), "kube_server");
        assert_eq!(api_error(418).reason(), "kube_api");
    }

    #[test]
    fn reason_sees_through_context() {
        let e = Error::LockFailed("held".into())
            .context("plan")
            .context("reconcile");
        assert_eq!(e.reason(), "lock_failed");
    }

    #[test]
    fn test_error_display_string_variants() {
        let e = Error::Compilation("syntax error".into());
        assert_eq!(
            format!("{}", e),
            "Template compilation failed: syntax error"
        );

        let e = Error::TofuExecution("plan failed".into());
        assert_eq!(format!("{}", e), "OpenTofu execution failed: plan failed");

        let e = Error::Config("bad config".into());
        assert_eq!(format!("{}", e), "Configuration error: bad config");

        let e = Error::StateBackend("connection refused".into());
        assert_eq!(format!("{}", e), "State backend error: connection refused");
    }

    #[test]
    fn test_error_display_secret_not_found() {
        let e = Error::SecretNotFound {
            namespace: "default".into(),
            name: "db-creds".into(),
        };
        assert_eq!(format!("{}", e), "Secret not found: default/db-creds");
    }

    #[test]
    fn test_error_display_timeout() {
        let e = Error::Timeout(300);
        assert_eq!(format!("{}", e), "Reconciliation timeout after 300 seconds");
    }

    #[test]
    fn test_error_context_wraps() {
        let inner = Error::Compilation("parse error".into());
        let wrapped = inner.context("while processing template");
        match &wrapped {
            Error::WithContext { context, source } => {
                assert_eq!(context, "while processing template");
                assert!(matches!(source.as_ref(), Error::Compilation(_)));
            }
            _ => panic!("Expected WithContext variant"),
        }
        assert!(format!("{}", wrapped).contains("while processing template"));
    }

    #[test]
    fn test_error_context_nested() {
        let inner = Error::Config("missing field".into());
        let wrapped1 = inner.context("loading namespace");
        let wrapped2 = wrapped1.context("during reconciliation");
        assert!(format!("{}", wrapped2).contains("during reconciliation"));
    }

    #[test]
    fn failure_kind_maps_to_the_typed_fleet_vocabulary() {
        use shigoto_types::failure::FailureKind;
        // Transient (retryable) class.
        assert_eq!(Error::Timeout(60).failure_kind(), FailureKind::Transient);
        assert_eq!(
            Error::Compilation("sidecar".into()).failure_kind(),
            FailureKind::Transient
        );
        // Declarative (give-up) class — a genuinely wrong source/config.
        assert_eq!(
            Error::InvalidSource("bad".into()).failure_kind(),
            FailureKind::Declarative
        );
        assert_eq!(
            Error::Config("bad".into()).failure_kind(),
            FailureKind::Declarative
        );
        // WithContext recurses, preserving the class of the inner error.
        assert_eq!(
            Error::Timeout(1).context("at reconcile").failure_kind(),
            FailureKind::Transient
        );
        // is_retryable is exactly the Transient projection.
        assert_eq!(
            Error::Timeout(1).is_retryable(),
            Error::Timeout(1).failure_kind() == FailureKind::Transient
        );
    }

    #[test]
    fn test_is_retryable_true_variants() {
        assert!(Error::Timeout(60).is_retryable());
        assert!(Error::LockFailed("locked".into()).is_retryable());
        assert!(Error::PackerExecution("timeout".into()).is_retryable());
        assert!(Error::AmiTestFailed("connection error".into()).is_retryable());
        assert!(Error::Io(std::io::Error::new(std::io::ErrorKind::Other, "io")).is_retryable());
        // Compilation errors are retryable to absorb the compiler-sidecar
        // startup race; persistent source errors get caught via failure_count.
        assert!(Error::Compilation("compiler unreachable".into()).is_retryable());
    }

    #[test]
    fn a_secret_is_missing_only_when_the_api_server_says_so() {
        let answer = |code| {
            kube::Error::Api(kube::core::ErrorResponse {
                status: "Failure".into(),
                message: String::new(),
                reason: String::new(),
                code,
            })
        };
        let read = |error| Error::secret_read(error, "ns", "s");
        assert!(matches!(read(answer(404)), Error::SecretNotFound { .. }));
        for code in [429, 500, 503] {
            assert!(read(answer(code)).is_retryable(), "{code}");
        }
        let timed_out = std::io::Error::from(std::io::ErrorKind::TimedOut);
        let timed_out = read(kube::Error::Service(Box::new(timed_out)));
        assert!(timed_out.is_retryable(), "{timed_out}");
        assert!(!matches!(timed_out, Error::SecretNotFound { .. }));
    }

    #[test]
    fn test_is_retryable_false_variants() {
        assert!(!Error::Config("invalid".into()).is_retryable());
        assert!(!Error::InvalidSource("missing".into()).is_retryable());
        assert!(!Error::StateBackend("bad".into()).is_retryable());
        assert!(!Error::PackerManifest("missing".into()).is_retryable());
        assert!(!Error::SecretNotFound {
            namespace: "ns".into(),
            name: "s".into(),
        }
        .is_retryable());
        assert!(!Error::NamespaceNotFound("ns".into()).is_retryable());
        assert!(!Error::HealthCheckFailed("fail".into()).is_retryable());
        assert!(!Error::AssertionFailed("fail".into()).is_retryable());
        assert!(!Error::ImagePipeline("fail".into()).is_retryable());
        // A forbidden-tofu gate is declarative: retrying won't change
        // the config decision. It must surface, not loop.
        assert!(!Error::TofuForbidden {
            template: "t".into(),
            reason: "PANGEA_FORBID_TOFU=true".into(),
        }
        .is_retryable());
    }

    #[test]
    fn test_result_ext_context_on_err() {
        let result: Result<i32> = Err(Error::Config("bad".into()));
        let with_ctx = result.context("loading config");
        assert!(with_ctx.is_err());
        let err = with_ctx.unwrap_err();
        assert!(matches!(err, Error::WithContext { .. }));
    }

    #[test]
    fn test_result_ext_context_on_ok() {
        let result: Result<i32> = Ok(42);
        let with_ctx = result.context("loading config");
        assert_eq!(with_ctx.unwrap(), 42);
    }

    #[test]
    fn test_error_from_serde_json() {
        let result: std::result::Result<serde_json::Value, _> = serde_json::from_str("{invalid}");
        let err: Error = result.unwrap_err().into();
        assert!(matches!(err, Error::Serialization(_)));
        assert!(format!("{}", err).contains("Serialization error"));
    }

    #[test]
    fn test_error_from_io() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let err: Error = io_err.into();
        assert!(matches!(err, Error::Io(_)));
        assert!(format!("{}", err).contains("IO error"));
    }

    #[test]
    fn test_with_context_display() {
        let inner = Error::Timeout(30);
        let wrapped = inner.context("applying step vpc");
        let display = format!("{}", wrapped);
        assert_eq!(
            display,
            "applying step vpc: Reconciliation timeout after 30 seconds"
        );
    }

    // ── T4: retryability classification audit ──

    #[test]
    fn with_context_preserves_retryability_of_inner_error() {
        // Reproducer for the pre-T4 bug: wrapping a retryable error
        // with `.context(...)` flipped it to non-retryable because
        // is_retryable() didn't recurse into WithContext::source.
        // Real-world consequence: the operator backed off the
        // tiered_backoff non-retryable path (300s) instead of
        // retryable (60s) for any error that passed through a
        // `.context(...)` wrapper — every reconcile error message
        // used `.context()` to add operator-level context, so this
        // affected basically every retryable error in practice.
        let retryable = Error::Timeout(60);
        assert!(retryable.is_retryable(), "Timeout is retryable");
        let wrapped = retryable.context("during apply phase");
        assert!(
            wrapped.is_retryable(),
            "WithContext must preserve inner retryability"
        );
    }

    #[test]
    fn with_context_preserves_non_retryability_of_inner_error() {
        // Symmetry: non-retryable stays non-retryable through
        // wrapping. Otherwise WithContext would hide config errors
        // behind a retry storm.
        let perm = Error::Config("bad config".into());
        assert!(!perm.is_retryable());
        let wrapped = perm.context("loading config");
        assert!(!wrapped.is_retryable());
    }

    #[test]
    fn nested_with_context_recurses_through_layers() {
        // Multi-level wrapping must still find the original
        // retryable underneath — common in fleet code where each
        // boundary adds its own context.
        let inner = Error::LockFailed("state lock".into());
        let one = inner.context("during plan");
        let two = one.context("reconciling template foo");
        let three = two.context("worker tick");
        assert!(three.is_retryable());
    }
}
