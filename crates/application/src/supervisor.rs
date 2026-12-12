//! The supervisor (design v2, section 7): the control loop that enforces
//! budgets, leases and idle timeouts while it runs.
//!
//! One tick, under a global lease: reconcile in observe mode, expire
//! reservations, evaluate every budget policy, apply the actions each
//! policy lists for the level it reached (most specific scope first), then
//! suspend instances whose lease ran out, that ran past `max_runtime_secs`
//! or that are idle past their service's `idle_timeout_secs`.
//!
//! What it never does: delete a retained snapshot, a volume kept by policy,
//! a registered artifact or anything foreign; act on an `unknown` idle
//! state; clean a foreign or ambiguous resource. Reconciliation only
//! observes here. `release_runtime` runs only where a policy lists it, and
//! it snapshots before it destroys.
//!
//! Enforcement exists only while ticks happen. The persisted
//! [`SupervisorStatus`] says so in plain words.

use crate::budget::{BudgetEngine, BudgetSettings, PolicyEvaluation};
use crate::config::{AppConfig, Profile};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::lifecycle::Lifecycle;
use crate::lifecycle::deploy::{lock_error, store_error};
use crate::lifecycle::reconcile::ReconcileMode;
use crate::ports::{AuditEntry, Lease, LeaseKey, LockError, Ports, ProgressEvent, ServerState};
use crate::records::DeploymentRecord;
use crate::redact::sanitize;
use crate::service::{IdleState, InstanceFilter, InterruptedInstance, Services};
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use tokio_util::sync::CancellationToken;

pub const SUPERVISOR_STATUS_KIND: &str = "supervisor.status";
/// One document per notification already sent for a (policy, window,
/// level), so a level is announced once per window, not once per tick.
pub const SUPERVISOR_NOTICE_KIND: &str = "supervisor.notice";
pub const SUPERVISOR_ACTOR: &str = "supervisor";
const STATUS_KEY: &str = "global";

const TICK_LEASE_TTL_SECS: u64 = 600;
/// Without a loop interval on record, a tick older than this is stale.
pub const DEFAULT_STALE_SECS: u64 = 900;
const MIN_INTERVAL_SECS: u64 = 5;
const MAX_BACKOFF_SECS: u64 = 3600;
const MAX_DETAIL_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    /// Dry run: this would be done.
    Planned,
    Applied,
    Failed,
    /// Nothing to do at tick time, or deliberately not acted on.
    Reported,
}

/// One thing the supervisor did, would do, or decided not to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRecord {
    /// `notify`, `reject_new`, `cheaper_hardware`, `suspend_idle`,
    /// `reduce_concurrency`, `stop_running`, `release_runtime`,
    /// `lease_expired`, `idle_timeout`, `max_runtime`.
    pub action: String,
    /// A service instance, a deployment, or a budget scope.
    pub target: String,
    pub reason: String,
    pub outcome: ActionOutcome,
    /// Sanitized result or error.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyReport {
    pub policy: String,
    pub scope: BudgetScope,
    pub level: ThresholdLevel,
    pub messages: Vec<String>,
    /// Dry run only.
    pub planned: Vec<ActionRecord>,
    pub applied: Vec<ActionRecord>,
    pub failed: Vec<ActionRecord>,
    /// Actions with nothing to do at tick time (`reject_new`,
    /// `cheaper_hardware`), and things deliberately left alone.
    pub reported: Vec<ActionRecord>,
}

