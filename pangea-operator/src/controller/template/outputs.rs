use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use tracing::{debug, warn};

use crate::controller::ControllerState;
use crate::crd::InfrastructureTemplate;
use crate::executor::IacExecutor;

pub type Outputs = BTreeMap<String, Value>;

#[must_use]
pub fn publishes_declared(template: &InfrastructureTemplate) -> bool {
    !template.spec.output_publication.is_state_row()
}

#[must_use]
pub fn parse_outputs(stdout: &str) -> Option<Outputs> {
    serde_json::from_str(stdout).ok()
}

#[must_use]
pub fn outputs_patch(previous: Option<&Outputs>, next: &Outputs) -> Option<Value> {
    if previous == Some(next) {
        return None;
    }
    Some(serde_json::json!({ "status": { "outputs": next } }))
}

pub async fn read_declared_outputs(
    executor: &Arc<dyn IacExecutor>,
    work_dir: &Path,
) -> Option<Outputs> {
    match executor.output(work_dir).await {
        Ok(r) if r.success => parse_outputs(&r.stdout),
        Ok(r) => {
            debug!(reason = %r.stderr.trim(), "declared outputs not published");
            None
        }
        Err(e) => {
            warn!(error = %e, "declared outputs not readable");
            None
        }
    }
}

pub async fn publish_on_clean_plan(
    template: &InfrastructureTemplate,
    executor: &Arc<dyn IacExecutor>,
    work_dir: &Path,
    state: &ControllerState,
) {
    if !publishes_declared(template) {
        return;
    }
    let Some(next) = read_declared_outputs(executor, work_dir).await else {
        return;
    };
    let previous = template.status.as_ref().and_then(|s| s.outputs.as_ref());
    let Some(patch) = outputs_patch(previous, &next) else {
        return;
    };
    if let Err(e) =
        crate::controller::status_patch::patch_status(template, &state.client, patch).await
    {
        warn!(error = %e, "status.outputs patch failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn outs(pairs: &[(&str, Value)]) -> Outputs {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn an_unchanged_publication_writes_nothing() {
        let o = outs(&[("vpc_id", json!({"value": "vpc-1", "sensitive": false}))]);
        assert!(outputs_patch(Some(&o), &o).is_none());
    }

    #[test]
    fn a_first_publication_writes_status_outputs() {
        let o = outs(&[("vpc_id", json!({"value": "vpc-1", "sensitive": false}))]);
        let patch = outputs_patch(None, &o).unwrap();
        assert_eq!(patch["status"]["outputs"]["vpc_id"]["value"], json!("vpc-1"));
    }

    #[test]
    fn publication_is_off_unless_the_template_selects_declared() {
        let mut t = InfrastructureTemplate::new(
            "t",
            serde_json::from_value(json!({
                "source": {"inline": "{}"},
                "pangeaNamespace": "p",
            }))
            .unwrap(),
        );
        assert!(!publishes_declared(&t));
        t.spec.output_publication = crate::crd::OutputPublication::Declared;
        assert!(publishes_declared(&t));
    }
}
