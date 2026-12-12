//! Command groups added by design v2 (section 9): `catalog`, `service`,
//! `budget`, `supervisor` and `resource`. Each module declares its
//! arguments, calls the facade and renders. No policy lives here.

pub mod budget;
pub mod catalog;
pub mod resource;
pub mod service;
pub mod supervisor;

use crate::progress::TerminalProgress;
use scwc_application::app::App;
use scwc_application::error::{AppError, AppResult};
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// What every command handler gets.
pub struct Ctx<'a> {
    pub app: &'a App,
    pub json: bool,
    pub profile: Option<&'a str>,
    /// Client request ID of this invocation.
    pub rid: &'a str,
    pub progress: &'a TerminalProgress,
    pub shutdown: CancellationToken,
}

impl Ctx<'_> {
    /// Stop the spinner so that a result can be printed.
    pub fn done(&self) {
        self.progress.finish();
    }

    /// The agent this invocation is attributed to (`--as-agent`).
    pub fn agent(&self) -> Option<&str> {
        scwc_mcp_server::shared::agent(self.app)
    }

    /// One-line billing reminder on stderr, in human mode only.
    pub fn billing(&self, text: &str) {
        if !self.json {
            eprintln!("Billing: {text}");
        }
    }
}

pub const KINDS: [&str; 5] = ["hardware", "application", "service", "artifact", "budget"];

pub async fn read_text(path: &Path) -> AppResult<String> {
    tokio::fs::read_to_string(path)
        .await
        .map_err(|e| AppError::usage(format!("{}: {e}", path.display())))
}
