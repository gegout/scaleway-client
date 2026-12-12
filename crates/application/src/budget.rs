//! Budget engine (design v2, section 7): policies, usage per scope and
//! window, the spend gate, reservations and notifications.
//!
//! Three figures stay apart (INV-8): `reported` comes from provider billing
//! only, `estimated` and `projected` are local calculations. The gate fails
//! closed and every decision is written to the audit table.

use crate::error::{AppError, AppResult, ErrorKind};
use crate::lifecycle::deploy::{lock_error, store_error};
use crate::ports::{
    AuditEntry, BillingError, ConsumptionReport, Lease, LeaseKey, LockError, Ports, Scope,
    StoreError,
};
use crate::records::DeploymentRecord;
use crate::redact::sanitize;
use rust_decimal::Decimal;
use scwc_domain::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const BUDGET_POLICY_KIND: &str = "budget.policy";
pub const BUDGET_RESERVATION_KIND: &str = "budget.reservation";
pub const NOTIFICATION_KIND: &str = "notification";
const SERVICE_INSTANCE_KIND: &str = "service.instance";
const BILLING_KIND: &str = "billing";
/// Audit action of every gate decision.
pub const AUDIT_DECISION: &str = "budget.decision";

const LOCK_TTL_SECS: u64 = 120;
const LOCK_ATTEMPTS: u32 = 600;
const LOCK_WAIT_MS: u64 = 50;
const RECENT_NOTIFICATIONS: usize = 10;

/// What a budget can and cannot promise. Shown with every status.
pub const BUDGET_CAVEATS: [&str; 4] = [
    "Provider billing is delayed: the reported figure lags behind real usage.",
    "Storage, public IPs and egress keep billing while compute is stopped.",
    "Enforcement works only while the supervisor runs.",
    "Scaleway has no hard spending cap: a budget is a control loop, not a guarantee.",
];

/// Hours a month is counted as when a monthly storage price is prorated
/// per hour (365 x 24 / 12). A convention of this estimate, not a provider
/// billing rule.
pub const HOURS_PER_MONTH: u32 = 730;
const BYTES_PER_GB: u64 = 1_000_000_000;

/// The note carried by a storage request when no storage rate is configured.
pub const STORAGE_NOT_ESTIMATED: &str =
    "snapshot/volume storage is not estimated: no storage rate configured";

/// Operator-configured storage and IP prices (`[policy.cost.storage]`).
/// Nothing here has a default: an absent rate means "not estimated".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageRates {
    /// Block volume, per GB and month.
    pub volume_gb_month: Option<Money>,
    /// Snapshot, per GB and month.
    pub snapshot_gb_month: Option<Money>,
    /// One public IP, per hour.
    pub ip_hour: Option<Money>,
}

impl StorageRates {
    pub fn is_empty(&self) -> bool {
        self.volume_gb_month.is_none() && self.snapshot_gb_month.is_none() && self.ip_hour.is_none()
    }

    /// ESTIMATE: the hourly price of `size_bytes` at a per-GB monthly rate.
    pub fn hourly(rate_gb_month: &Money, size_bytes: u64) -> Option<Money> {
        let gb = Decimal::from(size_bytes).checked_div(Decimal::from(BYTES_PER_GB))?;
        let amount = rate_gb_month
            .amount
            .checked_mul(gb)?
            .checked_div(Decimal::from(HOURS_PER_MONTH))?;
        Money::new(
            tidy(amount),
            rate_gb_month.currency.clone(),
            rate_gb_month.tax,
        )
        .ok()
    }
}

/// What a storage request stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    Volume,
    Snapshot,
}

/// Settings of the engine. Built in the composition root.
#[derive(Debug, Clone, Default)]
pub struct BudgetSettings {
    /// The profile scope in use. It defines what the `project` scope means
    /// and where provider billing is read. `None`: every local deployment
    /// counts as the project, and nothing is read from billing.
    pub scope: Option<Scope>,
    /// A cached billing read older than this is refreshed.
    pub stale_after_secs: u64,
    /// Operator-configured estimate for one volume, per hour.
    pub volume_hourly_rate: Option<Money>,
    /// Operator-configured estimate for one public IP, per hour.
    pub ip_hourly_rate: Option<Money>,
    /// `[policy.cost.storage]`. Used for storage requests (capture,
    /// restore) and, where sizes are known, for the usage estimate.
    pub storage: StorageRates,
}

#[derive(Serialize, Deserialize)]
struct CachedBilling {
    fetched_at: Timestamp,
    report: ConsumptionReport,
}

/// One limit of a policy with the usage of its window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitStatus {
    pub window: BudgetWindow,
    pub limit: Money,
    /// Reported, estimated and projected, kept apart.
    pub usage: UsageFigures,
    /// `max(reported, estimated) + reserved`.
    pub basis: Option<Money>,
    pub ratio: Option<Decimal>,
    /// The threshold that is reached.
    pub level: ThresholdLevel,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyStatus {
    pub policy: BudgetPolicy,
    pub limits: Vec<LimitStatus>,
    pub concurrency: ConcurrencyFigures,
    pub level: ThresholdLevel,
    /// Actions that apply at `level`.
    pub actions: Vec<BudgetAction>,
    pub rejects_new: bool,
    pub messages: Vec<String>,
    pub recent_notifications: Vec<Notification>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetStatus {
    pub generated_at: Timestamp,
    pub policies: Vec<PolicyStatus>,
    /// Limits of what can be promised (design section 7).
    pub caveats: Vec<String>,
    /// Whether enforcement is running. Filled by the facade
    /// (`App::budget_status`); `None` when the engine is asked directly.
    #[serde(default)]
    pub supervisor: Option<crate::supervisor::SupervisorStatus>,
}

/// One policy against current usage, for the supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEvaluation {
    /// One entry per window that has a limit.
    pub usage: Vec<UsageFigures>,
    pub concurrency: ConcurrencyFigures,
    pub assessment: PolicyAssessment,
}

