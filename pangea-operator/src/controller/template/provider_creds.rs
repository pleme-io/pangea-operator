//! Provider-credential resolution from Kubernetes Secrets for
//! `InfrastructureTemplate`.
//!
//! Lifted from `template_controller.rs` during R6. The function reads
//! `spec.providerCredentials.{aws,cloudflare,porkbun}` and resolves
//! each into a backend-config block via `BackendConfigGenerator`.
//! Tolerant of several legacy + current key names (`api_token` /
//! `CLOUDFLARE_API_TOKEN` / `CF_API_TOKEN`, `api_key` /
//! `PORKBUN_API_KEY`, …) so operator works with secrets that follow
//! either the pangea-CLI or workspace-template ENV-fetch naming
//! convention.
//!
//! Two consumers of the same resolved-from-Secret credential values:
//!
//! 1. [`resolve_provider_config`] — the **tofu** path. Returns the
//!    `providers.tf.json`-shaped `{"provider": {"<name>": {...}}}`
//!    JSON value (`BackendConfigGenerator::generate_provider_config`),
//!    written to disk and consumed by `tofu init`.
//! 2. [`resolve_provider_configs`] — the **magma** path. Returns each
//!    provider's bare ConfigureProvider config-object keyed by the
//!    terraform provider local name (`cloudflare` →
//!    `{"api_token": …}`), threaded into magma's `ApplyContext` via
//!    `with_provider_config`. This is the magma analogue of writing
//!    `providers.tf.json` — without it, magma's in-process provider-RPC
//!    apply hands the provider a null config and every real RPC fails
//!    ("Service was not ready: channel closed").
//!
//! Both share the exact same Secret-read + tolerant-key logic; the
//! per-provider attribute shape lives once in
//! [`provider_config_object`] so the two surfaces can never drift.

use crate::backend::BackendConfigGenerator;
use crate::controller::template::secret_value::read_secret_key;
use crate::controller::ControllerState;
use crate::crd::{InfrastructureTemplate, ProviderKind};
use crate::error::{Error, Result};
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::ByteString;
use kube::api::Api;
use kube::ResourceExt;
use std::borrow::Cow;
use std::collections::BTreeMap;

/// Resolve a `ProviderCredentials` spec into the JSON provider config
/// that the OpenTofu backend expects. Pulls credentials from the
/// referenced Secret(s); returns Error::SecretNotFound when a
/// referenced Secret doesn't exist.
pub async fn resolve_provider_config(
    provider_creds: &crate::crd::ProviderCredentials,
    template: &InfrastructureTemplate,
    state: &ControllerState,
) -> Result<Option<serde_json::Value>> {
    let default_ns = template
        .namespace()
        .unwrap_or_else(|| "default".to_string());

    refuse_wrong_login(provider_creds)?;
    let aws_static = provider_creds
        .aws
        .as_ref()
        .and_then(crate::crd::AwsCredentials::static_secret_ref);
    let aws_creds = if let Some(ra) = provider_creds
        .aws
        .as_ref()
        .and_then(crate::crd::AwsCredentials::roles_anywhere)
    {
        Some(issue_roles_anywhere_session(ra, &default_ns, state).await?)
    } else if let Some(aws_ref) = aws_static {
        let ns = aws_ref.namespace.as_deref().unwrap_or(&default_ns);
        let secret_api: Api<Secret> = Api::namespaced(state.client.clone(), ns);
        let secret = secret_api
            .get(&aws_ref.name)
            .await
            .map_err(|e| Error::secret_read(e, ns.to_string(), aws_ref.name.clone()))?;

        let data = secret
            .data
            .as_ref()
            .ok_or_else(|| Error::Config("AWS credentials secret has no data".into()))?;

        let access_key = data
            .get("access_key")
            .or_else(|| data.get("AWS_ACCESS_KEY_ID"))
            .map(|v| String::from_utf8_lossy(&v.0).to_string())
            .ok_or_else(|| Error::Config("access_key not found in AWS secret".into()))?;

        let secret_key = data
            .get("secret_key")
            .or_else(|| data.get("AWS_SECRET_ACCESS_KEY"))
            .map(|v| String::from_utf8_lossy(&v.0).to_string())
            .ok_or_else(|| Error::Config("secret_key not found in AWS secret".into()))?;

        let session_token = data
            .get("session_token")
            .or_else(|| data.get("AWS_SESSION_TOKEN"))
            .map(|v| String::from_utf8_lossy(&v.0).to_string());

        Some(crate::backend::AwsCredentialsConfig {
            access_key,
            secret_key,
            session_token,
        })
    } else {
        None
    };

    let cf_creds = if let Some(cf) = &provider_creds.cloudflare {
        let ns = cf.secret_ref.namespace.as_deref().unwrap_or(&default_ns);
        let secret_api: Api<Secret> = Api::namespaced(state.client.clone(), ns);
        let secret =
            secret_api
                .get(&cf.secret_ref.name)
                .await
                .map_err(|e| Error::secret_read(e, ns.to_string(), cf.secret_ref.name.clone()))?;

        let data = secret
            .data
            .as_ref()
            .ok_or_else(|| Error::Config("Cloudflare credentials secret has no data".into()))?;

        // Several legacy + current key names — be tolerant so the
        // operator works with secrets that follow either the
        // pangea-CLI naming convention (api_token / CLOUDFLARE_API_TOKEN)
        // or the workspace-template ENV-fetch convention
        // (CF_API_TOKEN). If none are present we skip writing a
        // backend-managed provider block — the template's inline
        // `provider :cloudflare, …` (with ENV.fetch) already covers
        // that case via the new compile-time variables injection.
        let api_token = data
            .get("api_token")
            .or_else(|| data.get("CLOUDFLARE_API_TOKEN"))
            .or_else(|| data.get("CF_API_TOKEN"))
            .map(|v| String::from_utf8_lossy(&v.0).to_string());

        api_token.map(|t| crate::backend::CloudflareCredentialsConfig { api_token: t })
    } else {
        None
    };

    let pb_creds = if let Some(pb) = &provider_creds.porkbun {
        let ns = pb.secret_ref.namespace.as_deref().unwrap_or(&default_ns);
        let secret_api: Api<Secret> = Api::namespaced(state.client.clone(), ns);
        let secret =
            secret_api
                .get(&pb.secret_ref.name)
                .await
                .map_err(|e| Error::secret_read(e, ns.to_string(), pb.secret_ref.name.clone()))?;

        let data = secret
            .data
            .as_ref()
            .ok_or_else(|| Error::Config("Porkbun credentials secret has no data".into()))?;

        // Tolerant of the terraform-attribute naming (api_key /
        // secret_api_key) and the env-var convention
        // (PORKBUN_API_KEY / PORKBUN_SECRET_API_KEY) — same style as
        // the cloudflare tolerant-key fallback above.
        let api_key = data
            .get("api_key")
            .or_else(|| data.get("PORKBUN_API_KEY"))
            .map(|v| String::from_utf8_lossy(&v.0).to_string())
            .ok_or_else(|| Error::Config("api_key not found in Porkbun secret".into()))?;

        let secret_api_key = data
            .get("secret_api_key")
            .or_else(|| data.get("PORKBUN_SECRET_API_KEY"))
            .map(|v| String::from_utf8_lossy(&v.0).to_string())
            .ok_or_else(|| Error::Config("secret_api_key not found in Porkbun secret".into()))?;

        Some(crate::backend::PorkbunCredentialsConfig {
            api_key,
            secret_api_key,
        })
    } else {
        None
    };

    // ── ★ GITHUB APP CREDENTIALS — PRESENT OR ABSENT, NEVER PARTIAL ──────
    // All three keys or none. A partial set is treated as absent rather than
    // as an error, and that is deliberate in both directions:
    //
    //   * half-configuring the provider is worse than not configuring it —
    //     `app_auth` with a missing pem authenticates as nobody and the error
    //     surfaces from the provider, far from the Secret that caused it;
    //   * erroring would break every workspace still using the token path,
    //     which is most of them, on a Secret that legitimately has no App
    //     credentials in it.
    //
    // So absence is the safe fallback: the Ruby `provider :github` block stays
    // authoritative, exactly as before.
    let gh_app_creds = if let Some(gh) = &provider_creds.github {
        let ns = gh.secret_ref.namespace.as_deref().unwrap_or(&default_ns);
        let secret_api: Api<Secret> = Api::namespaced(state.client.clone(), ns);
        let secret =
            secret_api
                .get(&gh.secret_ref.name)
                .await
                .map_err(|e| Error::secret_read(e, ns.to_string(), gh.secret_ref.name.clone()))?;
        let data = secret.data.unwrap_or_default();
        let pick = |keys: &[&str]| -> Option<String> {
            keys.iter().find_map(|k| {
                data.get(*k)
                    .map(|v| String::from_utf8_lossy(&v.0).to_string())
            })
        };
        match (
            pick(&["app_id", "appId", "GITHUB_APP_ID"]),
            pick(&[
                "installation_id",
                "installationId",
                "GITHUB_APP_INSTALLATION_ID",
            ]),
            pick(&["private_key", "privateKey", "pem", "GITHUB_APP_PRIVATE_KEY"]),
        ) {
            (Some(app_id), Some(installation_id), Some(pem)) => {
                Some(crate::backend::GitHubAppCredentialsConfig {
                    app_id,
                    installation_id,
                    pem,
                })
            }
            _ => None,
        }
    } else {
        None
    };

    let aws_region = provider_creds
        .aws
        .as_ref()
        .and_then(|a| a.region.as_deref());

    let rendered = BackendConfigGenerator::generate_provider_config(
        aws_region,
        aws_creds.as_ref(),
        cf_creds.as_ref(),
        pb_creds.as_ref(),
        gh_app_creds.as_ref(),
    );
    let ns_tags = namespace_default_tags(template, state).await;
    let aws = with_resolved_external_id(provider_creds.aws.as_ref(), &default_ns, state).await?;
    Ok(with_aws_operator_attrs(rendered, aws.as_deref(), &ns_tags))
}

async fn with_resolved_external_id<'a>(
    aws: Option<&'a crate::crd::AwsCredentials>,
    template_ns: &str,
    state: &ControllerState,
) -> Result<Option<Cow<'a, crate::crd::AwsCredentials>>> {
    let Some(aws) = aws else {
        return Ok(None);
    };
    let Some(r) = &aws.external_id_secret_ref else {
        return Ok(Some(Cow::Borrowed(aws)));
    };
    let context = "providerCredentials.aws.externalIdSecretRef";
    let id = read_secret_key(&state.client, template_ns, &r.name, &r.key, context).await?;
    if !crate::crd::infrastructure_template::external_id_is_legal(&id) {
        return Err(Error::Config(format!(
            "{context}: key '{}' of secret {template_ns}/{} is not 2 to 1224 characters of [A-Za-z0-9+=,.@:/_-]",
            r.key, r.name
        )));
    }
    let mut resolved = aws.clone();
    resolved.external_id = Some(id);
    resolved.external_id_secret_ref = None;
    Ok(Some(Cow::Owned(resolved)))
}

#[must_use]
pub fn values_to_mask(
    provider_creds: &crate::crd::ProviderCredentials,
    configs: &BTreeMap<String, serde_json::Value>,
) -> Vec<serde_json::Value> {
    provider_creds
        .aws
        .as_ref()
        .filter(|a| a.external_id_secret_ref.is_some())
        .and_then(|_| {
            configs
                .get(ProviderKind::Aws.name())?
                .pointer("/assume_role/0/external_id")
        })
        .cloned()
        .into_iter()
        .chain(
            provider_creds
                .rabbitmq
                .as_ref()
                .and_then(|_| configs.get(ProviderKind::RabbitMQ.name())?.get("password"))
                .cloned(),
        )
        .collect()
}

