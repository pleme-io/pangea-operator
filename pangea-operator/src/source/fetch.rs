use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::{SourceError, SourceKind, SourcePolicy};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl Request {
    #[must_use]
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET",
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    #[must_use]
    pub fn header(mut self, k: &str, v: impl Into<String>) -> Self {
        self.headers.push((k.to_string(), v.into()));
        self
    }

    #[must_use]
    pub fn post_form(url: impl Into<String>, form: &[(&str, &str)]) -> Self {
        let body = form
            .iter()
            .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        Self {
            method: "POST",
            url: url.into(),
            headers: vec![(
                "content-type".to_string(),
                "application/x-www-form-urlencoded".to_string(),
            )],
            body: Some(body.into_bytes()),
        }
    }

    #[must_use]
    pub fn post_json(url: impl Into<String>, body: &serde_json::Value) -> Self {
        Self {
            method: "POST",
            url: url.into(),
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: Some(body.to_string().into_bytes()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl Response {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

#[derive(Debug)]
pub enum TransportError {
    TooLarge,
    TimedOut,
    Other(String),
}

#[async_trait]
pub trait Transport: Send + Sync {
    async fn send(
        &self,
        req: &Request,
        limit: u64,
        timeout: Duration,
    ) -> Result<Response, TransportError>;
}

pub struct HttpTransport {
    client: reqwest::Client,
}

impl HttpTransport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::limited(5))
                .build()
                .unwrap_or_default(),
        }
    }
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Transport for HttpTransport {
    async fn send(
        &self,
        req: &Request,
        limit: u64,
        timeout: Duration,
    ) -> Result<Response, TransportError> {
        let run = async {
            let method = reqwest::Method::from_bytes(req.method.as_bytes())
                .map_err(|e| TransportError::Other(e.to_string()))?;
            let mut b = self.client.request(method, &req.url);
            for (k, v) in &req.headers {
                b = b.header(k, v);
            }
            if let Some(body) = &req.body {
                b = b.body(body.clone());
            }
            let mut resp = b
                .send()
                .await
                .map_err(|e| TransportError::Other(e.to_string()))?;
            if resp.content_length().is_some_and(|n| n > limit) {
                return Err(TransportError::TooLarge);
            }
            let status = resp.status().as_u16();
            let headers = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|v| (k.as_str().to_ascii_lowercase(), v.to_string()))
                })
                .collect();
            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| TransportError::Other(e.to_string()))?
            {
                body.extend_from_slice(&chunk);
                if body.len() as u64 > limit {
                    return Err(TransportError::TooLarge);
                }
            }
            Ok(Response {
                status,
                headers,
                body,
            })
        };
        tokio::time::timeout(timeout, run)
            .await
            .map_err(|_| TransportError::TimedOut)?
    }
}

#[derive(Clone)]
pub struct Fetcher {
    pub transport: Arc<dyn Transport>,
    pub kind: SourceKind,
    pub policy: SourcePolicy,
}

impl Fetcher {
    #[must_use]
    pub fn new(transport: Arc<dyn Transport>, kind: SourceKind, policy: SourcePolicy) -> Self {
        Self {
            transport,
            kind,
            policy,
        }
    }

    pub fn admit(&self, value: &str) -> Result<(), SourceError> {
        if self.policy.admits(value) {
            Ok(())
        } else {
            Err(SourceError::NotAllowlisted {
                kind: self.kind,
                value: value.to_string(),
            })
        }
    }

    pub async fn send(&self, req: Request) -> Result<Response, SourceError> {
        let url = url::Url::parse(&req.url).map_err(|e| SourceError::Fetch {
            kind: self.kind,
            target: req.url.clone(),
            reason: e.to_string(),
        })?;
        if url.scheme() != "https" {
            return Err(SourceError::Fetch {
                kind: self.kind,
                target: req.url.clone(),
                reason: "only https URLs are fetched".to_string(),
            });
        }
        self.transport
            .send(
                &req,
                self.policy.max_bytes,
                Duration::from_secs(self.policy.timeout_secs),
            )
            .await
            .map_err(|e| match e {
                TransportError::TooLarge => SourceError::TooLarge {
                    kind: self.kind,
                    limit: self.policy.max_bytes,
                },
                TransportError::TimedOut => SourceError::TimedOut {
                    kind: self.kind,
                    secs: self.policy.timeout_secs,
                },
                TransportError::Other(reason) => SourceError::Fetch {
                    kind: self.kind,
                    target: redact(&req.url),
                    reason,
                },
            })
    }

    pub async fn ok(&self, req: Request) -> Result<Response, SourceError> {
        let target = redact(&req.url);
        let resp = self.send(req).await?;
        if (200..300).contains(&resp.status) {
            Ok(resp)
        } else {
            Err(SourceError::Fetch {
                kind: self.kind,
                target,
                reason: format!("HTTP {}", resp.status),
            })
        }
    }

