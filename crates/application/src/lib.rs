//! Application layer: use cases, state transitions, retry classification
//! and compensation (spec 2.1). No HTTP, SSH or SQL details live here.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod anbox;
pub mod app;
pub mod app_anbox;
pub mod app_budget;
pub mod app_inference;
pub mod app_services;
pub mod apps;
pub mod budget;
pub mod catalog;
pub mod chat;
pub mod config;
pub mod delegate;
pub mod error;
pub mod estimates;
pub mod factory;
pub mod finops;
pub mod gate;
pub mod guest;
pub mod inference_build;
pub mod inference_snaps;
pub mod lifecycle;
pub mod operations;
pub mod ports;
pub mod records;
pub mod redact;
pub mod service;
pub mod supervisor;

pub use error::{AppError, AppResult, ErrorKind};