impl PolicyReport {
    fn push(&mut self, record: ActionRecord) {
        match record.outcome {
            ActionOutcome::Planned => self.planned.push(record),
            ActionOutcome::Applied => self.applied.push(record),
            ActionOutcome::Failed => self.failed.push(record),
            ActionOutcome::Reported => self.reported.push(record),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReconcileSummary {
    /// False when reconciliation could not run; see `errors` of the report.
    pub ran: bool,
    pub ready: u32,
    /// Cleanup that is still unresolved. Blocks provisioning (INV-2).
    pub unresolved: Vec<String>,
    pub ambiguous: Vec<String>,
    /// Marked resources without a local record. Never cleaned here.
    pub possible_orphans: Vec<ResourceRef>,
    pub notes: Vec<String>,
    /// Service instances a crashed process left in a transitional state.
    pub interrupted: Vec<InterruptedInstance>,
    /// Commands that continue the recovery.
    pub recovery: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorReport {
    pub at: Timestamp,
    pub dry_run: bool,
    pub profile: String,
    pub reconcile: ReconcileSummary,
    /// Reservations that had expired and were dropped (dry run: would be).
    pub reservations_expired: u32,
    pub policies: Vec<PolicyReport>,
    pub lease_expirations: Vec<ActionRecord>,
    pub idle_suspensions: Vec<ActionRecord>,
    /// `max_runtime_secs` enforcement.
    pub runtime_limits: Vec<ActionRecord>,
    /// Instances whose idle state is unknown. Never suspended for it.
    pub idle_unknown: Vec<ActionRecord>,
    pub notifications_written: u32,
    pub errors: Vec<String>,
    /// When the next tick is due. `None` for a single tick.
    pub next_due: Option<Timestamp>,
}

impl SupervisorReport {
    fn all_records(&self) -> impl Iterator<Item = &ActionRecord> {
        self.policies
            .iter()
            .flat_map(|p| p.planned.iter().chain(&p.applied).chain(&p.failed))
            .chain(&self.lease_expirations)
            .chain(&self.idle_suspensions)
            .chain(&self.runtime_limits)
    }

    pub fn count(&self, outcome: ActionOutcome) -> usize {
        self.all_records().filter(|r| r.outcome == outcome).count()
    }
}

/// Whether enforcement is running. Persisted as a document.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SupervisorStatus {
    /// Last enforcing tick (dry runs are not counted).
    pub last_tick_at: Option<Timestamp>,
    /// Last enforcing tick that finished without an error.
    pub last_success_at: Option<Timestamp>,
    pub last_error: Option<String>,
    pub last_dry_run_at: Option<Timestamp>,
    /// Enforcing ticks so far.
    pub ticks: u64,
    /// Set while a `supervisor run` loop holds the lease.
    pub running_pid: Option<u32>,
    pub running_host: Option<String>,
    pub interval_secs: Option<u64>,
    pub next_due: Option<Timestamp>,
    /// True when no tick ran recently: budgets, leases and idle timeouts
    /// are NOT being enforced.
    pub stale: bool,
    /// The same, in plain words.
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredStatus {
    #[serde(default)]
    last_tick_at: Option<Timestamp>,
    #[serde(default)]
    last_success_at: Option<Timestamp>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    last_dry_run_at: Option<Timestamp>,
    #[serde(default)]
    ticks: u64,
    #[serde(default)]
    loop_owner: Option<String>,
    #[serde(default)]
    loop_interval_secs: Option<u64>,
    #[serde(default)]
    loop_seen_at: Option<Timestamp>,
    #[serde(default)]
    next_due: Option<Timestamp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Notice {
    at: Timestamp,
    expires_at: Timestamp,
}

/// Result of [`Supervisor::run_loop`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopSummary {
    pub ticks: u64,
    pub failed_ticks: u64,
    pub stopped_at: Timestamp,
}

#[derive(Clone)]
pub struct Supervisor {
    ports: Ports,
    config: AppConfig,
    lifecycle: Lifecycle,
    services: Services,
    /// `<hostname>:<pid>` of this process.
    owner: String,
}

fn bounded(text: &str) -> String {
    sanitize(text).chars().take(MAX_DETAIL_CHARS).collect()
}

fn specificity(scope: &BudgetScope) -> u8 {
    match scope {
        BudgetScope::Deployment(_) => 0,
        BudgetScope::Service(_) => 1,
        BudgetScope::Agent(_) => 2,
        BudgetScope::Project => 3,
        BudgetScope::Account => 4,
    }
}

fn last_used(i: &ServiceInstance) -> Timestamp {
    i.last_used_at.or(i.ready_at).unwrap_or(i.created_at)
}

/// The scope a notification about one instance is filed under: its agent,
/// or else its service.
fn instance_scope(i: &ServiceInstance) -> BudgetScope {
    i.agent
        .as_deref()
        .and_then(|a| BudgetScope::agent(a).ok())
        .or_else(|| BudgetScope::service(&i.service_name).ok())
        .unwrap_or(BudgetScope::Project)
}

fn ago(secs: u64) -> String {
    match secs {
        0..=119 => format!("{secs} seconds ago"),
        120..=7199 => format!("{} minutes ago", secs / 60),
        _ => format!("{} hours ago", secs / 3600),
    }
}

/// State of one tick.
struct Tick<'a> {
    sup: &'a Supervisor,
    engine: BudgetEngine,
    dry_run: bool,
    now: Timestamp,
    /// Instances suspended (or planned to be) in this tick.
    handled: BTreeSet<ServiceInstanceId>,
    released: BTreeSet<ServiceInstanceId>,
    stopped: BTreeSet<DeploymentId>,
    idle: BTreeMap<ServiceInstanceId, IdleState>,
    notifications: u32,
    errors: Vec<String>,
}

impl Tick<'_> {
    async fn idle_of(&mut self, i: &ServiceInstance) -> IdleState {
        if let Some(known) = self.idle.get(&i.id) {
            return known.clone();
        }
        let state = match self
            .sup
            .services
            .idle_state(&i.id.to_string(), self.now)
            .await
        {
            Ok(state) => state,
            Err(e) => IdleState::Unknown {
                why: bounded(&e.message),
            },
        };
        self.idle.insert(i.id, state.clone());
        state
    }

    async fn audit(
        &mut self,
        action: &str,
        subject: &str,
        decision: &str,
        detail: serde_json::Value,
    ) {
        let entry = AuditEntry::new(
            self.sup.ports.clock.now(),
            SUPERVISOR_ACTOR,
            &format!("supervisor.{action}"),
            subject,
            decision,
        )
        .with_detail(&detail);
        if let Err(e) = self.sup.ports.catalog.append_audit(&entry).await {
            self.errors.push(bounded(&format!(
                "audit entry for supervisor.{action} was not written: {e}"
            )));
        }
    }

    async fn notify(
        &mut self,
        scope: &BudgetScope,
        severity: Severity,
        message: &str,
        action: Option<BudgetAction>,
    ) {
        match self.engine.notify(scope, severity, message, action).await {
            Ok(_) => self.notifications += 1,
            Err(e) => self.errors.push(bounded(&format!(
                "a notification was not written: {}",
                e.message
            ))),
        }
    }

    /// True the first time `key` is seen before `expires_at`. Dry run:
    /// answers without recording.
    async fn first_notice(&mut self, key: &str, expires_at: Timestamp) -> bool {
        let catalog = &self.sup.ports.catalog;
        let seen = catalog
            .get_document(SUPERVISOR_NOTICE_KIND, key)
            .await
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str::<Notice>(&json).ok())
            .is_some_and(|n| self.now < n.expires_at);
        if seen {
            return false;
        }
        if !self.dry_run {
            let notice = Notice {
                at: self.now,
                expires_at,
            };
            if let Ok(json) = serde_json::to_string(&notice) {
                let _ = catalog
                    .put_document(SUPERVISOR_NOTICE_KIND, key, &json, self.now)
                    .await;
            }
        }
        true
    }

    /// Record the result of one action: audit, notification, report.
    async fn settle(
        &mut self,
        action: &str,
        budget_action: Option<BudgetAction>,
        target: &str,
        scope: &BudgetScope,
        reason: &str,
        result: AppResult<String>,
    ) -> ActionRecord {
        let (outcome, detail) = match result {
            Ok(detail) => (ActionOutcome::Applied, detail),
            Err(e) => (ActionOutcome::Failed, bounded(&e.message)),
        };
        let failed = outcome == ActionOutcome::Failed;
        self.audit(
            action,
            target,
            if failed { "failed" } else { "done" },
            serde_json::json!({ "reason": bounded(reason), "scope": scope, "detail": detail }),
        )
        .await;
        if failed {
            self.errors
                .push(format!("{action} of {target} failed: {detail}"));
            // A failing action repeats every tick; its notification does not.
            let key = format!("failed|{action}|{target}");
            let day_end = BudgetWindow::Day
                .end(self.now)
                .unwrap_or(self.now.plus_secs(86_400));
            if self.first_notice(&key, day_end).await {
                self.notify(
                    scope,
                    Severity::Critical,
                    &format!(
                        "supervisor could not apply {action} to {target}: {detail} ({reason})"
                    ),
                    budget_action,
                )
                .await;
            }
        } else {
            self.notify(
                scope,
                Severity::Warning,
                &format!("supervisor applied {action} to {target}: {reason}"),
                budget_action,
            )
            .await;
        }
        ActionRecord {
            action: action.to_owned(),
            target: target.to_owned(),
            reason: reason.to_owned(),
            outcome,
            detail: Some(detail),
        }
    }

    fn planned(action: &str, target: &str, reason: &str) -> ActionRecord {
        ActionRecord {
            action: action.to_owned(),
            target: target.to_owned(),
            reason: reason.to_owned(),
            outcome: ActionOutcome::Planned,
            detail: None,
        }
    }

    fn reported(action: &str, target: &str, reason: &str) -> ActionRecord {
        ActionRecord {
            action: action.to_owned(),
            target: target.to_owned(),
            reason: reason.to_owned(),
            outcome: ActionOutcome::Reported,
            detail: None,
        }
    }

    /// Suspend one `ready` instance in its own suspend mode. `None`: it
    /// was already handled in this tick.
    async fn suspend(
        &mut self,
        action: &str,
        budget_action: Option<BudgetAction>,
        i: &ServiceInstance,
        scope: &BudgetScope,
        reason: &str,
    ) -> Option<ActionRecord> {
        if !self.handled.insert(i.id) {
            return None;
        }
        let target = i.id.to_string();
        if self.dry_run {
            return Some(Self::planned(action, &target, reason));
        }
        let result = self
            .sup
            .services
            .suspend(&target, reason, Some(SUPERVISOR_ACTOR))
            .await
            .map(|r| {
                format!(
                    "suspended in {} mode; still billing: {}",
                    r.mode.as_str(),
                    if r.residual.is_empty() {
                        "nothing known".to_owned()
                    } else {
                        r.residual.join("; ")
                    }
                )
            });
        Some(
            self.settle(action, budget_action, &target, scope, reason, result)
                .await,
        )
    }

    /// Apply the actions a policy lists for the level it reached.
    async fn apply_policy(
        &mut self,
        policy: &BudgetPolicy,
        evaluation: &PolicyEvaluation,
        instances: &[ServiceInstance],
        deployments: &[DeploymentRecord],
    ) -> PolicyReport {
        let assessment = &evaluation.assessment;
        let mut report = PolicyReport {
            policy: policy.name.clone(),
            scope: policy.scope.clone(),
            level: assessment.level,
            messages: assessment.messages.clone(),
            planned: Vec::new(),
            applied: Vec::new(),
            failed: Vec::new(),
            reported: Vec::new(),
        };
        if assessment.level == ThresholdLevel::Ok {
            return report;
        }
        let scope_text = policy.scope.to_string();
        let in_scope: Vec<&ServiceInstance> = instances
            .iter()
            .filter(|i| self.engine.covers_instance(&policy.scope, i))
            .collect();
        // A fixed order, whatever order the policy lists them in: tell
        // first, then the mildest change, then the strongest.
        for action in BudgetAction::ALL {
            if !assessment.actions.contains(&action) {
                continue;
            }
            match action {
                BudgetAction::Notify => {
                    self.notify_level(policy, evaluation, &mut report).await;
                }
                BudgetAction::RejectNew => report.push(Self::reported(
                    "reject_new",
                    &scope_text,
                    "nothing to do at tick time: the spend gate already rejects new spend in this scope",
                )),
                BudgetAction::CheaperHardware => report.push(Self::reported(
                    "cheaper_hardware",
                    &scope_text,
                    "applies when a service is deployed; running instances are not changed",
                )),
                BudgetAction::SuspendIdle => {
                    for i in &in_scope {
                        if i.state != ServiceState::Ready || self.handled.contains(&i.id) {
                            continue;
                        }
                        match self.idle_of(i).await {
                            IdleState::Idle { since } => {
                                let reason = format!(
                                    "budget {} ({scope_text}) is at {}; the instance is idle since {since}",
                                    policy.name,
                                    assessment.level.as_str()
                                );
                                if let Some(r) = self
                                    .suspend("suspend_idle", Some(action), i, &policy.scope, &reason)
                                    .await
                                {
                                    report.push(r);
                                }
                            }
                            IdleState::Active => {}
                            IdleState::Unknown { why } => report.push(Self::reported(
                                "suspend_idle",
                                &i.id.to_string(),
                                &format!("idle state unknown, not suspended: {why}"),
                            )),
                        }
                    }
                }
                BudgetAction::ReduceConcurrency => {
                    self.reduce_concurrency(policy, &in_scope, &mut report).await;
                }
                BudgetAction::StopRunning => {
                    let reason = format!(
                        "budget {} ({scope_text}) is at {}",
                        policy.name,
                        assessment.level.as_str()
                    );
                    for i in &in_scope {
                        if i.state != ServiceState::Ready {
                            continue;
                        }
                        if let Some(r) = self
                            .suspend("stop_running", Some(action), i, &policy.scope, &reason)
                            .await
                        {
                            report.push(r);
                        }
                    }
                    self.stop_deployments(policy, instances, deployments, &reason, &mut report)
                        .await;
                }
                BudgetAction::ReleaseRuntime => {
                    self.release_runtimes(policy, &in_scope, &mut report).await;
                }
            }
        }
        report
    }

    /// `notify`: once per (policy, window, level) per window.
    async fn notify_level(
        &mut self,
        policy: &BudgetPolicy,
        evaluation: &PolicyEvaluation,
        report: &mut PolicyReport,
    ) {
        let assessment = &evaluation.assessment;
        let level = assessment.level;
        // The windows that carry the level. A level reached without a
        // monetary limit (concurrency) is announced once per day.
        let mut windows: Vec<BudgetWindow> = assessment
            .limits
            .iter()
            .filter(|l| l.level == level)
            .map(|l| l.window)
            .collect();
        if windows.is_empty() {
            windows.push(BudgetWindow::Day);
        }
        let mut fresh = false;
        for window in windows {
            let start = window.start(self.now).map_or(0, Timestamp::seconds);
            let end = window
                .end(self.now)
                .unwrap_or(self.now.plus_secs(30 * 86_400));
            let key = format!("{}|{}|{}|{start}", policy.scope, window, level.as_str());
            if self.first_notice(&key, end).await {
                fresh = true;
            }
        }
        let scope_text = policy.scope.to_string();
        if !fresh {
            report.push(Self::reported(
                "notify",
                &scope_text,
                "already notified for this level in this window",
            ));
            return;
        }
        let message = if assessment.messages.is_empty() {
            format!(
                "budget {} ({scope_text}) reached {}",
                policy.name,
                level.as_str()
            )
        } else {
            format!(
                "budget {} ({scope_text}) reached {}: {}",
                policy.name,
                level.as_str(),
                assessment.messages.join("; ")
            )
        };
        if self.dry_run {
            report.push(Self::planned("notify", &scope_text, &message));
            return;
        }
        let severity = match level {
            ThresholdLevel::Ok | ThresholdLevel::Warn => Severity::Info,
            ThresholdLevel::Throttle => Severity::Warning,
            ThresholdLevel::HardStop => Severity::Critical,
        };
        let before = self.notifications;
        self.notify(
            &policy.scope,
            severity,
            &message,
            Some(BudgetAction::Notify),
        )
        .await;
        let written = self.notifications > before;
        self.audit(
            "notify",
            &scope_text,
            if written { "done" } else { "failed" },
            serde_json::json!({ "level": level.as_str(), "policy": policy.name }),
        )
        .await;
        report.push(ActionRecord {
            action: "notify".to_owned(),
            target: scope_text,
            reason: message,
            outcome: if written {
                ActionOutcome::Applied
            } else {
                ActionOutcome::Failed
            },
            detail: None,
        });
    }

    /// Suspend the instances above `max_instances`: idle ones first, then
    /// the least recently used.
    async fn reduce_concurrency(
        &mut self,
        policy: &BudgetPolicy,
        in_scope: &[&ServiceInstance],
        report: &mut PolicyReport,
    ) {
        let scope_text = policy.scope.to_string();
        let Some(max) = policy.max_instances() else {
            report.push(Self::reported(
                "reduce_concurrency",
                &scope_text,
                "the policy sets no max_instances",
            ));
            return;
        };
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        let running: Vec<&ServiceInstance> = in_scope
            .iter()
            .copied()
            .filter(|i| i.state.uses_compute() && !self.handled.contains(&i.id))
            .collect();
        if running.len() <= max {
            return;
        }
        let surplus = running.len() - max;
        let mut ranked = Vec::new();
        for i in running {
            if i.state != ServiceState::Ready {
                continue;
            }
            let idle = matches!(self.idle_of(i).await, IdleState::Idle { .. });
            ranked.push((!idle, last_used(i), i));
        }
        ranked.sort_by_key(|(busy, used, i)| (*busy, *used, i.id));
        for (busy, _, i) in ranked.into_iter().take(surplus) {
            let reason = format!(
                "budget {} ({scope_text}) allows {max} instance(s); this one is {}",
                policy.name,
                if busy {
                    "the least recently used"
                } else {
                    "idle"
                }
            );
            if let Some(r) = self
                .suspend(
                    "reduce_concurrency",
                    Some(BudgetAction::ReduceConcurrency),
                    i,
                    &policy.scope,
                    &reason,
                )
                .await
            {
                report.push(r);
            }
        }
    }

    /// Hard stop for plain environment deployments (no service instance):
    /// stop the server through the lifecycle. Volume and IP stay.
    async fn stop_deployments(
        &mut self,
        policy: &BudgetPolicy,
        instances: &[ServiceInstance],
        deployments: &[DeploymentRecord],
        reason: &str,
        report: &mut PolicyReport,
    ) {
        for d in deployments {
            if d.state != DeploymentState::Ready
                || instances.iter().any(|i| i.owns_deployment(&d.id))
                || !self.engine.covers_deployment(&policy.scope, d, None)
                || self.stopped.contains(&d.id)
            {
                continue;
            }
            let target = format!("deployment {}", d.id);
            let profile: Profile = match self.sup.config.profile(Some(d.profile.as_str())) {
                Ok(p) => p.clone(),
                Err(e) => {
                    report.push(Self::reported(
                        "stop_running",
                        &target,
                        &bounded(&e.message),
                    ));
                    continue;
                }
            };
            match self.sup.lifecycle.runtime_state(&profile, &d.id).await {
                Ok(Some(ServerState::Running)) => {}
                Ok(_) => continue,
                Err(e) => {
                    report.push(Self::reported(
                        "stop_running",
                        &target,
                        &format!(
                            "the server state could not be read: {}",
                            bounded(&e.message)
                        ),
                    ));
                    continue;
                }
            }
            self.stopped.insert(d.id);
            if self.dry_run {
                report.push(Self::planned("stop_running", &target, reason));
                continue;
            }
            let result = self
                .sup
                .lifecycle
                .suspend_runtime(&profile, &d.id)
                .await
                .map(|change| {
                    format!(
                        "server {} stopped; {} resource(s) still bill",
                        change.server,
                        change.residual.len()
                    )
                });
            let record = self
                .settle(
                    "stop_running",
                    Some(BudgetAction::StopRunning),
                    &target,
                    &policy.scope,
                    reason,
                    result,
                )
                .await;
            report.push(record);
        }
    }

    /// `release_runtime`: snapshot, then destroy the runtime of suspended
    /// and idle instances. Only called when the policy lists the action.
    async fn release_runtimes(
        &mut self,
        policy: &BudgetPolicy,
        in_scope: &[&ServiceInstance],
        report: &mut PolicyReport,
    ) {
        let scope_text = policy.scope.to_string();
        for seen in in_scope {
            if self.released.contains(&seen.id) {
                continue;
            }
            // Earlier actions of this tick may have suspended it.
            let current = if self.dry_run {
                (*seen).clone()
            } else {
                match self
                    .sup
                    .services
                    .list(&InstanceFilter::default())
                    .await
                    .ok()
                    .and_then(|all| all.into_iter().find(|i| i.id == seen.id))
                {
                    Some(i) => i,
                    None => continue,
                }
            };
            let suspended_in_place =
                current.state == ServiceState::Suspended && current.deployment.is_some();
            let about_to_be = self.dry_run
                && current.state == ServiceState::Ready
                && self.handled.contains(&current.id);
            let idle_ready = current.state == ServiceState::Ready
                && !about_to_be
                && matches!(self.idle_of(&current).await, IdleState::Idle { .. });
            if !(suspended_in_place || about_to_be || idle_ready) {
                continue;
            }
            self.released.insert(current.id);
            self.handled.insert(current.id);
            let target = current.id.to_string();
            let reason = format!(
                "budget {} ({scope_text}) lists release_runtime at {}: the runtime is snapshotted, then destroyed; the snapshot is kept",
                policy.name,
                report.level.as_str()
            );
            if self.dry_run {
                report.push(Self::planned("release_runtime", &target, &reason));
                continue;
            }
            let result = self
                .sup
                .services
                .release_instance(&target, &reason, Some(SUPERVISOR_ACTOR))
                .await
                .map(|r| match r.artifact {
                    Some(a) => format!(
                        "runtime destroyed; snapshot {a} is retained and bills as snapshot storage"
                    ),
                    None => "runtime destroyed".to_owned(),
                });
            let record = self
                .settle(
                    "release_runtime",
                    Some(BudgetAction::ReleaseRuntime),
                    &target,
                    &policy.scope,
                    &reason,
                    result,
                )
                .await;
            report.push(record);
        }
    }
}

impl Supervisor {
    pub fn new(
        ports: Ports,
        config: AppConfig,
        lifecycle: Lifecycle,
        services: Services,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            ports,
            config,
            lifecycle,
            services,
            owner: owner.into(),
        }
    }