    pub async fn verified(
        &self,
        req: Request,
        sha256_hex: Option<&str>,
    ) -> Result<Vec<u8>, SourceError> {
        let target = redact(&req.url);
        let resp = self.ok(req).await?;
        if let Some(expected) = sha256_hex {
            super::bundle::verify(&target, &resp.body, expected)?;
        }
        Ok(resp.body)
    }
}

#[must_use]
pub fn redact(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            u.set_query(None);
            let _ = u.set_password(None);
            u.to_string()
        }
        Err(_) => url.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeTransport {
        pub routes: Mutex<BTreeMap<String, Response>>,
        pub seen: Mutex<Vec<Request>>,
    }

    impl FakeTransport {
        pub fn route(&self, prefix: &str, status: u16, headers: &[(&str, &str)], body: Vec<u8>) {
            self.routes.lock().unwrap().insert(
                prefix.to_string(),
                Response {
                    status,
                    headers: headers
                        .iter()
                        .map(|(k, v)| (k.to_ascii_lowercase(), (*v).to_string()))
                        .collect(),
                    body,
                },
            );
        }
    }

    #[async_trait]
    impl Transport for FakeTransport {
        async fn send(
            &self,
            req: &Request,
            limit: u64,
            _timeout: Duration,
        ) -> Result<Response, TransportError> {
            self.seen.lock().unwrap().push(req.clone());
            let routes = self.routes.lock().unwrap();
            let hit = routes
                .iter()
                .filter(|(k, _)| req.url.starts_with(k.as_str()))
                .max_by_key(|(k, _)| k.len())
                .map(|(_, v)| v.clone())
                .unwrap_or(Response {
                    status: 404,
                    ..Response::default()
                });
            if hit.body.len() as u64 > limit {
                return Err(TransportError::TooLarge);
            }
            Ok(hit)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeTransport;
    use super::*;

    fn fetcher(t: Arc<FakeTransport>, policy: SourcePolicy) -> Fetcher {
        Fetcher::new(t, SourceKind::Https, policy)
    }

    #[tokio::test]
    async fn a_body_past_max_bytes_is_refused_naming_the_key() {
        let t = Arc::new(FakeTransport::default());
        t.route("https://h/", 200, &[], vec![0; 64]);
        let mut p = SourcePolicy::default();
        p.max_bytes = 10;
        let e = fetcher(t, p)
            .ok(Request::get("https://h/x"))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("sources.https.max_bytes"));
    }

    #[tokio::test]
    async fn a_digest_mismatch_returns_no_bytes() {
        let t = Arc::new(FakeTransport::default());
        t.route("https://h/", 200, &[], b"tampered".to_vec());
        let want = super::super::bundle::sha256_hex(b"original");
        let e = fetcher(t, SourcePolicy::default())
            .verified(Request::get("https://h/x?sig=secret"), Some(&want))
            .await
            .unwrap_err();
        let text = e.to_string();
        assert!(text.starts_with("DigestMismatch"));
        assert!(!text.contains("secret"));
    }

    #[tokio::test]
    async fn the_http_transport_gives_up_at_its_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let r = HttpTransport::new()
            .send(
                &Request::get(format!("http://{addr}/x")),
                1024,
                Duration::from_millis(300),
            )
            .await;
        hold.abort();
        assert!(matches!(r, Err(TransportError::TimedOut)));
    }

    struct Slow;

    #[async_trait]
    impl Transport for Slow {
        async fn send(
            &self,
            _req: &Request,
            _limit: u64,
            _timeout: Duration,
        ) -> Result<Response, TransportError> {
            Err(TransportError::TimedOut)
        }
    }

    #[tokio::test]
    async fn a_timeout_is_refused_naming_the_key() {
        let mut p = SourcePolicy::default();
        p.timeout_secs = 7;
        let e = Fetcher::new(Arc::new(Slow), SourceKind::S3, p)
            .ok(Request::get("https://b.s3.amazonaws.com/k"))
            .await
            .unwrap_err();
        assert_eq!(
            e,
            SourceError::TimedOut {
                kind: SourceKind::S3,
                secs: 7
            }
        );
        assert!(e.to_string().contains("sources.s3.timeout_secs"));
    }

    #[test]
    fn the_allowlist_refuses_a_host_outside_it() {
        let mut p = SourcePolicy::default();
        p.allowed = vec!["*.example.org".into()];
        let f = fetcher(Arc::new(FakeTransport::default()), p);
        assert!(f.admit("cdn.example.org").is_ok());
        let e = f.admit("evil.test").unwrap_err();
        assert!(e.to_string().contains("sources.https.allowed"));
    }
}
