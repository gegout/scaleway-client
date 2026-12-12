//! Pure domain types and invariants for scaleway-client.
//!
//! This crate is the innermost layer (spec 2.1). It must not depend on any
//! transport, database, SDK or UI crate. The dependency-rule test in
//! `crates/cli/tests/dependency_rule.rs` enforces that with `cargo metadata`.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod artifact;
pub mod budget;
pub mod catalog;
pub mod environment;
pub mod failure;
pub mod ids;
pub mod money;
pub mod ownership;
pub mod policy;
pub mod service;
pub mod state;
pub mod time;

pub use artifact::*;
pub use budget::*;
pub use catalog::*;
pub use environment::*;
pub use failure::*;
pub use ids::*;
pub use money::*;
pub use ownership::*;
pub use policy::*;
pub use service::*;
pub use state::*;
pub use time::*;
