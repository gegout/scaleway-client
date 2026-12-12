//! Stop and start the server of a `Ready` deployment (design v2, section 5:
//! suspend and resume in `stop` mode).
//!
//! Both are journaled like every other mutation: intent first, then the
//! call, then the outcome, then an authoritative read of the resulting
//! state. The deployment record stays `Ready`: a stopped server of a
//! suspended service is an expected state, which reconciliation reports as
//! `suspended` (see [`super::reconcile`]). Nothing is created or deleted
//! here, so there is nothing to compensate: a failure leaves the server in
//! whatever state the provider reports, and the caller is told.

use super::Lifecycle;
use super::deploy::{lock_error, store_error};
use crate::config::Profile;
use crate::error::{AppError, AppResult};
use crate::ports::*;
use crate::records::*;
use scwc_domain::*;
use serde::{Deserialize, Serialize};

/// What a suspend or resume did to a runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeChange {
    pub deployment: DeploymentId,
    pub server: InstanceId,
    /// False when the server already was in the wanted state.
    pub changed: bool,
    /// The state read back from inventory after the change.
    pub state: ServerState,
    /// Volumes and public IPs of the deployment. They exist, and bill,
    /// whether the server runs or not.
    pub residual: Vec<ResourceRef>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Stopped,
    Running,
}

/// The server and the residual resources a `Ready` deployment owns.
pub(crate) struct OwnedRuntime {
    pub attempt: AttemptRecord,
    pub server: InstanceId,
    pub residual: Vec<ResourceRef>,
}

impl Lifecycle {
    /// The owned server of the deployment's ready attempt: recorded in the
    /// catalog by the provisioning sequence, which journaled its creation.
    pub(crate) async fn owned_runtime(
        &self,
        deployment: &DeploymentRecord,
    ) -> AppResult<OwnedRuntime> {
        let ports = &self.ports;
        if deployment.state != DeploymentState::Ready {
            return Err(AppError::usage(format!(
                "deployment {} is {}, not ready",
                deployment.id, deployment.state
            )));
        }
        let attempt_id = deployment
            .ready_attempt
            .ok_or_else(|| AppError::failure("deployment has no ready attempt"))?;
        let attempt = ports
            .catalog
            .list_attempts(&deployment.id)
            .await
            .map_err(store_error)?
            .into_iter()
            .find(|a| a.id == attempt_id)
            .ok_or_else(|| AppError::failure("ready attempt record is missing"))?;
        let resources = ports
            .catalog
            .list_resources(&attempt.id)
            .await
            .map_err(store_error)?;
        let present = |r: &&ResourceRecord| r.status == ResourceStatus::Present;
        let server = resources
            .iter()
            .filter(present)
            .find(|r| r.resource.kind == ResourceKind::Server)
            .and_then(|r| InstanceId::new(r.resource.id.clone()).ok())
            .ok_or_else(|| AppError::failure("deployment has no server record"))?;
        let residual = resources
            .iter()
            .filter(present)
            .filter(|r| {
                matches!(
                    r.resource.kind,
                    ResourceKind::Volume | ResourceKind::PublicIp
                )
            })
            .map(|r| r.resource.clone())
            .collect();
        Ok(OwnedRuntime {
            attempt,
            server,
            residual,
        })
    }

    /// Stop the server of a `Ready` deployment. The volume and the public
    /// IP stay, and still bill.
    pub async fn suspend_runtime(
        &self,
        profile: &Profile,
        deployment: &DeploymentId,
    ) -> AppResult<RuntimeChange> {
        self.change_runtime(profile, deployment, Wanted::Stopped)
            .await
    }

    /// Start the stopped server of a `Ready` deployment.
    pub async fn resume_runtime(
        &self,
        profile: &Profile,
        deployment: &DeploymentId,
    ) -> AppResult<RuntimeChange> {
        self.change_runtime(profile, deployment, Wanted::Running)
            .await
    }

    /// The state of a deployment's server, read from inventory. `None`:
    /// the server is gone. Read only.
    pub async fn runtime_state(
        &self,
        profile: &Profile,
        deployment: &DeploymentId,
    ) -> AppResult<Option<ServerState>> {
        let record = self.owned_deployment(profile, deployment).await?;
        let scope = profile.scope_in(&record.zone);
        let runtime = self.owned_runtime(&record).await?;
        let seen = self
            .ports
            .inventory
            .get_server(&scope, &runtime.server)
            .await
            .map_err(|e| AppError::from_class(e.class, format!("server read failed: {e}")))?;
        Ok(seen.map(|s| s.state))
    }