    fn lease_key() -> AppResult<LeaseKey> {
        let bad = |e: IdError| AppError::failure(e.to_string());
        Ok(LeaseKey {
            profile: ProfileName::new("supervisor").map_err(bad)?,
            project: ProjectId::new("global").map_err(bad)?,
            environment: EnvironmentId::new("supervisor").map_err(bad)?,
        })
    }

    async fn acquire(&self, ttl_secs: u64) -> AppResult<Box<dyn Lease>> {
        match self.ports.locks.acquire(&Self::lease_key()?, ttl_secs).await {
            Ok(lease) => Ok(lease),
            Err(LockError::Busy { holder, until, .. }) => Err(AppError::new(
                ErrorKind::Busy,
                format!(
                    "another supervisor tick or loop holds the supervisor lease ({holder}, until {until}); nothing was done"
                ),
            )
            .with_recovery("scaleway-client supervisor status")),
            Err(e) => Err(lock_error(e)),
        }
    }

    fn engine(&self, profile: &Profile) -> BudgetEngine {
        BudgetEngine::new(
            self.ports.clone(),
            BudgetSettings {
                scope: Some(profile.scope()),
                stale_after_secs: self.config.stale_after_secs,
                storage: self.config.storage.clone(),
                ..Default::default()
            },
        )
    }

