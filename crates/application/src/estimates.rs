//! Duration and cost estimates of operations, learned from earlier runs.
//!
//! The figures live in a configuration file (port [`EstimateStore`]): the
//! client reads it before a run to say what the run should take and cost,
//! and rewrites it after a run with what it measured. Everything here is
//! an ESTIMATE and is labelled as one; it is never merged with
//! provider-reported billing (INV-8).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Subject that matches any subject.
pub const ANY: &str = "*";
/// Later samples stop shrinking in weight after this many runs, so that
/// the figure follows a change (a new snap revision, a slower zone).
const MAX_WEIGHT: u32 = 5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rate {
    pub eur_per_hour: f64,
    #[serde(default)]
    pub updated: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct StorageEstimate {
    #[serde(default)]
    pub snapshot_eur_per_gb_hour: Option<f64>,
    #[serde(default)]
    pub updated: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationEstimate {
    /// For example `inference-snap.build`.
    pub operation: String,
    /// What the operation acts on (a snap, an environment), or `*`.
    #[serde(default = "any")]
    pub subject: String,
    /// Commercial type, or empty for any hardware.
    #[serde(default)]
    pub hardware: String,
    pub duration_seconds: u64,
    /// Instance-seconds billed during the operation. 0: no compute cost.
    #[serde(default)]
    pub compute_seconds: u64,
    /// Runs behind the figure. 0: a starting value, never measured.
    #[serde(default)]
    pub samples: u32,
    #[serde(default)]
    pub updated: String,
}

fn any() -> String {
    ANY.to_owned()
}

/// The content of the estimates file.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EstimateBook {
    #[serde(default = "schema")]
    pub schema: u32,
    #[serde(default)]
    pub rates: BTreeMap<String, Rate>,
    #[serde(default)]
    pub storage: StorageEstimate,
    #[serde(default, rename = "operation")]
    pub operations: Vec<OperationEstimate>,
}

fn schema() -> u32 {
    1
}

/// What a run is expected to take and cost. An estimate, never a quote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEstimate {
    pub operation: String,
    pub subject: String,
    pub hardware: Option<String>,
    pub duration_seconds: Option<u64>,
    /// Compute cost of the run itself, EUR excluding tax.
    pub compute_cost_eur: Option<f64>,
    /// What the result keeps costing per hour while it runs (a deployed
    /// instance), EUR excluding tax.
    pub running_eur_per_hour: Option<f64>,
    /// What the result keeps costing per day in storage (a snapshot).
    pub storage_eur_per_day: Option<f64>,
    /// Runs the duration rests on. 0: a starting value.
    pub samples: u32,
    /// Where the figures come from, in words.
    pub basis: String,
    pub note: String,
}

/// What a run actually took. The cost is still an estimate: duration
/// times the known hourly price.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunActual {
    pub duration_seconds: u64,
    pub compute_seconds: u64,
    pub hardware: Option<String>,
    pub compute_cost_eur: Option<f64>,
    pub note: String,
}

const NOTE: &str = "ESTIMATE from earlier runs recorded in the estimates file, excluding tax; \
                    not provider-reported billing";

fn round(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round() / factor
}

impl EstimateBook {
    /// The best entry for an operation: same subject and hardware, then
    /// same subject on any hardware, then any subject on this hardware,
    /// then any subject. A measured entry beats a starting value of the
    /// same rank only by coming first in that order.
    pub fn lookup(
        &self,
        operation: &str,
        subject: &str,
        hardware: Option<&str>,
    ) -> Option<(&OperationEstimate, &'static str)> {
        let hw = hardware.unwrap_or("");
        let find = |s: &str, h: Option<&str>| {
            self.operations.iter().find(|e| {
                e.operation == operation
                    && e.subject == s
                    && match h {
                        Some(h) => e.hardware == h,
                        None => true,
                    }
            })
        };
        if !hw.is_empty()
            && let Some(e) = find(subject, Some(hw))
        {
            return Some((e, "the same subject on the same hardware"));
        }
        if let Some(e) = find(subject, None) {
            return Some((e, "the same subject on other hardware"));
        }
        if !hw.is_empty()
            && let Some(e) = find(ANY, Some(hw))
        {
            return Some((e, "other subjects on the same hardware"));
        }
        find(ANY, Some("")).map(|e| (e, "a general starting value"))
    }

