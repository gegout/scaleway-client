//! Command groups added by design v2 (section 9): `catalog`, `service`,
//! `budget`, `supervisor` and `resource`, plus `inference` (appliance
//! builder). Each module declares its
//! arguments, calls the facade and renders. No policy lives here.

pub mod anbox;
pub mod budget;
pub mod catalog;
pub mod inference;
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
    /// Print what a run is expected to take and cost, before it starts.
    pub fn estimate(&self, estimate: &scwc_application::estimates::RunEstimate) {
        if self.json {
            return;
        }
        let duration = match estimate.duration_seconds {
            Some(s) if s >= 120 => format!("about {} min", (s + 30) / 60),
            Some(s) => format!("about {s} s"),
            None => "duration unknown".to_owned(),
        };
        let mut parts = vec![duration];
        if let Some(cost) = estimate.compute_cost_eur {
            parts.push(format!("about {cost:.2} EUR of compute"));
        }
        if let Some(rate) = estimate.running_eur_per_hour {
            parts.push(format!("then {rate:.2} EUR per hour while it runs"));
        }
        if let Some(storage) = estimate.storage_eur_per_day {
            parts.push(format!("then {storage:.2} EUR per day for the snapshot"));
        }
        eprintln!(
            "Estimate: {} ({}; excluding tax, not a quote).",
            parts.join(", "),
            estimate.basis
        );
    }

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
