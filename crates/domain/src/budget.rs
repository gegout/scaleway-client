//! Budget policies and the pure decision function (design v2, section 7).
//!
//! Three usage figures stay apart and are never merged (INV-8):
//! provider-reported, locally estimated, and projected. A decision uses
//! `max(reported, estimated) + open reservations + the request`.
//!
//! Everything fails closed: an unknown price, an unknown spend or a currency
//! mismatch under a monetary limit rejects the request.

use crate::catalog::{
    CatalogError, Ctx, EntityKind, Version, default_schema, lenient_decimal, lenient_decimal_opt,
    manifest_money, validate_header, validate_name,
};
use crate::ids::{CommercialType, DeploymentId, ReservationId};
use crate::money::{Currency, Money, TaxTreatment};
use crate::time::Timestamp;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

// ---------------------------------------------------------------------------
// Scope
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BudgetError {
    #[error(
        "invalid budget scope {0:?}: use account, project, agent:<name>, service:<name> or deployment:<id>"
    )]
    Scope(String),
    #[error("invalid budget window {0:?}: use hour, day, week, month or deployment")]
    Window(String),
    #[error("invalid budget action {0:?}")]
    Action(String),
}

/// What a budget covers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum BudgetScope {
    /// Everything this client knows about.
    Account,
    /// The project of the profile in use.
    Project,
    Agent(String),
    Service(String),
    Deployment(DeploymentId),
}

fn is_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

impl BudgetScope {
    pub fn parse(text: &str) -> Result<Self, BudgetError> {
        let bad = || BudgetError::Scope(text.to_owned());
        match text {
            "account" => return Ok(Self::Account),
            "project" => return Ok(Self::Project),
            _ => {}
        }
        let (kind, value) = text.split_once(':').ok_or_else(bad)?;
        match kind {
            "agent" if is_agent_name(value) => Ok(Self::Agent(value.to_owned())),
            "service" if validate_name(value).is_ok() => Ok(Self::Service(value.to_owned())),
            "deployment" => DeploymentId::parse(value)
                .map(Self::Deployment)
                .map_err(|_| bad()),
            _ => Err(bad()),
        }
    }

    pub fn agent(name: &str) -> Result<Self, BudgetError> {
        Self::parse(&format!("agent:{name}"))
    }

    pub fn service(name: &str) -> Result<Self, BudgetError> {
        Self::parse(&format!("service:{name}"))
    }

    /// A policy on `self` applies to a request that touches `touched`.
    /// The account scope applies to every request.
    pub fn applies_to(&self, touched: &[BudgetScope]) -> bool {
        matches!(self, Self::Account) || touched.contains(self)
    }
}

impl fmt::Display for BudgetScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Account => f.write_str("account"),
            Self::Project => f.write_str("project"),
            Self::Agent(name) => write!(f, "agent:{name}"),
            Self::Service(name) => write!(f, "service:{name}"),
            Self::Deployment(id) => write!(f, "deployment:{id}"),
        }
    }
}

impl FromStr for BudgetScope {
    type Err = BudgetError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for BudgetScope {
    type Error = BudgetError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<BudgetScope> for String {
    fn from(value: BudgetScope) -> Self {
        value.to_string()
    }
}

// ---------------------------------------------------------------------------
// Window
// ---------------------------------------------------------------------------

/// A budget window. Calendar windows are UTC. A week starts on Monday.
/// `deployment` has no calendar bounds: it is the whole life of whatever the
/// scope covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetWindow {
    Hour,
    Day,
    Week,
    Month,
    Deployment,
}

const DAY: i64 = 86_400;

/// Howard Hinnant's `civil_from_days`, proleptic Gregorian calendar.
fn civil_from_days(z: i64) -> (i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m)
}

/// Days since the epoch of the first day of a month.
fn days_from_civil(y: i64, m: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

impl BudgetWindow {
    pub const CALENDAR: [BudgetWindow; 4] = [Self::Hour, Self::Day, Self::Week, Self::Month];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Deployment => "deployment",
        }
    }

    pub fn parse(text: &str) -> Result<Self, BudgetError> {
        match text {
            "hour" => Ok(Self::Hour),
            "day" => Ok(Self::Day),
            "week" => Ok(Self::Week),
            "month" => Ok(Self::Month),
            "deployment" => Ok(Self::Deployment),
            other => Err(BudgetError::Window(other.to_owned())),
        }
    }

    /// First instant of the window that contains `at`. `None` for
    /// `deployment`.
    pub fn start(self, at: Timestamp) -> Option<Timestamp> {
        let t = at.seconds();
        let days = t.div_euclid(DAY);
        Some(Timestamp(match self {
            Self::Hour => t.div_euclid(3600) * 3600,
            Self::Day => days * DAY,
            // 1970-01-01 was a Thursday.
            Self::Week => (days - (days + 3).rem_euclid(7)) * DAY,
            Self::Month => {
                let (y, m) = civil_from_days(days);
                days_from_civil(y, m) * DAY
            }
            Self::Deployment => return None,
        }))
    }

    /// First instant after the window that contains `at` (exclusive end).
    pub fn end(self, at: Timestamp) -> Option<Timestamp> {
        let start = self.start(at)?.seconds();
        Some(Timestamp(match self {
            Self::Hour => start + 3600,
            Self::Day => start + DAY,
            Self::Week => start + 7 * DAY,
            Self::Month => {
                let (y, m) = civil_from_days(start.div_euclid(DAY));
                let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
                days_from_civil(ny, nm) * DAY
            }
            Self::Deployment => return None,
        }))
    }

    /// Longest possible length of the window, in hours.
    pub fn max_hours(self) -> Option<Decimal> {
        match self {
            Self::Hour => Some(Decimal::ONE),
            Self::Day => Some(Decimal::from(24u32)),
            Self::Week => Some(Decimal::from(168u32)),
            Self::Month => Some(Decimal::from(744u32)),
            Self::Deployment => None,
        }
    }
}

impl fmt::Display for BudgetWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Start of the budget window that contains `at` (UTC calendar windows).
pub fn window_start(window: BudgetWindow, at: Timestamp) -> Option<Timestamp> {
    window.start(at)
}

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

fn tax_excluded() -> TaxTreatment {
    TaxTreatment::Excluded
}

/// One monetary limit over one window. The concurrency keys are accepted
/// here because the contract example writes them under `[[limits]]`; they
/// apply to the whole policy (see [`BudgetPolicy::max_instances`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetLimit {
    pub window: BudgetWindow,
    #[serde(deserialize_with = "lenient_decimal")]
    pub amount: Decimal,
    pub currency: Currency,
    #[serde(default = "tax_excluded")]
    pub tax: TaxTreatment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_instances: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_gpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hardware: Vec<CommercialType>,
}

impl BudgetLimit {
    pub fn new(window: BudgetWindow, amount: Money) -> Self {
        Self {
            window,
            amount: amount.amount,
            currency: amount.currency,
            tax: amount.tax,
            max_instances: None,
            max_gpus: None,
            allowed_hardware: Vec::new(),
        }
    }

    pub fn money(&self) -> Money {
        Money {
            amount: self.amount,
            currency: self.currency.clone(),
            tax: self.tax,
        }
    }
}

/// Fractions of a limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thresholds {
    #[serde(default = "d_warn", deserialize_with = "lenient_decimal")]
    pub warn: Decimal,
    #[serde(default = "d_throttle", deserialize_with = "lenient_decimal")]
    pub throttle: Decimal,
    #[serde(default = "d_hard_stop", deserialize_with = "lenient_decimal")]
    pub hard_stop: Decimal,
}

