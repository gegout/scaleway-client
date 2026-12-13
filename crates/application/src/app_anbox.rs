//! Facade of the on-demand Anbox Cloud appliance: `anbox prepare`, `run`,
//! `status`, `open`, `logs`, `adb`, `screenshot`, `stop`, `destroy`.
//!
//! One appliance exists per installation (`anbox-arm64`). Its lifecycle:
//!
//! * **prepare**: discover the cheapest ARM64 instance type that meets the
//!   requirement, build the appliance on Ubuntu 24.04 with the
//!   `anbox-arm64` recipe, validate it, snapshot it, restore the snapshot
//!   on another instance, validate again, and only then call the artifact
//!   reusable;
//! * **run**: restore (or reuse) the appliance, upload the APK, let Anbox
//!   build its application, launch an Android instance with the device
//!   profile, and return a browser link;
//! * **stop / destroy**: the runtime is destroyed with verified cleanup;
//!   the snapshot stays unless its deletion is asked for.
//!
//! Every cloud mutation goes through [`Lifecycle`] and the budget gate, so
//! ownership, the journal, the hardware fallback and cleanup apply as for
//! any other deployment.

use crate::anbox::*;
use crate::app::{App, OpResult};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::estimates::{RunActual, RunEstimate};
use crate::factory::CaptureOptions;
use crate::lifecycle::Lifecycle;
use crate::lifecycle::deploy::{DeployOptions, DeployOutcome, store_error};
use crate::ports::*;
use crate::records::*;
use crate::redact::sanitize;
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// Names of the operations in the estimates file.
pub mod op {
    pub const PREPARE: &str = "anbox.prepare";
    pub const RESTORE: &str = "anbox.restore";
    pub const RUN: &str = "anbox.run";
}

/// One local file given to `anbox run`, already looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApkInput {
    pub path: PathBuf,
    pub archive: ApkArchive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AnboxPrepareOptions {
    /// Keep the restored instance running as the appliance's runtime.
    pub keep_runtime: bool,
    /// Do not prove the snapshot by a restore. The artifact stays `captured`.
    pub skip_restore_validation: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AnboxRunOptions {
    /// Keep the Android instance and its data, and replace the APK in it.
    /// Without it every run starts from a clean application state.
    pub keep_state: bool,
}

/// What `prepare` or `run` would do. Reads only; nothing is created.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnboxPlan {
    pub profile: DeviceProfile,
    pub zone: String,
    /// Hardware in the order it would be tried.
    pub candidates: Vec<HardwareChoice>,
    pub root_volume_gb: u32,
    pub base_image: String,
    pub artifact: Option<String>,
    pub state: AnboxState,
    pub estimate: RunEstimate,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnboxPrepareReport {
    pub state: AnboxState,
    pub zone: String,
    pub hardware: Option<String>,
    pub steps: Vec<StepReport>,
    pub artifact: Option<AnboxArtifact>,
    /// Runtime kept as the running appliance (`keep_runtime`).
    pub runtime: Option<AnboxRuntime>,
    pub cleanup: Vec<String>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub estimate: Option<RunEstimate>,
    #[serde(default)]
    pub actual: Option<RunActual>,
}

/// A browser link to the running Android instance. The link carries a
/// stream gateway token that expires; it is the one secret this report
/// hands to whoever asked, and it is never stored.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnboxLink {
    pub url: String,
    pub expires_minutes: u32,
    pub session: String,
    /// SHA-256 of the endpoint's self-signed certificate. The browser
    /// warns about it once; compare the fingerprint it shows with this.
    pub certificate_sha256: Option<String>,
    pub note: String,
}

