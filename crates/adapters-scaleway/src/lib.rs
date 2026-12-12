//! Upstream Scaleway MCP adapter (spec section 3).
//!
//! * [`session`]: one MCP session with the `scw` child, negotiated without
//!   assuming an `initialize` handshake (DISC-02), isolated per SEC-02.
//! * [`adapter`]: the typed cloud ports, plus `UpstreamGateway` for
//!   delegation: reads in a read-only session over every namespace,
//!   mutations in a session restricted to the tool's own namespace.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod adapter;
pub mod contract;
pub mod launcher;
pub mod parse;
pub mod session;

pub use adapter::{ScalewayAdapter, SessionFactory, SessionKind, UpstreamSettings};
pub use launcher::ScwLauncher;
