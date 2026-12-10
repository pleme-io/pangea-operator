use chrono::{DateTime, Utc};

use crate::eks::{sign_header_request, HeaderRequest, StaticCredentials};
use crate::{Error, Result, SignedRequest};

pub const CONTENT_TYPE: &str = "application/x-amz-json-1.1";

pub fn sign_kms(
    creds: &StaticCredentials,
    region: &str,
    action: &str,
    body: &str,
    now: DateTime<Utc>,
) -> SignedRequest {
    sign_header_request(
        creds,
        &HeaderRequest {
            method: "POST",
            host: &format!("kms.{region}.amazonaws.com"),
            path: "/",
            headers: vec![
                ("content-type".into(), CONTENT_TYPE.into()),
                ("x-amz-target".into(), format!("TrentService.{action}")),
            ],
            body,
        },
        region,
        "kms",
        now,
    )
}

pub async fn call(
    creds: &StaticCredentials,
    region: &str,
    action: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    let signed = sign_kms(creds, region, action, &body.to_string(), Utc::now());
    let client = reqwest::Client::new();
    let mut req = client.post(&signed.url).body(signed.body.clone());
    for (k, v) in signed.headers.iter().filter(|(k, _)| k != "host") {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| Error::Request(format!("kms {action} request failed: {e}")))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| Error::Request(format!("kms {action} body unreadable: {e}")))?;
    if !status.is_success() {
        return Err(Error::Response(format!(
            "kms {action} refused ({}): {}",
            status.as_u16(),
            String::from_utf8_lossy(&bytes)
        )));
    }
    if bytes.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::Response(format!("kms {action} response is not JSON: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn creds() -> StaticCredentials {
        StaticCredentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        }
    }

    #[test]
    fn a_kms_call_is_a_signed_json_post_to_trent_service() {
        let at = Utc.with_ymd_and_hms(2026, 12, 10, 4, 0, 0).unwrap();
        let r = sign_kms(&creds(), "us-east-1", "CancelKeyDeletion", r#"{"KeyId":"k"}"#, at);
        assert_eq!(r.url, "https://kms.us-east-1.amazonaws.com/");
        assert_eq!(r.body, r#"{"KeyId":"k"}"#);
        let header = |name: &str| {
            r.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert_eq!(header("x-amz-target"), "TrentService.CancelKeyDeletion");
        assert_eq!(header("content-type"), CONTENT_TYPE);
        assert!(header("authorization").starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261210/us-east-1/kms/aws4_request, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-target, Signature="
        ));
        assert!(r.string_to_sign.starts_with("AWS4-HMAC-SHA256\n20261210T040000Z\n"));
    }
}