impl std::fmt::Debug for AnboxLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnboxLink")
            .field("url", &"[REDACTED]")
            .field("session", &self.session)
            .field("expires_minutes", &self.expires_minutes)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnboxRunReport {
    /// The appliance was restored from its snapshot for this run.
    pub restored: bool,
    pub restore_seconds: Option<i64>,
    pub hardware: Option<String>,
    /// APK metadata and compatibility, as the guest's `aapt` reports it.
    pub apk: serde_json::Value,
    /// What the guest did: application, instance, activity, timings.
    pub run: serde_json::Value,
    pub profile: String,
    pub unavailable: Vec<String>,
    pub warnings: Vec<String>,
    /// Filled in after the operation result was stored.
    #[serde(default)]
    pub link: Option<AnboxLink>,
    pub hourly_eur: Option<String>,
    pub shutdown: String,
    #[serde(default)]
    pub actual: Option<RunActual>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnboxStatus {
    pub state: AnboxState,
    pub profile: String,
    pub artifact: Option<AnboxArtifact>,
    pub runtime: Option<AnboxRuntime>,
    /// The guest's own view, when a runtime is up.
    pub guest: Option<serde_json::Value>,
    pub running_seconds: Option<i64>,
    /// ESTIMATE: hourly rate times running time. Not provider-reported.
    pub estimated_cost_eur: Option<String>,
    pub shutdown: Option<String>,
    pub snapshot_storage_eur_per_day: Option<f64>,
    pub last_error: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnboxCommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnboxStopReport {
    pub destroyed: Vec<String>,
    pub clean: bool,
    pub artifact_kept: Option<String>,
    pub artifact_deleted: Option<String>,
    pub note: String,
}

fn failure_text(out: &GuestOutput) -> String {
    let text = out
        .stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no error text");
    sanitize(text.trim_start_matches("scwc-anbox: "))
}

fn percent(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn text_of(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn guest_file_name(path: &Path, index: usize) -> String {
    let stem: String = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    format!("{index:02}-{stem}")
}

impl App {
    // --- record -------------------------------------------------------------------

    pub(crate) async fn anbox_load(&self) -> AppResult<Option<AnboxRecord>> {
        let rows = self
            .ports
            .catalog
            .list_documents(DOC_KIND)
            .await
            .map_err(store_error)?;
        rows.into_iter()
            .find(|(key, _)| key == ARTIFACT)
            .map(|(_, json)| {
                serde_json::from_str(&json)
                    .map_err(|e| AppError::failure(format!("the anbox record is unreadable: {e}")))
            })
            .transpose()
    }

    /// The record, for tests and diagnostics. `None` when unreadable too.
    pub async fn anbox_load_for_test(&self) -> Option<AnboxRecord> {
        self.anbox_load().await.ok().flatten()
    }

    async fn anbox_save(&self, record: &mut AnboxRecord) -> AppResult<()> {
        let now = self.ports.clock.now();
        record.updated_at = now;
        let json = serde_json::to_string(record)
            .map_err(|e| AppError::failure(format!("the anbox record cannot be stored: {e}")))?;
        self.ports
            .catalog
            .put_document(DOC_KIND, ARTIFACT, &json, now)
            .await
            .map_err(store_error)
    }

    async fn anbox_required(&self) -> AppResult<AnboxRecord> {
        self.anbox_load().await?.ok_or_else(|| {
            AppError::usage(
                "no Anbox appliance exists yet; run `scaleway-client anbox prepare` (or `anbox run <apk>`, which prepares it)",
            )
        })
    }

    fn anbox_profile(&self, settings: &AnboxSettings) -> AppResult<crate::config::Profile> {
        Ok(self.config.profile(settings.profile.as_deref())?.clone())
    }

    // --- discovery ----------------------------------------------------------------

    /// The first preferred zone that offers hardware for the requirement,
    /// with that hardware in the order it will be tried.
    async fn anbox_discover(
        &self,
        settings: &AnboxSettings,
    ) -> AppResult<(String, Vec<HardwareChoice>)> {
        let profile = self.anbox_profile(settings)?;
        let zones: Vec<String> = if settings.zones.is_empty() {
            vec![profile.zone.as_str().to_owned()]
        } else {
            settings.zones.clone()
        };
        let mut seen = Vec::new();
        for zone_name in &zones {
            let zone = Zone::new(zone_name.clone())
                .map_err(|e| AppError::usage(format!("zone {zone_name}: {e}")))?;
            let catalog = self
                .ports
                .inventory
                .product_catalog(&profile.scope_in(&zone))
                .await
                .map_err(|e| {
                    AppError::from_class(e.class, format!("server types of {zone_name}: {e}"))
                })?;
            let chosen = select_hardware(&catalog, settings);
            if !chosen.is_empty() {
                return Ok((zone_name.clone(), chosen));
            }
            seen.push(format!("{zone_name} ({} server types)", catalog.len()));
        }
        Err(AppError::new(
            ErrorKind::CapacityExhausted,
            format!(
                "no ARM64 instance type with at least {} vCPUs and {} GB of memory is offered and in stock in: {}",
                settings.min_vcpus,
                settings.min_ram_gb,
                seen.join(", ")
            ),
        ))
    }

    async fn anbox_estimate(
        &self,
        operation: &str,
        hardware: Option<&str>,
        gb: Option<u32>,
    ) -> RunEstimate {
        self.estimate_book().await.estimate(
            operation,
            ARTIFACT,
            hardware,
            gb,
            operation != op::PREPARE,
        )
    }

    /// What `prepare` would do with these settings. Read only.
    pub async fn anbox_plan(
        &self,
        profile: &DeviceProfile,
        settings: &AnboxSettings,
    ) -> AppResult<AnboxPlan> {
        profile.validate()?;
        settings.validate(profile)?;
        let (zone, candidates) = self.anbox_discover(settings).await?;
        let existing = self.anbox_load().await?;
        let first = candidates.first().map(|c| c.commercial_type.clone());
        let mut notes = vec![
            "containerised Android with software rendering and software video encoding; no GPU is used".to_owned(),
            format!(
                "the Android image {} is the closest container image to the reference device's Android {}",
                profile.image, profile.reference_android
            ),
            "the Ubuntu Pro token is read from its secret reference at run time and is not stored in the snapshot".to_owned(),
        ];
        if existing.as_ref().is_some_and(|r| r.artifact.is_some()) {
            notes.push("an artifact already exists: `prepare` builds a new one and keeps the old snapshot until it is deleted".to_owned());
        }
        Ok(AnboxPlan {
            profile: profile.clone(),
            estimate: self
                .anbox_estimate(op::PREPARE, first.as_deref(), Some(settings.disk_gb))
                .await,
            zone,
            candidates,
            root_volume_gb: settings.disk_gb,
            base_image: BASE_IMAGE.to_owned(),
            artifact: existing
                .as_ref()
                .and_then(|r| r.artifact.as_ref().map(|a| a.snapshot_name.clone())),
            state: existing.map_or(AnboxState::Defined, |r| r.state),
            notes,
        })
    }

    // --- guest --------------------------------------------------------------------

    async fn anbox_open_deployments(&self, environment: &str) -> AppResult<Vec<DeploymentRecord>> {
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

    /// The guest of the running appliance.
    async fn anbox_target(
        &self,
        record: &AnboxRecord,
    ) -> AppResult<(GuestTarget, DeploymentRecord)> {
        let runtime = record.runtime.as_ref().ok_or_else(|| {
            AppError::usage("the Anbox appliance is not running; start it with `scaleway-client anbox run <apk>`")
        })?;
        let deployment = self
            .ports
            .catalog
            .get_deployment(&runtime.deployment)
            .await
            .map_err(store_error)?
            .filter(|d| d.state == DeploymentState::Ready)
            .ok_or_else(|| {
                AppError::usage("the Anbox runtime is no longer ready; run `scaleway-client anbox stop`, then `anbox run` again")
            })?;
        let env = self
            .ports
            .catalog
            .get_environment_revision(&deployment.environment, deployment.revision)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::failure("environment revision of the runtime is missing"))?;
        Ok((Lifecycle::guest_target(&env, &deployment)?, deployment))
    }

    /// Run the guest helper. Its output is data for this module, never
    /// shown as is.
    async fn anbox_helper(
        &self,
        target: &GuestTarget,
        args: &[&str],
        timeout: u64,
    ) -> AppResult<GuestOutput> {
        let mut argv = vec![HELPER.to_owned()];
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        self.ports
            .guest
            .run(
                target,
                &GuestCommand::new(argv)
                    .sudo()
                    .timeout(timeout)
                    .machine_output(),
            )
            .await
            .map_err(|e| {
                AppError::from_class(
                    e.class,
                    format!("guest command failed: {}", sanitize(&e.message)),
                )
            })
    }

    async fn anbox_helper_ok(
        &self,
        target: &GuestTarget,
        args: &[&str],
        timeout: u64,
    ) -> AppResult<String> {
        let out = self.anbox_helper(target, args, timeout).await?;
        if out.success() {
            Ok(out.stdout)
        } else {
            Err(AppError::failure(failure_text(&out)))
        }
    }

    async fn anbox_helper_json(
        &self,
        target: &GuestTarget,
        args: &[&str],
        timeout: u64,
    ) -> AppResult<serde_json::Value> {
        let stdout = self.anbox_helper_ok(target, args, timeout).await?;
        serde_json::from_str(stdout.trim()).map_err(|_| {
            AppError::failure(format!(
                "the guest helper did not answer `{}` with JSON",
                args.first().copied().unwrap_or_default()
            ))
        })
    }

    async fn anbox_touch(&self, record: &mut AnboxRecord) -> AppResult<()> {
        let now = self.ports.clock.now();
        if let Some(runtime) = record.runtime.as_mut() {
            runtime.last_activity_at = now;
        }
        self.anbox_save(record).await
    }

    /// Checks and facts of the appliance on one deployment.
    async fn anbox_validate(
        &self,
        deployment: &DeploymentRecord,
        env: &EnvironmentRevision,
        cancel: &CancellationToken,
    ) -> AppResult<(Vec<HealthCheck>, BTreeMap<String, String>)> {
        let lifecycle = &self.lifecycle;
        let installer = lifecycle.installer_for(env)?;
        let target = Lifecycle::guest_target(env, deployment)?;
        lifecycle.wait_for_guest(&target, cancel).await?;
        let ctx = lifecycle.install_context(env, &installer, target).await?;
        let report = installer
            .validate(&ctx)
            .await
            .map_err(crate::factory::install_error)?;
        let facts = installer
            .facts(&ctx)
            .await
            .map_err(crate::factory::install_error)?;
        Ok((report.checks, facts))
    }

    async fn anbox_destroy_runtimes(
        &self,
        profile: &crate::config::Profile,
        ids: &[DeploymentId],
    ) -> (Vec<String>, bool) {
        let mut lines = Vec::new();
        let mut clean = true;
        for id in ids {
            match self.lifecycle.destroy(profile, id).await {
                Ok(report) if report.is_clean() => lines.push(format!("runtime {id} destroyed")),
                Ok(report) => {
                    clean = false;
                    lines.push(format!(
                        "cleanup of runtime {id} could NOT be verified ({} resource(s) may still bill)",
                        report.remaining.len()
                    ));
                }
                Err(e) => {
                    clean = false;
                    lines.push(format!("cleanup of runtime {id} failed: {}", e.message));
                }
            }
        }
        (lines, clean)
    }

    fn runtime_of(&self, deployment: &DeploymentRecord, now: Timestamp) -> AnboxRuntime {
        AnboxRuntime {
            deployment: deployment.id,
            hardware: deployment
                .selected_hardware
                .as_ref()
                .map(|h| h.as_str().to_owned()),
            hourly_eur: deployment
                .hourly_rate
                .as_ref()
                .map(|m| m.amount.normalize().to_string()),
            public_address: deployment.public_ipv4.clone(),
            started_at: now,
            last_activity_at: now,
            certificate_sha256: None,
            package: None,
        }
    }

    // --- prepare ------------------------------------------------------------------

    /// Build, validate, snapshot and prove the reusable appliance.
    pub async fn anbox_prepare(
        &self,
        profile: &DeviceProfile,
        settings: &AnboxSettings,
        options: AnboxPrepareOptions,
        request_id: &str,
    ) -> AppResult<OpResult<AnboxPrepareReport>> {
        // Fail before anything is written or created.
        let plan = self.anbox_plan(profile, settings).await?;
        let cloud_profile = self.anbox_profile(settings)?;
        self.ports
            .credentials
            .resolve(&settings.pro_token_ref)
            .await
            .map_err(|e| {
                AppError::usage(format!(
                    "the Ubuntu Pro token ({}) cannot be read: {e}",
                    settings.pro_token_ref
                ))
            })?;
        if let Some(existing) = self.anbox_load().await?
            && existing.runtime.is_some()
        {
            return Err(AppError::usage(
                "the Anbox appliance is running; stop it with `scaleway-client anbox stop` before preparing a new artifact",
            ));
        }
        let estimate = plan.estimate.clone();
        let (profile, settings) = (profile.clone(), settings.clone());
        let started = self.ports.clock.now().seconds();
        let mut done = self
            .run_op(
                OperationKind::Build,
                request_id,
                "anbox-prepare",
                |cancel| async move {
                    self.anbox_prepare_run(
                        &profile,
                        &settings,
                        &plan,
                        &cloud_profile,
                        options,
                        &cancel,
                    )
                    .await
                },
            )
            .await?;
        done.result.estimate = Some(estimate);
        if !done.replayed {
            let took = self.ports.clock.now().seconds().saturating_sub(started);
            let restore = done
                .result
                .artifact
                .as_ref()
                .and_then(|a| a.restore_seconds)
                .unwrap_or(0);
            let hardware = done.result.hardware.clone();
            if done.result.state == AnboxState::Reusable {
                self.observe_run(
                    op::PREPARE,
                    ARTIFACT,
                    hardware.as_deref(),
                    took,
                    took + restore,
                    &[],
                )
                .await;
                self.observe_run(
                    op::RESTORE,
                    ARTIFACT,
                    hardware.as_deref(),
                    restore,
                    restore,
                    &[],
                )
                .await;
            }
            done.result.actual = Some(self.estimate_book().await.actual(
                u64::try_from(took).unwrap_or(0),
                u64::try_from(took + restore).unwrap_or(0),
                hardware.as_deref(),
            ));
        }
        Ok(done)
    }

    #[allow(clippy::too_many_lines)]
    async fn anbox_prepare_run(
        &self,
        profile: &DeviceProfile,
        settings: &AnboxSettings,
        plan: &AnboxPlan,
        cloud_profile: &crate::config::Profile,
        options: AnboxPrepareOptions,
        cancel: &CancellationToken,
    ) -> AppResult<AnboxPrepareReport> {
        let lifecycle = &self.lifecycle;
        let started = self.ports.clock.now();
        let previous = self.anbox_load().await?;
        let mut record = AnboxRecord::new(profile.clone(), settings.clone(), started);
        record.zone = Some(plan.zone.clone());
        record.candidates = plan.candidates.clone();
        // An older artifact stays usable until the new one is reusable.
        if let Some(old) = &previous {
            record.artifact = old.artifact.clone();
            record.state = old.state;
        }
        self.anbox_save(&mut record).await?;

        let default_profile = self.config.default_profile.as_str();
        let build_env = lifecycle
            .register_revision(
                build_environment(&record, default_profile)?
                    .to_revision(1, &self.config.default_cost)?,
            )
            .await?;
        self.authorize_environment(
            cloud_profile,
            &build_env,
            "anbox.prepare",
            DeploymentPurpose::Build,
        )
        .await?;

        // 1. Build on a clean image. A provisioning failure compensates
        //    inside `Lifecycle`; a recipe failure destroys the runtime
        //    (the build environment's cleanup policy).
        let built = match lifecycle
            .build(cloud_profile, &build_env, None, cancel)
            .await
        {
            Ok(b) => b,
            Err(e) => {
                record.last_error = Some(sanitize(&e.message));
                if record.artifact.is_none() {
                    record.state = AnboxState::Failed;
                }
                let _ = self.anbox_save(&mut record).await;
                return Err(e);
            }
        };
        let build_deployment = self
            .ports
            .catalog
            .get_deployment(&built.deployment)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::failure("the build deployment is not recorded"))?;
        let mut live = vec![build_deployment.id];
        let mut warnings = built.warnings.clone();

        // Everything after this point must leave no runtime behind on
        // failure.
        let outcome: AppResult<(AnboxArtifact, Option<DeploymentRecord>)> = async {
            // 2. Validate what was built.
            let (checks, facts) = self.anbox_validate(&build_deployment, &build_env, cancel).await?;
            let failed: Vec<String> = checks
                .iter()
                .filter(|c| !c.ok)
                .map(|c| format!("{}: {}", c.name, c.detail))
                .collect();
            if !failed.is_empty() {
                return Err(AppError::from_class(
                    FailureClass::Health,
                    format!("the appliance failed validation: {}", failed.join("; ")),
                ));
            }

            // 3. Seal (the recipe removes Pro identity, TLS key and Android
            //    instances), stop, snapshot.
            let size = self
                .budget(cloud_profile)
                .deployment_volume_bytes(&build_deployment.id)
                .await;
            self.authorize_storage(
                cloud_profile,
                "anbox.capture",
                &build_deployment.id.to_string(),
                crate::budget::StorageKind::Snapshot,
                size,
            )
            .await?;
            let snapshot_name = format!("{ARTIFACT}-{}", self.ports.clock.now().seconds());
            let mut artifact = lifecycle
                .capture(
                    cloud_profile,
                    &build_deployment.id,
                    &CaptureOptions {
                        application: Some("anbox-cloud-appliance".to_owned()),
                        application_version: facts.get("appliance_version").cloned(),
                        unprotected: false,
                        snapshot_name: Some(snapshot_name.clone()),
                    },
                )
                .await?;
            artifact.architecture = facts.get("architecture").cloned();
            artifact.os = facts.get("os").cloned();
            self.ports
                .catalog
                .put_artifact(&artifact)
                .await
                .map_err(store_error)?;
            let mut meta = AnboxArtifact {
                snapshot_id: artifact.provider_id.clone(),
                snapshot_name,
                zone: artifact.zone.as_str().to_owned(),
                size_bytes: artifact.size_bytes,
                facts,
                built_on: build_deployment
                    .selected_hardware
                    .as_ref()
                    .map(|h| h.as_str().to_owned()),
                build_validation: checks,
                restore_validation: Vec::new(),
                restored_on: None,
                restore_seconds: None,
                prepare_seconds: None,
                built_at: self.ports.clock.now(),
            };
            record.artifact = Some(meta.clone());
            record.state = AnboxState::Captured;
            self.anbox_save(&mut record).await?;

            if options.skip_restore_validation {
                warnings.push(
                    "restore validation was skipped: the artifact is captured, not proven reusable".to_owned(),
                );
                return Ok((meta, None));
            }

            // 4. Restore on another instance and validate there. Only this
            //    makes the artifact reusable.
            let runtime_env = lifecycle
                .register_revision(
                    runtime_environment(&record, default_profile, &meta.snapshot_id)?
                        .to_revision(1, &self.config.default_cost)?,
                )
                .await?;
            self.authorize_environment(
                cloud_profile,
                &runtime_env,
                "anbox.restore_validation",
                DeploymentPurpose::Deploy,
            )
            .await?;
            let restore_started = self.ports.clock.now().seconds();
            let restored = match lifecycle
                .deploy(
                    cloud_profile,
                    &runtime_env,
                    DeployOptions {
                        plan_only: false,
                        purpose: DeploymentPurpose::Deploy,
                    },
                    cancel,
                )
                .await?
            {
                DeployOutcome::Ready { deployment } => deployment.deployment,
                DeployOutcome::Plan { .. } => {
                    return Err(AppError::failure("the restore did not produce a runtime"));
                }
            };
            live.insert(0, restored.id);
            lifecycle.finalize_restore(&restored, &runtime_env, cancel).await?;
            let (checks, facts) = self.anbox_validate(&restored, &runtime_env, cancel).await?;
            let failed: Vec<String> = checks
                .iter()
                .filter(|c| !c.ok)
                .map(|c| format!("{}: {}", c.name, c.detail))
                .collect();
            if !failed.is_empty() {
                return Err(AppError::from_class(
                    FailureClass::Health,
                    format!(
                        "the restored snapshot failed validation, so the artifact is NOT reusable: {}",
                        failed.join("; ")
                    ),
                ));
            }
            meta.restore_validation = checks;
            meta.restored_on = restored
                .selected_hardware
                .as_ref()
                .map(|h| h.as_str().to_owned());
            meta.restore_seconds =
                Some(self.ports.clock.now().seconds().saturating_sub(restore_started));
            if let Some(v) = facts.get("appliance_version") {
                meta.facts.insert("restored_appliance_version".to_owned(), v.clone());
            }
            artifact.health_evidence = Some(format!(
                "restored on {} and validated: {}",
                meta.restored_on.as_deref().unwrap_or("unknown hardware"),
                meta.restore_validation
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            self.ports
                .catalog
                .put_artifact(&artifact)
                .await
                .map_err(store_error)?;
            Ok((meta, Some(restored)))
        }
        .await;

        let (mut meta, restored) = match outcome {
            Ok(v) => v,
            Err(e) => {
                let (lines, clean) = self.anbox_destroy_runtimes(cloud_profile, &live).await;
                record.last_error = Some(sanitize(&e.message));
                if record.state != AnboxState::Captured
                    || previous.as_ref().is_none_or(|p| p.artifact.is_none())
                {
                    // Keep an older reusable artifact usable; otherwise failed.
                    if let Some(old) = previous
                        .as_ref()
                        .filter(|p| p.state == AnboxState::Reusable)
                    {
                        record.artifact = old.artifact.clone();
                        record.state = AnboxState::Reusable;
                    } else if record.state != AnboxState::Captured {
                        record.state = AnboxState::Failed;
                    }
                }
                let _ = self.anbox_save(&mut record).await;
                let kind = if clean {
                    e.kind
                } else {
                    ErrorKind::CleanupIncomplete
                };
                return Err(
                    AppError::new(kind, format!("{}; {}", e.message, lines.join("; ")))
                        .with_recovery("scaleway-client anbox destroy".to_owned()),
                );
            }
        };

        // 5. Done: record, then remove what is temporary.
        meta.prepare_seconds = Some(
            self.ports
                .clock
                .now()
                .seconds()
                .saturating_sub(started.seconds()),
        );
        record.artifact = Some(meta.clone());
        record.state = if restored.is_some() {
            AnboxState::Reusable
        } else {
            AnboxState::Captured
        };
        record.last_error = None;
        let mut to_destroy = vec![build_deployment.id];
        let mut runtime = None;
        match (&restored, options.keep_runtime) {
            (Some(kept), true) => {
                runtime = Some(self.runtime_of(kept, self.ports.clock.now()));
                warnings.push(format!(
                    "the restored runtime {} is kept as the running appliance and bills until `scaleway-client anbox stop`",
                    kept.id
                ));
            }
            (Some(temp), false) => to_destroy.insert(0, temp.id),
            (None, _) => {}
        }
        record.runtime = runtime.clone();
        self.anbox_save(&mut record).await?;
        let (cleanup, clean) = self
            .anbox_destroy_runtimes(cloud_profile, &to_destroy)
            .await;
        if !clean {
            return Err(AppError::new(
                ErrorKind::CleanupIncomplete,
                format!(
                    "the artifact {} is {}, but cleanup could not be verified: {}",
                    meta.snapshot_name,
                    record.state.as_str(),
                    cleanup.join("; ")
                ),
            )
            .with_recovery("scaleway-client anbox destroy".to_owned()));
        }
        Ok(AnboxPrepareReport {
            state: record.state,
            zone: plan.zone.clone(),
            hardware: meta.built_on.clone(),
            steps: built.steps,
            artifact: Some(meta),
            runtime,
            cleanup,
            warnings,
            estimate: None,
            actual: None,
        })
    }

    // --- run ----------------------------------------------------------------------

    /// Destroy the runtime if its idle or session limit has passed.
    /// Returns what was done, when something was.
    pub async fn anbox_enforce_limits(&self) -> AppResult<Option<String>> {
        let Some(mut record) = self.anbox_load().await? else {
            return Ok(None);
        };
        let Some((deadline, reason)) = record.deadline() else {
            return Ok(None);
        };
        if self.ports.clock.now() < deadline {
            return Ok(None);
        }
        let Some(runtime) = record.runtime.clone() else {
            return Ok(None);
        };
        let cloud_profile = self.anbox_profile(&record.settings)?;
        let (lines, clean) = self
            .anbox_destroy_runtimes(&cloud_profile, &[runtime.deployment])
            .await;
        if clean {
            record.runtime = None;
            self.anbox_save(&mut record).await?;
        }
        Ok(Some(format!(
            "the Anbox runtime reached its {reason}: {}",
            lines.join("; ")
        )))
    }

    /// The running appliance, restored from the snapshot when none runs.
    async fn anbox_ensure_runtime(
        &self,
        record: &mut AnboxRecord,
        cancel: &CancellationToken,
    ) -> AppResult<(bool, Option<i64>)> {
        let cloud_profile = self.anbox_profile(&record.settings)?;
        if let Some(runtime) = &record.runtime {
            let alive = self
                .ports
                .catalog
                .get_deployment(&runtime.deployment)
                .await
                .map_err(store_error)?
                .is_some_and(|d| d.state == DeploymentState::Ready);
            if alive {
                return Ok((false, None));
            }
            record.runtime = None;
        }
        // A runtime of the environment that the record lost track of
        // (an interrupted run) is adopted, not duplicated.
        if let Some(existing) = self
            .anbox_open_deployments(ARTIFACT)
            .await?
            .into_iter()
            .find(|d| d.state == DeploymentState::Ready)
        {
            record.runtime = Some(self.runtime_of(&existing, self.ports.clock.now()));
            self.anbox_save(record).await?;
            return Ok((false, None));
        }
        let artifact = record.artifact.clone().ok_or_else(|| {
            AppError::usage(
                "the Anbox appliance has no artifact; run `scaleway-client anbox prepare`",
            )
        })?;
        if record.state != AnboxState::Reusable {
            return Err(AppError::usage(format!(
                "the Anbox artifact {} is {}, not reusable: it was never proven by a restore. Run `scaleway-client anbox prepare` again",
                artifact.snapshot_name,
                record.state.as_str()
            )));
        }
        let lifecycle = &self.lifecycle;
        let env = lifecycle
            .register_revision(
                runtime_environment(
                    record,
                    self.config.default_profile.as_str(),
                    &artifact.snapshot_id,
                )?
                .to_revision(1, &self.config.default_cost)?,
            )
            .await?;
        self.authorize_environment(
            &cloud_profile,
            &env,
            "anbox.restore",
            DeploymentPurpose::Deploy,
        )
        .await?;
        let started = self.ports.clock.now().seconds();
        let deployment = match lifecycle
            .deploy(
                &cloud_profile,
                &env,
                DeployOptions {
                    plan_only: false,
                    purpose: DeploymentPurpose::Deploy,
                },
                cancel,
            )
            .await?
        {
            DeployOutcome::Ready { deployment } => deployment.deployment,
            DeployOutcome::Plan { .. } => {
                return Err(AppError::failure("the restore did not produce a runtime"));
            }
        };
        if let Err(e) = lifecycle.finalize_restore(&deployment, &env, cancel).await {
            let (lines, _) = self
                .anbox_destroy_runtimes(&cloud_profile, &[deployment.id])
                .await;
            return Err(AppError::new(
                e.kind,
                format!(
                    "the restored appliance could not be reconciled: {}; {}",
                    e.message,
                    lines.join("; ")
                ),
            ));
        }
        let seconds = self.ports.clock.now().seconds().saturating_sub(started);
        record.runtime = Some(self.runtime_of(&deployment, self.ports.clock.now()));
        self.anbox_save(record).await?;
        self.observe_run(
            op::RESTORE,
            ARTIFACT,
            deployment
                .selected_hardware
                .as_ref()
                .map(CommercialType::as_str),
            seconds,
            seconds,
            &[deployment.id],
        )
        .await;
        Ok((true, Some(seconds)))
    }

    /// Run an APK (or a set of split APKs) on the appliance and return how
    /// to see it. Prepares the appliance first when none exists.
    pub async fn anbox_run(
        &self,
        apks: &[ApkInput],
        options: AnboxRunOptions,
        profile: &DeviceProfile,
        settings: &AnboxSettings,
        request_id: &str,
    ) -> AppResult<OpResult<AnboxRunReport>> {
        if apks.is_empty() {
            return Err(AppError::usage("give at least one APK file"));
        }
        // Refuse a file that cannot work before anything is rented.
        for apk in apks {
            check_apk(&apk.path.display().to_string(), &apk.archive)?;
        }
        if apks.len() > 1 && apks.iter().any(|a| !a.archive.is_apk()) {
            return Err(AppError::usage(
                "give either one container (.apks, .xapk) or a set of split .apk files, not a mix",
            ));
        }
        self.anbox_enforce_limits().await?;
        let needs_prepare = self
            .anbox_load()
            .await?
            .is_none_or(|r| r.state != AnboxState::Reusable && r.runtime.is_none());
        if needs_prepare {
            self.anbox_prepare(
                profile,
                settings,
                AnboxPrepareOptions {
                    keep_runtime: true,
                    skip_restore_validation: false,
                },
                &format!("{request_id}.prepare"),
            )
            .await?;
        }
        let apks = apks.to_vec();
        let started = self.ports.clock.now().seconds();
        let mut done = self
            .run_op(
                OperationKind::Install,
                request_id,
                "anbox-run",
                |cancel| async move { self.anbox_run_inner(&apks, options, &cancel).await },
            )
            .await?;
        done.result.link = Some(self.anbox_open().await?);
        if !done.replayed {
            let took = self.ports.clock.now().seconds().saturating_sub(started);
            let hardware = done.result.hardware.clone();
            self.observe_run(op::RUN, ARTIFACT, hardware.as_deref(), took, took, &[])
                .await;
            done.result.actual = Some(self.estimate_book().await.actual(
                u64::try_from(took).unwrap_or(0),
                u64::try_from(took).unwrap_or(0),
                hardware.as_deref(),
            ));
        }
        Ok(done)
    }

    async fn anbox_run_inner(
        &self,
        apks: &[ApkInput],
        options: AnboxRunOptions,
        cancel: &CancellationToken,
    ) -> AppResult<AnboxRunReport> {
        let mut record = self.anbox_required().await?;
        let (restored, restore_seconds) = self.anbox_ensure_runtime(&mut record, cancel).await?;
        let (target, deployment) = self.anbox_target(&record).await?;
        self.lifecycle.wait_for_guest(&target, cancel).await?;

        // Upload. The files keep a sanitized name under a fixed directory.
        let mut remote = Vec::new();
        for (i, apk) in apks.iter().enumerate() {
            let path = format!("{APK_DIR}/{}", guest_file_name(&apk.path, i));
            self.ports
                .guest
                .upload(
                    &target,
                    GuestContent::LocalFile(apk.path.clone()),
                    &path,
                    0o644,
                    true,
                )
                .await
                .map_err(|e| {
                    AppError::from_class(
                        e.class,
                        format!(
                            "{} could not be uploaded: {}",
                            apk.path.display(),
                            sanitize(&e.message)
                        ),
                    )
                })?;
            remote.push(path);
        }
        let mut warnings = Vec::new();
        // A container is unpacked on the guest into its APKs.
        if apks.len() == 1 && !apks[0].archive.is_apk() {
            let listing = self
                .anbox_helper_ok(&target, &["unpack", &remote[0]], 600)
                .await?;
            remote = listing
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with(APK_DIR) && l.ends_with(".apk"))
                .map(str::to_owned)
                .collect();
            if remote.is_empty() {
                return Err(AppError::usage("the container holds no APK"));
            }
            if !apks[0].archive.obb_files.is_empty() {
                warnings.push(format!(
                    "{} OBB expansion file(s) in the container are not installed; an app that needs them will ask to download them or fail",
                    apks[0].archive.obb_files.len()
                ));
            }
        }

        let apk = self
            .anbox_helper_json(&target, &["apk-inspect", &remote[0]], 300)
            .await?;
        if apk.get("compatible").and_then(serde_json::Value::as_bool) != Some(true) {
            let problems: Vec<String> = apk
                .get("problems")
                .and_then(serde_json::Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|p| p.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            return Err(AppError::usage(format!(
                "this APK cannot run here: {}. The appliance is still running; `scaleway-client anbox stop` ends it",
                if problems.is_empty() {
                    "see apk-inspect".to_owned()
                } else {
                    problems.join("; ")
                }
            )));
        }
        if let Some(list) = apk.get("warnings").and_then(serde_json::Value::as_array) {
            warnings.extend(list.iter().filter_map(|w| w.as_str().map(str::to_owned)));
        }

        let mut args = vec![
            "run",
            RUN_INSTANCE,
            if options.keep_state { "keep" } else { "clean" },
        ];
        args.extend(remote.iter().map(String::as_str));
        let run = self.anbox_helper_json(&target, &args, 2400).await?;
        if let Some(runtime) = record.runtime.as_mut() {
            runtime.package = text_of(&run, "package");
        }
        self.anbox_touch(&mut record).await?;
        if run
            .get("in_foreground")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            warnings.push(format!(
                "the app is installed and started, but another screen is in front: {}",
                text_of(&run, "top_activity").unwrap_or_else(|| "unknown".to_owned())
            ));
        }
        Ok(AnboxRunReport {
            restored,
            restore_seconds,
            hardware: deployment
                .selected_hardware
                .as_ref()
                .map(|h| h.as_str().to_owned()),
            apk,
            run,
            profile: record.profile.name.clone(),
            unavailable: record.profile.unavailable.clone(),
            warnings,
            link: None,
            hourly_eur: record.runtime.as_ref().and_then(|r| r.hourly_eur.clone()),
            shutdown: format!(
                "the runtime is destroyed after {} minutes without use, and {} minutes after it started at the latest, when `scaleway-client supervisor run` is running or at the next anbox command; `scaleway-client anbox stop` ends it now",
                record.settings.idle_shutdown_minutes, record.settings.max_session_minutes
            ),
            actual: None,
        })
    }

    // --- open, status, logs, adb, screenshot --------------------------------------

    /// A new browser link to the running Android instance.
    pub async fn anbox_open(&self) -> AppResult<AnboxLink> {
        let mut record = self.anbox_required().await?;
        let (target, _) = self.anbox_target(&record).await?;
        let minutes = record.settings.link_minutes;
        let session = self
            .anbox_helper_json(&target, &["session", &minutes.to_string()], 180)
            .await?;
        let need = |key: &str| {
            text_of(&session, key).ok_or_else(|| {
                AppError::failure(format!("the guest returned no {key} for the session"))
            })
        };
        let (id, token, address) = (need("session")?, need("token")?, need("public_address")?);
        let certificate = self
            .anbox_helper_json(&target, &["reconcile"], 600)
            .await
            .ok()
            .and_then(|v| text_of(&v, "certificate_sha256"));
        if let Some(runtime) = record.runtime.as_mut() {
            runtime.certificate_sha256.clone_from(&certificate);
            runtime.public_address = Some(address.clone());
        }
        self.anbox_touch(&mut record).await?;
        let title = text_of(&session, "package").unwrap_or_else(|| "Android".to_owned());
        Ok(AnboxLink {
            url: format!(
                "https://{address}{VIEW_PATH}#session={}&token={}&title={}",
                percent(&id),
                percent(&token),
                percent(&title)
            ),
            expires_minutes: minutes,
            session: id,
            certificate_sha256: certificate,
            note: "open the link in a browser; it holds a token that expires, so treat it as a password. The endpoint uses a self-signed certificate: the browser warns once".to_owned(),
        })
    }

    pub async fn anbox_status(&self) -> AppResult<AnboxStatus> {
        let mut notes = Vec::new();
        if let Some(done) = self.anbox_enforce_limits().await? {
            notes.push(done);
        }
        let Some(record) = self.anbox_load().await? else {
            return Ok(AnboxStatus {
                state: AnboxState::Defined,
                profile: DeviceProfile::default().name,
                artifact: None,
                runtime: None,
                guest: None,
                running_seconds: None,
                estimated_cost_eur: None,
                shutdown: None,
                snapshot_storage_eur_per_day: None,
                last_error: None,
                notes: vec![
                    "no appliance exists yet; `scaleway-client anbox prepare` builds it".to_owned(),
                ],
            });
        };
        let now = self.ports.clock.now();
        let mut guest = None;
        if record.runtime.is_some() {
            match self.anbox_target(&record).await {
                Ok((target, _)) => match self.anbox_helper_json(&target, &["status"], 120).await {
                    Ok(v) => guest = Some(v),
                    Err(e) => notes.push(format!("the guest did not answer: {}", e.message)),
                },
                Err(e) => notes.push(e.message),
            }
        }
        let running_seconds = record
            .runtime
            .as_ref()
            .map(|r| now.seconds().saturating_sub(r.started_at.seconds()));
        let estimated_cost_eur = record.runtime.as_ref().and_then(|r| {
            let rate: f64 = r.hourly_eur.as_deref()?.parse().ok()?;
            let seconds = now.seconds().saturating_sub(r.started_at.seconds());
            #[allow(clippy::cast_precision_loss)]
            Some(format!("{:.3}", rate * seconds as f64 / 3600.0))
        });
        let book = self.estimate_book().await;
        let snapshot_storage_eur_per_day = record.artifact.as_ref().and_then(|a| {
            let gb = a.size_bytes? / 1_000_000_000;
            book.storage.snapshot_eur_per_gb_hour.map(|price| {
                #[allow(clippy::cast_precision_loss)]
                let per_day = gb as f64 * price * 24.0;
                (per_day * 100.0).round() / 100.0
            })
        });
        if record.artifact.is_some() && record.runtime.is_none() {
            notes.push("no runtime is running: only the snapshot bills, as storage".to_owned());
        }
        Ok(AnboxStatus {
            state: record.state,
            profile: record.profile.name.clone(),
            shutdown: record
                .deadline()
                .map(|(at, reason)| format!("{} ({reason})", at.to_rfc3339())),
            artifact: record.artifact,
            runtime: record.runtime,
            guest,
            running_seconds,
            estimated_cost_eur,
            snapshot_storage_eur_per_day,
            last_error: record.last_error,
            notes,
        })
    }

    async fn anbox_guest_command(
        &self,
        args: &[&str],
        timeout: u64,
    ) -> AppResult<AnboxCommandOutput> {
        let mut record = self.anbox_required().await?;
        let (target, _) = self.anbox_target(&record).await?;
        let out = self.anbox_helper(&target, args, timeout).await?;
        self.anbox_touch(&mut record).await?;
        Ok(AnboxCommandOutput {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: sanitize(&out.stderr),
        })
    }

    /// Logcat of the app of the last run, or of `package`.
    pub async fn anbox_logs(&self, package: Option<&str>) -> AppResult<AnboxCommandOutput> {
        let mut args = vec!["logs"];
        if let Some(p) = package {
            if !p
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
                || p.is_empty()
            {
                return Err(AppError::usage(
                    "a package name is letters, digits, dots and underscores",
                ));
            }
            args.push(p);
        }
        self.anbox_guest_command(&args, 300).await
    }

    /// Run one ADB command against the Android instance. ADB is bridged on
    /// the appliance itself and is never reachable from outside.
    pub async fn anbox_adb(&self, argv: &[String]) -> AppResult<AnboxCommandOutput> {
        if argv.is_empty() {
            return Err(AppError::usage(
                "give an adb command after `--`, for example `anbox adb -- shell getprop ro.product.cpu.abi`",
            ));
        }
        if argv.len() == 1 && argv[0] == "shell" {
            return Err(AppError::usage(
                "an interactive `adb shell` is not available through this command; give the command to run, for example `anbox adb -- shell ls /sdcard`",
            ));
        }
        if argv.iter().any(|a| a.contains('\n') || a.contains('\0'))
            || matches!(
                argv[0].as_str(),
                "connect"
                    | "disconnect"
                    | "kill-server"
                    | "start-server"
                    | "tcpip"
                    | "usb"
                    | "forward"
                    | "reverse"
                    | "pair"
            )
        {
            return Err(AppError::usage(format!(
                "`adb {}` changes how ADB is exposed and is not allowed here",
                sanitize(&argv[0])
            )));
        }
        let mut args = vec!["adb"];
        args.extend(argv.iter().map(String::as_str));
        self.anbox_guest_command(&args, 900).await
    }

    /// Take a screenshot and download it to `local`.
    pub async fn anbox_screenshot(&self, local: &Path) -> AppResult<u64> {
        let mut record = self.anbox_required().await?;
        let (target, _) = self.anbox_target(&record).await?;
        let remote = format!("{OUT_DIR}/screenshot.png");
        self.anbox_helper_ok(&target, &["screenshot", &remote], 180)
            .await?;
        let bytes = self
            .ports
            .guest
            .download(&target, &remote, local, 64 * 1024 * 1024, true)
            .await
            .map_err(|e| {
                AppError::from_class(
                    e.class,
                    format!(
                        "the screenshot could not be downloaded: {}",
                        sanitize(&e.message)
                    ),
                )
            })?;
        self.anbox_touch(&mut record).await?;
        Ok(bytes)
    }

    // --- stop, destroy ------------------------------------------------------------

    /// Destroy the runtime (compute, IP, volume). The snapshot stays.
    pub async fn anbox_stop(&self, request_id: &str) -> AppResult<OpResult<AnboxStopReport>> {
        self.anbox_teardown(false, request_id).await
    }

    /// Destroy every runtime of the appliance and, with `delete_artifact`,
    /// its snapshot and its record. Deleting the snapshot is permanent.
    pub async fn anbox_destroy(
        &self,
        delete_artifact: bool,
        request_id: &str,
    ) -> AppResult<OpResult<AnboxStopReport>> {
        self.anbox_teardown(delete_artifact, request_id).await
    }

    async fn anbox_teardown(
        &self,
        delete_artifact: bool,
        request_id: &str,
    ) -> AppResult<OpResult<AnboxStopReport>> {
        let record = self.anbox_required().await?;
        let cloud_profile = self.anbox_profile(&record.settings)?;
        let lifecycle = self.lifecycle.clone();
        self.run_op(OperationKind::Destroy, request_id, "anbox-teardown", |_cancel| async move {
            let mut record = record;
            // Every open runtime of both environments, not only the one
            // the record knows: an interrupted prepare leaves none behind.
            let mut ids = Vec::new();
            for environment in [ARTIFACT, BUILD_ENVIRONMENT] {
                ids.extend(self.anbox_open_deployments(environment).await?.into_iter().map(|d| d.id));
            }
            // Release the Ubuntu Pro attachment of a running appliance.
            if let Ok((target, _)) = self.anbox_target(&record).await {
                let _ = self.anbox_helper(&target, &["pro-detach"], 300).await;
            }
            let (destroyed, clean) = self.anbox_destroy_runtimes(&cloud_profile, &ids).await;
            if !clean {
                return Err(AppError::new(
                    ErrorKind::CleanupIncomplete,
                    format!("cleanup could not be verified: {}; resources may still bill", destroyed.join("; ")),
                )
                .with_recovery("scaleway-client anbox destroy".to_owned()));
            }
            record.runtime = None;
            let snapshot = record
                .artifact
                .as_ref()
                .map(|a| format!("{} ({})", a.snapshot_name, a.snapshot_id));
            let mut report = AnboxStopReport {
                destroyed,
                clean,
                artifact_kept: snapshot.clone(),
                artifact_deleted: None,
                note: "no compute, IP or volume of the appliance is left; the snapshot bills as storage".to_owned(),
            };
            if !delete_artifact {
                self.anbox_save(&mut record).await?;
                return Ok(report);
            }
            // Environments first: a snapshot an environment boots from is
            // never deleted.
            for environment in [ARTIFACT, BUILD_ENVIRONMENT] {
                if let Ok(id) = EnvironmentId::new(environment.to_owned()) {
                    self.ports.catalog.delete_environment(&id).await.map_err(store_error)?;
                }
            }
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
                    self.ports.catalog.put_artifact(&artifact).await.map_err(store_error)?;
                }
                lifecycle
                    .delete_artifact(&cloud_profile, &meta.snapshot_id, true)
                    .await?;
            }
            self.ports
                .catalog
                .delete_document(DOC_KIND, ARTIFACT)
                .await
                .map_err(store_error)?;
            report.artifact_kept = None;
            report.artifact_deleted = snapshot;
            report.note = "nothing of the appliance is left: no runtime and no snapshot".to_owned();
            Ok(report)
        })
        .await
    }
}
