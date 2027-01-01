//! Sub-modules carved out of `controller/template_controller.rs` during
//! R6 (2026-05-03 review pass) to bring the monolith from 3329 → ~3100
//! lines and group cohesive helpers in their own files.
//!
//! Each sub-module is a self-contained helper group consumed only by
//! `template_controller`; nothing here is part of the public crate
//! surface (`freshness` is the one exception — its pure decision fns
//! and `observe_head` are exercised by the `staleness_honesty`
//! integration test). Future R-passes can pull more modules out of
//! `template_controller.rs` by following the same shape.

pub mod approval;
pub mod cycle_receipts;
pub mod destroy_receipt;
pub mod events;
pub mod finalizer;
pub mod forget;
pub mod freshness;
pub mod inputs;
pub mod leaf;
pub mod leaf_gate;
pub mod output_bindings;
pub mod outputs;
pub mod pass;
pub mod pass_driver;
pub mod pass_registry;
pub mod proof;
pub mod provider_creds;
pub mod rate_limit;
pub mod reactive_policy;
pub mod secret_files;
pub mod secret_value;
pub mod secret_variables;
pub mod shared_lookup;
pub mod status;
pub mod teardown;

#[cfg(test)]
pub(crate) mod test_rig;