fn d_warn() -> Decimal {
    Decimal::new(7, 1)
}
fn d_throttle() -> Decimal {
    Decimal::new(9, 1)
}
fn d_hard_stop() -> Decimal {
    Decimal::ONE
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            warn: d_warn(),
            throttle: d_throttle(),
            hard_stop: d_hard_stop(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetAction {
    Notify,
    RejectNew,
    CheaperHardware,
    ReduceConcurrency,
    SuspendIdle,
    StopRunning,
    ReleaseRuntime,
}

impl BudgetAction {
    pub const ALL: [BudgetAction; 7] = [
        Self::Notify,
        Self::RejectNew,
        Self::CheaperHardware,
        Self::ReduceConcurrency,
        Self::SuspendIdle,
        Self::StopRunning,
        Self::ReleaseRuntime,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Notify => "notify",
            Self::RejectNew => "reject_new",
            Self::CheaperHardware => "cheaper_hardware",
            Self::ReduceConcurrency => "reduce_concurrency",
            Self::SuspendIdle => "suspend_idle",
            Self::StopRunning => "stop_running",
            Self::ReleaseRuntime => "release_runtime",
        }
    }

    pub fn parse(text: &str) -> Result<Self, BudgetError> {
        Self::ALL
            .into_iter()
            .find(|a| a.as_str() == text)
            .ok_or_else(|| BudgetError::Action(text.to_owned()))
    }
}

impl fmt::Display for BudgetAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn d_throttle_actions() -> Vec<BudgetAction> {
    vec![BudgetAction::Notify]
}
fn d_hard_stop_actions() -> Vec<BudgetAction> {
    vec![BudgetAction::Notify, BudgetAction::RejectNew]
}

/// What to do at each threshold. `reserve_hours` is accepted here because
/// the contract example writes it after `[actions]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetActions {
    #[serde(default = "d_throttle_actions")]
    pub throttle: Vec<BudgetAction>,
    #[serde(default = "d_hard_stop_actions")]
    pub hard_stop: Vec<BudgetAction>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_decimal_opt"
    )]
    pub reserve_hours: Option<Decimal>,
}

impl Default for BudgetActions {
    fn default() -> Self {
        Self {
            throttle: d_throttle_actions(),
            hard_stop: d_hard_stop_actions(),
            reserve_hours: None,
        }
    }
}

fn d_version() -> Version {
    Version::initial()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetPolicy {
    #[serde(default = "default_schema")]
    pub schema: String,
    pub name: String,
    #[serde(default = "d_version")]
    pub version: Version,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub scope: BudgetScope,
    #[serde(default)]
    pub limits: Vec<BudgetLimit>,
    /// Hard ceiling on the hourly rate of any hardware in scope.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "manifest_money::option::deserialize"
    )]
    pub max_hourly_price: Option<Money>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_instances: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_gpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hardware: Vec<CommercialType>,
    #[serde(default)]
    pub thresholds: Thresholds,
    #[serde(default)]
    pub actions: BudgetActions,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_decimal_opt"
    )]
    pub reserve_hours: Option<Decimal>,
}

impl BudgetPolicy {
    /// A policy with no limit yet and the default thresholds and actions.
    pub fn new(name: &str, scope: BudgetScope) -> Self {
        Self {
            schema: default_schema(),
            name: name.to_owned(),
            version: d_version(),
            description: String::new(),
            tags: Vec::new(),
            scope,
            limits: Vec::new(),
            max_hourly_price: None,
            max_instances: None,
            max_gpus: None,
            allowed_hardware: Vec::new(),
            thresholds: Thresholds::default(),
            actions: BudgetActions::default(),
            reserve_hours: None,
        }
    }

    /// Hours of spend held by a reservation. Default 1.
    pub fn reserve_hours(&self) -> Decimal {
        self.reserve_hours
            .or(self.actions.reserve_hours)
            .unwrap_or(Decimal::ONE)
    }

    /// The strictest `max_instances` of the policy and its limits.
    pub fn max_instances(&self) -> Option<u32> {
        self.limits
            .iter()
            .filter_map(|l| l.max_instances)
            .chain(self.max_instances)
            .min()
    }

    /// The strictest `max_gpus` of the policy and its limits.
    pub fn max_gpus(&self) -> Option<u32> {
        self.limits
            .iter()
            .filter_map(|l| l.max_gpus)
            .chain(self.max_gpus)
            .min()
    }

    /// Hardware is allowed when every non-empty allow list contains it.
    pub fn allows_hardware(&self, hardware: &CommercialType) -> bool {
        std::iter::once(&self.allowed_hardware)
            .chain(self.limits.iter().map(|l| &l.allowed_hardware))
            .filter(|list| !list.is_empty())
            .all(|list| list.contains(hardware))
    }

    pub fn has_hardware_list(&self) -> bool {
        !self.allowed_hardware.is_empty()
            || self.limits.iter().any(|l| !l.allowed_hardware.is_empty())
    }

    pub fn validate(&self) -> Result<(), CatalogError> {
        validate_header(
            &self.schema,
            &self.name,
            &self.description,
            &self.tags,
            EntityKind::Budget,
        )?;
        let ctx = Ctx::new(EntityKind::Budget, &self.name);
        let mut windows = std::collections::BTreeSet::new();
        for limit in &self.limits {
            if limit.amount.is_sign_negative() && !limit.amount.is_zero() {
                return ctx.fail(
                    format!("limits.{}", limit.window),
                    "amount must not be negative",
                );
            }
            if !windows.insert(limit.window) {
                return ctx.fail("limits", format!("window {} has two limits", limit.window));
            }
        }
        if self.max_instances() == Some(0) {
            return ctx.fail(
                "max_instances",
                "0 would reject everything; remove the key or use 1 or more",
            );
        }
        let t = &self.thresholds;
        let ordered = t.warn > Decimal::ZERO
            && t.warn <= t.throttle
            && t.throttle <= t.hard_stop
            && t.hard_stop <= Decimal::from(10u32);
        if !ordered {
            return ctx.fail("thresholds", "need 0 < warn <= throttle <= hard_stop <= 10");
        }
        // Releasing a runtime deletes the server: only at hard stop, and
        // only when listed (design section 7).
        if self
            .actions
            .throttle
            .contains(&BudgetAction::ReleaseRuntime)
        {
            return ctx.fail(
                "actions.throttle",
                "release_runtime may be listed only under hard_stop",
            );
        }
        for (field, list) in [
            ("actions.throttle", &self.actions.throttle),
            ("actions.hard_stop", &self.actions.hard_stop),
        ] {
            let mut seen = std::collections::BTreeSet::new();
            if list.iter().any(|a| !seen.insert(*a)) {
                return ctx.fail(field, "an action is listed twice");
            }
        }
        let hours = self.reserve_hours();
        if hours <= Decimal::ZERO || hours > Decimal::from(720u32) {
            return ctx.fail("reserve_hours", "must be above 0 and at most 720");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Usage and requests
// ---------------------------------------------------------------------------

/// Usage of one scope over one window, in one currency.
///
/// The three figures have different provenance and are never added to each
/// other. `reported` comes from provider billing only; `estimated` and
/// `projected` are local calculations (INV-8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageFigures {
    pub scope: BudgetScope,
    pub window: BudgetWindow,
    pub window_start: Option<Timestamp>,
    pub window_end: Option<Timestamp>,
    /// Provider billing. Delayed. `None`: not available for this scope and
    /// window. Never an estimate.
    pub reported: Option<Money>,
    /// ESTIMATE: rate x running time, plus storage and IP when rates are
    /// configured. `None`: nothing could be estimated.
    pub estimated: Option<Money>,
    /// FORECAST: `estimated` plus the current burn rate to the window end.
    pub projected: Option<Money>,
    /// Open reservations.
    pub reserved: Option<Money>,
    /// ESTIMATE: current hourly burn rate.
    pub burn_rate_hourly: Option<Money>,
    /// What the figures leave out. Informational.
    pub incomplete: Vec<String>,
    /// Spend that exists but could not be counted (unknown rate of a live
    /// deployment, another currency). A monetary limit cannot be evaluated
    /// while this is not empty, so new spend is rejected.
    pub blocking: Vec<String>,
}

impl UsageFigures {
    pub fn empty(scope: BudgetScope, window: BudgetWindow, at: Timestamp) -> Self {
        Self {
            scope,
            window,
            window_start: window.start(at),
            window_end: window.end(at),
            reported: None,
            estimated: None,
            projected: None,
            reserved: None,
            burn_rate_hourly: None,
            incomplete: Vec::new(),
            blocking: Vec::new(),
        }
    }

    /// `max(reported, estimated) + reserved`, in the currency of `limit`.
    /// `Err` explains why the basis is unknown.
    pub fn basis(&self, limit: &Money) -> Result<Money, String> {
        if let Some(first) = self.blocking.first() {
            return Err(format!("spend so far is not fully known: {first}"));
        }
        let Some(estimated) = &self.estimated else {
            return Err("the estimated spend is unknown".to_owned());
        };
        compatible(estimated, limit, "estimated spend")?;
        let mut base = estimated.clone();
        if let Some(reported) = &self.reported {
            compatible(reported, limit, "provider-reported spend")?;
            if reported.amount > base.amount {
                base = reported.clone();
            }
        }
        if let Some(reserved) = &self.reserved {
            compatible(reserved, limit, "reserved amount")?;
            base = base.checked_add(reserved).map_err(|e| e.to_string())?;
        }
        Ok(base)
    }
}

fn compatible(amount: &Money, limit: &Money, what: &str) -> Result<(), String> {
    if amount.currency != limit.currency {
        return Err(format!(
            "{what} is in {} but the limit is in {}; currencies are never converted",
            amount.currency.as_str(),
            limit.currency.as_str()
        ));
    }
    if amount.tax != limit.tax {
        return Err(format!("{what} and the limit use different tax treatments"));
    }
    Ok(())
}

/// Usage of one scope, per window.
pub type PolicyUsage = BTreeMap<BudgetWindow, UsageFigures>;

/// Instances and GPUs that currently consume compute in a scope, open
/// reservations included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConcurrencyFigures {
    pub instances: u32,
    pub gpus: u32,
}

/// One cost-generating operation, checked before it starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendRequest {
    /// What is about to happen, e.g. `service.deploy`.
    pub operation: String,
    /// Stable identifier of the target, e.g. a service name.
    pub subject: String,
    /// Every scope the spend counts against. A policy on `account` always
    /// applies.
    pub scopes: Vec<BudgetScope>,
    pub hardware: Option<CommercialType>,
    /// `None`: the price is unknown.
    pub hourly_rate: Option<Money>,
    pub gpu_count: u32,
    /// New compute instances the operation starts (0 for a capture).
    pub instances: u32,
    /// 0: unknown; the policy's `reserve_hours` is used.
    pub expected_hours: Decimal,
    pub one_off_cost: Option<Money>,
    /// What the price of this request leaves out, e.g. storage for which
    /// no rate is configured. A request that starts no compute and has
    /// such a note is evaluated at cost zero and the note is surfaced as a
    /// warning: it is not rejected for an unknown price. Unknown compute
    /// prices still fail closed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<String>,
}

