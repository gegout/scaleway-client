//! Service instances (design v2, section 5) and notifications (section 7).

use crate::budget::{BudgetAction, BudgetScope};
use crate::catalog::{CatalogRef, EndpointProtocol, SuspendMode, Version};
use crate::ids::{
    CommercialType, DeploymentId, ProfileName, ProjectId, ServiceInstanceId, SnapshotId, Zone,
};
use crate::money::Money;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    Provisioning,
    Initializing,
    Ready,
    Suspending,
    Suspended,
    Resuming,
    Destroying,
    Destroyed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid service state transition: {from} to {to}")]
pub struct ServiceTransitionError {
    pub from: ServiceState,
    pub to: ServiceState,
}

impl ServiceState {
    pub const ALL: [ServiceState; 9] = [
        Self::Provisioning,
        Self::Initializing,
        Self::Ready,
        Self::Suspending,
        Self::Suspended,
        Self::Resuming,
        Self::Destroying,
        Self::Destroyed,
        Self::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provisioning => "provisioning",
            Self::Initializing => "initializing",
            Self::Ready => "ready",
            Self::Suspending => "suspending",
            Self::Suspended => "suspended",
            Self::Resuming => "resuming",
            Self::Destroying => "destroying",
            Self::Destroyed => "destroyed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == value)
    }

    /// States `self` may move to.
    ///
    /// * a failed suspend leaves the instance `ready` (it still runs) or
    ///   `failed`; a refused or failed resume leaves it `suspended`;
    /// * every state except `destroyed` can be destroyed;
    /// * `failed` can only be destroyed.
    pub fn successors(self) -> &'static [ServiceState] {
        use ServiceState::*;
        match self {
            Provisioning => &[Initializing, Failed, Destroying],
            Initializing => &[Ready, Failed, Destroying],
            Ready => &[Suspending, Failed, Destroying],
            Suspending => &[Suspended, Ready, Failed, Destroying],
            Suspended => &[Resuming, Destroying],
            Resuming => &[Ready, Suspended, Failed, Destroying],
            Destroying => &[Destroyed, Failed],
            Failed => &[Destroying, Destroyed],
            Destroyed => &[],
        }
    }

    pub fn can_transition_to(self, next: ServiceState) -> bool {
        self.successors().contains(&next)
    }

    /// The checked transition. Staying in the same state is not one.
    pub fn transition(self, next: ServiceState) -> Result<ServiceState, ServiceTransitionError> {
        if self.can_transition_to(next) {
            Ok(next)
        } else {
            Err(ServiceTransitionError {
                from: self,
                to: next,
            })
        }
    }

    /// The instance uses, or is about to use, a running server.
    pub fn uses_compute(self) -> bool {
        matches!(
            self,
            Self::Provisioning
                | Self::Initializing
                | Self::Ready
                | Self::Suspending
                | Self::Resuming
        )
    }

    /// Nothing is left to manage.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Destroyed)
    }
}

impl std::fmt::Display for ServiceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A span during which the instance had a running server. `end` is `None`
/// while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeInterval {
    pub start: Timestamp,
    pub end: Option<Timestamp>,
}

