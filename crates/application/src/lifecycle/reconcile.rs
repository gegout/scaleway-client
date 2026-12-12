//! Reconciliation of the journal against remote inventory (LIFE-06).
//!
//! Runs before any new work. It reuses healthy `Ready` deployments, cleans
//! attempts that never reached `Ready`, resumes unresolved cleanup, reports
//! a formerly `Ready` runtime found stopped without touching it (OD-6), and
//! flags marked resources that have no local record. It never adopts a
//! resource.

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
    pub async fn reconcile(
        &self,
        scope: &Scope,
        mode: ReconcileMode,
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
                ports
                    .catalog
                    .update_deployment(&deployment)
                    .await
                    .map_err(store_error)?;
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
                            let env = ports
                                .catalog
                                .get_environment_revision(
                                    &deployment.environment,
                                    deployment.revision,
                                )
                                .await
                                .map_err(store_error)?;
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
        }

        // Inventory scan for marked resources without a local record. A
        // missing local database never proves that nothing exists (CONC-01).
        let known = |name: Option<&str>, tags: &[String]| {
            markers
                .iter()
                .any(|m| m.evidence(name, tags) == MarkerEvidence::Match)
        };
        let mut scan_errors = Vec::new();
        match ports.inventory.list_servers(scope).await {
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
        match ports.inventory.list_ips(scope).await {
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
        match ports.inventory.list_volumes(scope).await {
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