#[derive(Clone)]
pub struct BudgetEngine {
    ports: Ports,
    settings: BudgetSettings,
}

/// Everything usage is computed from, read once.
struct Snapshot {
    deployments: Vec<DeploymentRecord>,
    instances: Vec<ServiceInstance>,
    reservations: Vec<Reservation>,
    /// Volumes and public IPs recorded per deployment. Filled only when a
    /// residual rate is configured.
    residuals: BTreeMap<DeploymentId, Residual>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Residual {
    volumes: u32,
    ips: u32,
    /// Total size of the recorded volumes. `None`: at least one is unknown.
    volume_bytes: Option<u64>,
}

type Target = (Currency, TaxTreatment);

/// Keep amounts readable: at most 6 decimals, at least 2.
fn tidy(amount: Decimal) -> Decimal {
    let mut amount = amount.round_dp(6).normalize();
    if amount.scale() < 2 {
        amount.rescale(2);
    }
    amount
}

/// `rate x secs / 3600`. Multiplies first, so whole hours stay exact.
fn prorate(rate: &Money, secs: u64) -> Result<Money, String> {
    let amount = rate
        .amount
        .checked_mul(Decimal::from(secs))
        .and_then(|v| v.checked_div(Decimal::from(3600u32)))
        .ok_or_else(|| "amount overflow".to_owned())?;
    Money::new(tidy(amount), rate.currency.clone(), rate.tax).map_err(|e| e.to_string())
}

/// Adds `amount` to `sum` when it is in the target currency. The first
/// amount fixes the target when none was given.
fn accumulate(
    sum: &mut Option<Money>,
    target: &mut Option<Target>,
    amount: Money,
) -> Result<(), String> {
    let (currency, tax) = target.get_or_insert_with(|| (amount.currency.clone(), amount.tax));
    if amount.currency != *currency {
        return Err(format!(
            "an amount in {} cannot be added to a total in {}",
            amount.currency.as_str(),
            currency.as_str()
        ));
    }
    if amount.tax != *tax {
        return Err("amounts with different tax treatments cannot be added".to_owned());
    }
    *sum = Some(match sum.take() {
        Some(existing) => existing.checked_add(&amount).map_err(|e| e.to_string())?,
        None => amount,
    });
    Ok(())
}

fn push_once(list: &mut Vec<String>, note: String) {
    if !list.contains(&note) {
        list.push(note);
    }
}

impl BudgetEngine {
    pub fn new(ports: Ports, settings: BudgetSettings) -> Self {
        Self { ports, settings }
    }

    // --- storage ----------------------------------------------------------------

    async fn documents<T: DeserializeOwned>(&self, kind: &str) -> AppResult<Vec<(String, T)>> {
        self.ports
            .catalog
            .list_documents(kind)
            .await
            .map_err(store_error)?
            .into_iter()
            .map(|(key, json)| {
                serde_json::from_str::<T>(&json)
                    .map(|value| (key.clone(), value))
                    .map_err(|e| {
                        store_error(StoreError::Failure(format!(
                            "corrupt {kind} record {key}: {e}"
                        )))
                    })
            })
            .collect()
    }

    async fn audit(
        &self,
        actor: &str,
        action: &str,
        subject: &str,
        decision: &str,
        detail: &serde_json::Value,
    ) -> AppResult<()> {
        let entry = AuditEntry::new(self.ports.clock.now(), actor, action, subject, decision)
            .with_detail(detail);
        self.ports
            .catalog
            .append_audit(&entry)
            .await
            .map_err(store_error)
    }

    pub fn settings(&self) -> &BudgetSettings {
        &self.settings
    }

    fn ip_rate(&self) -> Option<&Money> {
        self.settings
            .ip_hourly_rate
            .as_ref()
            .or(self.settings.storage.ip_hour.as_ref())
    }

    /// Price a request that only stores data (capture, volume restore).
    ///
    /// With a configured rate and a known size the request carries the
    /// storage's hourly ESTIMATE (monthly rate / 730), so limits are
    /// evaluated over `reserve_hours` like any other spend. Otherwise it
    /// carries [`STORAGE_NOT_ESTIMATED`]: it is evaluated at zero and the
    /// decision is a warning, not a rejection.
    pub fn price_storage(
        &self,
        mut request: SpendRequest,
        kind: StorageKind,
        size_bytes: Option<u64>,
    ) -> SpendRequest {
        request.instances = 0;
        let rate = match kind {
            StorageKind::Volume => self.settings.storage.volume_gb_month.as_ref(),
            StorageKind::Snapshot => self.settings.storage.snapshot_gb_month.as_ref(),
        };
        match (rate, size_bytes) {
            (Some(rate), Some(size)) => match StorageRates::hourly(rate, size) {
                Some(hourly) => {
                    request.hourly_rate = Some(hourly);
                    request
                }
                None => request.with_incomplete(STORAGE_NOT_ESTIMATED),
            },
            (Some(_), None) => request
                .with_incomplete("snapshot/volume storage is not estimated: the size is not known"),
            (None, _) => request.with_incomplete(STORAGE_NOT_ESTIMATED),
        }
    }

