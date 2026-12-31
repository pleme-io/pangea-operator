//! API layer for the Pangea Operator.
//!
//! `contract` is the API: generated from the CRD structs, served by the program beside the
//! operator, and the source of every client. `graphql` is the older one inside the operator.

pub mod contract;

#[cfg(feature = "graphql")]
pub mod graphql;

#[cfg(feature = "graphql")]
pub use graphql::{build_schema, graphql_router, run_graphql_server, PangeaSchema};
