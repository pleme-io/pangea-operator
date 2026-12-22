use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use super::dialect::normalize_json_text;
use super::{DialectsConfig, SourceError};
use crate::crd::Dialect;
use crate::ruby::{BackendError, HttpCompilerBackend, ModuleCompileRequest};

/// A Go module bound for the go dialect's compiler: `files` keyed by path under the module root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoModule {
    pub entry: String,
    pub files: BTreeMap<String, String>,
}

impl GoModule {
    #[must_use]
    pub fn request(&self) -> ModuleCompileRequest {
        ModuleCompileRequest {
            template_path: self.entry.clone(),
            files: self.files.clone(),
            variables: None,
        }
    }
}

fn client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new).clone()
}

/// Compiles the module through `dialects.go.backend_url` and returns its Terraform JSON, normalized like the json dialect.
pub async fn compile(module: &GoModule, cfg: &DialectsConfig) -> Result<String, SourceError> {
    let url = cfg
        .go
        .backend_url
        .as_deref()
        .ok_or(SourceError::DialectUnconfigured(Dialect::Go))?;
    let backend = HttpCompilerBackend::new(client(), url.trim_end_matches('/'))
        .with_compile_timeout(Duration::from_secs(cfg.go.timeout_secs));
    let result = backend
        .compile_module(&module.request())
        .await
        .map_err(|e| match e {
            BackendError::Transport(m) => {
                SourceError::CompilerUnreachable(format!("dialect go: {m}"))
            }
            other => SourceError::Compile(format!("dialect go: {other}")),
        })?;
    normalize_json_text(&result.terraform_json, cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn module() -> GoModule {
        GoModule {
            entry: "main.go".into(),
            files: BTreeMap::from([
                ("go.mod".into(), "module t\n\ngo 1.26.0\n".into()),
                ("main.go".into(), "package main\n\nfunc main() {}\n".into()),
            ]),
        }
    }

    fn configured(url: &str) -> DialectsConfig {
        let mut cfg = DialectsConfig::default();
        cfg.go.backend_url = Some(url.to_string());
        cfg
    }

    #[test]
    fn the_posted_request_is_what_the_rendered_contract_accepts() {
        let body = serde_json::to_string(&module().request()).unwrap();
        let back = crate::ruby::compile_contract::decode_compile_request(&body).expect("a CompileRequest");
        assert_eq!(back, module().request());
        assert!(crate::ruby::compile_contract::decode_compile_request(r#"{"template_path":"main.go","files":{},"extra":1}"#).is_err());
    }

    #[tokio::test]
    async fn a_compile_answer_without_terraform_json_is_refused_by_the_contract() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/compile"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"template_count": 1})))
            .mount(&server)
            .await;
        let err = compile(&module(), &configured(&server.uri())).await.unwrap_err();
        assert!(err.to_string().contains("terraform_json"), "{err}");
    }

    #[tokio::test]
    async fn the_module_is_posted_to_compile_and_its_terraform_json_is_normalized() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/compile"))
            .and(body_partial_json(serde_json::json!({
                "template_path": "main.go",
                "files": {"go.mod": "module t\n\ngo 1.26.0\n"}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "terraform_json": "{\"//\":{\"x\":1},\"output\":{\"a\":{\"value\":1}}}",
                "template_count": 1,
                "errors": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        let out = compile(&module(), &configured(&format!("{}/", server.uri())))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap(),
            serde_json::json!({"output": {"a": {"value": 1}}})
        );
    }

    #[tokio::test]
    async fn a_refusal_from_the_compiler_keeps_its_kind_and_is_not_transient() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/compile"))
            .respond_with(ResponseTemplate::new(422).set_body_json(serde_json::json!({
                "error": {"kind": "NetworkRefused", "message": "package t imports net/http"},
                "errors": ["NetworkRefused: package t imports net/http"]
            })))
            .mount(&server)
            .await;
        let e = compile(&module(), &configured(&server.uri()))
            .await
            .unwrap_err();
        assert!(matches!(e, SourceError::Compile(_)), "{e:?}");
        assert!(e.to_string().contains("NetworkRefused"), "{e}");
        assert!(!e.is_transient());
    }

    #[tokio::test]
    async fn cloudformation_from_a_go_template_is_refused_like_the_json_dialect() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/compile"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "terraform_json": "{\"AWSTemplateFormatVersion\":\"2010-09-09\",\"Resources\":{}}"
            })))
            .mount(&server)
            .await;
        let e = compile(&module(), &configured(&server.uri()))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("CloudFormationTemplate"), "{e}");
    }

    #[tokio::test]
    async fn an_unreachable_compiler_is_transient_and_an_unset_one_is_refused() {
        let e = compile(&module(), &configured("http://127.0.0.1:1"))
            .await
            .unwrap_err();
        assert!(matches!(e, SourceError::CompilerUnreachable(_)), "{e:?}");
        assert!(e.is_transient());
        let e = compile(&module(), &DialectsConfig::default())
            .await
            .unwrap_err();
        assert_eq!(e, SourceError::DialectUnconfigured(Dialect::Go));
    }
}
