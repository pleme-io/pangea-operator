//! Typed Rust mirror of the pangea-operator Helm chart's values surface.
//!
//! Mirrors `helmworks/charts/pangea-operator/values.yaml` so the chart's
//! `values.schema.json` can be generated mechanically from `schemars`
//! rather than hand-authored. Run:
//!
//! ```text
//! cargo run --bin pangea-operator -- --generate-values-schema
//! ```
//!
//! to emit the schema; pipe into `helmworks/charts/pangea-operator/values.schema.json`.
//!
//! Scope: the structurally-typed slice of values where consumer typos
//! cause silent runtime failures. Fields that are pass-through to
//! upstream charts (image, resources, podSecurityContext, …) are
//! captured as `serde_json::Value` because their shapes are owned
//! by upstream charts (Bitnami / pleme-lib) and tracking those would
//! couple our schema to upstream churn.
//!
//! The hand-authored schema in helmworks adds a JSON Schema `allOf`
//! conditional that schemars can't express directly:
//!
//! ```text
//! when useEmbeddedRuby=true → require gemAuth.tokenSecret.name (non-empty)
//! ```
//!
//! The generator threads that conditional onto the schemars output as
//! a post-process step (see `generate_values_schema_json`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Top-level pangea-operator chart values.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct ChartValues {
    /// tracing-subscriber EnvFilter directive, threaded into RUST_LOG by
    /// the deployment template (Q4 / chart 0.8.5).
    #[serde(default = "default_log_level")]
    pub log_level: String,

    /// When true, operator runs the magnus+CRuby compiler in-process
    /// (no sidecar). Requires `gem_auth.token_secret.name` to be set
    /// to a non-empty Secret name.
    #[serde(default)]
    pub use_embedded_ruby: bool,

    /// Authentication for fetching operator-runtime gems
    /// (only consulted when use_embedded_ruby=true).
    #[serde(default)]
    pub gem_auth: GemAuth,

    #[serde(default)]
    #[schemars(
        description = "Compiler backend: lava (default when unset and useEmbeddedRuby is false), embedded, process or http. Empty derives it from useEmbeddedRuby/rubyIsolation."
    )]
    pub compiler_backend: CompilerBackendChoice,

    #[serde(default)]
    #[schemars(
        description = "Ruby templates compiled by the lava backend's contained interpreter (PANGEA_LAVA_RUBY). On by default; enabled: false refuses them with a typed error."
    )]
    pub lava_ruby: LavaRubyValues,

    #[serde(default)]
    #[schemars(
        description = "Leaf work queue and its JetStream stream (pangea-operator docs/LEAVES.md §17). queue: in_process renders no worker, no HPA and no stream."
    )]
    pub leaf: LeafValues,

    #[serde(default)]
    #[schemars(
        description = "Leaf workers and their autoscaling, the operator's own workers.* settings one to one (LEAVES.md §17). Rendered only with leaf.queue: jetstream and leaf.nats.url."
    )]
    pub workers: LeafWorkers,

    #[serde(default)]
    #[schemars(
        description = "The legacy KEDA tofu worker pools (one Deployment, ScaledObject and PangeaWorkClass per class). Off by default: tofu is configured-off legacy."
    )]
    pub tofu_workers: TofuWorkers,

    /// OperatorPolicy/default singleton CR config.
    #[serde(default)]
    pub operator_policy: OperatorPolicyValues,

    /// Observability toggles (chart-side; the operator's own metrics
    /// are always emitted).
    #[serde(default)]
    pub monitoring: ToggleSection,

    /// PrometheusRule CR rendering toggle.
    #[serde(default)]
    pub prometheus_rules: ToggleSection,

    #[serde(default)]
    #[schemars(
        description = "A CNPG Cluster for pangea_state, or an external Postgres, wired into the operator's PG* env. Off by default."
    )]
    pub state_database: StateDatabaseValues,

    #[serde(default)]
    #[schemars(
        description = "AWS identity of the operator pod. webIdentity.roleArn annotates the ServiceAccount for IRSA; a template selects it with providerCredentials.aws.webIdentity."
    )]
    pub aws: AwsValues,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "ServiceAccount tokens for sign-ins without a stored key, such as providerCredentials.azurerm.tokenFile or the credential_source.file of a Google external_account file. Each is at /var/run/secrets/identity/<name>/token of the operator pod."
    )]
    pub identity_tokens: Vec<IdentityTokenValues>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "Namespaces whose InfrastructureTemplates the operator lists and watches, rendered as PANGEA_WATCH_NAMESPACES. Empty watches every namespace."
    )]
    pub watch_namespaces: Vec<String>,

    #[serde(default)]
    #[schemars(
        description = "The operator config file. Its typed sections scope, sources and dialects are checked here; every other section passes through."
    )]
    pub config: ConfigValues,

    #[serde(default)]
    #[schemars(
        description = "Operator RBAC. create renders it; rules is the ClusterRole when every namespace is watched; scopeToWatchNamespaces renders, when watchNamespaces is set, a Role per watched namespace and one in the release namespace from the operator's declared needs (rbac/access.yaml), keeping a ClusterRole only for cluster-scoped kinds."
    )]
    pub rbac: RbacValues,

    /// Pass-through: every other top-level field. Untyped here because
    /// most of the deeper surface (image, resources, sidecars,
    /// podSecurityContext, etc.) is shared with upstream charts and
    /// shouldn't drift independently.
    #[serde(flatten, default)]
    pub other: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RbacValues {
    #[serde(default = "default_true")]
    pub create: bool,
    #[serde(default = "default_true")]
    pub scope_to_watch_namespaces: bool,
    #[serde(default)]
    pub rules: Vec<serde_json::Value>,
    #[serde(flatten, default)]
    pub other: BTreeMap<String, serde_json::Value>,
}