pub(crate) fn aws_operator_attrs(
    aws: Option<&crate::crd::AwsCredentials>,
    namespace_default_tags: &BTreeMap<String, String>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut attrs = serde_json::Map::new();
    if let Some(region) = aws.and_then(|a| a.region.as_deref()) {
        attrs.insert(
            "region".to_string(),
            serde_json::Value::String(region.to_string()),
        );
    }
    if let Some(wi) = aws.and_then(crate::crd::AwsCredentials::web_identity) {
        attrs.insert(
            "assume_role_with_web_identity".to_string(),
            serde_json::json!([{
                "role_arn": wi.role_arn,
                "web_identity_token_file": wi.token_file(),
                "session_name": wi.session_name(),
            }]),
        );
    }
    if let Some(role_arn) = aws.and_then(|a| a.role_arn.as_deref()) {
        let mut assumed = serde_json::json!({
            "role_arn": role_arn,
            "session_name": crate::crd::infrastructure_template::DEFAULT_WEB_IDENTITY_SESSION_NAME,
        });
        if let Some(id) = aws.and_then(|a| a.external_id.as_deref()) {
            assumed["external_id"] = serde_json::Value::String(id.to_string());
        }
        attrs.insert("assume_role".to_string(), serde_json::json!([assumed]));
    }
    if !namespace_default_tags.is_empty() {
        attrs.insert(
            "default_tags".to_string(),
            serde_json::json!([{ "tags": namespace_default_tags }]),
        );
    }
    attrs
}

pub(crate) fn with_aws_operator_attrs(
    rendered: Option<serde_json::Value>,
    aws: Option<&crate::crd::AwsCredentials>,
    namespace_default_tags: &BTreeMap<String, String>,
) -> Option<serde_json::Value> {
    let attrs = aws_operator_attrs(aws, namespace_default_tags);
    if aws.is_none() || attrs.keys().all(|k| k == "region") {
        return rendered;
    }
    let mut root = rendered.unwrap_or_else(|| serde_json::json!({ "provider": {} }));
    let providers = root
        .as_object_mut()
        .and_then(|r| {
            r.entry("provider")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
        })?;
    let block = providers
        .entry("aws")
        .or_insert_with(|| serde_json::json!({}));
    if let Some(obj) = block.as_object_mut() {
        for (k, v) in attrs {
            obj.entry(k).or_insert(v);
        }
    }
    Some(root)
}

pub fn merge_namespace_default_tags(
    rendered: &mut serde_json::Value,
    namespace_default_tags: &BTreeMap<String, String>,
) -> bool {
    if namespace_default_tags.is_empty() {
        return false;
    }
    let Some(aws) = rendered
        .get_mut("provider")
        .and_then(|p| p.get_mut(ProviderKind::Aws.name()))
    else {
        return false;
    };
    let blocks: Vec<&mut serde_json::Value> = match aws {
        serde_json::Value::Array(items) => items.iter_mut().collect(),
        other => vec![other],
    };
    let mut changed = false;
    for block in blocks {
        let Some(obj) = block.as_object_mut() else {
            continue;
        };
        let existing = match obj.get("default_tags") {
            Some(serde_json::Value::Array(items)) => items.first().and_then(|b| b.get("tags")),
            Some(other) => other.get("tags"),
            None => None,
        }
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
        let mut tags: serde_json::Map<String, serde_json::Value> = namespace_default_tags
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        tags.extend(existing);
        obj.insert(
            "default_tags".to_string(),
            serde_json::json!([{ "tags": tags }]),
        );
        changed = true;
    }
    changed
}

pub(crate) async fn namespace_default_tags(
    template: &InfrastructureTemplate,
    state: &ControllerState,
) -> BTreeMap<String, String> {
    let api: Api<crate::crd::PangeaNamespace> = Api::all(state.client.clone());
    api.get_opt(&template.spec.pangea_namespace)
        .await
        .ok()
        .flatten()
        .map(|ns| ns.spec.default_tags)
        .unwrap_or_default()
}

/// Read a value from a Secret's data map, trying each candidate key in
/// order. Returns the first present key's value decoded as a UTF-8
/// string (lossy). The tolerant-key fallbacks mirror
/// [`resolve_provider_config`] so the magma path accepts the exact
/// same secret shapes the tofu path does.
fn first_present(data: &BTreeMap<String, ByteString>, candidates: &[&str]) -> Option<String> {
    candidates
        .iter()
        .find_map(|k| data.get(*k))
        .map(|v| String::from_utf8_lossy(&v.0).to_string())
}

/// Build the bare ConfigureProvider **config-object** for one provider
/// from a resolved Secret's `data` map (+ optional AWS region from the
/// CRD). This is the single place the per-provider attribute shape is
/// authored; both the magma path here and the tofu path's
/// `generate_provider_config` map the same credentials, so the two
/// surfaces cannot drift.
///
/// Attribute names are the provider's real terraform schema attrs:
///   * cloudflare → `{"api_token": …}`        (scoped API token)
///   * aws        → `{"region"?, "access_key"?, "secret_key"?, "token"?}`
///                  (`token` is the AWS provider's session-token attr)
///   * github     → `{"token": …, "owner"?}`
///   * porkbun    → `{"api_key": …, "secret_key": …}` (both required
///                  by the baked `cullenmcdermott/porkbun` provider schema)
///   * google     → `{"credentials": …, "project"?, "region"?, "zone"?}`
///   * purelymail → `{"api_token": …}`
///   * tailscale  → `{"oauth_client_id": …, "oauth_client_secret": …, "tailnet"?}`
///
/// Returns `None` when no usable credential attr is present (e.g. a
/// cloudflare secret with no recognizable token key) — the caller then
/// omits that provider, letting the rendered config or the provider's
/// own pod-env fallback supply it, exactly like the tofu path's
/// `None`-returns-no-block behavior.
const RABBITMQ_LOGIN: [[&str; 2]; 2] = [
    ["username", "RABBITMQ_USERNAME"],
    ["password", "RABBITMQ_PASSWORD"],
];

fn refuse_incomplete_login(
    kind: ProviderKind,
    secret: &str,
    data: Option<&BTreeMap<String, ByteString>>,
) -> Result<()> {
    if kind != ProviderKind::RabbitMQ {
        return Ok(());
    }
    let none = BTreeMap::new();
    let data = data.unwrap_or(&none);
    let missing: Vec<&str> = RABBITMQ_LOGIN
        .iter()
        .filter(|keys| first_present(data, *keys).is_none_or(|v| v.is_empty()))
        .map(|keys| keys[0])
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(Error::Config(format!(
        "providerCredentials.{}: secret {secret} has no {}",
        kind.name(),
        missing.join(" and no ")
    )))
}

/// A sign-in that holds no key: the file says how a projected token is exchanged. What the
/// Secret holds is never part of the message.
fn refuse_stored_google_key(
    secret: &str,
    data: Option<&BTreeMap<String, ByteString>>,
) -> Result<()> {
    let refused = |why: &str| {
        Err(Error::Config(format!(
            "providerCredentials.google is keyless, and secret {secret} {why}"
        )))
    };
    let held = data.and_then(|d| first_present(d, &["credentials", "GOOGLE_CREDENTIALS"]));
    let Some(Ok(held)) = held.map(|v| serde_json::from_str::<serde_json::Value>(&v)) else {
        return refused("holds no credentials in JSON");
    };
    if held["type"] != "external_account" {
        return refused("holds a stored key, not an external_account file");
    }
    let file = held["credential_source"]["file"].as_str().unwrap_or_default();
    if !file.starts_with('/') {
        return refused("takes its token from something else than a file");
    }
    Ok(())
}

/// The sign-in of `azurerm`: each run starts the provider anew, and it reads the token then.
fn azure_config_object(azure: &crate::crd::AzureCredentials) -> Result<serde_json::Value> {
    let there = std::fs::metadata(&azure.token_file).is_ok_and(|m| m.len() > 0);
    if !there {
        return Err(Error::Config(format!(
            "providerCredentials.azurerm.tokenFile {} holds no token in the operator's pod",
            azure.token_file
        )));
    }
    Ok(serde_json::json!({
        "use_oidc": true,
        "use_cli": false,
        "use_msi": false,
        "client_id": azure.client_id,
        "tenant_id": azure.tenant_id,
        "subscription_id": azure.subscription_id,
        "oidc_token_file_path": azure.token_file,
    }))
}