impl SpendRequest {
    /// A request that touches the account and project scopes, starts one
    /// instance and has no known price yet.
    pub fn new(operation: &str, subject: &str) -> Self {
        Self {
            operation: operation.to_owned(),
            subject: subject.to_owned(),
            scopes: vec![BudgetScope::Account, BudgetScope::Project],
            hardware: None,
            hourly_rate: None,
            gpu_count: 0,
            instances: 1,
            expected_hours: Decimal::ZERO,
            one_off_cost: None,
            incomplete: Vec::new(),
        }
    }

    /// Record a part of the price that is not estimated.
    pub fn with_incomplete(mut self, note: impl Into<String>) -> Self {
        let note = note.into();
        if !self.incomplete.contains(&note) {
            self.incomplete.push(note);
        }
        self
    }

    /// No compute, no known one-off cost, and an explicit note saying what
    /// is not estimated: counted as zero, with a warning.
    pub fn is_unpriced_storage(&self) -> bool {
        !self.uses_compute() && self.one_off_cost.is_none() && !self.incomplete.is_empty()
    }

    pub fn with_scope(mut self, scope: BudgetScope) -> Self {
        if !self.scopes.contains(&scope) {
            self.scopes.push(scope);
        }
        self
    }

    pub fn with_hardware(
        mut self,
        hardware: CommercialType,
        hourly_rate: Option<Money>,
        gpu_count: u32,
    ) -> Self {
        self.hardware = Some(hardware);
        self.hourly_rate = hourly_rate;
        self.gpu_count = gpu_count;
        self
    }

    pub fn with_hours(mut self, hours: Decimal) -> Self {
        self.expected_hours = hours;
        self
    }

    pub fn uses_compute(&self) -> bool {
        self.hardware.is_some() || self.hourly_rate.is_some()
    }

    /// Cost of the request over at most `max_hours`. `Ok(None)`: unknown.
    /// `default_hours` is used when `expected_hours` is 0.
    pub fn cost(
        &self,
        max_hours: Option<Decimal>,
        default_hours: Decimal,
    ) -> Result<Option<Money>, String> {
        let mut total: Option<Money> = None;
        if self.uses_compute() {
            let Some(rate) = &self.hourly_rate else {
                return Ok(None);
            };
            let mut hours = if self.expected_hours > Decimal::ZERO {
                self.expected_hours
            } else {
                default_hours
            };
            if let Some(max) = max_hours
                && hours > max
            {
                hours = max;
            }
            total = Some(rate.checked_mul(hours).map_err(|e| e.to_string())?);
        }
        if let Some(one_off) = &self.one_off_cost {
            total = Some(match total {
                Some(t) => t.checked_add(one_off).map_err(|e| e.to_string())?,
                None => one_off.clone(),
            });
        }
        Ok(total)
    }
}

/// A request held between `authorize` and the moment its spend shows up in
/// the estimate. It expires, so a crash cannot leak it forever.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    pub id: ReservationId,
    pub actor: String,
    pub request: SpendRequest,
    /// Hours held when the request does not say how long it runs.
    pub default_hours: Decimal,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
}

impl Reservation {
    pub fn is_open(&self, now: Timestamp) -> bool {
        now < self.expires_at
    }

    /// The amount held against a limit over `window`: the cost the request
    /// was evaluated with. `Ok(None)`: the price was unknown.
    pub fn amount(&self, window: BudgetWindow) -> Result<Option<Money>, String> {
        self.request.cost(window.max_hours(), self.default_hours)
    }

    /// The reservation holds no amount by design (storage without a
    /// configured rate), as opposed to an unknown compute price.
    pub fn holds_nothing(&self) -> bool {
        self.request.is_unpriced_storage()
    }
}

// ---------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision")]
pub enum SpendDecision {
    Allowed,
    Warned {
        messages: Vec<String>,
    },
    /// The request may proceed; the caller should apply `actions`.
    Throttled {
        actions: Vec<BudgetAction>,
        messages: Vec<String>,
    },
    Rejected {
        reason: String,
    },
}