    // --- status -----------------------------------------------------------------------

    async fn stored(&self) -> AppResult<StoredStatus> {
        Ok(self
            .ports
            .catalog
            .get_document(SUPERVISOR_STATUS_KIND, STATUS_KEY)
            .await
            .map_err(store_error)?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default())
    }

    async fn store(&self, status: &StoredStatus) -> AppResult<()> {
        let json = serde_json::to_string(status).map_err(|e| AppError::failure(e.to_string()))?;
        self.ports
            .catalog
            .put_document(
                SUPERVISOR_STATUS_KIND,
                STATUS_KEY,
                &json,
                self.ports.clock.now(),
            )
            .await
            .map_err(store_error)
    }

    /// Whether enforcement is running, in plain words.
    pub async fn status(&self, now: Timestamp) -> AppResult<SupervisorStatus> {
        let stored = self.stored().await?;
        let window = stored
            .loop_interval_secs
            .map_or(DEFAULT_STALE_SECS, |i| i.saturating_mul(2).max(60));
        let loop_alive = stored
            .loop_seen_at
            .is_some_and(|seen| now.since(seen) <= window)
            && stored.loop_owner.is_some();
        let stale = stored
            .last_tick_at
            .is_none_or(|last| now.since(last) > window);
        let (running_host, running_pid) = match (&stored.loop_owner, loop_alive) {
            (Some(owner), true) => {
                let mut parts = owner.rsplitn(2, ':');
                let pid = parts.next().and_then(|p| p.parse::<u32>().ok());
                (parts.next().map(str::to_owned), pid)
            }
            _ => (None, None),
        };
        let last = match stored.last_tick_at {
            None => "never".to_owned(),
            Some(at) => ago(now.since(at)),
        };
        let message = if stale {
            format!(
                "budgets are only enforced while the supervisor runs; it is NOT running now (last tick: {last}). Start it with: scaleway-client supervisor run"
            )
        } else if loop_alive {
            format!("the supervisor loop is running (last tick: {last})")
        } else {
            format!(
                "budgets are only enforced while the supervisor runs; no loop is running, the last single tick was {last}"
            )
        };
        Ok(SupervisorStatus {
            last_tick_at: stored.last_tick_at,
            last_success_at: stored.last_success_at,
            last_error: stored.last_error,
            last_dry_run_at: stored.last_dry_run_at,
            ticks: stored.ticks,
            running_pid,
            running_host,
            interval_secs: stored.loop_interval_secs.filter(|_| loop_alive),
            next_due: stored.next_due.filter(|_| loop_alive),
            stale,
            message,
        })
    }

