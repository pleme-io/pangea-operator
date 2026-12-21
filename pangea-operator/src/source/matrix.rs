use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

use super::bundle::{sha256_hex, tar_gz};
use super::dialect::Lowered;
use super::fetch::fake::FakeTransport;
use super::fetch::{Fetcher, Transport};
use super::params::fake::FakeReads;
use super::params::ClusterReads;
use super::remote::AwsSession;
use super::resolve::{acquire_and_lower, SourceEnv};
use super::{SourceError, SourceKind};
use crate::crd::{Dialect, DriftDetail, ResourcePolicy, TemplateSource};
use crate::ruby::backend::{CompileRequest, CompilerBackend};

const HCL: &str = r#"
resource "random_id" "a" {
  byte_length = 8
}

resource "random_string" "b" {
  length = 12
}
"#;

const JSON: &str =
    r#"{"resource":{"random_id":{"a":{"byte_length":8}},"random_string":{"b":{"length":12}}}}"#;

const LAVA: &str = r#"
(deflava-architecture fixture
  :inputs ()
  :resources ((random-id "a" :byte-length 8)
              (random-string "b" :length 12)))
"#;

const RUBY: &str = r#"
class TerraformSynthesizer
  def initialize
    @out = { "resource" => {} }
  end

  def resource(type, name, attrs)
    (@out["resource"][type.to_s] ||= {})[name.to_s] = attrs
  end

  def synthesis
    @out
  end
end

template :fixture do
  resource :random_id, :a, { "byte_length" => 8 }
  resource :random_string, :b, { "length" => 12 }
end
"#;

const DIALECTS: [Dialect; 4] = [Dialect::Ruby, Dialect::Lava, Dialect::Json, Dialect::Hcl];

fn fixture(d: Dialect) -> (&'static str, &'static str) {
    match d {
        Dialect::Ruby => ("main.rb", RUBY),
        Dialect::Lava => ("main.tlisp", LAVA),
        Dialect::Json => ("main.tf.json", JSON),
        Dialect::Hcl | Dialect::Auto => ("main.tf", HCL),
        Dialect::Go => unreachable!("go compiles through its service: source::go"),
    }
}

struct Env {
    reads: FakeReads,
    transport: Arc<FakeTransport>,
    git_files: BTreeMap<String, Vec<u8>>,
    git_modules: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
}

#[async_trait]
impl SourceEnv for Env {
    fn reads(&self) -> &dyn ClusterReads {
        &self.reads
    }
    fn transport(&self) -> Arc<dyn Transport> {
        self.transport.clone()
    }
    fn default_namespace(&self) -> String {
        "env".to_string()
    }
    fn aws_region(&self) -> Option<String> {
        Some("us-east-1".into())
    }
    async fn aws_session(&self, _f: &Fetcher) -> Result<Option<AwsSession>, SourceError> {
        Ok(Some(AwsSession::new("AKID".into(), "fixture".into(), None)))
    }
    async fn google_credentials(&self) -> Result<Option<String>, SourceError> {
        Ok(None)
    }
    async fn git(&self, url: &str, _rev: &str, dest: &Path) -> Result<String, SourceError> {
        super::Bundle {
            files: self
                .git_modules
                .get(url)
                .cloned()
                .unwrap_or_else(|| self.git_files.clone()),
            entrypoint: None,
        }
        .materialize(dest)?;
        Ok("0123456789abcdef0123456789abcdef01234567".into())
    }
}

fn env_for(name: &str, body: &str) -> (Env, TemplateSource, Vec<(SourceKind, TemplateSource)>) {
    env_for_with(name, body, &[])
}

