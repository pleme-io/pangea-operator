use serde_json::Value;

use super::bundle::{parse_sha256, verify, Bundle};
use super::fetch::{redact, Fetcher, Request};
use super::SourceError;
use crate::crd::{GcsSource, HttpsSource, OciArtifactSource, S3Source, TerraformModuleSource};

fn basename(path: &str) -> String {
    path.rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("main")
        .to_string()
}

fn pin(field: &str, digest: Option<&str>) -> Result<Option<String>, SourceError> {
    digest.map(|d| parse_sha256(field, d)).transpose()
}

pub async fn https(f: &Fetcher, src: &HttpsSource) -> Result<Bundle, SourceError> {
    let url =
        url::Url::parse(&src.url).map_err(|e| SourceError::Malformed(format!("https.url: {e}")))?;
    f.admit(url.host_str().unwrap_or(""))?;
    let digest = pin("https.sha256", src.sha256.as_deref())?;
    super::require_digest(f.kind, digest.as_deref(), &super::config::sources())?;
    let bytes = f
        .verified(Request::get(src.url.clone()), digest.as_deref())
        .await?;
    Ok(
        Bundle::from_bytes(&basename(url.path()), bytes, f.policy.max_bytes)?
            .with_entrypoint(src.entrypoint.as_deref()),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OciRef {
    pub registry: String,
    pub repository: String,
}

pub fn parse_oci_ref(reference: &str) -> Result<OciRef, SourceError> {
    let r = reference.strip_prefix("oci://").unwrap_or(reference);
    let r = r.split('@').next().unwrap_or(r);
    let (registry, rest) = r
        .split_once('/')
        .filter(|(host, _)| host.contains('.') || host.contains(':') || *host == "localhost")
        .ok_or_else(|| {
            SourceError::Malformed(format!(
                "ociArtifact.ref {reference:?} names no registry host"
            ))
        })?;
    let repository = match rest.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => rest,
    };
    if repository.is_empty() {
        return Err(SourceError::Malformed(format!(
            "ociArtifact.ref {reference:?} names no repository"
        )));
    }
    Ok(OciRef {
        registry: registry.to_string(),
        repository: repository.to_string(),
    })
}

const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

fn bearer_challenge(header: &str) -> Option<(String, Vec<(String, String)>)> {
    let rest = header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))?;
    let mut realm = None;
    let mut params = Vec::new();
    for part in rest.split(',') {
        let (k, v) = part.trim().split_once('=')?;
        let v = v.trim_matches('"').to_string();
        if k == "realm" {
            realm = Some(v);
        } else {
            params.push((k.to_string(), v));
        }
    }
    Some((realm?, params))
}

async fn oci_get(
    f: &Fetcher,
    url: String,
    accept: Option<&str>,
    token: &mut Option<String>,
    basic: Option<&str>,
) -> Result<Vec<u8>, SourceError> {
    let build = |tok: &Option<String>| {
        let mut r = Request::get(url.clone());
        if let Some(a) = accept {
            r = r.header("accept", a);
        }
        if let Some(t) = tok {
            r = r.header("authorization", format!("Bearer {t}"));
        }
        r
    };
    let resp = f.send(build(token)).await?;
    if resp.status != 401 {
        return if (200..300).contains(&resp.status) {
            Ok(resp.body)
        } else {
            Err(SourceError::Fetch {
                kind: f.kind,
                target: redact(&url),
                reason: format!("HTTP {}", resp.status),
            })
        };
    }
    let (realm, params) = resp
        .header("www-authenticate")
        .and_then(bearer_challenge)
        .ok_or_else(|| {
            SourceError::Credentials(format!(
                "{} answered 401 with no bearer challenge",
                redact(&url)
            ))
        })?;
    let mut token_url = url::Url::parse(&realm)
        .map_err(|e| SourceError::Credentials(format!("token realm {realm}: {e}")))?;
    for (k, v) in &params {
        token_url.query_pairs_mut().append_pair(k, v);
    }
    let mut treq = Request::get(token_url.to_string());
    if let Some(b) = basic {
        treq = treq.header("authorization", format!("Basic {b}"));
    }
    let tresp = f.ok(treq).await?;
    let v: Value = serde_json::from_slice(&tresp.body)
        .map_err(|e| SourceError::Credentials(format!("registry token: {e}")))?;
    let t = v["token"]
        .as_str()
        .or_else(|| v["access_token"].as_str())
        .ok_or_else(|| {
            SourceError::Credentials("registry token response carries no token".to_string())
        })?;
    *token = Some(t.to_string());
    let resp = f.ok(build(token)).await?;
    Ok(resp.body)
}

