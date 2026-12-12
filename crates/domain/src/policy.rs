//! Cost, retention and exit policies (FIN-04, CAT-01).

use crate::ids::CommercialType;
use crate::money::{Money, MoneyError};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CostPolicy {
    pub max_runtime_secs: Option<u64>,
    pub idle_timeout_secs: Option<u64>,
    /// Hard ceiling on the hourly rate of one deployment.
    pub hourly_ceiling: Option<Money>,
    pub daily_budget: Option<Money>,
    pub monthly_budget: Option<Money>,
    /// Empty means "no restriction".
    pub allowed_hardware: Vec<CommercialType>,
    /// Operator-configured hourly rates, used when no verified rate exists.
    pub configured_hourly_rates: BTreeMap<CommercialType, Money>,
}

impl CostPolicy {
    pub fn has_hard_limit(&self) -> bool {
        self.hourly_ceiling.is_some()
            || self.daily_budget.is_some()
            || self.monthly_budget.is_some()
    }
}

/// Inputs available when a launch is evaluated. `None` means "unknown".
#[derive(Debug, Clone, Default)]
pub struct LaunchFacts {
    pub hourly_rate: Option<Money>,
    /// Estimated spend so far today, same currency as the budget.
    pub spent_today: Option<Money>,
    /// Provider-reported or estimated spend so far this month.
    pub spent_this_month: Option<Money>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision")]
pub enum BudgetDecision {
    Allowed { warnings: Vec<String> },
    Refused { reason: String },
}

impl BudgetDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }
}

fn refused(reason: impl Into<String>) -> BudgetDecision {
    BudgetDecision::Refused {
        reason: reason.into(),
    }
}

fn mismatch(what: &str, err: MoneyError) -> BudgetDecision {
    // A limit that cannot be compared cannot be evaluated: fail closed.
    refused(format!("{what} cannot be evaluated: {err}"))
}

impl CostPolicy {
    /// Evaluate a launch on `candidate` (FIN-04).
    ///
    /// If any hard limit is set and the facts needed to evaluate it are
    /// unknown, the launch is refused: fail closed before the expensive
    /// mutation.
    pub fn evaluate_launch(
        &self,
        candidate: &CommercialType,
        facts: &LaunchFacts,
    ) -> BudgetDecision {
        let mut warnings = Vec::new();

        if !self.allowed_hardware.is_empty() && !self.allowed_hardware.contains(candidate) {
            return refused(format!(
                "hardware {candidate} is not in the allowed hardware list"
            ));
        }

        let rate = facts.hourly_rate.as_ref();

        if let Some(ceiling) = &self.hourly_ceiling {
            match rate {
                None => {
                    return refused(format!(
                        "hourly ceiling is set but the hourly rate of {candidate} is unknown"
                    ));
                }
                Some(rate) => match rate.exceeds(ceiling) {
                    Ok(true) => {
                        return refused(format!(
                            "hourly rate {rate} of {candidate} exceeds the ceiling {ceiling}"
                        ));
                    }
                    Ok(false) => {}
                    Err(e) => return mismatch("hourly ceiling", e),
                },
            }
        }

        for (label, budget, spent) in [
            ("daily budget", &self.daily_budget, &facts.spent_today),
            (
                "monthly budget",
                &self.monthly_budget,
                &facts.spent_this_month,
            ),
        ] {
            let Some(budget) = budget else { continue };
            let (Some(rate), Some(spent)) = (rate, spent.as_ref()) else {
                return refused(format!(
                    "{label} is set but the rate or the spend so far is unknown"
                ));
            };
            // One more billed hour must still fit in the budget.
            let projected = match spent.checked_add(rate) {
                Ok(p) => p,
                Err(e) => return mismatch(label, e),
            };
            match projected.exceeds(budget) {
                Ok(true) => {
                    return refused(format!(
                        "{label} {budget} would be exceeded (spent {spent}, next hour {rate})"
                    ));
                }
                Ok(false) => {}
                Err(e) => return mismatch(label, e),
            }
        }

        if rate.is_none() {
            warnings.push(format!(
                "hourly rate of {candidate} is unknown; no cost estimate is available"
            ));
        }
        if self.has_hard_limit() {
            // FIN-04: say it plainly.
            warnings.push("budget limits are local checks, not a provider billing cap".to_owned());
        }
        BudgetDecision::Allowed { warnings }
    }

