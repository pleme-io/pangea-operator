use crate::crd::InfrastructureTemplate;
use crate::error::{Error, Result};
use chrono::{DateTime, Utc};
use k8s_openapi::api::core::v1::Secret;
use kube::api::Api;
use kube::ResourceExt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub fn key_from_secret(
    secret: &Secret,
    namespace: &str,
    name: &str,
    key: &str,
    context: &str,
) -> Result<String> {
    let data = secret.data.as_ref().ok_or_else(|| {
        Error::Config(format!("{context}: secret {namespace}/{name} has no data"))
    })?;
    data.get(key)
        .map(|v| String::from_utf8_lossy(&v.0).to_string())
        .ok_or_else(|| {
            Error::Config(format!(
                "{context}: key '{key}' not found in secret {namespace}/{name}"
            ))
        })
}

static BLIND_SECRET_READS: AtomicBool = AtomicBool::new(true);

pub fn set_blind_secret_reads(on: bool) {
    BLIND_SECRET_READS.store(on, Ordering::Relaxed);
}

#[must_use]
pub fn blind_secret_reads() -> bool {
    BLIND_SECRET_READS.load(Ordering::Relaxed)
}

fn not_found(namespace: &str, name: &str) -> Error {
    Error::SecretNotFound {
        namespace: namespace.to_string(),
        name: name.to_string(),
    }
}

#[must_use]
pub fn unreadable(namespace: &str, name: &str, cause: &kube::Error, blind: bool) -> Error {
    if !blind {
        return not_found(namespace, name);
    }
    Error::SecretUnreadable {
        namespace: namespace.to_string(),
        name: name.to_string(),
        cause: cause.to_string(),
    }
}

pub async fn get_secret(api: &Api<Secret>, namespace: &str, name: &str) -> Result<Secret> {
    let blind = blind_secret_reads();
    match api.get_opt(name).await {
        Ok(Some(found)) => Ok(found),
        Ok(None) if !blind => Err(not_found(namespace, name)),
        Ok(None) => match api.get_opt(name).await {
            Ok(Some(found)) => Ok(found),
            Ok(None) => Err(not_found(namespace, name)),
            Err(e) => Err(unreadable(namespace, name, &e, blind)),
        },
        Err(e) => Err(unreadable(namespace, name, &e, blind)),
    }
}

pub const ABSENCE_GRACE: chrono::Duration = chrono::Duration::minutes(15);

#[must_use]
pub fn used_before(template: &InfrastructureTemplate) -> bool {
    template
        .status
        .as_ref()
        .is_some_and(|s| s.cycle_count > 0 || s.last_planned_at.is_some())
}

fn absent_secret(e: &Error) -> Option<(&str, &str)> {
    match e {
        Error::SecretNotFound { namespace, name } => Some((namespace, name)),
        Error::WithContext { source, .. } => absent_secret(source),
        _ => None,
    }
}

#[must_use]
pub fn keeps_phase(e: &Error) -> bool {
    match e {
        Error::SecretUnreadable { .. } => true,
        Error::WithContext { source, .. } => keeps_phase(source),
        _ => false,
    }
}

#[derive(Default)]
pub struct Absences(Mutex<HashMap<String, DateTime<Utc>>>);

impl Absences {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, DateTime<Utc>>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn judge(
        &self,
        template: &str,
        e: Error,
        used_before: bool,
        blind: bool,
        now: DateTime<Utc>,
    ) -> Error {
        let Some((namespace, name)) = absent_secret(&e) else {
            return e;
        };
        if !blind || !used_before {
            return e;
        }
        let key = [template, namespace, name].join("/");
        let first = *self.lock().entry(key).or_insert(now);
        if now - first > ABSENCE_GRACE {
            return e;
        }
        Error::SecretUnreadable {
            namespace: namespace.to_string(),
            name: name.to_string(),
            cause: format!(
                "absent on two reads since {}, but this template used it before; read as blind for up to {} min",
                first.to_rfc3339(),
                ABSENCE_GRACE.num_minutes()
            ),
        }
    }

