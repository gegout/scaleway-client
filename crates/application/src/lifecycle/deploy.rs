//! Preflight, provisioning sequence and ordered hardware fallback
//! (LIFE-01..04, LIFE-07).

use super::cleanup::CleanupReport;
use super::reconcile::{ReconcileMode, ReconcileReport};
use super::{AttemptMemory, Failure, Lifecycle};
use crate::config::Profile;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::ports::*;
use crate::records::*;
use crate::redact::sanitize;
use rust_decimal::Decimal;
use scwc_domain::*;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use tokio_util::sync::CancellationToken;

/// Operations a deployment needs. Missing ones fail preflight (DISC-05).
pub const DEPLOY_OPS: [LogicalOp; 12] = [
    LogicalOp::ServerList,
    LogicalOp::ServerGet,
    LogicalOp::ServerCreate,
    LogicalOp::ServerStart,
    LogicalOp::ServerStop,
    LogicalOp::ServerDelete,
    LogicalOp::IpGet,
    LogicalOp::IpAllocate,
    LogicalOp::IpAttach,
    LogicalOp::IpDelete,
    LogicalOp::VolumeGet,
    LogicalOp::VolumeDelete,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidatePlan {
    pub commercial_type: CommercialType,
    pub note: Option<String>,
    /// "Offered" is not "capacity exists now" (LIFE-01).
    pub availability: Availability,
    pub compatibility: Compatibility,
    pub hourly_rate: Option<Money>,
    pub rate_provenance: Option<RateProvenance>,
    pub budget: BudgetDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployPlan {
    pub environment: EnvironmentId,
    pub revision: u32,
    pub zone: Zone,
    pub base: BaseSource,
    pub candidates: Vec<CandidatePlan>,
    pub missing_operations: Vec<LogicalOp>,
    /// Conditions that stop the deployment before any mutation.
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
    pub reconcile: ReconcileReport,
    pub reusable_deployment: Option<DeploymentId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptSummary {
    pub seq: u32,
    pub commercial_type: CommercialType,
    pub outcome: String,
    pub failure_class: Option<FailureClass>,
    pub cleanup: Option<CleanupReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployResult {
    pub deployment: DeploymentRecord,
    pub reused: bool,
    pub attempts: Vec<AttemptSummary>,
    pub health: Option<HealthReport>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum DeployOutcome {
    /// Plan mode: nothing was mutated.
    Plan {
        plan: Box<DeployPlan>,
    },
    Ready {
        deployment: Box<DeployResult>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeployOptions {
    pub plan_only: bool,
    pub purpose: DeploymentPurpose,
}

struct SmokeSink {
    text: String,
}

impl ChunkSink for SmokeSink {
    fn on_text(&mut self, text: &str) {
        if self.text.len() < 4096 {
            self.text.push_str(text);
        }
    }
}

struct Preflight {
    plan: DeployPlan,
    token: Option<SecretString>,
}

/// One name per CPU architecture. Guests, images and the provider's
/// product list spell them differently (`x86_64`, `amd64`, `x64`;
/// `aarch64`, `arm64`); seen live on 13 December 2026, where an L40S was
/// listed as `x64` and refused for an `x86_64` snapshot.
fn canonical_architecture(name: &str) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" | "x64" | "x86-64" => "x86_64".to_owned(),
        "aarch64" | "arm64" => "arm64".to_owned(),
        other => other.to_owned(),
    }
}

fn same_architecture(a: &str, b: &str) -> bool {
    canonical_architecture(a) == canonical_architecture(b)
}

impl Lifecycle {
    async fn cancellable_sleep(
        &self,
        secs: u64,
        cancel: &CancellationToken,
    ) -> Result<(), Failure> {
        tokio::select! {
            _ = cancel.cancelled() => Err(Failure::cancelled()),
            _ = self.ports.clock.sleep(secs) => Ok(()),
        }
    }

    fn check_cancel(cancel: &CancellationToken) -> Result<(), Failure> {
        if cancel.is_cancelled() {
            Err(Failure::cancelled())
        } else {
            Ok(())
        }
    }

    /// Estimated spend of known deployments between `since` and now, in the
    /// currency of `like`. `None` when any rate is unknown or mismatched.
    pub(crate) async fn estimated_spend_since(
        &self,
        since: Timestamp,
        like: &Money,
    ) -> Option<Money> {
        let now = self.ports.clock.now();
        let deployments = self.ports.catalog.list_deployments().await.ok()?;
        let mut sum = Money::zero(like.currency.clone(), like.tax);
        for d in deployments {
            let Some(start) = d.ready_at.or(Some(d.created_at)) else {
                continue;
            };
            let end = d.closed_at.unwrap_or(now);
            if end <= since || d.selected_hardware.is_none() {
                continue;
            }
            let from = start.max(since);
            let secs = end.since(from);
            if secs == 0 {
                continue;
            }
            let rate = d.hourly_rate.as_ref()?;
            let hours = Decimal::from(secs) / Decimal::from(3600u32);
            sum = sum.checked_add(&rate.checked_mul(hours).ok()?).ok()?;
        }
        Some(sum)
    }

    async fn preflight(
        &self,
        scope: &Scope,
        env: &EnvironmentRevision,
        caps: &CapabilityReport,
        reconcile: ReconcileReport,
    ) -> Preflight {
        let ports = &self.ports;
        let mut blockers = Vec::new();
        let mut warnings = Vec::new();

        let mut required: Vec<LogicalOp> = DEPLOY_OPS.to_vec();
        if !env.retained_volumes.is_empty() {
            required.push(LogicalOp::ServerAttachVolume);
            required.push(LogicalOp::ServerDetachVolume);
        }
        if env.fixed_snapshot().is_some() {
            required.push(LogicalOp::SnapshotGet);
        }
        let missing_operations = caps.missing(&required);

        match ports.inventory.validate_scope(scope).await {
            Ok(v) => {
                if !v.project_accessible {
                    blockers.push(format!("project is not accessible: {}", v.detail));
                }
                match v.organization_matches {
                    Some(false) => blockers.push(
                        "the project does not belong to the configured organization".to_owned(),
                    ),
                    None => {
                        warnings.push("organization association could not be verified".to_owned())
                    }
                    Some(true) => {}
                }
            }
            Err(e) => blockers.push(format!("scope could not be validated: {e}")),
        }

        let mut artifact: Option<Artifact> = None;
        if let Some(snapshot) = env.fixed_snapshot() {
            match ports.inventory.get_snapshot(scope, snapshot).await {
                Ok(Some(s)) if s.is_available() => {}
                Ok(Some(s)) => blockers.push(format!(
                    "snapshot {snapshot} is not available (status {})",
                    sanitize(&s.status)
                )),
                Ok(None) => blockers.push(format!(
                    "snapshot {snapshot} was not found in zone {}",
                    scope.zone
                )),
                Err(e) => blockers.push(format!("snapshot {snapshot} could not be read: {e}")),
            }
            match ports.catalog.get_artifact(snapshot.as_str()).await {
                Ok(a) => artifact = a,
                Err(e) => warnings.push(format!("artifact registry unreadable: {e}")),
            }
        }

        for v in &env.retained_volumes {
            match ports.inventory.get_volume(scope, v).await {
                Ok(Some(vol)) if vol.attached_server.is_none() => {}
                Ok(Some(_)) => blockers.push(format!(
                    "retained volume {v} is attached elsewhere; attachment must be exclusive"
                )),
                Ok(None) => blockers.push(format!("retained volume {v} was not found")),
                Err(e) => blockers.push(format!("retained volume {v} could not be read: {e}")),
            }
        }

        let mut token = None;
        if let Some(reference) = env.chat.as_ref().and_then(|c| c.api_key_ref.as_ref()) {
            match ports.credentials.resolve(reference).await {
                Ok(t) => token = Some(t),
                Err(e) => blockers.push(format!("inference API key: {e}")),
            }
        }

        let types: Vec<CommercialType> = env
            .candidates
            .iter()
            .map(|c| c.commercial_type.clone())
            .collect();
        let products = match ports.inventory.products(scope, &types).await {
            Ok(p) => Some(p),
            Err(e) => {
                warnings.push(format!(
                    "product metadata is unavailable; availability and compatibility are unknown: {e}"
                ));
                None
            }
        };

        // Spend so far, needed only when a budget is set.
        let mut spent_today = None;
        let mut spent_this_month = None;
        let now = ports.clock.now();
        if let Some(b) = &env.cost.daily_budget {
            spent_today = self.estimated_spend_since(now.start_of_day(), b).await;
        }
        if let Some(b) = &env.cost.monthly_budget {
            match ports
                .billing
                .consumption(scope, &now.billing_period())
                .await
            {
                Ok(report) => {
                    let mut sum = Some(Money::zero(b.currency.clone(), b.tax));
                    for line in &report.lines {
                        sum = sum.and_then(|s| s.checked_add(&line.money).ok());
                    }
                    spent_this_month = sum;
                }
                Err(e) => warnings.push(format!("monthly spend is unknown: {e}")),
            }
        }

        let mut candidates = Vec::new();
        for c in &env.candidates {
            let info = products.as_ref().and_then(|p| p.get(&c.commercial_type));
            let availability = match (&products, info) {
                (None, _) => Availability::Unknown,
                (Some(_), None) => Availability::NotOffered,
                (Some(_), Some(i)) => i.availability,
            };
            let compatibility = match (&artifact, info) {
                (Some(a), _) if a.validated_hardware.contains(&c.commercial_type) => {
                    Compatibility::Proven
                }
                (Some(a), Some(i)) => match (&a.architecture, &i.architecture) {
                    (Some(x), Some(y)) if !same_architecture(x, y) => Compatibility::Incompatible(
                        format!("artifact architecture {x} differs from product architecture {y}"),
                    ),
                    _ => Compatibility::Unknown,
                },
                _ => Compatibility::Unknown,
            };
            let (hourly_rate, rate_provenance) = match info.and_then(|i| i.hourly_rate.clone()) {
                Some(r) => (Some(r), Some(RateProvenance::VerifiedRate)),
                None => match env.cost.configured_hourly_rates.get(&c.commercial_type) {
                    Some(r) => (Some(r.clone()), Some(RateProvenance::ConfiguredRate)),
                    None => (None, None),
                },
            };
            let budget = env.cost.evaluate_launch(
                &c.commercial_type,
                &LaunchFacts {
                    hourly_rate: hourly_rate.clone(),
                    spent_today: spent_today.clone(),
                    spent_this_month: spent_this_month.clone(),
                },
            );
            if compatibility == Compatibility::Unknown {
                warnings.push(format!(
                    "compatibility of {} with this artifact is unknown, not proven",
                    c.commercial_type
                ));
            }
            candidates.push(CandidatePlan {
                commercial_type: c.commercial_type.clone(),
                note: c.note.clone(),
                availability,
                compatibility,
                hourly_rate,
                rate_provenance,
                budget,
            });
        }

        Preflight {
            plan: DeployPlan {
                environment: env.id.clone(),
                revision: env.revision,
                zone: env.zone.clone(),
                base: env.base.clone(),
                candidates,
                missing_operations,
                blockers,
                warnings,
                reconcile,
                reusable_deployment: None,
            },
            token,
        }
    }

    /// Deploy an environment, or plan it (LIFE-01..04).
    pub async fn deploy(
        &self,
        profile: &Profile,
        env: &EnvironmentRevision,
        options: DeployOptions,
        cancel: &CancellationToken,
    ) -> AppResult<DeployOutcome> {
        if env.profile != profile.name {
            return Err(AppError::usage(format!(
                "environment {} is bound to profile {}, not {}",
                env.id, env.profile, profile.name
            )));
        }
        let scope = profile.scope_in(&env.zone);
        if options.plan_only {
            // Plan mode takes no lease and makes no mutation.
            return self.deploy_locked(&scope, env, options, cancel).await;
        }
        let key = LeaseKey {
            profile: scope.profile.clone(),
            project: scope.project.clone(),
            environment: env.id.clone(),
        };
        let lease = self
            .ports
            .locks
            .acquire(&key, self.lease_ttl_secs)
            .await
            .map_err(lock_error)?;
        if lease.recovered_expired() {
            self.progress(
                "reconcile",
                "a previous holder's lease expired; reconciling before new work",
            );
        }
        let result = self.deploy_locked(&scope, env, options, cancel).await;
        if let Err(e) = lease.release().await {
            self.progress("lock", format!("lease release failed: {e}"));
        }
        result
    }

    async fn deploy_locked(
        &self,
        scope: &Scope,
        env: &EnvironmentRevision,
        options: DeployOptions,
        cancel: &CancellationToken,
    ) -> AppResult<DeployOutcome> {
        let ports = &self.ports;
        let caps = ports
            .capabilities
            .capabilities(scope)
            .await
            .map_err(|e| AppError::from_class(e.class, format!("discovery failed: {e}")))?;

        // LIFE-06: reconcile before new work. Plan mode only observes.
        let mode = if options.plan_only {
            ReconcileMode::Observe
        } else {
            ReconcileMode::Repair
        };
        // The caller holds the lease of this environment only. Unfinished
        // work of other environments is repaired only when their lease is
        // free; a live holder means another process is provisioning.
        let reconcile = self.reconcile_holding(scope, mode, Some(&env.id)).await?;

        let mut pre = self.preflight(scope, env, &caps, reconcile).await;
        let label_volumes = caps.supports(LogicalOp::VolumeLabel);
        if !label_volumes {
            pre.plan.warnings.push(
                "upstream cannot label volumes; boot volumes are tracked by journal record only"
                    .to_owned(),
            );
        }

        // An owned, healthy Ready deployment of this environment is reused.
        let reusable = pre
            .plan
            .reconcile
            .ready
            .iter()
            // A runtime that belongs to a service instance is managed by the
            // service lifecycle (reuse, suspend, max_instances). It is
            // neither reused nor reported as degraded here.
            .find(|r| {
                r.environment == env.id
                    && r.purpose == options.purpose
                    && r.service_instance.is_none()
            })
            .cloned();
        if let Some(r) = &reusable
            && r.healthy
        {
            pre.plan.reusable_deployment = Some(r.deployment);
        }

        if options.plan_only {
            return Ok(DeployOutcome::Plan {
                plan: Box::new(pre.plan),
            });
        }

        // INV-2: nothing new while cleanup or ownership is unresolved.
        if !pre.plan.reconcile.unresolved.is_empty() {
            let remaining = pre
                .plan
                .reconcile
                .unresolved
                .iter()
                .flat_map(|u| u.remaining.iter().map(|r| r.resource.clone()))
                .collect();
            return Err(AppError::new(
                ErrorKind::CleanupIncomplete,
                "a previous cleanup is unresolved; no new provisioning until it is closed",
            )
            .with_remaining(remaining)
            .with_recovery("scaleway-client cleanup"));
        }
        if !pre.plan.reconcile.ambiguous.is_empty() {
            return Err(AppError::ambiguous(format!(
                "ambiguous ownership blocks provisioning: {}",
                pre.plan.reconcile.ambiguous.join("; ")
            ))
            .with_recovery("scaleway-client cleanup --dry-run"));
        }
        if let Some(r) = reusable {
            if r.healthy {
                let deployment = ports
                    .catalog
                    .get_deployment(&r.deployment)
                    .await
                    .map_err(store_error)?
                    .ok_or_else(|| AppError::failure("reusable deployment vanished from state"))?;
                self.progress(
                    "deploy",
                    format!("reusing Ready deployment {}", deployment.id),
                );
                return Ok(DeployOutcome::Ready {
                    deployment: Box::new(DeployResult {
                        deployment,
                        reused: true,
                        attempts: Vec::new(),
                        health: None,
                        warnings: Vec::new(),
                    }),
                });
            }
            // OD-6: a formerly Ready runtime found stopped or degraded is
            // reported, never deleted or replaced automatically.
            return Err(AppError::policy(format!(
                "deployment {} of {} was Ready and is now {}; it is not deleted automatically. {}",
                r.deployment,
                env.id,
                r.observed,
                r.cost_exposure.clone().unwrap_or_default()
            ))
            .with_recovery(format!(
                "scaleway-client env destroy {} --deployment {}",
                env.id, r.deployment
            )));
        }

        if !pre.plan.missing_operations.is_empty() {
            let names: Vec<String> = pre
                .plan
                .missing_operations
                .iter()
                .map(|o| o.name())
                .collect();
            return Err(AppError::unsupported(format!(
                "the installed upstream server does not support: {}",
                names.join(", ")
            )));
        }
        if !pre.plan.blockers.is_empty() {
            return Err(AppError::usage(format!(
                "preflight failed: {}",
                pre.plan.blockers.join("; ")
            )));
        }

        let now = ports.clock.now();
        let mut deployment = DeploymentRecord {
            id: DeploymentId::generate(),
            environment: env.id.clone(),
            revision: env.revision,
            purpose: options.purpose,
            profile: scope.profile.clone(),
            organization: scope.organization.clone(),
            project: scope.project.clone(),
            zone: scope.zone.clone(),
            state: DeploymentState::Planned,
            selected_hardware: None,
            ready_attempt: None,
            public_ipv4: None,
            endpoint_base_url: None,
            failure_class: None,
            failure_message: None,
            hourly_rate: None,
            created_at: now,
            updated_at: now,
            ready_at: None,
            closed_at: None,
        };
        ports
            .catalog
            .insert_deployment(&deployment)
            .await
            .map_err(store_error)?;

        let mut summaries: Vec<AttemptSummary> = Vec::new();
        let mut saw_capacity = false;
        let mut saw_policy = false;
        let mut last_message = String::from("no hardware candidate could be used");
        let mut seq = 0u32;

        for candidate in &pre.plan.candidates {
            seq += 1;
            let skip = |outcome: String, class: FailureClass| AttemptSummary {
                seq,
                commercial_type: candidate.commercial_type.clone(),
                outcome,
                failure_class: Some(class),
                cleanup: None,
            };
            if cancel.is_cancelled() {
                self.close_without_resources(
                    &mut deployment,
                    FailureClass::Cancellation,
                    "cancelled",
                )
                .await;
                return Err(AppError::from_class(
                    FailureClass::Cancellation,
                    "cancelled; no resources remain",
                ));
            }
            if let BudgetDecision::Refused { reason } = &candidate.budget {
                saw_policy = true;
                last_message = reason.clone();
                summaries.push(skip(
                    format!("refused by policy: {reason}"),
                    FailureClass::Policy,
                ));
                continue;
            }
            if candidate.availability == Availability::NotOffered {
                last_message = format!(
                    "{} is not offered in {}",
                    candidate.commercial_type, scope.zone
                );
                summaries.push(skip(last_message.clone(), FailureClass::Incompatible));
                continue;
            }
            if let Compatibility::Incompatible(reason) = &candidate.compatibility {
                last_message = reason.clone();
                summaries.push(skip(
                    format!("skipped, proven incompatible: {reason}"),
                    FailureClass::Incompatible,
                ));
                continue;
            }

            let mut attempt = AttemptRecord {
                id: AttemptId::generate(),
                deployment: deployment.id,
                seq,
                commercial_type: candidate.commercial_type.clone(),
                state: DeploymentState::Planned,
                failure_class: None,
                failure_message: None,
                cleanup_status: CleanupStatus::NotRun,
                started_at: ports.clock.now(),
                ended_at: None,
            };
            deployment.state = DeploymentState::Planned;
            deployment.closed_at = None;
            deployment.selected_hardware = Some(candidate.commercial_type.clone());
            deployment.hourly_rate = candidate.hourly_rate.clone();
            if let Err(e) = ports.catalog.insert_attempt(&attempt).await {
                // Nothing was mutated for this attempt. Stop cleanly.
                self.close_without_resources(
                    &mut deployment,
                    FailureClass::StateWrite,
                    &e.to_string(),
                )
                .await;
                return Err(AppError::from_class(
                    FailureClass::StateWrite,
                    format!("state could not be written before provisioning: {e}"),
                ));
            }
            self.progress(
                "deploy",
                format!("attempt {seq}: {}", candidate.commercial_type),
            );

            let mut memory = AttemptMemory::default();
            let outcome = self
                .provision(
                    scope,
                    env,
                    &mut deployment,
                    &mut attempt,
                    &mut memory,
                    pre.token.as_ref(),
                    label_volumes,
                    cancel,
                )
                .await;

            let failure = match outcome {
                Ok(health) => {
                    summaries.push(AttemptSummary {
                        seq,
                        commercial_type: candidate.commercial_type.clone(),
                        outcome: "ready".to_owned(),
                        failure_class: None,
                        cleanup: None,
                    });
                    let mut warnings = pre.plan.warnings.clone();
                    if let BudgetDecision::Allowed { warnings: w } = &candidate.budget {
                        warnings.extend(w.iter().cloned());
                    }
                    if let Some(note) = &candidate.note {
                        warnings.push(format!("{}: {note}", candidate.commercial_type));
                    }
                    return Ok(DeployOutcome::Ready {
                        deployment: Box::new(DeployResult {
                            deployment,
                            reused: false,
                            attempts: summaries,
                            health,
                            warnings,
                        }),
                    });
                }
                Err(f) => f,
            };

            // --- Central compensation: the single exit for every failure ---
            self.progress(
                "deploy",
                format!(
                    "attempt {seq} failed ({}): {}; compensating",
                    failure.class, failure.message
                ),
            );
            attempt.failure_class = Some(failure.class);
            attempt.failure_message = Some(failure.message.clone());
            deployment.failure_class = Some(failure.class);
            deployment.failure_message = Some(failure.message.clone());
            let report = self
                .cleanup_attempt(scope, Some(env), &mut deployment, &mut attempt, &memory)
                .await;
            let clean = report.is_clean();
            let protected_ok = report.protected_artifacts_verified != Some(false);
            summaries.push(AttemptSummary {
                seq,
                commercial_type: candidate.commercial_type.clone(),
                outcome: format!("failed: {}", failure.message),
                failure_class: Some(failure.class),
                cleanup: Some(report.clone()),
            });
            last_message = failure.message.clone();

            if !clean {
                let kind = if report.ambiguous_ownership {
                    ErrorKind::AmbiguousOwnership
                } else {
                    ErrorKind::CleanupIncomplete
                };
                return Err(AppError::new(
                    kind,
                    format!(
                        "attempt on {} failed ({}) and cleanup is incomplete; resources may still bill",
                        candidate.commercial_type, failure.message
                    ),
                )
                .with_class(failure.class)
                .with_remaining(report.remaining.iter().map(|r| r.resource.clone()).collect())
                .with_cost_exposure(report.cost_exposure.clone())
                .with_recovery(report.recovery_command.clone().unwrap_or_default()));
            }
            if !protected_ok {
                return Err(AppError::failure(format!(
                    "attempt failed ({}) and the protected artifact could not be verified afterwards: {}",
                    failure.message,
                    report.warnings.join("; ")
                ))
                .with_class(FailureClass::Ambiguous));
            }
            // INV-2: the attempt must be Closed before anything else starts.
            if !attempt.state.allows_new_attempt() {
                return Err(AppError::new(
                    ErrorKind::CleanupIncomplete,
                    "attempt did not reach Closed; refusing to try another candidate",
                ));
            }
            match failure.class.fallback_decision() {
                FallbackDecision::TryNextCandidate => {
                    if failure.class == FailureClass::Capacity {
                        saw_capacity = true;
                    }
                    continue;
                }
                FallbackDecision::Stop | FallbackDecision::ReconcileThenStop => {
                    return Err(AppError::from_class(
                        failure.class,
                        format!(
                            "deployment stopped on {}: {} (cleanup verified)",
                            candidate.commercial_type, failure.message
                        ),
                    ));
                }
            }
        }

        // Every candidate was used up.
        let class = if saw_capacity {
            FailureClass::Capacity
        } else if saw_policy {
            FailureClass::Policy
        } else {
            FailureClass::Incompatible
        };
        self.close_without_resources(&mut deployment, class, &last_message)
            .await;
        let message = if saw_capacity {
            format!("capacity exhausted on every candidate; last: {last_message}")
        } else {
            format!("no candidate could be used: {last_message}")
        };
        Err(AppError::from_class(class, message))
    }

    /// Close a deployment that owns nothing remotely (no attempt mutated).
    async fn close_without_resources(
        &self,
        deployment: &mut DeploymentRecord,
        class: FailureClass,
        message: &str,
    ) {
        let now = self.ports.clock.now();
        deployment.state = DeploymentState::Closed;
        deployment.failure_class = Some(class);
        deployment.failure_message = Some(sanitize(message));
        deployment.updated_at = now;
        deployment.closed_at = Some(now);
        deployment.selected_hardware = None;
        if let Err(e) = self.ports.catalog.update_deployment(deployment).await {
            self.progress("state", format!("deployment close not persisted: {e}"));
        }
    }

    async fn advance(
        &self,
        deployment: &mut DeploymentRecord,
        attempt: &mut AttemptRecord,
    ) -> Result<(), Failure> {
        attempt.state = attempt
            .state
            .apply(StateEvent::Advance)
            .map_err(|e| Failure::new(FailureClass::Contract, e.to_string()))?;
        deployment.state = attempt.state;
        deployment.updated_at = self.ports.clock.now();
        self.ports
            .catalog
            .update_attempt(attempt)
            .await
            .map_err(Failure::state_write)?;
        self.ports
            .catalog
            .update_deployment(deployment)
            .await
            .map_err(Failure::state_write)?;
        self.progress("deploy", format!("phase {}", attempt.state));
        Ok(())
    }

    async fn record_resource(
        &self,
        attempt: &AttemptRecord,
        resource: &ResourceRef,
        class: ResourceClass,
    ) -> Result<(), Failure> {
        self.ports
            .catalog
            .upsert_resource(&ResourceRecord {
                attempt: attempt.id,
                resource: resource.clone(),
                class,
                status: ResourceStatus::Present,
                updated_at: self.ports.clock.now(),
            })
            .await
            .map_err(Failure::state_write)
    }

    /// Journal, run and record one mutation that returns no new resource.
    async fn unit_mutation<Fut>(
        &self,
        scope: &Scope,
        attempt: &AttemptRecord,
        kind: MutationKind,
        target: ResourceRef,
        call: Fut,
    ) -> Result<(), Failure>
    where
        Fut: Future<Output = Result<(), CloudError>>,
    {
        // The intent is durable before the (lazy) call is first polled.
        let entry = self
            .journal_intent(scope, attempt, kind, Some(target.clone()))
            .await
            .map_err(Failure::state_write)?;
        match call.await {
            Ok(()) => self
                .journal_outcome(entry, JournalStatus::Succeeded, Some(target), "ok")
                .await
                .map_err(Failure::state_write),
            Err(e) => {
                let _ = self
                    .journal_outcome(entry, Self::failed_status(&e), Some(target), &e.to_string())
                    .await;
                Err(e.into())
            }
        }
    }

    /// The LIFE-03 sequence for one attempt. Every `?` returns to
    /// `deploy_locked`, whose only reaction to `Err` is central cleanup.
    #[allow(clippy::too_many_arguments)]
    async fn provision(
        &self,
        scope: &Scope,
        env: &EnvironmentRevision,
        deployment: &mut DeploymentRecord,
        attempt: &mut AttemptRecord,
        memory: &mut AttemptMemory,
        token: Option<&SecretString>,
        label_volumes: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<HealthReport>, Failure> {
        let ports = &self.ports;
        let marker = attempt.marker();
        let startup_deadline = ports.clock.now().plus_secs(self.timeouts.startup_secs);
        let poll = self.timeouts.poll_interval_secs.max(1);

        // 1-3. Journal the intention, create from the snapshot, persist ID.
        Self::check_cancel(cancel)?;
        self.advance(deployment, attempt).await?; // Creating
        let request = CreateServerRequest {
            name: marker.resource_name(),
            tags: marker.tags(),
            commercial_type: attempt.commercial_type.clone(),
            boot: env.base.clone(),
            root_volume_gb: match env.base {
                BaseSource::Image(_) => env.root_volume_gb,
                BaseSource::Snapshot(_) => None,
            },
        };
        let entry = self
            .journal_intent(scope, attempt, MutationKind::CreateServer, None)
            .await
            .map_err(Failure::state_write)?;
        memory.create_attempted = true;
        let server = match ports.provisioner.create_server(scope, &request).await {
            Ok(s) => s,
            Err(e) => {
                let _ = self
                    .journal_outcome(entry, Self::failed_status(&e), None, &e.to_string())
                    .await;
                return Err(e.into());
            }
        };
        let server_ref = ResourceRef::server(&server.id);
        // In memory first: compensation must know the ID even if the next
        // two writes fail (LIFE-07).
        memory.remember(server_ref.clone(), ResourceClass::Disposable);
        for v in &server.volumes {
            memory.remember(ResourceRef::volume(&v.id), ResourceClass::Disposable);
        }
        self.journal_outcome(
            entry,
            JournalStatus::Succeeded,
            Some(server_ref.clone()),
            "server created",
        )
        .await
        .map_err(Failure::state_write)?;
        self.record_resource(attempt, &server_ref, ResourceClass::Disposable)
            .await?;
        if server.commercial_type != attempt.commercial_type.as_str() {
            return Err(Failure::new(
                FailureClass::Contract,
                format!(
                    "upstream created type {} instead of {}",
                    server.commercial_type, attempt.commercial_type
                ),
            ));
        }

        // 4. Discover and persist the generated boot volume.
        let mut volumes = server.volumes.clone();
        if volumes.is_empty() {
            let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), server.id.clone());
            let seen = self
                .read_retry(|| {
                    let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                    async move { inv.get_server(&sc, &id).await }
                })
                .await?;
            match seen {
                Some(s) => volumes = s.volumes,
                None => {
                    return Err(Failure::new(
                        FailureClass::Ambiguous,
                        "server disappeared right after creation",
                    ));
                }
            }
        }
        if volumes.is_empty() {
            return Err(Failure::new(
                FailureClass::Contract,
                "no boot volume could be discovered on the new server",
            ));
        }
        for (i, v) in volumes.iter().enumerate() {
            let vref = ResourceRef::volume(&v.id);
            memory.remember(vref.clone(), ResourceClass::Disposable);
            self.record_resource(attempt, &vref, ResourceClass::Disposable)
                .await?;
            // A generated volume carries no marker. Label it, so that it can
            // be found again even if every local record is lost (CAT-05).
            if label_volumes {
                let name = marker.resource_name_with(&format!("vol{i}"));
                self.unit_mutation(
                    scope,
                    attempt,
                    MutationKind::LabelVolume,
                    vref,
                    ports.provisioner.label_volume(scope, &v.id, &name),
                )
                .await?;
            }
        }

        // Explicitly retained volumes (ART-02): exclusive attachment.
        for v in &env.retained_volumes {
            Self::check_cancel(cancel)?;
            let vref = ResourceRef::volume(v);
            memory.remember(vref.clone(), ResourceClass::Retained);
            self.record_resource(attempt, &vref, ResourceClass::Retained)
                .await?;
            self.unit_mutation(
                scope,
                attempt,
                MutationKind::AttachVolume,
                vref,
                ports.provisioner.attach_volume(scope, &server.id, v),
            )
            .await?;
        }

        // 5-6. Power on and wait for running.
        Self::check_cancel(cancel)?;
        self.advance(deployment, attempt).await?; // Booting
        self.unit_mutation(
            scope,
            attempt,
            MutationKind::StartServer,
            server_ref.clone(),
            ports.provisioner.start_server(scope, &server.id),
        )
        .await?;
        loop {
            Self::check_cancel(cancel)?;
            let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), server.id.clone());
            let seen = self
                .read_retry(|| {
                    let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                    async move { inv.get_server(&sc, &id).await }
                })
                .await?;
            match seen {
                Some(s) if s.state == ServerState::Running => break,
                Some(_) => {}
                None => {
                    return Err(Failure::new(
                        FailureClass::Ambiguous,
                        "server disappeared while booting",
                    ));
                }
            }
            if ports.clock.now() >= startup_deadline {
                return Err(Failure::new(
                    FailureClass::Timeout,
                    format!(
                        "server was not running after {}s",
                        self.timeouts.startup_secs
                    ),
                ));
            }
            self.cancellable_sleep(poll, cancel).await?;
        }

        // 7. Allocate and attach a new public IP, after startup.
        Self::check_cancel(cancel)?;
        self.advance(deployment, attempt).await?; // Networking
        let entry = self
            .journal_intent(scope, attempt, MutationKind::AllocateIp, None)
            .await
            .map_err(Failure::state_write)?;
        memory.ip_allocation_attempted = true;
        let ip = match ports
            .provisioner
            .allocate_ip(scope, &marker.tags(), Some(&server.id))
            .await
        {
            Ok(ip) => ip,
            Err(e) => {
                let _ = self
                    .journal_outcome(entry, Self::failed_status(&e), None, &e.to_string())
                    .await;
                return Err(e.into());
            }
        };
        let ip_ref = ResourceRef::public_ip(&ip.id);
        memory.remember(ip_ref.clone(), ResourceClass::Disposable);
        self.journal_outcome(
            entry,
            JournalStatus::Succeeded,
            Some(ip_ref.clone()),
            "ip allocated",
        )
        .await
        .map_err(Failure::state_write)?;
        self.record_resource(attempt, &ip_ref, ResourceClass::Disposable)
            .await?;
        if ip.attached_server.as_ref() != Some(&server.id) {
            self.unit_mutation(
                scope,
                attempt,
                MutationKind::AttachIp,
                ip_ref.clone(),
                ports.provisioner.attach_ip(scope, &ip.id, &server.id),
            )
            .await?;
        }
        // Verify the attachment and read the address back from inventory.
        let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), ip.id.clone());
        let attached = self
            .read_retry(|| {
                let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                async move { inv.get_ip(&sc, &id).await }
            })
            .await?
            .ok_or_else(|| {
                Failure::new(
                    FailureClass::Ambiguous,
                    "public IP disappeared after attach",
                )
            })?;
        if attached.attached_server.as_ref() != Some(&server.id) {
            return Err(Failure::new(
                FailureClass::Network,
                "public IP is not attached to the new server",
            ));
        }
        let address: Ipv4Addr = attached
            .address
            .ok_or_else(|| Failure::new(FailureClass::Contract, "public IP has no IPv4 address"))?;

        // 8. Health and inference checks.
        Self::check_cancel(cancel)?;
        self.advance(deployment, attempt).await?; // Validating
        let base_url = env.chat_endpoint().map(|e| endpoint_base_url(e, address));
        let health = match (&env.chat, &base_url) {
            (Some(chat), Some(url))
                if env.health.models_probe || env.health.smoke_test.is_some() =>
            {
                let endpoint = InferenceEndpoint {
                    base_url: url.clone(),
                    token: token.cloned(),
                    trusted_certificate_pem: None,
                };
                Some(
                    self.wait_inference_ready(
                        &endpoint,
                        chat,
                        &env.health,
                        startup_deadline,
                        cancel,
                    )
                    .await?,
                )
            }
            _ => None,
        };

        // 9. Commit Ready.
        Self::check_cancel(cancel)?;
        let now = ports.clock.now();
        deployment.public_ipv4 = Some(address.to_string());
        deployment.endpoint_base_url = base_url;
        deployment.ready_attempt = Some(attempt.id);
        deployment.ready_at = Some(now);
        deployment.failure_class = None;
        deployment.failure_message = None;
        self.advance(deployment, attempt).await?; // Ready
        Ok(health)
    }

    /// CHAT-02 readiness: poll `/models`, then run a small bounded smoke
    /// test. Retries only on not-ready conditions; 401/403 stop at once.
    pub async fn wait_inference_ready(
        &self,
        endpoint: &InferenceEndpoint,
        chat: &ChatSpec,
        health: &HealthSpec,
        deadline: Timestamp,
        cancel: &CancellationToken,
    ) -> Result<HealthReport, Failure> {
        let ports = &self.ports;
        let poll = self.timeouts.poll_interval_secs.max(1);
        let started = ports.clock.now();
        let mut checks = Vec::new();

        if health.models_probe {
            loop {
                Self::check_cancel(cancel)?;
                let status = match ports.inference.list_models(endpoint).await {
                    Ok(models) if models.iter().any(|m| m == &chat.model) => {
                        checks.push(HealthCheck {
                            name: "models".into(),
                            ok: true,
                            detail: format!("model {} is listed", chat.model),
                        });
                        break;
                    }
                    Ok(_) => (
                        "200 but the expected model is not listed yet".to_owned(),
                        None,
                    ),
                    Err(e) => match e.kind {
                        InferenceErrorKind::NotReady | InferenceErrorKind::Timeout => {
                            (e.message.clone(), e.retry_after_secs)
                        }
                        InferenceErrorKind::Unauthorized => {
                            return Err(Failure::new(
                                FailureClass::Authentication,
                                format!(
                                    "inference endpoint rejected the credentials: {}",
                                    e.message
                                ),
                            ));
                        }
                        InferenceErrorKind::Cancelled => return Err(Failure::cancelled()),
                        _ => {
                            return Err(Failure::new(
                                FailureClass::Health,
                                format!("models probe failed: {}", e.message),
                            ));
                        }
                    },
                };
                let now = ports.clock.now();
                ports.progress.emit(ProgressEvent {
                    phase: "readiness".into(),
                    message: sanitize(&status.0),
                    elapsed_secs: Some(now.since(started)),
                });
                if now >= deadline {
                    return Err(Failure::new(
                        FailureClass::Timeout,
                        format!(
                            "inference endpoint not ready before the startup deadline: {}",
                            status.0
                        ),
                    ));
                }
                // Honour Retry-After on this safe read, bounded.
                let wait = status.1.map_or(poll, |s| s.clamp(1, 60));
                self.cancellable_sleep(wait, cancel).await?;
            }
        }

        if let Some(smoke) = &health.smoke_test {
            Self::check_cancel(cancel)?;
            let request = ChatRequest {
                model: chat.model.clone(),
                messages: vec![ChatMessage {
                    role: ChatRole::User,
                    content: smoke.prompt.clone(),
                }],
                temperature: 0.0,
                max_tokens: smoke.max_tokens,
            };
            let mut sink = SmokeSink {
                text: String::new(),
            };
            match ports
                .inference
                .chat_stream(endpoint, &request, &mut sink, cancel)
                .await
            {
                Ok(c) if !c.content.trim().is_empty() => checks.push(HealthCheck {
                    name: "smoke_test".into(),
                    ok: true,
                    detail: format!("{} characters returned", c.content.chars().count()),
                }),
                Ok(_) => {
                    return Err(Failure::new(
                        FailureClass::Health,
                        "inference smoke test returned no content",
                    ));
                }
                Err(e) => {
                    let class = match e.kind {
                        InferenceErrorKind::Unauthorized => FailureClass::Authentication,
                        InferenceErrorKind::Cancelled => FailureClass::Cancellation,
                        InferenceErrorKind::Timeout => FailureClass::Timeout,
                        _ => FailureClass::Health,
                    };
                    return Err(Failure::new(
                        class,
                        format!("inference smoke test failed: {}", e.message),
                    ));
                }
            }
        }

        Ok(HealthReport {
            checks,
            checked_at: ports.clock.now(),
        })
    }

    /// Destroy the runtime of one deployment. The explicit scope is the
    /// deployment ID (CLI-03). Returns the cleanup report; a report that is
    /// not clean is turned into an error by the caller-facing layer.
    pub async fn destroy(
        &self,
        profile: &Profile,
        deployment_id: &DeploymentId,
    ) -> AppResult<CleanupReport> {
        let ports = &self.ports;
        let mut deployment = ports
            .catalog
            .get_deployment(deployment_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::usage(format!("deployment {deployment_id} is not known")))?;
        if deployment.profile != profile.name || deployment.project != profile.project {
            return Err(AppError::usage(format!(
                "deployment {deployment_id} belongs to profile {} and another project scope",
                deployment.profile
            )));
        }
        let scope = profile.scope_in(&deployment.zone);
        let key = LeaseKey {
            profile: scope.profile.clone(),
            project: scope.project.clone(),
            environment: deployment.environment.clone(),
        };
        let lease = ports
            .locks
            .acquire(&key, self.lease_ttl_secs)
            .await
            .map_err(lock_error)?;
        let result = self.destroy_locked(&scope, &mut deployment).await;
        if let Err(e) = lease.release().await {
            self.progress("lock", format!("lease release failed: {e}"));
        }
        result
    }

    async fn destroy_locked(
        &self,
        scope: &Scope,
        deployment: &mut DeploymentRecord,
    ) -> AppResult<CleanupReport> {
        let ports = &self.ports;
        let env = ports
            .catalog
            .get_environment_revision(&deployment.environment, deployment.revision)
            .await
            .map_err(store_error)?;
        let attempts = ports
            .catalog
            .list_attempts(&deployment.id)
            .await
            .map_err(store_error)?;
        let mut last: Option<CleanupReport> = None;
        for mut attempt in attempts {
            if attempt.state == DeploymentState::Closed {
                continue;
            }
            let report = self
                .cleanup_attempt(
                    scope,
                    env.as_ref(),
                    deployment,
                    &mut attempt,
                    &AttemptMemory::default(),
                )
                .await;
            let clean = report.is_clean();
            last = Some(report);
            if !clean {
                break;
            }
        }
        match last {
            Some(report) => Ok(report),
            None => Err(AppError::usage(format!(
                "deployment {} is already closed; nothing to destroy",
                deployment.id
            ))),
        }
    }
}

