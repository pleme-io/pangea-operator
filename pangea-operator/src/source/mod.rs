pub mod bundle;
pub mod config;
pub mod creds;
pub mod dialect;
pub mod fetch;
pub mod go;
pub mod module;
pub mod params;
pub mod remote;
pub mod resolve;

#[cfg(all(test, feature = "executor_magma"))]
mod matrix;

use std::fmt;

use crate::crd::{Dialect, TemplateSource};

pub use bundle::Bundle;
pub use config::{DialectsConfig, SourcePolicy, SourcesConfig};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceKind {
    Inline,
    ConfigMapRef,
    SecretRef,
    GitRepository,
    OciArtifact,
    Https,
    S3,
    Gcs,
    TerraformModule,
}

impl SourceKind {
    pub const ALL: [SourceKind; 9] = [
        SourceKind::Inline,
        SourceKind::ConfigMapRef,
        SourceKind::SecretRef,
        SourceKind::GitRepository,
        SourceKind::OciArtifact,
        SourceKind::Https,
        SourceKind::S3,
        SourceKind::Gcs,
        SourceKind::TerraformModule,
    ];

    #[must_use]
    pub fn field(self) -> &'static str {
        match self {
            SourceKind::Inline => "inline",
            SourceKind::ConfigMapRef => "configMapRef",
            SourceKind::SecretRef => "secretRef",
            SourceKind::GitRepository => "gitRepository",
            SourceKind::OciArtifact => "ociArtifact",
            SourceKind::Https => "https",
            SourceKind::S3 => "s3",
            SourceKind::Gcs => "gcs",
            SourceKind::TerraformModule => "terraformModule",
        }
    }

    #[must_use]
    pub fn config_key(self) -> &'static str {
        match self {
            SourceKind::Inline => "sources.inline",
            SourceKind::ConfigMapRef => "sources.config_map_ref",
            SourceKind::SecretRef => "sources.secret_ref",
            SourceKind::GitRepository => "sources.git_repository",
            SourceKind::OciArtifact => "sources.oci_artifact",
            SourceKind::Https => "sources.https",
            SourceKind::S3 => "sources.s3",
            SourceKind::Gcs => "sources.gcs",
            SourceKind::TerraformModule => "sources.terraform_module",
        }
    }

    #[must_use]
    pub fn is_remote(self) -> bool {
        matches!(
            self,
            SourceKind::OciArtifact
                | SourceKind::Https
                | SourceKind::S3
                | SourceKind::Gcs
                | SourceKind::TerraformModule
        )
    }

    #[must_use]
    pub fn dialects(self) -> &'static [Dialect] {
        match self {
            SourceKind::TerraformModule => &[Dialect::Auto, Dialect::Hcl],
            _ => &[
                Dialect::Auto,
                Dialect::Ruby,
                Dialect::Lava,
                Dialect::Json,
                Dialect::Hcl,
                Dialect::Go,
            ],
        }
    }
}

impl fmt::Display for SourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.field())
    }
}

