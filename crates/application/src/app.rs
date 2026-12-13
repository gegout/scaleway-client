//! The application facade. The CLI and the local MCP server both call
//! these methods and nothing else, so neither holds policy of its own
//! (spec 2.1, AC-6).
//!
//! Every mutation takes an explicit scope and a client request ID, and is
//! recorded as a durable operation (MCP-04, OPS-01).

use crate::config::{AppConfig, EnvironmentManifest, Profile};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::factory::{BuildResult, CaptureOptions, PrunePlan};
use crate::finops::*;
use crate::lifecycle::Lifecycle;
use crate::lifecycle::cleanup::CleanupReport;
use crate::lifecycle::deploy::{DeployOptions, DeployOutcome, cleanup_error, store_error};
use crate::lifecycle::reconcile::{ReconcileMode, ReconcileReport};
use crate::operations::{Begin, Operations};
use crate::ports::*;
use crate::records::*;
use rust_decimal::Decimal;
use scwc_domain::*;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::future::Future;
use tokio_util::sync::CancellationToken;

/// Result of a mutation, with its durable operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpResult<T> {
    pub operation: OperationId,
    /// True when this answer was replayed for a repeated request ID.
    pub replayed: bool,
    pub result: T,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionReport {
    pub profile: ProfileName,
    pub project: ProjectId,
    pub zone: Zone,
    pub scw_version: Option<String>,
    pub protocol_revision: Option<String>,
    pub project_accessible: bool,
    pub organization_matches: Option<bool>,
    pub scope_detail: String,
    /// Billing permission is reported separately (SEC-01).
    pub billing: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedView<T> {
    #[serde(flatten)]
    pub resource: T,
    /// `owned by deployment <id>`, `foreign`, or `marker without record`.
    pub ownership: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceList {
    pub zone: Zone,
    pub servers: Vec<OwnedView<ServerObservation>>,
    pub volumes: Vec<OwnedView<VolumeObservation>>,
    pub ips: Vec<OwnedView<IpObservation>>,
    pub snapshots: Vec<OwnedView<SnapshotObservation>>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentView {
    pub deployment: DeploymentRecord,
    pub attempts: Vec<AttemptRecord>,
    pub resources: Vec<ResourceRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreResult {
    pub deployment: DeploymentId,
    pub volume: VolumeObservation,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSummary {
    pub default_profile: ProfileName,
    pub profiles: Vec<ProfileName>,
    pub timeouts: Timeouts,
    pub secrets: String,
    pub environments: usize,
}

/// What `chat <environment>` needs to talk to a runtime.
pub struct ChatConnection {
    pub deployment: DeploymentRecord,
    pub environment: EnvironmentRevision,
    pub endpoint: InferenceEndpoint,
    pub reused: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone)]
pub struct App {
    pub ports: Ports,
    pub config: AppConfig,
    pub lifecycle: Lifecycle,
    pub operations: Operations,
    /// Catalog use cases (design v2, section 4).
    pub catalog: crate::catalog::Catalog,
    /// Service lifecycle (design v2, section 5).
    pub services: crate::service::Services,
    /// Upstream delegation behind the budget and audit gate (section 8).
    pub delegation: crate::delegate::Delegation,
    /// Who acts through this facade: `cli`, or an agent name. Used for
    /// audit entries and as the `agent:<name>` budget scope.
    pub(crate) actor: String,
}

/// The actor of a facade nobody named.
pub const DEFAULT_ACTOR: &str = "cli";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisterResult {
    pub environment: EnvironmentId,
    pub revisions_removed: u32,
}

/// One guest command: an argument vector, or a script sent on stdin.
#[derive(Clone, Default)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub script: Option<SecretString>,
    pub sudo: bool,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub deployment: DeploymentId,
    pub exit_code: i32,
    /// Bounded guest output. Untrusted data (SEC-05).
    pub stdout: String,
    pub stderr: String,
}

impl App {
    pub fn new(
        ports: Ports,
        config: AppConfig,
        owner: String,
        shutdown: CancellationToken,
    ) -> Self {
        let lifecycle = Lifecycle::new(
            ports.clone(),
            config.timeouts.clone(),
            config.lease_ttl_secs,
        );
        let operations = Operations::new(ports.clone(), owner, shutdown);
        let catalog = crate::catalog::Catalog::new(ports.clone(), ports.manifests.clone());
        let services =
            crate::service::Services::new(ports.clone(), config.clone(), lifecycle.clone());
        let gate = crate::gate::BudgetGate::new(
            ports.clone(),
            lifecycle.clone(),
            crate::budget::BudgetSettings {
                scope: None,
                stale_after_secs: config.stale_after_secs,
                storage: config.storage.clone(),
                ..Default::default()
            },
            config.default_cost.clone(),
        );
        let delegation = crate::delegate::Delegation::new(
            ports.clone(),
            config.upstream.clone(),
            std::sync::Arc::new(gate),
        );
        Self {
            ports,
            config,
            lifecycle,
            operations,
            catalog,
            services,
            delegation,
            actor: DEFAULT_ACTOR.to_owned(),
        }
    }

    pub fn profile(&self, name: Option<&str>) -> AppResult<&Profile> {
        self.config.profile(name)
    }

    pub(crate) async fn environment(&self, name: &str) -> AppResult<EnvironmentRevision> {
        let id = EnvironmentId::new(name).map_err(|e| AppError::usage(e.to_string()))?;
        self.ports
            .catalog
            .get_environment(&id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                AppError::usage(format!(
                    "environment {name:?} is not registered; use `env register <manifest>`"
                ))
            })
    }

    /// The profile an environment is bound to. A `--profile` that disagrees
    /// is an error, never a silent override.
    pub(crate) fn profile_for(
        &self,
        env: &EnvironmentRevision,
        requested: Option<&str>,
    ) -> AppResult<&Profile> {
        if let Some(r) = requested
            && r != env.profile.as_str()
        {
            return Err(AppError::usage(format!(
                "environment {} is bound to profile {}, not {r}",
                env.id, env.profile
            )));
        }
        self.config.profile(Some(env.profile.as_str()))
    }

    /// Run a mutation as a durable, idempotent operation.
    pub(crate) async fn run_op<T, F, Fut>(
        &self,
        kind: OperationKind,
        request_id: &str,
        subject: &str,
        work: F,
    ) -> AppResult<OpResult<T>>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = AppResult<T>>,
    {
        match self.operations.begin(kind, request_id, subject).await? {
            Begin::Existing(op) => match op.outcome {
                OperationOutcome::Running => Err(AppError::new(
                    ErrorKind::Busy,
                    format!("operation {} for this request is still running", op.id),
                )),
                OperationOutcome::Succeeded => {
                    let value = op
                        .result
                        .as_deref()
                        .and_then(|j| serde_json::from_str::<T>(j).ok())
                        .ok_or_else(|| {
                            AppError::failure("stored operation result is unreadable")
                        })?;
                    Ok(OpResult {
                        operation: op.id,
                        replayed: true,
                        result: value,
                    })
                }
                _ => Err(op
                    .result
                    .as_deref()
                    .and_then(|j| serde_json::from_str::<AppError>(j).ok())
                    .unwrap_or_else(|| {
                        AppError::failure(format!(
                            "operation {} ended as {}",
                            op.id,
                            op.outcome.as_str()
                        ))
                    })),
            },
            Begin::New(record, token) => {
                let id = record.id;
                // Inference snap operations estimate and record themselves,
                // with their hardware and cost.
                let general = !subject.starts_with("inference-");
                let operation = format!("op.{}", kind.as_str());
                if general {
                    self.announce_estimate(&operation).await;
                }
                let started = self.ports.clock.now().seconds();
                let result = work(token).await;
                if general && result.is_ok() {
                    let took = self.ports.clock.now().seconds().saturating_sub(started);
                    self.observe_run(&operation, crate::estimates::ANY, None, took, 0, &[])
                        .await;
                }
                self.operations.finish(*record, &result).await;
                result.map(|value| OpResult {
                    operation: id,
                    replayed: false,
                    result: value,
                })
            }
        }
    }

    // --- estimates ----------------------------------------------------------------

    /// The estimates file. An unreadable file is reported once on the
    /// progress channel and treated as empty: an estimate is information,
    /// it never stops a run.
    pub async fn estimate_book(&self) -> crate::estimates::EstimateBook {
        match self.ports.estimates.load().await {
            Ok(book) => book,
            Err(e) => {
                self.ports.progress.emit(ProgressEvent {
                    phase: "estimate".to_owned(),
                    message: crate::redact::sanitize(&format!(
                        "the estimates file cannot be read: {e}"
                    )),
                    elapsed_secs: None,
                });
                crate::estimates::EstimateBook::default()
            }
        }
    }

    /// Write the estimates file.
    pub async fn save_estimates(&self, book: &crate::estimates::EstimateBook) -> AppResult<()> {
        self.ports
            .estimates
            .save(book)
            .await
            .map_err(|e| AppError::failure(format!("the estimates file cannot be written: {e}")))
    }

    /// Where the estimates file is.
    pub fn estimates_location(&self) -> String {
        self.ports.estimates.location()
    }

    /// Say on the progress channel how long this kind of operation took
    /// before, when that is known.
    async fn announce_estimate(&self, operation: &str) {
        let book = self.estimate_book().await;
        if let Some((entry, _)) = book.lookup(operation, crate::estimates::ANY, None)
            && entry.samples > 0
        {
            self.ports.progress.emit(ProgressEvent {
                phase: "estimate".to_owned(),
                message: format!(
                    "ESTIMATE: about {} s, from {} earlier run(s)",
                    entry.duration_seconds, entry.samples
                ),
                elapsed_secs: None,
            });
        }
    }

    /// Fold a finished run into the estimates file, with the hourly price
    /// its deployments were attributed. Failing to write is not an error
    /// of the run.
    pub(crate) async fn observe_run(
        &self,
        operation: &str,
        subject: &str,
        hardware: Option<&str>,
        duration_seconds: i64,
        compute_seconds: i64,
        deployments: &[DeploymentId],
    ) {
        let Ok(duration) = u64::try_from(duration_seconds) else {
            return;
        };
        // A run that took no time at all was a replay or a no-op.
        if duration == 0 {
            return;
        }
        let Ok(mut book) = self.ports.estimates.load().await else {
            return;
        };
        let today: String = self
            .ports
            .clock
            .now()
            .to_rfc3339()
            .chars()
            .take(10)
            .collect();
        book.observe(
            operation,
            subject,
            hardware,
            duration,
            u64::try_from(compute_seconds).unwrap_or(0),
            &today,
        );
        for id in deployments {
            if let Ok(Some(d)) = self.ports.catalog.get_deployment(id).await
                && let (Some(hw), Some(rate)) = (&d.selected_hardware, &d.hourly_rate)
                && let Ok(eur) = rate.amount.to_string().parse::<f64>()
            {
                book.observe_rate(hw.as_str(), eur, &today);
            }
        }
        let _ = self.ports.estimates.save(&book).await;
    }

    // --- budget gate (design v2, section 7) ---------------------------------------

    pub(crate) fn budget(&self, profile: &Profile) -> crate::budget::BudgetEngine {
        crate::budget::BudgetEngine::new(
            self.ports.clone(),
            crate::budget::BudgetSettings {
                scope: Some(profile.scope()),
                stale_after_secs: self.config.stale_after_secs,
                storage: self.config.storage.clone(),
                ..Default::default()
            },
        )
    }

    /// The gate for a deploy or a build of an environment. The request
    /// names the first candidate and carries the highest known hourly rate
    /// of all candidates, because the fallback may select any of them.
    /// Rates are looked up only when a budget policy exists: without one
    /// the decision is `allowed` whatever the price. The decision is
    /// audited either way.
    pub(crate) async fn authorize_environment(
        &self,
        profile: &Profile,
        env: &EnvironmentRevision,
        operation: &str,
        purpose: DeploymentPurpose,
    ) -> AppResult<()> {
        // A Ready runtime of this environment is reused (or reported), so
        // nothing new is provisioned and nothing new is spent.
        let reusable = self
            .ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?
            .iter()
            .any(|d| {
                d.environment == env.id && d.purpose == purpose && d.state == DeploymentState::Ready
            });
        if reusable {
            return Ok(());
        }
        let budget = self.budget(profile);
        let mut request = self.attributed(SpendRequest::new(operation, env.id.as_str()));
        if let Some(first) = env.candidates.first() {
            let mut rate: Option<Money> = None;
            let mut gpu_count = 0;
            if !budget.list().await?.is_empty() {
                let types: Vec<CommercialType> = env
                    .candidates
                    .iter()
                    .map(|c| c.commercial_type.clone())
                    .collect();
                let products = self
                    .ports
                    .inventory
                    .products(&profile.scope_in(&env.zone), &types)
                    .await
                    .unwrap_or_default();
                gpu_count = products
                    .get(&first.commercial_type)
                    .and_then(|p| p.gpu_count)
                    .unwrap_or(0);
                let mut unknown = false;
                for t in &types {
                    let known = products
                        .get(t)
                        .and_then(|p| p.hourly_rate.clone())
                        .or_else(|| env.cost.configured_hourly_rates.get(t).cloned())
                        .or_else(|| {
                            self.config
                                .default_cost
                                .configured_hourly_rates
                                .get(t)
                                .cloned()
                        });
                    match known {
                        None => unknown = true,
                        Some(r) => {
                            let higher = rate
                                .as_ref()
                                .is_none_or(|best| r.exceeds(best).unwrap_or(false));
                            if higher {
                                rate = Some(r);
                            }
                        }
                    }
                }
                // One unknown price makes the request's price unknown: the
                // gate then fails closed where a limit needs it.
                if unknown {
                    rate = None;
                }
            }
            request = request.with_hardware(first.commercial_type.clone(), rate, gpu_count);
        }
        budget.authorize(&request, &self.actor).await.map(|_| ())
    }

    /// Add the `agent:<name>` scope when an agent acts through this facade.
    pub(crate) fn attributed(&self, request: SpendRequest) -> SpendRequest {
        if self.actor == DEFAULT_ACTOR {
            return request;
        }
        match BudgetScope::agent(&self.actor) {
            Ok(scope) => request.with_scope(scope),
            Err(_) => request,
        }
    }

    /// The gate for an operation that creates billable storage but starts
    /// no instance (capture, volume restore).
    ///
    /// With a rate under `[policy.cost.storage]` and a known size the
    /// request carries the storage's hourly ESTIMATE. Without one it is
    /// evaluated at zero and the decision carries the warning that storage
    /// is not estimated: warned, not refused. Compute prices that are
    /// unknown still fail closed.
    pub(crate) async fn authorize_storage(
        &self,
        profile: &Profile,
        operation: &str,
        subject: &str,
        kind: crate::budget::StorageKind,
        size_bytes: Option<u64>,
    ) -> AppResult<()> {
        let budget = self.budget(profile);
        let request = budget.price_storage(
            self.attributed(SpendRequest::new(operation, subject)),
            kind,
            size_bytes,
        );
        match budget.authorize(&request, &self.actor).await? {
            SpendDecision::Warned { messages } | SpendDecision::Throttled { messages, .. } => {
                for message in messages {
                    self.ports.progress.emit(ProgressEvent {
                        phase: "budget".to_owned(),
                        message: crate::redact::sanitize(&message),
                        elapsed_secs: None,
                    });
                }
            }
            _ => {}
        }
        Ok(())
    }

    // --- discovery and configuration -------------------------------------------

    pub async fn discover(&self, profile: Option<&str>) -> AppResult<CapabilityReport> {
        let profile = self.profile(profile)?;
        self.ports
            .capabilities
            .capabilities(&profile.scope())
            .await
            .map_err(|e| AppError::from_class(e.class, format!("discovery failed: {e}")))
    }

    pub async fn validate_connection(&self, profile: Option<&str>) -> AppResult<ConnectionReport> {
        let profile = self.profile(profile)?;
        let scope = profile.scope();
        let caps = self
            .ports
            .capabilities
            .capabilities(&scope)
            .await
            .map_err(|e| AppError::from_class(e.class, format!("discovery failed: {e}")))?;
        let validation = self
            .ports
            .inventory
            .validate_scope(&scope)
            .await
            .map_err(|e| AppError::from_class(e.class, format!("scope validation failed: {e}")))?;
        let period = self.ports.clock.now().billing_period();
        let billing = match self.ports.billing.consumption(&scope, &period).await {
            Ok(_) => "available".to_owned(),
            Err(BillingError::Unavailable(r)) => format!("unavailable: {r}"),
            Err(BillingError::Permission(r)) => format!("permission missing: {r}"),
            Err(BillingError::Failed(r)) => format!("read failed: {r}"),
        };
        Ok(ConnectionReport {
            profile: profile.name.clone(),
            project: profile.project.clone(),
            zone: profile.zone.clone(),
            scw_version: caps.scw_version,
            protocol_revision: caps.protocol_revision,
            project_accessible: validation.project_accessible,
            organization_matches: validation.organization_matches,
            scope_detail: validation.detail,
            billing,
        })
    }

    pub async fn config_summary(&self) -> AppResult<ConfigSummary> {
        Ok(ConfigSummary {
            default_profile: self.config.default_profile.clone(),
            profiles: self.config.profiles.keys().cloned().collect(),
            timeouts: self.config.timeouts.clone(),
            secrets: match &self.config.protected_secrets_file {
                Some(_) => "OS keyring, plus the opt-in protected file".to_owned(),
                None => "OS keyring".to_owned(),
            },
            environments: self
                .ports
                .catalog
                .list_environments()
                .await
                .map_err(store_error)?
                .len(),
        })
    }

    // --- environments --------------------------------------------------------------

    pub async fn list_environments(&self) -> AppResult<Vec<EnvironmentRevision>> {
        self.ports
            .catalog
            .list_environments()
            .await
            .map_err(store_error)
    }

    pub async fn get_environment(&self, name: &str) -> AppResult<EnvironmentRevision> {
        self.environment(name).await
    }

    /// Register a manifest. Identical content keeps its revision; changed
    /// content becomes a new revision, because a revision is immutable.
    pub async fn register_environment(
        &self,
        manifest: &EnvironmentManifest,
        request_id: &str,
    ) -> AppResult<OpResult<EnvironmentRevision>> {
        // Validate everything before anything is written (CFG-02).
        let draft = manifest.to_revision(1, &self.config.default_cost)?;
        self.config.profile(Some(draft.profile.as_str()))?;
        if let Some(i) = &draft.installer
            && self.ports.installers.get(&i.recipe, &i.version).is_none()
        {
            return Err(AppError::usage(format!(
                "installer recipe {} version {} is not available",
                i.recipe, i.version
            )));
        }
        let lifecycle = self.lifecycle.clone();
        self.run_op(
            OperationKind::Install,
            request_id,
            &format!("register:{}", draft.id),
            |_cancel| async move { lifecycle.register_revision(draft).await },
        )
        .await
    }

    /// Remove an environment definition. Local write only. Refused while a
    /// deployment of it is still open, because that runtime may still bill
    /// and its cleanup needs the definition.
    pub async fn unregister_environment(
        &self,
        name: &str,
        request_id: &str,
    ) -> AppResult<OpResult<UnregisterResult>> {
        let env = self.environment(name).await?;
        let open: Vec<String> = self
            .ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?
            .iter()
            .filter(|d| d.environment == env.id && d.state != DeploymentState::Closed)
            .map(|d| format!("{} ({})", d.id, d.state))
            .collect();
        if !open.is_empty() {
            return Err(AppError::usage(format!(
                "environment {name} still has open deployments: {}; destroy them first",
                open.join(", ")
            )));
        }
        let catalog = self.ports.catalog.clone();
        let id = env.id.clone();
        self.run_op(
            OperationKind::Install,
            request_id,
            &format!("unregister:{name}"),
            |_cancel| async move {
                let revisions_removed =
                    catalog.delete_environment(&id).await.map_err(store_error)?;
                Ok(UnregisterResult {
                    environment: id,
                    revisions_removed,
                })
            },
        )
        .await
    }

    /// Run a command or a script on the guest of a `Ready` deployment.
    pub async fn exec(
        &self,
        environment: Option<&str>,
        deployment: Option<&str>,
        request: ExecRequest,
    ) -> AppResult<ExecResult> {
        let record = self.resolve_deployment(environment, deployment).await?;
        let env = self
            .ports
            .catalog
            .get_environment_revision(&record.environment, record.revision)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                AppError::failure("environment revision of the deployment is missing")
            })?;
        let mut command = match (&request.script, request.argv.is_empty()) {
            (Some(_), false) => {
                return Err(AppError::usage(
                    "give either a script or a command, not both",
                ));
            }
            (None, true) => return Err(AppError::usage("no command and no script was given")),
            // The script travels on standard input; `bash -s` reads it.
            (Some(script), true) => GuestCommand::new(["bash", "-s"]).stdin_secret(script.clone()),
            (None, false) => GuestCommand::new(request.argv.clone()),
        }
        .timeout(request.timeout_secs.clamp(1, 86_400));
        if request.sudo {
            command = command.sudo();
        }
        let out = self.lifecycle.exec(&record, &env, &command).await?;
        Ok(ExecResult {
            deployment: record.id,
            exit_code: out.exit_code,
            stdout: crate::redact::sanitize(&out.stdout),
            stderr: crate::redact::sanitize(&out.stderr),
        })
    }

    // --- lifecycle ---------------------------------------------------------------------

    /// Plan a deployment. Read only: no operation record, no mutation.
    pub async fn plan_deployment(
        &self,
        name: &str,
        profile: Option<&str>,
    ) -> AppResult<DeployOutcome> {
        let env = self.environment(name).await?;
        let profile = self.profile_for(&env, profile)?;
        self.lifecycle
            .deploy(
                profile,
                &env,
                DeployOptions {
                    plan_only: true,
                    purpose: DeploymentPurpose::Deploy,
                },
                &CancellationToken::new(),
            )
            .await
    }

    pub async fn deploy(
        &self,
        name: &str,
        profile: Option<&str>,
        request_id: &str,
    ) -> AppResult<OpResult<DeployOutcome>> {
        let env = self.environment(name).await?;
        let profile = self.profile_for(&env, profile)?.clone();
        let lifecycle = self.lifecycle.clone();
        self.run_op(
            OperationKind::Deploy,
            request_id,
            &format!("deploy:{name}"),
            |cancel| async move {
                self.authorize_environment(
                    &profile,
                    &env,
                    "environment.deploy",
                    DeploymentPurpose::Deploy,
                )
                .await?;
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
                // A guest restored from a captured artifact is finalized
                // after boot (ART-02).
                if let DeployOutcome::Ready { deployment } = &outcome
                    && !deployment.reused
                    && env.installer.is_some()
                    && env.ssh.is_some()
                    && env.fixed_snapshot().is_some()
                {
                    lifecycle
                        .finalize_restore(&deployment.deployment, &env, &cancel)
                        .await
                        .map_err(|e| {
                            e.with_recovery(format!(
                                "scaleway-client env destroy {} --deployment {}",
                                env.id, deployment.deployment.id
                            ))
                        })?;
                }
                Ok(outcome)
            },
        )
        .await
    }

    /// Resolve the explicit destroy scope: a deployment ID, or an
    /// environment with exactly one open deployment.
    pub async fn resolve_deployment(
        &self,
        environment: Option<&str>,
        deployment: Option<&str>,
    ) -> AppResult<DeploymentRecord> {
        let all = self
            .ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?;
        if let Some(raw) = deployment {
            let id = DeploymentId::parse(raw).map_err(|e| AppError::usage(e.to_string()))?;
            let found = all
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| AppError::usage(format!("deployment {id} is not known")))?;
            if let Some(env) = environment
                && found.environment.as_str() != env
            {
                return Err(AppError::usage(format!(
                    "deployment {id} belongs to environment {}, not {env}",
                    found.environment
                )));
            }
            return Ok(found);
        }
        let Some(env) = environment else {
            return Err(AppError::usage(
                "an explicit scope is required: an environment name or a deployment ID",
            ));
        };
        let mut open: Vec<DeploymentRecord> = all
            .into_iter()
            .filter(|d| d.environment.as_str() == env && d.state != DeploymentState::Closed)
            .collect();
        match open.len() {
            0 => Err(AppError::usage(format!(
                "environment {env} has no open deployment"
            ))),
            1 => Ok(open.remove(0)),
            n => Err(AppError::usage(format!(
                "environment {env} has {n} open deployments; pass --deployment <id>"
            ))),
        }
    }

    pub async fn destroy(
        &self,
        environment: Option<&str>,
        deployment: Option<&str>,
        request_id: &str,
    ) -> AppResult<OpResult<CleanupReport>> {
        let record = self.resolve_deployment(environment, deployment).await?;
        let profile = self.config.profile(Some(record.profile.as_str()))?.clone();
        let lifecycle = self.lifecycle.clone();
        self.run_op(
            OperationKind::Destroy,
            request_id,
            &format!("destroy:{}", record.id),
            |_cancel| async move {
                let report = lifecycle.destroy(&profile, &record.id).await?;
                if report.is_clean() {
                    Ok(report)
                } else {
                    Err(cleanup_error(&report))
                }
            },
        )
        .await
    }

    /// Reconcile and clean failed or unfinished deployments in a profile.
    /// `dry_run` only observes.
    pub async fn cleanup(
        &self,
        profile: Option<&str>,
        dry_run: bool,
        request_id: &str,
    ) -> AppResult<OpResult<ReconcileReport>> {
        let profile = self.profile(profile)?.clone();
        if dry_run {
            let report = self
                .lifecycle
                .reconcile(&profile.scope(), ReconcileMode::Observe)
                .await?;
            return Ok(OpResult {
                operation: OperationId::generate(),
                replayed: false,
                result: report,
            });
        }
        let lifecycle = self.lifecycle.clone();
        self.run_op(
            OperationKind::Cleanup,
            request_id,
            &format!("cleanup:{}", profile.name),
            |_cancel| async move {
                lifecycle
                    .reconcile(&profile.scope(), ReconcileMode::Repair)
                    .await
            },
        )
        .await
    }

    /// The error that a reconcile report implies, if any (exit codes 7, 8).
    pub fn reconcile_error(report: &ReconcileReport) -> Option<AppError> {
        if !report.unresolved.is_empty() {
            let remaining = report
                .unresolved
                .iter()
                .flat_map(|u| u.remaining.iter().map(|r| r.resource.clone()))
                .collect();
            return Some(
                AppError::new(
                    ErrorKind::CleanupIncomplete,
                    "cleanup is incomplete; resources may still bill",
                )
                .with_remaining(remaining)
                .with_recovery("scaleway-client cleanup"),
            );
        }
        if !report.ambiguous.is_empty() {
            return Some(AppError::ambiguous(format!(
                "ambiguous ownership needs an operator: {}",
                report.ambiguous.join("; ")
            )));
        }
        None
    }

    // --- factory -----------------------------------------------------------------------

    pub async fn build(
        &self,
        name: &str,
        profile: Option<&str>,
        capture: Option<CaptureOptions>,
        request_id: &str,
    ) -> AppResult<OpResult<BuildResult>> {
        let env = self.environment(name).await?;
        let profile = self.profile_for(&env, profile)?.clone();
        let lifecycle = self.lifecycle.clone();
        self.run_op(
            OperationKind::Build,
            request_id,
            &format!("build:{name}"),
            |cancel| async move {
                self.authorize_environment(
                    &profile,
                    &env,
                    "environment.build",
                    DeploymentPurpose::Build,
                )
                .await?;
                lifecycle.build(&profile, &env, capture, &cancel).await
            },
        )
        .await
    }

    pub async fn capture(
        &self,
        environment: Option<&str>,
        deployment: Option<&str>,
        options: CaptureOptions,
        request_id: &str,
    ) -> AppResult<OpResult<Artifact>> {
        let record = self.resolve_deployment(environment, deployment).await?;
        let profile = self.config.profile(Some(record.profile.as_str()))?.clone();
        let lifecycle = self.lifecycle.clone();
        self.run_op(
            OperationKind::Capture,
            request_id,
            &format!("capture:{}", record.id),
            |_cancel| async move {
                let size = self
                    .budget(&profile)
                    .deployment_volume_bytes(&record.id)
                    .await;
                self.authorize_storage(
                    &profile,
                    "artifact.capture",
                    &record.id.to_string(),
                    crate::budget::StorageKind::Snapshot,
                    size,
                )
                .await?;
                lifecycle.capture(&profile, &record.id, &options).await
            },
        )
        .await
    }

    /// Run the environment's recipe on an existing `Ready` deployment.
    pub async fn install_application(
        &self,
        environment: Option<&str>,
        deployment: Option<&str>,
        request_id: &str,
    ) -> AppResult<OpResult<BuildResult>> {
        let record = self.resolve_deployment(environment, deployment).await?;
        if record.state != DeploymentState::Ready {
            return Err(AppError::usage(format!(
                "deployment {} is {}, not ready",
                record.id, record.state
            )));
        }
        let env = self
            .ports
            .catalog
            .get_environment_revision(&record.environment, record.revision)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                AppError::failure("environment revision of the deployment is missing")
            })?;
        let lifecycle = self.lifecycle.clone();
        self.run_op(
            OperationKind::Install,
            request_id,
            &format!("install:{}", record.id),
            |cancel| async move { lifecycle.install_on(&record, &env, &cancel).await },
        )
        .await
    }

    // --- artifacts ---------------------------------------------------------------------

    pub async fn list_artifacts(&self) -> AppResult<Vec<Artifact>> {
        self.ports
            .catalog
            .list_artifacts()
            .await
            .map_err(store_error)
    }

    pub async fn get_artifact(&self, id: &str) -> AppResult<Artifact> {
        self.ports
            .catalog
            .get_artifact(id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::usage(format!("artifact {id} is not registered")))
    }

    /// Register an existing snapshot as an artifact. Imported artifacts are
    /// protected and unmanaged by default (CAT-02). Local write only.
    pub async fn import_artifact(
        &self,
        profile: Option<&str>,
        snapshot: &str,
    ) -> AppResult<Artifact> {
        let profile = self.profile(profile)?;
        let id = SnapshotId::new(snapshot).map_err(|e| AppError::usage(e.to_string()))?;
        if let Some(existing) = self
            .ports
            .catalog
            .get_artifact(snapshot)
            .await
            .map_err(store_error)?
        {
            return Ok(existing);
        }
        let scope = profile.scope();
        let seen = self
            .ports
            .inventory
            .get_snapshot(&scope, &id)
            .await
            .map_err(|e| AppError::from_class(e.class, e.to_string()))?
            .ok_or_else(|| {
                AppError::usage(format!(
                    "snapshot {snapshot} was not found in zone {}",
                    scope.zone
                ))
            })?;
        let mut artifact = Artifact::imported(
            snapshot.to_owned(),
            ArtifactKind::Snapshot,
            scope.project.clone(),
            scope.zone.clone(),
        );
        artifact.size_bytes = seen.size_bytes;
        artifact.storage_type = seen.storage_class;
        self.ports
            .catalog
            .put_artifact(&artifact)
            .await
            .map_err(store_error)?;
        Ok(artifact)
    }

    pub async fn restore_volume(
        &self,
        profile: Option<&str>,
        artifact: &str,
        request_id: &str,
    ) -> AppResult<OpResult<RestoreResult>> {
        let profile = self.profile(profile)?.clone();
        let lifecycle = self.lifecycle.clone();
        let artifact = artifact.to_owned();
        self.run_op(
            OperationKind::Restore,
            request_id,
            &format!("restore:{artifact}"),
            |_cancel| async move {
                let size = self
                    .ports
                    .catalog
                    .get_artifact(&artifact)
                    .await
                    .map_err(store_error)?
                    .and_then(|a| a.size_bytes);
                self.authorize_storage(
                    &profile,
                    "volume.restore",
                    &artifact,
                    crate::budget::StorageKind::Volume,
                    size,
                )
                .await?;
                let (deployment, volume) = lifecycle.restore_volume(&profile, &artifact).await?;
                Ok(RestoreResult {
                    note: format!(
                        "volume {} bills as storage until `env destroy --deployment {}`",
                        volume.id, deployment.id
                    ),
                    deployment: deployment.id,
                    volume,
                })
            },
        )
        .await
    }

    pub async fn plan_prune(&self, name: &str) -> AppResult<PrunePlan> {
        let env = self.environment(name).await?;
        self.lifecycle.plan_prune(&env).await
    }

    pub async fn delete_artifact(
        &self,
        profile: Option<&str>,
        artifact: &str,
        explicitly_authorized: bool,
        request_id: &str,
    ) -> AppResult<OpResult<Artifact>> {
        let profile = self.profile(profile)?.clone();
        let lifecycle = self.lifecycle.clone();
        let artifact = artifact.to_owned();
        self.run_op(
            OperationKind::ArtifactDelete,
            request_id,
            &format!("artifact-delete:{artifact}"),
            |_cancel| async move {
                lifecycle
                    .delete_artifact(&profile, &artifact, explicitly_authorized)
                    .await
            },
        )
        .await
    }

    // --- inventory ---------------------------------------------------------------------

    /// Inventory of the profile scope, annotated with ownership. An
    /// inventory observation is not proof of ownership (CAT-03).
    pub async fn list_resources(&self, profile: Option<&str>) -> AppResult<ResourceList> {
        let profile = self.profile(profile)?;
        let scope = profile.scope();
        let fail =
            |e: CloudError| AppError::from_class(e.class, format!("inventory read failed: {e}"));
        let mut owned: std::collections::BTreeMap<ResourceRef, DeploymentId> = Default::default();
        for d in self
            .ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?
        {
            for a in self
                .ports
                .catalog
                .list_attempts(&d.id)
                .await
                .map_err(store_error)?
            {
                for r in self
                    .ports
                    .catalog
                    .list_resources(&a.id)
                    .await
                    .map_err(store_error)?
                {
                    if r.status == ResourceStatus::Present && r.class == ResourceClass::Disposable {
                        owned.insert(r.resource, d.id);
                    }
                }
            }
        }
        let artifacts = self
            .ports
            .catalog
            .list_artifacts()
            .await
            .map_err(store_error)?;
        let label = |r: &ResourceRef, name: Option<&str>, tags: &[String]| match owned.get(r) {
            Some(d) => format!("owned by deployment {d}"),
            None if OwnershipMarker::looks_like_ours(name, tags) => {
                "marker without record".to_owned()
            }
            None => "foreign".to_owned(),
        };
        let servers = self
            .ports
            .inventory
            .list_servers(&scope)
            .await
            .map_err(fail)?;
        let volumes = self
            .ports
            .inventory
            .list_volumes(&scope)
            .await
            .map_err(fail)?;
        let ips = self.ports.inventory.list_ips(&scope).await.map_err(fail)?;
        let snapshots = self
            .ports
            .inventory
            .list_snapshots(&scope)
            .await
            .map_err(fail)?;
        Ok(ResourceList {
            zone: scope.zone.clone(),
            servers: servers
                .into_iter()
                .map(|s| OwnedView {
                    ownership: label(&ResourceRef::server(&s.id), Some(&s.name), &s.tags),
                    resource: s,
                })
                .collect(),
            volumes: volumes
                .into_iter()
                .map(|v| OwnedView {
                    ownership: label(&ResourceRef::volume(&v.id), Some(&v.name), &v.tags),
                    resource: v,
                })
                .collect(),
            ips: ips
                .into_iter()
                .map(|i| OwnedView {
                    ownership: label(&ResourceRef::public_ip(&i.id), None, &i.tags),
                    resource: i,
                })
                .collect(),
            snapshots: snapshots
                .into_iter()
                .map(|s| OwnedView {
                    ownership: match artifacts.iter().find(|a| a.provider_id == s.id.as_str()) {
                        Some(a) if a.protected => "registered artifact (protected)".to_owned(),
                        Some(_) => "registered artifact".to_owned(),
                        None => "foreign".to_owned(),
                    },
                    resource: s,
                })
                .collect(),
            note: "an inventory observation is not proof of ownership".to_owned(),
        })
    }

    pub async fn list_deployments(&self) -> AppResult<Vec<DeploymentRecord>> {
        self.ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)
    }

    pub async fn get_deployment(&self, id: &str) -> AppResult<DeploymentView> {
        let id = DeploymentId::parse(id).map_err(|e| AppError::usage(e.to_string()))?;
        let deployment = self
            .ports
            .catalog
            .get_deployment(&id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::usage(format!("deployment {id} is not known")))?;
        let attempts = self
            .ports
            .catalog
            .list_attempts(&id)
            .await
            .map_err(store_error)?;
        let mut resources = Vec::new();
        for a in &attempts {
            resources.extend(
                self.ports
                    .catalog
                    .list_resources(&a.id)
                    .await
                    .map_err(store_error)?,
            );
        }
        Ok(DeploymentView {
            deployment,
            attempts,
            resources,
        })
    }

    // --- finops ------------------------------------------------------------------------

    pub async fn costs(&self, profile: Option<&str>, period: Option<&str>) -> AppResult<CostsView> {
        let profile = self.profile(profile)?;
        self.lifecycle
            .costs(
                profile,
                &self.config.default_cost,
                period,
                self.config.stale_after_secs,
            )
            .await
    }

    pub async fn estimate_cost(&self, name: &str, hours: Decimal) -> AppResult<CostEstimate> {
        let env = self.environment(name).await?;
        let profile = self.profile_for(&env, None)?;
        self.lifecycle
            .estimate_cost(profile, &self.config.default_cost, &env, hours)
            .await
    }

    pub async fn find_waste(&self, profile: Option<&str>) -> AppResult<Vec<WasteFinding>> {
        let profile = self.profile(profile)?;
        self.lifecycle
            .find_waste(profile, &self.config.default_cost)
            .await
    }

    pub async fn find_idle(&self, profile: Option<&str>) -> AppResult<Vec<WasteFinding>> {
        Ok(self
            .find_waste(profile)
            .await?
            .into_iter()
            .filter(|f| {
                matches!(
                    f.kind,
                    WasteKind::IdleUnknown
                        | WasteKind::MaxRuntimeExceeded
                        | WasteKind::StoppedInstance
                )
            })
            .collect())
    }

    pub async fn find_orphans(&self, profile: Option<&str>) -> AppResult<Vec<WasteFinding>> {
        Ok(self
            .find_waste(profile)
            .await?
            .into_iter()
            .filter(|f| {
                matches!(
                    f.kind,
                    WasteKind::PossibleOrphan
                        | WasteKind::UnattachedIp
                        | WasteKind::DetachedVolume
                        | WasteKind::InterruptedOperation
                )
            })
            .collect())
    }

    pub async fn plan_optimization(&self, profile: Option<&str>) -> AppResult<OptimizationPlan> {
        let profile = self.profile(profile)?;
        self.lifecycle
            .plan_optimization(profile, &self.config.default_cost)
            .await
    }

    pub async fn apply_optimization(
        &self,
        profile: Option<&str>,
        plan: &str,
        explicitly_authorized: bool,
        request_id: &str,
    ) -> AppResult<OpResult<ApplyReport>> {
        let profile = self.profile(profile)?.clone();
        let lifecycle = self.lifecycle.clone();
        let default_cost = self.config.default_cost.clone();
        let plan = plan.to_owned();
        self.run_op(
            OperationKind::Optimize,
            request_id,
            &format!("optimize:{plan}"),
            |_cancel| async move {
                lifecycle
                    .apply_optimization(&profile, &default_cost, &plan, explicitly_authorized)
                    .await
            },
        )
        .await
    }

    pub async fn monitor_once(
        &self,
        profile: Option<&str>,
        interval_secs: u64,
    ) -> AppResult<MonitorReport> {
        let profile = self.profile(profile)?;
        Ok(self
            .lifecycle
            .monitor_once(
                profile,
                &self.config.default_cost,
                interval_secs,
                self.config.stale_after_secs,
            )
            .await)
    }

    // --- operations --------------------------------------------------------------------

    pub async fn operation_status(&self, id: &str) -> AppResult<OperationRecord> {
        let id = OperationId::parse(id).map_err(|e| AppError::usage(e.to_string()))?;
        self.operations.status(&id).await
    }

    pub async fn cancel_operation(&self, id: &str) -> AppResult<OperationRecord> {
        let id = OperationId::parse(id).map_err(|e| AppError::usage(e.to_string()))?;
        self.operations.cancel(&id).await
    }

    // --- chat --------------------------------------------------------------------------

    /// Provision or reuse a `Ready` runtime and return its endpoint
    /// (CHAT-01, CHAT-02).
    pub async fn chat_connect(&self, name: &str, request_id: &str) -> AppResult<ChatConnection> {
        let env = self.environment(name).await?;
        let chat = env
            .chat
            .clone()
            .ok_or_else(|| AppError::usage(format!("environment {name} has no [chat] section")))?;
        let endpoint_def = env
            .chat_endpoint()
            .cloned()
            .ok_or_else(|| AppError::usage("chat endpoint is not defined"))?;
        let outcome = self.deploy(name, None, request_id).await?;
        let DeployOutcome::Ready { deployment } = outcome.result else {
            return Err(AppError::failure("deployment did not become ready"));
        };
        let record = deployment.deployment.clone();
        let base_url = record
            .endpoint_base_url
            .clone()
            .ok_or_else(|| AppError::failure("deployment has no endpoint"))?;
        let token: Option<SecretString> = match &chat.api_key_ref {
            Some(r) => Some(
                self.ports
                    .credentials
                    .resolve(r)
                    .await
                    .map_err(|e| AppError::usage(format!("inference API key: {e}")))?,
            ),
            None => None,
        };
        let mut endpoint = InferenceEndpoint::new(base_url, token);
        endpoint.trusted_certificate_pem = self
            .inference_trusted_certificate(deployment.deployment.id)
            .await;
        let mut warnings = deployment.warnings.clone();
        if endpoint_def.scheme == Scheme::Http {
            // Printed every session (CHAT-01). The manifest already holds
            // the explicit acceptance; there is no prompt.
            warnings.push(
                "WARNING: plain HTTP. The API token and the conversation travel unencrypted (allow_plain_http = true)."
                    .to_owned(),
            );
        }
        if deployment.reused {
            // A reused runtime is checked again before the first message.
            let deadline = self
                .ports
                .clock
                .now()
                .plus_secs(self.config.timeouts.startup_secs);
            self.lifecycle
                .wait_inference_ready(
                    &endpoint,
                    &chat,
                    &HealthSpec {
                        models_probe: env.health.models_probe,
                        smoke_test: None,
                    },
                    deadline,
                    &CancellationToken::new(),
                )
                .await
                .map_err(|f| AppError::from_class(f.class, f.message))?;
        }
        Ok(ChatConnection {
            deployment: record,
            environment: env,
            endpoint,
            reused: deployment.reused,
            warnings,
        })
    }
}