    pub fn rate(&self, hardware: &str) -> Option<f64> {
        self.rates.get(hardware).map(|r| r.eur_per_hour)
    }

    /// The estimate for one run. `snapshot_gb`: size of a snapshot the run
    /// leaves behind. `stays_running`: the run leaves an instance up.
    pub fn estimate(
        &self,
        operation: &str,
        subject: &str,
        hardware: Option<&str>,
        snapshot_gb: Option<u32>,
        stays_running: bool,
    ) -> RunEstimate {
        let found = self.lookup(operation, subject, hardware);
        let rate = hardware.and_then(|h| self.rate(h));
        let (duration, compute, samples, basis) = match found {
            Some((e, rank)) => (
                Some(e.duration_seconds),
                Some(e.compute_seconds),
                e.samples,
                if e.samples == 0 {
                    format!("{rank}; not measured yet")
                } else {
                    format!("{} earlier run(s) of {rank}", e.samples)
                },
            ),
            None => (None, None, 0, "no earlier run is recorded".to_owned()),
        };
        RunEstimate {
            operation: operation.to_owned(),
            subject: subject.to_owned(),
            hardware: hardware.map(str::to_owned),
            duration_seconds: duration,
            compute_cost_eur: match (compute, rate) {
                (Some(c), Some(r)) if c > 0 => Some(round(c as f64 / 3600.0 * r, 2)),
                _ => None,
            },
            running_eur_per_hour: rate.filter(|_| stays_running).map(|r| round(r, 4)),
            storage_eur_per_day: match (snapshot_gb, self.storage.snapshot_eur_per_gb_hour) {
                (Some(gb), Some(price)) => Some(round(f64::from(gb) * price * 24.0, 2)),
                _ => None,
            },
            samples,
            basis: match (hardware, rate) {
                (Some(h), None) => format!("{basis}; no hourly price is recorded for {h}"),
                _ => basis,
            },
            note: NOTE.to_owned(),
        }
    }

    /// Fold one measured run into the book.
    pub fn observe(
        &mut self,
        operation: &str,
        subject: &str,
        hardware: Option<&str>,
        duration_seconds: u64,
        compute_seconds: u64,
        today: &str,
    ) {
        let hw = hardware.unwrap_or("");
        let entry = self
            .operations
            .iter_mut()
            .find(|e| e.operation == operation && e.subject == subject && e.hardware == hw);
        match entry {
            Some(e) => {
                let weight = u64::from(e.samples.min(MAX_WEIGHT));
                let mean = |old: u64, new: u64| (old * weight + new) / (weight + 1);
                e.duration_seconds = mean(e.duration_seconds, duration_seconds);
                e.compute_seconds = mean(e.compute_seconds, compute_seconds);
                e.samples = e.samples.saturating_add(1);
                e.updated = today.to_owned();
            }
            None => self.operations.push(OperationEstimate {
                operation: operation.to_owned(),
                subject: subject.to_owned(),
                hardware: hw.to_owned(),
                duration_seconds,
                compute_seconds,
                samples: 1,
                updated: today.to_owned(),
            }),
        }
    }

    /// Record the hourly price a run was attributed.
    pub fn observe_rate(&mut self, hardware: &str, eur_per_hour: f64, today: &str) {
        if eur_per_hour > 0.0 && eur_per_hour.is_finite() {
            self.rates.insert(
                hardware.to_owned(),
                Rate {
                    eur_per_hour: round(eur_per_hour, 6),
                    updated: today.to_owned(),
                },
            );
        }
    }

    pub fn actual(
        &self,
        duration_seconds: u64,
        compute_seconds: u64,
        hardware: Option<&str>,
    ) -> RunActual {
        RunActual {
            duration_seconds,
            compute_seconds,
            hardware: hardware.map(str::to_owned),
            compute_cost_eur: hardware
                .and_then(|h| self.rate(h))
                .filter(|_| compute_seconds > 0)
                .map(|r| round(compute_seconds as f64 / 3600.0 * r, 2)),
            note: "measured duration; the cost is an ESTIMATE (duration times the recorded \
                   hourly price), not provider-reported billing"
                .to_owned(),
        }
    }
}

