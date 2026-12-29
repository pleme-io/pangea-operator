use crate::controller::template::secret_value::read_secret_key;
use crate::controller::ControllerState;
use crate::crd::InfrastructureTemplate;
use crate::error::Result;
use crate::executor::input_variables::InputVariables;
use kube::ResourceExt;

pub async fn resolve_secret_variables(
    template: &InfrastructureTemplate,
    state: &ControllerState,
) -> Result<Vec<(String, serde_json::Value)>> {
    if template.spec.secret_variables.is_empty() {
        return Ok(Vec::new());
    }
    let namespace = template
        .namespace()
        .unwrap_or_else(|| "default".to_string());
    let mut out = Vec::with_capacity(template.spec.secret_variables.len());
    for v in &template.spec.secret_variables {
        let r = &v.value_from.secret_key_ref;
        let value = read_secret_key(
            &state.client,
            &namespace,
            &r.name,
            &r.key,
            &format!("secretVariables[{}]", v.name),
        )
        .await?;
        out.push((v.name.clone(), serde_json::Value::String(value)));
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DependencyGate {
    Wait(Vec<String>),
    Inputs(crate::controller::template_dependency::VariableMap),
}

#[must_use]
pub fn dependency_gate(
    resolution: &crate::controller::template_dependency::DependencyResolution,
) -> DependencyGate {
    if resolution.unresolved_templates.is_empty() {
        DependencyGate::Inputs(resolution.all_variables())
    } else {
        DependencyGate::Wait(resolution.unresolved_templates.clone())
    }
}

pub fn merge_dependency_inputs(
    inputs: &mut InputVariables,
    dependencies: crate::controller::template_dependency::VariableMap,
) {
    inputs.values.extend(dependencies);
}

pub async fn template_dependency_gate(
    template: &InfrastructureTemplate,
    state: &ControllerState,
) -> Option<DependencyGate> {
    let refs = template.spec.variable_refs.as_ref().filter(|r| !r.is_empty())?;
    let resolution =
        crate::controller::template_controller::resolve_template_dependencies(refs, template, state)
            .await;
    Some(dependency_gate(&resolution))
}

#[must_use]
pub fn binds_at_compile(template: &InfrastructureTemplate) -> bool {
    template.spec.dialect != crate::crd::Dialect::Lava
}

pub fn declare_secret_variables(
    rendered: &mut serde_json::Value,
    template: &InfrastructureTemplate,
) -> Result<()> {
    if template.spec.secret_variables.is_empty() {
        return Ok(());
    }
    let root = rendered.as_object_mut().ok_or_else(|| {
        crate::error::Error::Compilation("rendered config is not a JSON object".to_string())
    })?;
    let block = root
        .entry("variable")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            crate::error::Error::Compilation("rendered `variable` is not an object".to_string())
        })?;
    for v in &template.spec.secret_variables {
        if block.contains_key(&v.name) {
            return Err(crate::error::Error::Compilation(format!(
                "secretVariables[{}] is already declared by the rendered body",
                v.name
            )));
        }
        block.insert(
            v.name.clone(),
            serde_json::json!({"type": "string", "sensitive": true}),
        );
    }
    Ok(())
}

pub async fn resolve_input_variables(
    template: &InfrastructureTemplate,
    state: &ControllerState,
) -> Result<InputVariables> {
    let mut inputs = InputVariables {
        values: if binds_at_compile(template) {
            template.spec.variables.clone().unwrap_or_default()
        } else {
            Default::default()
        },
        sensitive: Default::default(),
        optional: Default::default(),
        masked: Vec::new(),
    };
    if binds_at_compile(template) {
        if let Some(DependencyGate::Inputs(dependencies)) =
            template_dependency_gate(template, state).await
        {
            merge_dependency_inputs(&mut inputs, dependencies);
        }
    }
    for (name, value) in resolve_secret_variables(template, state).await? {
        inputs.sensitive.insert(name.clone());
        inputs.values.insert(name, value);
    }
    if binds_at_compile(template) && !template.spec.parameters.is_empty() {
        let params = crate::source::params::resolve(
            &template.spec.parameters,
            &kube::ResourceExt::namespace(template).unwrap_or_default(),
            &crate::source::params::KubeReads(state.client.clone()),
        )
        .await?;
        inputs.fill_optional(params);
    }
    Ok(inputs)
}

#[cfg(feature = "executor_magma")]
pub fn check_json_variables(body: &str, inputs: &InputVariables) -> Result<()> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(|e| {
        crate::error::Error::Compilation(format!("dialect json: body is not JSON: {e}"))
    })?;
    magma_config::Config::from_json(value)
        .and_then(|cfg| {
            let values = inputs.bindable(|k| cfg.variables.contains_key(k));
            cfg.bind_variables(values)
        })
        .map(|_| ())
        .map_err(|e| crate::error::Error::Compilation(format!("dialect json: {e}")))
}

#[cfg(not(feature = "executor_magma"))]
pub fn check_json_variables(_body: &str, _inputs: &InputVariables) -> Result<()> {
    Ok(())
}

#[cfg(all(test, feature = "executor_magma"))]
mod tests {
    use super::*;
    use serde_json::json;

    fn body() -> String {
        json!({
            "variable": { "wifi_psk_0": { "type": "string", "sensitive": true } },
            "resource": { "openwrt_uci_section": { "wlan0": { "values": { "key": "${var.wifi_psk_0}" } } } }
        })
        .to_string()
    }

