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

pub async fn resolve_input_variables(
    template: &InfrastructureTemplate,
    state: &ControllerState,
) -> Result<InputVariables> {
    let mut inputs = InputVariables {
        values: template.spec.variables.clone().unwrap_or_default(),
        sensitive: Default::default(),
    };
    if let Some(DependencyGate::Inputs(dependencies)) = template_dependency_gate(template, state).await {
        merge_dependency_inputs(&mut inputs, dependencies);
    }
    for (name, value) in resolve_secret_variables(template, state).await? {
        inputs.sensitive.insert(name.clone());
        inputs.values.insert(name, value);
    }
    Ok(inputs)
}

#[cfg(feature = "executor_magma")]
pub fn check_json_variables(body: &str, inputs: &InputVariables) -> Result<()> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(|e| {
        crate::error::Error::Compilation(format!("dialect json: body is not JSON: {e}"))
    })?;
    magma_config::Config::from_json(value)
        .and_then(|cfg| cfg.bind_variables(inputs.values.clone()))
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
}
