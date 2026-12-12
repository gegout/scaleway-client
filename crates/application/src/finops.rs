//! FinOps and cost governance (spec section 7).
//!
//! Three figures stay apart everywhere (FIN-02, INV-8): provider-reported
//! consumption, estimated burn rate, and forecast. Currencies are never
//! summed. Unknown stays unknown: missing telemetry is not "idle", and an
//! unknown rate is not zero.

use crate::config::Profile;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::lifecycle::Lifecycle;
use crate::lifecycle::deploy::store_error;
use crate::ports::*;
use crate::records::*;
use rust_decimal::Decimal;
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const PLAN_TTL_SECS: u64 = 900;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum ReportedCosts {
    /// Amounts the provider reported, verbatim.
    Available {
        lines: Vec<CostObservation>,
        /// One total per currency. Currencies are never summed.
        totals: Vec<Money>,
        fetched_at: Timestamp,
        provider_updated_at: Option<String>,
        /// True when this is a cached copy older than the freshness limit,
        /// or the only copy left after a failed refresh.
        stale: bool,
        note: Option<String>,
    },
    /// No usable billing tool, or no permission. Nothing is invented.
    Unavailable { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BurnEstimate {
    pub deployment: DeploymentId,
    pub environment: EnvironmentId,
    pub hardware: Option<CommercialType>,
    pub observed: String,
    /// `None`: the rate is unknown. It is never shown as zero.
    pub hourly: Option<CostObservation>,
    pub running_secs: u64,
    pub accrued: Option<Money>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostsView {
    pub period: String,
    /// Label: provider-reported.
    pub reported: ReportedCosts,
    /// Label: ESTIMATE.
    pub estimated: Vec<BurnEstimate>,
    pub estimated_hourly_totals: Vec<Money>,
    /// Label: FORECAST.
    pub forecast: Vec<CostObservation>,
    /// Estimates for deployments that are closed. They outlive deletion.
    pub history: Vec<BurnEstimate>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WasteKind {
    PossibleOrphan,
    StoppedInstance,
    MaxRuntimeExceeded,
    /// No activity telemetry exists: unknown, not idle (FIN-03).
    IdleUnknown,
    UnattachedIp,
    DetachedVolume,
    RetentionExceeded,
    InterruptedOperation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// An action a plan may apply. Each names one exact owned resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "action")]
pub enum PlannedAction {
    DestroyDeployment { deployment: DeploymentId },
    DeleteArtifact { artifact: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasteFinding {
    pub kind: WasteKind,
    pub resource: Option<ResourceRef>,
    pub ownership: OwnershipVerdict,
    pub evidence: Vec<String>,
    pub confidence: Confidence,
    /// Estimated hourly saving, when a rate is known.
    pub hourly_saving: Option<Money>,
    pub risks: Vec<String>,
    pub policy_basis: Option<String>,
    /// `None`: report only. Nothing can be applied.
    pub action: Option<PlannedAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptimizationPlan {
    pub id: String,
    pub profile: ProfileName,
    pub project: ProjectId,
    pub zone: Zone,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub findings: Vec<WasteFinding>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedAction {
    pub action: PlannedAction,
    pub applied: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyReport {
    pub plan: String,
    pub actions: Vec<AppliedAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorState {
    pub last_success: Option<Timestamp>,
    pub next_due: Option<Timestamp>,
    pub last_error: Option<String>,
    pub incomplete: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorReport {
    pub state: MonitorState,
    /// True when the last successful refresh is older than the limit.
    pub stale: bool,
    pub costs: Option<CostsView>,
    pub findings: Vec<WasteFinding>,
    pub policy_actions: Vec<String>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateEstimate {
    pub commercial_type: CommercialType,
    pub hourly: Option<Money>,
    pub provenance: Option<RateProvenance>,
    pub forecast: Option<Money>,
    pub budget: BudgetDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostEstimate {
    pub environment: EnvironmentId,
    pub hours: String,
    pub candidates: Vec<CandidateEstimate>,
    pub note: String,
}

#[derive(Serialize, Deserialize)]
struct CachedBilling {
    fetched_at: Timestamp,
    report: ConsumptionReport,
}

/// One total per (currency, tax treatment).
fn totals_by_currency(amounts: impl Iterator<Item = Money>) -> Vec<Money> {
    let mut sums: BTreeMap<(String, u8), Money> = BTreeMap::new();
    for m in amounts {
        let tax = match m.tax {
            TaxTreatment::Excluded => 0,
            TaxTreatment::Included => 1,
            TaxTreatment::Unknown => 2,
        };
        let key = (m.currency.as_str().to_owned(), tax);
        match sums.get(&key) {
            Some(existing) => {
                if let Ok(sum) = existing.checked_add(&m) {
                    sums.insert(key, sum);
                }
            }
            None => {
                sums.insert(key, m);
            }
        }
    }
    sums.into_values().collect()
}

impl Lifecycle {
    async fn rate_for(
        &self,
        scope: &Scope,
        env: Option<&EnvironmentRevision>,
        default_cost: &CostPolicy,
        hardware: &CommercialType,
    ) -> Option<(Money, RateProvenance)> {
        if let Ok(products) = self
            .ports
            .inventory
            .products(scope, std::slice::from_ref(hardware))
            .await
            && let Some(rate) = products.get(hardware).and_then(|p| p.hourly_rate.clone())
        {
            return Some((rate, RateProvenance::VerifiedRate));
        }
        env.and_then(|e| e.cost.configured_hourly_rates.get(hardware))
            .or_else(|| default_cost.configured_hourly_rates.get(hardware))
            .map(|r| (r.clone(), RateProvenance::ConfiguredRate))
    }

    async fn burn(
        &self,
        scope: &Scope,
        default_cost: &CostPolicy,
        d: &DeploymentRecord,
    ) -> BurnEstimate {
        let ports = &self.ports;
        let now = ports.clock.now();
        let env = ports
            .catalog
            .get_environment_revision(&d.environment, d.revision)
            .await
            .ok()
            .flatten();
        let start = d.ready_at.unwrap_or(d.created_at);
        let end = d.closed_at.unwrap_or(now);
        let running_secs = end.since(start);
        let rated = match &d.selected_hardware {
            Some(hw) => match &d.hourly_rate {
                // The rate recorded when the deployment was made.
                Some(r) => Some((r.clone(), RateProvenance::ConfiguredRate)),
                None => self.rate_for(scope, env.as_ref(), default_cost, hw).await,
            },
            None => None,
        };
        let accrued = rated.as_ref().and_then(|(rate, _)| {
            rate.checked_mul((Decimal::from(running_secs) / Decimal::from(3600u32)).round_dp(4))
                .ok()
        });
        BurnEstimate {
            deployment: d.id,
            environment: d.environment.clone(),
            hardware: d.selected_hardware.clone(),
            observed: d.state.as_str().to_owned(),
            hourly: rated.map(|(money, provenance)| CostObservation {
                kind: CostKind::EstimatedBurnRate,
                money,
                subject: format!("deployment {}", d.id),
                period: "per_hour".to_owned(),
                quantity: Some(Decimal::ONE),
                unit: Some("hour".to_owned()),
                provenance,
                observed_at: now,
                coverage: Coverage::Partial("compute only; storage and IP not included".to_owned()),
            }),
            running_secs,
            accrued,
        }
    }

    /// `costs` view (FIN-01, FIN-02, FIN-07).
    pub async fn costs(
        &self,
        profile: &Profile,
        default_cost: &CostPolicy,
        period: Option<&str>,
        stale_after_secs: u64,
    ) -> AppResult<CostsView> {
        let ports = &self.ports;
        let scope = profile.scope();
        let now = ports.clock.now();
        let period = period
            .map(str::to_owned)
            .unwrap_or_else(|| now.billing_period());
        let valid = period.len() == 7
            && period.as_bytes()[4] == b'-'
            && period
                .chars()
                .enumerate()
                .all(|(i, c)| i == 4 || c.is_ascii_digit());
        if !valid {
            return Err(AppError::usage("period must look like YYYY-MM"));
        }
        let mut notes = Vec::new();
        let cache_key = format!("{}/{}", scope.project, period);

        let to_view = |cached: &CachedBilling, stale: bool, note: Option<String>| {
            let lines: Vec<CostObservation> = cached
                .report
                .lines
                .iter()
                .map(|l| CostObservation {
                    kind: CostKind::ProviderReported,
                    money: l.money.clone(),
                    subject: match &l.product {
                        Some(p) => format!("{} / {p}", l.category),
                        None => l.category.clone(),
                    },
                    period: cached.report.period.clone(),
                    quantity: l.quantity.as_deref().and_then(|q| q.parse().ok()),
                    unit: l.unit.clone(),
                    provenance: RateProvenance::ProviderBilling,
                    observed_at: cached.fetched_at,
                    coverage: if l.project.is_some() {
                        Coverage::Complete
                    } else {
                        // Organization-level amount with no project.
                        Coverage::Unallocated
                    },
                })
                .collect();
            ReportedCosts::Available {
                totals: totals_by_currency(lines.iter().map(|l| l.money.clone())),
                lines,
                fetched_at: cached.fetched_at,
                provider_updated_at: cached.report.updated_at.clone(),
                stale,
                note,
            }
        };
        let cached: Option<CachedBilling> = ports
            .catalog
            .get_document("billing", &cache_key)
            .await
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok());

        let reported = match ports.billing.consumption(&scope, &period).await {
            Ok(report) => {
                let fresh = CachedBilling {
                    fetched_at: now,
                    report,
                };
                if let Ok(json) = serde_json::to_string(&fresh) {
                    let _ = ports
                        .catalog
                        .put_document("billing", &cache_key, &json, now)
                        .await;
                }
                to_view(&fresh, false, None)
            }
            Err(BillingError::Unavailable(reason)) => ReportedCosts::Unavailable { reason },
            Err(BillingError::Permission(reason)) => ReportedCosts::Unavailable {
                reason: format!("billing permission is missing (BillingReadOnly): {reason}"),
            },
            Err(BillingError::Failed(reason)) => match &cached {
                // Report stale data as stale; never as current (FIN-06).
                Some(c) => to_view(
                    c,
                    true,
                    Some(format!(
                        "refresh failed ({reason}); showing the last successful read"
                    )),
                ),
                None => ReportedCosts::Unavailable {
                    reason: format!("billing read failed: {reason}"),
                },
            },
        };
        if let ReportedCosts::Available {
            fetched_at, stale, ..
        } = &reported
            && !*stale
            && now.since(*fetched_at) > stale_after_secs
        {
            notes.push("provider-reported data is older than the freshness limit".to_owned());
        }

        let mut estimated = Vec::new();
        let mut history = Vec::new();
        for d in ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?
        {
            if d.profile != scope.profile || d.project != scope.project {
                continue;
            }
            let dscope = profile.scope_in(&d.zone);
            let estimate = self.burn(&dscope, default_cost, &d).await;
            if d.state == DeploymentState::Closed {
                if d.selected_hardware.is_some() && d.ready_at.is_some() {
                    history.push(estimate);
                }
            } else if d.selected_hardware.is_some() {
                estimated.push(estimate);
            }
        }
        let estimated_hourly_totals = totals_by_currency(
            estimated
                .iter()
                .filter_map(|e| e.hourly.as_ref().map(|h| h.money.clone())),
        );
        if estimated.iter().any(|e| e.hourly.is_none()) {
            notes.push(
                "at least one running deployment has an unknown rate; the estimated total is incomplete"
                    .to_owned(),
            );
        }
        // Forecast: the next 24 hours at the current burn rate.
        let forecast = estimated_hourly_totals
            .iter()
            .filter_map(|m| m.checked_mul(Decimal::from(24u32)).ok())
            .map(|money| CostObservation {
                kind: CostKind::Forecast,
                money,
                subject: "next 24 hours at the current estimated burn rate".to_owned(),
                period: "24h".to_owned(),
                quantity: Some(Decimal::from(24u32)),
                unit: Some("hour".to_owned()),
                provenance: RateProvenance::ConfiguredRate,
                observed_at: now,
                coverage: Coverage::Partial("known rates only".to_owned()),
            })
            .collect();
        notes.push(
            "estimates and forecasts are local calculations, never provider-reported amounts; a budget is not a provider billing cap"
                .to_owned(),
        );
        Ok(CostsView {
            period,
            reported,
            estimated,
            estimated_hourly_totals,
            forecast,
            history,
            notes,
        })
    }

    /// Cost estimate for one environment (MCP `estimate_deployment_cost`).
    pub async fn estimate_cost(
        &self,
        profile: &Profile,
        default_cost: &CostPolicy,
        env: &EnvironmentRevision,
        hours: Decimal,
    ) -> AppResult<CostEstimate> {
        if hours.is_sign_negative() {
            return Err(AppError::usage("hours must not be negative"));
        }
        let scope = profile.scope_in(&env.zone);
        let mut candidates = Vec::new();
        for c in &env.candidates {
            let rated = self
                .rate_for(&scope, Some(env), default_cost, &c.commercial_type)
                .await;
            let hourly = rated.as_ref().map(|(m, _)| m.clone());
            candidates.push(CandidateEstimate {
                commercial_type: c.commercial_type.clone(),
                forecast: CostPolicy::forecast(hourly.as_ref(), hours).ok().flatten(),
                provenance: rated.map(|(_, p)| p),
                budget: env.cost.evaluate_launch(
                    &c.commercial_type,
                    &LaunchFacts {
                        hourly_rate: hourly.clone(),
                        spent_today: None,
                        spent_this_month: None,
                    },
                ),
                hourly,
            });
        }
        Ok(CostEstimate {
            environment: env.id.clone(),
            hours: hours.to_string(),
            candidates,
            note: "FORECAST from hourly rates only. Verify rates and minimum billing periods; storage and IP are not included."
                .to_owned(),
        })
    }

    /// Inventory joined with catalog ownership (FIN-03). Read only.
    pub async fn find_waste(
        &self,
        profile: &Profile,
        default_cost: &CostPolicy,
    ) -> AppResult<Vec<WasteFinding>> {
        let ports = &self.ports;
        let scope = profile.scope();
        let now = ports.clock.now();
        let mut findings = Vec::new();

        // Catalog side: what we own, by resource.
        let mut owned: BTreeMap<ResourceRef, (DeploymentRecord, AttemptRecord)> = BTreeMap::new();
        let mut markers = Vec::new();
        let deployments = ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?;
        for d in &deployments {
            for a in ports
                .catalog
                .list_attempts(&d.id)
                .await
                .map_err(store_error)?
            {
                markers.push(a.marker());
                if d.profile != scope.profile || d.project != scope.project || d.zone != scope.zone
                {
                    continue;
                }
                for r in ports
                    .catalog
                    .list_resources(&a.id)
                    .await
                    .map_err(store_error)?
                {
                    if r.status == ResourceStatus::Present && r.class == ResourceClass::Disposable {
                        owned.insert(r.resource, (d.clone(), a.clone()));
                    }
                }
            }
        }
        let artifacts = ports.catalog.list_artifacts().await.map_err(store_error)?;
        // Service instances that are suspended (or being suspended): their
        // stopped server is not waste.
        let suspended: Vec<ServiceInstance> = ports
            .catalog
            .list_documents(crate::catalog::SERVICE_INSTANCE_KIND)
            .await
            .map_err(store_error)?
            .into_iter()
            .filter_map(|(_, json)| serde_json::from_str::<ServiceInstance>(&json).ok())
            .filter(|i| {
                matches!(
                    i.state,
                    ServiceState::Suspended | ServiceState::Suspending | ServiceState::Resuming
                )
            })
            .collect();
        let fail =
            |e: CloudError| AppError::from_class(e.class, format!("inventory read failed: {e}"));
        let servers = ports.inventory.list_servers(&scope).await.map_err(fail)?;
        let volumes = ports.inventory.list_volumes(&scope).await.map_err(fail)?;
        let ips = ports.inventory.list_ips(&scope).await.map_err(fail)?;
        let known_marker = |name: Option<&str>, tags: &[String]| {
            markers
                .iter()
                .any(|m| m.evidence(name, tags) == MarkerEvidence::Match)
        };

        for s in &servers {
            let r = ResourceRef::server(&s.id);
            match owned.get(&r) {
                Some((d, _)) if d.state == DeploymentState::Ready => {
                    let env = ports
                        .catalog
                        .get_environment_revision(&d.environment, d.revision)
                        .await
                        .map_err(store_error)?;
                    let rate = match (&d.hourly_rate, &d.selected_hardware) {
                        (Some(r), _) => Some(r.clone()),
                        (None, Some(hw)) => self
                            .rate_for(&scope, env.as_ref(), default_cost, hw)
                            .await
                            .map(|(m, _)| m),
                        _ => None,
                    };
                    let action = Some(PlannedAction::DestroyDeployment { deployment: d.id });
                    // The stopped server of a suspended service instance is
                    // where it should be: it is reported, and no action is
                    // proposed. Destroying it here would bypass the service
                    // lifecycle and lose the instance's data.
                    if s.state.is_stopped()
                        && let Some(instance) =
                            suspended.iter().find(|i| i.deployment == Some(d.id))
                    {
                        findings.push(WasteFinding {
                            kind: WasteKind::StoppedInstance,
                            resource: Some(r.clone()),
                            ownership: OwnershipVerdict::Owned,
                            evidence: vec![
                                format!(
                                    "suspended service runtime; resume or destroy with the service commands (instance {} of service {})",
                                    instance.id, instance.service_name
                                ),
                                "a stopped instance still bills for volumes and its IP".to_owned(),
                            ],
                            confidence: Confidence::High,
                            hourly_saving: None,
                            risks: vec![
                                "the volume holds the data of the suspended instance".to_owned(),
                            ],
                            policy_basis: Some(format!(
                                "managed by the service lifecycle: scaleway-client service resume {0} / service destroy {0}",
                                instance.id
                            )),
                            action: None,
                        });
                        continue;
                    }
                    if s.state.is_stopped() {
                        findings.push(WasteFinding {
                            kind: WasteKind::StoppedInstance,
                            resource: Some(r.clone()),
                            ownership: OwnershipVerdict::Owned,
                            evidence: vec![
                                format!(
                                    "deployment {} was Ready and its server is now stopped",
                                    d.id
                                ),
                                "a stopped instance still bills for volumes and its IP".to_owned(),
                            ],
                            confidence: Confidence::High,
                            hourly_saving: None,
                            risks: vec![
                                "destroying deletes the boot volume of this deployment".to_owned(),
                            ],
                            policy_basis: Some(
                                "OD-6: reported, never deleted automatically".to_owned(),
                            ),
                            action: action.clone(),
                        });
                        continue;
                    }
                    let policy = env.as_ref().map(|e| &e.cost).unwrap_or(default_cost);
                    let running = d.ready_at.map(|t| now.since(t)).unwrap_or(0);
                    if let Some(max) = policy.max_runtime_secs
                        && running > max
                    {
                        findings.push(WasteFinding {
                            kind: WasteKind::MaxRuntimeExceeded,
                            resource: Some(r.clone()),
                            ownership: OwnershipVerdict::Owned,
                            evidence: vec![format!(
                                "running for {running}s, policy max_runtime_secs is {max}"
                            )],
                            confidence: Confidence::High,
                            hourly_saving: rate.clone(),
                            risks: vec![
                                "an active session on this runtime would be cut".to_owned(),
                            ],
                            policy_basis: Some(format!("cost policy max_runtime_secs = {max}")),
                            action: action.clone(),
                        });
                    }
                    if policy.idle_timeout_secs.is_some() {
                        // Idle needs activity evidence. There is none.
                        findings.push(WasteFinding {
                            kind: WasteKind::IdleUnknown,
                            resource: Some(r),
                            ownership: OwnershipVerdict::Owned,
                            evidence: vec![
                                "no activity telemetry is available; idle state is unknown, not idle"
                                    .to_owned(),
                            ],
                            confidence: Confidence::Low,
                            hourly_saving: None,
                            risks: vec!["the runtime may be in use".to_owned()],
                            policy_basis: Some("cost policy idle_timeout_secs cannot be evaluated".to_owned()),
                            action: None,
                        });
                    }
                }
                Some(_) => {}
                None => {
                    if OwnershipMarker::looks_like_ours(Some(&s.name), &s.tags)
                        && !known_marker(Some(&s.name), &s.tags)
                    {
                        findings.push(WasteFinding {
                            kind: WasteKind::PossibleOrphan,
                            resource: Some(r),
                            ownership: OwnershipVerdict::Ambiguous,
                            evidence: vec![
                                "carries a scaleway-client marker but has no local record"
                                    .to_owned(),
                            ],
                            confidence: Confidence::Medium,
                            hourly_saving: None,
                            risks: vec![
                                "may belong to another machine's state database".to_owned(),
                            ],
                            policy_basis: None,
                            // Ambiguous ownership is never actionable.
                            action: None,
                        });
                    }
                }
            }
        }

        for ip in &ips {
            if ip.attached_server.is_some() {
                continue;
            }
            let r = ResourceRef::public_ip(&ip.id);
            let (ownership, action, evidence) = match owned.get(&r) {
                Some((d, _)) => (
                    OwnershipVerdict::Owned,
                    Some(PlannedAction::DestroyDeployment { deployment: d.id }),
                    format!("allocated by deployment {} and attached to nothing", d.id),
                ),
                None => (
                    OwnershipVerdict::Foreign,
                    None,
                    "not created by scaleway-client; reported only".to_owned(),
                ),
            };
            findings.push(WasteFinding {
                kind: WasteKind::UnattachedIp,
                resource: Some(r),
                ownership,
                evidence: vec![evidence],
                confidence: Confidence::High,
                hourly_saving: None,
                risks: vec!["the address is lost once released".to_owned()],
                policy_basis: None,
                action,
            });
        }

        for v in &volumes {
            if v.attached_server.is_some() {
                continue;
            }
            let r = ResourceRef::volume(&v.id);
            // Retained or registered volumes are never proposed.
            if artifacts.iter().any(|a| a.provider_id == v.id.as_str()) {
                continue;
            }
            let (ownership, action, evidence, confidence) = match owned.get(&r) {
                Some((d, _)) => (
                    OwnershipVerdict::Owned,
                    Some(PlannedAction::DestroyDeployment { deployment: d.id }),
                    format!("created by deployment {} and attached to nothing", d.id),
                    Confidence::High,
                ),
                None if OwnershipMarker::looks_like_ours(Some(&v.name), &v.tags) => (
                    OwnershipVerdict::Ambiguous,
                    None,
                    "carries a scaleway-client marker but has no local record".to_owned(),
                    Confidence::Medium,
                ),
                None => match &v.parent_snapshot {
                    Some(p) if artifacts.iter().any(|a| a.provider_id == p.as_str()) => (
                        OwnershipVerdict::Ambiguous,
                        None,
                        format!(
                            "detached volume restored from registered artifact {p}; possible leftover, not provably ours"
                        ),
                        Confidence::Low,
                    ),
                    _ => continue,
                },
            };
            findings.push(WasteFinding {
                kind: if ownership == OwnershipVerdict::Owned {
                    WasteKind::DetachedVolume
                } else {
                    WasteKind::PossibleOrphan
                },
                resource: Some(r),
                ownership,
                evidence: vec![evidence],
                confidence,
                hourly_saving: None,
                risks: vec!["data on the volume is lost when it is deleted".to_owned()],
                policy_basis: None,
                action,
            });
        }

        // Unneeded retained storage: managed, unprotected artifacts beyond
        // their environment's retention rules.
        for env in ports
            .catalog
            .list_environments()
            .await
            .map_err(store_error)?
        {
            for c in self.plan_prune(&env).await?.candidates {
                findings.push(WasteFinding {
                    kind: WasteKind::RetentionExceeded,
                    resource: SnapshotId::new(c.artifact.clone())
                        .ok()
                        .map(|s| ResourceRef::snapshot(&s)),
                    ownership: OwnershipVerdict::Owned,
                    evidence: vec![c.reason.clone()],
                    confidence: Confidence::Medium,
                    hourly_saving: None,
                    risks: if c.references.is_empty() {
                        vec!["the artifact cannot be rebuilt cheaply".to_owned()]
                    } else {
                        vec![format!("still referenced by {}", c.references.join(", "))]
                    },
                    policy_basis: Some(format!("retention policy of environment {}", env.id)),
                    // Protected or referenced artifacts get no action.
                    action: c.deletable.then(|| PlannedAction::DeleteArtifact {
                        artifact: c.artifact.clone(),
                    }),
                });
            }
        }

        // Operations that claim to run but have gone quiet.
        for op in ports
            .catalog
            .list_operations(200)
            .await
            .map_err(store_error)?
        {
            if op.outcome == OperationOutcome::Running
                && now.since(op.updated_at) > self.lease_ttl_secs
            {
                findings.push(WasteFinding {
                    kind: WasteKind::InterruptedOperation,
                    resource: None,
                    ownership: OwnershipVerdict::Owned,
                    evidence: vec![format!(
                        "operation {} ({}) has not progressed for {}s; its lease has expired",
                        op.id,
                        op.kind.as_str(),
                        now.since(op.updated_at)
                    )],
                    confidence: Confidence::Medium,
                    hourly_saving: None,
                    risks: vec![],
                    policy_basis: None,
                    action: None,
                });
            }
        }
        Ok(findings)
    }

    /// `optimize --dry-run`: a read-only plan with an expiry (FIN-05).
    pub async fn plan_optimization(
        &self,
        profile: &Profile,
        default_cost: &CostPolicy,
    ) -> AppResult<OptimizationPlan> {
        let ports = &self.ports;
        let findings = self.find_waste(profile, default_cost).await?;
        let now = ports.clock.now();
        let digest = Sha256::digest(
            format!(
                "{}|{}|{}",
                profile.project,
                now.seconds(),
                serde_json::to_string(&findings).unwrap_or_default()
            )
            .as_bytes(),
        );
        let id: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        let plan = OptimizationPlan {
            id: format!("plan-{id}"),
            profile: profile.name.clone(),
            project: profile.project.clone(),
            zone: profile.zone.clone(),
            created_at: now,
            expires_at: now.plus_secs(PLAN_TTL_SECS),
            findings,
            note: "read-only plan. Applying it rechecks every condition and needs explicit authorization. A recommendation alone never deletes a protected artifact, a foreign resource or an active session."
                .to_owned(),
        };
        let json = serde_json::to_string(&plan).map_err(|e| AppError::failure(e.to_string()))?;
        ports
            .catalog
            .put_document("plan", &plan.id, &json, now)
            .await
            .map_err(store_error)?;
        Ok(plan)
    }

    /// `optimize --apply <plan>` (FIN-05). Every condition is rechecked.
    pub async fn apply_optimization(
        &self,
        profile: &Profile,
        default_cost: &CostPolicy,
        plan_id: &str,
        explicitly_authorized: bool,
    ) -> AppResult<ApplyReport> {
        let ports = &self.ports;
        let plan: OptimizationPlan = ports
            .catalog
            .get_document("plan", plan_id)
            .await
            .map_err(store_error)?
            .and_then(|j| serde_json::from_str(&j).ok())
            .ok_or_else(|| AppError::usage(format!("plan {plan_id} is not known")))?;
        if plan.profile != profile.name || plan.project != profile.project {
            return Err(AppError::usage(
                "the plan was made for another profile or project",
            ));
        }
        let now = ports.clock.now();
        if now >= plan.expires_at {
            return Err(AppError::policy(format!(
                "plan {plan_id} expired at {}; make a new plan",
                plan.expires_at
            )));
        }
        if !explicitly_authorized {
            return Err(AppError::new(
                ErrorKind::PolicyRefused,
                "applying a plan needs explicit authorization (--yes); no preconfigured policy authorizes these actions",
            ));
        }
        // Recheck: only actions that the current state still justifies, on
        // the same resource, with the same owned verdict, are applied.
        let current = self.find_waste(profile, default_cost).await?;
        let mut actions: Vec<AppliedAction> = Vec::new();
        for finding in &plan.findings {
            let Some(action) = &finding.action else {
                continue;
            };
            if actions.iter().any(|a| a.action == *action) {
                continue;
            }
            let still = current.iter().any(|c| {
                c.kind == finding.kind
                    && c.resource == finding.resource
                    && c.action.as_ref() == Some(action)
                    && c.ownership == OwnershipVerdict::Owned
            });
            if !still {
                actions.push(AppliedAction {
                    action: action.clone(),
                    applied: false,
                    detail: "skipped: the condition no longer holds".to_owned(),
                });
                continue;
            }
            let result = match action {
                PlannedAction::DestroyDeployment { deployment } => {
                    match self.destroy(profile, deployment).await {
                        Ok(report) if report.is_clean() => {
                            Ok("runtime destroyed, cleanup verified".to_owned())
                        }
                        Ok(report) => Err(format!(
                            "cleanup incomplete: {} resources remain",
                            report.remaining.len()
                        )),
                        Err(e) => Err(e.message),
                    }
                }
                // Goes through the artifact gate again: protected and
                // referenced artifacts are refused there.
                PlannedAction::DeleteArtifact { artifact } => self
                    .delete_artifact(profile, artifact, true)
                    .await
                    .map(|_| "artifact deleted, absence verified".to_owned())
                    .map_err(|e| e.message),
            };
            actions.push(match result {
                Ok(detail) => AppliedAction {
                    action: action.clone(),
                    applied: true,
                    detail,
                },
                Err(detail) => AppliedAction {
                    action: action.clone(),
                    applied: false,
                    detail: format!("failed: {detail}"),
                },
            });
        }
        // A plan is applied at most once.
        let mut spent = plan.clone();
        spent.expires_at = now;
        if let Ok(json) = serde_json::to_string(&spent) {
            let _ = ports
                .catalog
                .put_document("plan", plan_id, &json, now)
                .await;
        }
        Ok(ApplyReport {
            plan: plan_id.to_owned(),
            actions,
        })
    }

    /// One monitoring pass (FIN-06). Monitoring exists only while a process
    /// calls this; there is no implicit daemon.
    pub async fn monitor_once(
        &self,
        profile: &Profile,
        default_cost: &CostPolicy,
        interval_secs: u64,
        stale_after_secs: u64,
    ) -> MonitorReport {
        let ports = &self.ports;
        let now = ports.clock.now();
        let key = format!("{}/{}", profile.name, profile.project);
        let mut state: MonitorState = ports
            .catalog
            .get_document("monitor", &key)
            .await
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or(MonitorState {
                last_success: None,
                next_due: None,
                last_error: None,
                incomplete: Vec::new(),
            });
        let mut incomplete = Vec::new();
        let costs = match self
            .costs(profile, default_cost, None, stale_after_secs)
            .await
        {
            Ok(c) => Some(c),
            Err(e) => {
                incomplete.push(format!("costs: {}", e.message));
                None
            }
        };
        let findings = match self.find_waste(profile, default_cost).await {
            Ok(f) => f,
            Err(e) => {
                incomplete.push(format!("inventory: {}", e.message));
                Vec::new()
            }
        };
        if incomplete.is_empty() {
            state.last_success = Some(now);
            state.last_error = None;
        } else {
            state.last_error = Some(incomplete.join("; "));
        }
        state.incomplete = incomplete;
        state.next_due = Some(now.plus_secs(interval_secs));
        if let Ok(json) = serde_json::to_string(&state) {
            let _ = ports
                .catalog
                .put_document("monitor", &key, &json, now)
                .await;
        }
        let stale = match state.last_success {
            Some(t) => now.since(t) > stale_after_secs,
            None => true,
        };
        let policy_actions = findings
            .iter()
            .filter(|f| f.action.is_some() && f.policy_basis.is_some())
            .map(|f| {
                format!(
                    "{:?} on {}: needs `optimize --dry-run` then `optimize --apply <plan> --yes`",
                    f.kind,
                    f.resource
                        .as_ref()
                        .map(|r| r.to_string())
                        .unwrap_or_default()
                )
            })
            .collect();
        MonitorReport {
            state,
            stale,
            costs,
            findings,
            policy_actions,
            note: "monitoring runs only while this process is alive; budget and idle enforcement are not promised when nothing is running"
                .to_owned(),
        }
    }

    /// Stored monitor state, without refreshing anything.
    pub async fn monitor_state(
        &self,
        profile: &Profile,
        stale_after_secs: u64,
    ) -> (Option<MonitorState>, bool) {
        let key = format!("{}/{}", profile.name, profile.project);
        let state: Option<MonitorState> = self
            .ports
            .catalog
            .get_document("monitor", &key)
            .await
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok());
        let stale = match state.as_ref().and_then(|s| s.last_success) {
            Some(t) => self.ports.clock.now().since(t) > stale_after_secs,
            None => true,
        };
        (state, stale)
    }
}