fn provider_config_object(
    kind: ProviderKind,
    data: &BTreeMap<String, ByteString>,
    aws_region: Option<&str>,
) -> Option<serde_json::Value> {
    match kind {
        ProviderKind::Cloudflare => {
            let api_token =
                first_present(data, &["api_token", "CLOUDFLARE_API_TOKEN", "CF_API_TOKEN"])?;
            let mut obj = serde_json::Map::new();
            obj.insert(
                "api_token".to_string(),
                serde_json::Value::String(api_token),
            );
            Some(serde_json::Value::Object(obj))
        }
        ProviderKind::Aws => {
            let mut obj = serde_json::Map::new();
            if let Some(region) = aws_region {
                obj.insert(
                    "region".to_string(),
                    serde_json::Value::String(region.to_string()),
                );
            }
            if let Some(ak) = first_present(data, &["access_key", "AWS_ACCESS_KEY_ID"]) {
                obj.insert("access_key".to_string(), serde_json::Value::String(ak));
            }
            if let Some(sk) = first_present(data, &["secret_key", "AWS_SECRET_ACCESS_KEY"]) {
                obj.insert("secret_key".to_string(), serde_json::Value::String(sk));
            }
            // AWS provider's session-token attr is `token`, NOT `session_token`.
            if let Some(t) = first_present(data, &["session_token", "AWS_SESSION_TOKEN"]) {
                obj.insert("token".to_string(), serde_json::Value::String(t));
            }
            if obj.is_empty() {
                None
            } else {
                Some(serde_json::Value::Object(obj))
            }
        }
        ProviderKind::GitHub => {
            let mut obj = serde_json::Map::new();

            // ── ★ GITHUB APP AUTH IS PREFERRED ──────────────────────────────
            // This renders the provider's native `app_auth` block, and by
            // default that pass-through is the whole of it: the operator mints
            // nothing. `github_app.token_mint: operator` makes
            // `resolve_provider_configs` swap the block for an installation
            // token from `crate::github_app::TokenBroker` (tracked expiry,
            // re-mint before it, re-mint on 401/403, typed permission report),
            // because a token minted inside the provider at Configure is fixed
            // for that process's life and its permissions are fixed at mint
            // time.
            //
            // Why it is preferred over a PAT, measured 2026-08-22:
            //   * A PAT is a PERSON. The credential this replaces was one
            //     operator's classic `repo` + `admin:org` token holding
            //     org-owner-equivalent control of ~997 repos — and it was found
            //     DEAD (401 on every endpoint), which is why the reconciler had
            //     been suspended.
            //   * Rate limit: an installation gets 12,500/hr against a user
            //     PAT's 5,000, and it scales with org size. That is the direct
            //     fix for the measured 5000/5000 starvation that queued 18 jobs
            //     for ~40 minutes with zero runners.
            //   * Revocation is uninstalling, not hunting for who minted what.
            //
            // `pem_file` is the provider's attribute name and takes the KEY
            // MATERIAL, not a path — the name is upstream's, and it is a trap
            // worth naming rather than rediscovering.
            if let Some(app) = github_app_credentials(data) {
                let mut auth = serde_json::Map::new();
                auth.insert("id".to_string(), serde_json::Value::String(app.app_id));
                auth.insert(
                    "installation_id".to_string(),
                    serde_json::Value::String(app.installation_id),
                );
                auth.insert(
                    "pem_file".to_string(),
                    serde_json::Value::String(app.private_key_pem),
                );
                // A provider BLOCK renders as an array of objects in provider
                // JSON, even when the schema permits exactly one.
                obj.insert(
                    "app_auth".to_string(),
                    serde_json::Value::Array(vec![serde_json::Value::Object(auth)]),
                );
            } else {
                // ★ PARTIAL APP CREDENTIALS FALL BACK RATHER THAN HALF-CONFIGURE.
                // Two of three fields is not App auth; emitting it would produce
                // a provider that fails at plan time with a schema error instead
                // of an auth error, which sends the reader to the wrong place.
                let token = first_present(data, &["token", "password", "GITHUB_TOKEN"])?;
                obj.insert("token".to_string(), serde_json::Value::String(token));
            }

            if let Some(owner) = first_present(data, &["owner", "GITHUB_OWNER"]) {
                obj.insert("owner".to_string(), serde_json::Value::String(owner));
            }
            Some(serde_json::Value::Object(obj))
        }
        ProviderKind::Porkbun => {
            let api_key = first_present(data, &["api_key", "PORKBUN_API_KEY"])?;
            let secret_key = first_present(
                data,
                &[
                    "secret_key",
                    "secret_api_key",
                    "PORKBUN_SECRET_KEY",
                    "PORKBUN_SECRET_API_KEY",
                ],
            )?;
            let mut obj = serde_json::Map::new();
            obj.insert("api_key".to_string(), serde_json::Value::String(api_key));
            obj.insert(
                "secret_key".to_string(),
                serde_json::Value::String(secret_key),
            );
            Some(serde_json::Value::Object(obj))
        }
        ProviderKind::Alpaca => {
            let key_id = first_present(data, &["key_id", "APCA_API_KEY_ID"])?;
            let secret_key = first_present(data, &["secret_key", "APCA_API_SECRET_KEY"])?;
            Some(serde_json::json!({ "key_id": key_id, "secret_key": secret_key }))
        }
        ProviderKind::RabbitMQ => {
            let [username, password] = RABBITMQ_LOGIN.map(|keys| first_present(data, &keys));
            Some(serde_json::json!({ "username": username?, "password": password? }))
        }
        ProviderKind::Purelymail => {
            let api_token = first_present(data, &["api_token", "PURELYMAIL_API_TOKEN"])?;
            let mut obj = serde_json::Map::new();
            obj.insert(
                "api_token".to_string(),
                serde_json::Value::String(api_token),
            );
            Some(serde_json::Value::Object(obj))
        }
        ProviderKind::Tailscale => {
            let client_id = first_present(data, &["oauth_client_id", "TAILSCALE_OAUTH_CLIENT_ID"])?;
            let client_secret = first_present(
                data,
                &["oauth_client_secret", "TAILSCALE_OAUTH_CLIENT_SECRET"],
            )?;
            let mut obj = serde_json::Map::new();
            obj.insert(
                "oauth_client_id".to_string(),
                serde_json::Value::String(client_id),
            );
            obj.insert(
                "oauth_client_secret".to_string(),
                serde_json::Value::String(client_secret),
            );
            if let Some(tailnet) = first_present(data, &["tailnet", "TAILSCALE_TAILNET"]) {
                obj.insert("tailnet".to_string(), serde_json::Value::String(tailnet));
            }
            Some(serde_json::Value::Object(obj))
        }
        ProviderKind::Google => {
            let credentials = first_present(data, &["credentials", "GOOGLE_CREDENTIALS"])?;
            let mut obj = serde_json::Map::new();
            obj.insert(
                "credentials".to_string(),
                serde_json::Value::String(credentials),
            );
            for (attr, keys) in [
                ("project", ["project", "GOOGLE_PROJECT"]),
                ("region", ["region", "GOOGLE_REGION"]),
                ("zone", ["zone", "GOOGLE_ZONE"]),
            ] {
                if let Some(v) = first_present(data, &keys) {
                    obj.insert(attr.to_string(), serde_json::Value::String(v));
                }
            }
            Some(serde_json::Value::Object(obj))
        }
        // Akeyless (2026-07-25): same shape as GitHub -- `operator_emits_
        // provider_block() == false` governs only the TOFU text-render path
        // (resolve_provider_config); it says nothing about this, the MAGMA
        // live-RPC-config path. Confirmed against
        // pleme-io/terraform-provider-akeyless/akeyless/provider.go: the
        // provider's real schema is a top-level `api_gateway_address`
        // string plus a NESTED `api_key_login` block (`access_id`/
        // `access_key`) -- both attrs already carry their own
        // `EnvDefaultFunc` fallback in the provider binary itself, but that
        // only helps if the magma-hosted process happens to inherit those
        // exact env vars; `with_provider_config` is the explicit, load-
        // bearing path this module's own doc comment already warns is
        // required (a null config here fails every real RPC). Per this
        // org's documented cty-typed encoding rule (a `max_items=1` nested
        // block serializes as a 1-element list of objects),
        // `api_key_login` is wrapped in an array.
        // Datadog. The provider's config surface is FLAT -- api_key, app_key
        // and api_url are all top-level optional strings (verified against
        // DataDog/datadog 4.10.0's own schema), so none of the cty
        // nested-block wrapping Akeyless needs applies here.
        //
        // Both keys are required together: a config carrying one of them
        // authenticates nothing, and returning a half-built object would send
        // every RPC out to fail with a credential error rather than falling
        // back to the provider's own env defaults.
        ProviderKind::Datadog => {
            let api_key = first_present(data, &["api_key", "DD_API_KEY", "DATADOG_API_KEY"])?;
            let app_key = first_present(data, &["app_key", "DD_APP_KEY", "DATADOG_APP_KEY"])?;
            let mut obj = serde_json::Map::new();
            obj.insert("api_key".to_string(), serde_json::Value::String(api_key));
            obj.insert("app_key".to_string(), serde_json::Value::String(app_key));
            // Only a full URL. DD_SITE carries a bare hostname
            // (datadoghq.eu), and synthesising a URL from it here would be a
            // guess about a scheme and path the estate never stated.
            if let Some(url) = first_present(data, &["api_url", "DD_API_URL", "DATADOG_HOST"]) {
                obj.insert("api_url".to_string(), serde_json::Value::String(url));
            }
            Some(serde_json::Value::Object(obj))
        }
        ProviderKind::Discord => {
            let token = first_present(data, &["token", "DISCORD_TOKEN"])?;
            let mut obj = serde_json::Map::new();
            obj.insert("token".to_string(), serde_json::Value::String(token));
            Some(serde_json::Value::Object(obj))
        }
        ProviderKind::OnePassword | ProviderKind::Azurerm => None,
        ProviderKind::Akeyless => {
            let access_id = first_present(data, &["access_id", "AKEYLESS_ACCESS_ID"])?;
            let access_key = first_present(data, &["access_key", "AKEYLESS_ACCESS_KEY"])?;
            let mut login_obj = serde_json::Map::new();
            login_obj.insert(
                "access_id".to_string(),
                serde_json::Value::String(access_id),
            );
            login_obj.insert(
                "access_key".to_string(),
                serde_json::Value::String(access_key),
            );
            let mut obj = serde_json::Map::new();
            obj.insert(
                "api_key_login".to_string(),
                serde_json::Value::Array(vec![serde_json::Value::Object(login_obj)]),
            );
            // Real provider env fallback is `AKEYLESS_GATEWAY`; also accept
            // `AKEYLESS_API_GATEWAY` (this CRD's own doc-comment convention)
            // and the bare terraform attr name, tolerant-key style.
            if let Some(gw) = first_present(
                data,
                &[
                    "api_gateway_address",
                    "AKEYLESS_GATEWAY",
                    "AKEYLESS_API_GATEWAY",
                ],
            ) {
                obj.insert(
                    "api_gateway_address".to_string(),
                    serde_json::Value::String(gw),
                );
            }
            Some(serde_json::Value::Object(obj))
        }
        ProviderKind::Kubernetes => {
            let host = first_present(data, &["host", "KUBE_HOST"])?;
            let ca = first_present(
                data,
                &[
                    "cluster_ca_certificate",
                    "ca.crt",
                    "KUBE_CLUSTER_CA_CERT_DATA",
                ],
            )?;
            let token = first_present(data, &["token", "KUBE_TOKEN"])?;
            match roles_anywhere::eks::pem_from_certificate_data(&ca) {
                Ok(pem) => Some(kubernetes_config_object(&host, &pem, &token)),
                Err(e) => {
                    tracing::warn!(error = %e, "kubernetes credentials: cluster_ca_certificate is unusable; no provider config forwarded");
                    None
                }
            }
        }
    }
}

pub(crate) fn kubernetes_config_object(host: &str, ca_pem: &str, token: &str) -> serde_json::Value {
    serde_json::json!({
        "host": host,
        "cluster_ca_certificate": ca_pem,
        "token": token,
    })
}

pub(crate) fn eks_kubernetes_config_object(
    access: &roles_anywhere::eks::ClusterAccess,
    token: &str,
) -> serde_json::Value {
    kubernetes_config_object(&access.endpoint, &access.certificate_authority_pem, token)
}

async fn read_static_aws(
    sref: &crate::crd::SecretRef,
    default_ns: &str,
    state: &ControllerState,
) -> Result<roles_anywhere::eks::StaticCredentials> {
    let ns = sref.namespace.as_deref().unwrap_or(default_ns);
    let secret_api: Api<Secret> = Api::namespaced(state.client.clone(), ns);
    let secret = secret_api
        .get(&sref.name)
        .await
        .map_err(|e| Error::secret_read(e, ns.to_string(), sref.name.clone()))?;
    let data = secret.data.unwrap_or_default();
    static_aws_from_data(&data).ok_or_else(|| {
        Error::Config(format!(
            "AWS secret {ns}/{} has no access_key/secret_key pair",
            sref.name
        ))
    })
}

pub(crate) fn static_aws_from_data(
    data: &BTreeMap<String, ByteString>,
) -> Option<roles_anywhere::eks::StaticCredentials> {
    let key = first_present(data, &["secret_key", "AWS_SECRET_ACCESS_KEY"]);
    Some(roles_anywhere::eks::StaticCredentials {
        access_key_id: first_present(data, &["access_key", "AWS_ACCESS_KEY_ID"])?,
        secret_access_key: key?,
        session_token: first_present(data, &["session_token", "AWS_SESSION_TOKEN"]),
    })
}

pub(crate) async fn source_aws_session(
    template: &InfrastructureTemplate,
    state: &ControllerState,
    fetcher: &crate::source::fetch::Fetcher,
) -> std::result::Result<Option<crate::source::remote::AwsSession>, crate::source::SourceError> {
    use crate::source::{remote::AwsSession, SourceError};
    let Some(aws) = template
        .spec
        .provider_credentials
        .as_ref()
        .and_then(|p| p.aws.as_ref())
    else {
        return Ok(None);
    };
    let ns = template.namespace().unwrap_or_default();
    if let Some(why) = aws.refusal() {
        return Err(SourceError::Credentials(why.to_string()));
    }
    if let Some(wi) = aws.web_identity() {
        return crate::source::creds::web_identity_session(
            fetcher,
            &wi.role_arn,
            wi.session_name(),
            wi.token_file(),
            aws.region.as_deref(),
        )
        .await
        .map(Some);
    }
    if let Some(ra) = aws.roles_anywhere() {
        let c = issue_roles_anywhere_session(ra, &ns, state)
            .await
            .map_err(|e| SourceError::Credentials(format!("rolesAnywhere: {e}")))?;
        return Ok(Some(AwsSession::new(c.access_key, c.secret_key, c.session_token)));
    }
    match aws.static_secret_ref() {
        Some(sref) => {
            let c = read_static_aws(sref, &ns, state)
                .await
                .map_err(|e| SourceError::Credentials(e.to_string()))?;
            Ok(Some(AwsSession::new(c.access_key_id, c.secret_access_key, c.session_token)))
        }
        None => Ok(None),
    }
}

pub(crate) async fn source_google_credentials(
    template: &InfrastructureTemplate,
    state: &ControllerState,
) -> std::result::Result<Option<String>, crate::source::SourceError> {
    let Some(g) = template
        .spec
        .provider_credentials
        .as_ref()
        .and_then(|p| p.google.as_ref())
    else {
        return Ok(None);
    };
    let ns = g
        .secret_ref
        .namespace
        .clone()
        .or_else(|| template.namespace())
        .unwrap_or_default();
    let secret_api: Api<Secret> = Api::namespaced(state.client.clone(), &ns);
    let found = secret_api.get(&g.secret_ref.name).await.map_err(|e| {
        crate::source::SourceError::Credentials(format!(
            "google secret {ns}/{}: {e}",
            g.secret_ref.name
        ))
    })?;
    let data = found.data.unwrap_or_default();
    Ok(first_present(&data, &["credentials", "GOOGLE_CREDENTIALS"]))
}

