use crate::controller::event_sink::{reference_key, Delivery};
use crate::controller::ControllerState;
use crate::crd::InfrastructureTemplate;
use kube::runtime::events::{Event, EventType};
use kube::Resource;
use tracing::warn;

const NOTE_BYTES: usize = 1024;
const CUT: &str = "…";

#[must_use]
pub fn fitted(note: &str) -> String {
    if note.len() <= NOTE_BYTES {
        return note.to_string();
    }
    let room = note.floor_char_boundary(NOTE_BYTES - CUT.len());
    [&note[..room], CUT].concat()
}

pub async fn record_event(
    template: &InfrastructureTemplate,
    state: &ControllerState,
    event_type: EventType,
    reason: &str,
    message: &str,
) {
    let obj_ref = template.object_ref(&());
    state.metrics.live.record_template_event(
        template.metadata.name.as_deref().unwrap_or_default(),
        template.metadata.namespace.as_deref().unwrap_or_default(),
        &format!("{event_type:?}"),
        reason,
    );
    let event = Event {
        type_: event_type,
        reason: reason.into(),
        note: Some(fitted(message)),
        action: reason.into(),
        secondary: None,
    };
    let key = reference_key(&obj_ref);
    let prior = template
        .status
        .as_ref()
        .map(|s| s.recent_events.as_slice())
        .unwrap_or(&[]);
    state.events.seed_ring(&key, prior);
    let delivery = state.events.record(&obj_ref, &event).await;
    state
        .metrics
        .live
        .record_event_delivery(delivery.outcome_label());
    if let Delivery::Ring { .. } = delivery {
        let patch = serde_json::json!({
            "status": { "recentEvents": state.events.ring(&key) }
        });
        if let Err(e) =
            crate::controller::status_patch::patch_status(template, &state.client, patch).await
        {
            warn!(error = %e, reason, "event ring could not be written to status.recentEvents");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_fits_what_the_event_api_takes() {
        assert_eq!(fitted("short"), "short");
        assert_eq!(fitted(&"a".repeat(1024)).len(), 1024);
        for long in ["a".repeat(3000), "é".repeat(900)] {
            let cut = fitted(&long);
            assert!(cut.len() <= 1024, "{}", cut.len());
            assert!(cut.ends_with(CUT));
        }
    }
}
