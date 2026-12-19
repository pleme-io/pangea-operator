use base64::Engine;
use serde_json::Value;

use super::fetch::{Fetcher, Request};
use super::remote::AwsSession;
use super::SourceError;

pub const GCS_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_only";

#[must_use]
pub fn sts_web_identity_request(
    role_arn: &str,
    session_name: &str,
    token: &str,
    region: Option<&str>,
) -> Request {
    let host = match region {
        Some(r) if !r.is_empty() => format!("https://sts.{r}.amazonaws.com/"),
        _ => "https://sts.amazonaws.com/".to_string(),
    };
    Request::post_form(
        host,
        &[
            ("Action", "AssumeRoleWithWebIdentity"),
            ("Version", "2011-06-15"),
            ("RoleArn", role_arn),
            ("RoleSessionName", session_name),
            ("WebIdentityToken", token),
            ("DurationSeconds", "900"),
        ],
    )
    .header("accept", "application/json")
}

pub fn parse_sts_json(body: &[u8]) -> Result<AwsSession, SourceError> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| SourceError::Credentials(format!("sts answer is not JSON: {e}")))?;
    let c =
        &v["AssumeRoleWithWebIdentityResponse"]["AssumeRoleWithWebIdentityResult"]["Credentials"];
    let field = |k: &str| {
        c[k].as_str()
            .map(str::to_string)
            .ok_or_else(|| SourceError::Credentials(format!("sts answer carries no {k}")))
    };
    Ok(AwsSession::new(
        field("AccessKeyId")?,
        field("SecretAccessKey")?,
        Some(field("SessionToken")?),
    ))
}

pub async fn web_identity_session(
    f: &Fetcher,
    role_arn: &str,
    session_name: &str,
    token_file: &str,
    region: Option<&str>,
) -> Result<AwsSession, SourceError> {
    let token = std::fs::read_to_string(token_file)
        .map_err(|e| SourceError::Credentials(format!("webIdentity token {token_file}: {e}")))?;
    let resp = f
        .ok(sts_web_identity_request(
            role_arn,
            session_name,
            token.trim(),
            region,
        ))
        .await?;
    parse_sts_json(&resp.body)
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn pem_der(pem: &str) -> Result<Vec<u8>, SourceError> {
    let body: String = pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    base64::engine::general_purpose::STANDARD
        .decode(body.trim())
        .map_err(|e| SourceError::Credentials(format!("service account private_key: {e}")))
}

pub fn service_account_assertion(
    cred: &Value,
    now_unix: i64,
) -> Result<(String, String), SourceError> {
    let email = cred["client_email"].as_str().ok_or_else(|| {
        SourceError::Credentials("service account JSON has no client_email".into())
    })?;
    let key = cred["private_key"].as_str().ok_or_else(|| {
        SourceError::Credentials("service account JSON has no private_key".into())
    })?;
    let token_uri = cred["token_uri"]
        .as_str()
        .unwrap_or("https://oauth2.googleapis.com/token")
        .to_string();
    let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = b64url(
        serde_json::json!({
            "iss": email,
            "scope": GCS_SCOPE,
            "aud": token_uri,
            "iat": now_unix,
            "exp": now_unix + 600,
        })
        .to_string()
        .as_bytes(),
    );
    let signing_input = format!("{header}.{claims}");
    let pair = ring::signature::RsaKeyPair::from_pkcs8(&pem_der(key)?)
        .map_err(|e| SourceError::Credentials(format!("service account private_key: {e}")))?;
    let mut sig = vec![0u8; pair.public().modulus_len()];
    pair.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        signing_input.as_bytes(),
        &mut sig,
    )
    .map_err(|_| SourceError::Credentials("service account signing failed".into()))?;
    Ok((token_uri, format!("{signing_input}.{}", b64url(&sig))))
}

fn access_token(body: &[u8], what: &str) -> Result<String, SourceError> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| SourceError::Credentials(format!("{what}: {e}")))?;
    v["access_token"]
        .as_str()
        .or_else(|| v["accessToken"].as_str())
        .map(str::to_string)
        .ok_or_else(|| SourceError::Credentials(format!("{what} carries no access token")))
}