#[must_use]
pub fn dialect_name(d: Dialect) -> &'static str {
    match d {
        Dialect::Auto => "auto",
        Dialect::Ruby => "ruby",
        Dialect::Lava => "lava",
        Dialect::Json => "json",
        Dialect::Hcl => "hcl",
        Dialect::Go => "go",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceError {
    MultipleSources(Vec<SourceKind>),
    KindDisabled(SourceKind),
    DialectDisabled(Dialect),
    DialectUnconfigured(Dialect),
    DialectNotServed {
        kind: SourceKind,
        dialect: Dialect,
    },
    DigestRequired(SourceKind),
    DigestMalformed {
        field: String,
        value: String,
    },
    DigestMismatch {
        what: String,
        expected: String,
        actual: String,
    },
    NotAllowlisted {
        kind: SourceKind,
        value: String,
    },
    TooLarge {
        kind: SourceKind,
        limit: u64,
    },
    TimedOut {
        kind: SourceKind,
        secs: u64,
    },
    Fetch {
        kind: SourceKind,
        target: String,
        reason: String,
    },
    NotFound(String),
    Malformed(String),
    Credentials(String),
    Compile(String),
    CompilerUnreachable(String),
    Module(module::ModuleRefusal),
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceError::MultipleSources(kinds) => {
                let names: Vec<&str> = kinds.iter().map(|k| k.field()).collect();
                write!(
                    f,
                    "SourceAmbiguous: spec.source sets {}; exactly one source is allowed",
                    names.join(", ")
                )
            }
            SourceError::KindDisabled(k) => write!(
                f,
                "SourceDisabled: spec.source.{} is configured off ({}.enabled)",
                k.field(),
                k.config_key()
            ),
            SourceError::DialectDisabled(d) => write!(
                f,
                "DialectDisabled: dialect {} is configured off (dialects.{})",
                dialect_name(*d),
                dialect_name(*d)
            ),
            SourceError::DialectUnconfigured(d) => write!(
                f,
                "DialectUnconfigured: dialect {} has no compiler (dialects.{}.backend_url is unset); only this template is refused",
                dialect_name(*d),
                dialect_name(*d)
            ),
            SourceError::DialectNotServed { kind, dialect } => {
                let served: Vec<&str> = kind.dialects().iter().map(|d| dialect_name(*d)).collect();
                write!(
                    f,
                    "DialectNotServed: spec.source.{} yields only {}; dialect {} cannot compile it",
                    kind.field(),
                    served.join(" or "),
                    dialect_name(*dialect)
                )
            }
            SourceError::DigestRequired(k) => write!(
                f,
                "DigestRequired: spec.source.{} carries no content digest and {}.digest_required is on",
                k.field(),
                k.config_key()
            ),
            SourceError::DigestMalformed { field, value } => write!(
                f,
                "DigestMalformed: {field} {value:?} is not sha256:<64 hex>"
            ),
            SourceError::DigestMismatch {
                what,
                expected,
                actual,
            } => write!(
                f,
                "DigestMismatch: {what} is sha256:{actual}, pinned sha256:{expected}; nothing was used"
            ),
            SourceError::NotAllowlisted { kind, value } => write!(
                f,
                "SourceNotAllowed: {value} is not in {}.allowed",
                kind.config_key()
            ),
            SourceError::TooLarge { kind, limit } => write!(
                f,
                "SourceTooLarge: spec.source.{} exceeds {limit} bytes ({}.max_bytes)",
                kind.field(),
                kind.config_key()
            ),
            SourceError::TimedOut { kind, secs } => write!(
                f,
                "SourceTimedOut: spec.source.{} took longer than {secs}s ({}.timeout_secs)",
                kind.field(),
                kind.config_key()
            ),
            SourceError::Fetch {
                kind,
                target,
                reason,
            } => write!(f, "SourceFetchFailed: {} {target}: {reason}", kind.field()),
            SourceError::NotFound(what) => write!(f, "SourceNotFound: {what}"),
            SourceError::Malformed(what) => write!(f, "SourceMalformed: {what}"),
            SourceError::Credentials(what) => write!(f, "SourceCredentials: {what}"),
            SourceError::Compile(what) => write!(f, "SourceCompile: {what}"),
            SourceError::CompilerUnreachable(what) => write!(f, "CompilerUnreachable: {what}"),
            SourceError::Module(r) => write!(f, "{r}"),
        }
    }
}

impl std::error::Error for SourceError {}

impl SourceError {
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            SourceError::TimedOut { .. }
                | SourceError::Fetch { .. }
                | SourceError::NotFound(_)
                | SourceError::Credentials(_)
                | SourceError::CompilerUnreachable(_)
        )
    }
}

impl From<SourceError> for crate::error::Error {
    fn from(e: SourceError) -> Self {
        if e.is_transient() {
            crate::error::Error::Io(std::io::Error::other(e.to_string()))
        } else {
            crate::error::Error::InvalidSource(e.to_string())
        }
    }
}

pub fn kinds_set(source: &TemplateSource) -> Vec<SourceKind> {
    let set = [
        (SourceKind::Inline, source.inline.is_some()),
        (SourceKind::ConfigMapRef, source.config_map_ref.is_some()),
        (SourceKind::SecretRef, source.secret_ref.is_some()),
        (SourceKind::GitRepository, source.git_repository.is_some()),
        (SourceKind::OciArtifact, source.oci_artifact.is_some()),
        (SourceKind::Https, source.https.is_some()),
        (SourceKind::S3, source.s3.is_some()),
        (SourceKind::Gcs, source.gcs.is_some()),
        (
            SourceKind::TerraformModule,
            source.terraform_module.is_some(),
        ),
    ];
    set.into_iter()
        .filter(|(_, on)| *on)
        .map(|(k, _)| k)
        .collect()
}