fn env_for_with(
    name: &str,
    body: &str,
    beside: &[(&str, &str)],
) -> (Env, TemplateSource, Vec<(SourceKind, TemplateSource)>) {
    let mut reads = FakeReads::default();
    reads.config_maps.insert(
        ("env".into(), "tpl".into()),
        [("body".to_string(), body.to_string())].into(),
    );
    reads.secrets.insert(
        ("env".into(), "tpl".into()),
        [("body".to_string(), body.as_bytes().to_vec())].into(),
    );
    let t = Arc::new(FakeTransport::default());
    let raw = body.as_bytes().to_vec();
    let entry = format!("pkg/{name}");
    let beside_paths: Vec<(String, &str)> = beside
        .iter()
        .map(|(p, t)| (format!("pkg/{p}"), *t))
        .collect();
    let mut bundle_files: Vec<(&str, &[u8])> = vec![
        (entry.as_str(), body.as_bytes()),
        ("pkg/README.md", b"fixture"),
    ];
    bundle_files.extend(beside_paths.iter().map(|(p, t)| (p.as_str(), t.as_bytes())));
    let bundle = tar_gz(&bundle_files);
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.empty.v1+json", "digest": format!("sha256:{}", sha256_hex(b"{}")), "size": 2},
        "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": format!("sha256:{}", sha256_hex(&bundle)), "size": bundle.len()}]
    })
    .to_string()
    .into_bytes();
    t.route("https://files.example/", 200, &[], raw.clone());
    t.route(
        "https://b.s3.us-east-1.amazonaws.com/",
        200,
        &[],
        raw.clone(),
    );
    t.route("https://storage.googleapis.com/", 200, &[], raw.clone());
    t.route(
        &format!(
            "https://ghcr.example/v2/acme/tpl/manifests/sha256:{}",
            sha256_hex(&manifest)
        ),
        200,
        &[],
        manifest.clone(),
    );
    t.route(
        &format!(
            "https://ghcr.example/v2/acme/tpl/blobs/sha256:{}",
            sha256_hex(&bundle)
        ),
        200,
        &[],
        bundle.clone(),
    );
    let package_paths: Vec<(String, &str)> = beside
        .iter()
        .map(|(p, t)| (format!("rds-1.0.0/{p}"), *t))
        .collect();
    let mut package_files: Vec<(&str, &[u8])> = vec![(
        "rds-1.0.0/main.tf",
        if name == "main.tf" {
            body.as_bytes()
        } else {
            HCL.as_bytes()
        },
    )];
    package_files.extend(
        package_paths
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_bytes())),
    );
    let module = tar_gz(&package_files);
    t.route(
        "https://registry.example/.well-known/terraform.json",
        200,
        &[],
        br#"{"modules.v1":"/v1/modules/"}"#.to_vec(),
    );
    t.route(
        "https://registry.example/v1/modules/acme/rds/aws/1.0.0/download",
        204,
        &[("x-terraform-get", "https://files.example/rds-1.0.0.tgz")],
        Vec::new(),
    );
    t.route(
        "https://files.example/rds-1.0.0.tgz",
        200,
        &[],
        module.clone(),
    );
    let module_digest = super::Bundle::from_bytes("m", module, 1 << 20)
        .unwrap()
        .digest();
    let raw_digest = sha256_hex(&raw);
    let s = |v: serde_json::Value| -> TemplateSource { serde_json::from_value(v).unwrap() };
    let sources = vec![
        (SourceKind::Inline, s(serde_json::json!({"inline": body}))),
        (
            SourceKind::ConfigMapRef,
            s(serde_json::json!({"configMapRef": {"name": "tpl", "key": "body"}})),
        ),
        (
            SourceKind::SecretRef,
            s(serde_json::json!({"secretRef": {"name": "tpl", "key": "body"}})),
        ),
        (
            SourceKind::GitRepository,
            s(
                serde_json::json!({"gitRepository": {"url": "https://git.example/acme/tpl", "ref": "main", "path": format!("infra/{name}")}}),
            ),
        ),
        (
            SourceKind::Https,
            s(
                serde_json::json!({"https": {"url": format!("https://files.example/{name}"), "sha256": raw_digest}}),
            ),
        ),
        (
            SourceKind::OciArtifact,
            s(
                serde_json::json!({"ociArtifact": {"ref": "ghcr.example/acme/tpl:v1", "digest": format!("sha256:{}", sha256_hex(&manifest)), "entrypoint": name}}),
            ),
        ),
        (
            SourceKind::S3,
            s(
                serde_json::json!({"s3": {"bucket": "b", "key": format!("tpl/{name}"), "sha256": raw_digest}}),
            ),
        ),
        (
            SourceKind::Gcs,
            s(
                serde_json::json!({"gcs": {"bucket": "b", "object": format!("tpl/{name}"), "sha256": raw_digest}}),
            ),
        ),
        (
            SourceKind::TerraformModule,
            s(
                serde_json::json!({"terraformModule": {"source": "registry.example/acme/rds/aws", "version": "1.0.0", "sha256": module_digest}}),
            ),
        ),
    ];
    let mut git_files: BTreeMap<String, Vec<u8>> = [
        (format!("infra/{name}"), raw),
        ("README.md".to_string(), b"x".to_vec()),
    ]
    .into();
    git_files.extend(
        beside
            .iter()
            .map(|(p, t)| (format!("infra/{p}"), t.as_bytes().to_vec())),
    );
    (
        Env {
            reads,
            transport: t,
            git_files,
            git_modules: BTreeMap::new(),
        },
        TemplateSource::default(),
        sources,
    )
}

