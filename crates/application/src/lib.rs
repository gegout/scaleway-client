//! Application layer: use cases, state transitions, retry classification
//! and compensation (spec 2.1). No HTTP, SSH or SQL details live here.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod app;
pub mod app_budget;
pub mod app_services;
pub mod apps;
pub mod budget;
pub mod catalog;
pub mod chat;
pub mod config;
pub mod delegate;
pub mod error;
pub mod factory;
pub mod finops;
pub mod gate;
pub mod guest;
pub mod lifecycle;
pub mod operations;
pub mod ports;
pub mod records;
pub mod redact;
pub mod service;
pub mod supervisor;

pub use error::{AppError, AppResult, ErrorKind};