pub fn kind_of(source: &TemplateSource) -> Result<Option<SourceKind>, SourceError> {
    let kinds = kinds_set(source);
    match kinds.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(*one)),
        _ => Err(SourceError::MultipleSources(kinds)),
    }
}

pub fn admit(
    kind: Option<SourceKind>,
    dialect: Dialect,
    sources: &SourcesConfig,
    dialects: &DialectsConfig,
) -> Result<(), SourceError> {
    dialects.admit(dialect)?;
    let Some(kind) = kind else {
        return Ok(());
    };
    if sources.enforce && !sources.policy(kind).enabled {
        return Err(SourceError::KindDisabled(kind));
    }
    if !kind.dialects().contains(&dialect) {
        return Err(SourceError::DialectNotServed { kind, dialect });
    }
    Ok(())
}

pub fn pin_of(source: &TemplateSource) -> Option<String> {
    let kind = kind_of(source).ok().flatten()?;
    if !kind.is_remote() {
        return None;
    }
    let v = match kind {
        SourceKind::OciArtifact => serde_json::to_string(&source.oci_artifact),
        SourceKind::Https => serde_json::to_string(&source.https),
        SourceKind::S3 => serde_json::to_string(&source.s3),
        SourceKind::Gcs => serde_json::to_string(&source.gcs),
        SourceKind::TerraformModule => serde_json::to_string(&source.terraform_module),
        _ => return None,
    };
    v.ok().map(|s| format!("src:{}:{s}", kind.field()))
}

#[must_use]
pub fn with_module_pins(basis: String, modules: &[crate::crd::TerraformModuleSource]) -> String {
    if modules.is_empty() {
        return basis;
    }
    format!(
        "{basis}\u{1f}{}",
        serde_json::to_string(modules).unwrap_or_default()
    )
}