impl Default for RbacValues {
    fn default() -> Self {
        Self {
            create: true,
            scope_to_watch_namespaces: true,
            rules: Vec::new(),
            other: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ConfigValues {
    #[serde(default)]
    pub file: ConfigFileValues,
    #[serde(flatten, default)]
    pub other: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ConfigFileValues {
    #[serde(default)]
    pub data: ConfigDataValues,
    #[serde(flatten, default)]
    pub other: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ConfigDataValues {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Template scope: watch_namespaces, enforce_watch_namespaces, default_resource_policy (the operator floor every PangeaNamespace and template can only narrow) and enforce_resource_policy."
    )]
    pub scope: Option<crate::scope::ScopeConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Template sources: per kind enabled, max_bytes, timeout_secs, allowed (glob allowlist of hosts, registries or buckets) and digest_required; enforce turns every source refusal off."
    )]
    pub sources: Option<crate::source::SourcesConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Template dialects: auto, ruby, lava, json and hcl each on or off, json_strip_comment_keys, hcl_modules (flatten nested module calls at compile time), enforce, and go.backend_url (the Go compiler; unset keeps the go dialect off)."
    )]
    pub dialects: Option<crate::source::DialectsConfig>,
    #[serde(flatten, default)]
    pub other: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StateDatabaseValues {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    #[schemars(
        regex(pattern = r"^([a-z0-9]([a-z0-9-]{0,48}[a-z0-9])?)?$"),
        description = "CNPG Cluster name. Empty uses <fullname>-state."
    )]
    pub cluster_name: String,
    #[serde(default)]
    #[schemars(
        description = "More than one instance needs ha: true; ha: true needs at least two."
    )]
    pub ha: bool,
    #[serde(default = "default_state_instances")]
    pub instances: std::num::NonZeroU32,
    #[serde(default = "default_state_image")]
    pub image_name: String,
    #[serde(default = "default_state_database")]
    pub database: String,
    #[serde(default = "default_state_owner")]
    pub owner: String,
    #[serde(default = "default_true")]
    #[schemars(
        description = "helm.sh/resource-policy: keep on the Cluster, so an uninstall leaves the state and its volumes."
    )]
    pub keep_on_uninstall: bool,
    #[serde(default)]
    pub storage: StateDatabaseStorage,
    #[serde(default = "default_state_resources")]
    pub resources: serde_json::Value,
    #[serde(default)]
    pub postgresql: StateDatabasePostgresql,
    #[serde(default)]
    pub external: ExternalStateDatabase,
}

impl Default for StateDatabaseValues {
    fn default() -> Self {
        Self {
            enabled: false,
            cluster_name: String::new(),
            ha: false,
            instances: default_state_instances(),
            image_name: default_state_image(),
            database: default_state_database(),
            owner: default_state_owner(),
            keep_on_uninstall: true,
            storage: StateDatabaseStorage::default(),
            resources: default_state_resources(),
            postgresql: StateDatabasePostgresql::default(),
            external: ExternalStateDatabase::default(),
        }
    }
}

fn default_state_instances() -> std::num::NonZeroU32 {
    std::num::NonZeroU32::MIN
}

fn default_state_image() -> String {
    "ghcr.io/cloudnative-pg/postgresql:16.6".to_string()
}

fn default_state_database() -> String {
    "pangea_state".to_string()
}

fn default_state_owner() -> String {
    "pangea".to_string()
}