    pub fn forget(&self, template: &str) {
        let prefix = [template, ""].join("/");
        self.lock().retain(|k, _| !k.starts_with(&prefix));
    }
}

static ABSENCES: std::sync::LazyLock<Absences> = std::sync::LazyLock::new(Absences::default);

#[must_use]
pub fn judge_failure(template: &InfrastructureTemplate, e: Error) -> Error {
    ABSENCES.judge(
        &template_key(template),
        e,
        used_before(template),
        blind_secret_reads(),
        Utc::now(),
    )
}

pub fn forget_absences(template: &InfrastructureTemplate) {
    ABSENCES.forget(&template_key(template));
}

fn template_key(template: &InfrastructureTemplate) -> String {
    [
        template.namespace().unwrap_or_default(),
        template.name_any(),
    ]
    .join("/")
}

pub async fn read_secret_key(
    client: &kube::Client,
    namespace: &str,
    name: &str,
    key: &str,
    context: &str,
) -> Result<String> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let found = get_secret(&api, namespace, name).await?;
    key_from_secret(&found, namespace, name, key, context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::ByteString;
    use std::collections::BTreeMap;

    fn secret(pairs: &[(&str, &str)]) -> Secret {
        Secret {
            data: Some(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), ByteString(v.as_bytes().to_vec())))
                    .collect::<BTreeMap<_, _>>(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn reads_the_named_key() {
        let s = secret(&[("k", "v")]);
        assert_eq!(key_from_secret(&s, "ns", "s", "k", "ctx").unwrap(), "v");
    }

    #[test]
    fn a_missing_key_names_its_coordinates_and_not_any_value() {
        let s = secret(&[("other", "fixture-value-123")]);
        let e = key_from_secret(&s, "ns", "s", "k", "secretVariables[X]")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("secretVariables[X]") && e.contains("ns/s") && e.contains("'k'"),
            "{e}"
        );
        assert!(!e.contains("fixture-value-123"), "{e}");
    }

    #[test]
    fn a_secret_without_data_is_refused() {
        let s = Secret::default();
        assert!(key_from_secret(&s, "ns", "s", "k", "ctx")
            .unwrap_err()
            .to_string()
            .contains("has no data"));
    }

    const SECRET_PATH: &str = "/api/v1/namespaces/pleme-io-opensource/secrets/github-api-token";

    static SWITCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn api_at(uri: &str) -> Api<Secret> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let config = kube::Config::new(uri.parse().expect("a uri"));
        let client = kube::Client::try_from(config).expect("a client");
        Api::namespaced(client, "pleme-io-opensource")
    }

    fn found_body() -> serde_json::Value {
        serde_json::json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "github-api-token", "namespace": "pleme-io-opensource"},
            "data": {"token": "dG9rZW4="}
        })
    }

    fn not_found_body() -> serde_json::Value {
        serde_json::json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "message": "secrets \"github-api-token\" not found", "reason": "NotFound", "code": 404
        })
    }

    async fn server(not_found_answers: u64) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path(SECRET_PATH))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_json(not_found_body()))
            .up_to_n_times(not_found_answers)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path(SECRET_PATH))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(found_body()))
            .mount(&server)
            .await;
        server
    }

    async fn read(api: &Api<Secret>) -> Result<Secret> {
        get_secret(api, "pleme-io-opensource", "github-api-token").await
    }

    fn template(cycles: u64) -> InfrastructureTemplate {
        let mut t: InfrastructureTemplate = serde_json::from_value(serde_json::json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "InfrastructureTemplate",
            "metadata": {"name": "pleme-io-github-repos-kigi", "namespace": "default"},
            "spec": {"source": {}, "pangeaNamespace": "ns"}
        }))
        .unwrap();
        t.status = Some(crate::crd::InfrastructureTemplateStatus {
            cycle_count: cycles,
            ..Default::default()
        });
        t
    }

    fn absent() -> Error {
        not_found("pleme-io-opensource", "github-api-token")
    }

    #[tokio::test]
    async fn receipt_2026_11_11_a_store_that_answers_not_found_once_for_an_existing_secret_is_read_again(
    ) {
        let _g = SWITCH.lock().await;
        let server = server(1).await;
        let api = api_at(&server.uri());
        let found = read(&api).await.expect("the second read finds it");
        assert_eq!(found.metadata.name.as_deref(), Some("github-api-token"));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn absent_on_both_reads_is_not_found() {
        let _g = SWITCH.lock().await;
        let server = server(2).await;
        let e = read(&api_at(&server.uri())).await.unwrap_err();
        assert!(matches!(e, Error::SecretNotFound { .. }), "{e}");
        assert!(!keeps_phase(&e));
    }

    #[tokio::test]
    async fn receipt_2026_11_11_an_unreachable_api_server_is_blind_not_absent() {
        let _g = SWITCH.lock().await;
        let api = api_at("http://127.0.0.1:1");
        let e = read(&api).await.unwrap_err();
        assert!(matches!(e, Error::SecretUnreadable { .. }), "{e}");
        assert!(keeps_phase(&e));
        assert!(e.is_retryable());
        set_blind_secret_reads(false);
        let off = read(&api).await.unwrap_err();
        let off_once = read(&api_at(&server(1).await.uri())).await.unwrap_err();
        set_blind_secret_reads(true);
        assert!(matches!(off, Error::SecretNotFound { .. }), "{off}");
        assert!(
            matches!(off_once, Error::SecretNotFound { .. }),
            "{off_once}"
        );
    }

    #[test]
    fn receipt_2026_11_11_absence_of_a_credential_the_template_used_is_blind_within_the_grace() {
        let a = Absences::default();
        let t0 = Utc::now();
        let e = a.judge("default/t", absent(), true, true, t0);
        assert!(keeps_phase(&e), "{e}");
        let later = a.judge("default/t", absent(), true, true, t0 + ABSENCE_GRACE);
        assert!(keeps_phase(&later));
        let past = a.judge(
            "default/t",
            absent(),
            true,
            true,
            t0 + ABSENCE_GRACE + chrono::Duration::seconds(1),
        );
        assert!(matches!(past, Error::SecretNotFound { .. }));
        a.forget("default/t");
        let fresh = a.judge(
            "default/t",
            absent(),
            true,
            true,
            t0 + ABSENCE_GRACE + chrono::Duration::seconds(1),
        );
        assert!(keeps_phase(&fresh));
        let wrapped = a.judge("default/u", absent().context("compile"), true, true, t0);
        assert!(keeps_phase(&wrapped));
    }

    #[test]
    fn absence_is_believed_for_a_new_template_with_the_switch_off_and_for_other_errors() {
        let a = Absences::default();
        let t0 = Utc::now();
        assert!(!keeps_phase(&a.judge(
            "default/t",
            absent(),
            false,
            true,
            t0
        )));
        assert!(!keeps_phase(&a.judge(
            "default/t",
            absent(),
            true,
            false,
            t0
        )));
        let other = a.judge("default/t", Error::Config("x".into()), true, true, t0);
        assert!(matches!(other, Error::Config(_)));
        a.forget("default/other");
        assert!(keeps_phase(&a.judge("default/t", absent(), true, true, t0)));
    }

    #[test]
    fn a_template_has_used_its_credentials_once_it_has_cycled_or_planned() {
        assert!(!used_before(&template(0)));
        assert!(used_before(&template(2)));
        let mut planned = template(0);
        planned.status.as_mut().unwrap().last_planned_at = Some(Utc::now());
        assert!(used_before(&planned));
        let mut bare = template(0);
        bare.status = None;
        assert!(!used_before(&bare));
    }

    #[tokio::test]
    async fn judge_failure_keeps_the_phase_of_a_template_that_used_the_secret() {
        let _g = SWITCH.lock().await;
        assert!(keeps_phase(&judge_failure(&template(2), absent())));
        assert!(!keeps_phase(&judge_failure(&template(0), absent())));
        forget_absences(&template(2));
        assert!(blind_secret_reads());
    }
}