pub fn require_digest(
    kind: SourceKind,
    digest: Option<&str>,
    sources: &SourcesConfig,
) -> Result<(), SourceError> {
    if sources.enforce && sources.policy(kind).digest_required && digest.is_none() {
        return Err(SourceError::DigestRequired(kind));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(json: serde_json::Value) -> TemplateSource {
        serde_json::from_value(json).expect("source parses")
    }

    #[test]
    fn exactly_one_source_is_preserved_for_every_kind() {
        assert_eq!(kind_of(&TemplateSource::default()), Ok(None));
        assert_eq!(
            kind_of(&src(serde_json::json!({"inline": "x"}))),
            Ok(Some(SourceKind::Inline))
        );
        assert_eq!(
            kind_of(&src(
                serde_json::json!({"https": {"url": "https://h/x", "sha256": "a"}})
            )),
            Ok(Some(SourceKind::Https))
        );
        let two = src(serde_json::json!({
            "inline": "x",
            "s3": {"bucket": "b", "key": "k"}
        }));
        let err = kind_of(&two).unwrap_err();
        assert_eq!(
            err,
            SourceError::MultipleSources(vec![SourceKind::Inline, SourceKind::S3])
        );
        assert_eq!(
            err.to_string(),
            "SourceAmbiguous: spec.source sets inline, s3; exactly one source is allowed"
        );
    }

    #[test]
    fn the_crd_rule_counts_every_source_field() {
        let rule = crate::crd::infrastructure_template::TEMPLATE_SOURCE_EXCLUSIVITY_RULE;
        for k in SourceKind::ALL {
            assert!(
                rule.contains(&format!("has(self.{})", k.field())),
                "{} missing from the CEL exclusivity rule",
                k.field()
            );
        }
        let schema = serde_json::to_value(schemars::schema_for!(TemplateSource)).unwrap();
        let props = schema["properties"].as_object().unwrap();
        assert_eq!(props.len(), SourceKind::ALL.len());
        for k in SourceKind::ALL {
            assert!(props.contains_key(k.field()), "{} not a field", k.field());
        }
    }

    #[test]
    fn a_disabled_kind_or_dialect_is_refused_naming_its_key_and_passes_when_on() {
        let mut s = SourcesConfig::default();
        let d = DialectsConfig::default();
        assert_eq!(admit(Some(SourceKind::S3), Dialect::Hcl, &s, &d), Ok(()));
        s.s3.enabled = false;
        let e = admit(Some(SourceKind::S3), Dialect::Hcl, &s, &d).unwrap_err();
        assert_eq!(e, SourceError::KindDisabled(SourceKind::S3));
        assert!(e.to_string().contains("(sources.s3.enabled)"));
        s.enforce = false;
        assert_eq!(admit(Some(SourceKind::S3), Dialect::Hcl, &s, &d), Ok(()));

        let s = SourcesConfig::default();
        let mut d = DialectsConfig::default();
        d.hcl = false;
        let e = admit(Some(SourceKind::Inline), Dialect::Hcl, &s, &d).unwrap_err();
        assert!(e.to_string().contains("(dialects.hcl)"));
        d.enforce = false;
        assert_eq!(
            admit(Some(SourceKind::Inline), Dialect::Hcl, &s, &d),
            Ok(())
        );
    }

    #[test]
    fn a_registry_module_is_hcl_by_data_not_by_code_path() {
        let s = SourcesConfig::default();
        let d = DialectsConfig::default();
        for dialect in [Dialect::Ruby, Dialect::Lava, Dialect::Json] {
            assert_eq!(
                admit(Some(SourceKind::TerraformModule), dialect, &s, &d),
                Err(SourceError::DialectNotServed {
                    kind: SourceKind::TerraformModule,
                    dialect
                })
            );
        }
        assert_eq!(
            admit(Some(SourceKind::TerraformModule), Dialect::Hcl, &s, &d),
            Ok(())
        );
        for k in SourceKind::ALL {
            if k != SourceKind::TerraformModule {
                assert_eq!(k.dialects().len(), 6, "{k} is tied to a dialect");
            }
        }
    }

    #[test]
    fn a_go_template_with_no_compiler_is_refused_naming_the_key_and_admitted_once_configured() {
        let s = SourcesConfig::default();
        let mut d = DialectsConfig::default();
        assert!(d.go.backend_url.is_none());
        let e = admit(Some(SourceKind::GitRepository), Dialect::Go, &s, &d).unwrap_err();
        assert_eq!(e, SourceError::DialectUnconfigured(Dialect::Go));
        assert!(e.to_string().contains("dialects.go.backend_url"));
        assert!(!e.is_transient());
        d.enforce = false;
        assert_eq!(
            admit(Some(SourceKind::GitRepository), Dialect::Go, &s, &d),
            Err(SourceError::DialectUnconfigured(Dialect::Go))
        );
        d.go.backend_url = Some("http://pangea-go-compiler:3000".into());
        assert_eq!(
            admit(Some(SourceKind::GitRepository), Dialect::Go, &s, &d),
            Ok(())
        );
        assert_eq!(
            admit(Some(SourceKind::TerraformModule), Dialect::Go, &s, &d),
            Err(SourceError::DialectNotServed {
                kind: SourceKind::TerraformModule,
                dialect: Dialect::Go
            })
        );
        for other in [
            Dialect::Auto,
            Dialect::Ruby,
            Dialect::Lava,
            Dialect::Json,
            Dialect::Hcl,
        ] {
            assert_eq!(
                admit(
                    Some(SourceKind::Inline),
                    other,
                    &s,
                    &DialectsConfig::default()
                ),
                Ok(())
            );
        }
    }

    #[test]
    fn digest_required_refuses_an_unpinned_remote_and_is_configurable_off() {
        let mut s = SourcesConfig::default();
        assert!(s.https.digest_required);
        let e = require_digest(SourceKind::Https, None, &s).unwrap_err();
        assert!(e.to_string().contains("sources.https.digest_required"));
        assert_eq!(require_digest(SourceKind::Https, Some("x"), &s), Ok(()));
        s.https.digest_required = false;
        assert_eq!(require_digest(SourceKind::Https, None, &s), Ok(()));
    }
}