pub fn refuse_wrong_login(creds: &crate::crd::ProviderCredentials) -> Result<()> {
    if let Some(why) = creds.aws.as_ref().and_then(crate::crd::AwsCredentials::refusal) {
        return Err(Error::Config(why.to_string()));
    }
    match creds.azurerm.as_ref().and_then(crate::crd::AzureCredentials::refusal) {
        Some(why) => Err(Error::Config(format!("providerCredentials.{why}"))),
        None => Ok(()),
    }
}

async fn eks_aws_credentials(
    eks: &crate::crd::KubernetesEks,
    provider_creds: &crate::crd::ProviderCredentials,
    default_ns: &str,
    state: &ControllerState,
) -> Result<roles_anywhere::eks::StaticCredentials> {
    if let Some(sref) = &eks.aws_secret_ref {
        return read_static_aws(sref, default_ns, state).await;
    }
    let aws = provider_creds.aws.as_ref().ok_or_else(|| {
        Error::Config(
            "providerCredentials.kubernetes.eks has no awsSecretRef and the template has no providerCredentials.aws"
                .into(),
        )
    })?;
    if let Some(ra) = aws.roles_anywhere() {
        let c = issue_roles_anywhere_session(ra, default_ns, state).await?;
        return Ok(roles_anywhere::eks::StaticCredentials {
            access_key_id: c.access_key,
            secret_access_key: c.secret_key,
            session_token: c.session_token,
        });
    }
    match aws.static_secret_ref() {
        Some(sref) => read_static_aws(sref, default_ns, state).await,
        None if aws.web_identity().is_some() => Err(Error::Config(
            "providerCredentials.kubernetes.eks signs its token with static or Roles Anywhere keys; \
             providerCredentials.aws is webIdentity, so set kubernetes.eks.awsSecretRef"
                .into(),
        )),
        None => Err(Error::Config(
            "providerCredentials.aws carries no usable source for kubernetes.eks".into(),
        )),
    }
}

async fn resolve_eks_kubernetes(
    eks: &crate::crd::KubernetesEks,
    provider_creds: &crate::crd::ProviderCredentials,
    default_ns: &str,
    state: &ControllerState,
) -> Result<serde_json::Value> {
    let aws = eks_aws_credentials(eks, provider_creds, default_ns, state).await?;
    let access = roles_anywhere::eks::describe_cluster(&aws, &eks.cluster_name, &eks.region)
        .await
        .map_err(|e| Error::Config(format!("kubernetes.eks: {e}")))?;
    let token =
        roles_anywhere::eks::token(&aws, &eks.cluster_name, &eks.region, chrono::Utc::now());
    Ok(eks_kubernetes_config_object(&access, &token))
}

/// Resolve every populated `spec.providerCredentials` provider into its
/// bare ConfigureProvider **config-object**, keyed by the terraform
/// provider local name (`cloudflare` / `aws` / `github` / `porkbun`).
///
/// This is the magma analogue of [`resolve_provider_config`] (which
/// writes `providers.tf.json` for tofu). The returned map is folded
/// into magma's `ApplyContext` via `with_provider_config`, so the
/// in-process provider-RPC apply/destroy reaches each provider with
/// real credentials instead of a null config.
///
/// Iteration is exhaustive over `ProviderCredentials::iter_secret_refs`
/// (compile-forced when a new `ProviderKind` lands), so the fix closes
/// the whole **class**: any provider whose creds live in
/// `spec.providerCredentials` reaches magma regardless of whether the
/// Ruby renderer emits a `provider "<name>" {}` block.
///
/// A referenced Secret that doesn't exist is a typed
/// `Error::SecretNotFound`. A populated provider whose secret carries
/// no recognizable credential attr is simply omitted (the rendered
/// config or the provider's pod-env fallback covers it) — never a
/// silent wrong answer, never a panic.
pub async fn resolve_provider_configs(
    provider_creds: &crate::crd::ProviderCredentials,
    template: &InfrastructureTemplate,
    state: &ControllerState,
) -> Result<BTreeMap<String, serde_json::Value>> {
    let default_ns = template
        .namespace()
        .unwrap_or_else(|| "default".to_string());
    refuse_wrong_login(provider_creds)?;
    let aws_region = provider_creds
        .aws
        .as_ref()
        .and_then(|a| a.region.as_deref());

    let mut out: BTreeMap<String, serde_json::Value> = BTreeMap::new();

    for (kind, sref) in provider_creds.iter_secret_refs() {
        let ns = sref.namespace.as_deref().unwrap_or(&default_ns);
        let secret_api: Api<Secret> = Api::namespaced(state.client.clone(), ns);
        let secret = secret_api
            .get(&sref.name)
            .await
            .map_err(|e| Error::secret_read(e, ns.to_string(), sref.name.clone()))?;

        refuse_incomplete_login(kind, &format!("{ns}/{}", sref.name), secret.data.as_ref())?;
        if kind == ProviderKind::Google && provider_creds.google.as_ref().is_some_and(|g| g.keyless)
        {
            refuse_stored_google_key(&format!("{ns}/{}", sref.name), secret.data.as_ref())?;
        }
        let Some(data) = secret.data.as_ref() else {
            // No data block — nothing to forward for this provider.
            // The provider's pod-env fallback still applies.
            continue;
        };

        if let Some(obj) = provider_config_object(kind, data, aws_region) {
            let obj = match (kind, crate::github_app::settings().token_mint) {
                (ProviderKind::GitHub, crate::github_app::MintMode::Operator) => {
                    match crate::github_app::TokenBroker::global() {
                        Some(broker) => with_operator_minted_token(obj, data, broker).await?,
                        None => obj,
                    }
                }
                _ => obj,
            };
            out.insert(kind.name().to_string(), obj);
        }
    }

    if let Some(ra) = provider_creds
        .aws
        .as_ref()
        .and_then(crate::crd::AwsCredentials::roles_anywhere)
    {
        let issued = issue_roles_anywhere_session(ra, &default_ns, state).await?;
        if let Some(obj) =
            provider_config_object(ProviderKind::Aws, &session_data(&issued), aws_region)
        {
            out.insert(ProviderKind::Aws.name().to_string(), obj);
        }
    }

    if let Some(eks) = provider_creds
        .kubernetes
        .as_ref()
        .and_then(crate::crd::KubernetesCredentials::eks)
    {
        let obj = resolve_eks_kubernetes(eks, provider_creds, &default_ns, state).await?;
        out.insert(ProviderKind::Kubernetes.name().to_string(), obj);
    }

    if let Some(azure) = &provider_creds.azurerm {
        out.insert(
            ProviderKind::Azurerm.name().to_string(),
            azure_config_object(azure)?,
        );
    }

    if provider_creds.aws.is_some() {
        let ns_tags = namespace_default_tags(template, state).await;
        let aws =
            with_resolved_external_id(provider_creds.aws.as_ref(), &default_ns, state).await?;
        fold_aws_operator_attrs(&mut out, aws.as_deref(), &ns_tags);
    }

    Ok(out)
}

pub(crate) fn fold_aws_operator_attrs(
    out: &mut BTreeMap<String, serde_json::Value>,
    aws: Option<&crate::crd::AwsCredentials>,
    namespace_default_tags: &BTreeMap<String, String>,
) {
    let attrs = aws_operator_attrs(aws, namespace_default_tags);
    if aws.is_none() || attrs.keys().all(|k| k == "region") {
        return;
    }
    let block = out
        .entry(ProviderKind::Aws.name().to_string())
        .or_insert_with(|| serde_json::json!({}));
    if let Some(obj) = block.as_object_mut() {
        for (k, v) in attrs {
            obj.entry(k).or_insert(v);
        }
    }
}

pub(crate) fn github_app_credentials(
    data: &BTreeMap<String, ByteString>,
) -> Option<crate::github_app::AppCredentials> {
    Some(crate::github_app::AppCredentials {
        app_id: first_present(data, &["app_id", "APP_ID", "GITHUB_APP_ID"])?
            .trim()
            .to_string(),
        installation_id: first_present(
            data,
            &[
                "installation_id",
                "INSTALLATION_ID",
                "GITHUB_APP_INSTALLATION_ID",
            ],
        )?
        .trim()
        .to_string(),
        private_key_pem: first_present(
            data,
            &[
                "private_key",
                "pem_file",
                "PRIVATE_KEY",
                "GITHUB_APP_PEM_FILE",
            ],
        )?,
    })
}

pub(crate) fn swap_app_auth_for_token(
    mut obj: serde_json::Value,
    token: &str,
) -> serde_json::Value {
    if let Some(map) = obj.as_object_mut() {
        map.remove("app_auth");
        map.insert(
            "token".to_string(),
            serde_json::Value::String(token.to_string()),
        );
    }
    obj
}

async fn with_operator_minted_token(
    obj: serde_json::Value,
    data: &BTreeMap<String, ByteString>,
    broker: &crate::github_app::TokenBroker,
) -> Result<serde_json::Value> {
    if obj.get("app_auth").is_none() {
        return Ok(obj);
    }
    let Some(creds) = github_app_credentials(data) else {
        return Ok(obj);
    };
    let minted = broker.token(&creds).await?;
    Ok(swap_app_auth_for_token(obj, &minted.token))
}

fn session_data(c: &crate::backend::AwsCredentialsConfig) -> BTreeMap<String, ByteString> {
    let mut d = BTreeMap::new();
    d.insert(
        "access_key".to_string(),
        ByteString(c.access_key.clone().into_bytes()),
    );
    d.insert(
        "secret_key".to_string(),
        ByteString(c.secret_key.clone().into_bytes()),
    );
    if let Some(t) = &c.session_token {
        d.insert(
            "session_token".to_string(),
            ByteString(t.clone().into_bytes()),
        );
    }
    d
}

fn roles_anywhere_material(data: &BTreeMap<String, ByteString>) -> Result<(&[u8], &[u8])> {
    let crt = data
        .get("tls.crt")
        .ok_or_else(|| Error::Config("rolesAnywhere cert secret has no tls.crt".into()))?;
    let key = data
        .get("tls.key")
        .ok_or_else(|| Error::Config("rolesAnywhere cert secret has no tls.key".into()))?;
    Ok((&crt.0, &key.0))
}

async fn issue_roles_anywhere_session(
    ra: &crate::crd::AwsRolesAnywhere,
    default_ns: &str,
    state: &ControllerState,
) -> Result<crate::backend::AwsCredentialsConfig> {
    let sref = &ra.cert_secret_ref;
    let ns = sref.namespace.as_deref().unwrap_or(default_ns);
    let secret_api: Api<Secret> = Api::namespaced(state.client.clone(), ns);
    let secret = secret_api
        .get(&sref.name)
        .await
        .map_err(|e| Error::secret_read(e, ns.to_string(), sref.name.clone()))?;
    let data = secret.data.unwrap_or_default();
    let (crt, key) = roles_anywhere_material(&data)?;
    match roles_anywhere::CertificateChain::from_pem(crt).and_then(|c| c.not_after_unix()) {
        Ok(not_after) => state
            .metrics
            .projection
            .roles_anywhere_cert_not_after
            .with_label_values(&[ns, &sref.name])
            .set(not_after),
        Err(e) => tracing::warn!(
            namespace = %ns,
            secret = %sref.name,
            error = %e,
            "rolesAnywhere certificate expiry unreadable; the session is still attempted"
        ),
    }
    crate::backend::roles_anywhere::issue_session(ra, crt, key).await
}

