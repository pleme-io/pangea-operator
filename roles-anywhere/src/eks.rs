use base64::Engine;
use chrono::{DateTime, Utc};
use ring::hmac;

use crate::{hex_lower, sha256_hex, Error, Result, SignedRequest};

pub const TOKEN_PREFIX: &str = "k8s-aws-v1.";
pub const CLUSTER_ID_HEADER: &str = "x-k8s-aws-id";
pub const TOKEN_EXPIRES_SECONDS: u32 = 900;

#[derive(Clone, PartialEq, Eq)]
pub struct StaticCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for StaticCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticCredentials")
            .field("access_key_id", &self.access_key_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterAccess {
    pub endpoint: String,
    pub certificate_authority_pem: String,
}

pub fn uri_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> Vec<u8> {
    let step = |key: &[u8], data: &str| -> Vec<u8> {
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
            .as_ref()
            .to_vec()
    };
    let k_date = step(format!("AWS4{secret}").as_bytes(), date);
    let k_region = step(&k_date, region);
    let k_service = step(&k_region, service);
    step(&k_service, "aws4_request")
}

fn hmac_hex(key: &[u8], data: &str) -> String {
    hex_lower(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes()).as_ref())
}

pub fn presign_get_caller_identity(
    creds: &StaticCredentials,
    cluster_name: &str,
    region: &str,
    now: DateTime<Utc>,
) -> String {
    let host = format!("sts.{region}.amazonaws.com");
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let scope = format!("{date}/{region}/sts/aws4_request");
    let signed_headers = format!("host;{CLUSTER_ID_HEADER}");

    let mut query: Vec<(String, String)> = vec![
        ("Action".into(), "GetCallerIdentity".into()),
        ("Version".into(), "2011-06-15".into()),
        ("X-Amz-Algorithm".into(), "AWS4-HMAC-SHA256".into()),
        (
            "X-Amz-Credential".into(),
            format!("{}/{scope}", creds.access_key_id),
        ),
        ("X-Amz-Date".into(), amz_date.clone()),
        ("X-Amz-Expires".into(), TOKEN_EXPIRES_SECONDS.to_string()),
        ("X-Amz-SignedHeaders".into(), signed_headers.clone()),
    ];
    if let Some(t) = &creds.session_token {
        query.push(("X-Amz-Security-Token".into(), t.clone()));
    }
    query.sort();
    let canonical_query = query
        .iter()
        .map(|(k, v)| format!("{}={}", uri_encode(k), uri_encode(v)))
        .collect::<Vec<_>>()
        .join("&");

    let canonical_request = format!(
        "GET\n/\n{canonical_query}\nhost:{host}\n{CLUSTER_ID_HEADER}:{cluster_name}\n\n{signed_headers}\n{}",
        sha256_hex(b"")
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let signature = hmac_hex(
        &signing_key(&creds.secret_access_key, &date, region, "sts"),
        &string_to_sign,
    );
    format!("https://{host}/?{canonical_query}&X-Amz-Signature={signature}")
}

pub fn token(
    creds: &StaticCredentials,
    cluster_name: &str,
    region: &str,
    now: DateTime<Utc>,
) -> String {
    let url = presign_get_caller_identity(creds, cluster_name, region, now);
    format!(
        "{TOKEN_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(url.as_bytes())
    )
}

pub fn sign_describe_cluster(
    creds: &StaticCredentials,
    cluster_name: &str,
    region: &str,
    now: DateTime<Utc>,
) -> SignedRequest {
    sign_header_request(
        creds,
        &HeaderRequest {
            method: "GET",
            host: &format!("eks.{region}.amazonaws.com"),
            path: &format!("/clusters/{}", uri_encode(cluster_name)),
            headers: Vec::new(),
            body: "",
        },
        region,
        "eks",
        now,
    )
}

pub struct HeaderRequest<'a> {
    pub method: &'a str,
    pub host: &'a str,
    pub path: &'a str,
    pub headers: Vec<(String, String)>,
    pub body: &'a str,
}