    async fn record_tick(
        &self,
        now: Timestamp,
        dry_run: bool,
        interval: Option<u64>,
        outcome: &AppResult<SupervisorReport>,
    ) {
        let Ok(mut stored) = self.stored().await else {
            return;
        };
        if dry_run {
            stored.last_dry_run_at = Some(now);
        } else {
            stored.last_tick_at = Some(now);
            stored.ticks = stored.ticks.saturating_add(1);
            match outcome {
                Ok(report) if report.errors.is_empty() => {
                    stored.last_success_at = Some(now);
                    stored.last_error = None;
                }
                Ok(report) => {
                    stored.last_error = Some(bounded(&report.errors.join("; ")));
                }
                Err(e) => stored.last_error = Some(bounded(&e.message)),
            }
            if let Some(interval) = interval {
                stored.loop_owner = Some(self.owner.clone());
                stored.loop_interval_secs = Some(interval);
                stored.loop_seen_at = Some(now);
                stored.next_due = Some(now.plus_secs(interval));
            }
        }
        let _ = self.store(&stored).await;
    }

    // --- one tick ---------------------------------------------------------------------

    /// One pass. A second concurrent tick gets `Busy` and does nothing.
    /// `dry_run` only reports what would be done; it changes nothing in
    /// the cloud and writes only the status document.
    pub async fn tick(
        &self,
        profile: Option<&str>,
        dry_run: bool,
        now: Timestamp,
    ) -> AppResult<SupervisorReport> {
        let lease = self.acquire(TICK_LEASE_TTL_SECS).await?;
        let result = self
            .tick_locked(profile, dry_run, now, None, lease.as_ref())
            .await;
        let _ = lease.release().await;
        result
    }

