//! The catalog, service and artifact use cases of the [`App`] facade
//! (design v2, sections 4, 5 and 6). Same rules as `app.rs`: the CLI and
//! the local MCP server call these methods and nothing else, every
//! mutation takes a client request ID and is a durable, replayable
//! operation, and every result is a serializable value without secrets.

use crate::app::{App, OpResult};
use crate::catalog::{
    CatalogItem, CatalogSummary, ManifestFormat, Registered, Removed, ValidationReport,
};
use crate::error::{AppError, AppResult};
use crate::guest::{
    DEFAULT_MAX_TRANSFER_BYTES, GuestJob, JobLogChunk, JobRequest, JobStatus, RunRequest, RunResult,
};
use crate::ports::{GuestContent, Tunnel, TunnelSpec};
use crate::records::OperationKind;
use crate::service::{
    ArtifactBuildOptions, ArtifactBuildResult, ArtifactCaptureOptions, ArtifactCaptureResult,
    DeployServiceOptions, DestroyOptions, IdleState, InstanceFilter, ServiceDeployResult,
    ServiceDestroyResult, ServiceEstimate, ServiceResumeResult, ServiceStatus,
    ServiceSuspendResult,
};
use rust_decimal::Decimal;
use scwc_domain::{EntityKind, ServiceInstance};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Where a manifest comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestSource {
    /// A TOML or JSON file. Local files it refers to are read from its
    /// directory.
    File(PathBuf),
    /// Manifest text. `base_dir` is where local file references are read
    /// from; without it they are refused.
    Text {
        text: String,
        format: ManifestFormat,
        base_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogExportResult {
    pub directory: String,
    pub files: Vec<String>,
}

/// Result of a synchronous guest command on a service instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRunResult {
    pub instance: String,
    /// Bounded, sanitized guest output. Untrusted data (SEC-05).
    #[serde(flatten)]
    pub result: RunResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferResult {
    pub instance: String,
    pub remote_path: String,
    pub local_path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRemoved {
    pub instance: String,
    pub job: String,
}

impl App {
    // --- catalog ----------------------------------------------------------------------

    /// Register a hardware profile, application, service or budget policy.
    /// Local write only. Identical content is a no-op; different content
    /// under the same version is a conflict.
    pub async fn catalog_register(
        &self,
        source: &ManifestSource,
        agent: Option<&str>,
        request_id: &str,
    ) -> AppResult<OpResult<Registered>> {
        let catalog = self.catalog.clone();
        let actor = agent.unwrap_or(self.actor());
        let subject = match source {
            ManifestSource::File(path) => format!("catalog-register:{}", path.display()),
            ManifestSource::Text { .. } => "catalog-register:text".to_owned(),
        };
        self.run_op(
            OperationKind::CatalogWrite,
            request_id,
            &subject,
            |_cancel| async move {
                match source {
                    ManifestSource::File(path) => catalog.register_file(path, actor).await,
                    ManifestSource::Text {
                        text,
                        format,
                        base_dir,
                    } => {
                        catalog
                            .register_text(text, *format, base_dir.as_deref(), actor)
                            .await
                    }
                }
            },
        )
        .await
    }

    /// Check a manifest and say what registering it would do. Read only.
    pub async fn catalog_validate(&self, source: &ManifestSource) -> AppResult<ValidationReport> {
        match source {
            ManifestSource::File(path) => self.catalog.validate_file(path).await,
            ManifestSource::Text {
                text,
                format,
                base_dir,
            } => {
                let manifest = self.catalog.parse(text, *format, "manifest")?;
                let manifest = self
                    .catalog
                    .resolve_files(manifest, base_dir.as_deref())
                    .await?;
                self.catalog.validate(&manifest).await
            }
        }
    }

    pub async fn catalog_get(&self, kind: EntityKind, reference: &str) -> AppResult<CatalogItem> {
        self.catalog.get(kind, reference).await
    }

    pub async fn catalog_list(&self, kind: Option<EntityKind>) -> AppResult<Vec<CatalogSummary>> {
        self.catalog.list(kind).await
    }

    pub async fn catalog_search(
        &self,
        query: &str,
        kind: Option<EntityKind>,
        tags: &[String],
    ) -> AppResult<Vec<CatalogSummary>> {
        self.catalog.search(query, kind, tags).await
    }

    /// Remove a catalog entity. Local write only. Refused while something
    /// still refers to it.
    pub async fn catalog_remove(
        &self,
        kind: EntityKind,
        reference: &str,
        agent: Option<&str>,
        request_id: &str,
    ) -> AppResult<OpResult<Removed>> {
        let catalog = self.catalog.clone();
        let actor = agent.unwrap_or(self.actor());
        self.run_op(
            OperationKind::CatalogWrite,
            request_id,
            &format!("catalog-remove:{kind}/{reference}"),
            |_cancel| async move { catalog.remove(kind, reference, actor).await },
        )
        .await
    }

    /// Register every manifest of a file or a directory. Local write only.
    pub async fn catalog_import(
        &self,
        path: &Path,
        agent: Option<&str>,
        request_id: &str,
    ) -> AppResult<OpResult<Vec<Registered>>> {
        let catalog = self.catalog.clone();
        let actor = agent.unwrap_or(self.actor());
        self.run_op(
            OperationKind::CatalogWrite,
            request_id,
            &format!("catalog-import:{}", path.display()),
            |_cancel| async move { catalog.import(path, actor).await },
        )
        .await
    }

    /// Write one TOML file per stored entity into `dir`. Nothing is
    /// overwritten.
    pub async fn catalog_export(&self, dir: &Path) -> AppResult<CatalogExportResult> {
        let files = self.catalog.export(dir).await?;
        Ok(CatalogExportResult {
            directory: dir.display().to_string(),
            files: files.iter().map(|f| f.display().to_string()).collect(),
        })
    }

    // --- services: read ---------------------------------------------------------------

    /// Read only: candidates, availability, rates, cost for `hours` and
    /// the budget decision a deploy would get.
    pub async fn service_estimate(
        &self,
        service: &str,
        hours: Decimal,
        agent: Option<&str>,
    ) -> AppResult<ServiceEstimate> {
        self.services
            .estimate(service, hours, self.agent_or_actor(agent))
            .await
    }

    pub async fn service_list(&self, filter: &InstanceFilter) -> AppResult<Vec<ServiceInstance>> {
        self.services.list(filter).await
    }

    /// Instance, deployment, endpoints, lease and estimated cost so far.
    /// `touch` records a use (`last_used_at`).
    pub async fn service_status(&self, instance: &str, touch: bool) -> AppResult<ServiceStatus> {
        self.services.status(instance, touch).await
    }

    /// Idle state of an instance, for the supervisor.
    pub async fn service_idle_state(&self, instance: &str) -> AppResult<IdleState> {
        self.services
            .idle_state(instance, self.ports.clock.now())
            .await
    }

    /// `ready` instances whose lease has run out, for the supervisor.
    pub async fn service_expired_leases(&self) -> AppResult<Vec<ServiceInstance>> {
        self.services.expired_leases(self.ports.clock.now()).await
    }

    // --- services: lifecycle ----------------------------------------------------------

    /// BILLABLE. Deploy a service, or return a compatible `ready` instance.
    pub async fn service_deploy(
        &self,
        service: &str,
        mut options: DeployServiceOptions,
        request_id: &str,
    ) -> AppResult<OpResult<ServiceDeployResult>> {
        if options.agent.is_none() {
            options.agent = self.agent_or_actor(None).map(str::to_owned);
        }
        let services = self.services.clone();
        self.run_op(
            OperationKind::ServiceDeploy,
            request_id,
            &format!("service-deploy:{service}"),
            |cancel| async move { services.deploy(service, options, &cancel).await },
        )
        .await
    }

    /// Set the lease to `secs` from now (`None`: the service's default).
    pub async fn service_renew(
        &self,
        instance: &str,
        secs: Option<u64>,
        request_id: &str,
    ) -> AppResult<OpResult<ServiceInstance>> {
        let services = self.services.clone();
        self.run_op(
            OperationKind::ServiceRenew,
            request_id,
            &format!("service-renew:{instance}"),
            |_cancel| async move { services.renew(instance, secs).await },
        )
        .await
    }

    /// Changes the runtime. `stop` mode stops the server (volume and IP
    /// still bill); `release` mode snapshots and destroys the runtime.
    pub async fn service_suspend(
        &self,
        instance: &str,
        reason: &str,
        agent: Option<&str>,
        request_id: &str,
    ) -> AppResult<OpResult<ServiceSuspendResult>> {
        let services = self.services.clone();
        let agent = self.agent_or_actor(agent);
        self.run_op(
            OperationKind::ServiceSuspend,
            request_id,
            &format!("service-suspend:{instance}"),
            |_cancel| async move { services.suspend(instance, reason, agent).await },
        )
        .await
    }

    /// BILLABLE. Resume a suspended instance, behind the budget gate.
    pub async fn service_resume(
        &self,
        instance: &str,
        agent: Option<&str>,
        request_id: &str,
    ) -> AppResult<OpResult<ServiceResumeResult>> {
        let services = self.services.clone();
        let agent = self.agent_or_actor(agent);
        self.run_op(
            OperationKind::ServiceResume,
            request_id,
            &format!("service-resume:{instance}"),
            |cancel| async move { services.resume(instance, agent, &cancel).await },
        )
        .await
    }

    /// DESTRUCTIVE. Destroy the runtime. Retained snapshots are deleted
    /// only with `options.delete_retained`.
    pub async fn service_destroy(
        &self,
        instance: &str,
        options: DestroyOptions,
        agent: Option<&str>,
        request_id: &str,
    ) -> AppResult<OpResult<ServiceDestroyResult>> {
        let services = self.services.clone();
        let agent = self.agent_or_actor(agent);
        self.run_op(
            OperationKind::ServiceDestroy,
            request_id,
            &format!("service-destroy:{instance}"),
            |_cancel| async move { services.destroy(instance, options, agent).await },
        )
        .await
    }

    // --- services: guest --------------------------------------------------------------

    /// Guest write. Run a command or a script on a `ready` instance. Not a
    /// replayable operation: a repeated call runs the command again.
    pub async fn service_execute(
        &self,
        instance: &str,
        request: &RunRequest,
    ) -> AppResult<ServiceRunResult> {
        let result = self.services.execute(instance, request).await?;
        Ok(ServiceRunResult {
            instance: instance.to_owned(),
            result,
        })
    }

    /// Guest write. Start a detached (or persistent) job.
    pub async fn service_job_start(
        &self,
        instance: &str,
        request: &JobRequest,
        request_id: &str,
    ) -> AppResult<OpResult<GuestJob>> {
        let services = self.services.clone();
        self.run_op(
            OperationKind::ServiceGuest,
            request_id,
            &format!("service-job-start:{instance}:{}", request.name),
            |_cancel| async move { services.job_start(instance, request).await },
        )
        .await
    }

    pub async fn service_job_status(&self, instance: &str, job: &str) -> AppResult<JobStatus> {
        self.services.job_status(instance, job).await
    }

    /// A bounded part of a job's log, from `offset_bytes` (`None`: the
    /// tail).
    pub async fn service_job_logs(
        &self,
        instance: &str,
        job: &str,
        offset_bytes: Option<u64>,
        max_bytes: u64,
    ) -> AppResult<JobLogChunk> {
        self.services
            .job_logs(instance, job, offset_bytes, max_bytes)
            .await
    }

    pub async fn service_job_cancel(
        &self,
        instance: &str,
        job: &str,
        request_id: &str,
    ) -> AppResult<OpResult<JobStatus>> {
        let services = self.services.clone();
        self.run_op(
            OperationKind::ServiceGuest,
            request_id,
            &format!("service-job-cancel:{instance}:{job}"),
            |_cancel| async move { services.job_cancel(instance, job).await },
        )
        .await
    }

    pub async fn service_job_list(&self, instance: &str) -> AppResult<Vec<GuestJob>> {
        self.services.job_list(instance).await
    }

    pub async fn service_job_remove(
        &self,
        instance: &str,
        job: &str,
        request_id: &str,
    ) -> AppResult<OpResult<JobRemoved>> {
        let services = self.services.clone();
        self.run_op(
            OperationKind::ServiceGuest,
            request_id,
            &format!("service-job-remove:{instance}:{job}"),
            |_cancel| async move {
                services.job_remove(instance, job).await?;
                Ok(JobRemoved {
                    instance: instance.to_owned(),
                    job: job.to_owned(),
                })
            },
        )
        .await
    }

    /// Guest write. Copy a local file to an absolute path on the guest.
    /// `mode` is the numeric file mode, e.g. `0o644`.
    #[allow(clippy::too_many_arguments)]
    pub async fn service_upload(
        &self,
        instance: &str,
        local_path: &Path,
        remote_path: &str,
        mode: u32,
        sudo: bool,
        max_bytes: Option<u64>,
        request_id: &str,
    ) -> AppResult<OpResult<TransferResult>> {
        let services = self.services.clone();
        self.run_op(
            OperationKind::ServiceGuest,
            request_id,
            &format!("service-upload:{instance}:{remote_path}"),
            |_cancel| async move {
                let bytes = services
                    .upload(
                        instance,
                        GuestContent::LocalFile(local_path.to_path_buf()),
                        remote_path,
                        mode,
                        sudo,
                        max_bytes.unwrap_or(DEFAULT_MAX_TRANSFER_BYTES),
                    )
                    .await?;
                Ok(TransferResult {
                    instance: instance.to_owned(),
                    remote_path: remote_path.to_owned(),
                    local_path: local_path.display().to_string(),
                    bytes,
                })
            },
        )
        .await
    }

    /// Copy a guest file to a new local file. An existing local file is
    /// never replaced.
    pub async fn service_download(
        &self,
        instance: &str,
        remote_path: &str,
        local_path: &Path,
        sudo: bool,
        max_bytes: Option<u64>,
    ) -> AppResult<TransferResult> {
        let bytes = self
            .services
            .download(
                instance,
                remote_path,
                local_path,
                max_bytes.unwrap_or(DEFAULT_MAX_TRANSFER_BYTES),
                sudo,
            )
            .await?;
        Ok(TransferResult {
            instance: instance.to_owned(),
            remote_path: remote_path.to_owned(),
            local_path: local_path.display().to_string(),
            bytes,
        })
    }

    /// Open a local port forward to the instance. The tunnel lives until
    /// it is closed or dropped; it is a live handle, not a stored result.
    pub async fn service_tunnel(
        &self,
        instance: &str,
        spec: &TunnelSpec,
    ) -> AppResult<Box<dyn Tunnel>> {
        if spec.remote_port == 0 {
            return Err(AppError::usage("the remote port must not be 0"));
        }
        self.services.open_tunnel(instance, spec).await
    }

    // --- artifacts --------------------------------------------------------------------

    /// BILLABLE. Deploy a service from its clean image, install, validate,
    /// capture and register the artifact with provenance.
    pub async fn artifact_build(
        &self,
        service: &str,
        mut options: ArtifactBuildOptions,
        request_id: &str,
    ) -> AppResult<OpResult<ArtifactBuildResult>> {
        if options.agent.is_none() {
            options.agent = self.agent_or_actor(None).map(str::to_owned);
        }
        let services = self.services.clone();
        self.run_op(
            OperationKind::ArtifactBuild,
            request_id,
            &format!("artifact-build:{service}"),
            |cancel| async move { services.artifact_build(service, options, &cancel).await },
        )
        .await
    }

    /// BILLABLE. Capture a validated `ready` instance and publish the
    /// snapshot as an artifact.
    pub async fn artifact_capture(
        &self,
        instance: &str,
        mut options: ArtifactCaptureOptions,
        request_id: &str,
    ) -> AppResult<OpResult<ArtifactCaptureResult>> {
        if options.agent.is_none() {
            options.agent = self.agent_or_actor(None).map(str::to_owned);
        }
        let services = self.services.clone();
        self.run_op(
            OperationKind::ArtifactCapture,
            request_id,
            &format!("artifact-capture:{instance}"),
            |cancel| async move { services.artifact_capture(instance, options, &cancel).await },
        )
        .await
    }
}
