//! Local adapters (spec 2.4): SQLite state, configuration files, credential
//! resolution, SSH guest execution and the system clock. No business rules.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod clock;
pub mod config;
pub mod credentials;
pub mod estimates;
pub mod manifest;
pub mod sqlite;
pub mod ssh;

pub use clock::SystemClock;
pub use manifest::LocalManifestIo;
pub use sqlite::SqliteStore;