fn default_state_resources() -> serde_json::Value {
    serde_json::json!({
        "requests": { "cpu": "50m", "memory": "128Mi" },
        "limits": { "memory": "256Mi" }
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StateDatabaseStorage {
    #[serde(default = "default_state_storage_size")]
    #[schemars(regex(pattern = r"^[1-9][0-9]*(Mi|Gi|Ti)$"))]
    pub size: String,
    #[serde(default)]
    #[schemars(description = "Empty uses the cluster's default StorageClass.")]
    pub storage_class: String,
}

impl Default for StateDatabaseStorage {
    fn default() -> Self {
        Self {
            size: default_state_storage_size(),
            storage_class: String::new(),
        }
    }
}

fn default_state_storage_size() -> String {
    "1Gi".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StateDatabasePostgresql {
    #[serde(default = "default_shared_buffers")]
    #[schemars(regex(pattern = r"^[1-9][0-9]*(kB|MB|GB)$"))]
    pub shared_buffers: String,
    #[serde(default = "default_max_connections")]
    #[schemars(range(min = 5))]
    pub max_connections: u32,
}

impl Default for StateDatabasePostgresql {
    fn default() -> Self {
        Self {
            shared_buffers: default_shared_buffers(),
            max_connections: default_max_connections(),
        }
    }
}

fn default_shared_buffers() -> String {
    "32MB".to_string()
}

fn default_max_connections() -> u32 {
    40
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalStateDatabase {
    #[serde(default)]
    #[schemars(
        description = "Set to use this Postgres instead of rendering a CNPG Cluster; secretRef.name is then required."
    )]
    pub host: String,
    #[serde(default = "default_pg_port")]
    #[schemars(range(min = 1, max = 65535))]
    pub port: u32,
    #[serde(default = "default_state_database")]
    pub database: String,
    #[serde(default)]
    pub secret_ref: StateDatabaseSecretRef,
}

impl Default for ExternalStateDatabase {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: default_pg_port(),
            database: default_state_database(),
            secret_ref: StateDatabaseSecretRef::default(),
        }
    }
}

fn default_pg_port() -> u32 {
    5432
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StateDatabaseSecretRef {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_user_key")]
    pub user_key: String,
    #[serde(default = "default_password_key")]
    pub password_key: String,
}

impl Default for StateDatabaseSecretRef {
    fn default() -> Self {
        Self {
            name: String::new(),
            user_key: default_user_key(),
            password_key: default_password_key(),
        }
    }
}

fn default_user_key() -> String {
    "username".to_string()
}

fn default_password_key() -> String {
    "password".to_string()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AwsValues {
    #[serde(default)]
    pub web_identity: AwsWebIdentityValues,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IdentityTokenValues {
    #[schemars(regex(pattern = r"^[a-z0-9]([a-z0-9-]{0,40}[a-z0-9])?$"))]
    pub name: String,
    #[schemars(
        length(min = 1),
        description = "Whom the token is for: api://AzureADTokenExchange for Azure, the workload identity provider for Google."
    )]
    pub audience: String,
    #[serde(default = "default_identity_token_expiration")]
    #[schemars(range(min = 600))]
    pub expiration_seconds: u32,
}

fn default_identity_token_expiration() -> u32 {
    3600
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AwsWebIdentityValues {
    #[serde(default)]
    #[schemars(
        regex(pattern = r"^(arn:aws[a-z-]*:iam::[0-9]{12}:role/.+)?$"),
        description = "IAM role the pod assumes; rendered as the ServiceAccount's eks.amazonaws.com/role-arn annotation."
    )]
    pub role_arn: String,
    #[serde(default)]
    pub projected_token: ProjectedTokenValues,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectedTokenValues {
    #[serde(default)]
    #[schemars(
        description = "Project the ServiceAccount token and set AWS_ROLE_ARN and AWS_WEB_IDENTITY_TOKEN_FILE in the chart, for clusters with no EKS pod identity webhook. Needs roleArn."
    )]
    pub enabled: bool,
    #[serde(default = "default_sts_audience")]
    pub audience: String,
    #[serde(default = "default_token_expiration")]
    #[schemars(range(min = 600))]
    pub expiration_seconds: u32,
    #[serde(default = "default_token_mount_path")]
    pub mount_path: String,
}

impl Default for ProjectedTokenValues {
    fn default() -> Self {
        Self {
            enabled: false,
            audience: default_sts_audience(),
            expiration_seconds: default_token_expiration(),
            mount_path: default_token_mount_path(),
        }
    }
}

fn default_sts_audience() -> String {
    "sts.amazonaws.com".to_string()
}

fn default_token_expiration() -> u32 {
    86400
}

