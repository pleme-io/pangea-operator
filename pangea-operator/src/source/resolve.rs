use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

use super::config::{dialects, sources};
use super::dialect::{lower, Acquired, Lowered, Lowering};
use super::fetch::{Fetcher, Transport};
use super::module::{flatten, ModuleFetch};
use super::params::{read_key, ClusterReads};
use super::remote::{self, AwsSession, ModulePackage};
use super::{admit, kind_of, Bundle, SourceError, SourceKind};
use crate::crd::{Dialect, TemplateSource, TerraformModuleSource};

#[async_trait]
pub trait SourceEnv: Send + Sync {
    fn reads(&self) -> &dyn ClusterReads;
    fn transport(&self) -> Arc<dyn Transport>;
    fn default_namespace(&self) -> String;
    fn aws_region(&self) -> Option<String>;
    async fn aws_session(&self, fetcher: &Fetcher) -> Result<Option<AwsSession>, SourceError>;
    async fn google_credentials(&self) -> Result<Option<String>, SourceError>;
    async fn git(&self, url: &str, rev: &str, dest: &Path) -> Result<String, SourceError>;
}

pub struct Acquisition {
    pub kind: Option<SourceKind>,
    pub acquired: Option<Acquired>,
    pub revision: Option<String>,
    pub basis: Option<String>,
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

fn bounded_text(kind: SourceKind, bytes: Vec<u8>, what: &str) -> Result<String, SourceError> {
    let limit = sources().policy(kind).max_bytes;
    if bytes.len() as u64 > limit {
        return Err(SourceError::TooLarge { kind, limit });
    }
    String::from_utf8(bytes).map_err(|_| SourceError::Malformed(format!("{what} is not UTF-8")))
}

pub async fn acquire(
    source: &TemplateSource,
    dialect: Dialect,
    env: &dyn SourceEnv,
    scratch: &Path,
) -> Result<Acquisition, SourceError> {
    let cfg = sources();
    let kind = kind_of(source)?;
    admit(kind, dialect, &cfg, &dialects())?;
    let Some(kind) = kind else {
        return Ok(Acquisition {
            kind: None,
            acquired: None,
            revision: None,
            basis: None,
        });
    };
    let fetcher = Fetcher::new(env.transport(), kind, cfg.policy(kind).clone());
    let ns = env.default_namespace();
    let mut revision = None;
    let acquired = match kind {
        SourceKind::Inline => Acquired::Text(bounded_text(
            kind,
            source.inline.clone().unwrap_or_default().into_bytes(),
            "inline",
        )?),
        SourceKind::ConfigMapRef => {
            let r = source
                .config_map_ref
                .as_ref()
                .expect("kind_of saw configMapRef");
            let rns = r.namespace.clone().unwrap_or_else(|| ns.clone());
            let bytes = read_key(env.reads(), false, &rns, &r.name, &r.key).await?;
            Acquired::Text(bounded_text(kind, bytes, "configMapRef")?)
        }
        SourceKind::SecretRef => {
            let r = source.secret_ref.as_ref().expect("kind_of saw secretRef");
            let rns = r.namespace.clone().unwrap_or_else(|| ns.clone());
            let bytes = read_key(env.reads(), true, &rns, &r.name, &r.key).await?;
            Acquired::Text(bounded_text(kind, bytes, "secretRef")?)
        }
        SourceKind::GitRepository => {
            let g = source
                .git_repository
                .as_ref()
                .expect("kind_of saw gitRepository");
            fetcher.admit(&host_of(&g.url))?;
            let dir = scratch.join("_repo");
            revision = Some(env.git(&g.url, &g.r#ref, &dir).await?);
            if !dir.join(&g.path).exists() {
                return Err(SourceError::NotFound(format!(
                    "template file '{}' is absent from {}@{}",
                    g.path, g.url, g.r#ref
                )));
            }
            Acquired::Tree {
                dir,
                entry: g.path.clone(),
            }
        }
        SourceKind::Https => {
            let s = source.https.as_ref().expect("kind_of saw https");
            Acquired::Bundle(remote::https(&fetcher, s).await?)
        }
        SourceKind::OciArtifact => {
            let s = source
                .oci_artifact
                .as_ref()
                .expect("kind_of saw ociArtifact");
            let basic = match &s.pull_secret_ref {
                Some(sr) => {
                    let sns = sr.namespace.clone().unwrap_or_else(|| ns.clone());
                    let cfg_bytes =
                        read_key(env.reads(), true, &sns, &sr.name, ".dockerconfigjson").await?;
                    let registry = remote::parse_oci_ref(&s.reference)?.registry;
                    Some(
                        super::creds::docker_basic(&cfg_bytes, &registry).ok_or_else(|| {
                            SourceError::Credentials(format!(
                                "pull secret {sns}/{} holds no auth for {registry}",
                                sr.name
                            ))
                        })?,
                    )
                }
                None => None,
            };
            Acquired::Bundle(remote::oci(&fetcher, s, basic.as_deref()).await?)
        }
        SourceKind::S3 => {
            let s = source.s3.as_ref().expect("kind_of saw s3");
            let region = s
                .region
                .clone()
                .or_else(|| env.aws_region())
                .unwrap_or_else(|| "us-east-1".to_string());
            let session = env.aws_session(&fetcher).await?;
            Acquired::Bundle(
                remote::s3(&fetcher, s, &region, session.as_ref(), chrono::Utc::now()).await?,
            )
        }
        SourceKind::Gcs => {
            let s = source.gcs.as_ref().expect("kind_of saw gcs");
            let token = match env.google_credentials().await? {
                Some(c) => Some(super::creds::gcp_token(&fetcher, &c).await?),
                None => None,
            };
            Acquired::Bundle(remote::gcs(&fetcher, s, token.as_deref()).await?)
        }
        SourceKind::TerraformModule => {
            let s = source
                .terraform_module
                .as_ref()
                .expect("kind_of saw terraformModule");
            Acquired::Bundle(fetch_module(&fetcher, env, s, &scratch.join("_module")).await?)
        }
    };
    let basis = match &acquired {
        Acquired::Text(t) => Some(t.clone()),
        _ => None,
    };
    Ok(Acquisition {
        kind: Some(kind),
        acquired: Some(acquired),
        revision,
        basis,
    })
}

fn is_location(source: &str) -> bool {
    source.starts_with("git::") || source.contains("://")
}

pub async fn fetch_module(
    fetcher: &Fetcher,
    env: &dyn SourceEnv,
    pin: &TerraformModuleSource,
    scratch: &Path,
) -> Result<Bundle, SourceError> {
    let package = if is_location(&pin.source) {
        let base = url::Url::parse("https://modules.invalid/")
            .map_err(|e| SourceError::Malformed(e.to_string()))?;
        remote::parse_module_location(&base, &pin.source)?
    } else {
        remote::module_package(fetcher, pin).await?
    };
    match package {
        ModulePackage::Archive { url, subdir } => {
            fetcher.admit(&host_of(&url))?;
            let b = remote::module_archive(fetcher, &url).await?;
            remote::finish_module(b, subdir.as_deref(), pin)
        }
        ModulePackage::Git { url, rev, subdir } => {
            fetcher.admit(&host_of(&url))?;
            let rev = rev.unwrap_or_else(|| pin.version.clone());
            env.git(&url, &rev, scratch).await?;
            let b = Bundle::from_dir(scratch, fetcher.policy.max_bytes)?;
            remote::finish_module(b, subdir.as_deref(), pin)
        }
    }
}

struct NestedModules<'a> {
    env: &'a dyn SourceEnv,
    scratch: &'a Path,
    seq: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl ModuleFetch for NestedModules<'_> {
    async fn fetch(&self, pin: &TerraformModuleSource) -> Result<Bundle, SourceError> {
        let kind = SourceKind::TerraformModule;
        let cfg = sources();
        if cfg.enforce && !cfg.policy(kind).enabled {
            return Err(SourceError::KindDisabled(kind));
        }
        let fetcher = Fetcher::new(self.env.transport(), kind, cfg.policy(kind).clone());
        let n = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        fetch_module(
            &fetcher,
            self.env,
            pin,
            &self.scratch.join(format!("_nested_{n}")),
        )
        .await
    }
}

pub async fn acquire_and_lower(
    source: &TemplateSource,
    modules: &[TerraformModuleSource],
    dialect: Dialect,
    env: &dyn SourceEnv,
    scratch: &Path,
) -> Result<(Acquisition, Option<Lowered>), SourceError> {
    let mut acq = acquire(source, dialect, env, scratch).await?;
    let Some(acquired) = acq.acquired.take() else {
        return Ok((acq, None));
    };
    let limit = acq.kind.map_or(super::config::DEFAULT_MAX_BYTES, |k| {
        sources().policy(k).max_bytes
    });
    let cfg = dialects();
    let lowered = match lower(dialect, acquired, scratch, limit, &cfg)? {
        Lowering::Done(l) => l,
        Lowering::Modules(root) => {
            let fetch = NestedModules {
                env,
                scratch,
                seq: std::sync::atomic::AtomicUsize::new(0),
            };
            let flat = flatten(root, modules, &fetch, cfg.hcl_modules).await?;
            Lowered::Json(flat.to_string())
        }
        Lowering::Go(module) => Lowered::Json(super::go::compile(&module, &cfg).await?),
    };
    Ok((acq, Some(lowered)))
}
