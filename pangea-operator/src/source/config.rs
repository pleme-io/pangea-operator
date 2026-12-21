use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::SourceKind;
use crate::crd::Dialect;

pub const DEFAULT_MAX_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourcePolicy {
    #[serde(default = "on")]
    pub enabled: bool,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub allowed: Vec<String>,
    #[serde(default = "on")]
    pub digest_required: bool,
}

fn on() -> bool {
    true
}

fn default_max_bytes() -> u64 {
    DEFAULT_MAX_BYTES
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

impl Default for SourcePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes: DEFAULT_MAX_BYTES,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            allowed: Vec::new(),
            digest_required: true,
        }
    }
}

impl SourcePolicy {
    #[must_use]
    pub fn admits(&self, value: &str) -> bool {
        self.allowed.is_empty()
            || self
                .allowed
                .iter()
                .any(|g| crate::scope::glob_match(g, value))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourcesConfig {
    #[serde(default = "on")]
    pub enforce: bool,
    #[serde(default)]
    pub inline: SourcePolicy,
    #[serde(default)]
    pub config_map_ref: SourcePolicy,
    #[serde(default)]
    pub secret_ref: SourcePolicy,
    #[serde(default = "git_policy")]
    pub git_repository: SourcePolicy,
    #[serde(default)]
    pub oci_artifact: SourcePolicy,
    #[serde(default)]
    pub https: SourcePolicy,
    #[serde(default)]
    pub s3: SourcePolicy,
    #[serde(default)]
    pub gcs: SourcePolicy,
    #[serde(default)]
    pub terraform_module: SourcePolicy,
}

pub const GIT_TIMEOUT_SECS: u64 = 120;

fn git_policy() -> SourcePolicy {
    SourcePolicy {
        timeout_secs: GIT_TIMEOUT_SECS,
        ..SourcePolicy::default()
    }
}

impl Default for SourcesConfig {
    fn default() -> Self {
        Self {
            enforce: true,
            inline: SourcePolicy::default(),
            config_map_ref: SourcePolicy::default(),
            secret_ref: SourcePolicy::default(),
            git_repository: git_policy(),
            oci_artifact: SourcePolicy::default(),
            https: SourcePolicy::default(),
            s3: SourcePolicy::default(),
            gcs: SourcePolicy::default(),
            terraform_module: SourcePolicy::default(),
        }
    }
}

impl SourcesConfig {
    #[must_use]
    pub fn policy(&self, kind: SourceKind) -> &SourcePolicy {
        match kind {
            SourceKind::Inline => &self.inline,
            SourceKind::ConfigMapRef => &self.config_map_ref,
            SourceKind::SecretRef => &self.secret_ref,
            SourceKind::GitRepository => &self.git_repository,
            SourceKind::OciArtifact => &self.oci_artifact,
            SourceKind::Https => &self.https,
            SourceKind::S3 => &self.s3,
            SourceKind::Gcs => &self.gcs,
            SourceKind::TerraformModule => &self.terraform_module,
        }
    }

    pub fn policy_mut(&mut self, kind: SourceKind) -> &mut SourcePolicy {
        match kind {
            SourceKind::Inline => &mut self.inline,
            SourceKind::ConfigMapRef => &mut self.config_map_ref,
            SourceKind::SecretRef => &mut self.secret_ref,
            SourceKind::GitRepository => &mut self.git_repository,
            SourceKind::OciArtifact => &mut self.oci_artifact,
            SourceKind::Https => &mut self.https,
            SourceKind::S3 => &mut self.s3,
            SourceKind::Gcs => &mut self.gcs,
            SourceKind::TerraformModule => &mut self.terraform_module,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DialectsConfig {
    #[serde(default = "on")]
    pub enforce: bool,
    #[serde(default = "on")]
    pub auto: bool,
    #[serde(default = "on")]
    pub ruby: bool,
    #[serde(default = "on")]
    pub lava: bool,
    #[serde(default = "on")]
    pub json: bool,
    #[serde(default = "on")]
    pub hcl: bool,
    #[serde(default = "on")]
    pub json_strip_comment_keys: bool,
    #[serde(default = "on")]
    pub hcl_modules: bool,
    #[serde(default)]
    pub go: GoDialectConfig,
}

/// The `go` dialect's compiler. Unset `backend_url` keeps the dialect off: a go template is refused, others proceed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoDialectConfig {
    /// Base URL of the Go compiler service (`POST {backend_url}/compile`).
    #[serde(default)]
    pub backend_url: Option<String>,
    /// Bound on one compile request, in seconds.
    #[serde(default = "go_timeout_secs")]
    pub timeout_secs: u64,
}

pub const GO_TIMEOUT_SECS: u64 = 180;
pub const GO_COMPILER_URL_ENV: &str = "PANGEA_GO_COMPILER_URL";
pub const GO_COMPILER_TIMEOUT_ENV: &str = "PANGEA_GO_COMPILER_TIMEOUT_SECS";

fn go_timeout_secs() -> u64 {
    GO_TIMEOUT_SECS
}

impl Default for GoDialectConfig {
    fn default() -> Self {
        Self {
            backend_url: None,
            timeout_secs: GO_TIMEOUT_SECS,
        }
    }
}

impl Default for DialectsConfig {
    fn default() -> Self {
        Self {
            enforce: true,
            auto: true,
            ruby: true,
            lava: true,
            json: true,
            hcl: true,
            json_strip_comment_keys: true,
            hcl_modules: true,
            go: GoDialectConfig::default(),
        }
    }
}

impl DialectsConfig {
    #[must_use]
    pub fn enabled(&self, d: Dialect) -> bool {
        match d {
            Dialect::Auto => self.auto,
            Dialect::Ruby => self.ruby,
            Dialect::Lava => self.lava,
            Dialect::Json => self.json,
            Dialect::Hcl => self.hcl,
            Dialect::Go => self.go.backend_url.is_some(),
        }
    }

    pub fn admit(&self, d: Dialect) -> Result<(), super::SourceError> {
        if d == Dialect::Go && self.go.backend_url.is_none() {
            return Err(super::SourceError::DialectUnconfigured(d));
        }
        if self.enforce && !self.enabled(d) {
            return Err(super::SourceError::DialectDisabled(d));
        }
        Ok(())
    }
}

static SOURCES: Mutex<Option<SourcesConfig>> = Mutex::new(None);
static DIALECTS: Mutex<Option<DialectsConfig>> = Mutex::new(None);

pub fn configure(sources: &SourcesConfig, dialects: &DialectsConfig) {
    *SOURCES.lock().expect("sources settings mutex poisoned") = Some(sources.clone());
    *DIALECTS.lock().expect("dialects settings mutex poisoned") = Some(dialects.clone());
}

#[must_use]
pub fn sources() -> SourcesConfig {
    SOURCES
        .lock()
        .expect("sources settings mutex poisoned")
        .clone()
        .unwrap_or_default()
}

#[must_use]
pub fn dialects() -> DialectsConfig {
    DIALECTS
        .lock()
        .expect("dialects settings mutex poisoned")
        .clone()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_and_dialect_defaults_on_and_parses_from_an_empty_section() {
        let s: SourcesConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(s, SourcesConfig::default());
        for k in SourceKind::ALL {
            let p = s.policy(k);
            assert!(p.enabled && p.digest_required, "{k}");
            assert_eq!(p.max_bytes, DEFAULT_MAX_BYTES);
            let want = if k == SourceKind::GitRepository {
                GIT_TIMEOUT_SECS
            } else {
                DEFAULT_TIMEOUT_SECS
            };
            assert_eq!(p.timeout_secs, want);
            assert!(p.allowed.is_empty());
        }
        let d: DialectsConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(d, DialectsConfig::default());
        for dialect in [
            Dialect::Auto,
            Dialect::Ruby,
            Dialect::Lava,
            Dialect::Json,
            Dialect::Hcl,
        ] {
            assert!(d.enabled(dialect));
        }
        assert!(!d.enabled(Dialect::Go));
        assert_eq!(d.go.timeout_secs, GO_TIMEOUT_SECS);
    }

    #[test]
    fn the_allowlist_is_a_glob_list_and_empty_admits_any() {
        let mut p = SourcePolicy::default();
        assert!(p.admits("evil.example"));
        p.allowed = vec!["*.amazonaws.com".into(), "ghcr.io".into()];
        assert!(p.admits("s3.us-east-1.amazonaws.com"));
        assert!(p.admits("ghcr.io"));
        assert!(!p.admits("evil.example"));
    }

    #[test]
    fn an_unknown_key_is_refused() {
        assert!(serde_json::from_str::<SourcesConfig>(r#"{"ftp": {}}"#).is_err());
        assert!(serde_json::from_str::<SourcePolicy>(r#"{"enabld": false}"#).is_err());
    }
}
