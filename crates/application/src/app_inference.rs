//! Facade of the inference appliance builder: build, validate, capture,
//! deploy and destroy. The CLI and the MCP server call these methods.
//!
//! Order of a full build (`inference_build`):
//!
//! 1. validate the manifest, the recipe, the secret references and the
//!    upstream capabilities, before anything is created;
//! 2. build: provision with the ordered hardware fallback and run the
//!    recipe (`Lifecycle::build`, budget gate first);
//! 3. validate on the guest, reboot, validate again, validate from outside;
//! 4. capture the boot volume (the recipe seals the image first);
//! 5. restore the snapshot on a fresh instance and repeat the validation;
//! 6. only then mark the appliance `validated`;
//! 7. destroy the temporary runtimes and verify the cleanup.
//!
//! A failure after step 2 destroys the runtimes when the manifest says
//! `cleanup_on_failure`, and otherwise names the command that does.

use crate::app::{App, OpResult};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::estimates::{RunActual, RunEstimate};
use crate::factory::CaptureOptions;
use crate::inference_build::*;
use crate::lifecycle::cleanup::CleanupReport;
use crate::lifecycle::deploy::{DeployOptions, DeployOutcome, store_error};
use crate::ports::*;
use crate::records::*;
use crate::redact::sanitize;
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InferenceBuildOptions {
    /// Stop after the build validation and keep the runtime.
    pub no_capture: bool,
    /// Capture without proving inference from a restored instance. The
    /// appliance then stays `captured`, never `validated`.
    pub skip_restore_validation: bool,
}