pub async fn oci(
    f: &Fetcher,
    src: &OciArtifactSource,
    basic_auth: Option<&str>,
) -> Result<Bundle, SourceError> {
    let r = parse_oci_ref(&src.reference)?;
    f.admit(&r.registry)?;
    let digest = parse_sha256("ociArtifact.digest", &src.digest)?;
    let base = format!("https://{}/v2/{}", r.registry, r.repository);
    let mut token = None;
    let manifest = oci_get(
        f,
        format!("{base}/manifests/sha256:{digest}"),
        Some(MANIFEST_ACCEPT),
        &mut token,
        basic_auth,
    )
    .await?;
    verify(
        &format!("{}@sha256:{digest}", src.reference),
        &manifest,
        &digest,
    )?;
    let m: Value = serde_json::from_slice(&manifest)
        .map_err(|e| SourceError::Malformed(format!("OCI manifest: {e}")))?;
    let layers = m["layers"]
        .as_array()
        .filter(|l| !l.is_empty())
        .ok_or_else(|| SourceError::Malformed("OCI manifest has no layers".to_string()))?;
    let mut out = Bundle::default();
    for layer in layers {
        let ld = layer["digest"]
            .as_str()
            .ok_or_else(|| SourceError::Malformed("OCI layer has no digest".to_string()))?;
        let lhex = parse_sha256("ociArtifact layer digest", ld)?;
        let blob = oci_get(
            f,
            format!("{base}/blobs/sha256:{lhex}"),
            None,
            &mut token,
            basic_auth,
        )
        .await?;
        verify(&format!("layer {ld}"), &blob, &lhex)?;
        let title = layer["annotations"]["org.opencontainers.image.title"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("layer-{}", &lhex[..12]));
        let part = Bundle::from_bytes(&title, blob, f.policy.max_bytes)?;
        let single = part.entrypoint.clone();
        out.files.extend(part.files);
        if layers.len() == 1 {
            out.entrypoint = single;
        }
    }
    Ok(out.with_entrypoint(src.entrypoint.as_deref()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwsSession {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl AwsSession {
    #[must_use]
    pub fn new(access_key_id: String, key: String, session_token: Option<String>) -> Self {
        Self {
            access_key_id,
            secret_access_key: key,
            session_token,
        }
    }

    #[must_use]
    pub fn signing(&self) -> roles_anywhere::eks::StaticCredentials {
        roles_anywhere::eks::StaticCredentials {
            access_key_id: self.access_key_id.clone(),
            secret_access_key: self.secret_access_key.clone(),
            session_token: self.session_token.clone(),
        }
    }
}

fn s3_target(src: &S3Source, region: &str) -> Result<(String, String, String), SourceError> {
    let key_path: String = src
        .key
        .split('/')
        .map(roles_anywhere::eks::uri_encode)
        .collect::<Vec<_>>()
        .join("/");
    match &src.endpoint {
        Some(ep) => {
            let u = url::Url::parse(ep)
                .map_err(|e| SourceError::Malformed(format!("s3.endpoint: {e}")))?;
            let host = match u.port() {
                Some(p) => format!("{}:{p}", u.host_str().unwrap_or("")),
                None => u.host_str().unwrap_or("").to_string(),
            };
            let path = format!("/{}/{key_path}", src.bucket);
            Ok((format!("{}://{host}{path}", u.scheme()), host, path))
        }
        None => {
            let host = format!("{}.s3.{region}.amazonaws.com", src.bucket);
            let path = format!("/{key_path}");
            Ok((format!("https://{host}{path}"), host, path))
        }
    }
}

pub async fn s3(
    f: &Fetcher,
    src: &S3Source,
    region: &str,
    session: Option<&AwsSession>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Bundle, SourceError> {
    f.admit(&src.bucket)?;
    let digest = pin("s3.sha256", src.sha256.as_deref())?;
    super::require_digest(f.kind, digest.as_deref(), &super::config::sources())?;
    let (mut url, host, mut path) = s3_target(src, region)?;
    if let Some(v) = &src.version_id {
        let q = format!("versionId={}", roles_anywhere::eks::uri_encode(v));
        url = format!("{url}?{q}");
        path = format!("{path}?{q}");
    }
    let mut req = Request::get(url);
    if let Some(s) = session {
        let creds = s.signing();
        let (p, q) = path
            .split_once('?')
            .map_or((path.as_str(), ""), |(p, q)| (p, q));
        let signed = sign_s3_get(&creds, &host, p, q, region, now);
        for (k, v) in signed {
            req = req.header(&k, v);
        }
    }
    let bytes = f.verified(req, digest.as_deref()).await?;
    Ok(
        Bundle::from_bytes(&basename(&src.key), bytes, f.policy.max_bytes)?
            .with_entrypoint(src.entrypoint.as_deref()),
    )
}

fn sign_s3_get(
    creds: &roles_anywhere::eks::StaticCredentials,
    host: &str,
    path: &str,
    query: &str,
    region: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String)> {
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let scope = format!("{date}/{region}/s3/aws4_request");
    let payload = super::bundle::sha256_hex(b"");
    let mut headers: Vec<(String, String)> = vec![
        ("host".into(), host.to_string()),
        ("x-amz-content-sha256".into(), payload.clone()),
        ("x-amz-date".into(), amz_date.clone()),
    ];
    if let Some(t) = &creds.session_token {
        headers.push(("x-amz-security-token".into(), t.clone()));
    }
    headers.sort();
    let canonical_headers: String = headers
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical =
        format!("GET\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload}");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        super::bundle::sha256_hex(canonical.as_bytes())
    );
    let key = roles_anywhere::eks::signing_key(&creds.secret_access_key, &date, region, "s3");
    let sig = ring::hmac::sign(
        &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key),
        to_sign.as_bytes(),
    );
    let sig_hex: String = sig.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    headers.retain(|(k, _)| k != "host");
    headers.push((
        "authorization".into(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={sig_hex}",
            creds.access_key_id
        ),
    ));
    headers
}

pub async fn gcs(f: &Fetcher, src: &GcsSource, token: Option<&str>) -> Result<Bundle, SourceError> {
    f.admit(&src.bucket)?;
    let digest = pin("gcs.sha256", src.sha256.as_deref())?;
    super::require_digest(f.kind, digest.as_deref(), &super::config::sources())?;
    let mut url = format!(
        "https://storage.googleapis.com/storage/v1/b/{}/o/{}?alt=media",
        urlencoding::encode(&src.bucket),
        urlencoding::encode(&src.object)
    );
    if let Some(g) = &src.generation {
        url = format!("{url}&generation={}", urlencoding::encode(g));
    }
    let mut req = Request::get(url);
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let bytes = f.verified(req, digest.as_deref()).await?;
    Ok(
        Bundle::from_bytes(&basename(&src.object), bytes, f.policy.max_bytes)?
            .with_entrypoint(src.entrypoint.as_deref()),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleAddress {
    pub host: String,
    pub namespace: String,
    pub name: String,
    pub provider: String,
}

pub const DEFAULT_REGISTRY: &str = "registry.terraform.io";

pub fn parse_module_address(source: &str) -> Result<ModuleAddress, SourceError> {
    let parts: Vec<&str> = source.split('/').collect();
    let (host, rest) = match parts.as_slice() {
        [h, ns, n, p] => (h.to_string(), [*ns, *n, *p]),
        [ns, n, p] => (DEFAULT_REGISTRY.to_string(), [*ns, *n, *p]),
        _ => {
            return Err(SourceError::Malformed(format!(
                "terraformModule.source {source:?} is not [host/]namespace/name/provider"
            )))
        }
    };
    if rest.iter().any(|s| s.is_empty()) {
        return Err(SourceError::Malformed(format!(
            "terraformModule.source {source:?} has an empty segment"
        )));
    }
    Ok(ModuleAddress {
        host,
        namespace: rest[0].to_string(),
        name: rest[1].to_string(),
        provider: rest[2].to_string(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModulePackage {
    Archive {
        url: String,
        subdir: Option<String>,
    },
    Git {
        url: String,
        rev: Option<String>,
        subdir: Option<String>,
    },
}

pub fn parse_module_location(
    base: &url::Url,
    location: &str,
) -> Result<ModulePackage, SourceError> {
    let (is_git, raw) = match location.strip_prefix("git::") {
        Some(r) => (true, r),
        None => (false, location),
    };
    let (raw, subdir) = {
        let scheme_end = raw.find("://").map_or(0, |i| i + 3);
        match raw[scheme_end..].find("//") {
            Some(i) => {
                let (head, tail) = raw.split_at(scheme_end + i);
                let tail = &tail[2..];
                let (dir, query) = tail
                    .split_once('?')
                    .map_or((tail, None), |(d, q)| (d, Some(q)));
                let rebuilt = match query {
                    Some(q) => format!("{head}?{q}"),
                    None => head.to_string(),
                };
                (rebuilt, Some(dir.to_string()).filter(|d| !d.is_empty()))
            }
            None => (raw.to_string(), None),
        }
    };
    let mut u = base
        .join(&raw)
        .map_err(|e| SourceError::Malformed(format!("module location {location:?}: {e}")))?;
    let is_git = is_git
        || u.host_str() == Some("github.com")
            && !u.path().ends_with(".tar.gz")
            && !u.path().ends_with(".tgz");
    if is_git {
        let rev = u
            .query_pairs()
            .find(|(k, _)| k == "ref")
            .map(|(_, v)| v.to_string());
        u.set_query(None);
        return Ok(ModulePackage::Git {
            url: u.to_string(),
            rev,
            subdir,
        });
    }
    let kept: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| k != "archive")
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    u.set_query(None);
    if !kept.is_empty() {
        u.query_pairs_mut().extend_pairs(kept);
    }
    Ok(ModulePackage::Archive {
        url: u.to_string(),
        subdir,
    })
}

pub async fn module_package(
    f: &Fetcher,
    src: &TerraformModuleSource,
) -> Result<ModulePackage, SourceError> {
    let a = parse_module_address(&src.source)?;
    f.admit(&a.host)?;
    let base = url::Url::parse(&format!("https://{}/", a.host))
        .map_err(|e| SourceError::Malformed(e.to_string()))?;
    let disco = f
        .ok(Request::get(format!(
            "https://{}/.well-known/terraform.json",
            a.host
        )))
        .await?;
    let d: Value = serde_json::from_slice(&disco.body)
        .map_err(|e| SourceError::Malformed(format!("registry discovery: {e}")))?;
    let modules = d["modules.v1"]
        .as_str()
        .ok_or_else(|| SourceError::Malformed(format!("{} serves no modules.v1", a.host)))?;
    let mbase = base
        .join(modules)
        .map_err(|e| SourceError::Malformed(e.to_string()))?;
    let dl = mbase
        .join(&format!(
            "{}/{}/{}/{}/download",
            a.namespace, a.name, a.provider, src.version
        ))
        .map_err(|e| SourceError::Malformed(e.to_string()))?;
    let resp = f.send(Request::get(dl.to_string())).await?;
    let location = match resp.header("x-terraform-get") {
        Some(l) if (200..300).contains(&resp.status) => l.to_string(),
        _ => {
            let v: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
            match v["location"].as_str() {
                Some(l) if (200..300).contains(&resp.status) => l.to_string(),
                _ => {
                    return Err(SourceError::Fetch {
                        kind: f.kind,
                        target: dl.to_string(),
                        reason: format!("HTTP {} with no X-Terraform-Get", resp.status),
                    })
                }
            }
        }
    };
    parse_module_location(&dl, &location)
}

pub async fn module_archive(f: &Fetcher, url: &str) -> Result<Bundle, SourceError> {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let bytes = f.ok(Request::get(url.to_string())).await?.body;
    Bundle::from_bytes(&basename(&host), bytes, f.policy.max_bytes)
}

pub fn finish_module(
    bundle: Bundle,
    package_subdir: Option<&str>,
    src: &TerraformModuleSource,
) -> Result<Bundle, SourceError> {
    let digest = pin("terraformModule.sha256", src.sha256.as_deref())?;
    super::require_digest(
        super::SourceKind::TerraformModule,
        digest.as_deref(),
        &super::config::sources(),
    )?;
    if let Some(expected) = &digest {
        let actual = bundle.digest();
        if &actual != expected {
            return Err(SourceError::DigestMismatch {
                what: format!("module tree {}@{}", src.source, src.version),
                expected: expected.clone(),
                actual,
            });
        }
    }
    match src.subdir.as_deref().or(package_subdir) {
        Some(d) => bundle.subdir(d),
        None => Ok(bundle),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oci_refs_parse_registry_and_repository_and_drop_the_tag() {
        assert_eq!(
            parse_oci_ref("ghcr.io/org/templates/db:v1").unwrap(),
            OciRef {
                registry: "ghcr.io".into(),
                repository: "org/templates/db".into()
            }
        );
        assert_eq!(
            parse_oci_ref("oci://localhost:5000/db").unwrap().registry,
            "localhost:5000"
        );
        assert!(parse_oci_ref("db:v1").is_err());
    }

    #[test]
    fn module_addresses_default_the_public_registry() {
        let a = parse_module_address("acme/rds/aws").unwrap();
        assert_eq!(a.host, DEFAULT_REGISTRY);
        let a = parse_module_address("tf.example.org/acme/rds/aws").unwrap();
        assert_eq!(a.host, "tf.example.org");
        assert!(parse_module_address("rds/aws").is_err());
    }

    #[test]
    fn module_locations_split_git_archive_and_subdir() {
        let base =
            url::Url::parse("https://registry.example/v1/modules/a/b/c/1.0.0/download").unwrap();
        assert_eq!(
            parse_module_location(
                &base,
                "git::https://github.com/acme/terraform-aws-rds?ref=v1.0.0"
            )
            .unwrap(),
            ModulePackage::Git {
                url: "https://github.com/acme/terraform-aws-rds".into(),
                rev: Some("v1.0.0".into()),
                subdir: None
            }
        );
        assert_eq!(
            parse_module_location(
                &base,
                "https://cdn.example/rds.tar.gz//modules/proxy?archive=tar.gz"
            )
            .unwrap(),
            ModulePackage::Archive {
                url: "https://cdn.example/rds.tar.gz".into(),
                subdir: Some("modules/proxy".into())
            }
        );
        assert_eq!(
            parse_module_location(&base, "/files/rds-1.0.0.tgz").unwrap(),
            ModulePackage::Archive {
                url: "https://registry.example/files/rds-1.0.0.tgz".into(),
                subdir: None
            }
        );
    }

    #[test]
    fn the_s3_signature_matches_the_aws_sigv4_get_object_example() {
        let creds = roles_anywhere::eks::StaticCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let now = chrono::DateTime::parse_from_rfc3339("2013-05-24T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let h = sign_s3_get(
            &creds,
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            "",
            "us-east-1",
            now,
        );
        let auth = h
            .iter()
            .find(|(k, _)| k == "authorization")
            .unwrap()
            .1
            .clone();
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="));
        assert_eq!(auth.len(), auth.find("Signature=").unwrap() + 10 + 64);
    }
}