/// Where the estimates file is read and written.
#[async_trait]
pub trait EstimateStore: Send + Sync {
    /// The book. The shipped defaults when no file exists yet.
    async fn load(&self) -> Result<EstimateBook, String>;
    async fn save(&self, book: &EstimateBook) -> Result<(), String>;
    /// Where the book is kept, for messages.
    fn location(&self) -> String;
}

/// Estimates that are neither kept nor known. For tests and for callers
/// that have no configuration directory.
#[derive(Default)]
pub struct NoEstimates;

#[async_trait]
impl EstimateStore for NoEstimates {
    async fn load(&self) -> Result<EstimateBook, String> {
        Ok(EstimateBook::default())
    }
    async fn save(&self, _book: &EstimateBook) -> Result<(), String> {
        Ok(())
    }
    fn location(&self) -> String {
        "nowhere".to_owned()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;

    fn book() -> EstimateBook {
        let mut b = EstimateBook::default();
        b.observe_rate("L4-1-24G", 0.7875, "d");
        b.storage.snapshot_eur_per_gb_hour = Some(0.0000492);
        b.operations.push(OperationEstimate {
            operation: "build".into(),
            subject: ANY.into(),
            hardware: String::new(),
            duration_seconds: 1500,
            compute_seconds: 1900,
            samples: 0,
            updated: "d".into(),
        });
        b
    }

    #[test]
    fn the_most_specific_entry_wins_and_a_starting_value_says_so() {
        let mut b = book();
        let e = b.estimate("build", "qwen3-6", Some("L4-1-24G"), Some(200), false);
        assert_eq!(e.duration_seconds, Some(1500));
        assert_eq!(e.samples, 0);
        assert!(e.basis.contains("not measured yet"), "{}", e.basis);
        assert_eq!(e.compute_cost_eur, Some(0.42));
        assert_eq!(e.storage_eur_per_day, Some(0.24));
        assert_eq!(e.running_eur_per_hour, None);

        b.observe("build", "qwen3-6", Some("L4-1-24G"), 1645, 2050, "d2");
        let e = b.estimate("build", "qwen3-6", Some("L4-1-24G"), None, true);
        assert_eq!((e.duration_seconds, e.samples), (Some(1645), 1));
        assert_eq!(e.compute_cost_eur, Some(0.45));
        assert_eq!(e.running_eur_per_hour, Some(0.7875));
        assert!(e.basis.contains("1 earlier run"), "{}", e.basis);
        // Same snap on hardware never tried: the duration is reused, and the
        // missing price is said, not invented.
        let e = b.estimate("build", "qwen3-6", Some("H100-1-80G"), None, false);
        assert_eq!(e.duration_seconds, Some(1645));
        assert_eq!(e.compute_cost_eur, None);
        assert!(e.basis.contains("no hourly price"), "{}", e.basis);
        // Nothing known at all.
        let e = b.estimate("teleport", "x", None, None, false);
        assert_eq!(e.duration_seconds, None);
        assert!(e.note.contains("ESTIMATE"));
    }

    #[test]
    fn observations_are_averaged_and_recent_runs_keep_their_weight() {
        let mut b = EstimateBook::default();
        b.observe("deploy", "s", Some("T"), 100, 100, "d");
        b.observe("deploy", "s", Some("T"), 200, 200, "d");
        let e = &b.operations[0];
        assert_eq!((e.duration_seconds, e.samples), (150, 2));
        for _ in 0..50 {
            b.observe("deploy", "s", Some("T"), 60, 60, "d");
        }
        // Old values fade: the figure reaches the recent level.
        assert!(b.operations[0].duration_seconds <= 61);
        assert_eq!(b.operations.len(), 1);
        let a = b.actual(3600, 7200, Some("T"));
        assert_eq!(a.compute_cost_eur, None);
        b.observe_rate("T", 1.0, "d");
        assert_eq!(b.actual(3600, 7200, Some("T")).compute_cost_eur, Some(2.0));
    }
}