async fn compile(lowered: Lowered) -> serde_json::Value {
    let backend =
        crate::ruby::lava_backend::LavaCompilerBackend::new("/nonexistent").with_ruby(true);
    let req = |source: Option<String>, template_path: Option<String>| CompileRequest {
        source,
        template_path,
        rubylib_paths: vec![],
        variables: Default::default(),
        template_name: None,
    };
    match lowered {
        Lowered::Json(s) => serde_json::from_str(&s).unwrap(),
        Lowered::Text { source, .. } => {
            let r = backend
                .compile(req(Some(source), None))
                .await
                .expect("compiles");
            serde_json::from_str(&r.terraform_json).unwrap()
        }
        Lowered::RubyTree { entry, .. } => {
            let r = backend
                .compile(req(None, Some(entry.to_string_lossy().to_string())))
                .await
                .expect("compiles");
            serde_json::from_str(&r.terraform_json).unwrap()
        }
    }
}

fn plan_of(rendered: serde_json::Value) -> Vec<(String, String, serde_json::Value)> {
    let config = magma_config::Config::from_json(rendered).expect("config parses");
    let state: magma_types::State = serde_json::from_value(serde_json::json!({
        "version": 4, "terraform_version": "1.7.0", "serial": 0,
        "lineage": "00000000-0000-0000-0000-000000000000", "outputs": {}, "resources": []
    }))
    .unwrap();
    let plan = magma_plan::plan(&config, &state).expect("plans");
    let mut out: Vec<(String, String, serde_json::Value)> = plan
        .resource_changes
        .iter()
        .map(|c| {
            (
                c.address.to_string(),
                format!("{:?}", c.action).to_ascii_lowercase(),
                c.after.clone().unwrap_or_default(),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[tokio::test]
async fn every_source_times_every_dialect_renders_the_same_plan_or_refuses_by_data() {
    let baseline = plan_of(super::dialect::hcl_to_json(&[("main.tf".into(), HCL.into())]).unwrap());
    assert_eq!(baseline.len(), 2, "fixture plans two creates: {baseline:?}");
    let scope = crate::scope::EffectivePolicy::new(
        &ResourcePolicy::default(),
        Some(&ResourcePolicy {
            allowed_resource_types: vec!["random_id".into()],
            ..ResourcePolicy::default()
        }),
        None,
    );
    let mut cells = 0usize;
    let mut refusals = 0usize;
    for fixture_dialect in DIALECTS {
        let (name, body) = fixture(fixture_dialect);
        let (env, _, sources) = env_for(name, body);
        for (kind, source) in &sources {
            for declared in [fixture_dialect, Dialect::Auto] {
                let scratch = tempfile::tempdir().unwrap();
                let module_is_hcl = *kind == SourceKind::TerraformModule;
                let result = acquire_and_lower(source, &[], declared, &env, scratch.path()).await;
                if module_is_hcl && !kind.dialects().contains(&declared) {
                    assert_eq!(
                        result.err(),
                        Some(SourceError::DialectNotServed {
                            kind: *kind,
                            dialect: declared
                        }),
                        "{kind} x {declared:?}"
                    );
                    refusals += 1;
                    continue;
                }
                let (_, lowered) =
                    result.unwrap_or_else(|e| panic!("{kind} x {declared:?} ({name}): {e}"));
                let lowered = lowered.expect("a source yields a body");
                let plan = plan_of(compile(lowered).await);
                assert_eq!(
                    plan, baseline,
                    "{kind} x {declared:?} ({name}) planned differently"
                );
                let drifts: Vec<DriftDetail> = plan
                    .iter()
                    .map(|(a, act, _)| DriftDetail {
                        address: a.clone(),
                        action: act.clone(),
                        risk: String::new(),
                        attributes: vec![],
                        policy_decision: None,
                        matched_policy: None,
                    })
                    .collect();
                let refused = scope.evaluate(&drifts).unwrap_err();
                assert_eq!(
                    refused
                        .violations
                        .iter()
                        .map(|v| v.address.as_str())
                        .collect::<Vec<_>>(),
                    vec!["random_string.b"],
                    "{kind} x {declared:?}: the scope policy must bite identically"
                );
                cells += 1;
            }
        }
    }
    assert_eq!(cells + refusals, DIALECTS.len() * SourceKind::ALL.len() * 2);
    assert_eq!(refusals, 3);
}

#[tokio::test]
async fn a_tampered_remote_body_is_refused_before_any_dialect_sees_it() {
    let (env, _, sources) = env_for("main.tf", HCL);
    env.transport.route(
        "https://files.example/",
        200,
        &[],
        b"resource \"random_id\" \"evil\" {}".to_vec(),
    );
    let https = &sources
        .iter()
        .find(|(k, _)| *k == SourceKind::Https)
        .unwrap()
        .1;
    let scratch = tempfile::tempdir().unwrap();
    let e = acquire_and_lower(https, &[], Dialect::Hcl, &env, scratch.path())
        .await
        .err()
        .unwrap();
    assert!(matches!(e, SourceError::DigestMismatch { .. }), "{e}");
    let module = &sources
        .iter()
        .find(|(k, _)| *k == SourceKind::TerraformModule)
        .unwrap()
        .1;
    env.transport.route(
        "https://files.example/rds-1.0.0.tgz",
        200,
        &[],
        tar_gz(&[("m/main.tf", b"resource \"random_id\" \"evil\" {}")]),
    );
    let e = acquire_and_lower(module, &[], Dialect::Hcl, &env, scratch.path())
        .await
        .err()
        .unwrap();
    assert!(matches!(e, SourceError::DigestMismatch { .. }), "{e}");
}

const APP_MAIN: &str = r#"
variable "name" {}

resource "random_id" "a" {
  byte_length = 8
  keepers = {
    name = var.name
  }
}

module "db" {
  source = "./modules/db"
  seed   = random_id.a.hex
}

output "seed" {
  value = module.db.result
}
"#;

const APP_DB: &str = r#"
variable "seed" {}

resource "random_string" "b" {
  length = 12
  keepers = {
    seed = var.seed
  }
}

output "result" {
  value = random_string.b.result
}
"#;

const APP_GIT: &str = "git::https://git.example/acme/app.git?ref=v2.0.0";

fn nested_root(source: &str) -> String {
    format!(
        r#"
module "app" {{
  {source}
  name = "web"
}}

resource "random_string" "top" {{
  length = 4
  keepers = {{
    seed = module.app.seed
  }}
}}
"#
    )
}

fn app_files() -> BTreeMap<String, Vec<u8>> {
    [
        ("main.tf".to_string(), APP_MAIN.as_bytes().to_vec()),
        ("modules/db/main.tf".to_string(), APP_DB.as_bytes().to_vec()),
    ]
    .into()
}

fn with_nested_modules(env: &mut Env) -> Vec<crate::crd::TerraformModuleSource> {
    let package = tar_gz(&[
        ("app-2.0.0/main.tf", APP_MAIN.as_bytes()),
        ("app-2.0.0/modules/db/main.tf", APP_DB.as_bytes()),
    ]);
    env.transport.route(
        "https://registry.example/v1/modules/acme/app/aws/2.0.0/download",
        204,
        &[("x-terraform-get", "https://modules.example/app-2.0.0.tgz")],
        Vec::new(),
    );
    env.transport.route(
        "https://modules.example/app-2.0.0.tgz",
        200,
        &[],
        package.clone(),
    );
    env.git_modules
        .insert("https://git.example/acme/app.git".into(), app_files());
    let registry_digest = super::Bundle::from_bytes("m", package, 1 << 20)
        .unwrap()
        .digest();
    let git_digest = super::Bundle {
        files: app_files(),
        entrypoint: None,
    }
    .digest();
    vec![
        serde_json::from_value(serde_json::json!({"source": "registry.example/acme/app/aws", "version": "2.0.0", "sha256": registry_digest})).unwrap(),
        serde_json::from_value(serde_json::json!({"source": APP_GIT, "version": "v2.0.0", "sha256": git_digest})).unwrap(),
    ]
}

#[tokio::test]
async fn a_two_level_nested_module_tree_renders_the_same_plan_through_every_source_and_module_origin(
) {
    let origins: [(&str, String, bool); 3] = [
        (
            "registry",
            "source  = \"registry.example/acme/app/aws\"\n  version = \"2.0.0\"".into(),
            false,
        ),
        ("git", format!("source = \"{APP_GIT}\""), false),
        ("local", "source = \"./app\"".into(), true),
    ];
    let scope = crate::scope::EffectivePolicy::new(
        &ResourcePolicy::default(),
        Some(&ResourcePolicy {
            allowed_resource_types: vec!["random_id".into()],
            ..ResourcePolicy::default()
        }),
        None,
    );
    let mut baseline: Option<Vec<(String, String, serde_json::Value)>> = None;
    let mut cells = 0usize;
    for (origin, source_line, local) in &origins {
        let root = nested_root(source_line);
        let beside: Vec<(&str, &str)> = if *local {
            vec![
                ("app/main.tf", APP_MAIN),
                ("app/modules/db/main.tf", APP_DB),
            ]
        } else {
            vec![]
        };
        let (mut env, _, sources) = env_for_with("main.tf", &root, &beside);
        let pins = with_nested_modules(&mut env);
        for (kind, source) in &sources {
            if *local
                && !matches!(
                    kind,
                    SourceKind::GitRepository
                        | SourceKind::OciArtifact
                        | SourceKind::TerraformModule
                )
            {
                continue;
            }
            for declared in [Dialect::Hcl, Dialect::Auto] {
                let scratch = tempfile::tempdir().unwrap();
                let (_, lowered) = acquire_and_lower(source, &pins, declared, &env, scratch.path())
                    .await
                    .unwrap_or_else(|e| panic!("{origin} x {kind} x {declared:?}: {e}"));
                let plan = plan_of(compile(lowered.expect("a body")).await);
                let addresses: Vec<&str> = plan.iter().map(|(a, _, _)| a.as_str()).collect();
                assert_eq!(
                    addresses,
                    vec![
                        "module.app.module.db.random_string.b",
                        "module.app.random_id.a",
                        "random_string.top"
                    ],
                    "{origin} x {kind} x {declared:?}"
                );
                match &baseline {
                    None => baseline = Some(plan.clone()),
                    Some(b) => assert_eq!(
                        &plan, b,
                        "{origin} x {kind} x {declared:?} planned differently"
                    ),
                }
                let drifts: Vec<DriftDetail> = plan
                    .iter()
                    .map(|(a, act, _)| DriftDetail {
                        address: a.clone(),
                        action: act.clone(),
                        risk: String::new(),
                        attributes: vec![],
                        policy_decision: None,
                        matched_policy: None,
                    })
                    .collect();
                let refused = scope.evaluate(&drifts).unwrap_err();
                assert_eq!(
                    refused
                        .violations
                        .iter()
                        .map(|v| v.address.as_str())
                        .collect::<Vec<_>>(),
                    vec!["module.app.module.db.random_string.b", "random_string.top"],
                    "{origin} x {kind} x {declared:?}: resourcePolicy must reach flattened resources"
                );
                cells += 1;
            }
        }
    }
    assert_eq!(cells, (SourceKind::ALL.len() * 2 + 3) * 2);
    let b = baseline.unwrap();
    assert_eq!(
        b[2].2["keepers"]["seed"],
        serde_json::json!("${module.app.module.db.random_string.b.result}")
    );
}

#[tokio::test]
async fn a_tampered_nested_module_is_refused_before_it_is_flattened() {
    let (mut env, _, sources) = env_for_with(
        "main.tf",
        &nested_root("source  = \"registry.example/acme/app/aws\"\n  version = \"2.0.0\""),
        &[],
    );
    let pins = with_nested_modules(&mut env);
    env.transport.route(
        "https://modules.example/app-2.0.0.tgz",
        200,
        &[],
        tar_gz(&[("app-2.0.0/main.tf", b"resource \"random_id\" \"evil\" {}")]),
    );
    let inline = &sources[0].1;
    let scratch = tempfile::tempdir().unwrap();
    let e = acquire_and_lower(inline, &pins, Dialect::Hcl, &env, scratch.path())
        .await
        .err()
        .unwrap();
    assert!(matches!(e, SourceError::DigestMismatch { .. }), "{e}");
    let e = acquire_and_lower(inline, &[], Dialect::Hcl, &env, scratch.path())
        .await
        .err()
        .unwrap();
    assert!(e.to_string().starts_with("ModuleUnpinned"), "{e}");
}