pub fn sign_header_request(
    creds: &StaticCredentials,
    req: &HeaderRequest<'_>,
    region: &str,
    service: &str,
    now: DateTime<Utc>,
) -> SignedRequest {
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let payload_hash = sha256_hex(req.body.as_bytes());

    let mut headers: Vec<(String, String)> = vec![
        ("host".into(), req.host.to_string()),
        ("x-amz-content-sha256".into(), payload_hash.clone()),
        ("x-amz-date".into(), amz_date.clone()),
    ];
    headers.extend(
        req.headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone())),
    );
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
    let canonical_request = format!(
        "{}\n{}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        req.method, req.path
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let key = signing_key(&creds.secret_access_key, &date, region, service);
    let signature = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, &key),
        string_to_sign.as_bytes(),
    )
    .as_ref()
    .to_vec();
    headers.push((
        "authorization".into(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={}",
            creds.access_key_id,
            hex_lower(&signature)
        ),
    ));
    SignedRequest {
        url: format!("https://{}{}", req.host, req.path),
        headers,
        body: req.body.to_string(),
        string_to_sign,
        signature,
    }
}

pub fn pem_from_certificate_data(data: &str) -> Result<String> {
    let trimmed = data.trim();
    if trimmed.starts_with("-----BEGIN ") {
        return Ok(format!("{trimmed}\n"));
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|e| {
            Error::Material(format!(
                "certificate authority data is neither PEM nor base64: {e}"
            ))
        })?;
    let text = String::from_utf8(decoded).map_err(|_| {
        Error::Material("certificate authority data decodes to non-UTF-8 bytes".into())
    })?;
    let text = text.trim();
    if !text.starts_with("-----BEGIN ") {
        return Err(Error::Material(
            "certificate authority data decodes to something other than PEM".into(),
        ));
    }
    Ok(format!("{text}\n"))
}

pub fn parse_describe_cluster(body: &[u8]) -> Result<ClusterAccess> {
    let v: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| Error::Response(format!("DescribeCluster response is not JSON: {e}")))?;
    let cluster = v
        .get("cluster")
        .ok_or_else(|| Error::Response("DescribeCluster response has no cluster".into()))?;
    let endpoint = cluster
        .get("endpoint")
        .and_then(|e| e.as_str())
        .filter(|e| !e.is_empty())
        .ok_or_else(|| Error::Response("DescribeCluster cluster has no endpoint yet".into()))?;
    let ca = cluster
        .get("certificateAuthority")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.as_str())
        .ok_or_else(|| {
            Error::Response("DescribeCluster cluster has no certificateAuthority.data yet".into())
        })?;
    Ok(ClusterAccess {
        endpoint: endpoint.to_string(),
        certificate_authority_pem: pem_from_certificate_data(ca)?,
    })
}