    /// Forecast for `hours` at `rate`. `None` when the rate is unknown.
    pub fn forecast(rate: Option<&Money>, hours: Decimal) -> Result<Option<Money>, MoneyError> {
        match rate {
            None => Ok(None),
            Some(rate) => rate.checked_mul(hours).map(Some),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitPolicy {
    /// `/exit` keeps a healthy runtime and warns about billing (OD-9).
    #[default]
    KeepRunning,
    /// `/exit` destroys the owned runtime.
    Destroy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildCleanupPolicy {
    /// Destroy the build runtime when the build ends, success or failure.
    #[default]
    DestroyRuntime,
    /// Keep the build runtime for inspection when the build fails after
    /// reaching `Ready`. Provisioning failures always compensate.
    RetainOnFailure,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Keep at most this many unprotected artifact versions per environment.
    pub keep_last: Option<u32>,
    /// Unprotected artifacts older than this may be proposed for pruning.
    pub max_age_days: Option<u32>,
    pub build_cleanup: BuildCleanupPolicy,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::money::{Currency, TaxTreatment};

    fn eur(v: i64) -> Money {
        Money::new(
            Decimal::new(v, 2),
            Currency::new("EUR").unwrap(),
            TaxTreatment::Excluded,
        )
        .unwrap()
    }
    fn ct(s: &str) -> CommercialType {
        CommercialType::new(s).unwrap()
    }

    #[test]
    fn no_limits_allows_with_unknown_rate_warning() {
        let policy = CostPolicy::default();
        let d = policy.evaluate_launch(&ct("L40S-1-48G"), &LaunchFacts::default());
        match d {
            BudgetDecision::Allowed { warnings } => {
                assert!(warnings.iter().any(|w| w.contains("unknown")));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn hard_limit_with_unknown_rate_fails_closed() {
        let policy = CostPolicy {
            hourly_ceiling: Some(eur(500)),
            ..Default::default()
        };
        let d = policy.evaluate_launch(&ct("H100-1-80G"), &LaunchFacts::default());
        assert!(matches!(d, BudgetDecision::Refused { reason } if reason.contains("unknown")));
    }

    #[test]
    fn hourly_ceiling_is_enforced() {
        let policy = CostPolicy {
            hourly_ceiling: Some(eur(200)),
            ..Default::default()
        };
        let over = LaunchFacts {
            hourly_rate: Some(eur(273)),
            ..Default::default()
        };
        assert!(
            !policy
                .evaluate_launch(&ct("H100-1-80G"), &over)
                .is_allowed()
        );
        let under = LaunchFacts {
            hourly_rate: Some(eur(140)),
            ..Default::default()
        };
        let d = policy.evaluate_launch(&ct("L40S-1-48G"), &under);
        match d {
            BudgetDecision::Allowed { warnings } => {
                assert!(
                    warnings
                        .iter()
                        .any(|w| w.contains("not a provider billing cap"))
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn budgets_fail_closed_without_spend_and_refuse_when_exceeded() {
        let policy = CostPolicy {
            daily_budget: Some(eur(1000)),
            ..Default::default()
        };
        let unknown_spend = LaunchFacts {
            hourly_rate: Some(eur(140)),
            ..Default::default()
        };
        assert!(
            !policy
                .evaluate_launch(&ct("L40S-1-48G"), &unknown_spend)
                .is_allowed()
        );
        let nearly_spent = LaunchFacts {
            hourly_rate: Some(eur(140)),
            spent_today: Some(eur(900)),
            ..Default::default()
        };
        assert!(
            !policy
                .evaluate_launch(&ct("L40S-1-48G"), &nearly_spent)
                .is_allowed()
        );
        let fine = LaunchFacts {
            hourly_rate: Some(eur(140)),
            spent_today: Some(eur(100)),
            ..Default::default()
        };
        assert!(
            policy
                .evaluate_launch(&ct("L40S-1-48G"), &fine)
                .is_allowed()
        );
    }

    #[test]
    fn currency_mismatch_fails_closed() {
        let policy = CostPolicy {
            hourly_ceiling: Some(eur(200)),
            ..Default::default()
        };
        let usd = Money::new(
            Decimal::ONE,
            Currency::new("USD").unwrap(),
            TaxTreatment::Excluded,
        )
        .unwrap();
        let facts = LaunchFacts {
            hourly_rate: Some(usd),
            ..Default::default()
        };
        assert!(
            !policy
                .evaluate_launch(&ct("L40S-1-48G"), &facts)
                .is_allowed()
        );
    }

    #[test]
    fn allowed_hardware_list_is_enforced() {
        let policy = CostPolicy {
            allowed_hardware: vec![ct("L40S-1-48G")],
            ..Default::default()
        };
        assert!(
            !policy
                .evaluate_launch(&ct("H100-1-80G"), &LaunchFacts::default())
                .is_allowed()
        );
        assert!(
            policy
                .evaluate_launch(&ct("L40S-1-48G"), &LaunchFacts::default())
                .is_allowed()
        );
    }

    #[test]
    fn forecast_is_none_for_unknown_rate() {
        assert_eq!(CostPolicy::forecast(None, Decimal::TEN).unwrap(), None);
        assert_eq!(
            CostPolicy::forecast(Some(&eur(140)), Decimal::TEN).unwrap(),
            Some(eur(1400))
        );
    }
}
