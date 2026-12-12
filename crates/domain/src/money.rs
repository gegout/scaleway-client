//! Money and cost observations (FIN-02, INV-8).
//!
//! Provider-reported amounts, estimated burn rate and forecasts are three
//! separate kinds and are never added together. Currencies are never summed.

use crate::time::Timestamp;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Currency(String);

impl Currency {
    pub fn new(code: &str) -> Result<Self, MoneyError> {
        if code.len() == 3 && code.chars().all(|c| c.is_ascii_uppercase()) {
            Ok(Self(code.to_owned()))
        } else {
            Err(MoneyError::InvalidCurrency(code.to_owned()))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Currency {
    type Error = MoneyError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(&value)
    }
}

impl From<Currency> for String {
    fn from(value: Currency) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaxTreatment {
    Excluded,
    Included,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MoneyError {
    #[error("invalid currency code {0:?}")]
    InvalidCurrency(String),
    #[error("cannot combine {left} and {right}: currencies are never summed")]
    CurrencyMismatch { left: String, right: String },
    #[error("cannot combine amounts with different tax treatment")]
    TaxMismatch,
    #[error("cannot combine a {left:?} amount with a {right:?} amount")]
    KindMismatch { left: CostKind, right: CostKind },
    #[error("amount overflow")]
    Overflow,
    #[error("amount must not be negative")]
    Negative,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Money {
    pub amount: Decimal,
    pub currency: Currency,
    pub tax: TaxTreatment,
}

impl Money {
    pub fn new(amount: Decimal, currency: Currency, tax: TaxTreatment) -> Result<Self, MoneyError> {
        if amount.is_sign_negative() && !amount.is_zero() {
            return Err(MoneyError::Negative);
        }
        Ok(Self {
            amount,
            currency,
            tax,
        })
    }

    pub fn zero(currency: Currency, tax: TaxTreatment) -> Self {
        Self {
            amount: Decimal::ZERO,
            currency,
            tax,
        }
    }

    fn check_compatible(&self, other: &Money) -> Result<(), MoneyError> {
        if self.currency != other.currency {
            return Err(MoneyError::CurrencyMismatch {
                left: self.currency.as_str().to_owned(),
                right: other.currency.as_str().to_owned(),
            });
        }
        // Mixing tax-included and tax-excluded amounts would double count or
        // drop tax (FIN-02).
        if self.tax != other.tax {
            return Err(MoneyError::TaxMismatch);
        }
        Ok(())
    }

    pub fn checked_add(&self, other: &Money) -> Result<Money, MoneyError> {
        self.check_compatible(other)?;
        let amount = self
            .amount
            .checked_add(other.amount)
            .ok_or(MoneyError::Overflow)?;
        Ok(Money {
            amount,
            currency: self.currency.clone(),
            tax: self.tax,
        })
    }

    pub fn checked_mul(&self, factor: Decimal) -> Result<Money, MoneyError> {
        if factor.is_sign_negative() && !factor.is_zero() {
            return Err(MoneyError::Negative);
        }
        let amount = self
            .amount
            .checked_mul(factor)
            .ok_or(MoneyError::Overflow)?;
        Ok(Money {
            amount,
            currency: self.currency.clone(),
            tax: self.tax,
        })
    }

    /// `Ok(true)` when `self > other`. Errors on mismatched currency or tax.
    pub fn exceeds(&self, other: &Money) -> Result<bool, MoneyError> {
        self.check_compatible(other)?;
        Ok(self.amount > other.amount)
    }
}

impl std::fmt::Display for Money {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tax = match self.tax {
            TaxTreatment::Excluded => "excl. tax",
            TaxTreatment::Included => "incl. tax",
            TaxTreatment::Unknown => "tax unknown",
        };
        write!(f, "{} {} ({tax})", self.amount, self.currency.as_str())
    }
}

/// The three figures that must stay apart (FIN-02, INV-8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostKind {
    ProviderReported,
    EstimatedBurnRate,
    Forecast,
}

impl CostKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::ProviderReported => "provider-reported",
            Self::EstimatedBurnRate => "ESTIMATE (burn rate)",
            Self::Forecast => "FORECAST",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateProvenance {
    /// Amount came from the provider billing tool.
    ProviderBilling,
    /// Rate read from provider product metadata.
    VerifiedRate,
    /// Rate typed into local configuration by the operator.
    ConfiguredRate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "coverage", content = "detail")]
pub enum Coverage {
    Complete,
    Partial(String),
    /// A total that could not be allocated to a project or resource.
    Unallocated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostObservation {
    pub kind: CostKind,
    pub money: Money,
    /// Human label of what the amount covers, e.g. `Compute` or a resource ID.
    pub subject: String,
    /// Billing period (`YYYY-MM`) or `per_hour` for a burn rate.
    pub period: String,
    /// Billed or estimated unit quantity, when known (FIN-02).
    pub quantity: Option<Decimal>,
    pub unit: Option<String>,
    pub provenance: RateProvenance,
    pub observed_at: Timestamp,
    pub coverage: Coverage,
}

impl CostObservation {
    /// Data older than `max_age_secs` is reported as stale (FIN-06).
    pub fn is_stale(&self, now: Timestamp, max_age_secs: u64) -> bool {
        now.since(self.observed_at) > max_age_secs
    }
}

/// Sum observations of one kind. Refuses to mix kinds, currencies or tax
/// treatments. An empty slice has no total (`None`), which is distinct from
/// a zero total.
pub fn total(observations: &[CostObservation]) -> Result<Option<(CostKind, Money)>, MoneyError> {
    let Some(first) = observations.first() else {
        return Ok(None);
    };
    let mut sum = first.money.clone();
    for obs in &observations[1..] {
        if obs.kind != first.kind {
            return Err(MoneyError::KindMismatch {
                left: first.kind,
                right: obs.kind,
            });
        }
        sum = sum.checked_add(&obs.money)?;
    }
    Ok(Some((first.kind, sum)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    fn eur(v: i64) -> Money {
        Money::new(
            Decimal::new(v, 2),
            Currency::new("EUR").unwrap(),
            TaxTreatment::Excluded,
        )
        .unwrap()
    }

    fn obs(kind: CostKind, money: Money) -> CostObservation {
        CostObservation {
            kind,
            money,
            subject: "Compute".into(),
            period: "2026-12".into(),
            quantity: None,
            unit: None,
            provenance: RateProvenance::ProviderBilling,
            observed_at: Timestamp(1_000),
            coverage: Coverage::Complete,
        }
    }

    #[test]
    fn currency_codes_are_validated() {
        assert!(Currency::new("EUR").is_ok());
        assert!(Currency::new("eur").is_err());
        assert!(Currency::new("EURO").is_err());
    }

    #[test]
    fn never_sums_currencies() {
        let usd = Money::new(
            Decimal::ONE,
            Currency::new("USD").unwrap(),
            TaxTreatment::Excluded,
        )
        .unwrap();
        assert!(matches!(
            eur(100).checked_add(&usd),
            Err(MoneyError::CurrencyMismatch { .. })
        ));
        assert_eq!(eur(100).checked_add(&eur(250)).unwrap(), eur(350));
    }

    #[test]
    fn never_mixes_tax_treatments() {
        let incl = Money::new(
            Decimal::ONE,
            Currency::new("EUR").unwrap(),
            TaxTreatment::Included,
        )
        .unwrap();
        assert_eq!(eur(100).checked_add(&incl), Err(MoneyError::TaxMismatch));
        assert_eq!(eur(100).exceeds(&incl), Err(MoneyError::TaxMismatch));
    }

    #[test]
    fn negative_amounts_are_rejected() {
        assert_eq!(
            Money::new(
                Decimal::new(-1, 0),
                Currency::new("EUR").unwrap(),
                TaxTreatment::Excluded
            ),
            Err(MoneyError::Negative)
        );
    }

    #[test]
    fn totals_never_mix_actual_and_estimated() {
        let actual = obs(CostKind::ProviderReported, eur(100));
        let estimate = obs(CostKind::EstimatedBurnRate, eur(100));
        assert!(matches!(
            total(&[actual.clone(), estimate]),
            Err(MoneyError::KindMismatch { .. })
        ));
        let (kind, sum) = total(&[actual.clone(), actual]).unwrap().unwrap();
        assert_eq!(kind, CostKind::ProviderReported);
        assert_eq!(sum, eur(200));
        assert_eq!(total(&[]).unwrap(), None);
    }

    #[test]
    fn staleness_is_relative_to_now() {
        let o = obs(CostKind::ProviderReported, eur(1));
        assert!(!o.is_stale(Timestamp(1_500), 600));
        assert!(o.is_stale(Timestamp(2_000), 600));
    }

    #[test]
    fn estimates_are_labelled() {
        assert!(CostKind::EstimatedBurnRate.label().contains("ESTIMATE"));
        assert!(CostKind::Forecast.label().contains("FORECAST"));
        assert_eq!(CostKind::ProviderReported.label(), "provider-reported");
    }
}