pub(crate) fn store_error(e: StoreError) -> AppError {
    AppError::from_class(FailureClass::StateWrite, e.to_string())
}

pub(crate) fn lock_error(e: LockError) -> AppError {
    match e {
        LockError::Busy { .. } => AppError::new(ErrorKind::Busy, e.to_string()),
        LockError::Failure(_) => AppError::failure(e.to_string()),
    }
}

/// Turn a cleanup report that is not clean into the stable error.
pub fn cleanup_error(report: &CleanupReport) -> AppError {
    let kind = if report.ambiguous_ownership {
        ErrorKind::AmbiguousOwnership
    } else {
        ErrorKind::CleanupIncomplete
    };
    AppError::new(
        kind,
        format!(
            "cleanup of deployment {} is incomplete; resources may still bill",
            report.deployment
        ),
    )
    .with_remaining(
        report
            .remaining
            .iter()
            .map(|r| r.resource.clone())
            .collect(),
    )
    .with_cost_exposure(report.cost_exposure.clone())
    .with_recovery(report.recovery_command.clone().unwrap_or_default())
}

use std::future::Future;

#[cfg(test)]
mod architecture_tests {
    use super::same_architecture;

    #[test]
    fn spellings_of_one_architecture_are_the_same() {
        assert!(same_architecture("x86_64", "x64"));
        assert!(same_architecture("amd64", "X86_64"));
        assert!(same_architecture("aarch64", "arm64"));
        assert!(!same_architecture("x86_64", "arm64"));
        assert!(!same_architecture("x64", "aarch64"));
    }
}