    fn inputs(pairs: &[(&str, &str)]) -> InputVariables {
        InputVariables {
            values: pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), json!(v)))
                .collect(),
            sensitive: pairs.iter().map(|(k, _)| (*k).to_string()).collect(),
            optional: Default::default(),
            masked: Vec::new(),
        }
    }

    fn cluster_body() -> String {
        json!({
            "variable": { "cluster_name": { "type": "string" } },
            "resource": { "kubernetes_service_account_v1": { "sa": { "metadata": { "annotations": { "pleme.io/cluster": "${var.cluster_name}" } } } } }
        })
        .to_string()
    }

    fn cluster_refs() -> std::collections::BTreeMap<String, crate::controller::template_dependency::DepRef> {
        std::collections::BTreeMap::from([(
            "cluster_name".to_string(),
            crate::controller::template_dependency::DepRef {
                template: "cluster-root".to_string(),
                output_key: "cluster_name".to_string(),
                mock: None,
            },
        )])
    }

    #[test]
    fn a_json_template_waits_while_its_upstream_has_no_output() {
        let res = crate::controller::template_dependency::resolve_dependency_vars(
            &cluster_refs(),
            &Default::default(),
        );
        assert_eq!(
            dependency_gate(&res),
            DependencyGate::Wait(vec!["cluster-root".to_string()])
        );
    }

    #[test]
    fn a_resolved_upstream_output_binds_as_a_json_input_variable() {
        let upstream = std::collections::BTreeMap::from([(
            "cluster-root".to_string(),
            std::collections::BTreeMap::from([("cluster_name".to_string(), json!("cluster-root"))]),
        )]);
        let res = crate::controller::template_dependency::resolve_dependency_vars(
            &cluster_refs(),
            &upstream,
        );
        let DependencyGate::Inputs(deps) = dependency_gate(&res) else {
            panic!("resolved upstream must not wait");
        };
        let mut inputs = InputVariables {
            values: Default::default(),
            sensitive: Default::default(),
            optional: Default::default(),
            masked: Vec::new(),
        };
        check_json_variables(&cluster_body(), &inputs).unwrap_err();
        merge_dependency_inputs(&mut inputs, deps);
        assert_eq!(inputs.values.get("cluster_name"), Some(&json!("cluster-root")));
        check_json_variables(&cluster_body(), &inputs).unwrap();
    }

    #[test]
    fn a_json_body_whose_variable_is_supplied_compiles() {
        check_json_variables(&body(), &inputs(&[("wifi_psk_0", "secret-value-1")])).unwrap();
    }

    #[test]
    fn a_json_body_whose_declared_variable_is_not_supplied_fails_compile_naming_it() {
        let err = check_json_variables(&body(), &inputs(&[])).unwrap_err();
        assert!(matches!(err, crate::error::Error::Compilation(_)));
        assert!(err.to_string().contains("wifi_psk_0"), "{err}");
    }

    #[test]
    fn a_supplied_variable_the_json_body_does_not_declare_fails_compile_naming_it() {
        let err = check_json_variables(
            &body(),
            &inputs(&[
                ("wifi_psk_0", "secret-value-1"),
                ("wifi_psk_1", "secret-value-2"),
            ]),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("wifi_psk_1"), "{msg}");
        assert!(!msg.contains("secret-value"), "{msg}");
    }

    fn lava_leaf(secrets: &[&str]) -> InfrastructureTemplate {
        let vars: Vec<serde_json::Value> = secrets
            .iter()
            .map(|n| json!({"name": n, "valueFrom": {"secretKeyRef": {"name": "s", "key": n}}}))
            .collect();
        serde_json::from_value(json!({
            "apiVersion": "pangea.pleme.io/v1alpha1",
            "kind": "InfrastructureTemplate",
            "metadata": {"name": "leaf", "namespace": "default"},
            "spec": {
                "source": {},
                "templateName": "github-org-repos",
                "dialect": "lava",
                "pangeaNamespace": "pleme-io-github",
                "variables": {"repo_count": "1"},
                "secretVariables": vars
            }
        }))
        .unwrap()
    }

    fn lava_body() -> serde_json::Value {
        json!({
            "resource": {"github_actions_secret": {"r_secret_K": {
                "repository": "${github_repository.r.name}",
                "secret_name": "K",
                "plaintext_value": "${var.r_K}"
            }}}
        })
    }

    #[test]
    fn a_lava_leaf_binds_its_secrets_at_plan_time_not_at_compile() {
        assert!(!binds_at_compile(&lava_leaf(&["r_K"])));
        let mut ruby = lava_leaf(&["r_K"]);
        ruby.spec.dialect = crate::crd::Dialect::Ruby;
        assert!(binds_at_compile(&ruby));
    }

    #[test]
    fn a_lava_leaf_declares_each_secret_variable_sensitive_and_binds_only_secrets() {
        let mut body = lava_body();
        declare_secret_variables(&mut body, &lava_leaf(&["r_K"])).unwrap();
        assert_eq!(body["variable"]["r_K"], json!({"type": "string", "sensitive": true}));
        let text = body.to_string();
        check_json_variables(&text, &inputs(&[("r_K", "deploy-key-value")])).unwrap();
        let mut with_plain = inputs(&[("r_K", "deploy-key-value")]);
        with_plain.values.insert("repo_count".into(), json!("1"));
        check_json_variables(&text, &with_plain).unwrap_err();
        assert!(!text.contains("deploy-key-value"));
    }

    #[test]
    fn a_lava_leaf_with_no_secrets_renders_unchanged() {
        let mut body = lava_body();
        declare_secret_variables(&mut body, &lava_leaf(&[])).unwrap();
        assert_eq!(body, lava_body());
    }

    #[test]
    fn a_secret_variable_the_body_already_declares_is_refused() {
        let mut body = lava_body();
        body["variable"] = json!({"r_K": {"type": "string"}});
        let err = declare_secret_variables(&mut body, &lava_leaf(&["r_K"])).unwrap_err();
        assert!(err.to_string().contains("r_K"), "{err}");
    }
}