    /// Total size of the volumes recorded for a deployment, read from
    /// inventory. `None`: no storage rate is configured (nothing is read),
    /// or a size is not known.
    pub async fn deployment_volume_bytes(&self, deployment: &DeploymentId) -> Option<u64> {
        if self.settings.storage.snapshot_gb_month.is_none()
            && self.settings.storage.volume_gb_month.is_none()
        {
            return None;
        }
        let mut scope = self.settings.scope.clone()?;
        let record = self
            .ports
            .catalog
            .get_deployment(deployment)
            .await
            .ok()
            .flatten()?;
        scope.zone = record.zone.clone();
        let mut total = 0u64;
        let mut found = false;
        for attempt in self.ports.catalog.list_attempts(deployment).await.ok()? {
            for r in self.ports.catalog.list_resources(&attempt.id).await.ok()? {
                if r.resource.kind != ResourceKind::Volume
                    || r.status != crate::records::ResourceStatus::Present
                {
                    continue;
                }
                let id = VolumeId::new(r.resource.id.clone()).ok()?;
                let seen = self.ports.inventory.get_volume(&scope, &id).await.ok()??;
                total = total.saturating_add(seen.size_bytes?);
                found = true;
            }
        }
        found.then_some(total)
    }

    /// Drop expired reservations (`apply`), or count the ones that would
    /// be dropped. Returns how many.
    pub async fn expire_reservations(&self, now: Timestamp, apply: bool) -> AppResult<u32> {
        let mut removed = 0;
        for (key, r) in self
            .documents::<Reservation>(BUDGET_RESERVATION_KIND)
            .await?
        {
            if r.is_open(now) {
                continue;
            }
            if !apply
                || self
                    .ports
                    .catalog
                    .delete_document(BUDGET_RESERVATION_KIND, &key)
                    .await
                    .map_err(store_error)?
            {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Whether an instance counts against a scope.
    pub fn covers_instance(&self, scope: &BudgetScope, instance: &ServiceInstance) -> bool {
        self.instance_in_scope(scope, instance)
    }

    /// Whether a deployment counts against a scope. `instance` is the
    /// service instance that owns it, if any.
    pub fn covers_deployment(
        &self,
        scope: &BudgetScope,
        deployment: &DeploymentRecord,
        instance: Option<&ServiceInstance>,
    ) -> bool {
        self.deployment_in_scope(scope, deployment, instance)
    }

    // --- policies ---------------------------------------------------------------

    /// Store a policy. There is one policy per scope: this replaces it.
    pub async fn set(&self, policy: &BudgetPolicy, actor: &str) -> AppResult<()> {
        policy
            .validate()
            .map_err(|e| AppError::usage(e.to_string()))?;
        if let Some(other) = self
            .list()
            .await?
            .into_iter()
            .find(|p| p.name == policy.name && p.scope != policy.scope)
        {
            return Err(AppError::usage(format!(
                "budget name {} is already used by the policy for scope {}",
                policy.name, other.scope
            )));
        }
        let json = serde_json::to_string(policy).map_err(|e| AppError::failure(e.to_string()))?;
        self.ports
            .catalog
            .put_document(
                BUDGET_POLICY_KIND,
                &policy.scope.to_string(),
                &json,
                self.ports.clock.now(),
            )
            .await
            .map_err(store_error)?;
        self.audit(
            actor,
            "budget.configure",
            &policy.scope.to_string(),
            "done",
            &serde_json::json!({ "name": policy.name, "limits": policy.limits.len() }),
        )
        .await
    }

    pub async fn list(&self) -> AppResult<Vec<BudgetPolicy>> {
        Ok(self
            .documents::<BudgetPolicy>(BUDGET_POLICY_KIND)
            .await?
            .into_iter()
            .map(|(_, policy)| policy)
            .collect())
    }

    pub async fn get(&self, scope: &BudgetScope) -> AppResult<Option<BudgetPolicy>> {
        Ok(self.list().await?.into_iter().find(|p| &p.scope == scope))
    }

    /// Remove the policy of a scope. Returns false when there was none.
    pub async fn remove(&self, scope: &BudgetScope, actor: &str) -> AppResult<bool> {
        let removed = self
            .ports
            .catalog
            .delete_document(BUDGET_POLICY_KIND, &scope.to_string())
            .await
            .map_err(store_error)?;
        if removed {
            self.audit(
                actor,
                "budget.remove",
                &scope.to_string(),
                "done",
                &serde_json::json!({}),
            )
            .await?;
        }
        Ok(removed)
    }

    // --- usage --------------------------------------------------------------------

    async fn snapshot(&self) -> AppResult<Snapshot> {
        let deployments = self
            .ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?;
        let instances = self
            .documents::<ServiceInstance>(SERVICE_INSTANCE_KIND)
            .await?
            .into_iter()
            .map(|(_, i)| i)
            .collect();
        let reservations = self
            .documents::<Reservation>(BUDGET_RESERVATION_KIND)
            .await?
            .into_iter()
            .map(|(_, r)| r)
            .collect();
        let mut residuals = BTreeMap::new();
        let by_size = self.settings.volume_hourly_rate.is_none()
            && self.settings.storage.volume_gb_month.is_some();
        // Volume sizes, read once, only when a per-GB rate needs them. A
        // failed read leaves the sizes unknown; it never fails the gate.
        let mut sizes: BTreeMap<String, u64> = BTreeMap::new();
        if by_size && let Some(scope) = &self.settings.scope {
            let mut zones: Vec<Zone> = vec![scope.zone.clone()];
            for d in &deployments {
                let open = d.closed_at.is_none() && d.state != DeploymentState::Closed;
                if open && d.project == scope.project && !zones.contains(&d.zone) {
                    zones.push(d.zone.clone());
                }
            }
            for zone in zones {
                let mut zoned = scope.clone();
                zoned.zone = zone;
                if let Ok(volumes) = self.ports.inventory.list_volumes(&zoned).await {
                    for v in volumes {
                        if let Some(size) = v.size_bytes {
                            sizes.insert(v.id.to_string(), size);
                        }
                    }
                }
            }
        }
        if self.settings.volume_hourly_rate.is_some()
            || self.ip_rate().is_some()
            || self.settings.storage.volume_gb_month.is_some()
        {
            for d in &deployments {
                let (mut volumes, mut ips) = (0u32, 0u32);
                let mut volume_bytes = Some(0u64);
                for attempt in self
                    .ports
                    .catalog
                    .list_attempts(&d.id)
                    .await
                    .map_err(store_error)?
                {
                    for r in self
                        .ports
                        .catalog
                        .list_resources(&attempt.id)
                        .await
                        .map_err(store_error)?
                    {
                        match r.resource.kind {
                            ResourceKind::Volume => {
                                volumes += 1;
                                volume_bytes = volume_bytes.and_then(|sum| {
                                    sizes
                                        .get(r.resource.id.as_str())
                                        .map(|size| sum.saturating_add(*size))
                                });
                            }
                            ResourceKind::PublicIp => ips += 1,
                            ResourceKind::Server | ResourceKind::Snapshot => {}
                        }
                    }
                }
                residuals.insert(
                    d.id,
                    Residual {
                        volumes,
                        ips,
                        volume_bytes,
                    },
                );
            }
        }
        Ok(Snapshot {
            deployments,
            instances,
            reservations,
            residuals,
        })
    }

    fn deployment_in_scope(
        &self,
        scope: &BudgetScope,
        d: &DeploymentRecord,
        instance: Option<&ServiceInstance>,
    ) -> bool {
        match scope {
            BudgetScope::Account => true,
            BudgetScope::Project => self
                .settings
                .scope
                .as_ref()
                .is_none_or(|s| s.project == d.project),
            BudgetScope::Agent(name) => {
                instance.is_some_and(|i| i.agent.as_deref() == Some(name.as_str()))
            }
            BudgetScope::Service(name) => {
                instance.is_some_and(|i| &i.service_name == name)
                    || d.environment.as_str() == format!("svc-{name}")
            }
            BudgetScope::Deployment(id) => &d.id == id,
        }
    }

    fn instance_in_scope(&self, scope: &BudgetScope, i: &ServiceInstance) -> bool {
        match scope {
            BudgetScope::Account => true,
            BudgetScope::Project => self
                .settings
                .scope
                .as_ref()
                .is_none_or(|s| s.project == i.project),
            BudgetScope::Agent(name) => i.agent.as_deref() == Some(name.as_str()),
            BudgetScope::Service(name) => &i.service_name == name,
            BudgetScope::Deployment(id) => i.owns_deployment(id),
        }
    }

    /// Estimated, projected and reserved figures. `reported` is added by
    /// [`BudgetEngine::usage_with`].
    fn local_usage(
        &self,
        snap: &Snapshot,
        scope: &BudgetScope,
        window: BudgetWindow,
        now: Timestamp,
        mut target: Option<Target>,
    ) -> (UsageFigures, Option<Target>) {
        let mut figures = UsageFigures::empty(scope.clone(), window, now);
        let window_start = figures.window_start.unwrap_or(Timestamp(i64::MIN));
        let mut estimated: Option<Money> = None;
        let mut burn: Option<Money> = None;
        let mut residual_missing = false;

        for d in &snap.deployments {
            let instance = snap.instances.iter().find(|i| i.owns_deployment(&d.id));
            if !self.deployment_in_scope(scope, d, instance) {
                continue;
            }
            let from = d.created_at.max(window_start);
            let to = d.closed_at.unwrap_or(now).min(now);
            let span_secs = to.since(from);
            let open = d.closed_at.is_none() && d.state != DeploymentState::Closed;

            // Compute: rate x running time. Suspended time is excluded for
            // a deployment that belongs to a service instance.
            if d.selected_hardware.is_some() {
                let tracked = instance.filter(|i| !i.compute.is_empty());
                let compute_secs = match tracked {
                    Some(i) => i.compute_secs_between(from, to),
                    None => span_secs,
                };
                let running = open
                    && match (tracked, instance) {
                        (Some(i), _) => i.compute_running(),
                        (None, Some(i)) => i.state.uses_compute(),
                        (None, None) => true,
                    };
                let rate = d
                    .hourly_rate
                    .clone()
                    .or_else(|| instance.and_then(|i| i.hourly_rate.clone()));
                match rate {
                    Some(rate) => {
                        let accrued = prorate(&rate, compute_secs)
                            .and_then(|m| accumulate(&mut estimated, &mut target, m));
                        if let Err(why) = accrued {
                            push_once(
                                &mut figures.blocking,
                                format!("deployment {} is not counted: {why}", d.id),
                            );
                        } else if running && let Err(why) = accumulate(&mut burn, &mut target, rate)
                        {
                            push_once(
                                &mut figures.incomplete,
                                format!("burn rate of deployment {} is not counted: {why}", d.id),
                            );
                        }
                    }
                    None if compute_secs > 0 || running => {
                        let note = format!(
                            "deployment {} ran at an unknown hourly rate and is not counted",
                            d.id
                        );
                        // Spend that is still growing and cannot be counted
                        // blocks a monetary limit. Past unknown spend is
                        // reported as incomplete.
                        if open {
                            push_once(&mut figures.blocking, note);
                        } else {
                            push_once(&mut figures.incomplete, note);
                        }
                    }
                    None => {}
                }
            }

            // Residual: volumes and IPs bill for the whole life of the
            // deployment, suspended or not.
            if span_secs > 0 || open {
                let residual = snap.residuals.get(&d.id).copied().unwrap_or_default();
                // Volumes: a flat per-volume rate, or else the per-GB rate
                // when every size is known.
                let volume_hourly: Option<Result<Money, MoneyError>> = match (
                    &self.settings.volume_hourly_rate,
                    &self.settings.storage.volume_gb_month,
                ) {
                    (Some(rate), _) => Some(rate.checked_mul(Decimal::from(residual.volumes))),
                    (None, Some(rate)) => residual
                        .volume_bytes
                        .and_then(|bytes| StorageRates::hourly(rate, bytes))
                        .map(Ok),
                    (None, None) => None,
                };
                let ip_hourly: Option<Result<Money, MoneyError>> = self
                    .ip_rate()
                    .map(|rate| rate.checked_mul(Decimal::from(residual.ips)));
                let volume_rated = self.settings.volume_hourly_rate.is_some()
                    || self.settings.storage.volume_gb_month.is_some();
                for (count, rated, hourly) in [
                    (residual.volumes, volume_rated, volume_hourly),
                    (residual.ips, self.ip_rate().is_some(), ip_hourly),
                ] {
                    if !rated {
                        residual_missing = true;
                        continue;
                    }
                    if count == 0 {
                        continue;
                    }
                    let Some(hourly) = hourly else {
                        push_once(
                            &mut figures.incomplete,
                            format!(
                                "volume storage of deployment {} is not counted: its size is not known",
                                d.id
                            ),
                        );
                        continue;
                    };
                    let added = hourly
                        .clone()
                        .map_err(|e| e.to_string())
                        .and_then(|h| prorate(&h, span_secs))
                        .and_then(|m| accumulate(&mut estimated, &mut target, m));
                    if let Err(why) = added {
                        push_once(
                            &mut figures.incomplete,
                            format!("storage and IP estimate is not counted: {why}"),
                        );
                    } else if open && let Ok(h) = hourly {
                        let _ = accumulate(&mut burn, &mut target, h);
                    }
                }
            }
        }
        if residual_missing {
            figures.incomplete.push(
                "storage and public IP costs are not included: no rate is configured for them"
                    .to_owned(),
            );
        }
        figures
            .incomplete
            .push("egress and snapshot storage are not estimated".to_owned());

        // Open reservations.
        let mut reserved: Option<Money> = None;
        for r in &snap.reservations {
            if !r.is_open(now) || !scope.applies_to(&r.request.scopes) {
                continue;
            }
            let held = match r.amount(window) {
                Ok(Some(amount)) => accumulate(&mut reserved, &mut target, amount),
                // Storage without a configured rate holds no amount.
                Ok(None) if r.holds_nothing() => Ok(()),
                Ok(None) => Err("its price is unknown".to_owned()),
                Err(why) => Err(why),
            };
            if let Err(why) = held {
                push_once(
                    &mut figures.blocking,
                    format!("reservation {} is not counted: {why}", r.id),
                );
            }
        }

        if let Some((currency, tax)) = &target {
            let zero = || Money::zero(currency.clone(), *tax);
            let estimated = estimated.unwrap_or_else(zero);
            let burn = burn.unwrap_or_else(zero);
            figures.projected = figures.window_end.and_then(|end| {
                prorate(&burn, end.since(now))
                    .ok()
                    .and_then(|more| estimated.checked_add(&more).ok())
            });
            if figures.window_end.is_none() {
                figures
                    .incomplete
                    .push("no projection: a deployment window has no end".to_owned());
            }
            figures.estimated = Some(estimated);
            figures.burn_rate_hourly = Some(burn);
            figures.reserved = Some(reserved.unwrap_or_else(zero));
        } else {
            figures
                .incomplete
                .push("nothing with a known price ran in this window".to_owned());
        }
        (figures, target)
    }

    /// Provider billing for the current month, for the project or account
    /// scope. Everything else has no reported figure.
    async fn reported(
        &self,
        scope: &BudgetScope,
        window: BudgetWindow,
        now: Timestamp,
        target: Option<&Target>,
    ) -> (Option<Money>, Vec<String>) {
        if !matches!(scope, BudgetScope::Project | BudgetScope::Account)
            || window != BudgetWindow::Month
        {
            return (
                None,
                vec![
                    "no provider-reported figure: billing is reported per month, for the project or the organization only"
                        .to_owned(),
                ],
            );
        }
        let Some(profile_scope) = &self.settings.scope else {
            return (
                None,
                vec!["no provider-reported figure: no profile scope is configured".to_owned()],
            );
        };
        let period = now.billing_period();
        let key = format!("{}/{}", profile_scope.project, period);
        let cached: Option<CachedBilling> = self
            .ports
            .catalog
            .get_document(BILLING_KIND, &key)
            .await
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok());
        let mut notes = vec![
            "provider billing is delayed: the reported figure lags behind real usage".to_owned(),
        ];
        let fresh = cached
            .as_ref()
            .is_some_and(|c| now.since(c.fetched_at) <= self.settings.stale_after_secs);
        let billing = if fresh {
            cached
        } else {
            match self.ports.billing.consumption(profile_scope, &period).await {
                Ok(report) => {
                    let fresh = CachedBilling {
                        fetched_at: now,
                        report,
                    };
                    if let Ok(json) = serde_json::to_string(&fresh) {
                        let _ = self
                            .ports
                            .catalog
                            .put_document(BILLING_KIND, &key, &json, now)
                            .await;
                    }
                    Some(fresh)
                }
                Err(BillingError::Failed(reason)) => match cached {
                    Some(c) => {
                        notes.push(format!(
                            "billing refresh failed ({}); the reported figure is the last successful read, from {}",
                            sanitize(&reason),
                            c.fetched_at
                        ));
                        Some(c)
                    }
                    None => {
                        notes.push(format!(
                            "no provider-reported figure: billing read failed: {}",
                            sanitize(&reason)
                        ));
                        None
                    }
                },
                Err(e) => {
                    notes.push(format!(
                        "no provider-reported figure: {}",
                        sanitize(&e.to_string())
                    ));
                    None
                }
            }
        };
        let Some(billing) = billing else {
            return (None, notes);
        };
        let project = profile_scope.project.as_str();
        let mut target = target.cloned();
        let mut sum: Option<Money> = None;
        for line in &billing.report.lines {
            let counted = match scope {
                BudgetScope::Project => line.project.as_deref() == Some(project),
                _ => true,
            };
            if !counted {
                continue;
            }
            if let Err(why) = accumulate(&mut sum, &mut target, line.money.clone()) {
                push_once(
                    &mut notes,
                    format!("a provider-reported line is left out: {why}"),
                );
            }
        }
        if sum.is_none()
            && let Some((currency, tax)) = &target
        {
            sum = Some(Money::zero(currency.clone(), *tax));
        }
        (sum, notes)
    }

    async fn usage_with(
        &self,
        snap: &Snapshot,
        scope: &BudgetScope,
        window: BudgetWindow,
        now: Timestamp,
        target: Option<Target>,
    ) -> UsageFigures {
        let (mut figures, target) = self.local_usage(snap, scope, window, now, target);
        let (reported, notes) = self.reported(scope, window, now, target.as_ref()).await;
        figures.reported = reported;
        figures.incomplete.extend(notes);
        figures
    }

    /// Usage of one scope over the window that contains `now`.
    ///
    /// Amounts are in the currency of the scope's policy limit for that
    /// window, or else in the currency of the first rate found. Amounts in
    /// another currency are never converted: they are listed in `blocking`.
    pub async fn usage(
        &self,
        scope: &BudgetScope,
        window: BudgetWindow,
        now: Timestamp,
    ) -> AppResult<UsageFigures> {
        let target = self.get(scope).await?.and_then(|p| {
            p.limits
                .iter()
                .find(|l| l.window == window)
                .or(p.limits.first())
                .map(|l| (l.currency.clone(), l.tax))
        });
        let snap = self.snapshot().await?;
        Ok(self.usage_with(&snap, scope, window, now, target).await)
    }

    fn concurrency(
        &self,
        snap: &Snapshot,
        scope: &BudgetScope,
        now: Timestamp,
    ) -> ConcurrencyFigures {
        let mut figures = ConcurrencyFigures::default();
        for i in &snap.instances {
            if i.state.uses_compute() && self.instance_in_scope(scope, i) {
                figures.instances = figures.instances.saturating_add(1);
                figures.gpus = figures.gpus.saturating_add(i.gpu_count);
            }
        }
        // Deployments made without a service (plain environment deploys).
        for d in &snap.deployments {
            let open = d.closed_at.is_none() && d.state != DeploymentState::Closed;
            let owned = snap.instances.iter().any(|i| i.owns_deployment(&d.id));
            if open && !owned && self.deployment_in_scope(scope, d, None) {
                figures.instances = figures.instances.saturating_add(1);
            }
        }
        for r in &snap.reservations {
            if r.is_open(now) && scope.applies_to(&r.request.scopes) {
                figures.instances = figures.instances.saturating_add(r.request.instances);
                figures.gpus = figures.gpus.saturating_add(r.request.gpu_count);
            }
        }
        figures
    }

    async fn policy_usage(
        &self,
        snap: &Snapshot,
        policy: &BudgetPolicy,
        now: Timestamp,
    ) -> PolicyUsage {
        let mut usage = PolicyUsage::new();
        for limit in &policy.limits {
            let target = Some((limit.currency.clone(), limit.tax));
            let figures = self
                .usage_with(snap, &policy.scope, limit.window, now, target)
                .await;
            usage.insert(limit.window, figures);
        }
        usage
    }

    // --- the gate -------------------------------------------------------------------

    fn lease_key(&self) -> AppResult<LeaseKey> {
        let bad = |e: IdError| AppError::failure(e.to_string());
        let (profile, project) = match &self.settings.scope {
            Some(s) => (s.profile.clone(), s.project.clone()),
            None => (
                ProfileName::new("local").map_err(bad)?,
                ProjectId::new("local").map_err(bad)?,
            ),
        };
        Ok(LeaseKey {
            profile,
            project,
            environment: EnvironmentId::new("budget-gate").map_err(bad)?,
        })
    }

    /// The budget lease. Decisions and reservations are made under it, so
    /// two requests can never both take the last room under a limit.
    async fn lock(&self) -> AppResult<Box<dyn Lease>> {
        let key = self.lease_key()?;
        let mut last = None;
        for _ in 0..LOCK_ATTEMPTS {
            match self.ports.locks.acquire(&key, LOCK_TTL_SECS).await {
                Ok(lease) => return Ok(lease),
                Err(e @ LockError::Busy { .. }) => {
                    last = Some(e);
                    let wait = LOCK_WAIT_MS + self.ports.clock.jitter_ms(LOCK_WAIT_MS);
                    self.ports.clock.sleep_ms(wait).await;
                }
                Err(e) => return Err(lock_error(e)),
            }
        }
        Err(match last {
            Some(e) => lock_error(e),
            None => AppError::new(ErrorKind::Busy, "the budget gate is busy"),
        })
    }

    /// The strictest decision of every policy that applies to `request`,
    /// with the names of those policies and the reserve hours to use.
    async fn decide(
        &self,
        request: &SpendRequest,
        now: Timestamp,
    ) -> AppResult<(SpendDecision, Vec<String>, Decimal)> {
        let snap = self.snapshot().await?;
        let mut decision = SpendDecision::Allowed;
        let mut names = Vec::new();
        let mut reserve_hours = Decimal::ZERO;
        for policy in self.list().await? {
            if !policy.scope.applies_to(&request.scopes) {
                continue;
            }
            let usage = self.policy_usage(&snap, &policy, now).await;
            let concurrency = self.concurrency(&snap, &policy.scope, now);
            decision = decision.strictest(evaluate(&policy, &usage, &concurrency, request));
            reserve_hours = reserve_hours.max(policy.reserve_hours());
            names.push(policy.name);
        }
        if reserve_hours.is_zero() {
            reserve_hours = Decimal::ONE;
        }
        Ok((decision, names, reserve_hours))
    }

    async fn audit_decision(
        &self,
        request: &SpendRequest,
        actor: &str,
        decision: &SpendDecision,
        policies: &[String],
        reservation: Option<&ReservationId>,
    ) -> AppResult<()> {
        let detail = serde_json::json!({
            "operation": request.operation,
            "scopes": request.scopes,
            "hardware": request.hardware,
            // ESTIMATE inputs, as given by the caller.
            "hourly_rate": request.hourly_rate,
            "expected_hours": request.expected_hours,
            "one_off_cost": request.one_off_cost,
            "instances": request.instances,
            "gpu_count": request.gpu_count,
            // What the price leaves out (never counted as zero silently).
            "incomplete": request.incomplete,
            "policies": policies,
            "decision": decision,
            "reservation": reservation.map(ToString::to_string),
        });
        self.audit(
            actor,
            AUDIT_DECISION,
            &format!("{}:{}", request.operation, request.subject),
            decision.label(),
            &detail,
        )
        .await
    }

    fn refuse(decision: &SpendDecision) -> AppResult<()> {
        match decision {
            SpendDecision::Rejected { reason } => {
                Err(AppError::policy(reason.clone()).with_recovery("scaleway-client budget status"))
            }
            _ => Ok(()),
        }
    }

    async fn store_reservation(
        &self,
        request: &SpendRequest,
        actor: &str,
        reserve_hours: Decimal,
        now: Timestamp,
    ) -> AppResult<ReservationId> {
        // Expired reservations are dropped here, under the lease.
        for (key, r) in self
            .documents::<Reservation>(BUDGET_RESERVATION_KIND)
            .await?
        {
            if !r.is_open(now) {
                self.ports
                    .catalog
                    .delete_document(BUDGET_RESERVATION_KIND, &key)
                    .await
                    .map_err(store_error)?;
            }
        }
        // 2 x reserve_hours, so a crash cannot leak a reservation forever.
        let ttl_secs = (reserve_hours * Decimal::from(7200u32))
            .ceil()
            .try_into()
            .unwrap_or(7200u64)
            .max(1);
        let reservation = Reservation {
            id: ReservationId::generate(),
            actor: actor.to_owned(),
            request: request.clone(),
            default_hours: reserve_hours,
            created_at: now,
            expires_at: now.plus_secs(ttl_secs),
        };
        let json =
            serde_json::to_string(&reservation).map_err(|e| AppError::failure(e.to_string()))?;
        self.ports
            .catalog
            .put_document(
                BUDGET_RESERVATION_KIND,
                &reservation.id.to_string(),
                &json,
                now,
            )
            .await
            .map_err(store_error)?;
        Ok(reservation.id)
    }

    async fn gate(
        &self,
        request: &SpendRequest,
        actor: &str,
        reserve: bool,
    ) -> AppResult<(SpendDecision, Option<ReservationId>)> {
        let lease = self.lock().await?;
        let result = async {
            let now = self.ports.clock.now();
            let (decision, policies, reserve_hours) = self.decide(request, now).await?;
            let reservation = if reserve && !decision.is_rejected() {
                Some(
                    self.store_reservation(request, actor, reserve_hours, now)
                        .await?,
                )
            } else {
                None
            };
            // A decision that cannot be audited is not handed out.
            self.audit_decision(request, actor, &decision, &policies, reservation.as_ref())
                .await?;
            Ok((decision, reservation))
        }
        .await;
        let _ = lease.release().await;
        result
    }

    /// What the gate would decide for `request` right now. Read only: no
    /// lease, no reservation and no audit entry, so the answer can be stale
    /// by the time the real gate runs. A rejection is returned as a
    /// decision, not as an error.
    pub async fn preview(&self, request: &SpendRequest) -> AppResult<SpendDecision> {
        let now = self.ports.clock.now();
        let (decision, _, _) = self.decide(request, now).await?;
        Ok(decision)
    }

    /// The spend gate. Call it before every cost-generating operation.
    ///
    /// Every policy whose scope the request touches is evaluated and the
    /// strictest decision wins. The decision is written to `audit`. A
    /// rejection is returned as `Err` with kind `PolicyRefused`.
    pub async fn authorize(&self, request: &SpendRequest, actor: &str) -> AppResult<SpendDecision> {
        let (decision, _) = self.gate(request, actor, false).await?;
        Self::refuse(&decision)?;
        Ok(decision)
    }

    /// Hold the request against its budgets until [`BudgetEngine::release`]
    /// or until it expires after `2 x reserve_hours`.
    ///
    /// The request is evaluated again under the budget lease, so of two
    /// callers that were both authorized for the last room under a limit,
    /// only one gets a reservation. `decision` is the one `authorize`
    /// returned; a rejected one is refused at once.
    pub async fn reserve(
        &self,
        request: &SpendRequest,
        decision: &SpendDecision,
        actor: &str,
    ) -> AppResult<ReservationId> {
        Self::refuse(decision)?;
        let (fresh, reservation) = self.gate(request, actor, true).await?;
        Self::refuse(&fresh)?;
        reservation.ok_or_else(|| AppError::failure("no reservation was stored"))
    }

    /// `authorize` and `reserve` in one step, under one lease.
    pub async fn authorize_and_reserve(
        &self,
        request: &SpendRequest,
        actor: &str,
    ) -> AppResult<(SpendDecision, ReservationId)> {
        let (decision, reservation) = self.gate(request, actor, true).await?;
        Self::refuse(&decision)?;
        let reservation =
            reservation.ok_or_else(|| AppError::failure("no reservation was stored"))?;
        Ok((decision, reservation))
    }

    /// Drop a reservation: the spend now shows in the estimate, or the
    /// operation did not happen. Returns false when it was already gone.
    pub async fn release(&self, id: &ReservationId) -> AppResult<bool> {
        self.ports
            .catalog
            .delete_document(BUDGET_RESERVATION_KIND, &id.to_string())
            .await
            .map_err(store_error)
    }

    /// Open reservations.
    pub async fn reservations(&self, now: Timestamp) -> AppResult<Vec<Reservation>> {
        Ok(self
            .documents::<Reservation>(BUDGET_RESERVATION_KIND)
            .await?
            .into_iter()
            .map(|(_, r)| r)
            .filter(|r| r.is_open(now))
            .collect())
    }

    // --- status, supervisor, forecast ---------------------------------------------

    /// Every policy against current usage, for the supervisor.
    pub async fn evaluate_all(
        &self,
        now: Timestamp,
    ) -> AppResult<Vec<(BudgetPolicy, PolicyEvaluation)>> {
        let snap = self.snapshot().await?;
        let mut out = Vec::new();
        for policy in self.list().await? {
            let usage = self.policy_usage(&snap, &policy, now).await;
            let concurrency = self.concurrency(&snap, &policy.scope, now);
            let assessment = assess(&policy, &usage, &concurrency);
            out.push((
                policy,
                PolicyEvaluation {
                    usage: usage.into_values().collect(),
                    concurrency,
                    assessment,
                },
            ));
        }
        Ok(out)
    }

    /// Per policy: limits, the three figures, ratio, threshold reached,
    /// the actions that would apply and recent notifications; plus the
    /// limits of what a budget can promise.
    pub async fn status(&self, now: Timestamp) -> AppResult<BudgetStatus> {
        let notifications = self.notifications(None).await?;
        let mut policies = Vec::new();
        for (policy, evaluation) in self.evaluate_all(now).await? {
            let limits = evaluation
                .assessment
                .limits
                .iter()
                .filter_map(|a| {
                    let usage = evaluation.usage.iter().find(|u| u.window == a.window)?;
                    Some(LimitStatus {
                        window: a.window,
                        limit: a.limit.clone(),
                        usage: usage.clone(),
                        basis: a.basis.clone(),
                        ratio: a.ratio,
                        level: a.level,
                        note: a.note.clone(),
                    })
                })
                .collect();
            let mut recent: Vec<Notification> = notifications
                .iter()
                .filter(|n| n.scope == policy.scope)
                .cloned()
                .collect();
            let skip = recent.len().saturating_sub(RECENT_NOTIFICATIONS);
            recent.drain(..skip);
            policies.push(PolicyStatus {
                policy,
                limits,
                concurrency: evaluation.concurrency,
                level: evaluation.assessment.level,
                actions: evaluation.assessment.actions,
                rejects_new: evaluation.assessment.rejects_new,
                messages: evaluation.assessment.messages,
                recent_notifications: recent,
            });
        }
        Ok(BudgetStatus {
            generated_at: now,
            policies,
            caveats: BUDGET_CAVEATS.iter().map(|c| (*c).to_owned()).collect(),
            supervisor: None,
        })
    }

    /// Projected spend of a scope for the hour, day, week and month that
    /// contain `now`. `projected` is a FORECAST, never a reported amount.
    pub async fn forecast(
        &self,
        scope: &BudgetScope,
        now: Timestamp,
    ) -> AppResult<Vec<UsageFigures>> {
        let policy = self.get(scope).await?;
        let snap = self.snapshot().await?;
        let mut out = Vec::new();
        for window in BudgetWindow::CALENDAR {
            let target = policy.as_ref().and_then(|p| {
                p.limits
                    .iter()
                    .find(|l| l.window == window)
                    .or(p.limits.first())
                    .map(|l| (l.currency.clone(), l.tax))
            });
            out.push(self.usage_with(&snap, scope, window, now, target).await);
        }
        Ok(out)
    }

    // --- notifications ----------------------------------------------------------------

    /// Store a notification. Agents read them with `budget status`.
    pub async fn notify(
        &self,
        scope: &BudgetScope,
        severity: Severity,
        message: &str,
        action: Option<BudgetAction>,
    ) -> AppResult<Notification> {
        let now = self.ports.clock.now();
        let notification = Notification {
            at: now,
            severity,
            scope: scope.clone(),
            message: sanitize(message),
            action,
        };
        let json =
            serde_json::to_string(&notification).map_err(|e| AppError::failure(e.to_string()))?;
        self.ports
            .catalog
            .put_document(NOTIFICATION_KIND, &notification.new_key(), &json, now)
            .await
            .map_err(store_error)?;
        Ok(notification)
    }

    /// Notifications at or after `since`, oldest first.
    pub async fn notifications(&self, since: Option<Timestamp>) -> AppResult<Vec<Notification>> {
        Ok(self
            .documents::<Notification>(NOTIFICATION_KIND)
            .await?
            .into_iter()
            .map(|(_, n)| n)
            .filter(|n| since.is_none_or(|s| n.at >= s))
            .collect())
    }
}
