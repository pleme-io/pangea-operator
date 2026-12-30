use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::controller::ControllerState;
use crate::crd::InfrastructureTemplate;

pub const EXTERNAL_ID: &str = "XID-7731-in-no-output";

pub async fn state(server: &MockServer, workspaces: &std::path::Path) -> ControllerState {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = kube::Config::new(server.uri().parse().unwrap());
    ControllerState::new(
        kube::Client::try_from(config).unwrap(),
        Arc::new(crate::observability::Metrics::new()),
        crate::executor::ExecutorConfig {
            workspace_base: workspaces.to_path_buf(),
            ..Default::default()
        },
        Arc::new(crate::ruby::LavaCompilerBackend::default()),
        crate::controller::workspace_budget::BudgetConfig {
            per_scope: 1,
            global: 1,
        },
    )
    .await
    .unwrap()
}

pub fn not_found() -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_json(json!({
        "kind": "Status", "apiVersion": "v1", "status": "Failure",
        "reason": "NotFound", "message": "not here", "code": 404,
    }))
}

pub type SharedSecrets = Arc<Mutex<Vec<(&'static str, &'static str, &'static str)>>>;

pub async fn secrets(entries: Vec<(&'static str, &'static str, &'static str)>) -> MockServer {
    shared_secrets(Arc::new(Mutex::new(entries))).await
}

pub async fn shared_secrets(entries: SharedSecrets) -> MockServer {
    use base64::Engine;
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |r: &Request| {
            let entries = entries.lock().unwrap();
            let Some((name, key, value)) = entries.iter().find(|(name, _, _)| {
                r.url.path() == format!("/api/v1/namespaces/apps/secrets/{name}")
            }) else {
                return not_found();
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(value);
            ResponseTemplate::new(200).set_body_json(json!({
                "apiVersion": "v1", "kind": "Secret",
                "metadata": {"name": name, "namespace": "apps"},
                "data": {*key: encoded},
            }))
        })
        .mount(&server)
        .await;
    server
}

pub async fn whole_secret(name: &'static str, held: Value) -> MockServer {
    use base64::Engine;
    let encoded: serde_json::Map<String, Value> = held
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| {
            let v = base64::engine::general_purpose::STANDARD.encode(v.as_str().unwrap());
            (k.clone(), json!(v))
        })
        .collect();
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::path(format!(
        "/api/v1/namespaces/apps/secrets/{name}"
    )))
    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "apiVersion": "v1", "kind": "Secret",
        "metadata": {"name": name, "namespace": "apps"},
        "data": encoded,
    })))
    .mount(&server)
    .await;
    server
}

pub fn by_reference() -> InfrastructureTemplate {
    serde_json::from_value(by_reference_json()).unwrap()
}

pub fn by_reference_json() -> Value {
    json!({
        "apiVersion": "pangea.pleme.io/v1alpha1",
        "kind": "InfrastructureTemplate",
        "metadata": {"name": "site-net", "namespace": "apps"},
        "spec": {
            "source": {"inline": "{}"}, "dialect": "json", "pangeaNamespace": "env",
            "executor": "magma",
            "providerCredentials": {"aws": {
                "region": "us-east-2",
                "podIdentity": {},
                "roleArn": "arn:aws:iam::123456789012:role/site",
                "externalIdSecretRef": {"name": "site", "key": "external-id"},
            }},
        },
    })
}