fn default_token_mount_path() -> String {
    "/var/run/secrets/eks.amazonaws.com/serviceaccount".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LavaRubyValues {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    #[schemars(
        description = "PANGEA_LAVA_RUBY_LOAD_PATH: colon-separated gem lib dirs. Empty uses every <gem>/lib under /usr/share/lava/ruby, the closure the operator image bakes in."
    )]
    pub load_path: String,
}

impl Default for LavaRubyValues {
    fn default() -> Self {
        Self {
            enabled: true,
            load_path: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LeafValues {
    #[serde(default)]
    pub queue: LeafQueue,
    #[serde(default)]
    pub nats: LeafNats,
    #[serde(default)]
    #[schemars(
        description = "One durable JetStream consumer per credential, subject pangea.leaf.<name>.>, MaxAckPending = cap."
    )]
    pub credentials: Vec<LeafCredential>,
    #[serde(default)]
    pub jetstream: LeafJetStream,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum LeafQueue {
    #[default]
    #[serde(rename = "in_process")]
    InProcess,
    #[serde(rename = "jetstream")]
    Jetstream,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LeafNats {
    #[serde(default)]
    #[schemars(
        description = "nats:// URL of the JetStream broker. Empty with queue: jetstream refuses that entry alone: no worker, HPA or stream renders and the leader stays in process."
    )]
    pub url: String,
    #[serde(default)]
    pub auth: LeafNatsAuth,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LeafNatsAuth {
    #[serde(default)]
    #[schemars(
        description = "Secret holding the broker user and password. Empty connects without auth."
    )]
    pub secret_name: String,
    #[serde(default = "default_nats_user_key")]
    pub user_key: String,
    #[serde(default = "default_nats_password_key")]
    pub password_key: String,
}

impl Default for LeafNatsAuth {
    fn default() -> Self {
        Self {
            secret_name: String::new(),
            user_key: default_nats_user_key(),
            password_key: default_nats_password_key(),
        }
    }
}

fn default_nats_user_key() -> String {
    "user".to_string()
}

fn default_nats_password_key() -> String {
    "password".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LeafCredential {
    #[schemars(regex(pattern = r"^[a-z0-9]([a-z0-9-]*[a-z0-9])?$"))]
    pub name: String,
    #[schemars(range(min = 1))]
    pub cap: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LeafJetStream {
    #[serde(default = "default_true")]
    #[schemars(
        description = "Declare the stream and consumers with the chart's init Job (an OCI nats-box image). false where the node runs no OCI image (engenho native)."
    )]
    pub declare: bool,
    #[serde(default = "default_leaf_stream")]
    pub stream: String,
    #[serde(default = "default_duplicate_window")]
    pub duplicate_window: String,
    #[serde(default = "default_ack_wait")]
    pub ack_wait: String,
    #[serde(default = "default_max_deliver")]
    #[schemars(range(min = 1))]
    pub max_deliver: u32,
}

impl Default for LeafJetStream {
    fn default() -> Self {
        Self {
            declare: true,
            stream: default_leaf_stream(),
            duplicate_window: default_duplicate_window(),
            ack_wait: default_ack_wait(),
            max_deliver: default_max_deliver(),
        }
    }
}

fn default_leaf_stream() -> String {
    "PANGEA_LEAF".to_string()
}

fn default_duplicate_window() -> String {
    "10m".to_string()
}

fn default_ack_wait() -> String {
    "60s".to_string()
}

fn default_max_deliver() -> u32 {
    5
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeafWorkers {
    #[serde(default)]
    #[schemars(description = "Fixed replicas when autoscaling.enabled is false.")]
    pub replicas: u32,
    #[serde(default = "default_worker_memory")]
    #[schemars(
        regex(pattern = r"^(derived|[1-9][0-9]*(Mi|Gi))$"),
        description = "derived: request = baseMi + concurrency * leafPeakMi + providers * providerMi, limit = 1.5 * request. A quantity sets both."
    )]
    pub memory: String,
    #[serde(default)]
    pub derivation: MemoryDerivation,
    #[serde(default)]
    pub autoscaling: LeafAutoscaling,
}

impl Default for LeafWorkers {
    fn default() -> Self {
        Self {
            replicas: 0,
            memory: default_worker_memory(),
            derivation: MemoryDerivation::default(),
            autoscaling: LeafAutoscaling::default(),
        }
    }
}

fn default_worker_memory() -> String {
    "derived".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryDerivation {
    #[serde(default = "default_base_mi")]
    pub base_mi: u32,
    #[serde(default = "default_leaf_peak_mi")]
    #[schemars(
        description = "Largest status.leaf.peakRssBytes in MiB; the fat-plan peak (55.6 MiB) until calibration."
    )]
    pub leaf_peak_mi: u32,
    #[serde(default = "default_concurrency")]
    #[schemars(range(min = 1))]
    pub concurrency: u32,
    #[serde(default = "default_providers")]
    pub providers: u32,
    #[serde(default = "default_provider_mi")]
    pub provider_mi: u32,
}