impl ComputeInterval {
    /// Seconds of this interval inside `[from, to)`.
    pub fn overlap_secs(&self, from: Timestamp, to: Timestamp) -> u64 {
        let start = self.start.max(from);
        let end = self.end.unwrap_or(to).min(to);
        end.since(start)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceEndpoint {
    pub name: String,
    pub url: String,
    pub protocol: EndpointProtocol,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceInstance {
    pub id: ServiceInstanceId,
    pub service_name: String,
    pub service_version: Version,
    /// Agent the usage is attributed to (`--agent`), when given.
    pub agent: Option<String>,
    pub profile: ProfileName,
    pub project: ProjectId,
    pub zone: Zone,
    /// The current deployment. `None` before provisioning and after a
    /// `release` suspend.
    pub deployment: Option<DeploymentId>,
    /// Earlier deployments of this instance (one per `release` resume).
    #[serde(default)]
    pub past_deployments: Vec<DeploymentId>,
    pub hardware: Option<CommercialType>,
    /// ESTIMATE basis. `None`: unknown, never zero.
    pub hourly_rate: Option<Money>,
    #[serde(default)]
    pub gpu_count: u32,
    pub state: ServiceState,
    pub endpoints: Vec<ServiceEndpoint>,
    pub created_at: Timestamp,
    pub ready_at: Option<Timestamp>,
    pub last_used_at: Option<Timestamp>,
    pub lease_expires_at: Option<Timestamp>,
    pub suspend_mode: SuspendMode,
    /// Snapshot kept by a `release` suspend.
    pub retained_artifact: Option<SnapshotId>,
    /// Snapshots kept by earlier `release` suspends. They still bill and
    /// are deleted only on an explicit request.
    #[serde(default)]
    pub superseded_artifacts: Vec<SnapshotId>,
    /// When the instance had a running server. Suspended time is not in
    /// here, so it is not counted as compute.
    #[serde(default)]
    pub compute: Vec<ComputeInterval>,
    /// Sanitized failure message.
    pub failure: Option<String>,
}

impl ServiceInstance {
    /// A new instance in `provisioning`, with no deployment yet.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        service_name: &str,
        service_version: Version,
        agent: Option<String>,
        profile: ProfileName,
        project: ProjectId,
        zone: Zone,
        suspend_mode: SuspendMode,
        now: Timestamp,
    ) -> Self {
        Self {
            id: ServiceInstanceId::generate(),
            service_name: service_name.to_owned(),
            service_version,
            agent,
            profile,
            project,
            zone,
            deployment: None,
            past_deployments: Vec::new(),
            hardware: None,
            hourly_rate: None,
            gpu_count: 0,
            state: ServiceState::Provisioning,
            endpoints: Vec::new(),
            created_at: now,
            ready_at: None,
            last_used_at: None,
            lease_expires_at: None,
            suspend_mode,
            retained_artifact: None,
            superseded_artifacts: Vec::new(),
            compute: Vec::new(),
            failure: None,
        }
    }

    pub fn service_ref(&self) -> CatalogRef {
        CatalogRef::exact(&self.service_name, &self.service_version)
    }

    /// Checked state change.
    pub fn set_state(&mut self, next: ServiceState) -> Result<(), ServiceTransitionError> {
        self.state = self.state.transition(next)?;
        Ok(())
    }

    /// Link a new deployment. The previous one is kept for cost history.
    pub fn link_deployment(&mut self, deployment: DeploymentId) {
        if let Some(previous) = self.deployment.replace(deployment)
            && previous != deployment
            && !self.past_deployments.contains(&previous)
        {
            self.past_deployments.push(previous);
        }
    }

    /// Forget the current deployment after its runtime was destroyed.
    pub fn unlink_deployment(&mut self) {
        if let Some(previous) = self.deployment.take()
            && !self.past_deployments.contains(&previous)
        {
            self.past_deployments.push(previous);
        }
    }

    pub fn owns_deployment(&self, deployment: &DeploymentId) -> bool {
        self.deployment.as_ref() == Some(deployment) || self.past_deployments.contains(deployment)
    }

    /// The server started running at `at`. No effect while one runs.
    pub fn start_compute(&mut self, at: Timestamp) {
        if !self.compute_running() {
            self.compute.push(ComputeInterval {
                start: at,
                end: None,
            });
        }
    }

    /// The server stopped at `at`. No effect when none runs.
    pub fn stop_compute(&mut self, at: Timestamp) {
        if let Some(last) = self.compute.last_mut()
            && last.end.is_none()
        {
            last.end = Some(at.max(last.start));
        }
    }

    pub fn compute_running(&self) -> bool {
        self.compute.last().is_some_and(|i| i.end.is_none())
    }

    /// Compute seconds inside `[from, to)`. Suspended time is excluded.
    pub fn compute_secs_between(&self, from: Timestamp, to: Timestamp) -> u64 {
        self.compute
            .iter()
            .map(|i| i.overlap_secs(from, to))
            .fold(0u64, u64::saturating_add)
    }

    pub fn lease_expired(&self, now: Timestamp) -> bool {
        self.lease_expires_at.is_some_and(|t| now >= t)
    }

    /// Seconds since the last recorded use (or since readiness, or since
    /// creation).
    pub fn idle_secs(&self, now: Timestamp) -> u64 {
        now.since(
            self.last_used_at
                .or(self.ready_at)
                .unwrap_or(self.created_at),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }
}

/// A message for agents and the operator (read with `budget_status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    pub at: Timestamp,
    pub severity: Severity,
    pub scope: BudgetScope,
    /// Sanitized.
    pub message: String,
    /// The action that was taken, when one was.
    pub action: Option<BudgetAction>,
}

impl Notification {
    /// A new storage key: zero-padded timestamp, then a UUID, so that keys
    /// sort by time (design section 3).
    pub fn new_key(&self) -> String {
        format!(
            "{:020}-{}",
            self.at.seconds().max(0),
            uuid::Uuid::new_v4().hyphenated()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::money::{Currency, TaxTreatment};
    use rust_decimal::Decimal;

    fn instance() -> ServiceInstance {
        ServiceInstance::new(
            "web-demo",
            Version::parse("1.0.0").unwrap(),
            Some("claude".into()),
            ProfileName::new("default").unwrap(),
            ProjectId::new("p-1").unwrap(),
            Zone::new("fr-par-2").unwrap(),
            SuspendMode::Stop,
            Timestamp(1_000),
        )
    }

    #[test]
    fn the_happy_path_is_a_valid_chain() {
        use ServiceState::*;
        let mut s = Provisioning;
        for next in [
            Initializing,
            Ready,
            Suspending,
            Suspended,
            Resuming,
            Ready,
            Destroying,
            Destroyed,
        ] {
            s = s.transition(next).unwrap();
        }
        assert!(s.is_terminal());
    }

    #[test]
    fn every_transition_is_checked() {
        use ServiceState::*;
        let allowed: &[(ServiceState, &[ServiceState])] = &[
            (Provisioning, &[Initializing, Failed, Destroying]),
            (Initializing, &[Ready, Failed, Destroying]),
            (Ready, &[Suspending, Failed, Destroying]),
            (Suspending, &[Suspended, Ready, Failed, Destroying]),
            (Suspended, &[Resuming, Destroying]),
            (Resuming, &[Ready, Suspended, Failed, Destroying]),
            (Destroying, &[Destroyed, Failed]),
            (Failed, &[Destroying, Destroyed]),
            (Destroyed, &[]),
        ];
        assert_eq!(allowed.len(), ServiceState::ALL.len());
        for (from, targets) in allowed {
            for to in ServiceState::ALL {
                let expected = targets.contains(&to);
                assert_eq!(from.can_transition_to(to), expected, "{from} -> {to}");
                match from.transition(to) {
                    Ok(next) => {
                        assert!(expected);
                        assert_eq!(next, to);
                    }
                    Err(e) => {
                        assert!(!expected);
                        assert_eq!((e.from, e.to), (*from, to));
                        assert!(e.to_string().contains(from.as_str()));
                    }
                }
            }
            // Staying put is not a transition.
            assert!(!from.can_transition_to(*from));
        }
    }

    #[test]
    fn states_parse_and_classify() {
        for s in ServiceState::ALL {
            assert_eq!(ServiceState::parse(s.as_str()), Some(s));
            assert_eq!(
                serde_json::to_string(&s).unwrap(),
                format!("\"{}\"", s.as_str())
            );
        }
        assert_eq!(ServiceState::parse("running"), None);
        assert!(ServiceState::Ready.uses_compute());
        assert!(ServiceState::Provisioning.uses_compute());
        assert!(!ServiceState::Suspended.uses_compute());
        assert!(!ServiceState::Destroyed.uses_compute());
        assert!(!ServiceState::Failed.uses_compute());
        assert!(!ServiceState::Failed.is_terminal());
    }

    #[test]
    fn instance_state_changes_are_checked() {
        let mut i = instance();
        assert_eq!(i.state, ServiceState::Provisioning);
        assert!(i.set_state(ServiceState::Ready).is_err());
        assert_eq!(i.state, ServiceState::Provisioning);
        i.set_state(ServiceState::Initializing).unwrap();
        i.set_state(ServiceState::Ready).unwrap();
        assert_eq!(i.service_ref().to_string(), "web-demo@1.0.0");
    }

    #[test]
    fn suspended_time_is_not_compute() {
        let mut i = instance();
        i.start_compute(Timestamp(1_000));
        i.start_compute(Timestamp(1_500)); // already running: no effect
        i.stop_compute(Timestamp(4_600)); // suspended after one hour
        i.stop_compute(Timestamp(5_000)); // already stopped: no effect
        assert!(!i.compute_running());
        i.start_compute(Timestamp(8_200)); // resumed one hour later
        assert!(i.compute_running());
        assert_eq!(i.compute.len(), 2);
        // Up to t=10000: 3600 s before the suspension, 1800 s after.
        assert_eq!(
            i.compute_secs_between(Timestamp(0), Timestamp(10_000)),
            5_400
        );
        // A window inside the suspension has no compute.
        assert_eq!(
            i.compute_secs_between(Timestamp(5_000), Timestamp(8_000)),
            0
        );
        // A window that cuts both intervals.
        assert_eq!(
            i.compute_secs_between(Timestamp(4_000), Timestamp(9_000)),
            600 + 800
        );
        // A window before everything.
        assert_eq!(i.compute_secs_between(Timestamp(0), Timestamp(500)), 0);
    }

    #[test]
    fn deployments_are_linked_and_remembered() {
        let mut i = instance();
        let (a, b) = (DeploymentId::generate(), DeploymentId::generate());
        i.link_deployment(a);
        i.link_deployment(a);
        assert!(i.past_deployments.is_empty());
        i.unlink_deployment();
        assert_eq!(i.deployment, None);
        i.link_deployment(b);
        assert_eq!(i.past_deployments, [a]);
        assert!(i.owns_deployment(&a));
        assert!(i.owns_deployment(&b));
        assert!(!i.owns_deployment(&DeploymentId::generate()));
    }

    #[test]
    fn leases_and_idleness() {
        let mut i = instance();
        assert!(!i.lease_expired(Timestamp(9_999_999)));
        i.lease_expires_at = Some(Timestamp(2_000));
        assert!(!i.lease_expired(Timestamp(1_999)));
        assert!(i.lease_expired(Timestamp(2_000)));
        assert_eq!(i.idle_secs(Timestamp(1_600)), 600);
        i.ready_at = Some(Timestamp(1_200));
        assert_eq!(i.idle_secs(Timestamp(1_600)), 400);
        i.last_used_at = Some(Timestamp(1_500));
        assert_eq!(i.idle_secs(Timestamp(1_600)), 100);
    }

    #[test]
    fn an_instance_round_trips_through_json() {
        let mut i = instance();
        i.hourly_rate = Some(
            Money::new(
                Decimal::new(75, 2),
                Currency::new("EUR").unwrap(),
                TaxTreatment::Excluded,
            )
            .unwrap(),
        );
        i.endpoints.push(ServiceEndpoint {
            name: "web".into(),
            url: "http://51.15.0.9:8080/".into(),
            protocol: EndpointProtocol::Http,
        });
        i.start_compute(Timestamp(1_000));
        let json = serde_json::to_string(&i).unwrap();
        assert_eq!(serde_json::from_str::<ServiceInstance>(&json).unwrap(), i);
    }

    #[test]
    fn notification_keys_sort_by_time() {
        let n = |at: i64| Notification {
            at: Timestamp(at),
            severity: Severity::Warning,
            scope: BudgetScope::Project,
            message: "70% of the day limit".into(),
            action: Some(BudgetAction::Notify),
        };
        let (early, late) = (n(999).new_key(), n(1_797_066_600).new_key());
        assert!(early < late);
        assert_ne!(n(5).new_key(), n(5).new_key());
        assert!(Severity::Critical > Severity::Info);
        let json = serde_json::to_string(&n(5)).unwrap();
        assert_eq!(serde_json::from_str::<Notification>(&json).unwrap(), n(5));
    }
}
