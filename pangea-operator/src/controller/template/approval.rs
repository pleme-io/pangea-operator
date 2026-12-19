use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::crd::InfrastructureTemplate;

pub const CLEAN_PROOF_APPLIES_ENV: &str = "PANGEA_CLEAN_PROOF_APPLIES";
pub const DESTROY_PROTECTION_POLICY_CONSENT_ENV: &str = "PANGEA_DESTROY_PROTECTION_POLICY_CONSENT";
pub const DEFAULT_CLEAN_PROOF_APPLIES: bool = true;
pub const DEFAULT_DESTROY_PROTECTION_POLICY_CONSENT: bool = true;
pub const EXPLICIT_DEFAULT_FLOOR_ENV: &str = "PANGEA_EXPLICIT_DEFAULT_FLOOR";
pub const DEFAULT_EXPLICIT_DEFAULT_FLOOR: bool = true;

static CLEAN_PROOF_APPLIES: AtomicBool = AtomicBool::new(DEFAULT_CLEAN_PROOF_APPLIES);
static DESTROY_PROTECTION_POLICY_CONSENT: AtomicBool =
    AtomicBool::new(DEFAULT_DESTROY_PROTECTION_POLICY_CONSENT);
static EXPLICIT_DEFAULT_FLOOR: AtomicBool = AtomicBool::new(DEFAULT_EXPLICIT_DEFAULT_FLOOR);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalConfig {
    #[serde(default = "default_clean_proof_applies")]
    pub clean_proof_applies: bool,
    #[serde(default = "default_destroy_protection_policy_consent")]
    pub destroy_protection_policy_consent: bool,
    #[serde(default = "default_explicit_default_floor")]
    pub explicit_default_floor: bool,
}

fn default_explicit_default_floor() -> bool {
    DEFAULT_EXPLICIT_DEFAULT_FLOOR
}

fn default_clean_proof_applies() -> bool {
    DEFAULT_CLEAN_PROOF_APPLIES
}

fn default_destroy_protection_policy_consent() -> bool {
    DEFAULT_DESTROY_PROTECTION_POLICY_CONSENT
}

impl Default for ApprovalConfig {
    fn default() -> Self {
        Self {
            clean_proof_applies: DEFAULT_CLEAN_PROOF_APPLIES,
            destroy_protection_policy_consent: DEFAULT_DESTROY_PROTECTION_POLICY_CONSENT,
            explicit_default_floor: DEFAULT_EXPLICIT_DEFAULT_FLOOR,
        }
    }
}

pub fn configure(cfg: &ApprovalConfig) {
    CLEAN_PROOF_APPLIES.store(cfg.clean_proof_applies, Ordering::Relaxed);
    DESTROY_PROTECTION_POLICY_CONSENT
        .store(cfg.destroy_protection_policy_consent, Ordering::Relaxed);
    EXPLICIT_DEFAULT_FLOOR.store(cfg.explicit_default_floor, Ordering::Relaxed);
}

#[must_use]
pub fn explicit_default_floor(
    spec: &crate::crd::InfrastructureTemplateSpec,
) -> Option<crate::crd::PolicyDecision> {
    if EXPLICIT_DEFAULT_FLOOR.load(Ordering::Relaxed) {
        spec.default_decision
    } else {
        None
    }
}

fn resolve(template_field: Option<bool>, operator_default: &AtomicBool) -> bool {
    template_field.unwrap_or_else(|| operator_default.load(Ordering::Relaxed))
}

#[must_use]
pub fn clean_proof_applies(template: &InfrastructureTemplate) -> bool {
    resolve(template.spec.clean_proof_applies, &CLEAN_PROOF_APPLIES)
}

#[must_use]
pub fn destroy_protection_policy_consent(template: &InfrastructureTemplate) -> bool {
    destroy_protection_policy_consent_of(&template.spec)
}

pub fn destroy_protection_policy_consent_of(spec: &crate::crd::InfrastructureTemplateSpec) -> bool {
    resolve(
        spec.destroy_protection_policy_consent,
        &DESTROY_PROTECTION_POLICY_CONSENT,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_template_field_wins_and_an_unset_field_reads_the_operator_default() {
        let on = AtomicBool::new(true);
        let off = AtomicBool::new(false);
        assert!(resolve(None, &on));
        assert!(!resolve(None, &off));
        assert!(!resolve(Some(false), &on));
        assert!(resolve(Some(true), &off));
    }

    #[test]
    fn both_switches_default_on() {
        let d = ApprovalConfig::default();
        assert!(d.clean_proof_applies && d.destroy_protection_policy_consent);
        let parsed: ApprovalConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, d);
    }
}