impl SpendDecision {
    /// The value written to the `decision` column of the audit table.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Warned { .. } => "warned",
            Self::Throttled { .. } => "throttled",
            Self::Rejected { .. } => "rejected",
        }
    }

    pub fn is_rejected(&self) -> bool {
        matches!(self, Self::Rejected { .. })
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Allowed => 0,
            Self::Warned { .. } => 1,
            Self::Throttled { .. } => 2,
            Self::Rejected { .. } => 3,
        }
    }

    /// The stricter of two decisions. Messages and actions of decisions of
    /// the same strictness are merged.
    pub fn strictest(self, other: SpendDecision) -> SpendDecision {
        fn merge<T: PartialEq>(mut a: Vec<T>, b: Vec<T>) -> Vec<T> {
            for item in b {
                if !a.contains(&item) {
                    a.push(item);
                }
            }
            a
        }
        match (self, other) {
            (Self::Rejected { reason: a }, Self::Rejected { reason: b }) => Self::Rejected {
                reason: if a == b { a } else { format!("{a}; {b}") },
            },
            (
                Self::Throttled {
                    actions: a,
                    messages: m,
                },
                Self::Throttled {
                    actions: b,
                    messages: n,
                },
            ) => Self::Throttled {
                actions: merge(a, b),
                messages: merge(m, n),
            },
            (Self::Throttled { actions, messages }, Self::Warned { messages: more })
            | (Self::Warned { messages: more }, Self::Throttled { actions, messages }) => {
                Self::Throttled {
                    actions,
                    messages: merge(messages, more),
                }
            }
            (Self::Warned { messages: a }, Self::Warned { messages: b }) => Self::Warned {
                messages: merge(a, b),
            },
            (a, b) => {
                if b.rank() > a.rank() {
                    b
                } else {
                    a
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThresholdLevel {
    Ok,
    Warn,
    Throttle,
    HardStop,
}

impl ThresholdLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Throttle => "throttle",
            Self::HardStop => "hard_stop",
        }
    }
}

/// One limit against the usage of its window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitAssessment {
    pub window: BudgetWindow,
    pub limit: Money,
    /// `max(reported, estimated) + reserved` (+ the request, in a decision).
    /// `None`: unknown; see `note`.
    pub basis: Option<Money>,
    /// `basis / limit`. `None` when the basis is unknown or the limit is 0.
    pub ratio: Option<Decimal>,
    pub level: ThresholdLevel,
    pub note: Option<String>,
}

/// A policy against current usage, with no request. Used by `budget status`
/// and by the supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyAssessment {
    pub level: ThresholdLevel,
    pub limits: Vec<LimitAssessment>,
    /// Actions the policy lists for `level`.
    pub actions: Vec<BudgetAction>,
    /// New spend in this scope would be rejected now.
    pub rejects_new: bool,
    pub messages: Vec<String>,
}

fn assess_limit(
    policy: &BudgetPolicy,
    limit: &BudgetLimit,
    usage: &PolicyUsage,
    extra: Option<&Money>,
) -> LimitAssessment {
    let money = limit.money();
    let unknown = |note: String| LimitAssessment {
        window: limit.window,
        limit: money.clone(),
        basis: None,
        ratio: None,
        level: ThresholdLevel::Ok,
        note: Some(note),
    };
    let Some(figures) = usage.get(&limit.window) else {
        return unknown(format!("usage for the {} window is unknown", limit.window));
    };
    let mut basis = match figures.basis(&money) {
        Ok(b) => b,
        Err(why) => return unknown(why),
    };
    if let Some(extra) = extra {
        if let Err(why) = compatible(extra, &money, "the request cost") {
            return unknown(why);
        }
        basis = match basis.checked_add(extra) {
            Ok(b) => b,
            Err(e) => return unknown(e.to_string()),
        };
    }
    let t = &policy.thresholds;
    let (ratio, level) = if money.amount.is_zero() {
        let level = if basis.amount > Decimal::ZERO {
            ThresholdLevel::HardStop
        } else {
            ThresholdLevel::Ok
        };
        (None, level)
    } else {
        let ratio = basis.amount / money.amount;
        // A request may bring usage exactly to the hard stop. Usage that
        // already sits on it is at hard stop.
        let over_hard = if extra.is_some() {
            ratio > t.hard_stop
        } else {
            ratio >= t.hard_stop
        };
        let level = if over_hard {
            ThresholdLevel::HardStop
        } else if ratio >= t.throttle {
            ThresholdLevel::Throttle
        } else if ratio >= t.warn {
            ThresholdLevel::Warn
        } else {
            ThresholdLevel::Ok
        };
        (Some(ratio.round_dp(4)), level)
    };
    LimitAssessment {
        window: limit.window,
        limit: money,
        basis: Some(basis),
        ratio,
        level,
        note: None,
    }
}