    async fn tick_locked(
        &self,
        profile: Option<&str>,
        dry_run: bool,
        now: Timestamp,
        interval: Option<u64>,
        lease: &dyn Lease,
    ) -> AppResult<SupervisorReport> {
        let result = self.run_tick(profile, dry_run, now, interval, lease).await;
        self.record_tick(now, dry_run, interval, &result).await;
        result
    }

    async fn run_tick(
        &self,
        profile: Option<&str>,
        dry_run: bool,
        now: Timestamp,
        interval: Option<u64>,
        lease: &dyn Lease,
    ) -> AppResult<SupervisorReport> {
        let profile = self.config.profile(profile)?.clone();
        let mut tick = Tick {
            sup: self,
            engine: self.engine(&profile),
            dry_run,
            now,
            handled: BTreeSet::new(),
            released: BTreeSet::new(),
            stopped: BTreeSet::new(),
            idle: BTreeMap::new(),
            notifications: 0,
            errors: Vec::new(),
        };
        let mut report = SupervisorReport {
            at: now,
            dry_run,
            profile: profile.name.to_string(),
            reconcile: ReconcileSummary::default(),
            reservations_expired: 0,
            policies: Vec::new(),
            lease_expirations: Vec::new(),
            idle_suspensions: Vec::new(),
            runtime_limits: Vec::new(),
            idle_unknown: Vec::new(),
            notifications_written: 0,
            errors: Vec::new(),
            next_due: interval.map(|i| now.plus_secs(i)),
        };

        // Old notice markers are dropped once their window is over.
        if !dry_run
            && let Ok(notices) = self
                .ports
                .catalog
                .list_documents(SUPERVISOR_NOTICE_KIND)
                .await
        {
            for (key, json) in notices {
                let expired =
                    serde_json::from_str::<Notice>(&json).map_or(true, |n| now >= n.expires_at);
                if expired {
                    let _ = self
                        .ports
                        .catalog
                        .delete_document(SUPERVISOR_NOTICE_KIND, &key)
                        .await;
                }
            }
        }

        // 1. Reconcile, observing only. Nothing foreign or ambiguous is
        //    cleaned here; findings are reported with what to run.
        match self
            .lifecycle
            .reconcile(&profile.scope(), ReconcileMode::Observe)
            .await
        {
            Ok(seen) => {
                let r = &mut report.reconcile;
                r.ran = true;
                r.ready = u32::try_from(seen.ready.len()).unwrap_or(u32::MAX);
                r.unresolved = seen
                    .unresolved
                    .iter()
                    .map(|u| {
                        format!(
                            "deployment {} ({}): {} resource(s) may still bill; {}",
                            u.deployment,
                            u.state,
                            u.remaining.len(),
                            u.note
                        )
                    })
                    .collect();
                r.ambiguous = seen.ambiguous;
                r.possible_orphans = seen.possible_orphans;
                r.notes = seen.notes;
                if !r.unresolved.is_empty() {
                    r.recovery.push("scaleway-client cleanup".to_owned());
                }
                if !r.ambiguous.is_empty() || !r.possible_orphans.is_empty() {
                    r.recovery.push(
                        "scaleway-client instance list (an operator decides; nothing foreign or ambiguous is deleted automatically)"
                            .to_owned(),
                    );
                }
            }
            Err(e) => tick
                .errors
                .push(format!("reconciliation failed: {}", bounded(&e.message))),
        }
        match self.services.interrupted(!dry_run).await {
            Ok(found) => {
                for entry in &found {
                    if !report.reconcile.recovery.contains(&entry.recovery) {
                        report.reconcile.recovery.push(entry.recovery.clone());
                    }
                    if dry_run {
                        continue;
                    }
                    // Said once per day, not once per tick.
                    let key = format!("interrupted|{}|{}", entry.instance, entry.state);
                    let day_end = BudgetWindow::Day.end(now).unwrap_or(now.plus_secs(86_400));
                    if tick.first_notice(&key, day_end).await {
                        let scope =
                            BudgetScope::service(&entry.service).unwrap_or(BudgetScope::Project);
                        tick.notify(
                            &scope,
                            Severity::Warning,
                            &format!(
                                "service instance {} was left {}: {}. Recover with: {}",
                                entry.instance, entry.state, entry.note, entry.recovery
                            ),
                            None,
                        )
                        .await;
                    }
                }
                report.reconcile.interrupted = found;
            }
            Err(e) => tick.errors.push(format!(
                "interrupted instances could not be checked: {}",
                bounded(&e.message)
            )),
        }
        let _ = lease.renew().await;

        // 2. Reservations that outlived their operation stop counting.
        match tick.engine.expire_reservations(now, !dry_run).await {
            Ok(n) => report.reservations_expired = n,
            Err(e) => tick.errors.push(format!(
                "reservations could not be expired: {}",
                bounded(&e.message)
            )),
        }

        let instances = match self.services.list(&InstanceFilter::default()).await {
            Ok(list) => list,
            Err(e) => {
                tick.errors.push(format!(
                    "service instances could not be read: {}",
                    bounded(&e.message)
                ));
                Vec::new()
            }
        };
        let deployments = match self.ports.catalog.list_deployments().await {
            Ok(list) => list,
            Err(e) => {
                tick.errors.push(format!(
                    "deployments could not be read: {}",
                    bounded(&e.to_string())
                ));
                Vec::new()
            }
        };

        // 3 and 4. Budgets: evaluate, then act, most specific scope first.
        match tick.engine.evaluate_all(now).await {
            Ok(mut evaluated) => {
                evaluated.sort_by_key(|(p, _)| (specificity(&p.scope), p.scope.to_string()));
                for (policy, evaluation) in &evaluated {
                    let policy_report = tick
                        .apply_policy(policy, evaluation, &instances, &deployments)
                        .await;
                    report.policies.push(policy_report);
                    let _ = lease.renew().await;
                }
            }
            Err(e) => tick.errors.push(format!(
                "budgets could not be evaluated: {}",
                bounded(&e.message)
            )),
        }

        // 5. Independent of budgets: leases, max runtime, idle timeout.
        for i in &instances {
            if i.state != ServiceState::Ready || tick.handled.contains(&i.id) {
                continue;
            }
            let scope = instance_scope(i);
            if i.lease_expired(now) {
                let reason = format!(
                    "the lease expired at {}; renew with: scaleway-client service renew {}",
                    i.lease_expires_at.unwrap_or(now),
                    i.id
                );
                if let Some(r) = tick
                    .suspend("lease_expired", None, i, &scope, &reason)
                    .await
                {
                    report.lease_expirations.push(r);
                }
                continue;
            }
            match self.services.max_runtime_of(i).await {
                Ok(Some(max)) => {
                    let since = i
                        .compute
                        .last()
                        .filter(|c| c.end.is_none())
                        .map(|c| c.start)
                        .or(i.ready_at)
                        .unwrap_or(i.created_at);
                    let ran = now.since(since);
                    if ran > max {
                        let reason =
                            format!("running for {ran}s; the service's max_runtime_secs is {max}");
                        if let Some(r) = tick.suspend("max_runtime", None, i, &scope, &reason).await
                        {
                            report.runtime_limits.push(r);
                        }
                        continue;
                    }
                }
                Ok(None) => {}
                Err(e) => report.idle_unknown.push(Tick::reported(
                    "max_runtime",
                    &i.id.to_string(),
                    &format!(
                        "the service definition could not be read: {}",
                        bounded(&e.message)
                    ),
                )),
            }
            match tick.idle_of(i).await {
                IdleState::Idle { since } => {
                    let reason =
                        format!("idle since {since}, past the service's idle_timeout_secs");
                    if let Some(r) = tick.suspend("idle_timeout", None, i, &scope, &reason).await {
                        report.idle_suspensions.push(r);
                    }
                }
                IdleState::Active => {}
                IdleState::Unknown { why } => report.idle_unknown.push(Tick::reported(
                    "idle_timeout",
                    &i.id.to_string(),
                    &format!("idle state unknown, not suspended: {why}"),
                )),
            }
        }

        report.notifications_written = tick.notifications;
        report.errors = tick.errors;
        Ok(report)
    }