pub async fn gcp_token(f: &Fetcher, cred_json: &str) -> Result<String, SourceError> {
    let cred: Value = serde_json::from_str(cred_json)
        .map_err(|e| SourceError::Credentials(format!("google credentials are not JSON: {e}")))?;
    match cred["type"].as_str() {
        Some("service_account") => {
            let (uri, assertion) =
                service_account_assertion(&cred, chrono::Utc::now().timestamp())?;
            let resp = f
                .ok(Request::post_form(
                    uri,
                    &[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                        ("assertion", &assertion),
                    ],
                ))
                .await?;
            access_token(&resp.body, "google token answer")
        }
        Some("external_account") => {
            let file = cred["credential_source"]["file"].as_str().ok_or_else(|| {
                SourceError::Credentials(
                    "external_account credentials need credential_source.file (a projected token)"
                        .into(),
                )
            })?;
            let subject = std::fs::read_to_string(file).map_err(|e| {
                SourceError::Credentials(format!("external_account token {file}: {e}"))
            })?;
            let sts_url = cred["token_url"]
                .as_str()
                .unwrap_or("https://sts.googleapis.com/v1/token");
            let audience = cred["audience"].as_str().unwrap_or_default();
            let subject_type = cred["subject_token_type"]
                .as_str()
                .unwrap_or("urn:ietf:params:oauth:token-type:jwt");
            let scope = if cred["service_account_impersonation_url"].is_string() {
                "https://www.googleapis.com/auth/cloud-platform"
            } else {
                GCS_SCOPE
            };
            let resp = f
                .ok(Request::post_json(
                    sts_url,
                    &serde_json::json!({
                        "grantType": "urn:ietf:params:oauth:grant-type:token-exchange",
                        "audience": audience,
                        "scope": scope,
                        "requestedTokenType": "urn:ietf:params:oauth:token-type:access_token",
                        "subjectToken": subject.trim(),
                        "subjectTokenType": subject_type,
                    }),
                ))
                .await?;
            let federated = access_token(&resp.body, "google sts answer")?;
            match cred["service_account_impersonation_url"].as_str() {
                None => Ok(federated),
                Some(url) => {
                    let resp = f
                        .ok(Request::post_json(
                            url,
                            &serde_json::json!({"scope": [GCS_SCOPE], "lifetime": "600s"}),
                        )
                        .header("authorization", format!("Bearer {federated}")))
                        .await?;
                    access_token(&resp.body, "google impersonation answer")
                }
            }
        }
        other => Err(SourceError::Credentials(format!(
            "google credentials type {other:?} is neither service_account nor external_account"
        ))),
    }
}

#[must_use]
pub fn docker_basic(config_json: &[u8], registry: &str) -> Option<String> {
    let v: Value = serde_json::from_slice(config_json).ok()?;
    let auths = v["auths"].as_object()?;
    let entry = auths.iter().find_map(|(k, e)| {
        let host = k
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap_or("");
        (host == registry).then_some(e)
    })?;
    if let Some(a) = entry["auth"].as_str() {
        return Some(a.to_string());
    }
    let (u, p) = (entry["username"].as_str()?, entry["password"].as_str()?);
    Some(base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sts_answers_parse_and_a_missing_field_is_refused() {
        let ok = serde_json::json!({"AssumeRoleWithWebIdentityResponse": {"AssumeRoleWithWebIdentityResult": {"Credentials": {
            "AccessKeyId": "ASIA", "SecretAccessKey": "s", "SessionToken": "t"
        }}}});
        let s = parse_sts_json(ok.to_string().as_bytes()).unwrap();
        assert_eq!(s.access_key_id, "ASIA");
        assert_eq!(s.session_token.as_deref(), Some("t"));
        let bad = serde_json::json!({"AssumeRoleWithWebIdentityResponse": {}});
        assert!(parse_sts_json(bad.to_string().as_bytes()).is_err());
    }

    #[test]
    fn the_sts_request_is_a_regional_form_post_naming_the_role() {
        let r =
            sts_web_identity_request("arn:aws:iam::1:role/r", "pangea", "tok", Some("us-west-2"));
        assert_eq!(r.method, "POST");
        assert_eq!(r.url, "https://sts.us-west-2.amazonaws.com/");
        let body = String::from_utf8(r.body.unwrap()).unwrap();
        assert!(body.contains("Action=AssumeRoleWithWebIdentity"));
        assert!(body.contains("RoleArn=arn%3Aaws%3Aiam%3A%3A1%3Arole%2Fr"));
    }

    #[test]
    fn docker_config_yields_basic_auth_for_its_registry_only() {
        let cfg =
            serde_json::json!({"auths": {"https://ghcr.io": {"username": "u", "password": "p"}}})
                .to_string();
        assert_eq!(
            docker_basic(cfg.as_bytes(), "ghcr.io").as_deref(),
            Some("dTpw")
        );
        assert_eq!(docker_basic(cfg.as_bytes(), "quay.io"), None);
    }

    #[test]
    fn a_service_account_without_a_key_is_refused() {
        let e =
            service_account_assertion(&serde_json::json!({"client_email": "a@b"}), 0).unwrap_err();
        assert!(e.to_string().contains("private_key"));
    }
}