fn describe(policy: &BudgetPolicy, a: &LimitAssessment) -> String {
    let basis = a
        .basis
        .as_ref()
        .map(|b| b.amount.round_dp(4).to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    format!(
        "budget {} ({}): {} of {} {} per {} ({})",
        policy.name,
        policy.scope,
        basis,
        a.limit.amount,
        a.limit.currency.as_str(),
        a.window,
        match a.ratio {
            Some(r) => format!("{}%", (r * Decimal::from(100u32)).round_dp(1)),
            None => "ratio unknown".to_owned(),
        }
    )
}

/// Evaluate a policy against current usage, with no request.
pub fn assess(
    policy: &BudgetPolicy,
    usage: &PolicyUsage,
    concurrency: &ConcurrencyFigures,
) -> PolicyAssessment {
    let mut level = ThresholdLevel::Ok;
    let mut messages = Vec::new();
    let mut rejects_new = false;
    let mut limits = Vec::new();
    for limit in &policy.limits {
        let a = assess_limit(policy, limit, usage, None);
        if let Some(note) = &a.note {
            // Unknown spend under a monetary limit: fail closed.
            rejects_new = true;
            level = level.max(ThresholdLevel::Warn);
            messages.push(format!(
                "budget {} ({}), {} limit: {note}",
                policy.name, policy.scope, a.window
            ));
        } else if a.level > ThresholdLevel::Ok {
            messages.push(describe(policy, &a));
        }
        level = level.max(a.level);
        limits.push(a);
    }
    if let Some(max) = policy.max_instances()
        && concurrency.instances >= max
    {
        rejects_new = true;
        if concurrency.instances > max {
            level = level.max(ThresholdLevel::Throttle);
            messages.push(format!(
                "budget {} ({}): {} instances run, the limit is {max}",
                policy.name, policy.scope, concurrency.instances
            ));
        }
    }
    if let Some(max) = policy.max_gpus()
        && concurrency.gpus > max
    {
        level = level.max(ThresholdLevel::Throttle);
        messages.push(format!(
            "budget {} ({}): {} GPUs are in use, the limit is {max}",
            policy.name, policy.scope, concurrency.gpus
        ));
    }
    let actions = match level {
        ThresholdLevel::Ok => Vec::new(),
        ThresholdLevel::Warn => vec![BudgetAction::Notify],
        ThresholdLevel::Throttle => policy.actions.throttle.clone(),
        ThresholdLevel::HardStop => policy.actions.hard_stop.clone(),
    };
    if level == ThresholdLevel::HardStop || actions.contains(&BudgetAction::RejectNew) {
        rejects_new = true;
    }
    PolicyAssessment {
        level,
        limits,
        actions,
        rejects_new,
        messages,
    }
}

fn rejected(policy: &BudgetPolicy, why: impl fmt::Display) -> SpendDecision {
    SpendDecision::Rejected {
        reason: format!("budget {} ({}): {why}", policy.name, policy.scope),
    }
}

/// Decide whether `request` may proceed under `policy`.
///
/// `usage` holds the figures of the policy scope for each window that has a
/// limit; `concurrency` what currently runs in that scope. The function is
/// pure and fails closed.
pub fn evaluate(
    policy: &BudgetPolicy,
    usage: &PolicyUsage,
    concurrency: &ConcurrencyFigures,
    request: &SpendRequest,
) -> SpendDecision {
    // 1. Hardware allow list.
    if let Some(hardware) = &request.hardware
        && !policy.allows_hardware(hardware)
    {
        return rejected(
            policy,
            format!("hardware {hardware} is not in the allowed hardware list"),
        );
    }

    // 2. Hourly price ceiling.
    if let Some(ceiling) = &policy.max_hourly_price
        && request.uses_compute()
    {
        let Some(rate) = &request.hourly_rate else {
            return rejected(
                policy,
                "max_hourly_price is set but the hourly price of the request is unknown",
            );
        };
        match rate.exceeds(ceiling) {
            Ok(true) => {
                return rejected(
                    policy,
                    format!("hourly price {rate} exceeds max_hourly_price {ceiling}"),
                );
            }
            Ok(false) => {}
            Err(e) => return rejected(policy, format!("max_hourly_price cannot be checked: {e}")),
        }
    }

    // 3. Concurrency.
    if request.instances > 0
        && let Some(max) = policy.max_instances()
    {
        let after = concurrency.instances.saturating_add(request.instances);
        if after > max {
            return rejected(
                policy,
                format!(
                    "max_instances is {max}; {} already run or are reserved",
                    concurrency.instances
                ),
            );
        }
    }
    if request.gpu_count > 0
        && let Some(max) = policy.max_gpus()
    {
        let after = concurrency.gpus.saturating_add(request.gpu_count);
        if after > max {
            return rejected(
                policy,
                format!(
                    "max_gpus is {max}; {} are in use or reserved and the request needs {}",
                    concurrency.gpus, request.gpu_count
                ),
            );
        }
    }

    // 4. Monetary limits.
    let mut level = ThresholdLevel::Ok;
    let mut messages = Vec::new();
    for limit in &policy.limits {
        let cost = match request.cost(limit.window.max_hours(), policy.reserve_hours()) {
            Ok(Some(cost)) => cost,
            // Storage without a configured rate: zero, with a warning.
            Ok(None) if request.is_unpriced_storage() => {
                Money::zero(limit.currency.clone(), limit.tax)
            }
            Ok(None) => {
                return rejected(
                    policy,
                    format!(
                        "a {} limit is set but the price of the request is unknown",
                        limit.window
                    ),
                );
            }
            Err(e) => return rejected(policy, format!("the request cost is invalid: {e}")),
        };
        let a = assess_limit(policy, limit, usage, Some(&cost));
        if let Some(note) = &a.note {
            return rejected(
                policy,
                format!("the {} limit cannot be evaluated: {note}", a.window),
            );
        }
        if a.level == ThresholdLevel::HardStop {
            return rejected(
                policy,
                format!(
                    "the request would exceed the {} limit: {}",
                    a.window,
                    describe(policy, &a)
                ),
            );
        }
        if a.level > ThresholdLevel::Ok {
            messages.push(describe(policy, &a));
        }
        level = level.max(a.level);
    }
    for figures in usage.values() {
        for note in &figures.incomplete {
            let note = format!("estimate is incomplete: {note}");
            if level > ThresholdLevel::Ok && !messages.contains(&note) {
                messages.push(note);
            }
        }
    }

    for note in &request.incomplete {
        if !messages.contains(note) {
            messages.push(note.clone());
        }
    }

    match level {
        ThresholdLevel::Ok if !request.incomplete.is_empty() => SpendDecision::Warned { messages },
        ThresholdLevel::Ok => SpendDecision::Allowed,
        ThresholdLevel::Warn => SpendDecision::Warned { messages },
        ThresholdLevel::Throttle | ThresholdLevel::HardStop => {
            if policy.actions.throttle.contains(&BudgetAction::RejectNew) {
                rejected(
                    policy,
                    format!(
                        "the throttle threshold is reached and the policy rejects new spend: {}",
                        messages.join("; ")
                    ),
                )
            } else {
                SpendDecision::Throttled {
                    actions: policy.actions.throttle.clone(),
                    messages,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: Timestamp = Timestamp(1_797_066_600); // 2026-12-12T09:10:00Z, a Saturday

    fn eur(cents: i64) -> Money {
        Money::new(
            Decimal::new(cents, 2),
            Currency::new("EUR").unwrap(),
            TaxTreatment::Excluded,
        )
        .unwrap()
    }
    fn usd(cents: i64) -> Money {
        Money::new(
            Decimal::new(cents, 2),
            Currency::new("USD").unwrap(),
            TaxTreatment::Excluded,
        )
        .unwrap()
    }
    fn ct(s: &str) -> CommercialType {
        CommercialType::new(s).unwrap()
    }

    fn policy(day_limit_cents: i64) -> BudgetPolicy {
        let mut p = BudgetPolicy::new("project-default", BudgetScope::Project);
        p.limits
            .push(BudgetLimit::new(BudgetWindow::Day, eur(day_limit_cents)));
        p
    }

    fn usage(estimated: i64, reported: Option<i64>, reserved: i64) -> PolicyUsage {
        let mut f = UsageFigures::empty(BudgetScope::Project, BudgetWindow::Day, NOW);
        f.estimated = Some(eur(estimated));
        f.reported = reported.map(eur);
        f.reserved = Some(eur(reserved));
        BTreeMap::from([(BudgetWindow::Day, f)])
    }

    fn request(rate_cents: Option<i64>, hours: i64) -> SpendRequest {
        SpendRequest::new("service.deploy", "web-demo")
            .with_hardware(ct("L4-1-24G"), rate_cents.map(eur), 1)
            .with_hours(Decimal::from(hours))
    }

    fn none() -> ConcurrencyFigures {
        ConcurrencyFigures::default()
    }

    #[test]
    fn scopes_parse_and_display() {
        let id = DeploymentId::generate();
        for text in [
            "account".to_owned(),
            "project".to_owned(),
            "agent:claude".to_owned(),
            "service:web-demo".to_owned(),
            format!("deployment:{id}"),
        ] {
            let scope = BudgetScope::parse(&text).unwrap();
            assert_eq!(scope.to_string(), text);
            let json = serde_json::to_string(&scope).unwrap();
            assert_eq!(serde_json::from_str::<BudgetScope>(&json).unwrap(), scope);
        }
        for bad in [
            "",
            "org",
            "agent:",
            "agent:a b",
            "service:Bad",
            "deployment:x",
            "project:1",
            "team:x",
        ] {
            assert!(
                matches!(BudgetScope::parse(bad), Err(BudgetError::Scope(_))),
                "{bad}"
            );
        }
        assert_eq!(
            BudgetScope::agent("codex").unwrap(),
            BudgetScope::Agent("codex".into())
        );
    }

    #[test]
    fn account_policies_apply_to_every_request() {
        let touched = [BudgetScope::Project, BudgetScope::Agent("a".into())];
        assert!(BudgetScope::Account.applies_to(&touched));
        assert!(BudgetScope::Project.applies_to(&touched));
        assert!(BudgetScope::Agent("a".into()).applies_to(&touched));
        assert!(!BudgetScope::Agent("b".into()).applies_to(&touched));
        assert!(!BudgetScope::Service("web".into()).applies_to(&touched));
    }

    #[test]
    fn calendar_windows_start_and_end_in_utc() {
        let s = |w: BudgetWindow| w.start(NOW).unwrap().to_rfc3339();
        let e = |w: BudgetWindow| w.end(NOW).unwrap().to_rfc3339();
        assert_eq!(s(BudgetWindow::Hour), "2026-12-12T09:00:00Z");
        assert_eq!(e(BudgetWindow::Hour), "2026-12-12T10:00:00Z");
        assert_eq!(s(BudgetWindow::Day), "2026-12-12T00:00:00Z");
        assert_eq!(e(BudgetWindow::Day), "2026-12-13T00:00:00Z");
        // 2026-12-12 is a Saturday; the week started on Monday the 7th.
        assert_eq!(s(BudgetWindow::Week), "2026-12-07T00:00:00Z");
        assert_eq!(e(BudgetWindow::Week), "2026-12-14T00:00:00Z");
        assert_eq!(s(BudgetWindow::Month), "2026-12-01T00:00:00Z");
        assert_eq!(e(BudgetWindow::Month), "2027-01-01T00:00:00Z");
        assert_eq!(BudgetWindow::Deployment.start(NOW), None);
        assert_eq!(BudgetWindow::Deployment.end(NOW), None);
        assert_eq!(
            window_start(BudgetWindow::Day, NOW),
            BudgetWindow::Day.start(NOW)
        );
    }

    #[test]
    fn window_math_handles_boundaries_leap_years_and_the_epoch() {
        // A window start is its own start.
        for w in BudgetWindow::CALENDAR {
            let start = w.start(NOW).unwrap();
            assert_eq!(w.start(start), Some(start));
            let end = w.end(NOW).unwrap();
            assert_eq!(w.start(Timestamp(end.0 - 1)), Some(start));
            assert_eq!(w.start(end), Some(end));
        }
        // Leap day 2028-02-29T12:00:00Z.
        let leap = Timestamp(1_835_438_400);
        assert_eq!(leap.to_rfc3339(), "2028-02-29T12:00:00Z");
        assert_eq!(
            BudgetWindow::Month.start(leap).unwrap().to_rfc3339(),
            "2028-02-01T00:00:00Z"
        );
        assert_eq!(
            BudgetWindow::Month.end(leap).unwrap().to_rfc3339(),
            "2028-03-01T00:00:00Z"
        );
        // 1970-01-01 was a Thursday: its week started on Monday 1969-12-29.
        assert_eq!(
            BudgetWindow::Week.start(Timestamp(0)).unwrap().to_rfc3339(),
            "1969-12-29T00:00:00Z"
        );
        // A Monday is the first day of its week.
        let monday = Timestamp(1_796_601_600);
        assert_eq!(monday.to_rfc3339(), "2026-12-07T00:00:00Z");
        assert_eq!(BudgetWindow::Week.start(monday), Some(monday));
        assert_eq!(
            BudgetWindow::Week
                .start(Timestamp(monday.0 - 1))
                .unwrap()
                .to_rfc3339(),
            "2026-11-30T00:00:00Z"
        );
    }

    #[test]
    fn windows_and_actions_parse() {
        for w in BudgetWindow::CALENDAR
            .into_iter()
            .chain([BudgetWindow::Deployment])
        {
            assert_eq!(BudgetWindow::parse(w.as_str()).unwrap(), w);
        }
        assert!(BudgetWindow::parse("year").is_err());
        for a in BudgetAction::ALL {
            assert_eq!(BudgetAction::parse(a.as_str()).unwrap(), a);
        }
        assert!(BudgetAction::parse("delete_everything").is_err());
    }

    fn contract_policy() -> serde_json::Value {
        // The example of design section 7, as TOML reads it: the keys after
        // `[[limits]]` belong to the limit, `reserve_hours` to `[actions]`.
        json!({
            "name": "project-default",
            "scope": "project",
            "limits": [{
                "window": "day", "amount": "5.00", "currency": "EUR",
                "max_instances": 2, "max_gpus": 1, "allowed_hardware": []
            }],
            "max_hourly_price": {"amount": "1.50", "currency": "EUR"},
            "thresholds": {"warn": 0.7, "throttle": 0.9, "hard_stop": 1.0},
            "actions": {
                "throttle": ["notify", "reject_new", "cheaper_hardware", "reduce_concurrency", "suspend_idle"],
                "hard_stop": ["notify", "reject_new", "suspend_idle", "stop_running"],
                "reserve_hours": 1
            }
        })
    }

    #[test]
    fn the_contract_policy_parses_and_validates() {
        let p: BudgetPolicy = serde_json::from_value(contract_policy()).unwrap();
        p.validate().unwrap();
        assert_eq!(p.schema, "scaleway-client/v1");
        assert_eq!(p.scope, BudgetScope::Project);
        assert_eq!(p.limits[0].money(), eur(500));
        assert_eq!(p.max_instances(), Some(2));
        assert_eq!(p.max_gpus(), Some(1));
        assert_eq!(p.reserve_hours(), Decimal::ONE);
        assert_eq!(p.thresholds.warn, Decimal::new(7, 1));
        assert_eq!(p.max_hourly_price, Some(eur(150)));
        assert!(!p.has_hardware_list());
        assert!(p.allows_hardware(&ct("H100-1-80G")));
        // The stored form reads back unchanged.
        let stored = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<BudgetPolicy>(&stored).unwrap(), p);
    }

    #[test]
    fn policy_level_keys_combine_with_limit_level_keys() {
        let mut v = contract_policy();
        v["max_instances"] = json!(1);
        v["max_gpus"] = json!(4);
        v["reserve_hours"] = json!("2.5");
        v["allowed_hardware"] = json!(["L4-1-24G", "PLAY2-PICO"]);
        v["limits"][0]["allowed_hardware"] = json!(["L4-1-24G"]);
        let p: BudgetPolicy = serde_json::from_value(v).unwrap();
        p.validate().unwrap();
        assert_eq!(p.max_instances(), Some(1));
        assert_eq!(p.max_gpus(), Some(1));
        assert_eq!(p.reserve_hours(), Decimal::new(25, 1));
        assert!(p.allows_hardware(&ct("L4-1-24G")));
        assert!(!p.allows_hardware(&ct("PLAY2-PICO")));
    }

    #[test]
    fn policy_validation_reports_precise_errors() {
        let check = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut v = contract_policy();
            edit(&mut v);
            serde_json::from_value::<BudgetPolicy>(v)
                .unwrap()
                .validate()
                .unwrap_err()
                .to_string()
        };
        let e = check(&|v| v["thresholds"]["warn"] = json!(0.95));
        assert!(e.contains("thresholds"), "{e}");
        let e = check(&|v| v["thresholds"]["warn"] = json!(0));
        assert!(e.contains("thresholds"), "{e}");
        let e = check(&|v| v["actions"]["throttle"] = json!(["release_runtime"]));
        assert!(e.contains("only under hard_stop"), "{e}");
        let e = check(&|v| v["actions"]["hard_stop"] = json!(["notify", "notify"]));
        assert!(e.contains("listed twice"), "{e}");
        let e = check(&|v| v["actions"]["reserve_hours"] = json!(0));
        assert!(e.contains("reserve_hours"), "{e}");
        let e = check(&|v| v["limits"][0]["max_instances"] = json!(0));
        assert!(e.contains("max_instances"), "{e}");
        let e = check(&|v| v["limits"][0]["amount"] = json!("-1"));
        assert!(e.contains("must not be negative"), "{e}");
        let e = check(&|v| {
            let l = v["limits"][0].clone();
            v["limits"].as_array_mut().unwrap().push(l);
        });
        assert!(e.contains("two limits"), "{e}");
        let e = check(&|v| v["name"] = json!("Bad Name"));
        assert!(e.contains("invalid name"), "{e}");
        // release_runtime is accepted under hard_stop.
        let mut v = contract_policy();
        v["actions"]["hard_stop"] = json!(["notify", "release_runtime"]);
        serde_json::from_value::<BudgetPolicy>(v)
            .unwrap()
            .validate()
            .unwrap();
        // Unknown keys and unknown actions do not parse.
        let mut v = contract_policy();
        v["actions"]["throttle"] = json!(["panic"]);
        assert!(serde_json::from_value::<BudgetPolicy>(v).is_err());
        let mut v = contract_policy();
        v["limit"] = json!(1);
        assert!(serde_json::from_value::<BudgetPolicy>(v).is_err());
        let mut v = contract_policy();
        v["scope"] = json!("planet");
        assert!(serde_json::from_value::<BudgetPolicy>(v).is_err());
    }

    #[test]
    fn evaluate_allows_below_every_threshold() {
        // 1.00 spent + 1.00 requested of 10.00.
        let d = evaluate(
            &policy(1000),
            &usage(100, None, 0),
            &none(),
            &request(Some(100), 1),
        );
        assert_eq!(d, SpendDecision::Allowed);
        assert_eq!(d.label(), "allowed");
    }

    #[test]
    fn evaluate_allows_a_policy_without_limits_even_with_an_unknown_price() {
        let p = BudgetPolicy::new("open", BudgetScope::Account);
        let d = evaluate(&p, &PolicyUsage::new(), &none(), &request(None, 1));
        assert_eq!(d, SpendDecision::Allowed);
    }

    #[test]
    fn evaluate_warns_at_the_warn_threshold() {
        // 6.00 + 1.00 = 7.00 of 10.00: exactly 70 %.
        let d = evaluate(
            &policy(1000),
            &usage(600, None, 0),
            &none(),
            &request(Some(100), 1),
        );
        let SpendDecision::Warned { messages } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(messages[0].contains("70"), "{messages:?}");
        assert!(messages[0].contains("project-default"), "{messages:?}");
        assert_eq!(d.label(), "warned");
    }

    #[test]
    fn evaluate_throttles_at_the_throttle_threshold() {
        // 8.00 + 1.00 = 9.00 of 10.00: 90 %.
        let mut p = policy(1000);
        p.actions.throttle = vec![BudgetAction::Notify, BudgetAction::CheaperHardware];
        let mut u = usage(800, None, 0);
        u.get_mut(&BudgetWindow::Day)
            .unwrap()
            .incomplete
            .push("storage is not included".into());
        let d = evaluate(&p, &u, &none(), &request(Some(100), 1));
        let SpendDecision::Throttled { actions, messages } = &d else {
            panic!("unexpected {d:?}")
        };
        assert_eq!(
            actions,
            &[BudgetAction::Notify, BudgetAction::CheaperHardware]
        );
        assert!(messages.iter().any(|m| m.contains("90")), "{messages:?}");
        assert!(
            messages
                .iter()
                .any(|m| m.contains("storage is not included")),
            "{messages:?}"
        );
        assert_eq!(d.label(), "throttled");
    }

    #[test]
    fn evaluate_rejects_at_throttle_when_the_policy_rejects_new_spend() {
        let mut p = policy(1000);
        p.actions.throttle = vec![BudgetAction::Notify, BudgetAction::RejectNew];
        let d = evaluate(&p, &usage(800, None, 0), &none(), &request(Some(100), 1));
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(reason.contains("rejects new spend"), "{reason}");
    }

    #[test]
    fn evaluate_rejects_past_the_hard_stop_and_allows_reaching_it_exactly() {
        // 9.50 + 1.00 > 10.00.
        let d = evaluate(
            &policy(1000),
            &usage(950, None, 0),
            &none(),
            &request(Some(100), 1),
        );
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(reason.contains("would exceed the day limit"), "{reason}");
        assert_eq!(d.label(), "rejected");
        // 9.00 + 1.00 == 10.00 is not past the limit: it is throttled.
        let d = evaluate(
            &policy(1000),
            &usage(900, None, 0),
            &none(),
            &request(Some(100), 1),
        );
        assert!(matches!(d, SpendDecision::Throttled { .. }), "{d:?}");
    }

    #[test]
    fn evaluate_uses_the_larger_of_reported_and_estimated() {
        // Estimated 1.00 but the provider already reports 9.50.
        let d = evaluate(
            &policy(1000),
            &usage(100, Some(950), 0),
            &none(),
            &request(Some(100), 1),
        );
        assert!(d.is_rejected(), "{d:?}");
        // Reported lags behind the estimate: the estimate wins.
        let d = evaluate(
            &policy(1000),
            &usage(950, Some(100), 0),
            &none(),
            &request(Some(100), 1),
        );
        assert!(d.is_rejected(), "{d:?}");
        // They are never added: 4.00 and 4.00 leave room for 1.00.
        let d = evaluate(
            &policy(1000),
            &usage(400, Some(400), 0),
            &none(),
            &request(Some(100), 1),
        );
        assert_eq!(d, SpendDecision::Allowed);
    }

    #[test]
    fn evaluate_counts_reservations() {
        let d = evaluate(
            &policy(1000),
            &usage(100, None, 850),
            &none(),
            &request(Some(100), 1),
        );
        assert!(d.is_rejected(), "{d:?}");
    }

    #[test]
    fn evaluate_fails_closed_on_an_unknown_price() {
        // A monetary limit.
        let d = evaluate(
            &policy(1000),
            &usage(0, None, 0),
            &none(),
            &request(None, 1),
        );
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(
            reason.contains("price of the request is unknown"),
            "{reason}"
        );
        // A price ceiling and no monetary limit.
        let mut p = BudgetPolicy::new("ceiling", BudgetScope::Account);
        p.max_hourly_price = Some(eur(150));
        let d = evaluate(&p, &PolicyUsage::new(), &none(), &request(None, 1));
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(
            reason.contains("hourly price of the request is unknown"),
            "{reason}"
        );
        // A request with no price information at all.
        let bare = SpendRequest::new("resource.create", "volume");
        assert!(evaluate(&policy(1000), &usage(0, None, 0), &none(), &bare).is_rejected());
    }

    #[test]
    fn evaluate_enforces_the_hourly_price_ceiling() {
        let mut p = policy(100_000);
        p.max_hourly_price = Some(eur(150));
        let d = evaluate(&p, &usage(0, None, 0), &none(), &request(Some(151), 1));
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(reason.contains("exceeds max_hourly_price"), "{reason}");
        assert_eq!(
            evaluate(&p, &usage(0, None, 0), &none(), &request(Some(150), 1)),
            SpendDecision::Allowed
        );
        // The ceiling does not concern a request without compute.
        let mut capture = SpendRequest::new("artifact.capture", "snap");
        capture.instances = 0;
        capture.one_off_cost = Some(eur(10));
        assert_eq!(
            evaluate(&p, &usage(0, None, 0), &none(), &capture),
            SpendDecision::Allowed
        );
    }

    #[test]
    fn evaluate_never_mixes_currencies() {
        // The rate is in USD, the limit in EUR.
        let mut r = request(None, 1);
        r.hourly_rate = Some(usd(100));
        let d = evaluate(&policy(1000), &usage(0, None, 0), &none(), &r);
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(
            reason.contains("currencies are never converted"),
            "{reason}"
        );
        // The ceiling is in EUR, the rate in USD.
        let mut p = BudgetPolicy::new("ceiling", BudgetScope::Account);
        p.max_hourly_price = Some(eur(150));
        assert!(evaluate(&p, &PolicyUsage::new(), &none(), &r).is_rejected());
        // The estimate is in USD.
        let mut u = usage(0, None, 0);
        u.get_mut(&BudgetWindow::Day).unwrap().estimated = Some(usd(1));
        assert!(evaluate(&policy(1000), &u, &none(), &request(Some(100), 1)).is_rejected());
        // The tax treatment differs.
        let mut u = usage(0, None, 0);
        u.get_mut(&BudgetWindow::Day).unwrap().estimated = Some(
            Money::new(
                Decimal::ONE,
                Currency::new("EUR").unwrap(),
                TaxTreatment::Included,
            )
            .unwrap(),
        );
        assert!(evaluate(&policy(1000), &u, &none(), &request(Some(100), 1)).is_rejected());
    }

    #[test]
    fn evaluate_fails_closed_on_unknown_or_blocked_usage() {
        // No figures for the window of the limit.
        let d = evaluate(
            &policy(1000),
            &PolicyUsage::new(),
            &none(),
            &request(Some(100), 1),
        );
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(reason.contains("cannot be evaluated"), "{reason}");
        // Spend that could not be counted.
        let mut u = usage(0, None, 0);
        u.get_mut(&BudgetWindow::Day)
            .unwrap()
            .blocking
            .push("deployment d1 runs at an unknown rate".into());
        let d = evaluate(&policy(1000), &u, &none(), &request(Some(100), 1));
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(reason.contains("unknown rate"), "{reason}");
        // No estimate at all.
        let mut u = usage(0, None, 0);
        u.get_mut(&BudgetWindow::Day).unwrap().estimated = None;
        assert!(evaluate(&policy(1000), &u, &none(), &request(Some(100), 1)).is_rejected());
    }

    #[test]
    fn evaluate_enforces_the_hardware_allow_list() {
        let mut p = policy(1000);
        p.allowed_hardware = vec![ct("PLAY2-PICO")];
        let d = evaluate(&p, &usage(0, None, 0), &none(), &request(Some(100), 1));
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(
            reason.contains("L4-1-24G is not in the allowed"),
            "{reason}"
        );
        p.allowed_hardware.push(ct("L4-1-24G"));
        assert_eq!(
            evaluate(&p, &usage(0, None, 0), &none(), &request(Some(100), 1)),
            SpendDecision::Allowed
        );
    }

    #[test]
    fn evaluate_enforces_max_instances_and_max_gpus() {
        let mut p = BudgetPolicy::new("conc", BudgetScope::Project);
        p.max_instances = Some(2);
        p.max_gpus = Some(2);
        let one = ConcurrencyFigures {
            instances: 1,
            gpus: 1,
        };
        assert_eq!(
            evaluate(&p, &PolicyUsage::new(), &one, &request(Some(100), 1)),
            SpendDecision::Allowed
        );
        let two = ConcurrencyFigures {
            instances: 2,
            gpus: 1,
        };
        let d = evaluate(&p, &PolicyUsage::new(), &two, &request(Some(100), 1));
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(reason.contains("max_instances is 2"), "{reason}");
        let gpus = ConcurrencyFigures {
            instances: 1,
            gpus: 2,
        };
        let d = evaluate(&p, &PolicyUsage::new(), &gpus, &request(Some(100), 1));
        let SpendDecision::Rejected { reason } = &d else {
            panic!("unexpected {d:?}")
        };
        assert!(reason.contains("max_gpus is 2"), "{reason}");
        // An operation that starts no instance is not counted.
        let mut capture = SpendRequest::new("artifact.capture", "snap");
        capture.instances = 0;
        capture.one_off_cost = Some(eur(1));
        assert_eq!(
            evaluate(&p, &PolicyUsage::new(), &two, &capture),
            SpendDecision::Allowed
        );
    }

    #[test]
    fn request_cost_is_clipped_to_the_window_and_adds_the_one_off_cost() {
        let mut r = request(Some(100), 48);
        assert_eq!(
            r.cost(BudgetWindow::Day.max_hours(), Decimal::ONE).unwrap(),
            Some(eur(2400))
        );
        assert_eq!(
            r.cost(BudgetWindow::Deployment.max_hours(), Decimal::ONE)
                .unwrap(),
            Some(eur(4800))
        );
        r.one_off_cost = Some(eur(50));
        assert_eq!(
            r.cost(BudgetWindow::Hour.max_hours(), Decimal::ONE)
                .unwrap(),
            Some(eur(150))
        );
        // Unknown duration: the policy's reserve hours are used.
        let r = request(Some(100), 0);
        assert_eq!(r.cost(None, Decimal::from(3u32)).unwrap(), Some(eur(300)));
        // Mixed currencies are an error, not a sum.
        let mut r = request(Some(100), 1);
        r.one_off_cost = Some(usd(1));
        assert!(r.cost(None, Decimal::ONE).is_err());
        assert!(evaluate(&policy(1000), &usage(0, None, 0), &none(), &r).is_rejected());
    }

    #[test]
    fn a_zero_limit_rejects_any_spend() {
        let d = evaluate(
            &policy(0),
            &usage(0, None, 0),
            &none(),
            &request(Some(100), 1),
        );
        assert!(d.is_rejected(), "{d:?}");
    }

    #[test]
    fn strictest_keeps_the_stricter_decision_and_merges_equals() {
        let warned = |m: &str| SpendDecision::Warned {
            messages: vec![m.into()],
        };
        let throttled = SpendDecision::Throttled {
            actions: vec![BudgetAction::Notify],
            messages: vec!["t".into()],
        };
        let rejected = |r: &str| SpendDecision::Rejected { reason: r.into() };
        assert_eq!(
            SpendDecision::Allowed.strictest(SpendDecision::Allowed),
            SpendDecision::Allowed
        );
        assert_eq!(SpendDecision::Allowed.strictest(warned("a")), warned("a"));
        assert_eq!(
            warned("a").strictest(warned("b")),
            SpendDecision::Warned {
                messages: vec!["a".into(), "b".into()]
            }
        );
        assert_eq!(
            warned("a").strictest(throttled.clone()),
            SpendDecision::Throttled {
                actions: vec![BudgetAction::Notify],
                messages: vec!["t".into(), "a".into()]
            }
        );
        assert_eq!(throttled.clone().strictest(rejected("no")), rejected("no"));
        assert_eq!(rejected("no").strictest(throttled.clone()), rejected("no"));
        assert_eq!(rejected("a").strictest(rejected("b")), rejected("a; b"));
        let other = SpendDecision::Throttled {
            actions: vec![BudgetAction::SuspendIdle, BudgetAction::Notify],
            messages: vec!["t".into()],
        };
        assert_eq!(
            throttled.strictest(other),
            SpendDecision::Throttled {
                actions: vec![BudgetAction::Notify, BudgetAction::SuspendIdle],
                messages: vec!["t".into()]
            }
        );
    }

    #[test]
    fn assess_reports_levels_and_actions_without_a_request() {
        let p: BudgetPolicy = serde_json::from_value(contract_policy()).unwrap();
        let a = assess(&p, &usage(100, None, 0), &none());
        assert_eq!(a.level, ThresholdLevel::Ok);
        assert!(a.actions.is_empty());
        assert!(!a.rejects_new);
        assert_eq!(a.limits[0].ratio, Some(Decimal::new(2, 1)));

        let a = assess(&p, &usage(350, None, 0), &none());
        assert_eq!(a.level, ThresholdLevel::Warn);
        assert_eq!(a.actions, [BudgetAction::Notify]);
        assert!(!a.rejects_new);

        let a = assess(&p, &usage(450, None, 0), &none());
        assert_eq!(a.level, ThresholdLevel::Throttle);
        assert_eq!(a.actions, p.actions.throttle);
        assert!(a.rejects_new);

        // Usage that sits on the limit is at hard stop.
        let a = assess(&p, &usage(500, None, 0), &none());
        assert_eq!(a.level, ThresholdLevel::HardStop);
        assert_eq!(a.actions, p.actions.hard_stop);
        assert!(a.rejects_new);
        assert!(a.messages[0].contains("100"), "{:?}", a.messages);
    }

    #[test]
    fn assess_fails_closed_on_unknown_usage_and_flags_concurrency() {
        let p: BudgetPolicy = serde_json::from_value(contract_policy()).unwrap();
        let a = assess(&p, &PolicyUsage::new(), &none());
        assert!(a.rejects_new);
        assert_eq!(a.level, ThresholdLevel::Warn);
        assert_eq!(a.limits[0].basis, None);
        assert!(a.messages[0].contains("unknown"), "{:?}", a.messages);

        let full = ConcurrencyFigures {
            instances: 2,
            gpus: 1,
        };
        let a = assess(&p, &usage(0, None, 0), &full);
        assert!(a.rejects_new);
        assert_eq!(a.level, ThresholdLevel::Ok);
        let over = ConcurrencyFigures {
            instances: 3,
            gpus: 2,
        };
        let a = assess(&p, &usage(0, None, 0), &over);
        assert_eq!(a.level, ThresholdLevel::Throttle);
        assert_eq!(a.messages.len(), 2);
    }

    #[test]
    fn reservations_expire_and_hold_the_evaluated_cost() {
        let r = Reservation {
            id: ReservationId::generate(),
            actor: "cli".into(),
            request: request(Some(100), 48),
            default_hours: Decimal::ONE,
            created_at: Timestamp(100),
            expires_at: Timestamp(200),
        };
        assert!(r.is_open(Timestamp(199)));
        assert!(!r.is_open(Timestamp(200)));
        assert_eq!(r.amount(BudgetWindow::Hour).unwrap(), Some(eur(100)));
        assert_eq!(r.amount(BudgetWindow::Day).unwrap(), Some(eur(2400)));
        assert_eq!(r.amount(BudgetWindow::Deployment).unwrap(), Some(eur(4800)));
        let mut unknown = r.clone();
        unknown.request.hourly_rate = None;
        assert_eq!(unknown.amount(BudgetWindow::Day).unwrap(), None);
    }
}
