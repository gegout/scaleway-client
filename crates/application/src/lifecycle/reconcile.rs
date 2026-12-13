//! Reconciliation of the journal against remote inventory (LIFE-06).
//!
//! Runs before any new work. It reuses healthy `Ready` deployments, cleans
//! attempts that never reached `Ready`, resumes unresolved cleanup, reports
//! a formerly `Ready` runtime found stopped without touching it (OD-6), and
//! flags marked resources that have no local record. It never adopts a
//! resource.
//!
//! Several client processes may provision at the same time, each under
//! the lease of its own environment. An unfinished deployment is therefore
//! not proof of a crash: it may be another process at work. Before it
//! repairs a deployment of an environment whose lease the caller does not
//! hold, reconciliation takes that lease. If a live holder has it, the
//! deployment is in progress elsewhere and is left alone, entirely.

use super::cleanup::{CleanupReport, RemainingResource};
use super::deploy::store_error;
use super::{AttemptMemory, Lifecycle};
use crate::error::{AppError, AppResult};
use crate::ports::*;
use crate::records::*;
use scwc_domain::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileMode {
    /// Read only. Used by plan mode and read-only commands.
    Observe,
    /// Clean what is provably ours and unfinished.
    Repair,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyObservation {
    pub deployment: DeploymentId,
    pub environment: EnvironmentId,
    pub purpose: DeploymentPurpose,
    /// Running, as observed in inventory just now.
    pub healthy: bool,
    /// `running`, `stopped`, `missing` or `unknown`.
    pub observed: String,
    pub cost_exposure: Option<String>,
    /// The service instance this deployment currently belongs to, if any.
    /// Such a runtime is managed by the service lifecycle: a plain
    /// environment deploy does not reuse it.
    #[serde(default)]
    pub service_instance: Option<ServiceInstanceId>,
    /// The server is stopped because its service instance is suspended.
    /// That is the expected state, not a degraded runtime.
    #[serde(default)]
    pub suspended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedCleanup {
    pub deployment: DeploymentId,
    pub attempt: AttemptId,
    pub state: DeploymentState,
    pub remaining: Vec<RemainingResource>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub ready: Vec<ReadyObservation>,
    pub cleaned: Vec<CleanupReport>,
    /// Cleanup that is still unresolved. Blocks provisioning (INV-2).
    pub unresolved: Vec<UnresolvedCleanup>,
    /// Ownership questions that need an operator. Block provisioning.
    pub ambiguous: Vec<String>,
    pub possible_orphans: Vec<ResourceRef>,
    pub notes: Vec<String>,
}

impl ReconcileReport {
    pub fn blocks_provisioning(&self) -> bool {
        !self.unresolved.is_empty() || !self.ambiguous.is_empty()
    }
}

impl Lifecycle {
    /// Reconcile without holding any environment lease (the `cleanup`
    /// command, read-only observation).
    pub async fn reconcile(
        &self,
        scope: &Scope,
        mode: ReconcileMode,
    ) -> AppResult<ReconcileReport> {
        self.reconcile_holding(scope, mode, None).await
    }

    /// Every ownership marker of every recorded attempt.
    async fn known_markers(&self) -> AppResult<Vec<OwnershipMarker>> {
        let mut markers = Vec::new();
        for deployment in self
            .ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?
        {
            let attempts = self
                .ports
                .catalog
                .list_attempts(&deployment.id)
                .await
                .map_err(store_error)?;
            markers.extend(attempts.iter().map(|a| a.marker()));
        }
        Ok(markers)
    }

    /// Reconcile while holding the lease of `held` (the environment the
    /// caller is about to deploy). Unfinished deployments of any other
    /// environment are repaired only if their lease can be taken.
    pub async fn reconcile_holding(
        &self,
        scope: &Scope,
        mode: ReconcileMode,
        held: Option<&EnvironmentId>,
    ) -> AppResult<ReconcileReport> {
        let ports = &self.ports;
        let mut report = ReconcileReport::default();
        let deployments = ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?;
        let mut markers: Vec<OwnershipMarker> = Vec::new();
        // Service instances, to tell a suspended runtime from a broken one.
        // An unreadable record is skipped: reconciliation still runs.
        let instances: Vec<ServiceInstance> = ports
            .catalog
            .list_documents(crate::catalog::SERVICE_INSTANCE_KIND)
            .await
            .map_err(store_error)?
            .into_iter()
            .filter_map(|(_, json)| serde_json::from_str(&json).ok())
            .collect();

        for mut deployment in deployments {
            let attempts = ports
                .catalog
                .list_attempts(&deployment.id)
                .await
                .map_err(store_error)?;
            markers.extend(attempts.iter().map(|a| a.marker()));
            if deployment.profile != scope.profile || deployment.project != scope.project {
                continue;
            }
            let dscope = Scope {
                zone: deployment.zone.clone(),
                ..scope.clone()
            };

            // Unfinished work of an environment whose lease the caller does
            // not hold: a crash, or another process at work right now. Only
            // the lease tells them apart.
            let unfinished = deployment.state != DeploymentState::Closed
                && (attempts.is_empty() || attempts.iter().any(|a| a.state.needs_cleanup()));
            let mut borrowed: Option<Box<dyn Lease>> = None;
            if mode == ReconcileMode::Repair && unfinished && held != Some(&deployment.environment)
            {
                let key = LeaseKey {
                    profile: deployment.profile.clone(),
                    project: deployment.project.clone(),
                    environment: deployment.environment.clone(),
                };
                match ports.locks.acquire(&key, self.lease_ttl_secs).await {
                    Ok(lease) => borrowed = Some(lease),
                    Err(LockError::Busy { holder, .. }) => {
                        report.notes.push(format!(
                            "deployment {} of environment {} is in progress in another process \
                             ({holder}); it is left alone",
                            deployment.id, deployment.environment
                        ));
                        continue;
                    }
                    Err(e) => {
                        // Whether someone works on it is unknown: do not
                        // touch it, and do not provision next to it.
                        report.ambiguous.push(format!(
                            "deployment {} of environment {} is unfinished and its lease could \
                             not be checked ({e}); it is not touched",
                            deployment.id, deployment.environment
                        ));
                        continue;
                    }
                }
            }

            if attempts.is_empty()
                && deployment.state != DeploymentState::Closed
                && mode == ReconcileMode::Repair
            {
                // The process died before the first attempt was recorded, so
                // before the first journal intent: nothing exists remotely.
                let now = ports.clock.now();
                deployment.state = DeploymentState::Closed;
                deployment.closed_at = Some(now);
                deployment.updated_at = now;
                deployment.failure_message =
                    Some("interrupted before the first attempt".to_owned());
                let updated = ports
                    .catalog
                    .update_deployment(&deployment)
                    .await
                    .map_err(store_error);
                if let Some(lease) = borrowed.take() {
                    let _ = lease.release().await;
                }
                updated?;
                continue;
            }

            for mut attempt in attempts {
                if attempt.state.needs_cleanup() {
                    match mode {
                        ReconcileMode::Observe => report.unresolved.push(UnresolvedCleanup {
                            deployment: deployment.id,
                            attempt: attempt.id,
                            state: attempt.state,
                            remaining: Vec::new(),
                            note: "cleanup is pending; a read-only run does not perform it"
                                .to_owned(),
                        }),
                        ReconcileMode::Repair => {
                            let env = match ports
                                .catalog
                                .get_environment_revision(
                                    &deployment.environment,
                                    deployment.revision,
                                )
                                .await
                            {
                                Ok(env) => env,
                                Err(e) => {
                                    if let Some(lease) = borrowed.take() {
                                        let _ = lease.release().await;
                                    }
                                    return Err(store_error(e));
                                }
                            };
                            self.progress(
                                "reconcile",
                                format!(
                                    "resuming cleanup of attempt {} ({})",
                                    attempt.id, attempt.state
                                ),
                            );
                            let cleanup = self
                                .cleanup_attempt(
                                    &dscope,
                                    env.as_ref(),
                                    &mut deployment,
                                    &mut attempt,
                                    &AttemptMemory::default(),
                                )
                                .await;
                            if cleanup.is_clean() {
                                report.cleaned.push(cleanup);
                            } else {
                                if cleanup.ambiguous_ownership {
                                    report.ambiguous.push(format!(
                                        "attempt {} has resources with ambiguous ownership",
                                        attempt.id
                                    ));
                                }
                                report.unresolved.push(UnresolvedCleanup {
                                    deployment: deployment.id,
                                    attempt: attempt.id,
                                    state: cleanup.final_state,
                                    remaining: cleanup.remaining.clone(),
                                    note: cleanup.cost_exposure.clone().unwrap_or_default(),
                                });
                            }
                        }
                    }
                } else if attempt.state == DeploymentState::Ready {
                    let mut obs = self.observe_ready(&dscope, &deployment, &attempt).await;
                    if let Some(instance) = instances
                        .iter()
                        .find(|i| i.deployment == Some(deployment.id))
                    {
                        obs.service_instance = Some(instance.id);
                        let paused = matches!(
                            instance.state,
                            ServiceState::Suspending
                                | ServiceState::Suspended
                                | ServiceState::Resuming
                        );
                        if paused && obs.observed == "stopped" {
                            obs.suspended = true;
                            obs.observed = "suspended".to_owned();
                            obs.cost_exposure = Some(format!(
                                "service instance {} is suspended: compute is stopped; its volume and public IP still bill",
                                instance.id
                            ));
                        }
                    }
                    report.ready.push(obs);
                }
            }
            if let Some(lease) = borrowed.take() {
                let _ = lease.release().await;
            }
        }

        // Inventory scan for marked resources without a local record. A
        // missing local database never proves that nothing exists (CONC-01).
        let mut scan_errors = Vec::new();
        // Inventory is read first and the markers after it. An attempt is
        // recorded before its first resource is created, so every resource
        // in this inventory that belongs to a recorded attempt (of this
        // process or of another one working right now) has its marker in
        // a list read afterwards. Reading the markers first would make a
        // resource created in between look like an orphan.
        let servers = ports.inventory.list_servers(scope).await;
        let ips = ports.inventory.list_ips(scope).await;
        let volumes = ports.inventory.list_volumes(scope).await;
        drop(markers);
        let markers = self.known_markers().await?;
        let known = |name: Option<&str>, tags: &[String]| {
            markers
                .iter()
                .any(|m| m.evidence(name, tags) == MarkerEvidence::Match)
        };
        match servers {
            Ok(servers) => {
                for s in servers {
                    if OwnershipMarker::looks_like_ours(Some(&s.name), &s.tags)
                        && !known(Some(&s.name), &s.tags)
                    {
                        let r = ResourceRef::server(&s.id);
                        report.ambiguous.push(format!(
                            "{r} carries a scaleway-client marker but has no local record; it is not adopted"
                        ));
                        report.possible_orphans.push(r);
                    }
                }
            }
            Err(e) => scan_errors.push(format!("servers: {e}")),
        }
        match ips {
            Ok(ips) => {
                for ip in ips {
                    if OwnershipMarker::looks_like_ours(None, &ip.tags) && !known(None, &ip.tags) {
                        let r = ResourceRef::public_ip(&ip.id);
                        report.ambiguous.push(format!(
                            "{r} carries a scaleway-client marker but has no local record; it is not adopted"
                        ));
                        report.possible_orphans.push(r);
                    }
                }
            }
            Err(e) => scan_errors.push(format!("ips: {e}")),
        }
        match volumes {
            Ok(volumes) => {
                for v in volumes {
                    if OwnershipMarker::looks_like_ours(Some(&v.name), &v.tags)
                        && !known(Some(&v.name), &v.tags)
                    {
                        let r = ResourceRef::volume(&v.id);
                        report.ambiguous.push(format!(
                            "{r} carries a scaleway-client marker but has no local record; it is not adopted"
                        ));
                        report.possible_orphans.push(r);
                    }
                }
            }
            Err(e) => scan_errors.push(format!("volumes: {e}")),
        }
        if !scan_errors.is_empty() {
            let message = format!(
                "inventory could not be read for reconciliation: {}",
                scan_errors.join("; ")
            );
            match mode {
                // Without inventory, nothing proves the scope is clean.
                ReconcileMode::Repair => {
                    return Err(AppError::failure(message).with_class(FailureClass::Ambiguous));
                }
                ReconcileMode::Observe => report.notes.push(message),
            }
        }
        Ok(report)
    }

    async fn observe_ready(
        &self,
        scope: &Scope,
        deployment: &DeploymentRecord,
        attempt: &AttemptRecord,
    ) -> ReadyObservation {
        let ports = &self.ports;
        let mut obs = ReadyObservation {
            deployment: deployment.id,
            environment: deployment.environment.clone(),
            purpose: deployment.purpose,
            healthy: false,
            observed: "unknown".to_owned(),
            cost_exposure: None,
            service_instance: None,
            suspended: false,
        };
        let rate = deployment
            .hourly_rate
            .as_ref()
            .map(|m| format!("about {m} per hour when running (estimate)"))
            .unwrap_or_else(|| "hourly rate unknown".to_owned());
        let server = match ports.catalog.list_resources(&attempt.id).await {
            Ok(records) => records
                .into_iter()
                .find(|r| r.resource.kind == ResourceKind::Server)
                .and_then(|r| InstanceId::new(r.resource.id).ok()),
            Err(_) => None,
        };
        let Some(server) = server else {
            if deployment.purpose == DeploymentPurpose::Restore {
                // A restored volume has no server. It bills as storage.
                obs.healthy = true;
                obs.observed = "restored volume".to_owned();
                obs.cost_exposure = Some("a restored volume bills at its storage rate".to_owned());
            }
            return obs;
        };
        match ports.inventory.get_server(scope, &server).await {
            Ok(Some(s)) if s.state == ServerState::Running => {
                obs.healthy = true;
                obs.observed = "running".to_owned();
                obs.cost_exposure = Some(format!("billing: {rate}"));
            }
            Ok(Some(s)) if s.state.is_stopped() => {
                obs.observed = "stopped".to_owned();
                obs.cost_exposure = Some(format!(
                    "a stopped instance can still bill for its volumes, IP and, when stopped in place, compute: {rate}"
                ));
            }
            Ok(Some(_)) => {
                obs.observed = "transitional".to_owned();
                obs.cost_exposure = Some(format!("billing: {rate}"));
            }
            Ok(None) => {
                obs.observed = "missing".to_owned();
                obs.cost_exposure =
                    Some("the server is gone; its volume and IP may still bill".to_owned());
            }
            Err(e) => obs.observed = format!("unknown ({})", e.class),
        }
        obs
    }
}