pub async fn describe_cluster(
    creds: &StaticCredentials,
    cluster_name: &str,
    region: &str,
) -> Result<ClusterAccess> {
    let signed = sign_describe_cluster(creds, cluster_name, region, Utc::now());
    let client = reqwest::Client::new();
    let mut req = client.get(&signed.url);
    for (k, v) in signed.headers.iter().filter(|(k, _)| k != "host") {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| Error::Request(format!("eks DescribeCluster request failed: {e}")))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| Error::Request(format!("eks DescribeCluster body unreadable: {e}")))?;
    if !status.is_success() {
        return Err(Error::Response(format!(
            "eks DescribeCluster {cluster_name} refused ({}): {}",
            status.as_u16(),
            String::from_utf8_lossy(&bytes)
        )));
    }
    parse_describe_cluster(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIBfixture\n-----END CERTIFICATE-----";

    fn creds(token: Option<&str>) -> StaticCredentials {
        StaticCredentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: token.map(str::to_string),
        }
    }

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 9, 22, 0, 0).unwrap()
    }

    fn decoded_url(t: &str) -> String {
        let body = t.strip_prefix(TOKEN_PREFIX).expect("token prefix");
        String::from_utf8(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(body)
                .expect("base64url without padding"),
        )
        .unwrap()
    }

    #[test]
    fn signing_key_matches_the_aws_documented_derivation() {
        let k = signing_key(
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "20120215",
            "us-east-1",
            "iam",
        );
        assert_eq!(
            hex_lower(&k),
            "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d"
        );
    }

    #[test]
    fn token_is_the_eks_get_token_shape() {
        let t = token(&creds(None), "fleet-eks", "us-east-2", at());
        assert!(t.starts_with("k8s-aws-v1."));
        assert!(!t.contains('='));
        assert!(!t.contains('+') && !t.contains('/'));
        let url = decoded_url(&t);
        assert!(url.starts_with("https://sts.us-east-2.amazonaws.com/?Action=GetCallerIdentity&Version=2011-06-15&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIDEXAMPLE%2F20261209%2Fus-east-2%2Fsts%2Faws4_request&X-Amz-Date=20261209T220000Z&X-Amz-Expires=900&X-Amz-SignedHeaders=host%3Bx-k8s-aws-id&X-Amz-Signature="));
        let sig = url.rsplit("X-Amz-Signature=").next().unwrap();
        assert_eq!(sig.len(), 64);
        assert!(sig.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn token_is_deterministic_for_one_instant_and_binds_the_cluster() {
        let a = token(&creds(None), "fleet-eks", "us-east-2", at());
        assert_eq!(a, token(&creds(None), "fleet-eks", "us-east-2", at()));
        assert_ne!(a, token(&creds(None), "other", "us-east-2", at()));
    }

    #[test]
    fn a_session_token_is_signed_into_the_query() {
        let url = decoded_url(&token(&creds(Some("tok/en+")), "c", "us-east-2", at()));
        assert!(url.contains("&X-Amz-Security-Token=tok%2Fen%2B&"));
    }

    #[test]
    fn describe_cluster_is_signed_for_the_eks_service() {
        let r = sign_describe_cluster(&creds(Some("t")), "fleet-eks", "us-east-2", at());
        assert_eq!(
            r.url,
            "https://eks.us-east-2.amazonaws.com/clusters/fleet-eks"
        );
        let auth = &r
            .headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .unwrap()
            .1;
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261209/us-east-2/eks/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token, Signature="
        ));
        assert_eq!(r.signature.len(), 32);
    }

    #[test]
    fn certificate_data_is_accepted_as_pem_or_base64_of_pem() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(PEM);
        assert_eq!(pem_from_certificate_data(PEM).unwrap(), format!("{PEM}\n"));
        assert_eq!(pem_from_certificate_data(&b64).unwrap(), format!("{PEM}\n"));
        assert!(pem_from_certificate_data("bm90IGEgY2VydA==").is_err());
        assert!(pem_from_certificate_data("%%%").is_err());
    }

    #[test]
    fn describe_cluster_response_yields_endpoint_and_pem() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(PEM);
        let body = serde_json::json!({"cluster": {"endpoint": "https://X.gr7.us-east-2.eks.amazonaws.com", "certificateAuthority": {"data": b64}}});
        let access = parse_describe_cluster(body.to_string().as_bytes()).unwrap();
        assert_eq!(access.endpoint, "https://X.gr7.us-east-2.eks.amazonaws.com");
        assert_eq!(access.certificate_authority_pem, format!("{PEM}\n"));
        let creating = serde_json::json!({"cluster": {"status": "CREATING"}});
        assert!(parse_describe_cluster(creating.to_string().as_bytes()).is_err());
    }

    #[test]
    fn debug_never_prints_the_secret() {
        let s = format!("{:?}", creds(Some("t")));
        assert!(!s.contains("EXAMPLEKEY"));
    }
}