    async fn owned_deployment(
        &self,
        profile: &Profile,
        deployment: &DeploymentId,
    ) -> AppResult<DeploymentRecord> {
        let record = self
            .ports
            .catalog
            .get_deployment(deployment)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::usage(format!("deployment {deployment} is not known")))?;
        if record.profile != profile.name || record.project != profile.project {
            return Err(AppError::usage(format!(
                "deployment {deployment} belongs to profile {} and another project scope",
                record.profile
            )));
        }
        Ok(record)
    }

    async fn change_runtime(
        &self,
        profile: &Profile,
        deployment: &DeploymentId,
        wanted: Wanted,
    ) -> AppResult<RuntimeChange> {
        let record = self.owned_deployment(profile, deployment).await?;
        let scope = profile.scope_in(&record.zone);
        let key = LeaseKey {
            profile: scope.profile.clone(),
            project: scope.project.clone(),
            environment: record.environment.clone(),
        };
        let lease = self
            .ports
            .locks
            .acquire(&key, self.lease_ttl_secs)
            .await
            .map_err(lock_error)?;
        let result = self.change_runtime_locked(&scope, &record, wanted).await;
        if let Err(e) = lease.release().await {
            self.progress("lock", format!("lease release failed: {e}"));
        }
        result
    }

    async fn change_runtime_locked(
        &self,
        scope: &Scope,
        record: &DeploymentRecord,
        wanted: Wanted,
    ) -> AppResult<RuntimeChange> {
        let ports = &self.ports;
        let (verb, done, op, kind) = match wanted {
            Wanted::Stopped => (
                "stop",
                "stopped",
                LogicalOp::ServerStop,
                MutationKind::StopServer,
            ),
            Wanted::Running => (
                "start",
                "running",
                LogicalOp::ServerStart,
                MutationKind::StartServer,
            ),
        };
        let caps = ports
            .capabilities
            .capabilities(scope)
            .await
            .map_err(|e| AppError::from_class(e.class, format!("discovery failed: {e}")))?;
        let missing = caps.missing(&[op, LogicalOp::ServerGet]);
        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|o| o.name()).collect();
            return Err(AppError::unsupported(format!(
                "the installed upstream server does not support: {}",
                names.join(", ")
            )));
        }
        let runtime = self.owned_runtime(record).await?;
        let reached = |state: &ServerState| match wanted {
            Wanted::Stopped => state.is_stopped(),
            Wanted::Running => *state == ServerState::Running,
        };
        let read_failed =
            |e: CloudError| AppError::from_class(e.class, format!("server read failed: {e}"));

        // An authoritative read first: the server must exist, must not
        // carry another deployment's marker (INV-3), and may already be in
        // the wanted state.
        let seen = ports
            .inventory
            .get_server(scope, &runtime.server)
            .await
            .map_err(read_failed)?
            .ok_or_else(|| {
                AppError::failure(format!(
                    "the server of deployment {} is gone; its volume and IP may still bill",
                    record.id
                ))
                .with_recovery(format!(
                    "scaleway-client env destroy {} --deployment {}",
                    record.environment, record.id
                ))
            })?;
        if runtime
            .attempt
            .marker()
            .evidence(Some(&seen.name), &seen.tags)
            == MarkerEvidence::Conflict
        {
            return Err(AppError::ambiguous(format!(
                "server {} carries another deployment's marker; it is not touched",
                runtime.server
            )));
        }
        let mut changed = false;
        if !reached(&seen.state) {
            let server_ref = ResourceRef::server(&runtime.server);
            let entry = self
                .journal_intent(scope, &runtime.attempt, kind, Some(server_ref.clone()))
                .await
                .map_err(store_error)?;
            self.progress("runtime", format!("{verb} server {}", runtime.server));
            let call = match wanted {
                Wanted::Stopped => ports.provisioner.stop_server(scope, &runtime.server).await,
                Wanted::Running => ports.provisioner.start_server(scope, &runtime.server).await,
            };
            let status = match &call {
                Ok(()) => JournalStatus::Succeeded,
                Err(e) => Self::failed_status(e),
            };
            let detail = match &call {
                Ok(()) => format!("{verb} requested"),
                Err(e) => e.to_string(),
            };
            self.journal_outcome(entry, status, Some(server_ref), &detail)
                .await
                .map_err(store_error)?;
            // An ambiguous answer is settled by the read below, not by a
            // blind retry of the mutation.
            match call {
                Ok(()) => {}
                Err(e) if status == JournalStatus::Unknown => {
                    self.progress("runtime", format!("{verb} answer was lost: {e}; verifying"));
                }
                Err(e) => {
                    return Err(AppError::from_class(
                        e.class,
                        format!("{verb} of server {} failed: {e}", runtime.server),
                    ));
                }
            }
            changed = true;
        }

        // Verify by an authoritative read.
        let limit = match wanted {
            Wanted::Stopped => self.timeouts.cleanup_secs,
            Wanted::Running => self.timeouts.startup_secs,
        };
        let deadline = ports.clock.now().plus_secs(limit);
        let state = loop {
            match ports.inventory.get_server(scope, &runtime.server).await {
                Ok(Some(s)) if reached(&s.state) => break s.state,
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(AppError::failure(format!(
                        "server {} disappeared; its volume and IP may still bill",
                        runtime.server
                    )));
                }
                Err(e) if e.is_transient() => {}
                Err(e) => return Err(read_failed(e)),
            }
            if ports.clock.now() >= deadline {
                return Err(AppError::from_class(
                    FailureClass::Timeout,
                    format!(
                        "server {} was not {done} after {limit}s; its state is not verified",
                        runtime.server
                    ),
                ));
            }
            ports
                .clock
                .sleep(self.timeouts.poll_interval_secs.max(1))
                .await;
        };
        Ok(RuntimeChange {
            deployment: record.id,
            server: runtime.server,
            changed,
            state,
            residual: runtime.residual,
        })
    }
}