/// Merge a base provider-config object (from `spec.providerCredentials`)
/// with a rendered-config provider block, into one config-object.
///
/// **Precedence (documented):** the base — `spec.providerCredentials` —
/// is the authoritative source of *credentials*; the rendered-config
/// block carries non-secret author tuning (account_id, region, …). A
/// rendered key wins on conflict, EXCEPT it never clobbers a present
/// base credential attr with a null/empty value. Because rio renders no
/// `provider "<name>" {}` block today, this yields exactly the base
/// `{"api_token": …}` — the missing credential the magma path dropped.
pub fn merge_provider_config(
    base: &serde_json::Value,
    rendered: Option<&serde_json::Value>,
) -> serde_json::Value {
    let mut merged: serde_json::Map<String, serde_json::Value> =
        base.as_object().cloned().unwrap_or_default();

    if let Some(serde_json::Value::Object(rendered_obj)) = rendered {
        for (k, v) in rendered_obj {
            // Rendered tuning wins — but a null/empty rendered value must
            // not erase a real base credential.
            let is_empty = v.is_null() || matches!(v, serde_json::Value::String(s) if s.is_empty());
            if is_empty && merged.contains_key(k) {
                continue;
            }
            merged.insert(k.clone(), v.clone());
        }
    }

    serde_json::Value::Object(merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(pairs: &[(&str, &str)]) -> BTreeMap<String, ByteString> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), ByteString(v.as_bytes().to_vec())))
            .collect()
    }

    #[tokio::test]
    async fn operator_mint_swaps_app_auth_for_a_minted_token_and_drops_the_key() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/7/access_tokens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "ghs_minted",
                "expires_at": (chrono::Utc::now() + chrono::Duration::minutes(60)).to_rfc3339(),
                "permissions": {},
            })))
            .expect(1)
            .mount(&server)
            .await;
        let broker = crate::github_app::TokenBroker::new(
            crate::github_app::GitHubAppClient::new(&server.uri()).unwrap(),
            crate::github_app::REFRESH_MARGIN,
            crate::github_app::REFUSAL_COOLDOWN,
        );
        let d = data(&[
            ("app_id", "1"),
            ("installation_id", "7"),
            ("private_key", crate::github_app::test_keys::pkcs1()),
        ]);
        let rendered = provider_config_object(ProviderKind::GitHub, &d, None).unwrap();
        assert!(
            rendered.get("app_auth").is_some(),
            "the default passes through"
        );
        let swapped = with_operator_minted_token(rendered, &d, &broker)
            .await
            .unwrap();
        assert_eq!(swapped["token"], "ghs_minted");
        assert!(swapped.get("app_auth").is_none());
        assert!(!swapped.to_string().contains("PRIVATE"));
    }

    const K8S_PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIBfixture\n-----END CERTIFICATE-----";

    #[test]
    fn kubernetes_secret_resolves_host_pem_ca_and_token() {
        let d = data(&[
            ("host", "https://k.example"),
            ("cluster_ca_certificate", K8S_PEM),
            ("token", "t0k"),
        ]);
        assert_eq!(
            provider_config_object(ProviderKind::Kubernetes, &d, None).unwrap(),
            serde_json::json!({
                "host": "https://k.example",
                "cluster_ca_certificate": format!("{K8S_PEM}\n"),
                "token": "t0k",
            })
        );
    }

    #[test]
    fn kubernetes_secret_accepts_a_base64_ca_and_decodes_it_to_pem() {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(K8S_PEM);
        let d = data(&[("host", "h"), ("ca.crt", b64.as_str()), ("token", "t")]);
        let obj = provider_config_object(ProviderKind::Kubernetes, &d, None).unwrap();
        assert_eq!(obj["cluster_ca_certificate"], format!("{K8S_PEM}\n"));
    }

    #[test]
    fn kubernetes_secret_missing_a_key_or_with_a_bad_ca_yields_none() {
        let no_token = data(&[("host", "h"), ("cluster_ca_certificate", K8S_PEM)]);
        assert!(provider_config_object(ProviderKind::Kubernetes, &no_token, None).is_none());
        let bad_ca = data(&[
            ("host", "h"),
            ("cluster_ca_certificate", "bm90IGEgY2VydA=="),
            ("token", "t"),
        ]);
        assert!(provider_config_object(ProviderKind::Kubernetes, &bad_ca, None).is_none());
    }

    #[test]
    fn eks_access_renders_the_same_kubernetes_config_shape() {
        let access = roles_anywhere::eks::ClusterAccess {
            endpoint: "https://X.gr7.us-east-2.eks.amazonaws.com".into(),
            certificate_authority_pem: format!("{K8S_PEM}\n"),
        };
        assert_eq!(
            eks_kubernetes_config_object(&access, "k8s-aws-v1.abc"),
            serde_json::json!({
                "host": "https://X.gr7.us-east-2.eks.amazonaws.com",
                "cluster_ca_certificate": format!("{K8S_PEM}\n"),
                "token": "k8s-aws-v1.abc",
            })
        );
    }

    #[test]
    fn static_aws_keys_resolve_under_either_naming() {
        let a = static_aws_from_data(&data(&[("access_key", "AK"), ("secret_key", "SK")])).unwrap();
        assert_eq!(a.access_key_id, "AK");
        assert!(a.session_token.is_none());
        let b = static_aws_from_data(&data(&[
            ("AWS_ACCESS_KEY_ID", "AK"),
            ("AWS_SECRET_ACCESS_KEY", "SK"),
            ("AWS_SESSION_TOKEN", "ST"),
        ]))
        .unwrap();
        assert_eq!(b.session_token.as_deref(), Some("ST"));
        assert!(static_aws_from_data(&data(&[("access_key", "AK")])).is_none());
    }

    #[test]
    fn cloudflare_resolves_api_token_attr() {
        let d = data(&[("api_token", "cf-secret-token")]);
        let obj = provider_config_object(ProviderKind::Cloudflare, &d, None)
            .expect("cloudflare token present → config object");
        assert_eq!(obj["api_token"], "cf-secret-token");
        // The shape magma's with_provider_config consumes is a bare attr
        // object: exactly one key, the provider's ConfigureProvider attr.
        assert_eq!(obj.as_object().unwrap().len(), 1);
    }

    #[test]
    fn github_app_auth_is_preferred_over_a_token() {
        // All three App fields present AND a token: App wins. A PAT that
        // lingers in the secret must not silently keep the reconciler on the
        // person-tied credential the App exists to retire.
        let d = data(&[
            ("app_id", "4685620"),
            ("installation_id", "155780635"),
            (
                "private_key",
                "-----BEGIN RSA PRIVATE KEY-----\nx\n-----END RSA PRIVATE KEY-----",
            ),
            ("token", "ghp_should_be_ignored"),
        ]);
        let obj = provider_config_object(ProviderKind::GitHub, &d, None).expect("resolves");
        let o = obj.as_object().unwrap();
        assert!(
            !o.contains_key("token"),
            "a bearer must not be emitted alongside app_auth"
        );
        let auth = o["app_auth"]
            .as_array()
            .expect("app_auth renders as a block array");
        assert_eq!(auth.len(), 1);
        assert_eq!(auth[0]["id"], "4685620");
        assert_eq!(auth[0]["installation_id"], "155780635");
        assert!(auth[0]["pem_file"]
            .as_str()
            .unwrap()
            .starts_with("-----BEGIN"));
    }

    #[test]
    fn github_partial_app_credentials_fall_back_rather_than_half_configure() {
        // ★ Two of three is NOT App auth. Emitting a partial app_auth block
        // produces a SCHEMA error at plan time instead of an auth error, which
        // sends the reader to entirely the wrong place.
        let d = data(&[
            ("app_id", "4685620"),
            ("installation_id", "155780635"),
            ("token", "ghp_yyy"),
        ]);
        let obj = provider_config_object(ProviderKind::GitHub, &d, None).expect("resolves");
        let o = obj.as_object().unwrap();
        assert!(
            !o.contains_key("app_auth"),
            "partial app creds must not emit a block"
        );
        assert_eq!(o["token"], "ghp_yyy");
    }

    #[test]
    fn github_partial_app_credentials_with_no_token_yields_none() {
        // Nothing usable at all: None, not a half-built provider.
        let d = data(&[("app_id", "4685620")]);
        assert!(provider_config_object(ProviderKind::GitHub, &d, None).is_none());
    }

    #[test]
    fn github_app_tolerates_the_env_style_key_names() {
        // ESO projects Akeyless paths into env-shaped keys; both spellings
        // must resolve or the secret works in one delivery path and not the other.
        let d = data(&[
            ("GITHUB_APP_ID", "1"),
            ("GITHUB_APP_INSTALLATION_ID", "2"),
            ("GITHUB_APP_PEM_FILE", "pem"),
        ]);
        let obj = provider_config_object(ProviderKind::GitHub, &d, None).expect("resolves");
        assert_eq!(obj["app_auth"][0]["id"], "1");
    }

    #[test]
    fn github_token_only_still_works_unchanged() {
        // The pre-existing path must be byte-identical — every consumer that
        // has not moved to an App keeps working.
        let d = data(&[("GITHUB_TOKEN", "ghp_yyy"), ("owner", "pleme-io")]);
        let obj = provider_config_object(ProviderKind::GitHub, &d, None).expect("resolves");
        assert_eq!(obj["token"], "ghp_yyy");
        assert_eq!(obj["owner"], "pleme-io");
        assert!(obj.as_object().unwrap().get("app_auth").is_none());
    }

    #[test]
    fn cloudflare_tolerant_key_fallbacks() {
        for key in ["api_token", "CLOUDFLARE_API_TOKEN", "CF_API_TOKEN"] {
            let d = data(&[(key, "t")]);
            let obj = provider_config_object(ProviderKind::Cloudflare, &d, None)
                .unwrap_or_else(|| panic!("key {key} should resolve"));
            assert_eq!(obj["api_token"], "t");
        }
    }

    #[test]
    fn cloudflare_no_token_yields_none() {
        let d = data(&[("unrelated", "x")]);
        assert!(provider_config_object(ProviderKind::Cloudflare, &d, None).is_none());
    }

    #[test]
    fn aws_resolves_region_and_creds_with_session_token_attr() {
        let d = data(&[
            ("access_key", "AKID"),
            ("secret_key", "SK"),
            ("session_token", "STS"),
        ]);
        let obj = provider_config_object(ProviderKind::Aws, &d, Some("us-east-1"))
            .expect("aws creds present → config object");
        assert_eq!(obj["region"], "us-east-1");
        assert_eq!(obj["access_key"], "AKID");
        assert_eq!(obj["secret_key"], "SK");
        // AWS session-token attr is `token`, not `session_token`.
        assert_eq!(obj["token"], "STS");
        assert!(obj.get("session_token").is_none());
    }

    #[test]
    fn aws_region_only_still_emits_block() {
        let d = data(&[]);
        let obj = provider_config_object(ProviderKind::Aws, &d, Some("eu-west-1"))
            .expect("region alone → config object (creds from instance role/env)");
        assert_eq!(obj["region"], "eu-west-1");
        assert!(obj.get("access_key").is_none());
    }

    #[test]
    fn aws_empty_yields_none() {
        let d = data(&[]);
        assert!(provider_config_object(ProviderKind::Aws, &d, None).is_none());
    }

    #[test]
    fn github_resolves_token_and_optional_owner() {
        let d = data(&[("token", "ghp_xxx"), ("owner", "pleme-io")]);
        let obj = provider_config_object(ProviderKind::GitHub, &d, None)
            .expect("github token present → config object");
        assert_eq!(obj["token"], "ghp_xxx");
        assert_eq!(obj["owner"], "pleme-io");
    }

    #[test]
    fn github_token_without_owner() {
        let d = data(&[("GITHUB_TOKEN", "ghp_yyy")]);
        let obj = provider_config_object(ProviderKind::GitHub, &d, None)
            .expect("github token present → config object");
        assert_eq!(obj["token"], "ghp_yyy");
        assert!(obj.get("owner").is_none());
    }

    #[test]
    fn porkbun_resolves_api_key_and_secret_api_key() {
        let d = data(&[("api_key", "pk1_abc"), ("secret_api_key", "sk1_xyz")]);
        let obj = provider_config_object(ProviderKind::Porkbun, &d, None)
            .expect("porkbun creds present → config object");
        assert_eq!(obj["api_key"], "pk1_abc");
        assert_eq!(obj["secret_key"], "sk1_xyz");
        assert_eq!(obj.as_object().unwrap().len(), 2);
    }

    #[test]
    fn porkbun_tolerant_env_var_key_fallbacks() {
        let d = data(&[
            ("PORKBUN_API_KEY", "pk1_env"),
            ("PORKBUN_SECRET_API_KEY", "sk1_env"),
        ]);
        let obj = provider_config_object(ProviderKind::Porkbun, &d, None)
            .expect("porkbun creds present via env-var-shaped keys → config object");
        assert_eq!(obj["api_key"], "pk1_env");
        assert_eq!(obj["secret_key"], "sk1_env");
    }

    #[test]
    fn porkbun_emits_the_baked_providers_secret_key_attr() {
        let d = data(&[("PORKBUN_API_KEY", "pk1"), ("PORKBUN_SECRET_KEY", "sk1")]);
        let obj = provider_config_object(ProviderKind::Porkbun, &d, None).unwrap();
        assert_eq!(
            obj,
            serde_json::json!({ "api_key": "pk1", "secret_key": "sk1" })
        );
        assert!(obj.get("secret_api_key").is_none());
    }

    #[test]
    fn google_resolves_credentials_and_optional_defaults() {
        let d = data(&[
            ("credentials", "{\"type\":\"service_account\"}"),
            ("project", "p1"),
            ("GOOGLE_REGION", "us-central1"),
        ]);
        let obj = provider_config_object(ProviderKind::Google, &d, None).unwrap();
        assert_eq!(
            obj,
            serde_json::json!({
                "credentials": "{\"type\":\"service_account\"}",
                "project": "p1",
                "region": "us-central1"
            })
        );
    }

    #[test]
    fn google_accepts_the_env_style_credentials_key() {
        let d = data(&[("GOOGLE_CREDENTIALS", "{}")]);
        let obj = provider_config_object(ProviderKind::Google, &d, None).unwrap();
        assert_eq!(obj, serde_json::json!({ "credentials": "{}" }));
    }

    #[test]
    fn google_without_credentials_yields_none() {
        let d = data(&[("project", "p1"), ("region", "us-central1")]);
        assert!(provider_config_object(ProviderKind::Google, &d, None).is_none());
    }

    #[tokio::test]
    async fn a_keyless_google_login_takes_a_federated_file_and_no_stored_key() {
        use super::super::test_rig;
        let creds = serde_json::json!({"google": {"secretRef": {"name": "g"}, "keyless": true}});
        let login: crate::crd::ProviderCredentials = serde_json::from_value(creds.clone()).unwrap();
        assert_eq!(serde_json::to_value(&login).unwrap(), creds);
        let t = test_rig::by_reference();
        let dir = tempfile::tempdir().unwrap();
        let federated = r#"{"type":"external_account","credential_source":{"file":"/var/run/t"}}"#;
        let stored = r#"{"type":"service_account","private_key":"pk-81-in-no-output"}"#;
        let run = r#"{"type":"external_account","credential_source":{"executable":{"command":"x"}}}"#;

        let server =
            test_rig::whole_secret("g", serde_json::json!({"credentials": federated})).await;
        let state = test_rig::state(&server, dir.path()).await;
        let configs = resolve_provider_configs(&login, &t, &state).await.unwrap();
        assert_eq!(configs["google"]["credentials"], federated);

        for (held, why) in [
            (serde_json::json!({"credentials": stored}), "stored key"),
            (serde_json::json!({"credentials": run}), "something else than a file"),
            (serde_json::json!({"credentials": "pk-81"}), "no credentials in JSON"),
            (serde_json::json!({}), "no credentials in JSON"),
        ] {
            let server = test_rig::whole_secret("g", held).await;
            let state = test_rig::state(&server, dir.path()).await;
            let e = resolve_provider_configs(&login, &t, &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains(why) && e.contains("secret apps/g"), "{e}");
            assert!(!e.contains("pk-81"), "{e}");
        }

        let kept: crate::crd::ProviderCredentials =
            serde_json::from_value(serde_json::json!({"google": {"secretRef": {"name": "g"}}}))
                .unwrap();
        let server = test_rig::whole_secret("g", serde_json::json!({"credentials": stored})).await;
        let state = test_rig::state(&server, dir.path()).await;
        assert!(resolve_provider_configs(&kept, &t, &state).await.is_ok());
    }

    #[tokio::test]
    async fn azure_signs_in_with_a_projected_token_and_has_no_place_for_a_key() {
        use super::super::test_rig;
        let id = "0a1b2c3d-0000-4000-8000-0123456789ab";
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        let login = |file: &str, client: &str| {
            serde_json::json!({"azurerm": {
                "clientId": client, "tenantId": id, "subscriptionId": id, "tokenFile": file
            }})
        };
        let of = |v: serde_json::Value| {
            serde_json::from_value::<crate::crd::ProviderCredentials>(v).unwrap()
        };
        let path = file.to_str().unwrap();
        let t = test_rig::by_reference();
        let server = test_rig::whole_secret("unused", serde_json::json!({})).await;
        let state = test_rig::state(&server, dir.path()).await;
        let e = resolve_provider_configs(&of(login(path, id)), &t, &state)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("tokenFile") && e.contains("holds no token"), "{e}");

        std::fs::write(&file, "tok-81-in-no-config").unwrap();
        let creds = of(login(path, id));
        let configs = resolve_provider_configs(&creds, &t, &state).await.unwrap();
        let body = serde_json::json!({"features": [{}]});
        let whole = merge_provider_config(&configs["azurerm"], Some(&body));
        assert_eq!(whole["oidc_token_file_path"], path);
        assert_eq!(
            (&whole["use_oidc"], &whole["use_cli"], &whole["use_msi"]),
            (&true.into(), &false.into(), &false.into())
        );
        assert_eq!(whole["features"], serde_json::json!([{}]));
        assert!(!whole.to_string().contains("tok-81"));

        for (bad, field) in [(login(path, "me"), "clientId"), (login("token", id), "tokenFile")] {
            let e = resolve_provider_configs(&of(bad), &t, &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains(field), "{e}");
        }
        let mut with_key = login(path, id);
        with_key["azurerm"]["clientSecret"] = "x".into();
        let configs = resolve_provider_configs(&of(with_key), &t, &state).await.unwrap();
        assert!(configs["azurerm"].get("client_secret").is_none());
    }

    #[tokio::test]
    async fn a_rabbitmq_login_joins_the_endpoint_of_the_body_or_is_refused_by_name() {
        use super::super::test_rig;
        let creds = serde_json::json!({"rabbitmq": {"secretRef": {"name": "queue-api"}}});
        let login: crate::crd::ProviderCredentials = serde_json::from_value(creds.clone()).unwrap();
        assert_eq!(serde_json::to_value(&login).unwrap(), creds);
        let t = test_rig::by_reference();
        let dir = tempfile::tempdir().unwrap();

        let server = test_rig::whole_secret(
            "queue-api",
            serde_json::json!({"username": "maker", "password": "pw-81-in-no-output", "basic": "x"}),
        )
        .await;
        let state = test_rig::state(&server, dir.path()).await;
        let configs = resolve_provider_configs(&login, &t, &state).await.unwrap();
        let body = serde_json::json!({"endpoint": "https://broker"});
        assert_eq!(
            merge_provider_config(&configs["rabbitmq"], Some(&body)),
            serde_json::json!({
                "endpoint": "https://broker",
                "username": "maker",
                "password": "pw-81-in-no-output",
            })
        );
        assert_eq!(
            values_to_mask(&login, &configs),
            vec![serde_json::json!("pw-81-in-no-output")]
        );

        for (held, missing) in [
            (serde_json::json!({"username": "maker"}), "has no password"),
            (serde_json::json!({"password": "pw-81-in-no-output", "username": ""}), "has no username"),
            (serde_json::json!({}), "has no username and no password"),
        ] {
            let server = test_rig::whole_secret("queue-api", held).await;
            let state = test_rig::state(&server, dir.path()).await;
            let e = resolve_provider_configs(&login, &t, &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("providerCredentials.rabbitmq: secret apps/queue-api"), "{e}");
            assert!(e.ends_with(missing), "{e}");
            assert!(!e.contains("pw-81"), "{e}");
        }
    }

    #[test]
    fn alpaca_resolves_both_key_halves_and_never_an_environment() {
        for (id, secret) in [
            ("key_id", "secret_key"),
            ("APCA_API_KEY_ID", "APCA_API_SECRET_KEY"),
        ] {
            let d = data(&[(id, "PK1"), (secret, "s"), ("environment", "live")]);
            assert_eq!(
                provider_config_object(ProviderKind::Alpaca, &d, None),
                Some(serde_json::json!({ "key_id": "PK1", "secret_key": "s" }))
            );
            for half in [id, secret] {
                let d = data(&[(half, "x")]);
                assert!(provider_config_object(ProviderKind::Alpaca, &d, None).is_none());
            }
        }
    }

    #[test]
    fn purelymail_resolves_the_api_token_under_either_key() {
        for key in ["api_token", "PURELYMAIL_API_TOKEN"] {
            let d = data(&[(key, "pm1")]);
            let obj = provider_config_object(ProviderKind::Purelymail, &d, None).unwrap();
            assert_eq!(obj, serde_json::json!({ "api_token": "pm1" }));
        }
    }

    #[test]
    fn tailscale_resolves_the_oauth_client_under_either_key_shape() {
        let d = data(&[("oauth_client_id", "kid"), ("oauth_client_secret", "ks")]);
        assert_eq!(
            provider_config_object(ProviderKind::Tailscale, &d, None).unwrap(),
            serde_json::json!({ "oauth_client_id": "kid", "oauth_client_secret": "ks" })
        );
        let d = data(&[
            ("TAILSCALE_OAUTH_CLIENT_ID", "kid"),
            ("TAILSCALE_OAUTH_CLIENT_SECRET", "ks"),
            ("TAILSCALE_TAILNET", "pleme.io"),
        ]);
        assert_eq!(
            provider_config_object(ProviderKind::Tailscale, &d, None).unwrap(),
            serde_json::json!({
                "oauth_client_id": "kid",
                "oauth_client_secret": "ks",
                "tailnet": "pleme.io"
            })
        );
    }

    #[test]
    fn tailscale_with_half_an_oauth_client_yields_none() {
        let d = data(&[("oauth_client_id", "kid")]);
        assert!(provider_config_object(ProviderKind::Tailscale, &d, None).is_none());
        let d = data(&[("oauth_client_secret", "ks")]);
        assert!(provider_config_object(ProviderKind::Tailscale, &d, None).is_none());
    }

    #[test]
    fn tailscale_credentials_merge_under_a_rendered_block_that_names_only_the_tailnet() {
        let d = data(&[("oauth_client_id", "kid"), ("oauth_client_secret", "ks")]);
        let base = provider_config_object(ProviderKind::Tailscale, &d, None).unwrap();
        let rendered = serde_json::json!({ "tailnet": "-" });
        assert_eq!(
            merge_provider_config(&base, Some(&rendered)),
            serde_json::json!({
                "oauth_client_id": "kid",
                "oauth_client_secret": "ks",
                "tailnet": "-"
            })
        );
    }

    #[test]
    fn purelymail_without_a_token_yields_none() {
        let d = data(&[("token", "pm1")]);
        assert!(provider_config_object(ProviderKind::Purelymail, &d, None).is_none());
    }

    #[test]
    fn porkbun_missing_secret_api_key_yields_none() {
        // Both attrs are required by the provider schema — a partial
        // secret must not produce a half-populated config object.
        let d = data(&[("api_key", "pk1_abc")]);
        assert!(provider_config_object(ProviderKind::Porkbun, &d, None).is_none());
    }

    #[test]
    fn porkbun_empty_yields_none() {
        let d = data(&[]);
        assert!(provider_config_object(ProviderKind::Porkbun, &d, None).is_none());
    }

    /// The load-bearing assertion for this fix: a resolved Porkbun
    /// credential never leaks the literal secret anywhere except this
    /// typed, ephemeral config-object — closing the
    /// `Pangea::Secrets.resolve`-at-synth-time leak the CRD schema gap
    /// used to force `platform_dns.rb` into.
    #[test]
    fn porkbun_config_is_with_provider_config_shaped() {
        let d = data(&[("api_key", "pk1_live"), ("secret_api_key", "sk1_live")]);
        let obj = provider_config_object(ProviderKind::Porkbun, &d, None).unwrap();
        let expected = serde_json::json!({ "api_key": "pk1_live", "secret_key": "sk1_live" });
        assert_eq!(obj, expected);
    }

    /// The load-bearing assertion: a resolved Cloudflare credential
    /// produces exactly the `with_provider_config`-shaped
    /// `{api_token: …}` value the magma ApplyContext forwards to the
    /// cloudflare provider's ConfigureProvider RPC — closing the rio
    /// "channel closed" root cause.
    #[test]
    fn cloudflare_config_is_with_provider_config_shaped() {
        let d = data(&[("CF_API_TOKEN", "live-token")]);
        let obj = provider_config_object(ProviderKind::Cloudflare, &d, None).unwrap();
        let expected = serde_json::json!({ "api_token": "live-token" });
        assert_eq!(obj, expected);
    }

    #[test]
    fn datadog_resolves_both_keys_into_a_flat_config() {
        let d = data(&[("api_key", "dd-api"), ("app_key", "dd-app")]);
        let obj = provider_config_object(ProviderKind::Datadog, &d, None)
            .expect("datadog creds present → config object");
        // FLAT, unlike akeyless: api_key/app_key/api_url are top-level
        // strings in the provider's own schema, so no cty list wrapping.
        assert_eq!(obj["api_key"], "dd-api");
        assert_eq!(obj["app_key"], "dd-app");
        assert!(obj.get("api_url").is_none());
    }

    #[test]
    fn datadog_accepts_the_env_style_key_names() {
        let d = data(&[("DD_API_KEY", "dd-api"), ("DD_APP_KEY", "dd-app")]);
        let obj = provider_config_object(ProviderKind::Datadog, &d, None)
            .expect("env-style keys are accepted too");
        assert_eq!(obj["api_key"], "dd-api");
        assert_eq!(obj["app_key"], "dd-app");
    }

    // Half a credential authenticates nothing. Returning a partial object
    // would send every RPC out to fail rather than letting the provider's own
    // env defaults apply.
    #[test]
    fn datadog_needs_both_keys_or_none() {
        let only_api = data(&[("api_key", "dd-api")]);
        assert!(provider_config_object(ProviderKind::Datadog, &only_api, None).is_none());

        let only_app = data(&[("app_key", "dd-app")]);
        assert!(provider_config_object(ProviderKind::Datadog, &only_app, None).is_none());
    }

    // DD_SITE carries a bare hostname; synthesising a URL from it would be a
    // guess about scheme and path the estate never stated. Only a full URL.
    #[test]
    fn datadog_carries_an_explicit_api_url_when_given_one() {
        let d = data(&[
            ("api_key", "k"),
            ("app_key", "a"),
            ("api_url", "https://api.datadoghq.eu/"),
        ]);
        let obj = provider_config_object(ProviderKind::Datadog, &d, None).expect("config object");
        assert_eq!(obj["api_url"], "https://api.datadoghq.eu/");
    }

    // Ruby-side authority: the absorbed workspace's shard entry points already
    // declare `provider :datadog` with ENV.fetch, so a parallel
    // operator-rendered block would collide with it.
    #[test]
    fn datadog_is_ruby_side_and_emits_no_provider_block() {
        assert!(!ProviderKind::Datadog.operator_emits_provider_block());
        assert_eq!(ProviderKind::Datadog.name(), "datadog");
    }

    #[test]
    fn discord_resolves_its_token_into_a_flat_config() {
        let d = data(&[("DISCORD_TOKEN", "fake-token")]);
        let obj = provider_config_object(ProviderKind::Discord, &d, None).expect("config object");
        assert_eq!(obj, serde_json::json!({ "token": "fake-token" }));
        let d = data(&[("token", "fake-token")]);
        assert!(provider_config_object(ProviderKind::Discord, &d, None).is_some());
        assert!(provider_config_object(ProviderKind::Discord, &data(&[]), None).is_none());
    }

    #[test]
    fn opadmin_forwards_no_config_object() {
        let d = data(&[("OP_SERVICE_ACCOUNT_TOKEN", "fake-token")]);
        assert!(provider_config_object(ProviderKind::OnePassword, &d, None).is_none());
    }

    #[test]
    fn akeyless_resolves_access_id_and_key_into_a_nested_api_key_login_block() {
        let d = data(&[("access_id", "p-abc123"), ("access_key", "sekret")]);
        let obj = provider_config_object(ProviderKind::Akeyless, &d, None)
            .expect("akeyless creds present → config object");
        // Nested-block encoding per this org's cty max_items=1 rule: a
        // 1-element list of objects, not a bare object.
        let expected = serde_json::json!({
            "api_key_login": [{ "access_id": "p-abc123", "access_key": "sekret" }],
        });
        assert_eq!(obj, expected);
    }

    #[test]
    fn akeyless_tolerant_env_var_key_fallbacks() {
        let d = data(&[
            ("AKEYLESS_ACCESS_ID", "p-env"),
            ("AKEYLESS_ACCESS_KEY", "sekret-env"),
        ]);
        let obj = provider_config_object(ProviderKind::Akeyless, &d, None)
            .expect("akeyless creds present via env-var-shaped keys → config object");
        assert_eq!(obj["api_key_login"][0]["access_id"], "p-env");
        assert_eq!(obj["api_key_login"][0]["access_key"], "sekret-env");
    }

    #[test]
    fn akeyless_optional_gateway_address_is_included_when_present() {
        let d = data(&[
            ("access_id", "p-1"),
            ("access_key", "k-1"),
            ("AKEYLESS_GATEWAY", "https://gw.internal:8080"),
        ]);
        let obj = provider_config_object(ProviderKind::Akeyless, &d, None).unwrap();
        assert_eq!(obj["api_gateway_address"], "https://gw.internal:8080");
    }

    #[test]
    fn akeyless_gateway_address_absent_when_not_present() {
        let d = data(&[("access_id", "p-1"), ("access_key", "k-1")]);
        let obj = provider_config_object(ProviderKind::Akeyless, &d, None).unwrap();
        assert!(obj.get("api_gateway_address").is_none());
    }

    #[test]
    fn akeyless_missing_access_key_yields_none() {
        // Both attrs are required by the provider schema — a partial
        // secret must not produce a half-populated login block.
        let d = data(&[("access_id", "p-1")]);
        assert!(provider_config_object(ProviderKind::Akeyless, &d, None).is_none());
    }

    #[test]
    fn akeyless_empty_yields_none() {
        let d = data(&[]);
        assert!(provider_config_object(ProviderKind::Akeyless, &d, None).is_none());
    }

    #[test]
    fn roles_anywhere_session_renders_the_aws_config_object() {
        let issued = crate::backend::AwsCredentialsConfig {
            access_key: "ASIA1".into(),
            secret_key: "sk".into(),
            session_token: Some("tok".into()),
        };
        let obj =
            provider_config_object(ProviderKind::Aws, &session_data(&issued), Some("us-east-2"))
                .expect("issued session renders");
        assert_eq!(
            obj,
            serde_json::json!({"region": "us-east-2", "access_key": "ASIA1", "secret_key": "sk", "token": "tok"})
        );
    }

    #[test]
    fn roles_anywhere_material_needs_both_tls_keys() {
        assert!(roles_anywhere_material(&data(&[("tls.crt", "c")])).is_err());
        assert!(roles_anywhere_material(&data(&[("tls.key", "k")])).is_err());
        let d = data(&[("tls.crt", "c"), ("tls.key", "k")]);
        let (c, k) = roles_anywhere_material(&d).unwrap();
        assert_eq!((c, k), (&b"c"[..], &b"k"[..]));
    }

    #[test]
    fn roles_anywhere_session_renders_the_tofu_provider_block() {
        let issued = crate::backend::AwsCredentialsConfig {
            access_key: "ASIA1".into(),
            secret_key: "sk".into(),
            session_token: Some("tok".into()),
        };
        let v = BackendConfigGenerator::generate_provider_config(
            Some("us-east-2"),
            Some(&issued),
            None,
            None,
            None,
        )
        .expect("aws block");
        assert_eq!(v["provider"]["aws"]["token"], "tok");
        assert_eq!(v["provider"]["aws"]["access_key"], "ASIA1");
    }

    fn secret_ref_with_role_aws() -> crate::crd::AwsCredentials {
        serde_json::from_value(serde_json::json!({
            "region": "us-east-1",
            "secretRef": {"name": "aws-keys"},
            "roleArn": "arn:aws:iam::111122223333:role/adopter"
        }))
        .unwrap()
    }

    #[test]
    fn a_role_arn_beside_a_secret_ref_renders_as_assume_role_in_both_executors() {
        let aws = secret_ref_with_role_aws();
        let want = serde_json::json!([{
            "role_arn": "arn:aws:iam::111122223333:role/adopter",
            "session_name": "pangea-operator",
        }]);
        let mut out = BTreeMap::new();
        fold_aws_operator_attrs(&mut out, Some(&aws), &BTreeMap::new());
        assert_eq!(out["aws"]["assume_role"], want);
        let v = with_aws_operator_attrs(None, Some(&aws), &BTreeMap::new()).expect("aws block");
        assert_eq!(v["provider"]["aws"]["assume_role"], want);
        let mut bare = aws.clone();
        bare.role_arn = None;
        let none = with_aws_operator_attrs(None, Some(&bare), &BTreeMap::new());
        assert!(none.is_none_or(|v| v["provider"]["aws"].get("assume_role").is_none()));
    }

    #[test]
    fn pod_identity_renders_no_static_keys_and_no_web_identity_and_keeps_the_role() {
        let aws: crate::crd::AwsCredentials = serde_json::from_value(serde_json::json!({
            "region": "us-east-1",
            "podIdentity": {},
            "roleArn": "arn:aws:iam::111122223333:role/adopter"
        }))
        .unwrap();
        assert!(aws.static_secret_ref().is_none() && aws.web_identity().is_none() && aws.roles_anywhere().is_none());
        let v = with_aws_operator_attrs(None, Some(&aws), &BTreeMap::new()).expect("aws block");
        let p = &v["provider"]["aws"];
        assert_eq!(p["region"], "us-east-1");
        assert_eq!(p["assume_role"][0]["role_arn"], "arn:aws:iam::111122223333:role/adopter");
        assert!(p.get("assume_role_with_web_identity").is_none());
        assert!(p.get("access_key").is_none());
        let both = crate::crd::AwsCredentials::declared(&serde_json::json!({
            "podIdentity": {},
            "secretRef": {"name": "aws-keys"}
        }));
        assert!(both.is_err());
    }

    #[tokio::test]
    async fn an_external_id_by_reference_is_read_on_every_pass_by_both_executors() {
        use super::super::test_rig;
        let entries = std::sync::Arc::new(std::sync::Mutex::new(vec![(
            "site",
            "external-id",
            test_rig::EXTERNAL_ID,
        )]));
        let server = test_rig::shared_secrets(entries.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let state = test_rig::state(&server, dir.path()).await;
        let t = test_rig::by_reference();
        let creds = t.spec.provider_credentials.as_ref().unwrap();
        for id in [test_rig::EXTERNAL_ID, "ROTATED-2"] {
            entries.lock().unwrap()[0].2 = id;
            let configs = resolve_provider_configs(creds, &t, &state).await.unwrap();
            assert_eq!(configs["aws"]["assume_role"][0]["external_id"], id);
            let block = resolve_provider_config(creds, &t, &state)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(block["provider"]["aws"]["assume_role"][0]["external_id"], id);
            assert_eq!(values_to_mask(creds, &configs), vec![serde_json::json!(id)]);
        }
        let inline: crate::crd::ProviderCredentials = serde_json::from_value(serde_json::json!({
            "aws": {"podIdentity": {}, "roleArn": "arn:aws:iam::123456789012:role/site", "externalId": "SITECODE7"}
        }))
        .unwrap();
        let configs = resolve_provider_configs(&inline, &t, &state).await.unwrap();
        assert!(values_to_mask(&inline, &configs).is_empty());
    }

    #[tokio::test]
    async fn an_external_id_that_cannot_be_read_names_its_reference_and_never_a_value() {
        use super::super::test_rig;
        let t = test_rig::by_reference();
        let creds = t.spec.provider_credentials.as_ref().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for (entries, want) in [
            (vec![], vec!["Secret not found", "apps/site"]),
            (
                vec![("site", "other", "hidden value")],
                vec!["externalIdSecretRef", "'external-id'", "apps/site"],
            ),
            (
                vec![("site", "external-id", "hidden value")],
                vec!["externalIdSecretRef", "'external-id'", "apps/site"],
            ),
        ] {
            let server = test_rig::secrets(entries).await;
            let state = test_rig::state(&server, dir.path()).await;
            let magma = resolve_provider_configs(creds, &t, &state).await.unwrap_err();
            let tofu = resolve_provider_config(creds, &t, &state).await.unwrap_err();
            for e in [magma.to_string(), format!("{magma:?}"), tofu.to_string()] {
                assert!(!e.contains("hidden value"), "{e}");
            }
            for w in want {
                assert!(magma.to_string().contains(w), "{w}: {magma}");
            }
        }
    }

    #[test]
    fn an_external_id_reference_is_refused_beside_a_value_and_without_a_role() {
        let creds = |extra: serde_json::Value| {
            let mut v = serde_json::json!({
                "podIdentity": {},
                "externalIdSecretRef": {"name": "site", "key": "external-id"}
            });
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            crate::crd::AwsCredentials::declared(&v)
        };
        let role = "arn:aws:iam::123456789012:role/site";
        let good = creds(serde_json::json!({"roleArn": role})).unwrap();
        assert_eq!(
            serde_json::to_value(&good).unwrap()["externalIdSecretRef"]["key"],
            "external-id"
        );
        let both = creds(serde_json::json!({"roleArn": role, "externalId": "SITECODE7"})).unwrap_err();
        assert!(both.contains("externalId and externalIdSecretRef"), "{both}");
        let roleless = creds(serde_json::json!({})).unwrap_err();
        assert!(roleless.contains("needs roleArn"), "{roleless}");
        let nameless = creds(serde_json::json!({"roleArn": role, "externalIdSecretRef": {"name": "", "key": "k"}}));
        assert!(nameless.is_err());
        let crd = crate::crd::generate_crds();
        assert!(crd.contains(crate::crd::infrastructure_template::AWS_EXTERNAL_ID_REF_RULE));
    }

    fn web_identity_aws() -> crate::crd::AwsCredentials {
        serde_json::from_value(serde_json::json!({
            "region": "us-east-1",
            "webIdentity": {"roleArn": "arn:aws:iam::111122223333:role/provisioner"}
        }))
        .unwrap()
    }

    #[test]
    fn a_role_of_another_account_is_entered_with_its_external_id() {
        let creds = |extra: serde_json::Value| {
            let mut v = serde_json::json!({
                "region": "us-east-2",
                "webIdentity": {"roleArn": "arn:aws:iam::111122223333:role/core"}
            });
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            crate::crd::AwsCredentials::declared(&v)
        };
        let aws = creds(serde_json::json!({"roleArn": "arn:aws:iam::123456789012:role/site", "externalId": "SITECODE7"})).unwrap();
        let v = with_aws_operator_attrs(None, Some(&aws), &BTreeMap::new()).expect("aws block");
        let p = &v["provider"]["aws"];
        assert_eq!(p["assume_role_with_web_identity"][0]["role_arn"], "arn:aws:iam::111122223333:role/core");
        assert_eq!(p["assume_role"][0]["role_arn"], "arn:aws:iam::123456789012:role/site");
        assert_eq!(p["assume_role"][0]["external_id"], "SITECODE7");
        assert_eq!(serde_json::to_value(&aws).unwrap()["externalId"], "SITECODE7");
        let plain = creds(serde_json::json!({"roleArn": "arn:aws:iam::123456789012:role/site"})).unwrap();
        let v = with_aws_operator_attrs(None, Some(&plain), &BTreeMap::new()).expect("aws block");
        assert!(v["provider"]["aws"]["assume_role"][0].get("external_id").is_none());
        for bad in [
            serde_json::json!({"externalId": "SITECODE7"}),
            serde_json::json!({"roleArn": "arn:aws:iam::123456789012:role/site", "externalId": "x"}),
            serde_json::json!({"roleArn": "arn:aws:iam::123456789012:role/site", "externalId": "with space"}),
        ] {
            assert!(creds(bad.clone()).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn web_identity_reaches_the_magma_provider_config_object() {
        let aws = web_identity_aws();
        let mut out = BTreeMap::new();
        fold_aws_operator_attrs(&mut out, Some(&aws), &BTreeMap::new());
        assert_eq!(
            out.get("aws"),
            Some(&serde_json::json!({
                "region": "us-east-1",
                "assume_role_with_web_identity": [{
                    "role_arn": "arn:aws:iam::111122223333:role/provisioner",
                    "web_identity_token_file": crate::crd::infrastructure_template::DEFAULT_WEB_IDENTITY_TOKEN_FILE,
                    "session_name": "pangea-operator",
                }]
            }))
        );
    }

    #[test]
    fn web_identity_reaches_the_tofu_provider_block() {
        let aws = web_identity_aws();
        let v = with_aws_operator_attrs(None, Some(&aws), &BTreeMap::new()).expect("aws block");
        assert_eq!(
            v["provider"]["aws"]["assume_role_with_web_identity"][0]["role_arn"],
            "arn:aws:iam::111122223333:role/provisioner"
        );
        assert_eq!(v["provider"]["aws"]["region"], "us-east-1");
        assert!(v["provider"]["aws"].get("access_key").is_none());
    }

    #[test]
    fn a_static_aws_source_gains_no_operator_attrs() {
        let aws: crate::crd::AwsCredentials = serde_json::from_value(
            serde_json::json!({"region": "us-east-1", "secretRef": {"name": "aws"}}),
        )
        .unwrap();
        let mut out = BTreeMap::new();
        fold_aws_operator_attrs(&mut out, Some(&aws), &BTreeMap::new());
        assert!(out.is_empty());
        assert_eq!(with_aws_operator_attrs(None, Some(&aws), &BTreeMap::new()), None);
    }

    fn ns_tags() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("environment".to_string(), "env-42".to_string()),
            ("owner".to_string(), "namespace".to_string()),
        ])
    }

    #[test]
    fn namespace_default_tags_merge_under_the_templates_own_tags() {
        let mut rendered = serde_json::json!({
            "provider": {"aws": {"region": "us-east-1", "default_tags": {"tags": {"owner": "template", "app": "db"}}}},
            "resource": {"aws_db_instance": {"db": {"engine": "postgres"}}}
        });
        assert!(merge_namespace_default_tags(&mut rendered, &ns_tags()));
        assert_eq!(
            rendered["provider"]["aws"]["default_tags"],
            serde_json::json!([{"tags": {"environment": "env-42", "owner": "template", "app": "db"}}])
        );
    }

    #[test]
    fn namespace_default_tags_reach_every_aliased_aws_block() {
        let mut rendered = serde_json::json!({
            "provider": {"aws": [
                {"region": "us-east-1"},
                {"region": "us-west-2", "alias": "west", "default_tags": [{"tags": {"app": "proxy"}}]}
            ]}
        });
        assert!(merge_namespace_default_tags(&mut rendered, &ns_tags()));
        assert_eq!(
            rendered["provider"]["aws"][0]["default_tags"][0]["tags"],
            serde_json::json!({"environment": "env-42", "owner": "namespace"})
        );
        assert_eq!(
            rendered["provider"]["aws"][1]["default_tags"][0]["tags"],
            serde_json::json!({"environment": "env-42", "owner": "namespace", "app": "proxy"})
        );
    }

    #[test]
    fn namespace_default_tags_touch_nothing_without_tags_or_an_aws_block() {
        let mut no_aws = serde_json::json!({"provider": {"cloudflare": {}}});
        assert!(!merge_namespace_default_tags(&mut no_aws, &ns_tags()));
        assert_eq!(no_aws, serde_json::json!({"provider": {"cloudflare": {}}}));
        let mut aws = serde_json::json!({"provider": {"aws": {"region": "us-east-1"}}});
        assert!(!merge_namespace_default_tags(&mut aws, &BTreeMap::new()));
        assert_eq!(aws, serde_json::json!({"provider": {"aws": {"region": "us-east-1"}}}));
    }

    #[test]
    fn namespace_default_tags_reach_the_operator_side_aws_config() {
        let aws: crate::crd::AwsCredentials = serde_json::from_value(
            serde_json::json!({"region": "us-east-1", "secretRef": {"name": "aws"}}),
        )
        .unwrap();
        let mut out = BTreeMap::from([(
            "aws".to_string(),
            serde_json::json!({"region": "us-east-1", "access_key": "AK"}),
        )]);
        fold_aws_operator_attrs(&mut out, Some(&aws), &ns_tags());
        assert_eq!(
            out["aws"]["default_tags"],
            serde_json::json!([{"tags": {"environment": "env-42", "owner": "namespace"}}])
        );
        let legacy = with_aws_operator_attrs(
            Some(serde_json::json!({"provider": {"aws": {"region": "us-east-1"}}})),
            Some(&aws),
            &ns_tags(),
        )
        .unwrap();
        assert_eq!(
            legacy["provider"]["aws"]["default_tags"][0]["tags"]["environment"],
            "env-42"
        );
    }

    #[test]
    fn merge_base_only_when_no_rendered_block() {
        // rio's case: spec.providerCredentials base, NO rendered provider block.
        let base = serde_json::json!({ "api_token": "live-token" });
        let merged = merge_provider_config(&base, None);
        assert_eq!(merged, serde_json::json!({ "api_token": "live-token" }));
    }

    #[test]
    fn merge_rendered_tuning_augments_base_credential() {
        // Base supplies the credential; rendered supplies non-secret tuning.
        let base = serde_json::json!({ "api_token": "live-token" });
        let rendered = serde_json::json!({ "account_id": "acct-123" });
        let merged = merge_provider_config(&base, Some(&rendered));
        assert_eq!(merged["api_token"], "live-token");
        assert_eq!(merged["account_id"], "acct-123");
    }

    #[test]
    fn merge_rendered_key_wins_on_conflict() {
        let base = serde_json::json!({ "region": "us-east-1", "access_key": "AKID" });
        let rendered = serde_json::json!({ "region": "eu-west-1" });
        let merged = merge_provider_config(&base, Some(&rendered));
        // Rendered author tuning wins for a non-credential field.
        assert_eq!(merged["region"], "eu-west-1");
        assert_eq!(merged["access_key"], "AKID");
    }

    #[test]
    fn merge_empty_rendered_value_never_clobbers_base_credential() {
        let base = serde_json::json!({ "api_token": "live-token" });
        // A rendered block with an empty/null token must NOT erase the
        // real base credential.
        let rendered = serde_json::json!({ "api_token": "" });
        let merged = merge_provider_config(&base, Some(&rendered));
        assert_eq!(merged["api_token"], "live-token");

        let rendered_null = serde_json::json!({ "api_token": null });
        let merged_null = merge_provider_config(&base, Some(&rendered_null));
        assert_eq!(merged_null["api_token"], "live-token");
    }
}