impl Default for MemoryDerivation {
    fn default() -> Self {
        Self {
            base_mi: default_base_mi(),
            leaf_peak_mi: default_leaf_peak_mi(),
            concurrency: default_concurrency(),
            providers: default_providers(),
            provider_mi: default_provider_mi(),
        }
    }
}

fn default_base_mi() -> u32 {
    24
}

fn default_leaf_peak_mi() -> u32 {
    56
}

fn default_concurrency() -> u32 {
    4
}

fn default_providers() -> u32 {
    1
}

fn default_provider_mi() -> u32 {
    33
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeafAutoscaling {
    #[serde(default = "default_true")]
    #[schemars(description = "false renders no HPA and fixed workers.replicas.")]
    pub enabled: bool,
    #[serde(default)]
    pub min: u32,
    #[serde(default = "default_autoscaling_max")]
    #[schemars(range(min = 1))]
    pub max: u32,
    #[serde(default = "default_autoscaling_target")]
    #[schemars(
        range(min = 1),
        description = "T: weighted pending leaf work per replica (pangea_leaf_pending_work)."
    )]
    pub target: u32,
    #[serde(default = "default_horizon_secs")]
    #[schemars(
        range(min = 1),
        description = "H: each credential's pending work is capped at its rate times H."
    )]
    pub horizon_secs: u32,
    #[serde(default = "default_horizon_secs")]
    pub scale_down_stabilization_secs: u32,
}