/// What the manifest compiles to. Nothing is created or registered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferencePlan {
    pub appliance: String,
    pub version: String,
    pub profile: String,
    pub zone: String,
    pub image: String,
    pub root_volume_gb: u32,
    /// Ordered hardware fallback list.
    pub instance_types: Vec<String>,
    pub build_environment: String,
    pub recipe: String,
    pub recipe_version: String,
    pub snap: String,
    pub snapshot_name: String,
    pub protect_snapshot: bool,
    pub public_endpoint: String,
    /// Names of the secret references. Never a value.
    pub secret_references: Vec<String>,
    pub phases: Vec<String>,
    pub notes: Vec<String>,
    /// Expected duration and cost of the build, from the estimates file.
    #[serde(default)]
    pub estimate: Option<RunEstimate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCleanup {
    /// `build` or `restore`.
    pub role: String,
    pub deployment: DeploymentId,
    pub clean: bool,
    pub remaining: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemainingRuntime {
    pub environment: String,
    pub deployment: DeploymentId,
    pub state: String,
    pub hardware: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferenceBuildReport {
    pub appliance: String,
    pub state: ApplianceState,
    pub hardware: Option<String>,
    pub steps: Vec<StepReport>,
    pub build_validation: Option<ApplianceValidation>,
    pub artifact: Option<ApplianceArtifact>,
    pub restore_validation: Option<ApplianceValidation>,
    pub cleanup: Vec<RuntimeCleanup>,
    /// Runtimes of this appliance that still exist and still bill.
    pub remaining: Vec<RemainingRuntime>,
    pub warnings: Vec<String>,
    /// How to reach each runtime that is still running, with its
    /// generated API key. Empty when the build cleaned up after itself.
    #[serde(default)]
    pub access: Vec<ApplianceAccess>,
    /// Seconds during which the restore runtime existed next to the build
    /// runtime: instance time billed on top of the run's duration.
    #[serde(default)]
    pub restore_seconds: i64,
    /// What the run was expected to take and cost, and what it took.
    #[serde(default)]
    pub estimate: Option<RunEstimate>,
    #[serde(default)]
    pub actual: Option<RunActual>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferenceDeployReport {
    pub appliance: String,
    pub deployment: DeploymentId,
    pub reused: bool,
    pub hardware: Option<String>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub validation: Option<ApplianceValidation>,
    pub billing_warning: String,
    pub warnings: Vec<String>,
    /// Endpoint, generated API key and certificate of the runtime.
    #[serde(default)]
    pub access: Option<ApplianceAccess>,
    /// What the deployment was expected to take and cost, and what it took.
    #[serde(default)]
    pub estimate: Option<RunEstimate>,
    #[serde(default)]
    pub actual: Option<RunActual>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceDestroyReport {
    pub appliance: String,
    pub destroyed: Vec<RuntimeCleanup>,
    /// The snapshot is never deleted by `destroy`.
    pub snapshot_kept: Option<String>,
    pub remaining: Vec<RemainingRuntime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceRemoveReport {
    pub appliance: String,
    pub environments_removed: Vec<String>,
    /// Name and ID of the snapshot that was permanently deleted.
    pub snapshot_deleted: Option<String>,
}

/// Names of the inference snap operations in the estimates file.
pub mod op {
    pub const BUILD: &str = "inference-snap.build";
    pub const DEPLOY: &str = "inference-snap.deploy";
    pub const VALIDATE: &str = "inference-snap.validate";
    pub const CAPTURE: &str = "inference-snap.capture";
    pub const DESTROY: &str = "inference-snap.destroy";
}

fn cleanup_summary(role: &str, report: &CleanupReport) -> RuntimeCleanup {
    RuntimeCleanup {
        role: role.to_owned(),
        deployment: report.deployment,
        clean: report.is_clean(),
        remaining: report
            .remaining
            .iter()
            .map(|r| format!("{r:?}"))
            .map(|s| sanitize(&s))
            .collect(),
    }
}

const PHASES: [&str; 7] = [
    "validate the manifest, secret references and upstream capabilities",
    "provision with the ordered hardware fallback, in the configured zone only",
    "install and configure the snap, the proxy and the firewall (recipe)",
    "validate on the guest, reboot, validate again, validate from outside",
    "seal the image, stop the instance, snapshot the boot volume",
    "restore the snapshot on a fresh instance and repeat the validation",
    "register the validated snapshot and destroy the temporary runtimes",
];

impl App {
    // --- records ------------------------------------------------------------------

    async fn appliance_save(&self, record: &mut ApplianceRecord) -> AppResult<()> {
        let now = self.ports.clock.now();
        record.updated_at = now;
        let json = serde_json::to_string(record)
            .map_err(|e| AppError::failure(format!("appliance record cannot be stored: {e}")))?;
        self.ports
            .catalog
            .put_document(DOC_KIND, &record.name, &json, now)
            .await
            .map_err(store_error)
    }

    /// Every appliance record, by name.
    pub async fn inference_list(&self) -> AppResult<Vec<ApplianceRecord>> {
        let rows = self
            .ports
            .catalog
            .list_documents(DOC_KIND)
            .await
            .map_err(store_error)?;
        let mut records = Vec::new();
        for (key, json) in rows {
            let record: ApplianceRecord = serde_json::from_str(&json).map_err(|e| {
                AppError::failure(format!("appliance record {key} is unreadable: {e}"))
            })?;
            records.push(record);
        }
        records.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(records)
    }

    /// Find an appliance by name, snapshot name or snapshot ID.
    pub async fn inference_show(&self, reference: &str) -> AppResult<ApplianceRecord> {
        let mut found: Vec<ApplianceRecord> = self
            .inference_list()
            .await?
            .into_iter()
            .filter(|r| r.matches(reference))
            .collect();
        match found.len() {
            0 => Err(AppError::usage(format!(
                "no inference appliance is named {reference:?}; `inference-snap list` shows them"
            ))),
            1 => Ok(found.remove(0)),
            n => Err(AppError::usage(format!(
                "{reference:?} matches {n} appliances; use the appliance name"
            ))),
        }
    }

    async fn open_deployments(&self, environment: &str) -> AppResult<Vec<DeploymentRecord>> {
        Ok(self
            .ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?
            .into_iter()
            .filter(|d| d.environment.as_str() == environment && d.state != DeploymentState::Closed)
            .collect())
    }

    async fn remaining_runtimes(
        &self,
        record: &ApplianceRecord,
    ) -> AppResult<Vec<RemainingRuntime>> {
        let mut out = Vec::new();
        for environment in record.runtime_environments() {
            for d in self.open_deployments(&environment).await? {
                out.push(RemainingRuntime {
                    environment: environment.clone(),
                    deployment: d.id,
                    state: d.state.to_string(),
                    hardware: d.selected_hardware.as_ref().map(|h| h.as_str().to_owned()),
                    note: format!(
                        "still exists and may still bill; remove it with `scaleway-client inference-snap destroy --env {}`",
                        record.name
                    ),
                });
            }
        }
        Ok(out)
    }

    async fn deployment_record(&self, id: &DeploymentId) -> AppResult<DeploymentRecord> {
        self.ports
            .catalog
            .get_deployment(id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::failure(format!("deployment {id} is not recorded")))
    }

    // --- manifest -----------------------------------------------------------------

    fn inference_profile(&self, manifest: &InferenceManifest) -> AppResult<crate::config::Profile> {
        Ok(self
            .config
            .profile(manifest.environment.profile.as_deref())?
            .clone())
    }

    /// The manifest of an appliance described by its snap name alone, with
    /// the zone of the default profile unless the request names one.
    pub fn inference_manifest_for_snap(
        &self,
        request: &SnapRequest,
    ) -> AppResult<InferenceManifest> {
        let profile = self.config.profile(None)?;
        InferenceManifest::for_snap(request, profile.zone.as_str())
    }

    /// What a full build of this manifest is expected to take and cost, on
    /// the first hardware of its list.
    async fn inference_build_estimate(&self, manifest: &InferenceManifest) -> RunEstimate {
        self.estimate_book().await.estimate(
            op::BUILD,
            &manifest.inference.snap,
            manifest.compute.instance_types.first().map(String::as_str),
            Some(manifest.storage.size_gb),
            false,
        )
    }

    /// What an operation on an existing appliance is expected to take and
    /// cost: `deploy`, `validate`, `capture` or `destroy`. Read only.
    pub async fn inference_estimate(
        &self,
        operation: &str,
        reference: &str,
        hardware: Option<&str>,
    ) -> AppResult<RunEstimate> {
        let record = self.inference_show(reference).await?;
        let name = match operation {
            "deploy" => op::DEPLOY,
            "validate" => op::VALIDATE,
            "capture" => op::CAPTURE,
            "destroy" => op::DESTROY,
            "build" => op::BUILD,
            other => {
                return Err(AppError::usage(format!(
                    "no estimate exists for {other:?}; use build, deploy, validate, capture or destroy"
                )));
            }
        };
        // The hardware asked for, else the one the appliance was proven
        // on, else the first of its list.
        let hardware = hardware
            .map(str::to_owned)
            .or_else(|| {
                record
                    .artifact
                    .as_ref()
                    .and_then(|a| a.validated_hardware.first().cloned())
            })
            .or_else(|| record.manifest.compute.instance_types.first().cloned());
        let snapshot_gb =
            matches!(name, op::BUILD | op::CAPTURE).then_some(record.manifest.storage.size_gb);
        Ok(self.estimate_book().await.estimate(
            name,
            &record.manifest.inference.snap,
            hardware.as_deref(),
            snapshot_gb,
            name == op::DEPLOY,
        ))
    }

    /// Validate a manifest against this installation. Reads only local
    /// state: nothing is created, registered or sent to a cloud.
    pub async fn inference_plan(&self, manifest: &InferenceManifest) -> AppResult<InferencePlan> {
        let profile = self.inference_profile(manifest)?;
        let build = manifest.build_environment(self.config.default_profile.as_str())?;
        let draft = build.to_revision(1, &self.config.default_cost)?;
        let installer = draft
            .installer
            .as_ref()
            .ok_or_else(|| AppError::failure("the build environment has no installer"))?;
        if self
            .ports
            .installers
            .get(&installer.recipe, &installer.version)
            .is_none()
        {
            return Err(AppError::unsupported(format!(
                "installer recipe {} version {} is not available in this build",
                installer.recipe, installer.version
            )));
        }
        // Compile the appliance environment too, so that a mistake there
        // shows before a GPU is rented. The snapshot ID is a placeholder.
        manifest
            .appliance_environment(
                self.config.default_profile.as_str(),
                "00000000-0000-0000-0000-000000000000",
                manifest.inference.model.as_deref().unwrap_or("unknown"),
            )?
            .to_revision(1, &self.config.default_cost)?;
        let mut notes = vec![
            "the image label, the snap's commands and the hardware compatibility are verified \
             when the build runs, not by this plan"
                .to_owned(),
            "the API key is generated by this client for each build and each deployment, handed \
             to whoever asked for it, and never stored in the snapshot"
                .to_owned(),
        ];
        match manifest.snap_info() {
            Some(info) => notes.push(format!(
                "snap {} ({}) is in the inference snaps documentation: its API listens on port \
                 {}; engines and the model identifier are read from the installed snap",
                info.name, info.title, info.api_port
            )),
            None => notes.push(match manifest.inference.backend_port {
                Some(port) => format!(
                    "snap {} is not in the inference snaps documentation this build knows; the \
                     manifest sets its port to {port}",
                    manifest.inference.snap
                ),
                None => format!(
                    "snap {} is not in the inference snaps documentation this build knows; its \
                     port is read from the installed snap and left as it is",
                    manifest.inference.snap
                ),
            }),
        }
        match manifest.transport() {
            Transport::Http => notes.push(
                "plain HTTP on port 80: the API key and the conversation travel unencrypted"
                    .to_owned(),
            ),
            Transport::HttpsSelfSigned => notes.push(
                "HTTPS on port 443 with a certificate generated on each instance; the \
                 certificate is returned with the API key so that clients can trust it"
                    .to_owned(),
            ),
            Transport::HttpsSupplied => {
                if manifest
                    .network
                    .tls
                    .as_ref()
                    .is_some_and(|t| t.public_host.is_none())
                {
                    notes.push(
                        "no network.tls.public_host: external checks are skipped, because the \
                         supplied certificate cannot be verified against a bare IP address"
                            .to_owned(),
                    );
                }
            }
        }
        Ok(InferencePlan {
            appliance: manifest.name().to_owned(),
            version: manifest.environment.version.clone(),
            profile: profile.name.as_str().to_owned(),
            zone: manifest.compute.zone.clone(),
            image: manifest.compute.image.clone(),
            root_volume_gb: manifest.storage.size_gb,
            instance_types: manifest.compute.instance_types.clone(),
            build_environment: manifest.build_environment_name(),
            recipe: installer.recipe.clone(),
            recipe_version: installer.version.clone(),
            snap: manifest.inference.snap.clone(),
            snapshot_name: manifest.storage.snapshot_name.clone(),
            protect_snapshot: manifest.storage.protect_snapshot,
            public_endpoint: format!(
                "{}://<instance address>:{}/v1",
                manifest.scheme().as_str(),
                manifest.public_port()
            ),
            secret_references: build.secrets.values().cloned().collect(),
            phases: PHASES.iter().map(|p| (*p).to_owned()).collect(),
            notes,
            estimate: Some(self.inference_build_estimate(manifest).await),
        })
    }

    /// Checks that need the secret store and the upstream, still before
    /// any mutation: every secret reference resolves, and the upstream
    /// offers the operations a capture needs.
    async fn inference_preflight(
        &self,
        manifest: &InferenceManifest,
        profile: &crate::config::Profile,
        capture: bool,
    ) -> AppResult<()> {
        let build = manifest.build_environment(self.config.default_profile.as_str())?;
        for (name, reference) in &build.secrets {
            // Generated when the build starts; nothing to resolve yet.
            if reference.starts_with(GENERATED_SCHEME) {
                continue;
            }
            self.ports
                .credentials
                .resolve(reference)
                .await
                .map_err(|e| {
                    AppError::usage(format!("secret reference {name} ({reference}): {e}"))
                })?;
        }
        if capture {
            let zone = Zone::new(manifest.compute.zone.clone())
                .map_err(|e| AppError::usage(format!("compute.zone: {e}")))?;
            let scope = profile.scope_in(&zone);
            let caps = self
                .ports
                .capabilities
                .capabilities(&scope)
                .await
                .map_err(|e| AppError::from_class(e.class, e.to_string()))?;
            let missing = caps.missing(&[
                LogicalOp::ServerCreate,
                LogicalOp::ServerStop,
                LogicalOp::ServerDelete,
                LogicalOp::SnapshotCreate,
                LogicalOp::SnapshotGet,
            ]);
            if !missing.is_empty() {
                let names: Vec<String> = missing.iter().map(|o| o.name()).collect();
                return Err(AppError::unsupported(format!(
                    "the installed upstream lacks operations this build needs: {}",
                    names.join(", ")
                )));
            }
        }
        Ok(())
    }

    /// The generated API key of one environment of an appliance.
    async fn inference_token(&self, environment: &str) -> AppResult<secrecy::SecretString> {
        let reference = api_key_reference(environment);
        self.ports
            .credentials
            .resolve(&reference)
            .await
            .map_err(|e| {
                AppError::failure(format!(
                    "the generated API key of {environment} ({reference}) cannot be read: {e}"
                ))
            })
    }

    /// Generate a new API key for one environment, replacing an older one.
    async fn inference_new_key(&self, environment: &str) -> AppResult<()> {
        self.ports
            .credentials
            .generate(&api_key_name(environment))
            .await
            .map(|_| ())
            .map_err(|e| {
                AppError::failure(format!(
                    "an API key for {environment} could not be generated: {e}"
                ))
            })
    }

    /// Remove the generated keys of environments that have no runtime
    /// left. A key of a running runtime is kept.
    async fn inference_forget_unused_keys(&self, record: &ApplianceRecord) {
        for environment in record.runtime_environments() {
            if matches!(self.open_deployments(&environment).await, Ok(open) if open.is_empty()) {
                let _ = self
                    .ports
                    .credentials
                    .forget(&api_key_name(&environment))
                    .await;
            }
        }
    }

    /// How to reach every running runtime of an appliance, with the
    /// generated API key of each. This is the one place a secret value
    /// leaves the client: it goes to whoever asked for the appliance.
    pub async fn inference_access(&self, reference: &str) -> AppResult<Vec<ApplianceAccess>> {
        let record = self.inference_show(reference).await?;
        let mut out = Vec::new();
        for environment in record.runtime_environments() {
            for d in self.open_deployments(&environment).await? {
                if d.state != DeploymentState::Ready {
                    continue;
                }
                let facts = record
                    .validations()
                    .find(|v| v.deployment == d.id)
                    .map(|v| &v.facts);
                let self_signed = record.manifest.transport() == Transport::HttpsSelfSigned;
                let fact = |key: &str| {
                    facts
                        .filter(|_| self_signed)
                        .and_then(|f| f.get(key).cloned())
                };
                let api_key = self
                    .inference_token(&environment)
                    .await
                    .ok()
                    .map(|k| secrecy::ExposeSecret::expose_secret(&k).to_owned());
                let endpoint = d.endpoint_base_url.clone().or_else(|| {
                    d.public_ipv4.as_ref().map(|ip| {
                        format!(
                            "{}://{ip}:{}/v1",
                            record.manifest.scheme().as_str(),
                            record.manifest.public_port()
                        )
                    })
                });
                out.push(ApplianceAccess {
                    environment: environment.clone(),
                    deployment: d.id,
                    endpoint,
                    model: facts
                        .and_then(|f| f.get(fact::MODEL).cloned())
                        .or_else(|| record.artifact.as_ref().and_then(|a| a.model.clone())),
                    note: match (&api_key, record.manifest.transport()) {
                        (None, _) => "the generated API key of this runtime is not in the key \
                                      store of this machine"
                            .to_owned(),
                        (Some(_), Transport::Http) => "send the header `Authorization: Bearer \
                                                       <api_key>`; plain HTTP: the key travels \
                                                       unencrypted"
                            .to_owned(),
                        (Some(_), Transport::HttpsSelfSigned) => {
                            "send the header `Authorization: Bearer <api_key>`; trust \
                             tls_certificate_pem (generated on this instance) instead of \
                             switching verification off"
                                .to_owned()
                        }
                        (Some(_), Transport::HttpsSupplied) => {
                            "send the header `Authorization: Bearer <api_key>`".to_owned()
                        }
                    },
                    api_key,
                    tls_certificate_pem: fact(fact::TLS_CERTIFICATE_PEM),
                    tls_certificate_sha256: fact(fact::TLS_CERTIFICATE_SHA256),
                });
            }
        }
        Ok(out)
    }

    /// The certificate a running appliance generated, for the deployment
    /// `id`. `None` for anything that is not such a runtime.
    pub(crate) async fn inference_trusted_certificate(&self, id: DeploymentId) -> Option<String> {
        let records = self.inference_list().await.ok()?;
        records
            .iter()
            .filter(|r| r.manifest.transport() == Transport::HttpsSelfSigned)
            .flat_map(|r| r.validations())
            .find(|v| v.deployment == id)
            .and_then(|v| v.facts.get(fact::TLS_CERTIFICATE_PEM).cloned())
    }

    async fn inference_run_validation(
        &self,
        manifest: &InferenceManifest,
        env: &EnvironmentRevision,
        deployment: &DeploymentRecord,
        reboot: bool,
        expected_fingerprint: Option<String>,
        cancel: &CancellationToken,
    ) -> AppResult<ApplianceValidation> {
        let token = self.inference_token(env.id.as_str()).await?;
        let options = ValidateOptions {
            reboot,
            expected_fingerprint,
            external: Some(manifest.external_spec(token, manifest.inference.model.clone())?),
        };
        self.lifecycle
            .validate_appliance(deployment, env, &options, cancel)
            .await
    }

    /// Destroy runtimes after a failure when the manifest asks for it, and
    /// build the error that says what happened to them.
    async fn inference_fail(
        &self,
        record: &mut ApplianceRecord,
        profile: &crate::config::Profile,
        runtimes: &[(&str, DeploymentId)],
        error: AppError,
    ) -> AppError {
        let name = record.name.clone();
        let mut message = error.message.clone();
        let mut unclean = false;
        if record.manifest.lifecycle.cleanup_on_failure {
            for (role, id) in runtimes {
                match self.lifecycle.destroy(profile, id).await {
                    Ok(report) if report.is_clean() => {
                        message.push_str(&format!("; the {role} runtime {id} was destroyed"));
                    }
                    Ok(_) | Err(_) => {
                        unclean = true;
                        message.push_str(&format!(
                            "; cleanup of the {role} runtime {id} could NOT be verified"
                        ));
                    }
                }
            }
        } else if self
            .remaining_runtimes(record)
            .await
            .map(|left| !left.is_empty())
            .unwrap_or(true)
        {
            // Also covers a recipe failure inside `Lifecycle::build`,
            // which retains the runtime under the same policy.
            message.push_str(
                "; the runtime was kept for inspection (cleanup_on_failure = false) and still bills",
            );
        }
        self.inference_forget_unused_keys(record).await;
        record.state = ApplianceState::Failed;
        record.last_error = Some(sanitize(&message));
        if let Err(e) = self.appliance_save(record).await {
            message.push_str(&format!("; the appliance record could not be updated: {e}"));
        }
        let kind = if unclean {
            ErrorKind::CleanupIncomplete
        } else {
            error.kind
        };
        let failed = AppError::new(kind, message);
        if unclean || !record.manifest.lifecycle.cleanup_on_failure {
            failed.with_recovery(format!(
                "scaleway-client inference-snap destroy --env {name}"
            ))
        } else {
            failed
        }
    }

    // --- build --------------------------------------------------------------------

    /// Build an appliance from its manifest: the whole workflow, or only
    /// up to a validated build runtime with `no_capture`.
    pub async fn inference_build(
        &self,
        manifest: &InferenceManifest,
        options: InferenceBuildOptions,
        request_id: &str,
    ) -> AppResult<OpResult<InferenceBuildReport>> {
        // Fail before anything is written or created (CFG-02).
        self.inference_plan(manifest).await?;
        let profile = self.inference_profile(manifest)?;
        self.inference_preflight(manifest, &profile, !options.no_capture)
            .await?;
        if let Ok(existing) = self.inference_show(manifest.name()).await
            && let Some(artifact) = &existing.artifact
            && artifact.snapshot_name == manifest.storage.snapshot_name
        {
            return Err(AppError::usage(format!(
                "appliance {} already has the snapshot {} ({}); a snapshot is never rebuilt in \
                 place. Change storage.snapshot_name (for example a new version) to build again",
                existing.name, artifact.snapshot_name, artifact.snapshot_id
            )));
        }
        let manifest = manifest.clone();
        let name = manifest.name().to_owned();
        let snap = manifest.inference.snap.clone();
        let estimate = self.inference_build_estimate(&manifest).await;
        let started = self.ports.clock.now().seconds();
        let mut done = self
            .run_op(
                OperationKind::Build,
                request_id,
                &format!("inference-build:{}", manifest.name()),
                |cancel| async move {
                    self.inference_build_run(&manifest, &profile, options, &cancel)
                        .await
                },
            )
            .await?;
        // Read from the key store now: the stored operation result never
        // holds a key.
        done.result.access = self.inference_access(&name).await.unwrap_or_default();
        done.result.estimate = Some(estimate);
        if !done.replayed {
            let took = self.ports.clock.now().seconds().saturating_sub(started);
            let compute = took + done.result.restore_seconds;
            let hardware = done.result.hardware.clone();
            let mut seen: Vec<DeploymentId> =
                done.result.cleanup.iter().map(|c| c.deployment).collect();
            seen.extend(done.result.build_validation.iter().map(|v| v.deployment));
            // Only a complete build is a sample of "a build": one that
            // stopped before the capture took less.
            if done.result.artifact.is_some() {
                self.observe_run(op::BUILD, &snap, hardware.as_deref(), took, compute, &seen)
                    .await;
            }
            done.result.actual = Some(self.estimate_book().await.actual(
                u64::try_from(took).unwrap_or(0),
                u64::try_from(compute).unwrap_or(0),
                hardware.as_deref(),
            ));
        }
        Ok(done)
    }

    async fn inference_build_run(
        &self,
        manifest: &InferenceManifest,
        profile: &crate::config::Profile,
        options: InferenceBuildOptions,
        cancel: &CancellationToken,
    ) -> AppResult<InferenceBuildReport> {
        let lifecycle = &self.lifecycle;
        let draft = manifest
            .build_environment(self.config.default_profile.as_str())?
            .to_revision(1, &self.config.default_cost)?;
        let env = lifecycle.register_revision(draft).await?;
        let mut record = ApplianceRecord::new(manifest.clone(), self.ports.clock.now());
        self.appliance_save(&mut record).await?;

        // Provision (ordered fallback, one zone) and run the recipe. A
        // provisioning failure compensates inside `Lifecycle`; a recipe
        // failure applies the environment's build cleanup policy, which
        // mirrors `cleanup_on_failure`.
        self.authorize_environment(profile, &env, "inference.build", DeploymentPurpose::Build)
            .await?;
        // The key of the build runtime. It is sealed out of the image
        // before the capture and forgotten with the runtime.
        self.inference_new_key(env.id.as_str()).await?;
        let built = match lifecycle.build(profile, &env, None, cancel).await {
            Ok(b) => b,
            Err(e) => return Err(self.inference_fail(&mut record, profile, &[], e).await),
        };
        let deployment = self.deployment_record(&built.deployment).await?;
        record.build_deployment = Some(deployment.id);
        self.appliance_save(&mut record).await?;
        let build_runtime = [("build", deployment.id)];

        let validation = match self
            .inference_run_validation(
                manifest,
                &env,
                &deployment,
                manifest.lifecycle.reboot_validation,
                None,
                cancel,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                return Err(self
                    .inference_fail(&mut record, profile, &build_runtime, e)
                    .await);
            }
        };
        record.build_validation = Some(validation.clone());
        if !validation.passed {
            let error = AppError::from_class(
                FailureClass::Health,
                format!(
                    "build validation failed: {}",
                    validation.failures().join("; ")
                ),
            );
            return Err(self
                .inference_fail(&mut record, profile, &build_runtime, error)
                .await);
        }
        record.state = ApplianceState::Built;
        record.last_error = None;
        self.appliance_save(&mut record).await?;

        let mut report = InferenceBuildReport {
            appliance: record.name.clone(),
            state: record.state,
            hardware: validation.hardware.clone(),
            steps: built.steps,
            build_validation: Some(validation),
            artifact: None,
            restore_validation: None,
            cleanup: Vec::new(),
            remaining: Vec::new(),
            warnings: built.warnings,
            access: Vec::new(),
            restore_seconds: 0,
            estimate: None,
            actual: None,
        };
        if options.no_capture {
            report.remaining = self.remaining_runtimes(&record).await?;
            report.warnings.push(format!(
                "the build runtime {} is still running and still bills; capture it with \
                 `scaleway-client inference-snap capture --env {}` or remove it with `inference-snap destroy`",
                deployment.id, record.name
            ));
            return Ok(report);
        }
        self.inference_capture_run(
            &mut record,
            profile,
            &deployment,
            built.endpoints,
            options.skip_restore_validation,
            &mut report,
            cancel,
        )
        .await?;
        Ok(report)
    }

    /// Capture, restore validation, registration and cleanup.
    #[allow(clippy::too_many_arguments)]
    async fn inference_capture_run(
        &self,
        record: &mut ApplianceRecord,
        profile: &crate::config::Profile,
        deployment: &DeploymentRecord,
        endpoints: Vec<EndpointDef>,
        skip_restore_validation: bool,
        report: &mut InferenceBuildReport,
        cancel: &CancellationToken,
    ) -> AppResult<()> {
        let lifecycle = &self.lifecycle;
        let manifest = record.manifest.clone();
        let build_runtime = [("build", deployment.id)];
        let Some(validation) = record.build_validation.clone().filter(|v| v.passed) else {
            return Err(AppError::usage(format!(
                "appliance {} has no passed build validation; run `inference-snap validate --env {}` first",
                record.name, record.name
            )));
        };

        // 1. Capture. The recipe seals the image (no API key inside)
        //    before the instance is stopped.
        let size = self
            .budget(profile)
            .deployment_volume_bytes(&deployment.id)
            .await;
        self.authorize_storage(
            profile,
            "inference.capture",
            &deployment.id.to_string(),
            crate::budget::StorageKind::Snapshot,
            size,
        )
        .await?;
        let capture = CaptureOptions {
            application: Some(manifest.inference.snap.clone()),
            application_version: validation
                .facts
                .get(fact::SNAP_REVISION)
                .cloned()
                .or_else(|| Some(manifest.environment.version.clone())),
            unprotected: !manifest.storage.protect_snapshot,
            snapshot_name: Some(manifest.storage.snapshot_name.clone()),
        };
        let mut artifact = match lifecycle.capture(profile, &deployment.id, &capture).await {
            Ok(a) => a,
            Err(e) => {
                return Err(self
                    .inference_fail(record, profile, &build_runtime, e)
                    .await);
            }
        };
        let mut meta = appliance_artifact(
            &manifest,
            &artifact,
            &validation,
            endpoints,
            self.ports.clock.now(),
        );
        artifact.os = match (&meta.os, &meta.os_version) {
            (Some(os), Some(version)) => Some(format!("{os} {version}")),
            (os, _) => os.clone(),
        };
        artifact.architecture = meta.architecture.clone();
        self.ports
            .catalog
            .put_artifact(&artifact)
            .await
            .map_err(store_error)?;
        record.artifact = Some(meta.clone());
        record.state = ApplianceState::Captured;
        self.appliance_save(record).await?;
        report.state = record.state;
        report.artifact = Some(meta.clone());

        // 2. The appliance environment boots from the snapshot.
        let model = meta
            .model
            .clone()
            .ok_or_else(|| AppError::failure("the build recorded no model identifier"));
        let app_env = match model.and_then(|model| {
            manifest
                .appliance_environment(
                    self.config.default_profile.as_str(),
                    &meta.snapshot_id,
                    &model,
                )?
                .to_revision(1, &self.config.default_cost)
        }) {
            Ok(draft) => lifecycle.register_revision(draft).await?,
            Err(e) => {
                return Err(self
                    .inference_fail(record, profile, &build_runtime, e)
                    .await);
            }
        };

        // 3. Restore on a fresh instance and repeat the validation. The
        //    appliance is not `validated` before this passes.
        let restore = manifest.lifecycle.validate_snapshot_restore && !skip_restore_validation;
        let restore_started = self.ports.clock.now().seconds();
        if restore {
            let outcome = async {
                self.authorize_environment(
                    profile,
                    &app_env,
                    "inference.restore_validation",
                    DeploymentPurpose::Deploy,
                )
                .await?;
                // A key of its own for the restore runtime.
                self.inference_new_key(app_env.id.as_str()).await?;
                lifecycle
                    .deploy(
                        profile,
                        &app_env,
                        DeployOptions {
                            plan_only: false,
                            purpose: DeploymentPurpose::Deploy,
                        },
                        cancel,
                    )
                    .await
            }
            .await;
            let restored = match outcome {
                Ok(DeployOutcome::Ready { deployment }) => deployment.deployment,
                Ok(DeployOutcome::Plan { .. }) => {
                    let e = AppError::failure("restore validation did not produce a runtime");
                    return Err(self
                        .inference_fail(record, profile, &build_runtime, e)
                        .await);
                }
                Err(e) => {
                    let e = AppError::new(
                        e.kind,
                        format!("restore validation could not provision: {}", e.message),
                    );
                    return Err(self
                        .inference_fail(record, profile, &build_runtime, e)
                        .await);
                }
            };
            let both = [("restore", restored.id), ("build", deployment.id)];
            let checked = async {
                lifecycle
                    .finalize_restore(&restored, &app_env, cancel)
                    .await?;
                self.inference_run_validation(
                    &manifest,
                    &app_env,
                    &restored,
                    manifest.lifecycle.reboot_validation,
                    meta.weights_fingerprint.clone(),
                    cancel,
                )
                .await
            }
            .await;
            let restored_validation = match checked {
                Ok(v) => v,
                Err(e) => return Err(self.inference_fail(record, profile, &both, e).await),
            };
            record.restore_validation = Some(restored_validation.clone());
            report.restore_validation = Some(restored_validation.clone());
            if !restored_validation.passed {
                let error = AppError::from_class(
                    FailureClass::Health,
                    format!(
                        "the restored snapshot failed validation, so the appliance is NOT \
                         validated: {}",
                        restored_validation.failures().join("; ")
                    ),
                );
                return Err(self.inference_fail(record, profile, &both, error).await);
            }
            // Validated. Record the hardware that proved it.
            if let Some(hw) = &restored_validation.hardware {
                if !meta.validated_hardware.contains(hw) {
                    meta.validated_hardware.push(hw.clone());
                }
                meta.potential_hardware.retain(|t| t != hw);
                if let Ok(ct) = CommercialType::new(hw.clone())
                    && !artifact.validated_hardware.contains(&ct)
                {
                    artifact.validated_hardware.push(ct);
                }
            }
            artifact.health_evidence = Some(format!(
                "restore validation passed on {}: {}",
                restored_validation.hardware.as_deref().unwrap_or("unknown"),
                restored_validation.check_names().join(", ")
            ));
            self.ports
                .catalog
                .put_artifact(&artifact)
                .await
                .map_err(store_error)?;
            record.artifact = Some(meta.clone());
            record.state = ApplianceState::Validated;
            record.last_error = None;
            self.appliance_save(record).await?;
            report.state = record.state;
            report.artifact = Some(meta.clone());

            // The restore runtime is temporary whatever the manifest says.
            let cleanup = lifecycle.destroy(profile, &restored.id).await?;
            report.cleanup.push(cleanup_summary("restore", &cleanup));
            report.restore_seconds = self
                .ports
                .clock
                .now()
                .seconds()
                .saturating_sub(restore_started);
        } else {
            report.warnings.push(
                "restore validation was skipped: the snapshot is registered as captured, not \
                 validated. `inference-snap deploy` refuses it unless --allow-unvalidated is given"
                    .to_owned(),
            );
        }

        // 4. Remove the build runtime and verify.
        if manifest.lifecycle.cleanup_after_capture {
            let cleanup = lifecycle.destroy(profile, &deployment.id).await?;
            report.cleanup.push(cleanup_summary("build", &cleanup));
            record.build_deployment = None;
            self.appliance_save(record).await?;
        } else {
            report.warnings.push(format!(
                "the build runtime {} was kept (cleanup_after_capture = false); it is stopped but \
                 its volume and IP still bill",
                deployment.id
            ));
        }
        report.remaining = self.remaining_runtimes(record).await?;
        self.inference_forget_unused_keys(record).await;
        if report.cleanup.iter().any(|c| !c.clean) {
            let left: Vec<String> = report
                .cleanup
                .iter()
                .filter(|c| !c.clean)
                .map(|c| format!("{} runtime {}", c.role, c.deployment))
                .collect();
            return Err(AppError::new(
                ErrorKind::CleanupIncomplete,
                format!(
                    "appliance {} is {}, but cleanup could not be verified for: {}; resources may \
                     still bill",
                    record.name,
                    record.state.as_str(),
                    left.join(", ")
                ),
            )
            .with_recovery(format!(
                "scaleway-client inference-snap destroy --env {}",
                record.name
            )));
        }
        Ok(())
    }

    // --- validate -----------------------------------------------------------------

    /// Validate the running runtime of an appliance: its build runtime, or
    /// a runtime deployed from its snapshot.
    pub async fn inference_validate(
        &self,
        name: &str,
        deployment: Option<&str>,
        reboot: bool,
        request_id: &str,
    ) -> AppResult<OpResult<ApplianceValidation>> {
        let mut record = self.inference_show(name).await?;
        let mut open = Vec::new();
        for environment in record.runtime_environments() {
            open.extend(self.open_deployments(&environment).await?);
        }
        let target = match deployment {
            Some(raw) => {
                let id = DeploymentId::parse(raw).map_err(|e| AppError::usage(e.to_string()))?;
                open.into_iter().find(|d| d.id == id).ok_or_else(|| {
                    AppError::usage(format!(
                        "deployment {id} is not an open runtime of appliance {}",
                        record.name
                    ))
                })?
            }
            None => match open.len() {
                0 => {
                    return Err(AppError::usage(format!(
                        "appliance {} has no running runtime to validate",
                        record.name
                    )));
                }
                1 => open.remove(0),
                n => {
                    return Err(AppError::usage(format!(
                        "appliance {} has {n} open runtimes; pass --deployment <id>",
                        record.name
                    )));
                }
            },
        };
        let env = self
            .ports
            .catalog
            .get_environment_revision(&target.environment, target.revision)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                AppError::failure("environment revision of the deployment is missing")
            })?;
        let is_build = target.environment.as_str() == record.build_environment;
        let expected = if is_build {
            None
        } else {
            record
                .artifact
                .as_ref()
                .and_then(|a| a.weights_fingerprint.clone())
        };
        let manifest = record.manifest.clone();
        let snap = manifest.inference.snap.clone();
        let validated = target.id;
        let started = self.ports.clock.now().seconds();
        let done = self
            .run_op(
                OperationKind::Install,
                request_id,
                &format!("inference-validate:{}", target.id),
                |cancel| async move {
                    let validation = self
                        .inference_run_validation(
                            &manifest, &env, &target, reboot, expected, &cancel,
                        )
                        .await?;
                    if is_build && record.artifact.is_none() {
                        record.build_deployment = Some(target.id);
                        record.build_validation = Some(validation.clone());
                        record.state = if validation.passed {
                            ApplianceState::Built
                        } else {
                            ApplianceState::Failed
                        };
                        record.last_error = (!validation.passed)
                            .then(|| sanitize(&validation.failures().join("; ")));
                        self.appliance_save(&mut record).await?;
                    }
                    Ok(validation)
                },
            )
            .await?;
        if !done.replayed {
            let took = self.ports.clock.now().seconds().saturating_sub(started);
            self.observe_run(
                op::VALIDATE,
                &snap,
                done.result.hardware.as_deref(),
                took,
                took,
                &[validated],
            )
            .await;
        }
        Ok(done)
    }

    // --- capture ------------------------------------------------------------------

    /// Capture the validated build runtime of an appliance, prove the
    /// snapshot by a restore, register it and clean up.
    pub async fn inference_capture(
        &self,
        name: &str,
        skip_restore_validation: bool,
        request_id: &str,
    ) -> AppResult<OpResult<InferenceBuildReport>> {
        let mut record = self.inference_show(name).await?;
        if let Some(artifact) = &record.artifact {
            return Err(AppError::usage(format!(
                "appliance {} already has the snapshot {} ({})",
                record.name, artifact.snapshot_name, artifact.snapshot_id
            )));
        }
        let mut open = self.open_deployments(&record.build_environment).await?;
        let deployment = match open.len() {
            1 => open.remove(0),
            0 => {
                return Err(AppError::usage(format!(
                    "appliance {} has no build runtime; run `inference-snap build --no-capture` first",
                    record.name
                )));
            }
            n => {
                return Err(AppError::usage(format!(
                    "appliance {} has {n} open build runtimes; destroy the extra ones first",
                    record.name
                )));
            }
        };
        if record.build_deployment != Some(deployment.id) {
            return Err(AppError::usage(format!(
                "the running build runtime {} was not validated; run `inference-snap validate --env {}` first",
                deployment.id, record.name
            )));
        }
        let profile = self.inference_profile(&record.manifest)?;
        self.inference_preflight(&record.manifest, &profile, true)
            .await?;
        let name = record.name.clone();
        let snap = record.manifest.inference.snap.clone();
        let estimate = self.inference_estimate("capture", &name, None).await.ok();
        let started = self.ports.clock.now().seconds();
        let mut done = self
            .run_op(
                OperationKind::Capture,
                request_id,
                &format!("inference-capture:{}", record.name),
                |cancel| async move {
                    let mut report = InferenceBuildReport {
                        appliance: record.name.clone(),
                        state: record.state,
                        hardware: deployment
                            .selected_hardware
                            .as_ref()
                            .map(|h| h.as_str().to_owned()),
                        steps: Vec::new(),
                        build_validation: record.build_validation.clone(),
                        artifact: None,
                        restore_validation: None,
                        cleanup: Vec::new(),
                        remaining: Vec::new(),
                        warnings: Vec::new(),
                        access: Vec::new(),
                        restore_seconds: 0,
                        estimate: None,
                        actual: None,
                    };
                    let endpoints = vec![EndpointDef {
                        name: ENDPOINT.to_owned(),
                        scheme: record.manifest.scheme(),
                        port: record.manifest.public_port(),
                        base_path: "/v1".to_owned(),
                    }];
                    self.inference_capture_run(
                        &mut record,
                        &profile,
                        &deployment,
                        endpoints,
                        skip_restore_validation,
                        &mut report,
                        &cancel,
                    )
                    .await?;
                    Ok(report)
                },
            )
            .await?;
        done.result.access = self.inference_access(&name).await.unwrap_or_default();
        done.result.estimate = estimate;
        if !done.replayed {
            let took = self.ports.clock.now().seconds().saturating_sub(started);
            let compute = took + done.result.restore_seconds;
            let hardware = done.result.hardware.clone();
            let seen: Vec<DeploymentId> =
                done.result.cleanup.iter().map(|c| c.deployment).collect();
            self.observe_run(
                op::CAPTURE,
                &snap,
                hardware.as_deref(),
                took,
                compute,
                &seen,
            )
            .await;
            done.result.actual = Some(self.estimate_book().await.actual(
                u64::try_from(took).unwrap_or(0),
                u64::try_from(compute).unwrap_or(0),
                hardware.as_deref(),
            ));
        }
        Ok(done)
    }

    // --- deploy -------------------------------------------------------------------

    /// Start an instance from a validated appliance snapshot, inject the
    /// API key and check that inference answers.
    pub async fn inference_deploy(
        &self,
        reference: &str,
        allow_unvalidated: bool,
        request_id: &str,
    ) -> AppResult<OpResult<InferenceDeployReport>> {
        self.inference_deploy_instance(reference, None, &[], allow_unvalidated, request_id)
            .await
    }

    /// The same, for one more instance of the appliance. `instance` is a
    /// short label: each label is an independent runtime with its own
    /// environment (`<appliance>-<label>`), address and API key.
    /// `instance_types`, when not empty, replaces the ordered hardware list
    /// of the appliance for this instance.
    pub async fn inference_deploy_instance(
        &self,
        reference: &str,
        instance: Option<&str>,
        instance_types: &[String],
        allow_unvalidated: bool,
        request_id: &str,
    ) -> AppResult<OpResult<InferenceDeployReport>> {
        let record = self.inference_show(reference).await?;
        let Some(artifact) = record.artifact.clone() else {
            return Err(AppError::usage(format!(
                "appliance {} has no snapshot yet; build it first",
                record.name
            )));
        };
        if record.state != ApplianceState::Validated && !allow_unvalidated {
            return Err(AppError::usage(format!(
                "appliance {} is {}, not validated: inference was never proven from a restore of \
                 snapshot {}. Pass --allow-unvalidated to deploy it anyway",
                record.name,
                record.state.as_str(),
                artifact.snapshot_name
            )));
        }
        let mut record = record;
        let env_name = match instance {
            None => record.name.clone(),
            Some(label) => record.manifest.instance_environment_name(label)?,
        };
        if instance.is_none() && !instance_types.is_empty() {
            return Err(AppError::usage(
                "instance types can be chosen for a labelled instance only; give an instance label",
            ));
        }
        let env = match instance {
            None => self.environment(&record.name).await?,
            Some(_) => {
                let model = artifact
                    .model
                    .clone()
                    .ok_or_else(|| AppError::failure("the appliance recorded no model"))?;
                let mut instance_manifest = record.manifest.instance_environment(
                    self.config.default_profile.as_str(),
                    &artifact.snapshot_id,
                    &model,
                    &env_name,
                )?;
                if !instance_types.is_empty() {
                    instance_manifest.candidates = instance_types
                        .iter()
                        .map(|t| crate::config::CandidateDto {
                            commercial_type: t.clone(),
                            note: None,
                            requires_inference_check: false,
                        })
                        .collect();
                }
                let draft = instance_manifest.to_revision(1, &self.config.default_cost)?;
                let env = self.lifecycle.register_revision(draft).await?;
                // Recorded before anything is created, so that destroy and
                // cleanup always know this environment.
                if !record.instances.contains_key(&env_name) {
                    let mut fresh = self.inference_show(&record.name).await?;
                    fresh.instances.entry(env_name.clone()).or_insert(None);
                    self.appliance_save(&mut fresh).await?;
                    record = fresh;
                }
                env
            }
        };
        let is_instance = instance.is_some();
        let profile = self.profile_for(&env, None)?.clone();
        let lifecycle = self.lifecycle.clone();
        let name = record.name.clone();
        let snap = record.manifest.inference.snap.clone();
        let estimate = self
            .inference_estimate(
                "deploy",
                &name,
                env.candidates.first().map(|c| c.commercial_type.as_str()),
            )
            .await
            .ok();
        let started = self.ports.clock.now().seconds();
        let mut done = self
            .run_op(
            OperationKind::Deploy,
            request_id,
            &format!("inference-deploy:{}", record.name),
            |cancel| async move {
                self.authorize_environment(
                    &profile,
                    &env,
                    "inference.deploy",
                    DeploymentPurpose::Deploy,
                )
                .await?;
                // A new key for a new runtime. A runtime that already runs
                // keeps the key it was given.
                if self.open_deployments(&env_name).await?.is_empty() {
                    self.inference_new_key(&env_name).await?;
                }
                let outcome = lifecycle
                    .deploy(
                        &profile,
                        &env,
                        DeployOptions {
                            plan_only: false,
                            purpose: DeploymentPurpose::Deploy,
                        },
                        &cancel,
                    )
                    .await?;
                let DeployOutcome::Ready { deployment: ready } = outcome else {
                    return Err(AppError::failure("deploy did not produce a runtime"));
                };
                let deployment = ready.deployment.clone();
                let checked = async {
                    if !ready.reused {
                        lifecycle.finalize_restore(&deployment, &env, &cancel).await?;
                    }
                    self.inference_run_validation(
                        &record.manifest,
                        &env,
                        &deployment,
                        false,
                        artifact.weights_fingerprint.clone(),
                        &cancel,
                    )
                    .await
                }
                .await;
                let failure = match &checked {
                    Ok(v) if v.passed => None,
                    Ok(v) => Some(AppError::from_class(
                        FailureClass::Health,
                        format!("the deployed appliance failed validation: {}", v.failures().join("; ")),
                    )),
                    Err(e) => Some(e.clone()),
                };
                if let Some(error) = failure {
                    let mut message = error.message.clone();
                    let mut kind = error.kind;
                    if record.manifest.lifecycle.cleanup_on_failure && !ready.reused {
                        match lifecycle.destroy(&profile, &deployment.id).await {
                            Ok(r) if r.is_clean() => {
                                message.push_str("; the runtime was destroyed");
                            }
                            _ => {
                                kind = ErrorKind::CleanupIncomplete;
                                message.push_str("; cleanup of the runtime could NOT be verified");
                            }
                        }
                    } else {
                        message.push_str("; the runtime was kept and still bills");
                    }
                    self.inference_forget_unused_keys(&record).await;
                    return Err(AppError::new(kind, message).with_recovery(format!(
                        "scaleway-client inference-snap destroy --env {}",
                        record.name
                    )));
                }
                // Several instances may be deployed at the same time: read
                // the record again and change only this instance's entry.
                let mut record = self.inference_show(&record.name).await?;
                if is_instance {
                    record
                        .instances
                        .insert(env_name.clone(), checked.as_ref().ok().cloned());
                } else {
                    record.runtime_validation = checked.as_ref().ok().cloned();
                }
                self.appliance_save(&mut record).await?;
                Ok(InferenceDeployReport {
                    appliance: record.name.clone(),
                    deployment: deployment.id,
                    reused: ready.reused,
                    hardware: deployment
                        .selected_hardware
                        .as_ref()
                        .map(|h| h.as_str().to_owned()),
                    endpoint: deployment.endpoint_base_url.clone(),
                    model: artifact.model.clone(),
                    validation: checked.ok(),
                    billing_warning: format!(
                        "runtime {} is running and bills until `scaleway-client inference-snap destroy --env {}`",
                        deployment.id, record.name
                    ),
                    warnings: ready.warnings.clone(),
                    access: None,
                    estimate: None,
                    actual: None,
                })
            },
        )
        .await?;
        let deployment = done.result.deployment;
        done.result.access = self
            .inference_access(&name)
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|a| a.deployment == deployment);
        done.result.estimate = estimate;
        if !done.replayed {
            let took = self.ports.clock.now().seconds().saturating_sub(started);
            let hardware = done.result.hardware.clone();
            // A runtime that was already up is not a sample of a deployment.
            if !done.result.reused {
                self.observe_run(
                    op::DEPLOY,
                    &snap,
                    hardware.as_deref(),
                    took,
                    took,
                    &[deployment],
                )
                .await;
            }
            done.result.actual = Some(self.estimate_book().await.actual(
                u64::try_from(took).unwrap_or(0),
                u64::try_from(took).unwrap_or(0),
                hardware.as_deref(),
            ));
        }
        Ok(done)
    }

    // --- destroy ------------------------------------------------------------------

    /// Destroy every runtime of an appliance: build runtimes and runtimes
    /// deployed from its snapshot. The snapshot itself is never touched.
    pub async fn inference_destroy(
        &self,
        name: &str,
        request_id: &str,
    ) -> AppResult<OpResult<InferenceDestroyReport>> {
        let mut record = self.inference_show(name).await?;
        let profile = self.inference_profile(&record.manifest)?;
        let mut targets: Vec<(&str, DeploymentRecord)> = Vec::new();
        for d in self.open_deployments(&record.build_environment).await? {
            targets.push(("build", d));
        }
        for d in self.open_deployments(&record.name).await? {
            targets.push(("runtime", d));
        }
        for environment in record.instances.keys() {
            for d in self.open_deployments(environment).await? {
                targets.push(("instance", d));
            }
        }
        let lifecycle = self.lifecycle.clone();
        let snap = record.manifest.inference.snap.clone();
        let had_runtimes = !targets.is_empty();
        let started = self.ports.clock.now().seconds();
        let done = self.run_op(
            OperationKind::Destroy,
            request_id,
            &format!("inference-destroy:{}", record.name),
            |_cancel| async move {
                let mut destroyed = Vec::new();
                for (role, d) in &targets {
                    let report = lifecycle.destroy(&profile, &d.id).await?;
                    destroyed.push(cleanup_summary(role, &report));
                }
                if record.build_deployment.is_some()
                    && destroyed.iter().all(|c| c.clean)
                {
                    record.build_deployment = None;
                    if record.artifact.is_none() {
                        record.state = ApplianceState::Defined;
                    }
                    self.appliance_save(&mut record).await?;
                }
                if destroyed.iter().all(|c| c.clean) {
                    let mut fresh = self.inference_show(&record.name).await?;
                    fresh.runtime_validation = None;
                    for validation in fresh.instances.values_mut() {
                        *validation = None;
                    }
                    self.appliance_save(&mut fresh).await?;
                    record = fresh;
                }
                self.inference_forget_unused_keys(&record).await;
                let report = InferenceDestroyReport {
                    appliance: record.name.clone(),
                    snapshot_kept: record
                        .artifact
                        .as_ref()
                        .map(|a| format!("{} ({})", a.snapshot_name, a.snapshot_id)),
                    remaining: self.remaining_runtimes(&record).await?,
                    destroyed,
                };
                if report.destroyed.iter().any(|c| !c.clean) {
                    return Err(AppError::new(
                        ErrorKind::CleanupIncomplete,
                        format!(
                            "cleanup of appliance {} could not be verified; resources may still bill",
                            record.name
                        ),
                    )
                    .with_recovery(format!(
                        "scaleway-client inference-snap destroy --env {}",
                        record.name
                    )));
                }
                Ok(report)
            },
        )
        .await?;
        // A destroy that had nothing to destroy is not a sample.
        if !done.replayed && had_runtimes {
            let took = self.ports.clock.now().seconds().saturating_sub(started);
            self.observe_run(op::DESTROY, &snap, None, took, 0, &[])
                .await;
        }
        Ok(done)
    }

    // --- remove -------------------------------------------------------------------

    /// Remove an appliance: its environments, its record and, with
    /// `delete_snapshot`, its snapshot, so that nothing of it bills any
    /// more. Refused while a runtime exists. Deleting the snapshot is
    /// permanent; it must be asked for explicitly, and that request is
    /// what lifts the protection of this one artifact.
    pub async fn inference_remove(
        &self,
        name: &str,
        delete_snapshot: bool,
        request_id: &str,
    ) -> AppResult<OpResult<InferenceRemoveReport>> {
        let record = self.inference_show(name).await?;
        let left = self.remaining_runtimes(&record).await?;
        if !left.is_empty() {
            return Err(AppError::usage(format!(
                "appliance {} still has {} runtime(s); run `scaleway-client inference-snap destroy \
                 --env {}` first",
                record.name,
                left.len(),
                record.name
            )));
        }
        if record.artifact.is_some() && !delete_snapshot {
            return Err(AppError::usage(format!(
                "appliance {} has a snapshot. Removing the appliance without it would leave a \
                 snapshot that still bills; pass --delete-snapshot to delete it permanently",
                record.name
            )));
        }
        let profile = self.inference_profile(&record.manifest)?;
        let lifecycle = self.lifecycle.clone();
        self.run_op(
            OperationKind::ArtifactDelete,
            request_id,
            &format!("inference-remove:{}", record.name),
            |_cancel| async move {
                // Environments first: a snapshot that an environment still
                // boots from is never deleted.
                let mut environments_removed = Vec::new();
                for environment in record.runtime_environments() {
                    let Ok(id) = EnvironmentId::new(environment.clone()) else {
                        continue;
                    };
                    let removed = self
                        .ports
                        .catalog
                        .delete_environment(&id)
                        .await
                        .map_err(store_error)?;
                    if removed > 0 {
                        environments_removed.push(environment);
                    }
                }
                let mut snapshot_deleted = None;
                if let Some(meta) = &record.artifact {
                    if let Some(mut artifact) = self
                        .ports
                        .catalog
                        .get_artifact(&meta.snapshot_id)
                        .await
                        .map_err(store_error)?
                        && artifact.protected
                    {
                        artifact.protected = false;
                        self.ports
                            .catalog
                            .put_artifact(&artifact)
                            .await
                            .map_err(store_error)?;
                    }
                    lifecycle
                        .delete_artifact(&profile, &meta.snapshot_id, true)
                        .await?;
                    snapshot_deleted =
                        Some(format!("{} ({})", meta.snapshot_name, meta.snapshot_id));
                }
                self.inference_forget_unused_keys(&record).await;
                self.ports
                    .catalog
                    .delete_document(DOC_KIND, &record.name)
                    .await
                    .map_err(store_error)?;
                Ok(InferenceRemoveReport {
                    appliance: record.name.clone(),
                    environments_removed,
                    snapshot_deleted,
                })
            },
        )
        .await
    }
}
