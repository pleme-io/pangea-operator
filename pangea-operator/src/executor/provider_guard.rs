use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use crate::executor::apply_width::ApplyWidth;

fn default_dial_secs() -> u64 {
    120
}

fn default_read_secs() -> u64 {
    120
}

fn default_idle_secs() -> u64 {
    300
}

fn default_data_at_plan() -> bool {
    true
}

fn default_stop_in_order() -> bool {
    true
}

fn default_stop_reply_secs() -> u64 {
    5
}

fn default_record_creates() -> bool {
    true
}

fn default_finish_half_made() -> bool {
    true
}

fn default_save_each_create_up_to() -> usize {
    500
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderGuardConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_dial_secs")]
    pub dial_secs: u64,
    #[serde(default = "default_read_secs")]
    pub read_secs: u64,
    #[serde(default = "default_idle_secs")]
    pub idle_secs: u64,
    #[serde(default)]
    pub refuse_unplanned_replace: bool,
    #[serde(default = "default_data_at_plan")]
    pub data_at_plan: bool,
    #[serde(default = "default_stop_in_order")]
    pub stop_in_order: bool,
    #[serde(default = "default_stop_reply_secs")]
    pub stop_reply_secs: u64,
    #[serde(default = "default_record_creates")]
    pub record_creates: bool,
    #[serde(default = "default_save_each_create_up_to")]
    pub save_each_create_up_to: usize,
    #[serde(default = "default_finish_half_made")]
    pub finish_half_made: bool,
    #[serde(default)]
    pub apply_width: ApplyWidth,
}

impl Default for ProviderGuardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dial_secs: default_dial_secs(),
            read_secs: default_read_secs(),
            idle_secs: default_idle_secs(),
            refuse_unplanned_replace: false,
            data_at_plan: default_data_at_plan(),
            stop_in_order: default_stop_in_order(),
            stop_reply_secs: default_stop_reply_secs(),
            record_creates: default_record_creates(),
            save_each_create_up_to: default_save_each_create_up_to(),
            finish_half_made: default_finish_half_made(),
            apply_width: ApplyWidth::default(),
        }
    }
}

impl ProviderGuardConfig {
    #[must_use]
    pub fn refusal(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        if self.dial_secs == 0 || self.read_secs == 0 {
            return Some("provider_guard: dial_secs and read_secs must be above 0".to_string());
        }
        if self.idle_secs <= self.read_secs {
            return Some(format!(
                "provider_guard: idle_secs {} must exceed read_secs {}, or the watchdog cancels \
                 the whole pass before a read's deadline can replace one provider",
                self.idle_secs, self.read_secs
            ));
        }
        None
    }
}

static SETTINGS: Mutex<Option<ProviderGuardConfig>> = Mutex::new(None);

pub fn configure(cfg: &ProviderGuardConfig) -> Option<String> {
    let refusal = cfg.refusal();
    let mut effective = *cfg;
    effective.enabled = cfg.enabled && refusal.is_none();
    *SETTINGS.lock().unwrap_or_else(PoisonError::into_inner) = Some(effective);
    refusal
}

#[must_use]
pub fn settings() -> ProviderGuardConfig {
    SETTINGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_defaults_off_at_the_bounds_magma_ships() {
        let d = ProviderGuardConfig::default();
        assert!(!d.enabled);
        assert_eq!((d.dial_secs, d.read_secs, d.idle_secs), (120, 120, 300));
        assert_eq!(d.refusal(), None);
    }

    #[test]
    fn a_bound_the_guard_cannot_honour_is_refused_only_when_enabled() {
        let on = |dial_secs, read_secs, idle_secs| ProviderGuardConfig {
            enabled: true,
            dial_secs,
            read_secs,
            idle_secs,
            refuse_unplanned_replace: false,
            data_at_plan: default_data_at_plan(),
            stop_in_order: default_stop_in_order(),
            stop_reply_secs: default_stop_reply_secs(),
            record_creates: default_record_creates(),
            save_each_create_up_to: default_save_each_create_up_to(),
            finish_half_made: default_finish_half_made(),
            apply_width: ApplyWidth::default(),
        };
        assert_eq!(on(120, 120, 300).refusal(), None);
        assert!(on(0, 120, 300).refusal().is_some());
        assert!(on(120, 0, 300).refusal().is_some());
        assert!(on(120, 300, 300).refusal().unwrap().contains("idle_secs"));
        assert!(on(120, 300, 120).refusal().is_some());
        let off = ProviderGuardConfig {
            enabled: false,
            ..on(0, 0, 0)
        };
        assert_eq!(off.refusal(), None);
    }

    #[test]
    fn a_refused_width_leaves_the_guard_on() {
        let cfg = ProviderGuardConfig {
            enabled: true,
            apply_width: ApplyWidth::parse("0"),
            ..ProviderGuardConfig::default()
        };
        assert_eq!(cfg.refusal(), None);
        assert!(cfg.apply_width.refusal().is_some());
        assert_eq!(cfg.apply_width.get().get(), 1);
    }
}