    // --- the loop ---------------------------------------------------------------------

    /// Tick every `interval_secs` until `cancel` fires. The supervisor
    /// lease is held and renewed for the whole run, so a second loop or a
    /// single tick started meanwhile gets `Busy`. A failing tick is
    /// recorded and retried with a growing delay; it does not end the loop.
    pub async fn run_loop(
        &self,
        profile: Option<&str>,
        interval_secs: u64,
        cancel: impl Borrow<CancellationToken>,
    ) -> AppResult<LoopSummary> {
        let cancel = cancel.borrow();
        // Fail on a wrong profile before taking the lease.
        self.config.profile(profile)?;
        let interval = interval_secs.max(MIN_INTERVAL_SECS);
        let ttl = interval.saturating_mul(3).max(TICK_LEASE_TTL_SECS);
        let mut lease = self.acquire(ttl).await?;
        let (mut ticks, mut failed, mut streak) = (0u64, 0u64, 0u32);
        let mut outcome = Ok(());
        while !cancel.is_cancelled() {
            if lease.renew().await.is_err() {
                // The lease was lost (expired while the host slept, for
                // example). Take it again, or stop: never run unlocked.
                let _ = lease.release().await;
                match self.acquire(ttl).await {
                    Ok(fresh) => lease = fresh,
                    Err(e) => {
                        outcome = Err(e);
                        break;
                    }
                }
            }
            let now = self.ports.clock.now();
            let result = self
                .tick_locked(profile, false, now, Some(interval), lease.as_ref())
                .await;
            ticks += 1;
            let message = match &result {
                Ok(report) => {
                    streak = 0;
                    format!(
                        "tick: {} applied, {} failed, {} notification(s), {} error(s)",
                        report.count(ActionOutcome::Applied),
                        report.count(ActionOutcome::Failed),
                        report.notifications_written,
                        report.errors.len()
                    )
                }
                Err(e) => {
                    failed += 1;
                    streak = streak.saturating_add(1);
                    format!("tick failed: {}", bounded(&e.message))
                }
            };
            self.ports.progress.emit(ProgressEvent {
                phase: "supervisor".to_owned(),
                message,
                elapsed_secs: None,
            });
            // Backoff after failures: interval x 2^n, bounded.
            let wait = if streak == 0 {
                interval
            } else {
                interval
                    .saturating_mul(1u64 << streak.min(10))
                    .min(MAX_BACKOFF_SECS.max(interval))
            };
            // Sleep in slices no longer than the interval, renewing the
            // lease, so it cannot expire during a long backoff.
            let mut left = wait;
            while left > 0 && !cancel.is_cancelled() {
                let slice = left.min(interval);
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = self.ports.clock.sleep(slice) => {}
                }
                left -= slice;
                if left > 0 {
                    let _ = lease.renew().await;
                }
            }
        }
        // The loop no longer holds the lease: say so in the status.
        if let Ok(mut stored) = self.stored().await {
            stored.loop_owner = None;
            stored.loop_seen_at = None;
            stored.next_due = None;
            let _ = self.store(&stored).await;
        }
        let _ = lease.release().await;
        outcome.map(|()| LoopSummary {
            ticks,
            failed_ticks: failed,
            stopped_at: self.ports.clock.now(),
        })
    }
}