impl Default for LeafAutoscaling {
    fn default() -> Self {
        Self {
            enabled: true,
            min: 0,
            max: default_autoscaling_max(),
            target: default_autoscaling_target(),
            horizon_secs: default_horizon_secs(),
            scale_down_stabilization_secs: default_horizon_secs(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TofuWorkers {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub keda: TofuKeda,
    #[serde(default)]
    pub scaling: TofuScaling,
    #[serde(default)]
    pub provider_plugin_cache: TofuPluginCache,
    #[serde(default)]
    pub classes: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TofuKeda {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub prometheus_url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TofuScaling {
    #[serde(default)]
    pub polling_interval: u32,
    #[serde(default)]
    pub cooldown_period: u32,
    #[serde(default)]
    pub target_pending_per_replica: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TofuPluginCache {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub storage_class_name: String,
    #[serde(default)]
    pub size: String,
    #[serde(default)]
    pub access_mode: String,
}

fn default_autoscaling_max() -> u32 {
    4
}

fn default_autoscaling_target() -> u32 {
    600
}

fn default_horizon_secs() -> u32 {
    300
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
pub enum CompilerBackendChoice {
    #[default]
    #[serde(rename = "")]
    Derived,
    #[serde(rename = "lava")]
    Lava,
    #[serde(rename = "embedded")]
    Embedded,
    #[serde(rename = "process")]
    Process,
    #[serde(rename = "http")]
    Http,
}

fn default_log_level() -> String {
    "pangea_operator=info".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct GemAuth {
    pub token_secret: Option<TokenSecretRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TokenSecretRef {
    /// Secret name. Required-non-empty when use_embedded_ruby=true
    /// (enforced via the generator's post-process step).
    pub name: String,
    /// Key within the Secret. Defaults to "token".
    #[serde(default = "default_token_key")]
    pub key: String,
}

fn default_token_key() -> String {
    "token".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToggleSection {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for ToggleSection {
    fn default() -> Self {
        Self { enabled: true }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct OperatorPolicyValues {
    /// Whether to render the OperatorPolicy/default CR.
    #[serde(default = "default_true")]
    pub create: bool,

    /// Master kill-switch.
    #[serde(default)]
    pub global_suspend: bool,

    /// Operator-readable reason surfaced in logs + Events when
    /// global_suspend=true.
    #[serde(default)]
    pub global_suspend_reason: String,

    /// Per-controller suspend.
    #[serde(default)]
    pub controller_suspend: ControllerSuspendValues,

    /// Per-workspace tri-state suspend.
    #[serde(default)]
    pub workspace_suspend: WorkspaceSuspendValues,
}

/// Per-controller suspend flags. Each maps to a ControllerKind variant.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct ControllerSuspendValues {
    #[serde(default)]
    pub template: bool,
    #[serde(default)]
    pub namespace: bool,
    #[serde(default)]
    pub workspace_catalog: bool,
    #[serde(default)]
    pub architecture_gem: bool,
    #[serde(default)]
    pub compliance_binding: bool,
    #[serde(default)]
    pub compliance_schedule: bool,
    #[serde(default)]
    pub image_pipeline: bool,
    #[serde(default)]
    pub flow: bool,
    #[serde(default)]
    pub dashboard: bool,
    #[serde(default)]
    pub ami_test: bool,
    #[serde(default)]
    pub packer_build: bool,
    #[serde(default)]
    pub synthesizer_format: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSuspendValues {
    /// Per-template overrides keyed `"<namespace>/<name>"`.
    #[serde(default)]
    pub templates: BTreeMap<String, WorkspaceSuspendEntry>,

    /// Per-catalog overrides keyed by WorkspaceCatalog name.
    #[serde(default)]
    pub catalogs: BTreeMap<String, WorkspaceSuspendEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSuspendEntry {
    /// Tri-state pause directive.
    #[serde(default)]
    pub state: WorkspaceState,

    /// Optional human-readable reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Tri-state per-workspace pause directive (mirror of
/// crd::WorkspaceState).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceState {
    #[default]
    Inherit,
    Paused,
    Active,
}

/// Generate the chart's values.schema.json. Uses schemars for the
/// type+structure and layers the `useEmbeddedRuby → gemAuth` conditional
/// on top (schemars 0.8 doesn't express JSON Schema's allOf-if-then).
pub fn generate_values_schema_json() -> String {
    let mut value = helm_forge::values_schema::schema_value::<ChartValues>();

    // Layer the conditional rule. Helm's underlying JSON Schema
    // validator supports allOf+if/then; schemars doesn't emit it
    // natively, so we splice the rule in here.
    let conditional = serde_json::json!({
        "if": {
            "properties": { "useEmbeddedRuby": { "const": true } },
            "required": ["useEmbeddedRuby"]
        },
        "then": {
            "required": ["gemAuth"],
            "properties": {
                "gemAuth": {
                    "required": ["tokenSecret"],
                    "properties": {
                        "tokenSecret": {
                            "required": ["name"],
                            "properties": {
                                "name": {
                                    "type": "string",
                                    "minLength": 1
                                }
                            }
                        }
                    }
                }
            }
        }
    });
    let state_database_ha = serde_json::json!({
        "if": {
            "properties": {
                "stateDatabase": {
                    "properties": { "ha": { "const": true } },
                    "required": ["ha"]
                }
            },
            "required": ["stateDatabase"]
        },
        "then": {
            "properties": {
                "stateDatabase": { "properties": { "instances": { "minimum": 2 } } }
            }
        },
        "else": {
            "properties": {
                "stateDatabase": { "properties": { "instances": { "const": 1 } } }
            }
        }
    });
    if let Some(obj) = value.as_object_mut() {
        let all_of = obj.entry("allOf").or_insert_with(|| serde_json::json!([]));
        if let Some(arr) = all_of.as_array_mut() {
            arr.push(conditional);
            arr.push(state_database_ha);
        }
    }

    helm_forge::values_schema::to_json_string(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_renders_without_panic() {
        let s = generate_values_schema_json();
        assert!(s.contains("\"$schema\""));
        assert!(s.contains("\"ChartValues\"") || s.contains("\"title\""));
    }

    #[test]
    fn schema_includes_workspace_state_enum() {
        let s = generate_values_schema_json();
        // The WorkspaceState enum must surface as a 3-value oneOf/enum
        // so consumer typos like state=paused-urgently fail at lint.
        assert!(s.contains("\"inherit\""));
        assert!(s.contains("\"paused\""));
        assert!(s.contains("\"active\""));
    }

    #[test]
    fn schema_carries_use_embedded_ruby_conditional() {
        let s = generate_values_schema_json();
        assert!(s.contains("\"allOf\""));
        assert!(s.contains("\"useEmbeddedRuby\""));
        assert!(s.contains("\"minLength\""));
    }

    #[test]
    fn schema_types_the_compiler_backend_and_lava_ruby() {
        let s = generate_values_schema_json();
        assert!(s.contains("\"compilerBackend\""));
        assert!(s.contains("\"lavaRuby\""));
        for v in ["\"lava\"", "\"embedded\"", "\"process\"", "\"http\""] {
            assert!(s.contains(v), "{v}");
        }
        let v: ChartValues = serde_json::from_str("{}").unwrap();
        assert_eq!(v.compiler_backend, CompilerBackendChoice::Derived);
        assert!(v.lava_ruby.enabled);
        assert!(v.lava_ruby.load_path.is_empty());
        assert!(s.contains("\"loadPath\""));
        assert!(serde_json::from_str::<ChartValues>(r#"{"lavaRuby":{"loadPath":7}}"#).is_err());
        assert!(serde_json::from_str::<ChartValues>(r#"{"compilerBackend":"cobol"}"#).is_err());
    }

    #[test]
    fn leaf_values_default_to_the_in_process_queue_and_the_section_17_scaling() {
        let v: ChartValues = serde_json::from_str("{}").unwrap();
        assert_eq!(v.leaf.queue, LeafQueue::InProcess);
        assert!(v.leaf.nats.url.is_empty());
        assert!(v.leaf.credentials.is_empty());
        assert!(v.leaf.jetstream.declare);
        assert_eq!(v.leaf.jetstream.stream, "PANGEA_LEAF");
        assert_eq!(v.leaf.jetstream.duplicate_window, "10m");
        assert_eq!(v.leaf.jetstream.ack_wait, "60s");
        assert_eq!(v.leaf.jetstream.max_deliver, 5);
        let w = &v.workers;
        assert_eq!(w.replicas, 0);
        assert_eq!(w.memory, "derived");
        assert_eq!(
            (
                w.derivation.base_mi,
                w.derivation.leaf_peak_mi,
                w.derivation.concurrency,
                w.derivation.providers,
                w.derivation.provider_mi
            ),
            (24, 56, 4, 1, 33)
        );
        let a = &w.autoscaling;
        assert!(a.enabled);
        assert_eq!(
            (
                a.min,
                a.max,
                a.target,
                a.horizon_secs,
                a.scale_down_stabilization_secs
            ),
            (0, 4, 600, 300, 300)
        );
    }

    #[test]
    fn leaf_values_refuse_an_unknown_queue_and_a_negative_bound() {
        assert!(serde_json::from_str::<ChartValues>(r#"{"leaf":{"queue":"kafka"}}"#).is_err());
        assert!(
            serde_json::from_str::<ChartValues>(r#"{"workers":{"autoscaling":{"max":-1}}}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<ChartValues>(r#"{"leaf":{"credentials":[{"name":"gh"}]}}"#)
                .is_err()
        );
        let v: ChartValues = serde_json::from_str(
            r#"{"leaf":{"queue":"jetstream","nats":{"url":"nats://n:4222"},"credentials":[{"name":"github-pleme-io","cap":4}]}}"#,
        )
        .unwrap();
        assert_eq!(v.leaf.queue, LeafQueue::Jetstream);
        assert_eq!(v.leaf.credentials[0].cap, 4);
    }

    #[test]
    fn schema_types_the_leaf_queue_workers_and_autoscaling() {
        let s = generate_values_schema_json();
        for k in [
            "\"leaf\"",
            "\"in_process\"",
            "\"jetstream\"",
            "\"autoscaling\"",
            "\"horizonSecs\"",
            "\"scaleDownStabilizationSecs\"",
            "\"duplicateWindow\"",
            "\"maxDeliver\"",
            "\"leafPeakMi\"",
        ] {
            assert!(s.contains(k), "{k}");
        }
        assert!(s.contains(r#"^(derived|[1-9][0-9]*(Mi|Gi))$"#));
        assert!(s.contains(r#"^[a-z0-9]([a-z0-9-]*[a-z0-9])?$"#));
    }

    #[test]
    fn the_leaf_workers_are_the_charts_workers_and_the_keda_pools_are_tofu_workers() {
        let v: serde_json::Value = serde_json::from_str(&generate_values_schema_json()).unwrap();
        let top = &v["properties"];
        assert!(top.get("workers").is_some());
        assert!(top.get("tofuWorkers").is_some());
        assert!(v["definitions"]["LeafValues"]["properties"]
            .get("workers")
            .is_none());
        assert_eq!(
            v["definitions"]["LeafWorkers"]["additionalProperties"],
            false
        );
        assert_eq!(
            v["definitions"]["TofuWorkers"]["additionalProperties"],
            false
        );
        assert!(serde_json::from_str::<ChartValues>(r#"{"workers":{"enabled":true}}"#).is_err());
        let t: ChartValues = serde_json::from_str(
            r#"{"tofuWorkers":{"enabled":true,"classes":{"small":{"enabled":true}}}}"#,
        )
        .unwrap();
        assert!(t.tofu_workers.enabled);
        assert!(!ChartValues::default().tofu_workers.enabled);
    }

    #[test]
    fn the_state_database_is_off_small_and_one_instance_unless_ha() {
        let v: ChartValues = serde_json::from_str("{}").unwrap();
        let d = &v.state_database;
        assert!(!d.enabled);
        assert!(!d.ha);
        assert_eq!(d.instances.get(), 1);
        assert_eq!(d.database, "pangea_state");
        assert_eq!(d.owner, "pangea");
        assert!(d.keep_on_uninstall);
        assert_eq!(d.storage.size, "1Gi");
        assert!(d.storage.storage_class.is_empty());
        assert_eq!(d.postgresql.shared_buffers, "32MB");
        assert_eq!(d.postgresql.max_connections, 40);
        let c = <crate::config::OperatorConfig as shikumi::TieredConfig>::prescribed_default();
        let reserved_for_superusers = 3;
        let readiness = 1;
        assert!(
            d.postgresql.max_connections as usize
                >= c.reconcile.workers
                    + c.database.pool_max_connections as usize
                    + readiness
                    + reserved_for_superusers
        );
        assert!(d.external.host.is_empty());
        assert_eq!(d.external.port, 5432);
        assert_eq!(d.external.secret_ref.user_key, "username");
        assert_eq!(d.external.secret_ref.password_key, "password");
        assert!(
            serde_json::from_str::<ChartValues>(r#"{"stateDatabase":{"replicas":2}}"#).is_err()
        );
        assert!(
            serde_json::from_str::<ChartValues>(r#"{"stateDatabase":{"instances":0}}"#).is_err()
        );

        let s: serde_json::Value = serde_json::from_str(&generate_values_schema_json()).unwrap();
        let rule = s["allOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["if"]["properties"].get("stateDatabase").is_some())
            .expect("stateDatabase ha rule");
        assert_eq!(
            rule["if"]["properties"]["stateDatabase"]["properties"]["ha"]["const"],
            true
        );
        assert_eq!(
            rule["then"]["properties"]["stateDatabase"]["properties"]["instances"]["minimum"],
            2
        );
        assert_eq!(
            rule["else"]["properties"]["stateDatabase"]["properties"]["instances"]["const"],
            1
        );
        assert_eq!(
            s["definitions"]["StateDatabaseValues"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn aws_web_identity_is_off_until_a_role_is_named() {
        let v: ChartValues = serde_json::from_str("{}").unwrap();
        let w = &v.aws.web_identity;
        assert!(w.role_arn.is_empty());
        assert!(!w.projected_token.enabled);
        assert_eq!(w.projected_token.audience, "sts.amazonaws.com");
        assert_eq!(w.projected_token.expiration_seconds, 86400);
        assert_eq!(
            w.projected_token.mount_path,
            "/var/run/secrets/eks.amazonaws.com/serviceaccount"
        );
        assert!(
            serde_json::from_str::<ChartValues>(r#"{"aws":{"webIdentity":{"role":"x"}}}"#).is_err()
        );
        let s = generate_values_schema_json();
        assert!(s.contains(r#"^(arn:aws[a-z-]*:iam::[0-9]{12}:role/.+)?$"#));
    }

    #[test]
    fn scope_sources_and_dialects_are_typed_in_the_values_schema_and_refuse_typos() {
        let v: ChartValues = serde_json::from_value(serde_json::json!({
            "watchNamespaces": ["db-env"],
            "config": {"app": "pangea-operator", "file": {"enabled": true, "data": {
                "scope": {"default_resource_policy": {"allowedResourceTypes": ["aws_db_*"]}},
                "sources": {"s3": {"enabled": false}},
                "dialects": {"ruby": false},
                "reactive": {"honor_reconcile_requests": true}
            }}}
        }))
        .unwrap();
        assert_eq!(v.watch_namespaces, vec!["db-env".to_string()]);
        let data = &v.config.file.data;
        assert!(!data.sources.as_ref().unwrap().s3.enabled);
        assert!(!data.dialects.as_ref().unwrap().ruby);
        assert!(data.other.contains_key("reactive"));
        assert!(serde_json::from_value::<ChartValues>(serde_json::json!({
            "config": {"file": {"data": {"sources": {"ftp": {}}}}}
        }))
        .is_err());
        let s = generate_values_schema_json();
        for key in [
            "watchNamespaces",
            "digest_required",
            "allowedResourceTypes",
            "json_strip_comment_keys",
        ] {
            assert!(s.contains(key), "values schema lacks {key}");
        }
    }

    #[test]
    fn workspace_state_default_is_inherit() {
        assert_eq!(WorkspaceState::default(), WorkspaceState::Inherit);
    }

    #[test]
    fn round_trip_workspace_suspend_entry() {
        let e = WorkspaceSuspendEntry {
            state: WorkspaceState::Paused,
            reason: Some("debug".into()),
        };
        let j = serde_json::to_string(&e).unwrap();
        let back: WorkspaceSuspendEntry = serde_json::from_str(&j).unwrap();
        assert_eq!(e.reason, back.reason);
        assert_eq!(e.state, back.state);
    }
}
