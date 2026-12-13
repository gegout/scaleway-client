//! Application factory and artifact lifecycle (spec section 6).
//!
//! * build: the same transactional provisioner as deployments, then a
//!   verified guest connection and a versioned installer recipe (BUILD-01);
//! * capture: quiesce, stop, snapshot, poll, and register lineage only
//!   after verification (ART-01);
//! * restore: a new writable volume from a snapshot; the snapshot itself
//!   is never touched (ART-02);
//! * deletion: a separate, plan-first, reference-aware, explicitly
//!   authorized flow on its own port (ART-03).

use crate::config::Profile;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::lifecycle::cleanup::CleanupReport;
use crate::lifecycle::deploy::{
    DeployOptions, DeployOutcome, cleanup_error, lock_error, store_error,
};
use crate::lifecycle::{AttemptMemory, Lifecycle};
use crate::ports::*;
use crate::records::*;
use crate::redact::sanitize;
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "runtime")]
pub enum RuntimeDisposition {
    /// The build runtime is still `Ready` and still bills.
    Kept {
        billing_warning: String,
    },
    Destroyed {
        cleanup: Box<CleanupReport>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildResult {
    pub deployment: DeploymentId,
    pub hardware: Option<CommercialType>,
    pub steps: Vec<StepReport>,
    pub health: Option<HealthReport>,
    pub endpoints: Vec<EndpointDef>,
    pub artifact: Option<Artifact>,
    pub runtime: RuntimeDisposition,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CaptureOptions {
    pub application: Option<String>,
    pub application_version: Option<String>,
    /// Captured artifacts are protected unless the operator says otherwise.
    pub unprotected: bool,
    /// Provider name of the snapshot. `None` uses the generated
    /// `scwc-<environment>-r<revision>-<time>` name. Ownership does not
    /// depend on the name: a captured snapshot is tracked by its ID in the
    /// artifact catalog.
    pub snapshot_name: Option<String>,
}

/// A provider resource name the operator may choose: 1 to 63 characters of
/// letters, digits, dot, dash and underscore, starting with a letter or a
/// digit.
pub fn is_resource_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'-' | b'_'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneCandidate {
    pub artifact: String,
    pub reason: String,
    /// Empty means nothing references it.
    pub references: Vec<String>,
    pub deletable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunePlan {
    pub environment: EnvironmentId,
    pub candidates: Vec<PruneCandidate>,
    pub note: String,
}

pub(crate) fn install_error(e: InstallError) -> AppError {
    if e.gated {
        // INV-9: a gated step is unsupported. It never fakes a success.
        return AppError::unsupported(format!(
            "installer step {} is gated (not verified) and was not run: {}",
            e.step, e.message
        ));
    }
    AppError::from_class(
        e.class,
        format!("installer step {} failed: {}", e.step, e.message),
    )
}

impl Lifecycle {
    pub(crate) fn guest_target(
        env: &EnvironmentRevision,
        deployment: &DeploymentRecord,
    ) -> AppResult<GuestTarget> {
        let ssh = env.ssh.as_ref().ok_or_else(|| {
            AppError::usage(format!(
                "environment {} has no [ssh] section; a guest connection is required",
                env.id
            ))
        })?;
        let host = deployment
            .public_ipv4
            .as_deref()
            .and_then(|ip| ip.parse().ok())
            .ok_or_else(|| AppError::failure("deployment has no verified public IPv4"))?;
        Ok(GuestTarget {
            host,
            port: ssh.port,
            user: ssh.user.clone(),
            key_ref: ssh.key_ref.clone(),
            // SEC-04: pinned key, or the key recorded for this deployment.
            host_key: match &ssh.pinned_host_key {
                Some(k) => HostKeyPolicy::Pinned(k.clone()),
                None => HostKeyPolicy::RecordForDeployment(deployment.id),
            },
        })
    }

    /// Run one command on the guest of a `Ready` deployment, over the same
    /// verified connection the recipes use (SEC-04).
    pub async fn exec(
        &self,
        deployment: &DeploymentRecord,
        env: &EnvironmentRevision,
        command: &GuestCommand,
    ) -> AppResult<GuestOutput> {
        if deployment.state != DeploymentState::Ready {
            return Err(AppError::usage(format!(
                "deployment {} is {}, not ready",
                deployment.id, deployment.state
            )));
        }
        let target = Self::guest_target(env, deployment)?;
        self.ports
            .guest
            .run(&target, command)
            .await
            .map_err(|e| AppError::from_class(e.class, format!("guest command failed: {e}")))
    }

    pub(crate) async fn install_context(
        &self,
        env: &EnvironmentRevision,
        installer: &Arc<dyn Installer>,
        target: GuestTarget,
    ) -> AppResult<InstallContext> {
        let descriptor = installer.descriptor();
        let mut secrets = BTreeMap::new();
        for name in &descriptor.secret_refs {
            let reference = env.secret_refs.get(name).ok_or_else(|| {
                AppError::usage(format!(
                    "recipe {} needs the secret reference {name:?} under [secrets]",
                    descriptor.name
                ))
            })?;
            let secret = self
                .ports
                .credentials
                .resolve(reference)
                .await
                .map_err(|e| AppError::usage(format!("secret {name:?}: {e}")))?;
            secrets.insert(name.clone(), secret);
        }
        Ok(InstallContext {
            guest: self.ports.guest.clone(),
            target,
            params: env
                .installer
                .as_ref()
                .map(|i| i.params.clone())
                .unwrap_or_default(),
            secrets,
            progress: self.ports.progress.clone(),
        })
    }

    pub(crate) fn installer_for(&self, env: &EnvironmentRevision) -> AppResult<Arc<dyn Installer>> {
        let spec = env.installer.as_ref().ok_or_else(|| {
            AppError::usage(format!("environment {} has no [installer] section", env.id))
        })?;
        self.ports
            .installers
            .get(&spec.recipe, &spec.version)
            .ok_or_else(|| {
                AppError::unsupported(format!(
                    "installer recipe {} version {} is not available",
                    spec.recipe, spec.version
                ))
            })
    }

    /// Wait until the guest answers over a verified connection.
    pub(crate) async fn wait_for_guest(
        &self,
        target: &GuestTarget,
        cancel: &CancellationToken,
    ) -> AppResult<()> {
        let deadline = self.ports.clock.now().plus_secs(self.timeouts.startup_secs);
        loop {
            if cancel.is_cancelled() {
                return Err(AppError::from_class(
                    FailureClass::Cancellation,
                    "cancelled",
                ));
            }
            let probe = GuestCommand::new(["true"]).timeout(20);
            match self.ports.guest.run(target, &probe).await {
                Ok(out) if out.success() => return Ok(()),
                Ok(out) => {
                    return Err(AppError::failure(format!(
                        "guest probe exited with {}",
                        out.exit_code
                    )));
                }
                // Only "not reachable yet" is retried. A host key problem
                // or refused credentials stop at once (SEC-04).
                Err(e) if matches!(e.class, FailureClass::Network | FailureClass::Timeout) => {
                    if self.ports.clock.now() >= deadline {
                        return Err(AppError::from_class(
                            FailureClass::Timeout,
                            format!(
                                "guest was not reachable before the startup deadline: {}",
                                e.message
                            ),
                        ));
                    }
                }
                Err(e) => return Err(AppError::from_class(e.class, e.message)),
            }
            self.ports
                .clock
                .sleep(self.timeouts.poll_interval_secs.max(1))
                .await;
        }
    }

    /// Build an environment (BUILD-01). Provisioning failures compensate
    /// through central cleanup. A failure after `Ready` applies the
    /// environment's explicit build cleanup policy.
    pub async fn build(
        &self,
        profile: &Profile,
        env: &EnvironmentRevision,
        capture: Option<CaptureOptions>,
        cancel: &CancellationToken,
    ) -> AppResult<BuildResult> {
        // Fail before any mutation when the recipe or the connection
        // settings are missing (CFG-02).
        let installer = self.installer_for(env)?;
        let descriptor = installer.descriptor();
        if env.ssh.is_none() {
            return Err(AppError::usage(format!(
                "environment {} has no [ssh] section; a build needs a guest connection",
                env.id
            )));
        }
        if capture.is_some() && !descriptor.capture_supported {
            return Err(AppError::unsupported(format!(
                "recipe {} does not support capture: cloning this installation is not verified as supported",
                descriptor.name
            )));
        }
        for name in &descriptor.secret_refs {
            if !env.secret_refs.contains_key(name) {
                return Err(AppError::usage(format!(
                    "recipe {} needs the secret reference {name:?} under [secrets]",
                    descriptor.name
                )));
            }
        }

        let outcome = self
            .deploy(
                profile,
                env,
                DeployOptions {
                    plan_only: false,
                    purpose: DeploymentPurpose::Build,
                },
                cancel,
            )
            .await?;
        let DeployOutcome::Ready { deployment: ready } = outcome else {
            return Err(AppError::failure("build did not produce a runtime"));
        };
        let deployment = ready.deployment.clone();
        let mut warnings = ready.warnings.clone();

        let work = self
            .run_recipe(
                env,
                &installer,
                &deployment,
                capture.as_ref(),
                profile,
                cancel,
            )
            .await;

        match work {
            Ok((steps, health, endpoints, artifact)) => {
                // The source runtime was kept until the artifact was durably
                // registered. Now the explicit policy decides.
                let destroy = artifact.is_some()
                    && env.retention.build_cleanup == BuildCleanupPolicy::DestroyRuntime;
                let runtime = if destroy {
                    let cleanup = self.destroy(profile, &deployment.id).await?;
                    if !cleanup.is_clean() {
                        return Err(cleanup_error(&cleanup));
                    }
                    RuntimeDisposition::Destroyed {
                        cleanup: Box::new(cleanup),
                    }
                } else {
                    RuntimeDisposition::Kept {
                        billing_warning: format!(
                            "build runtime {} is still running and still bills",
                            deployment.id
                        ),
                    }
                };
                Ok(BuildResult {
                    deployment: deployment.id,
                    hardware: deployment.selected_hardware.clone(),
                    steps,
                    health: Some(health),
                    endpoints,
                    artifact,
                    runtime,
                    warnings,
                })
            }
            Err(error) => {
                match env.retention.build_cleanup {
                    BuildCleanupPolicy::DestroyRuntime => {
                        let cleanup = self.destroy(profile, &deployment.id).await?;
                        if !cleanup.is_clean() {
                            // The build failed and cleanup is incomplete:
                            // the cleanup problem is the one that bills.
                            return Err(cleanup_error(&cleanup));
                        }
                    }
                    BuildCleanupPolicy::RetainOnFailure => {
                        warnings.push(format!(
                            "build runtime {} was retained for inspection and still bills",
                            deployment.id
                        ));
                        self.progress("build", warnings.join("; "));
                        return Err(error.with_recovery(format!(
                            "scaleway-client env destroy {} --deployment {}",
                            env.id, deployment.id
                        )));
                    }
                }
                Err(error)
            }
        }
    }

    #[allow(clippy::type_complexity)]
    async fn run_recipe(
        &self,
        env: &EnvironmentRevision,
        installer: &Arc<dyn Installer>,
        deployment: &DeploymentRecord,
        capture: Option<&CaptureOptions>,
        profile: &Profile,
        cancel: &CancellationToken,
    ) -> AppResult<(
        Vec<StepReport>,
        HealthReport,
        Vec<EndpointDef>,
        Option<Artifact>,
    )> {
        let target = Self::guest_target(env, deployment)?;
        self.wait_for_guest(&target, cancel).await?;
        let ctx = self.install_context(env, installer, target).await?;
        let mut steps = Vec::new();
        self.progress("build", "preflight");
        steps.push(installer.preflight(&ctx).await.map_err(install_error)?);
        self.progress("build", "install");
        steps.push(installer.install(&ctx).await.map_err(install_error)?);
        self.progress("build", "configure");
        steps.push(installer.configure(&ctx).await.map_err(install_error)?);
        self.progress("build", "validate");
        let health = installer.validate(&ctx).await.map_err(install_error)?;
        if !health.is_healthy() {
            let failed: Vec<String> = health
                .checks
                .iter()
                .filter(|c| !c.ok)
                .map(|c| format!("{}: {}", c.name, sanitize(&c.detail)))
                .collect();
            return Err(AppError::from_class(
                FailureClass::Health,
                format!("validation failed: {}", failed.join("; ")),
            ));
        }
        let endpoints = installer
            .discover_endpoints(&ctx)
            .await
            .map_err(install_error)?;
        let artifact = match capture {
            Some(options) => Some(
                self.capture_with(
                    profile,
                    deployment,
                    env,
                    Some((installer, &ctx)),
                    options,
                    &health,
                )
                .await?,
            ),
            None => None,
        };
        Ok((steps, health, endpoints, artifact))
    }

    /// Run the environment's recipe on an existing `Ready` deployment. The
    /// runtime is kept whatever the result; nothing is captured.
    pub async fn install_on(
        &self,
        deployment: &DeploymentRecord,
        env: &EnvironmentRevision,
        cancel: &CancellationToken,
    ) -> AppResult<BuildResult> {
        let installer = self.installer_for(env)?;
        let target = Self::guest_target(env, deployment)?;
        self.wait_for_guest(&target, cancel).await?;
        let ctx = self.install_context(env, &installer, target).await?;
        let mut steps = Vec::new();
        steps.push(installer.preflight(&ctx).await.map_err(install_error)?);
        steps.push(installer.install(&ctx).await.map_err(install_error)?);
        steps.push(installer.configure(&ctx).await.map_err(install_error)?);
        let health = installer.validate(&ctx).await.map_err(install_error)?;
        if !health.is_healthy() {
            return Err(AppError::from_class(
                FailureClass::Health,
                "validation failed after install; the runtime is kept",
            ));
        }
        let endpoints = installer
            .discover_endpoints(&ctx)
            .await
            .map_err(install_error)?;
        Ok(BuildResult {
            deployment: deployment.id,
            hardware: deployment.selected_hardware.clone(),
            steps,
            health: Some(health),
            endpoints,
            artifact: None,
            runtime: RuntimeDisposition::Kept {
                billing_warning: format!(
                    "runtime {} is still running and still bills",
                    deployment.id
                ),
            },
            warnings: Vec::new(),
        })
    }

    /// Capture a `Ready` deployment into a new artifact (ART-01).
    pub async fn capture(
        &self,
        profile: &Profile,
        deployment_id: &DeploymentId,
        options: &CaptureOptions,
    ) -> AppResult<Artifact> {
        let ports = &self.ports;
        let deployment = ports
            .catalog
            .get_deployment(deployment_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::usage(format!("deployment {deployment_id} is not known")))?;
        if deployment.profile != profile.name || deployment.project != profile.project {
            return Err(AppError::usage(
                "deployment belongs to another profile or project",
            ));
        }
        let env = ports
            .catalog
            .get_environment_revision(&deployment.environment, deployment.revision)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                AppError::failure("environment revision of the deployment is missing")
            })?;
        let key = LeaseKey {
            profile: profile.name.clone(),
            project: profile.project.clone(),
            environment: env.id.clone(),
        };
        let lease = ports
            .locks
            .acquire(&key, self.lease_ttl_secs)
            .await
            .map_err(lock_error)?;
        let result = async {
            let health = HealthReport {
                checks: vec![HealthCheck {
                    name: "deployment".into(),
                    ok: true,
                    detail: "deployment was Ready at capture time".into(),
                }],
                checked_at: ports.clock.now(),
            };
            match &env.installer {
                Some(_) => {
                    let installer = self.installer_for(&env)?;
                    if !installer.descriptor().capture_supported {
                        return Err(AppError::unsupported(format!(
                            "recipe {} does not support capture",
                            installer.descriptor().name
                        )));
                    }
                    let target = Self::guest_target(&env, &deployment)?;
                    let ctx = self.install_context(&env, &installer, target).await?;
                    self.capture_with(
                        profile,
                        &deployment,
                        &env,
                        Some((&installer, &ctx)),
                        options,
                        &health,
                    )
                    .await
                }
                None => {
                    self.capture_with(profile, &deployment, &env, None, options, &health)
                        .await
                }
            }
        }
        .await;
        if let Err(e) = lease.release().await {
            self.progress("lock", format!("lease release failed: {e}"));
        }
        result
    }

    async fn capture_with(
        &self,
        profile: &Profile,
        deployment: &DeploymentRecord,
        env: &EnvironmentRevision,
        installer: Option<(&Arc<dyn Installer>, &InstallContext)>,
        options: &CaptureOptions,
        health: &HealthReport,
    ) -> AppResult<Artifact> {
        let ports = &self.ports;
        let scope = profile.scope_in(&deployment.zone);
        if deployment.state != DeploymentState::Ready {
            return Err(AppError::usage(format!(
                "deployment {} is {}, not ready; only a Ready deployment can be captured",
                deployment.id, deployment.state
            )));
        }
        let caps = ports
            .capabilities
            .capabilities(&scope)
            .await
            .map_err(|e| AppError::from_class(e.class, e.to_string()))?;
        let missing = caps.missing(&[
            LogicalOp::SnapshotCreate,
            LogicalOp::SnapshotGet,
            LogicalOp::ServerStop,
        ]);
        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|o| o.name()).collect();
            return Err(AppError::unsupported(format!(
                "capture needs upstream operations that are missing: {}",
                names.join(", ")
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
        let server = resources
            .iter()
            .find(|r| r.resource.kind == ResourceKind::Server)
            .and_then(|r| InstanceId::new(r.resource.id.clone()).ok())
            .ok_or_else(|| AppError::failure("deployment has no server record"))?;
        let volumes: Vec<VolumeId> = resources
            .iter()
            .filter(|r| {
                r.resource.kind == ResourceKind::Volume && r.class == ResourceClass::Disposable
            })
            .filter_map(|r| VolumeId::new(r.resource.id.clone()).ok())
            .collect();
        // CAT-02: one snapshot represents one volume.
        let [volume] = volumes.as_slice() else {
            return Err(AppError::unsupported(format!(
                "deployment has {} disposable volumes; multi-volume capture needs a manifest and coordinated capture, which is not implemented",
                volumes.len()
            )));
        };

        // Quiesce, flush, and remove secrets and machine identity through
        // the recipe's supported procedure.
        if let Some((installer, ctx)) = installer {
            self.progress("capture", "preparing the guest");
            installer
                .prepare_capture(ctx)
                .await
                .map_err(install_error)?;
        }

        // Stop the guest: a consistent snapshot needs a quiet disk.
        self.progress("capture", "stopping the guest");
        let server_ref = ResourceRef::server(&server);
        let entry = self
            .journal_intent(
                &scope,
                &attempt,
                MutationKind::StopServer,
                Some(server_ref.clone()),
            )
            .await
            .map_err(store_error)?;
        let stop = ports.provisioner.stop_server(&scope, &server).await;
        let status = match &stop {
            Ok(()) => JournalStatus::Succeeded,
            Err(e) => Self::failed_status(e),
        };
        self.journal_outcome(entry, status, Some(server_ref), "stop for capture")
            .await
            .map_err(store_error)?;
        stop.map_err(|e| {
            AppError::from_class(e.class, format!("guest could not be stopped: {e}"))
        })?;
        let deadline = ports.clock.now().plus_secs(self.timeouts.cleanup_secs);
        loop {
            let seen = ports
                .inventory
                .get_server(&scope, &server)
                .await
                .map_err(|e| AppError::from_class(e.class, e.to_string()))?;
            match seen {
                Some(s) if s.state.is_stopped() => break,
                Some(_) => {}
                None => return Err(AppError::failure("server disappeared during capture")),
            }
            if ports.clock.now() >= deadline {
                return Err(AppError::from_class(
                    FailureClass::Timeout,
                    "guest did not stop in time; no snapshot was taken",
                ));
            }
            ports
                .clock
                .sleep(self.timeouts.poll_interval_secs.max(1))
                .await;
        }

        // Create the snapshot. Its ID is journaled right after the response.
        let name = match &options.snapshot_name {
            Some(n) if is_resource_name(n) => n.clone(),
            Some(n) => {
                return Err(AppError::usage(format!(
                    "snapshot name {n:?} is not valid: use 1 to 63 letters, digits, dots, dashes or underscores"
                )));
            }
            None => format!(
                "scwc-{}-r{}-{}",
                env.id,
                env.revision,
                ports.clock.now().seconds()
            ),
        };
        let tags = attempt.marker().tags();
        let entry = self
            .journal_intent(
                &scope,
                &attempt,
                MutationKind::CreateSnapshot,
                Some(ResourceRef::volume(volume)),
            )
            .await
            .map_err(store_error)?;
        self.progress("capture", "creating the snapshot");
        let created = match ports
            .artifacts
            .create_snapshot(&scope, volume, &name, &tags)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                let _ = self
                    .journal_outcome(entry, Self::failed_status(&e), None, &e.to_string())
                    .await;
                return Err(AppError::from_class(
                    e.class,
                    format!("snapshot creation failed: {e}; the source runtime is untouched"),
                ));
            }
        };
        let snapshot_ref = ResourceRef::snapshot(&created.id);
        self.journal_outcome(
            entry,
            JournalStatus::Succeeded,
            Some(snapshot_ref),
            "snapshot requested",
        )
        .await
        .map_err(store_error)?;

        let mut artifact = Artifact {
            provider_id: created.id.as_str().to_owned(),
            kind: ArtifactKind::Snapshot,
            project: scope.project.clone(),
            zone: scope.zone.clone(),
            lineage: Lineage::Captured {
                environment: env.id.clone(),
                revision: env.revision,
                parent: env.fixed_snapshot().map(|s| s.as_str().to_owned()),
                source_volume: Some(volume.as_str().to_owned()),
            },
            architecture: None,
            size_bytes: created.size_bytes,
            storage_type: created.storage_class.clone(),
            os: None,
            application: options.application.clone(),
            application_version: options.application_version.clone(),
            validated_hardware: deployment.selected_hardware.clone().into_iter().collect(),
            health_evidence: Some(
                health
                    .checks
                    .iter()
                    .map(|c| format!("{}={}", c.name, if c.ok { "ok" } else { "failed" }))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            captured_at: Some(ports.clock.now()),
            protected: !options.unprotected,
            managed: true,
            state: ArtifactState::Capturing,
        };

        // Poll readiness. Lineage and protection are registered as
        // `Available` only after this verification.
        let deadline = ports.clock.now().plus_secs(self.timeouts.startup_secs);
        let verified = loop {
            match ports.inventory.get_snapshot(&scope, &created.id).await {
                Ok(Some(s)) if s.is_available() => break Ok(s),
                Ok(Some(s)) if s.is_failed() => {
                    break Err("the provider reported the snapshot in error".to_owned());
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    break Err("the snapshot disappeared before it became available".to_owned());
                }
                Err(e) if e.is_transient() => {}
                Err(e) => break Err(e.to_string()),
            }
            if ports.clock.now() >= deadline {
                break Err("the snapshot was not available before the deadline".to_owned());
            }
            ports
                .clock
                .sleep(self.timeouts.poll_interval_secs.max(1))
                .await;
        };
        match verified {
            Ok(snapshot) => {
                artifact.size_bytes = snapshot.size_bytes.or(artifact.size_bytes);
                artifact.state = ArtifactState::Available;
                ports
                    .catalog
                    .put_artifact(&artifact)
                    .await
                    .map_err(store_error)?;
                self.progress(
                    "capture",
                    format!("artifact {} registered", artifact.provider_id),
                );
                Ok(artifact)
            }
            Err(reason) => {
                // Failed artifact creation: keep the evidence, never claim
                // an artifact, never delete automatically.
                artifact.state = ArtifactState::Failed;
                artifact.protected = false;
                let _ = ports.catalog.put_artifact(&artifact).await;
                Err(AppError::failure(format!(
                    "capture failed: {reason}. Snapshot {} is recorded as failed; the source runtime is kept",
                    artifact.provider_id
                )))
            }
        }
    }

    /// Finalize a guest restored from a captured artifact (ART-02).
    pub async fn finalize_restore(
        &self,
        deployment: &DeploymentRecord,
        env: &EnvironmentRevision,
        cancel: &CancellationToken,
    ) -> AppResult<StepReport> {
        let installer = self.installer_for(env)?;
        let target = Self::guest_target(env, deployment)?;
        self.wait_for_guest(&target, cancel).await?;
        let ctx = self.install_context(env, &installer, target).await?;
        installer
            .restore_finalize(&ctx)
            .await
            .map_err(install_error)
    }

    /// Create a disposable writable volume from an artifact (ART-02). The
    /// volume is tracked as its own small deployment so that the standard
    /// ownership proof and cleanup apply to it.
    pub async fn restore_volume(
        &self,
        profile: &Profile,
        artifact_id: &str,
    ) -> AppResult<(DeploymentRecord, VolumeObservation)> {
        let ports = &self.ports;
        let artifact = ports
            .catalog
            .get_artifact(artifact_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                AppError::usage(format!(
                    "artifact {artifact_id} is not registered; register it first"
                ))
            })?;
        if artifact.kind != ArtifactKind::Snapshot || artifact.state != ArtifactState::Available {
            return Err(AppError::usage(format!(
                "artifact {artifact_id} is not an available snapshot"
            )));
        }
        if artifact.project != profile.project {
            return Err(AppError::usage("artifact belongs to another project"));
        }
        let snapshot = SnapshotId::new(artifact.provider_id.clone())
            .map_err(|e| AppError::usage(e.to_string()))?;
        let scope = profile.scope_in(&artifact.zone);
        let caps = ports
            .capabilities
            .capabilities(&scope)
            .await
            .map_err(|e| AppError::from_class(e.class, e.to_string()))?;
        if !caps.supports(LogicalOp::VolumeRestore) {
            return Err(AppError::unsupported(
                "the upstream server cannot create a volume from a snapshot",
            ));
        }
        let environment = EnvironmentId::new(format!("restore-{}", artifact.provider_id))
            .or_else(|_| EnvironmentId::new("restore"))
            .map_err(|e| AppError::failure(e.to_string()))?;
        let now = ports.clock.now();
        let mut deployment = DeploymentRecord {
            id: DeploymentId::generate(),
            environment,
            revision: 0,
            purpose: DeploymentPurpose::Restore,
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
        let mut attempt = AttemptRecord {
            id: AttemptId::generate(),
            deployment: deployment.id,
            seq: 1,
            commercial_type: CommercialType::new("volume-restore")
                .map_err(|e| AppError::failure(e.to_string()))?,
            state: DeploymentState::Planned,
            failure_class: None,
            failure_message: None,
            cleanup_status: CleanupStatus::NotRun,
            started_at: now,
            ended_at: None,
        };
        ports
            .catalog
            .insert_deployment(&deployment)
            .await
            .map_err(store_error)?;
        ports
            .catalog
            .insert_attempt(&attempt)
            .await
            .map_err(store_error)?;

        let marker = attempt.marker();
        let entry = self
            .journal_intent(&scope, &attempt, MutationKind::CreateVolume, None)
            .await
            .map_err(store_error)?;
        let mut memory = AttemptMemory::default();
        let created = ports
            .artifacts
            .create_volume_from_snapshot(
                &scope,
                &snapshot,
                &marker.resource_name_with("restore"),
                &marker.tags(),
            )
            .await;
        let volume = match created {
            Ok(v) => v,
            Err(e) => {
                let _ = self
                    .journal_outcome(entry, Self::failed_status(&e), None, &e.to_string())
                    .await;
                // Same compensation path as any failed attempt.
                let report = self
                    .cleanup_attempt(&scope, None, &mut deployment, &mut attempt, &memory)
                    .await;
                if !report.is_clean() {
                    return Err(cleanup_error(&report));
                }
                return Err(AppError::from_class(
                    e.class,
                    format!("volume restore failed: {e}"),
                ));
            }
        };
        let vref = ResourceRef::volume(&volume.id);
        memory.remember(vref.clone(), ResourceClass::Disposable);
        let persisted = async {
            self.journal_outcome(
                entry,
                JournalStatus::Succeeded,
                Some(vref.clone()),
                "volume restored",
            )
            .await?;
            ports
                .catalog
                .upsert_resource(&ResourceRecord {
                    attempt: attempt.id,
                    resource: vref.clone(),
                    class: ResourceClass::Disposable,
                    status: ResourceStatus::Present,
                    updated_at: ports.clock.now(),
                })
                .await?;
            // Walk the state machine to Ready; no phase is skipped.
            while attempt.state != DeploymentState::Ready {
                attempt.state = attempt
                    .state
                    .apply(StateEvent::Advance)
                    .map_err(|e| StoreError::Failure(e.to_string()))?;
            }
            deployment.state = attempt.state;
            deployment.ready_attempt = Some(attempt.id);
            deployment.ready_at = Some(ports.clock.now());
            ports.catalog.update_attempt(&attempt).await?;
            ports.catalog.update_deployment(&deployment).await
        }
        .await;
        if let Err(e) = persisted {
            let report = self
                .cleanup_attempt(&scope, None, &mut deployment, &mut attempt, &memory)
                .await;
            if !report.is_clean() {
                return Err(cleanup_error(&report));
            }
            return Err(store_error(e));
        }
        Ok((deployment, volume))
    }

    /// What still points at an artifact (ART-03).
    pub async fn artifact_references(&self, artifact_id: &str) -> AppResult<Vec<String>> {
        let ports = &self.ports;
        let mut references = Vec::new();
        for env in ports
            .catalog
            .list_environments()
            .await
            .map_err(store_error)?
        {
            if env
                .fixed_snapshot()
                .is_some_and(|s| s.as_str() == artifact_id)
            {
                references.push(format!("environment {} revision {}", env.id, env.revision));
            }
        }
        for d in ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?
        {
            if d.state == DeploymentState::Closed {
                continue;
            }
            let env = ports
                .catalog
                .get_environment_revision(&d.environment, d.revision)
                .await
                .map_err(store_error)?;
            if env
                .as_ref()
                .and_then(|e| e.fixed_snapshot())
                .is_some_and(|s| s.as_str() == artifact_id)
            {
                references.push(format!("deployment {} ({})", d.id, d.state));
            }
        }
        for a in ports.catalog.list_artifacts().await.map_err(store_error)? {
            if let Lineage::Captured {
                parent: Some(p), ..
            } = &a.lineage
                && p == artifact_id
                && a.state != ArtifactState::Deleted
            {
                references.push(format!("artifact {} (child)", a.provider_id));
            }
        }
        // A snapshot retained by a suspended service instance is that
        // instance's only copy of its data (design v2, section 5).
        for (key, json) in ports
            .catalog
            .list_documents(crate::catalog::SERVICE_INSTANCE_KIND)
            .await
            .map_err(store_error)?
        {
            let Ok(instance) = serde_json::from_str::<ServiceInstance>(&json) else {
                continue;
            };
            let retains = instance
                .retained_artifact
                .iter()
                .chain(instance.superseded_artifacts.iter())
                .any(|s| s.as_str() == artifact_id);
            if retains
                && !matches!(
                    instance.state,
                    ServiceState::Destroying | ServiceState::Destroyed
                )
            {
                references.push(format!("service instance {key} ({})", instance.state));
            }
        }
        Ok(references)
    }

    /// Plan-first retention pruning (ART-03). Read only.
    pub async fn plan_prune(&self, env: &EnvironmentRevision) -> AppResult<PrunePlan> {
        let ports = &self.ports;
        let now = ports.clock.now();
        let mut owned: Vec<Artifact> = ports
            .catalog
            .list_artifacts()
            .await
            .map_err(store_error)?
            .into_iter()
            .filter(|a| {
                matches!(&a.lineage, Lineage::Captured { environment, .. } if *environment == env.id)
                    && a.state != ArtifactState::Deleted
            })
            .collect();
        owned.sort_by_key(|a| std::cmp::Reverse(a.captured_at));
        let mut candidates = Vec::new();
        for (index, artifact) in owned.iter().enumerate() {
            let mut reasons = Vec::new();
            if let Some(keep) = env.retention.keep_last
                && index >= keep as usize
            {
                reasons.push(format!("beyond keep_last = {keep}"));
            }
            if let (Some(days), Some(at)) = (env.retention.max_age_days, artifact.captured_at)
                && now.since(at) > u64::from(days) * 86_400
            {
                reasons.push(format!("older than {days} days"));
            }
            if artifact.state == ArtifactState::Failed {
                reasons.push("capture failed".to_owned());
            }
            if reasons.is_empty() {
                continue;
            }
            let references = self.artifact_references(&artifact.provider_id).await?;
            candidates.push(PruneCandidate {
                artifact: artifact.provider_id.clone(),
                reason: reasons.join("; "),
                deletable: artifact.check_deletable(&references, true).is_ok(),
                references,
            });
        }
        Ok(PrunePlan {
            environment: env.id.clone(),
            candidates,
            note: "plan only; deleting an artifact needs `artifact delete <id> --yes`. Protected and referenced artifacts are refused."
                .to_owned(),
        })
    }

    /// Delete one artifact (ART-03). Refuses protected, unmanaged or
    /// referenced artifacts, and anything not explicitly authorized.
    pub async fn delete_artifact(
        &self,
        profile: &Profile,
        artifact_id: &str,
        explicitly_authorized: bool,
    ) -> AppResult<Artifact> {
        let ports = &self.ports;
        let mut artifact = ports
            .catalog
            .get_artifact(artifact_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::usage(format!("artifact {artifact_id} is not registered")))?;
        if artifact.project != profile.project {
            return Err(AppError::usage("artifact belongs to another project"));
        }
        let references = self.artifact_references(artifact_id).await?;
        artifact
            .check_deletable(&references, explicitly_authorized)
            .map_err(|e| {
                AppError::new(ErrorKind::PolicyRefused, e.to_string())
                    .with_class(FailureClass::Policy)
            })?;
        if artifact.kind != ArtifactKind::Snapshot {
            return Err(AppError::policy(
                "only snapshot artifacts can be deleted; persistent volumes are never deleted",
            ));
        }
        let snapshot = SnapshotId::new(artifact.provider_id.clone())
            .map_err(|e| AppError::usage(e.to_string()))?;
        let scope = profile.scope_in(&artifact.zone);
        let caps = ports
            .capabilities
            .capabilities(&scope)
            .await
            .map_err(|e| AppError::from_class(e.class, e.to_string()))?;
        if !caps.supports(LogicalOp::SnapshotDelete) {
            return Err(AppError::unsupported(
                "the upstream server cannot delete snapshots",
            ));
        }
        // Durable intent before the mutation: the artifact record itself.
        ports
            .catalog
            .put_document(
                "artifact_delete_intent",
                artifact_id,
                &serde_json::json!({"artifact": artifact_id, "zone": scope.zone.as_str()})
                    .to_string(),
                ports.clock.now(),
            )
            .await
            .map_err(store_error)?;
        ports
            .snapshot_deleter
            .delete_snapshot(&scope, &snapshot)
            .await
            .map_err(|e| AppError::from_class(e.class, format!("snapshot deletion failed: {e}")))?;
        let deadline = ports.clock.now().plus_secs(self.timeouts.cleanup_secs);
        loop {
            match ports.inventory.get_snapshot(&scope, &snapshot).await {
                Ok(None) => break,
                Ok(Some(_)) => {}
                Err(e) if e.is_transient() => {}
                Err(e) => return Err(AppError::from_class(e.class, e.to_string())),
            }
            if ports.clock.now() >= deadline {
                return Err(AppError::new(
                    ErrorKind::CleanupIncomplete,
                    format!("snapshot {artifact_id} deletion was not verified; it may still bill"),
                )
                .with_remaining(vec![ResourceRef::snapshot(&snapshot)]));
            }
            ports
                .clock
                .sleep(self.timeouts.poll_interval_secs.max(1))
                .await;
        }
        artifact.state = ArtifactState::Deleted;
        ports
            .catalog
            .put_artifact(&artifact)
            .await
            .map_err(store_error)?;
        Ok(artifact)
    }
}
