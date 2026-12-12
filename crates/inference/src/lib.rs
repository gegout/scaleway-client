//! OpenAI-compatible inference adapter (spec section 8).
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod client;
pub mod sse;

pub use client::{HttpInferenceClient, InferenceLimits};
