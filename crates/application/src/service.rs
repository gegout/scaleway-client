//! Service lifecycle (design v2, section 5):
//! `discover → estimate → provision → initialize → validate → consume →
//! suspend → resume → destroy`.
//!
//! A service is compiled to an [`EnvironmentRevision`] and deployed through
//! the existing [`Lifecycle`]: ownership markers, journal, hardware
//! fallback, central cleanup and reconciliation are reused unchanged. This
//! module never mutates the cloud itself. It decides *what* to deploy
//! (budget gate, zone order, reuse, `max_instances`), runs the application
//! engine on the guest, and keeps the [`ServiceInstance`] document.
//!
//! Rules this module keeps:
//!
//! * Every write of an instance document happens under the per-service
//!   lease lock, so two processes cannot both create a runtime for a
//!   service limited to one instance.
//! * The budget gate runs before anything is provisioned or restarted.
//!   A candidate the budget refuses is skipped and recorded, exactly like a
//!   capacity failure. When every candidate is refused nothing is created.
//! * A failure after provisioning destroys the runtime through central
//!   cleanup, marks the instance `failed` and releases the reservation.
//! * A snapshot kept by a `release` suspend is the instance's data. It is
//!   recorded on the instance before the runtime is destroyed, and it is
//!   deleted only on an explicit request (INV-3).
//! * Instance documents, results and audit entries hold references to
//!   secrets, never values (INV-5).

use crate::apps::{AppEngine, InstallReport};
use crate::budget::{BudgetEngine, BudgetSettings, StorageKind};
use crate::catalog::{Catalog, SERVICE_INSTANCE_KIND};
use crate::config::{AppConfig, Profile};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::factory::CaptureOptions;
use crate::guest::{
    GuestJob, GuestService, JobId, JobLogChunk, JobRequest, JobStatus, RunRequest, RunResult,
};
use crate::lifecycle::Lifecycle;
use crate::lifecycle::cleanup::CleanupReport;
use crate::lifecycle::deploy::{
    DeployOptions, DeployOutcome, DeployResult, cleanup_error, lock_error, store_error,
};
use crate::ports::*;
use crate::records::*;
use crate::redact::sanitize;
use rust_decimal::Decimal;
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;
use tokio_util::sync::CancellationToken;

const LOCK_ATTEMPTS: u32 = 600;
const LOCK_WAIT_MS: u64 = 100;
const MAX_LEASE_SECS: u64 = 90 * 86_400;
const MAX_FAILURE_CHARS: usize = 500;
const RESUME_ENV_ID_CHARS: usize = 8;

pub const ESTIMATE_NOTE: &str = "ESTIMATE from hourly rates and local running time. It is not a provider-reported cost. Storage, public IP and egress are not included.";
pub const RESIDUAL_NOTE: &str = "While an instance exists its volume and public IP bill, also when it is suspended in stop mode. A release suspend leaves only the snapshot, which bills as snapshot storage. These amounts are not in the compute figure.";

// --- options and results ----------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployServiceOptions {
    /// Agent the usage is attributed to. `None`: the CLI.
    #[serde(default)]
    pub agent: Option<String>,
    /// Lease of the instance. `None`: the service's `policy.lease_secs`.
    #[serde(default)]
    pub lease_secs: Option<u64>,
    /// Reuse a compatible `ready` instance. `None`: `policy.reuse`.
    #[serde(default)]
    pub reuse: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestroyOptions {
    /// Also delete the snapshots this instance retained. Never implied.
    #[serde(default)]
    pub delete_retained: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceFilter {
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub state: Option<ServiceState>,
    /// Destroyed instances are left out unless this is set.
    #[serde(default)]
    pub include_destroyed: bool,
}

/// A hardware candidate that was not used, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedCandidate {
    pub commercial_type: CommercialType,
    pub zone: Zone,
    /// `zone`, `availability`, `budget` or `capacity`.
    pub stage: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceDeployResult {
    pub instance: ServiceInstance,
    /// An existing `ready` instance was returned; nothing was provisioned.
    pub reused: bool,
    pub skipped: Vec<SkippedCandidate>,
    pub install: Option<InstallReport>,
    pub health: Option<HealthReport>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateEstimate {
    /// Position in the fallback order, from 1.
    pub order: u32,
    pub commercial_type: CommercialType,
    pub zone: Zone,
    pub availability: Availability,
    /// ESTIMATE basis. `None`: unknown, never zero.
    pub hourly_rate: Option<Money>,
    pub rate_provenance: Option<RateProvenance>,
    pub gpu_count: Option<u32>,
    /// ESTIMATE: hourly rate times the requested hours.
    pub compute_cost: Option<Money>,
    /// What the budget gate would decide right now. `None` when the
    /// candidate is skipped before the gate.
    pub budget: Option<SpendDecision>,
    /// Why a deploy would not try this candidate. `None`: it would.
    pub skipped: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceEstimate {
    pub service: String,
    pub version: Version,
    pub profile: ProfileName,
    pub base: BaseSource,
    pub hours: String,
    pub candidates: Vec<CandidateEstimate>,
    /// `order` of the cheapest candidate a deploy could use.
    pub cheapest_allowed: Option<u32>,
    pub residual_note: String,
    pub note: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub instance: ServiceInstance,
    pub deployment: Option<DeploymentRecord>,
    pub resources: Vec<ResourceRecord>,
    pub lease_expired: bool,
    pub lease_remaining_secs: Option<u64>,
    /// Seconds with a running server. Suspended time is not counted.
    pub compute_secs: u64,
    /// ESTIMATE: hourly rate times `compute_secs`. `None`: rate unknown.
    pub estimated_compute_cost: Option<Money>,
    pub cost_note: String,
    /// What still bills besides compute.
    pub residual: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceSuspendResult {
    pub instance: ServiceInstance,
    pub mode: SuspendMode,
    /// Snapshot kept by a `release` suspend.
    pub artifact: Option<String>,
    /// What still bills while the instance is suspended.
    pub residual: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceResumeResult {
    pub instance: ServiceInstance,
    pub health: Option<HealthReport>,
    pub skipped: Vec<SkippedCandidate>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptArtifact {
    pub artifact: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceDestroyResult {
    pub instance: ServiceInstance,
    pub cleanup: Option<CleanupReport>,
    pub deleted_artifacts: Vec<String>,
    /// Snapshots that still exist and still bill.
    pub kept_artifacts: Vec<KeptArtifact>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactBuildOptions {
    #[serde(default)]
    pub agent: Option<String>,
    /// Keep the build runtime as a `ready` instance. Default: destroy it.
    #[serde(default)]
    pub keep_runtime: bool,
    /// Register the artifact without protection. Default: protected.
    #[serde(default)]
    pub unprotected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactBuildResult {
    pub artifact: Artifact,
    pub instance: ServiceInstance,
    /// `destroyed` or `kept`.
    pub runtime: String,
    pub install: Option<InstallReport>,
    pub health: Option<HealthReport>,
    pub skipped: Vec<SkippedCandidate>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactCaptureOptions {
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub unprotected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactCaptureResult {
    pub artifact: Artifact,
    pub instance: ServiceInstance,
    pub health: Option<HealthReport>,
    pub warnings: Vec<String>,
}

/// Idle state of an instance (design v2, section 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum IdleState {
    /// No client activity for `idle_timeout_secs` and, when the application
    /// has an idle probe, the probe agrees.
    Idle {
        since: Timestamp,
    },
    Active,
    Unknown {
        why: String,
    },
}

// --- internals --------------------------------------------------------------------

/// A resolved service: its definitions, profile and who asks.
struct Ctx {
    service: ServiceDef,
    app: Option<ApplicationDef>,
    hardware: Option<HardwareProfile>,
    profile: Profile,
    agent: Option<String>,
    actor: String,
}

impl Ctx {
    fn candidates(&self) -> &[CatalogCandidate] {
        match &self.hardware {
            Some(h) => &h.candidates,
            None => &self.service.candidates,
        }
    }
}

/// One hardware candidate with what is known about it.
#[derive(Debug, Clone)]
struct Cand {
    commercial_type: CommercialType,
    zone: Zone,
    note: String,
    availability: Availability,
    rate: Option<Money>,
    provenance: Option<RateProvenance>,
    gpu_count: Option<u32>,
    /// Set when the candidate may not be tried at all.
    skipped: Option<String>,
}

/// Where a service boots from, and which zones it may use.
struct Base {
    source: BaseSource,
    /// Zone of a candidate that names none.
    default_zone: Zone,
    /// A snapshot is zonal: only this zone may be used.
    only_zone: Option<Zone>,
}

struct Launch {
    zones: Vec<(Zone, Vec<Cand>)>,
    skipped: Vec<SkippedCandidate>,
    reservation: Option<ReservationId>,
}

#[derive(Clone)]
pub struct Services {
    ports: Ports,
    config: AppConfig,
    lifecycle: Lifecycle,
    catalog: Catalog,
    guest: GuestService,
    apps: AppEngine,
}

fn actor_of(agent: Option<&str>) -> String {
    agent.unwrap_or("cli").to_owned()
}

fn bounded(message: &str) -> String {
    sanitize(message).chars().take(MAX_FAILURE_CHARS).collect()
}

fn transition(instance: &mut ServiceInstance, next: ServiceState) -> AppResult<()> {
    instance
        .set_state(next)
        .map_err(|e| AppError::usage(format!("service instance {}: {e}", instance.id)))
}

fn hours_of(secs: Option<u64>) -> Decimal {
    match secs {
        Some(secs) => (Decimal::from(secs) / Decimal::from(3600u32)).round_dp(4),
        None => Decimal::ZERO,
    }
}

fn exceeds(rate: &Money, ceiling: &Money) -> Result<bool, String> {
    rate.exceeds(ceiling).map_err(|e| e.to_string())
}

fn skip(c: &Cand, stage: &str, reason: impl Into<String>) -> SkippedCandidate {
    SkippedCandidate {
        commercial_type: c.commercial_type.clone(),
        zone: c.zone.clone(),
        stage: stage.to_owned(),
        reason: bounded(&reason.into()),
    }
}

fn unhealthy(report: &HealthReport) -> AppError {
    let failed: Vec<String> = report
        .checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| format!("{}: {}", c.name, sanitize(&c.detail)))
        .collect();
    AppError::from_class(
        FailureClass::Health,
        format!("health validation failed: {}", failed.join("; ")),
    )
}

impl Services {
    pub fn new(ports: Ports, config: AppConfig, lifecycle: Lifecycle) -> Self {
        Self {
            catalog: Catalog::new(ports.clone(), ports.manifests.clone()),
            guest: GuestService::from_ports(&ports),
            apps: AppEngine::from_ports(&ports),
            ports,
            config,
            lifecycle,
        }
    }

    pub fn apps(&self) -> &AppEngine {
        &self.apps
    }

    fn budget(&self, profile: &Profile) -> BudgetEngine {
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

    fn progress(&self, message: impl Into<String>) {
        self.ports.progress.emit(ProgressEvent {
            phase: "service".to_owned(),
            message: sanitize(&message.into()),
            elapsed_secs: None,
        });
    }

    /// Best effort: a finished cloud operation is not failed because the
    /// audit line could not be written. Budget decisions are different:
    /// the gate refuses to hand out a decision it could not audit.
    async fn audit(
        &self,
        actor: &str,
        action: &str,
        subject: &str,
        decision: &str,
        detail: serde_json::Value,
    ) {
        let entry = AuditEntry::new(self.ports.clock.now(), actor, action, subject, decision)
            .with_detail(&detail);
        if let Err(e) = self.ports.catalog.append_audit(&entry).await {
            self.progress(format!("audit entry for {action} was not written: {e}"));
        }
    }

    // --- instance documents ---------------------------------------------------------

    async fn instances(&self) -> AppResult<Vec<ServiceInstance>> {
        self.ports
            .catalog
            .list_documents(SERVICE_INSTANCE_KIND)
            .await
            .map_err(store_error)?
            .into_iter()
            .map(|(key, json)| {
                serde_json::from_str::<ServiceInstance>(&json).map_err(|e| {
                    store_error(StoreError::Failure(format!(
                        "corrupt service instance record {key}: {e}"
                    )))
                })
            })
            .collect()
    }

    async fn load(&self, id: &str) -> AppResult<ServiceInstance> {
        let id = ServiceInstanceId::parse(id).map_err(|e| AppError::usage(e.to_string()))?;
        let json = self
            .ports
            .catalog
            .get_document(SERVICE_INSTANCE_KIND, &id.to_string())
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::usage(format!("service instance {id} is not known")))?;
        serde_json::from_str(&json).map_err(|e| {
            store_error(StoreError::Failure(format!(
                "corrupt service instance record {id}: {e}"
            )))
        })
    }

    async fn save(&self, instance: &ServiceInstance) -> AppResult<()> {
        let json = serde_json::to_string(instance).map_err(|e| AppError::failure(e.to_string()))?;
        self.ports
            .catalog
            .put_document(
                SERVICE_INSTANCE_KIND,
                &instance.id.to_string(),
                &json,
                self.ports.clock.now(),
            )
            .await
            .map_err(store_error)
    }

    // --- locking ----------------------------------------------------------------------

    fn lock_key(profile: &Profile, service: &str) -> AppResult<LeaseKey> {
        Ok(LeaseKey {
            profile: profile.name.clone(),
            project: profile.project.clone(),
            environment: EnvironmentId::new(format!("svclock-{service}"))
                .map_err(|e| AppError::failure(e.to_string()))?,
        })
    }

    /// The per-service lease lock. Waits for a busy holder, bounded.
    async fn lock(&self, profile: &Profile, service: &str) -> AppResult<Box<dyn Lease>> {
        let key = Self::lock_key(profile, service)?;
        let mut last = None;
        for _ in 0..LOCK_ATTEMPTS {
            match self
                .ports
                .locks
                .acquire(&key, self.config.lease_ttl_secs)
                .await
            {
                Ok(lease) => return Ok(lease),
                Err(e @ LockError::Busy { .. }) => {
                    last = Some(e);
                    let wait = LOCK_WAIT_MS + self.ports.clock.jitter_ms(LOCK_WAIT_MS);
                    self.ports.clock.sleep_ms(wait).await;
                }
                Err(e) => return Err(lock_error(e)),
            }
        }
        Err(match last {
            Some(e) => lock_error(e),
            None => AppError::new(ErrorKind::Busy, format!("service {service} is busy")),
        })
    }

    async fn unlock(&self, lease: Box<dyn Lease>) {
        if let Err(e) = lease.release().await {
            self.progress(format!("service lock release failed: {e}"));
        }
    }

    // --- resolution -------------------------------------------------------------------

    fn profile_of(&self, name: Option<&ProfileName>) -> AppResult<Profile> {
        self.config.profile(name.map(|p| p.as_str())).cloned()
    }

    async fn context(&self, reference: &CatalogRef, agent: Option<&str>) -> AppResult<Ctx> {
        let service = self.catalog.service(reference).await?;
        let profile = self.profile_of(service.profile.as_ref())?;
        let app = match &service.application {
            Some(r) => Some(self.catalog.application(r).await?),
            None => None,
        };
        let hardware = match &service.hardware {
            Some(r) => Some(self.catalog.hardware(r).await?),
            None => None,
        };
        if let Some(name) = agent {
            BudgetScope::agent(name).map_err(|e| AppError::usage(e.to_string()))?;
        }
        if app.is_some() && service.ssh.is_none() {
            return Err(AppError::usage(format!(
                "service {} has an application but no [ssh] section; a guest connection is required to install and operate it",
                service.name
            )));
        }
        if let Some(app) = &app {
            self.apps.check(app)?;
        }
        Ok(Ctx {
            service,
            app,
            hardware,
            profile,
            agent: agent.map(str::to_owned),
            actor: actor_of(agent),
        })
    }

    async fn context_of(&self, instance: &ServiceInstance, agent: Option<&str>) -> AppResult<Ctx> {
        let agent = agent.or(instance.agent.as_deref());
        self.context(&instance.service_ref(), agent).await
    }

    async fn base(&self, ctx: &Ctx) -> AppResult<Base> {
        let home = ctx.profile.zone.clone();
        let what = format!("service {}", ctx.service.name);
        match ctx.service.base.source() {
            Some(ServiceBaseSource::Image(label)) => Ok(Base {
                source: BaseSource::Image(label),
                default_zone: home,
                only_zone: None,
            }),
            Some(ServiceBaseSource::Snapshot(id)) => Ok(Base {
                source: BaseSource::Snapshot(id),
                default_zone: home.clone(),
                only_zone: Some(home),
            }),
            Some(ServiceBaseSource::Artifact(id)) => {
                let artifact = self
                    .ports
                    .catalog
                    .get_artifact(&id)
                    .await
                    .map_err(store_error)?
                    .ok_or_else(|| {
                        AppError::usage(format!(
                            "{what}: artifact {id} is not registered; build or import it first"
                        ))
                    })?;
                if artifact.kind != ArtifactKind::Snapshot
                    || artifact.state != ArtifactState::Available
                {
                    return Err(AppError::usage(format!(
                        "{what}: artifact {id} is not an available snapshot (state {})",
                        artifact.state.as_str()
                    )));
                }
                if artifact.project != ctx.profile.project {
                    return Err(AppError::usage(format!(
                        "{what}: artifact {id} belongs to another project"
                    )));
                }
                let snapshot = SnapshotId::new(artifact.provider_id.clone())
                    .map_err(|e| AppError::usage(e.to_string()))?;
                Ok(Base {
                    source: BaseSource::Snapshot(snapshot),
                    default_zone: artifact.zone.clone(),
                    only_zone: Some(artifact.zone),
                })
            }
            None => Err(AppError::usage(format!(
                "{what}: exactly one of image, snapshot and artifact is required"
            ))),
        }
    }

    /// Every candidate of the service, in order, with availability, rate
    /// and provenance from the existing product lookup. Read only.
    async fn candidates(&self, ctx: &Ctx, base: &Base) -> (Vec<Cand>, Vec<String>) {
        let mut notes = Vec::new();
        let listed = ctx.candidates();
        let mut by_zone: BTreeMap<Zone, Vec<CommercialType>> = BTreeMap::new();
        for c in listed {
            let zone = c.zone.clone().unwrap_or_else(|| base.default_zone.clone());
            by_zone
                .entry(zone)
                .or_default()
                .push(c.commercial_type.clone());
        }
        let mut products: BTreeMap<Zone, Option<BTreeMap<CommercialType, ProductInfo>>> =
            BTreeMap::new();
        for (zone, types) in &by_zone {
            if base.only_zone.as_ref().is_some_and(|only| only != zone) {
                continue;
            }
            let scope = ctx.profile.scope_in(zone);
            match self.ports.inventory.products(&scope, types).await {
                Ok(p) => {
                    products.insert(zone.clone(), Some(p));
                }
                Err(e) => {
                    notes.push(format!(
                        "product metadata of zone {zone} is unavailable; availability and rates there are unknown: {}",
                        sanitize(&e.to_string())
                    ));
                    products.insert(zone.clone(), None);
                }
            }
        }
        let configured = &self.config.default_cost.configured_hourly_rates;
        let mut out = Vec::new();
        for c in listed {
            let zone = c.zone.clone().unwrap_or_else(|| base.default_zone.clone());
            let mut cand = Cand {
                commercial_type: c.commercial_type.clone(),
                zone: zone.clone(),
                note: c.note.clone(),
                availability: Availability::Unknown,
                rate: None,
                provenance: None,
                gpu_count: None,
                skipped: None,
            };
            if let Some(only) = &base.only_zone
                && only != &zone
            {
                // INV-7 as amended: a snapshot is zonal, never substituted.
                cand.skipped = Some(format!(
                    "zone fallback is allowed only for an image base; this service boots from a snapshot in {only}, so the candidate in {zone} is not tried"
                ));
                out.push(cand);
                continue;
            }
            let info = match products.get(&zone) {
                Some(Some(p)) => {
                    let info = p.get(&c.commercial_type);
                    cand.availability = match info {
                        Some(i) => i.availability,
                        None => Availability::NotOffered,
                    };
                    info
                }
                _ => None,
            };
            cand.gpu_count = info.and_then(|i| i.gpu_count);
            match info.and_then(|i| i.hourly_rate.clone()) {
                Some(rate) => {
                    cand.rate = Some(rate);
                    cand.provenance = Some(RateProvenance::VerifiedRate);
                }
                None => {
                    if let Some(rate) = configured.get(&c.commercial_type) {
                        cand.rate = Some(rate.clone());
                        cand.provenance = Some(RateProvenance::ConfiguredRate);
                    }
                }
            }
            out.push(cand);
        }
        (out, notes)
    }

    /// The service's own ceilings (hardware profile and `[budget]`).
    fn local_refusal(ctx: &Ctx, cand: &Cand, hours: Decimal) -> Option<String> {
        let ceilings = [
            ctx.hardware
                .as_ref()
                .and_then(|h| h.max_hourly_price.as_ref())
                .map(|m| ("the hardware profile's max_hourly_price", m)),
            ctx.service
                .budget
                .max_hourly_price
                .as_ref()
                .map(|m| ("the service's max_hourly_price", m)),
        ];
        for (what, ceiling) in ceilings.into_iter().flatten() {
            let Some(rate) = &cand.rate else {
                return Some(format!(
                    "{what} is set but the hourly price of {} is unknown",
                    cand.commercial_type
                ));
            };
            match exceeds(rate, ceiling) {
                Ok(false) => {}
                Ok(true) => {
                    return Some(format!("hourly price {rate} exceeds {what} {ceiling}"));
                }
                Err(e) => return Some(format!("{what} cannot be checked: {e}")),
            }
        }
        if let Some(limit) = &ctx.service.budget.max_cost_per_deployment
            && hours > Decimal::ZERO
        {
            let Some(rate) = &cand.rate else {
                return Some(format!(
                    "max_cost_per_deployment is set but the hourly price of {} is unknown",
                    cand.commercial_type
                ));
            };
            match rate
                .checked_mul(hours)
                .map_err(|e| e.to_string())
                .and_then(|cost| exceeds(&cost, limit).map(|over| (cost, over)))
            {
                Ok((_, false)) => {}
                Ok((cost, true)) => {
                    return Some(format!(
                        "estimated cost {cost} for {hours} hours exceeds max_cost_per_deployment {limit}"
                    ));
                }
                Err(e) => return Some(format!("max_cost_per_deployment cannot be checked: {e}")),
            }
        }
        None
    }

    fn spend_request(
        ctx: &Ctx,
        operation: &str,
        hardware: &CommercialType,
        rate: Option<Money>,
        gpu_count: u32,
        hours: Decimal,
    ) -> AppResult<SpendRequest> {
        let bad = |e: BudgetError| AppError::usage(e.to_string());
        let mut request = SpendRequest::new(operation, &ctx.service.name)
            .with_scope(BudgetScope::service(&ctx.service.name).map_err(bad)?)
            .with_hardware(hardware.clone(), rate, gpu_count)
            .with_hours(hours);
        if let Some(agent) = &ctx.agent {
            request = request.with_scope(BudgetScope::agent(agent).map_err(bad)?);
        }
        Ok(request)
    }

    fn cand_request(
        ctx: &Ctx,
        operation: &str,
        cand: &Cand,
        hours: Decimal,
    ) -> AppResult<SpendRequest> {
        Self::spend_request(
            ctx,
            operation,
            &cand.commercial_type,
            cand.rate.clone(),
            cand.gpu_count.unwrap_or(0),
            hours,
        )
    }

    // --- estimate ---------------------------------------------------------------------

    /// What a deploy of this service would cost and whether the budget
    /// would let it through. Read only: no reservation, no audit entry.
    pub async fn estimate(
        &self,
        service: &str,
        hours: Decimal,
        agent: Option<&str>,
    ) -> AppResult<ServiceEstimate> {
        if hours.is_sign_negative() {
            return Err(AppError::usage("hours must not be negative"));
        }
        let reference = CatalogRef::parse(service).map_err(|e| AppError::usage(e.to_string()))?;
        let ctx = self.context(&reference, agent).await?;
        let base = self.base(&ctx).await?;
        let (cands, notes) = self.candidates(&ctx, &base).await;
        let budget = self.budget(&ctx.profile);
        let mut out = Vec::new();
        let mut cheapest: Option<(u32, Money)> = None;
        for (index, cand) in cands.iter().enumerate() {
            let order = u32::try_from(index + 1).unwrap_or(u32::MAX);
            let mut entry = CandidateEstimate {
                order,
                commercial_type: cand.commercial_type.clone(),
                zone: cand.zone.clone(),
                availability: cand.availability,
                hourly_rate: cand.rate.clone(),
                rate_provenance: cand.provenance,
                gpu_count: cand.gpu_count,
                compute_cost: CostPolicy::forecast(cand.rate.as_ref(), hours)
                    .ok()
                    .flatten(),
                budget: None,
                skipped: cand.skipped.clone(),
            };
            if entry.skipped.is_none() {
                if cand.availability == Availability::NotOffered {
                    entry.skipped = Some(format!(
                        "{} is not offered in {}",
                        cand.commercial_type, cand.zone
                    ));
                }
                let decision = match Self::local_refusal(&ctx, cand, hours) {
                    Some(reason) => SpendDecision::Rejected { reason },
                    None => {
                        let request = Self::cand_request(&ctx, "service.deploy", cand, hours)?;
                        budget.preview(&request).await?
                    }
                };
                if let SpendDecision::Rejected { reason } = &decision
                    && entry.skipped.is_none()
                {
                    entry.skipped = Some(format!("refused by budget: {reason}"));
                }
                entry.budget = Some(decision);
            }
            if entry.skipped.is_none()
                && let Some(rate) = &cand.rate
            {
                let cheaper = match &cheapest {
                    None => true,
                    Some((_, best)) => best.exceeds(rate).unwrap_or(false),
                };
                if cheaper {
                    cheapest = Some((order, rate.clone()));
                }
            }
            out.push(entry);
        }
        Ok(ServiceEstimate {
            service: ctx.service.name.clone(),
            version: ctx.service.version.clone(),
            profile: ctx.profile.name.clone(),
            base: base.source,
            hours: hours.to_string(),
            candidates: out,
            cheapest_allowed: cheapest.map(|(order, _)| order),
            residual_note: RESIDUAL_NOTE.to_owned(),
            note: ESTIMATE_NOTE.to_owned(),
            notes,
        })
    }

    // --- launch -----------------------------------------------------------------------

    /// The budget gate for a launch. Each candidate is authorized (and the
    /// decision audited); refused ones are skipped and recorded. One
    /// reservation is then held for the most expensive candidate that
    /// passed, so whichever the hardware fallback selects is covered.
    async fn plan_launch(
        &self,
        ctx: &Ctx,
        cands: Vec<Cand>,
        operation: &str,
        hours: Decimal,
    ) -> AppResult<Launch> {
        let budget = self.budget(&ctx.profile);
        let mut skipped = Vec::new();
        let mut allowed: Vec<Cand> = Vec::new();
        for cand in cands {
            if let Some(reason) = &cand.skipped {
                skipped.push(skip(&cand, "zone", reason.clone()));
                continue;
            }
            if cand.availability == Availability::NotOffered {
                skipped.push(skip(
                    &cand,
                    "availability",
                    format!("{} is not offered in {}", cand.commercial_type, cand.zone),
                ));
                continue;
            }
            if let Some(reason) = Self::local_refusal(ctx, &cand, hours) {
                skipped.push(skip(&cand, "budget", reason));
                continue;
            }
            let request = Self::cand_request(ctx, operation, &cand, hours)?;
            match budget.authorize(&request, &ctx.actor).await {
                Ok(_) => allowed.push(cand),
                Err(e) if e.kind == ErrorKind::PolicyRefused => {
                    self.progress(format!(
                        "{} in {} is refused by budget: {}",
                        cand.commercial_type, cand.zone, e.message
                    ));
                    skipped.push(skip(&cand, "budget", e.message));
                }
                Err(e) => return Err(e),
            }
        }
        if allowed.is_empty() {
            let reasons: Vec<String> = skipped
                .iter()
                .map(|s| format!("{} ({}): {}", s.commercial_type, s.zone, s.reason))
                .collect();
            return Err(AppError::policy(format!(
                "service {}: no hardware candidate may be used; nothing was provisioned. {}",
                ctx.service.name,
                reasons.join("; ")
            ))
            .with_recovery(format!(
                "scaleway-client service estimate {}",
                ctx.service.name
            )));
        }
        // The most expensive allowed candidate. An unknown price ranks
        // highest: the gate decides what an unknown price means.
        let mut costliest = &allowed[0];
        for cand in &allowed[1..] {
            let higher = match (&cand.rate, &costliest.rate) {
                (None, Some(_)) => true,
                (Some(a), Some(b)) => a.exceeds(b).unwrap_or(false),
                _ => false,
            };
            if higher {
                costliest = cand;
            }
        }
        let request = Self::cand_request(ctx, operation, costliest, hours)?;
        let (_, reservation) = budget.authorize_and_reserve(&request, &ctx.actor).await?;
        let mut zones: Vec<(Zone, Vec<Cand>)> = Vec::new();
        for cand in allowed {
            match zones.iter_mut().find(|(z, _)| *z == cand.zone) {
                Some((_, group)) => group.push(cand),
                None => zones.push((cand.zone.clone(), vec![cand])),
            }
        }
        Ok(Launch {
            zones,
            skipped,
            reservation: Some(reservation),
        })
    }

    async fn release(&self, ctx: &Ctx, reservation: &mut Option<ReservationId>) {
        if let Some(id) = reservation.take()
            && let Err(e) = self.budget(&ctx.profile).release(&id).await
        {
            // It expires on its own; nothing leaks forever.
            self.progress(format!("budget reservation {id} was not released: {e}"));
        }
    }

    /// The environment a service compiles to, for one zone.
    fn compile(
        &self,
        ctx: &Ctx,
        zone: &Zone,
        base: &BaseSource,
        cands: &[Cand],
        name: Option<&EnvironmentId>,
    ) -> AppResult<EnvironmentRevision> {
        let service = &ctx.service;
        let bad = |e: IdError| AppError::usage(format!("service {}: {e}", service.name));
        let id = match name {
            Some(id) => id.clone(),
            None if *zone == ctx.profile.zone => {
                EnvironmentId::new(service.environment_name()).map_err(bad)?
            }
            None => {
                EnvironmentId::new(format!("{}-{zone}", service.environment_name())).map_err(bad)?
            }
        };
        let hardware_ceiling = ctx
            .hardware
            .as_ref()
            .and_then(|h| h.max_hourly_price.clone());
        let hourly_ceiling = match (&service.budget.max_hourly_price, hardware_ceiling) {
            (Some(s), Some(h)) => Some(if s.exceeds(&h).unwrap_or(false) {
                h
            } else {
                s.clone()
            }),
            (Some(s), None) => Some(s.clone()),
            (None, h) => h,
        };
        let configured = &self.config.default_cost.configured_hourly_rates;
        let endpoints: Vec<EndpointDef> = ctx
            .app
            .iter()
            .flat_map(|a| a.endpoints.iter().map(AppEndpoint::to_endpoint_def))
            .collect();
        let chat = match (&service.chat, &ctx.app) {
            (Some(chat), Some(app)) => {
                let endpoint = match &chat.endpoint {
                    Some(name) => Some(name.clone()),
                    None => app.chat_endpoint().map(|e| e.name.clone()),
                };
                endpoint.map(|endpoint| ChatSpec {
                    endpoint,
                    model: chat.model.clone(),
                    temperature: 0.2,
                    max_tokens: chat.max_tokens.unwrap_or(1024),
                    system_prompt: chat.system_prompt.clone(),
                    api_key_ref: chat.api_key_ref.clone(),
                    allow_plain_http: chat.allow_plain_http,
                })
            }
            _ => None,
        };
        let revision = EnvironmentRevision {
            id,
            revision: 1,
            description: format!("service {}@{}", service.name, service.version),
            profile: ctx.profile.name.clone(),
            zone: zone.clone(),
            base: base.clone(),
            root_volume_gb: match base {
                BaseSource::Image(_) => service.base.disk_gb,
                BaseSource::Snapshot(_) => None,
            },
            // The application engine installs; the lifecycle only
            // provisions. No recipe runs behind its back.
            installer: None,
            candidates: cands
                .iter()
                .map(|c| HardwareCandidate {
                    commercial_type: c.commercial_type.clone(),
                    note: (!c.note.is_empty()).then(|| c.note.clone()),
                    requires_inference_check: false,
                })
                .collect(),
            endpoints,
            health: HealthSpec::default(),
            chat,
            ssh: service.ssh.as_ref().map(ServiceSsh::to_ssh_spec),
            secret_refs: BTreeMap::new(),
            retained_volumes: Vec::new(),
            cost: CostPolicy {
                max_runtime_secs: service.policy.max_runtime_secs,
                idle_timeout_secs: service.policy.idle_timeout_secs,
                hourly_ceiling,
                daily_budget: None,
                monthly_budget: None,
                allowed_hardware: Vec::new(),
                configured_hourly_rates: cands
                    .iter()
                    .filter_map(|c| {
                        configured
                            .get(&c.commercial_type)
                            .map(|r| (c.commercial_type.clone(), r.clone()))
                    })
                    .collect(),
            },
            retention: RetentionPolicy::default(),
            exit_policy: ExitPolicy::default(),
        };
        revision
            .validate()
            .map_err(|e| AppError::usage(e.to_string()))?;
        Ok(revision)
    }

    /// Deploy through the existing lifecycle, zone by zone. Hardware
    /// fallback inside a zone is the lifecycle's. Capacity exhaustion in
    /// one zone moves on to the next.
    async fn run_launch(
        &self,
        ctx: &Ctx,
        launch: &mut Launch,
        base: &BaseSource,
        name: Option<&EnvironmentId>,
        cancel: &CancellationToken,
    ) -> AppResult<DeployResult> {
        let mut last: Option<AppError> = None;
        let zones = launch.zones.clone();
        for (zone, cands) in &zones {
            let draft = self.compile(ctx, zone, base, cands, name)?;
            let env = self.lifecycle.register_revision(draft).await?;
            self.progress(format!(
                "deploying {} revision {} in {zone}",
                env.id, env.revision
            ));
            let outcome = self
                .lifecycle
                .deploy(
                    &ctx.profile,
                    &env,
                    DeployOptions {
                        plan_only: false,
                        purpose: DeploymentPurpose::Deploy,
                    },
                    cancel,
                )
                .await;
            match outcome {
                Ok(DeployOutcome::Ready { deployment }) => return Ok(*deployment),
                Ok(DeployOutcome::Plan { .. }) => {
                    return Err(AppError::failure("the deployment produced only a plan"));
                }
                Err(e)
                    if e.kind == ErrorKind::CapacityExhausted
                        || e.class == Some(FailureClass::Incompatible) =>
                {
                    self.progress(format!("zone {zone} could not be used: {}", e.message));
                    for cand in cands {
                        launch
                            .skipped
                            .push(skip(cand, "capacity", e.message.clone()));
                    }
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| AppError::failure("no zone could be used")))
    }

    async fn deployment(&self, id: &DeploymentId) -> AppResult<DeploymentRecord> {
        self.ports
            .catalog
            .get_deployment(id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::failure(format!("deployment {id} is missing from state")))
    }

    async fn target_of(&self, deployment: &DeploymentRecord) -> AppResult<GuestTarget> {
        let env = self
            .ports
            .catalog
            .get_environment_revision(&deployment.environment, deployment.revision)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                AppError::failure("environment revision of the deployment is missing")
            })?;
        Lifecycle::guest_target(&env, deployment)
    }

    /// Wait for the guest, bring the application up and validate it.
    /// `install`: a clean image, so the full install runs. Otherwise the
    /// disk already holds the application: finalize, start, validate.
    async fn initialize(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
        deployment: &DeploymentRecord,
        install: bool,
        cancel: &CancellationToken,
    ) -> AppResult<(Option<InstallReport>, Option<HealthReport>)> {
        instance.endpoints.clear();
        if ctx.service.ssh.is_none() {
            // No guest connection and no application: the runtime itself
            // is the service.
            return Ok((None, None));
        }
        let target = self.target_of(deployment).await?;
        self.lifecycle.wait_for_guest(&target, cancel).await?;
        let Some(app) = &ctx.app else {
            return Ok((None, None));
        };
        let (report, discovered) = if install {
            let report = self.apps.install(app, &target, cancel).await?;
            let discovered = report.discovered_endpoints.clone();
            (Some(report), discovered)
        } else {
            self.apps.restore_finalize(app, &target).await?;
            self.apps.start(app, &target).await?;
            (None, self.apps.discover_endpoints(app, &target).await?)
        };
        let health = self.apps.health(app, &target).await?;
        if !health.is_healthy() {
            return Err(unhealthy(&health));
        }
        if let Some(ip) = deployment
            .public_ipv4
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        {
            instance.endpoints = self.apps.endpoints(app, ip, &discovered);
        }
        Ok((report, Some(health)))
    }

    /// Record the runtime a launch produced on the instance.
    fn adopt(
        &self,
        instance: &mut ServiceInstance,
        deployment: &DeploymentRecord,
        launch: &Launch,
    ) {
        instance.link_deployment(deployment.id);
        instance.zone = deployment.zone.clone();
        instance.hardware = deployment.selected_hardware.clone();
        instance.hourly_rate = deployment.hourly_rate.clone();
        instance.gpu_count = launch
            .zones
            .iter()
            .flat_map(|(_, cands)| cands.iter())
            .find(|c| {
                Some(&c.commercial_type) == deployment.selected_hardware.as_ref()
                    && c.zone == deployment.zone
            })
            .and_then(|c| c.gpu_count)
            .unwrap_or(0);
        instance.start_compute(deployment.ready_at.unwrap_or(self.ports.clock.now()));
    }

    /// Destroy the instance's runtime through central cleanup. `Ok(None)`:
    /// there was nothing to destroy. A report that is not clean is returned
    /// as is; the deployment then stays linked.
    async fn destroy_runtime(
        &self,
        profile: &Profile,
        instance: &mut ServiceInstance,
    ) -> AppResult<Option<CleanupReport>> {
        let Some(id) = instance.deployment else {
            return Ok(None);
        };
        let record = self
            .ports
            .catalog
            .get_deployment(&id)
            .await
            .map_err(store_error)?;
        let closed = record
            .as_ref()
            .is_none_or(|d| d.state == DeploymentState::Closed);
        let now = self.ports.clock.now();
        if closed {
            // Already cleaned, for example by reconciliation.
            instance.stop_compute(now);
            instance.unlink_deployment();
            return Ok(None);
        }
        let report = self.lifecycle.destroy(profile, &id).await?;
        if report.is_clean() {
            instance.stop_compute(self.ports.clock.now());
            instance.unlink_deployment();
        }
        Ok(Some(report))
    }

    /// The single exit for a failure after provisioning: destroy the
    /// runtime, mark the instance failed, and say how to recover.
    async fn abandon(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
        error: AppError,
    ) -> AppError {
        self.progress(format!(
            "service instance {} failed: {}; destroying its runtime",
            instance.id, error.message
        ));
        let destroyed = self.destroy_runtime(&ctx.profile, instance).await;
        let failure = bounded(&error.message);
        let result = match destroyed {
            Ok(Some(report)) if !report.is_clean() => {
                let mut e = cleanup_error(&report);
                e.message = format!("{}; the failure was: {failure}", e.message);
                e
            }
            Ok(_) => {
                let recovery = error.recovery.clone().unwrap_or_else(|| {
                    format!(
                        "nothing is left running; fix the cause, then: scaleway-client service deploy {}",
                        ctx.service.name
                    )
                });
                error.with_recovery(recovery)
            }
            Err(e) => {
                let mut e = e;
                e.message = format!(
                    "the runtime could not be destroyed ({}); the failure was: {failure}",
                    e.message
                );
                e.with_recovery(format!("scaleway-client service destroy {}", instance.id))
            }
        };
        if instance.state != ServiceState::Failed
            && instance.set_state(ServiceState::Failed).is_err()
        {
            // `suspended` cannot fail; it stays what it is.
            self.progress(format!(
                "service instance {} stays {}",
                instance.id, instance.state
            ));
        }
        instance.failure = Some(failure);
        instance.lease_expires_at = None;
        if let Err(e) = self.save(instance).await {
            self.progress(format!(
                "service instance {} could not be saved: {e}",
                instance.id
            ));
        }
        result
    }

    // --- deploy -----------------------------------------------------------------------

    /// Deploy a service, or return a compatible `ready` instance.
    pub async fn deploy(
        &self,
        service: &str,
        options: DeployServiceOptions,
        cancel: &CancellationToken,
    ) -> AppResult<ServiceDeployResult> {
        let reference = CatalogRef::parse(service).map_err(|e| AppError::usage(e.to_string()))?;
        let ctx = self.context(&reference, options.agent.as_deref()).await?;
        let lease = self.lock(&ctx.profile, &ctx.service.name).await?;
        let result = self.deploy_locked(&ctx, &options, false, cancel).await;
        self.unlock(lease).await;
        let (decision, detail) = match &result {
            Ok(r) => (
                "done",
                serde_json::json!({
                    "instance": r.instance.id.to_string(),
                    "reused": r.reused,
                    "hardware": r.instance.hardware,
                    "zone": r.instance.zone,
                }),
            ),
            Err(e) => (
                "failed",
                serde_json::json!({ "error": bounded(&e.message) }),
            ),
        };
        self.audit(
            &ctx.actor,
            "service.deploy",
            &ctx.service.key(),
            decision,
            detail,
        )
        .await;
        result
    }

    async fn deploy_locked(
        &self,
        ctx: &Ctx,
        options: &DeployServiceOptions,
        build: bool,
        cancel: &CancellationToken,
    ) -> AppResult<ServiceDeployResult> {
        let service = &ctx.service;
        let now = self.ports.clock.now();
        let lease_secs = options.lease_secs.or(service.policy.lease_secs);
        if lease_secs.is_some_and(|s| s == 0 || s > MAX_LEASE_SECS) {
            return Err(AppError::usage(format!(
                "lease_secs must be between 1 and {MAX_LEASE_SECS}"
            )));
        }
        let mut warnings = Vec::new();
        let live: Vec<ServiceInstance> = self
            .instances()
            .await?
            .into_iter()
            .filter(|i| {
                i.service_name == service.name
                    && !matches!(i.state, ServiceState::Destroyed | ServiceState::Failed)
            })
            .collect();
        let compatible = |i: &&ServiceInstance| {
            i.service_version == service.version
                && i.profile == ctx.profile.name
                && i.project == ctx.profile.project
        };

        if !build {
            // 1. Reuse a compatible Ready instance.
            if options.reuse.unwrap_or(service.policy.reuse) {
                if let Some(found) = live
                    .iter()
                    .filter(compatible)
                    .find(|i| i.state == ServiceState::Ready)
                {
                    let mut instance = found.clone();
                    instance.last_used_at = Some(now);
                    if let Some(secs) = lease_secs {
                        let wanted = now.plus_secs(secs);
                        instance.lease_expires_at =
                            Some(instance.lease_expires_at.map_or(wanted, |t| t.max(wanted)));
                    }
                    self.save(&instance).await?;
                    self.progress(format!("reusing ready instance {}", instance.id));
                    return Ok(ServiceDeployResult {
                        instance,
                        reused: true,
                        skipped: Vec::new(),
                        install: None,
                        health: None,
                        warnings,
                    });
                }
                // A suspended instance is reported, never resumed silently:
                // resuming costs money and is its own decision.
                for suspended in live
                    .iter()
                    .filter(compatible)
                    .filter(|i| i.state == ServiceState::Suspended)
                {
                    warnings.push(format!(
                        "instance {} of this service is suspended; resume it with: scaleway-client service resume {}",
                        suspended.id, suspended.id
                    ));
                }
            }
            // 2. max_instances.
            let max = usize::try_from(service.policy.max_instances).unwrap_or(usize::MAX);
            if live.len() >= max {
                let listed: Vec<String> = live
                    .iter()
                    .map(|i| format!("{} ({})", i.id, i.state))
                    .collect();
                let mut error = AppError::policy(format!(
                    "service {} allows {} instance(s) and has {}: {}",
                    service.name,
                    service.policy.max_instances,
                    live.len(),
                    listed.join(", ")
                ));
                if let Some(suspended) = live.iter().find(|i| i.state == ServiceState::Suspended) {
                    error = error
                        .with_recovery(format!("scaleway-client service resume {}", suspended.id));
                }
                return Err(error);
            }
        }

        // 3. Budget gate, before anything exists.
        let base = self.base(ctx).await?;
        let image = matches!(base.source, BaseSource::Image(_));
        let (cands, notes) = self.candidates(ctx, &base).await;
        warnings.extend(notes);
        let operation = if build {
            "artifact.build"
        } else {
            "service.deploy"
        };
        let hours = hours_of(lease_secs.or(service.policy.max_runtime_secs));
        let mut launch = self.plan_launch(ctx, cands, operation, hours).await?;

        let mut instance = ServiceInstance::new(
            &service.name,
            service.version.clone(),
            ctx.agent.clone(),
            ctx.profile.name.clone(),
            ctx.profile.project.clone(),
            ctx.profile.zone.clone(),
            service.policy.suspend_mode,
            now,
        );
        if let Err(e) = self.save(&instance).await {
            self.release(ctx, &mut launch.reservation).await;
            return Err(e);
        }

        // 4. Provision through the lifecycle.
        let deployed = match self
            .run_launch(ctx, &mut launch, &base.source, None, cancel)
            .await
        {
            Ok(d) => d,
            Err(e) => {
                self.release(ctx, &mut launch.reservation).await;
                // The lifecycle compensated its own attempts. Only a
                // cleanup-incomplete result leaves something behind, and
                // it says so itself.
                return Err(self.abandon(ctx, &mut instance, e).await);
            }
        };
        warnings.extend(deployed.warnings.iter().cloned());
        let deployment = deployed.deployment;
        self.adopt(&mut instance, &deployment, &launch);
        let carried = async {
            transition(&mut instance, ServiceState::Initializing)?;
            self.save(&instance).await
        }
        .await;
        // The instance now carries its deployment and rate, so the budget
        // sees the spend itself. The reservation has done its work.
        self.release(ctx, &mut launch.reservation).await;
        if let Err(e) = carried {
            return Err(self.abandon(ctx, &mut instance, e).await);
        }

        // 5-7. Guest, application, health, endpoints.
        let (install, health) = match self
            .initialize(ctx, &mut instance, &deployment, image, cancel)
            .await
        {
            Ok(done) => done,
            Err(e) => return Err(self.abandon(ctx, &mut instance, e).await),
        };

        // 8. Ready.
        let now = self.ports.clock.now();
        let ready = async {
            transition(&mut instance, ServiceState::Ready)?;
            instance.ready_at = Some(now);
            instance.last_used_at = Some(now);
            instance.lease_expires_at = lease_secs.map(|s| now.plus_secs(s));
            instance.failure = None;
            self.save(&instance).await
        }
        .await;
        if let Err(e) = ready {
            return Err(self.abandon(ctx, &mut instance, e).await);
        }
        Ok(ServiceDeployResult {
            instance,
            reused: false,
            skipped: launch.skipped,
            install,
            health,
            warnings,
        })
    }

    // --- read -------------------------------------------------------------------------

    pub async fn list(&self, filter: &InstanceFilter) -> AppResult<Vec<ServiceInstance>> {
        let mut out: Vec<ServiceInstance> = self
            .instances()
            .await?
            .into_iter()
            .filter(|i| filter.include_destroyed || i.state != ServiceState::Destroyed)
            .filter(|i| filter.service.as_ref().is_none_or(|s| &i.service_name == s))
            .filter(|i| {
                filter
                    .agent
                    .as_ref()
                    .is_none_or(|a| i.agent.as_ref() == Some(a))
            })
            .filter(|i| filter.state.is_none_or(|s| i.state == s))
            .collect();
        out.sort_by_key(|i| (i.created_at, i.id));
        Ok(out)
    }

    /// Record a use. All instance writes happen under the service lock.
    /// When a lifecycle operation holds it, the use is not recorded: that
    /// operation owns the document right now.
    async fn touch(&self, instance: &ServiceInstance) {
        let Ok(profile) = self.profile_of(Some(&instance.profile)) else {
            return;
        };
        let Ok(key) = Self::lock_key(&profile, &instance.service_name) else {
            return;
        };
        let Ok(lease) = self
            .ports
            .locks
            .acquire(&key, self.config.lease_ttl_secs)
            .await
        else {
            return;
        };
        if let Ok(mut fresh) = self.load(&instance.id.to_string()).await {
            fresh.last_used_at = Some(self.ports.clock.now());
            if let Err(e) = self.save(&fresh).await {
                self.progress(format!("last use of {} was not recorded: {e}", fresh.id));
            }
        }
        self.unlock(lease).await;
    }

    pub async fn status(&self, instance: &str, touch: bool) -> AppResult<ServiceStatus> {
        let mut found = self.load(instance).await?;
        if touch && found.state == ServiceState::Ready {
            self.touch(&found).await;
            found = self.load(instance).await?;
        }
        let now = self.ports.clock.now();
        let deployment = match &found.deployment {
            Some(id) => self
                .ports
                .catalog
                .get_deployment(id)
                .await
                .map_err(store_error)?,
            None => None,
        };
        let mut resources = Vec::new();
        if let Some(d) = &deployment {
            for attempt in self
                .ports
                .catalog
                .list_attempts(&d.id)
                .await
                .map_err(store_error)?
            {
                resources.extend(
                    self.ports
                        .catalog
                        .list_resources(&attempt.id)
                        .await
                        .map_err(store_error)?
                        .into_iter()
                        .filter(|r| r.status == ResourceStatus::Present),
                );
            }
        }
        let mut residual = Vec::new();
        for r in &resources {
            match r.resource.kind {
                ResourceKind::Volume => residual.push(format!(
                    "{} bills as block storage for as long as it exists, also while the instance is suspended",
                    r.resource
                )),
                ResourceKind::PublicIp => residual.push(format!(
                    "{} bills for as long as it exists, also while the instance is suspended",
                    r.resource
                )),
                ResourceKind::Server | ResourceKind::Snapshot => {}
            }
        }
        for snapshot in found
            .retained_artifact
            .iter()
            .chain(found.superseded_artifacts.iter())
        {
            residual.push(format!(
                "snapshot {snapshot} is retained by this instance and bills as snapshot storage"
            ));
        }
        let compute_secs = found.compute_secs_between(found.created_at, now);
        let estimated_compute_cost = found.hourly_rate.as_ref().and_then(|rate| {
            let hours = Decimal::from(compute_secs) / Decimal::from(3600u32);
            rate.checked_mul(hours.round_dp(6)).ok()
        });
        Ok(ServiceStatus {
            lease_expired: found.lease_expired(now),
            lease_remaining_secs: found.lease_expires_at.map(|t| t.since(now)),
            compute_secs,
            estimated_compute_cost,
            cost_note: ESTIMATE_NOTE.to_owned(),
            residual,
            deployment,
            resources,
            instance: found,
        })
    }

    /// Set the lease to `secs` from now. `None`: the service's default.
    pub async fn renew(&self, instance: &str, secs: Option<u64>) -> AppResult<ServiceInstance> {
        let found = self.load(instance).await?;
        let ctx = self.context_of(&found, None).await?;
        let secs = secs.or(ctx.service.policy.lease_secs).ok_or_else(|| {
            AppError::usage(format!(
                "service {} has no default lease_secs; give the number of seconds",
                ctx.service.name
            ))
        })?;
        if secs == 0 || secs > MAX_LEASE_SECS {
            return Err(AppError::usage(format!(
                "the lease must be between 1 and {MAX_LEASE_SECS} seconds"
            )));
        }
        let lease = self.lock(&ctx.profile, &ctx.service.name).await?;
        let result = async {
            let mut fresh = self.load(instance).await?;
            if matches!(
                fresh.state,
                ServiceState::Destroying | ServiceState::Destroyed | ServiceState::Failed
            ) {
                return Err(AppError::usage(format!(
                    "service instance {} is {}; its lease cannot be renewed",
                    fresh.id, fresh.state
                )));
            }
            fresh.lease_expires_at = Some(self.ports.clock.now().plus_secs(secs));
            self.save(&fresh).await?;
            Ok(fresh)
        }
        .await;
        self.unlock(lease).await;
        result
    }

    /// `ready` instances whose lease has run out. The supervisor suspends
    /// them; it never destroys them.
    pub async fn expired_leases(&self, now: Timestamp) -> AppResult<Vec<ServiceInstance>> {
        Ok(self
            .instances()
            .await?
            .into_iter()
            .filter(|i| i.state == ServiceState::Ready && i.lease_expired(now))
            .collect())
    }

    /// Idle state per design section 2. Idle needs no recorded client
    /// activity for `idle_timeout_secs` and, when the application has an
    /// idle probe, the probe's agreement. Everything else that cannot be
    /// decided is `unknown`, never `idle`.
    pub async fn idle_state(&self, instance: &str, now: Timestamp) -> AppResult<IdleState> {
        let found = self.load(instance).await?;
        if found.state != ServiceState::Ready {
            return Ok(IdleState::Unknown {
                why: format!("the instance is {}, not ready", found.state),
            });
        }
        let ctx = self.context_of(&found, None).await?;
        let Some(timeout) = ctx.service.policy.idle_timeout_secs else {
            return Ok(IdleState::Unknown {
                why: "the service sets no idle_timeout_secs".to_owned(),
            });
        };
        if found.idle_secs(now) < timeout {
            return Ok(IdleState::Active);
        }
        let since = found
            .last_used_at
            .or(found.ready_at)
            .unwrap_or(found.created_at);
        let Some(app) = ctx.app.as_ref().filter(|a| a.idle.is_some()) else {
            return Ok(IdleState::Idle { since });
        };
        let probed = async {
            let (_, _, target) = self.ready_target(&found).await?;
            self.apps.is_idle(app, &target).await
        }
        .await;
        Ok(match probed {
            Ok(Some(true)) | Ok(None) => IdleState::Idle { since },
            Ok(Some(false)) => IdleState::Active,
            Err(e) => IdleState::Unknown {
                why: format!("the idle probe could not run: {}", bounded(&e.message)),
            },
        })
    }

    // --- guest operations -------------------------------------------------------------

    /// Instance → deployment → guest target. Only a `ready` instance with a
    /// `Ready` deployment this client owns has one.
    async fn ready_target(
        &self,
        instance: &ServiceInstance,
    ) -> AppResult<(ServiceInstance, DeploymentRecord, GuestTarget)> {
        if instance.state != ServiceState::Ready {
            let mut error = AppError::usage(format!(
                "service instance {} is {}, not ready",
                instance.id, instance.state
            ));
            if instance.state == ServiceState::Suspended {
                error =
                    error.with_recovery(format!("scaleway-client service resume {}", instance.id));
            }
            return Err(error);
        }
        let id = instance
            .deployment
            .ok_or_else(|| AppError::failure("a ready instance has no deployment"))?;
        let deployment = self.deployment(&id).await?;
        if deployment.state != DeploymentState::Ready {
            return Err(AppError::usage(format!(
                "deployment {} of instance {} is {}, not ready",
                deployment.id, instance.id, deployment.state
            )));
        }
        let target = self.target_of(&deployment).await?;
        Ok((instance.clone(), deployment, target))
    }

    async fn guest_of(
        &self,
        instance: &str,
    ) -> AppResult<(ServiceInstance, DeploymentRecord, GuestTarget)> {
        let found = self.load(instance).await?;
        self.ready_target(&found).await
    }

    /// Run a command or a script on the instance's guest.
    pub async fn execute(&self, instance: &str, request: &RunRequest) -> AppResult<RunResult> {
        let (found, _, target) = self.guest_of(instance).await?;
        let result = self.guest.run(&target, request).await;
        self.touch(&found).await;
        result
    }

    pub async fn job_start(&self, instance: &str, request: &JobRequest) -> AppResult<GuestJob> {
        let (found, deployment, target) = self.guest_of(instance).await?;
        let result = self.guest.start_job(&target, &deployment.id, request).await;
        self.touch(&found).await;
        result
    }

    /// A job belongs to an instance when it ran on one of its deployments.
    async fn job_of(&self, instance: &ServiceInstance, job: &str) -> AppResult<JobId> {
        let id = JobId::parse(job)?;
        let record = self
            .guest
            .get_job(&id)
            .await?
            .ok_or_else(|| AppError::usage(format!("job {id} is not known")))?;
        if !instance.owns_deployment(&record.deployment) {
            return Err(AppError::usage(format!(
                "job {id} does not belong to service instance {}",
                instance.id
            )));
        }
        Ok(id)
    }

    pub async fn job_status(&self, instance: &str, job: &str) -> AppResult<JobStatus> {
        let (found, _, target) = self.guest_of(instance).await?;
        let id = self.job_of(&found, job).await?;
        let result = self.guest.job_status(&target, &id).await;
        self.touch(&found).await;
        result
    }

    pub async fn job_logs(
        &self,
        instance: &str,
        job: &str,
        offset_bytes: Option<u64>,
        max_bytes: u64,
    ) -> AppResult<JobLogChunk> {
        let (found, _, target) = self.guest_of(instance).await?;
        let id = self.job_of(&found, job).await?;
        let result = self
            .guest
            .job_logs(&target, &id, offset_bytes, max_bytes)
            .await;
        self.touch(&found).await;
        result
    }

    pub async fn job_cancel(&self, instance: &str, job: &str) -> AppResult<JobStatus> {
        let (found, _, target) = self.guest_of(instance).await?;
        let id = self.job_of(&found, job).await?;
        let result = self.guest.cancel_job(&target, &id).await;
        self.touch(&found).await;
        result
    }

    /// Jobs of every deployment this instance has had. Local records; the
    /// guest is not contacted, so any instance state is accepted.
    pub async fn job_list(&self, instance: &str) -> AppResult<Vec<GuestJob>> {
        let found = self.load(instance).await?;
        Ok(self
            .guest
            .list_jobs(None)
            .await?
            .into_iter()
            .filter(|j| found.owns_deployment(&j.deployment))
            .collect())
    }

    pub async fn job_remove(&self, instance: &str, job: &str) -> AppResult<()> {
        let (found, _, target) = self.guest_of(instance).await?;
        let id = self.job_of(&found, job).await?;
        let result = self.guest.remove_job(&target, &id).await;
        self.touch(&found).await;
        result
    }

    pub async fn upload(
        &self,
        instance: &str,
        content: GuestContent,
        remote_path: &str,
        mode: u32,
        sudo: bool,
        max_bytes: u64,
    ) -> AppResult<u64> {
        let (found, _, target) = self.guest_of(instance).await?;
        let result = self
            .guest
            .upload(&target, content, remote_path, mode, sudo, max_bytes)
            .await;
        self.touch(&found).await;
        result
    }

    pub async fn download(
        &self,
        instance: &str,
        remote_path: &str,
        local_path: &Path,
        max_bytes: u64,
        sudo: bool,
    ) -> AppResult<u64> {
        let (found, _, target) = self.guest_of(instance).await?;
        let result = self
            .guest
            .download(&target, remote_path, local_path, max_bytes, sudo)
            .await;
        self.touch(&found).await;
        result
    }

    pub async fn open_tunnel(
        &self,
        instance: &str,
        spec: &TunnelSpec,
    ) -> AppResult<Box<dyn Tunnel>> {
        let (found, _, target) = self.guest_of(instance).await?;
        let result = self.guest.open_tunnel(&target, spec).await;
        self.touch(&found).await;
        result
    }

    // --- suspend ----------------------------------------------------------------------

    fn residual_of(resources: &[ResourceRef]) -> Vec<String> {
        resources
            .iter()
            .map(|r| match r.kind {
                ResourceKind::Volume => {
                    format!("{r} still bills as block storage while the instance is suspended")
                }
                _ => format!("{r} still bills while the instance is suspended"),
            })
            .collect()
    }

    /// Suspend a `ready` instance in the mode it was created with.
    pub async fn suspend(
        &self,
        instance: &str,
        reason: &str,
        agent: Option<&str>,
    ) -> AppResult<ServiceSuspendResult> {
        let found = self.load(instance).await?;
        let ctx = self.context_of(&found, agent).await?;
        let lease = self.lock(&ctx.profile, &ctx.service.name).await?;
        let result = async {
            let mut fresh = self.load(instance).await?;
            self.suspend_locked(&ctx, &mut fresh).await
        }
        .await;
        self.unlock(lease).await;
        let (decision, detail) = match &result {
            Ok(r) => (
                "done",
                serde_json::json!({
                    "reason": bounded(reason),
                    "mode": r.mode.as_str(),
                    "artifact": r.artifact,
                }),
            ),
            Err(e) => (
                "failed",
                serde_json::json!({ "reason": bounded(reason), "error": bounded(&e.message) }),
            ),
        };
        self.audit(&ctx.actor, "service.suspend", instance, decision, detail)
            .await;
        result
    }

    async fn suspend_locked(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
    ) -> AppResult<ServiceSuspendResult> {
        // `suspending` is accepted so that an interrupted suspend can be
        // run again.
        if !matches!(
            instance.state,
            ServiceState::Ready | ServiceState::Suspending
        ) {
            return Err(AppError::usage(format!(
                "service instance {} is {}; only a ready instance can be suspended",
                instance.id, instance.state
            )));
        }
        let deployment_id = instance
            .deployment
            .ok_or_else(|| AppError::failure("the instance has no deployment"))?;
        let mode = instance.suspend_mode;
        if mode == SuspendMode::Release
            && let Some(app) = &ctx.app
        {
            // Refused before anything changes.
            self.apps.capture_supported(app)?;
        }
        if instance.state == ServiceState::Ready {
            transition(instance, ServiceState::Suspending)?;
            self.save(instance).await?;
        }
        let mut warnings = Vec::new();
        match mode {
            SuspendMode::Stop => {
                // A clean application stop first, when the guest answers.
                // It is a courtesy: the server is stopped either way.
                if let Some(app) = ctx.app.as_ref().filter(|a| a.stop.is_some()) {
                    let stopped = async {
                        let deployment = self.deployment(&deployment_id).await?;
                        let target = self.target_of(&deployment).await?;
                        self.apps.stop(app, &target).await
                    }
                    .await;
                    if let Err(e) = stopped {
                        warnings.push(format!(
                            "the application's stop command did not succeed: {}",
                            bounded(&e.message)
                        ));
                    }
                }
                match self
                    .lifecycle
                    .suspend_runtime(&ctx.profile, &deployment_id)
                    .await
                {
                    Ok(change) => {
                        instance.stop_compute(self.ports.clock.now());
                        transition(instance, ServiceState::Suspended)?;
                        self.save(instance).await?;
                        Ok(ServiceSuspendResult {
                            instance: instance.clone(),
                            mode,
                            artifact: None,
                            residual: Self::residual_of(&change.residual),
                            warnings,
                        })
                    }
                    Err(e) => {
                        // The server still runs, or its state is unknown:
                        // the instance stays what it was.
                        transition(instance, ServiceState::Ready)?;
                        self.save(instance).await?;
                        Err(e.with_recovery(format!(
                            "scaleway-client service suspend {}",
                            instance.id
                        )))
                    }
                }
            }
            SuspendMode::Release => {
                self.release_runtime(ctx, instance, &deployment_id, warnings)
                    .await
            }
        }
    }

    /// Capture, record the snapshot on the instance, then destroy the
    /// runtime. The snapshot is on record before anything is deleted.
    async fn release_runtime(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
        deployment_id: &DeploymentId,
        mut warnings: Vec<String>,
    ) -> AppResult<ServiceSuspendResult> {
        let captured = self
            .capture_runtime(ctx, instance, deployment_id, true)
            .await;
        let artifact = match captured {
            Ok(a) => a,
            Err(e) => return Err(self.capture_failed(ctx, instance, deployment_id, e).await),
        };
        let snapshot = SnapshotId::new(artifact.provider_id.clone())
            .map_err(|e| AppError::failure(e.to_string()))?;
        if let Some(previous) = instance.retained_artifact.replace(snapshot.clone())
            && previous != snapshot
        {
            warnings.push(format!(
                "the earlier retained snapshot {previous} is kept and still bills; it is deleted only by: scaleway-client service destroy {} --delete-retained",
                instance.id
            ));
            instance.superseded_artifacts.push(previous);
        }
        // The server is stopped now (capture needs a quiet disk).
        instance.stop_compute(self.ports.clock.now());
        self.save(instance).await?;

        let destroyed = self.destroy_runtime(&ctx.profile, instance).await;
        let residual = vec![format!(
            "snapshot {snapshot} bills as snapshot storage; the server, its volume and its public IP are gone"
        )];
        match destroyed {
            Ok(Some(report)) if !report.is_clean() => {
                // The snapshot is safe and on record. What is left of the
                // runtime is reported; the next resume or destroy, or a
                // reconciliation, finishes the cleanup.
                transition(instance, ServiceState::Suspended)?;
                instance.failure = Some(bounded(
                    "the runtime was not fully destroyed after the snapshot; cleanup is incomplete",
                ));
                self.save(instance).await?;
                let mut e = cleanup_error(&report);
                e.message = format!(
                    "{}; snapshot {snapshot} is retained and safe; the instance is suspended",
                    e.message
                );
                Err(e)
            }
            Ok(_) => {
                transition(instance, ServiceState::Suspended)?;
                instance.failure = None;
                self.save(instance).await?;
                Ok(ServiceSuspendResult {
                    instance: instance.clone(),
                    mode: SuspendMode::Release,
                    artifact: Some(artifact.provider_id),
                    residual,
                    warnings,
                })
            }
            Err(e) => {
                transition(instance, ServiceState::Suspended)?;
                instance.failure = Some(bounded(&format!(
                    "the runtime was not destroyed after the snapshot: {}",
                    e.message
                )));
                self.save(instance).await?;
                let mut e = e;
                e.message = format!(
                    "{}; snapshot {snapshot} is retained and safe; the instance is suspended with its runtime stopped",
                    e.message
                );
                Err(e.with_recovery(format!("scaleway-client service resume {}", instance.id)))
            }
        }
    }

    /// Prepare the guest and capture the deployment's volume through the
    /// existing capture path. The server is stopped afterwards.
    async fn capture_runtime(
        &self,
        ctx: &Ctx,
        instance: &ServiceInstance,
        deployment_id: &DeploymentId,
        unprotected: bool,
    ) -> AppResult<Artifact> {
        if let Some(app) = &ctx.app {
            let deployment = self.deployment(deployment_id).await?;
            let target = self.target_of(&deployment).await?;
            self.apps.prepare_capture(app, &target).await?;
        }
        self.progress(format!("capturing instance {}", instance.id));
        self.lifecycle
            .capture(
                &ctx.profile,
                deployment_id,
                &CaptureOptions {
                    application: ctx.app.as_ref().map(|a| a.name.clone()),
                    application_version: ctx.app.as_ref().map(|a| a.version.to_string()),
                    unprotected,
                    snapshot_name: None,
                },
            )
            .await
    }

    /// A capture failed. The capture path may have stopped the server
    /// before it failed, so the instance state follows what inventory says.
    async fn capture_failed(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
        deployment_id: &DeploymentId,
        error: AppError,
    ) -> AppError {
        let state = self
            .lifecycle
            .runtime_state(&ctx.profile, deployment_id)
            .await;
        let mut error = error;
        let next = match state {
            Ok(Some(ServerState::Running)) => ServiceState::Ready,
            Ok(Some(s)) if s.is_stopped() => {
                instance.stop_compute(self.ports.clock.now());
                error.message = format!(
                    "{}; the server is stopped, so the instance is suspended in place (its volume and IP still bill)",
                    error.message
                );
                error =
                    error.with_recovery(format!("scaleway-client service resume {}", instance.id));
                ServiceState::Suspended
            }
            _ => {
                error.message = format!(
                    "{}; the state of the server could not be verified",
                    error.message
                );
                ServiceState::Failed
            }
        };
        if instance.set_state(next).is_ok() {
            if next == ServiceState::Failed {
                instance.failure = Some(bounded(&error.message));
            }
            if let Err(e) = self.save(instance).await {
                self.progress(format!("instance {} could not be saved: {e}", instance.id));
            }
        }
        error
    }

    // --- resume -----------------------------------------------------------------------

    /// Resume a suspended instance. Resuming costs money, so the budget
    /// gate runs first; a refusal leaves the instance suspended.
    pub async fn resume(
        &self,
        instance: &str,
        agent: Option<&str>,
        cancel: &CancellationToken,
    ) -> AppResult<ServiceResumeResult> {
        let found = self.load(instance).await?;
        let ctx = self.context_of(&found, agent).await?;
        let lease = self.lock(&ctx.profile, &ctx.service.name).await?;
        let result = async {
            let mut fresh = self.load(instance).await?;
            self.resume_locked(&ctx, &mut fresh, cancel).await
        }
        .await;
        self.unlock(lease).await;
        let (decision, detail) = match &result {
            Ok(r) => (
                "done",
                serde_json::json!({ "hardware": r.instance.hardware, "zone": r.instance.zone }),
            ),
            Err(e) => (
                "failed",
                serde_json::json!({ "error": bounded(&e.message) }),
            ),
        };
        self.audit(&ctx.actor, "service.resume", instance, decision, detail)
            .await;
        result
    }

    async fn resume_locked(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
        cancel: &CancellationToken,
    ) -> AppResult<ServiceResumeResult> {
        if instance.state != ServiceState::Suspended {
            return Err(AppError::usage(format!(
                "service instance {} is {}; only a suspended instance can be resumed",
                instance.id, instance.state
            )));
        }
        // A runtime that still exists and is `Ready` is restarted in
        // place. Anything else left of an old runtime is cleaned first.
        let in_place = match &instance.deployment {
            Some(id) => {
                let record = self.deployment(id).await?;
                if record.state == DeploymentState::Ready {
                    true
                } else {
                    match self.destroy_runtime(&ctx.profile, instance).await? {
                        Some(report) if !report.is_clean() => {
                            return Err(cleanup_error(&report));
                        }
                        _ => self.save(instance).await?,
                    }
                    false
                }
            }
            None => false,
        };
        if in_place {
            self.resume_in_place(ctx, instance, cancel).await
        } else {
            self.resume_from_snapshot(ctx, instance, cancel).await
        }
    }

    /// `stop` mode: start the server, wait for the guest, start the
    /// application, validate.
    async fn resume_in_place(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
        cancel: &CancellationToken,
    ) -> AppResult<ServiceResumeResult> {
        let deployment_id = instance
            .deployment
            .ok_or_else(|| AppError::failure("the instance has no deployment"))?;
        let hardware = instance
            .hardware
            .clone()
            .ok_or_else(|| AppError::failure("the instance has no recorded hardware"))?;
        let hours = hours_of(ctx.service.policy.lease_secs);
        let request = Self::spend_request(
            ctx,
            "service.resume",
            &hardware,
            instance.hourly_rate.clone(),
            instance.gpu_count,
            hours,
        )?;
        let budget = self.budget(&ctx.profile);
        let (_, reservation) = budget.authorize_and_reserve(&request, &ctx.actor).await?;
        let mut reservation = Some(reservation);

        let started = async {
            transition(instance, ServiceState::Resuming)?;
            self.save(instance).await?;
            self.lifecycle
                .resume_runtime(&ctx.profile, &deployment_id)
                .await
        }
        .await;
        if let Err(e) = started {
            self.release(ctx, &mut reservation).await;
            // Nothing runs that did not run before.
            if instance.state == ServiceState::Resuming {
                transition(instance, ServiceState::Suspended)?;
                self.save(instance).await?;
            }
            return Err(e);
        }
        instance.start_compute(self.ports.clock.now());
        let saved = self.save(instance).await;
        // The compute interval is open again: the budget sees the spend.
        self.release(ctx, &mut reservation).await;

        let up = async {
            saved?;
            let deployment = self.deployment(&deployment_id).await?;
            self.initialize(ctx, instance, &deployment, false, cancel)
                .await
        }
        .await;
        match up {
            Ok((_, health)) => {
                self.finish_resume(ctx, instance).await?;
                Ok(ServiceResumeResult {
                    instance: instance.clone(),
                    health,
                    skipped: Vec::new(),
                    warnings: Vec::new(),
                })
            }
            Err(e) => {
                // The server runs but the service is not usable. Stop it
                // again rather than let it bill unused.
                match self
                    .lifecycle
                    .suspend_runtime(&ctx.profile, &deployment_id)
                    .await
                {
                    Ok(_) => {
                        instance.stop_compute(self.ports.clock.now());
                        transition(instance, ServiceState::Suspended)?;
                        instance.failure = Some(bounded(&e.message));
                        self.save(instance).await?;
                        let mut e = e;
                        e.message = format!(
                            "{}; the server was stopped again and the instance is suspended",
                            e.message
                        );
                        Err(e)
                    }
                    Err(stop) => {
                        transition(instance, ServiceState::Failed)?;
                        instance.failure = Some(bounded(&e.message));
                        self.save(instance).await?;
                        let mut e = e;
                        e.message = format!(
                            "{}; the server could not be stopped again ({}) and may still bill",
                            e.message, stop.message
                        );
                        Err(e.with_recovery(format!(
                            "scaleway-client service destroy {}",
                            instance.id
                        )))
                    }
                }
            }
        }
    }

    async fn finish_resume(&self, ctx: &Ctx, instance: &mut ServiceInstance) -> AppResult<()> {
        let now = self.ports.clock.now();
        transition(instance, ServiceState::Ready)?;
        instance.ready_at = Some(now);
        instance.last_used_at = Some(now);
        instance.lease_expires_at = ctx.service.policy.lease_secs.map(|s| now.plus_secs(s));
        instance.failure = None;
        self.save(instance).await
    }

    fn resume_environment(ctx: &Ctx, instance: &ServiceInstance) -> AppResult<EnvironmentId> {
        let short: String = instance
            .id
            .simple()
            .chars()
            .take(RESUME_ENV_ID_CHARS)
            .collect();
        EnvironmentId::new(format!("{}-i-{short}", ctx.service.environment_name()))
            .map_err(|e| AppError::failure(e.to_string()))
    }

    /// `release` mode: a new runtime from the retained snapshot, through
    /// the same path as any snapshot-based deploy.
    async fn resume_from_snapshot(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
        cancel: &CancellationToken,
    ) -> AppResult<ServiceResumeResult> {
        let snapshot = instance.retained_artifact.clone().ok_or_else(|| {
            AppError::usage(format!(
                "service instance {} has no runtime and no retained snapshot; it cannot be resumed",
                instance.id
            ))
            .with_recovery(format!("scaleway-client service destroy {}", instance.id))
        })?;
        // The snapshot is zonal: only candidates in its zone are tried.
        let base = Base {
            source: BaseSource::Snapshot(snapshot),
            default_zone: ctx.profile.zone.clone(),
            only_zone: Some(instance.zone.clone()),
        };
        let (cands, mut warnings) = self.candidates(ctx, &base).await;
        let hours = hours_of(ctx.service.policy.lease_secs);
        let mut launch = self
            .plan_launch(ctx, cands, "service.resume", hours)
            .await?;
        let name = Self::resume_environment(ctx, instance)?;

        let marked = async {
            transition(instance, ServiceState::Resuming)?;
            self.save(instance).await
        }
        .await;
        if let Err(e) = marked {
            self.release(ctx, &mut launch.reservation).await;
            return Err(e);
        }
        let deployed = self
            .run_launch(ctx, &mut launch, &base.source, Some(&name), cancel)
            .await;
        let deployed = match deployed {
            Ok(d) => d,
            Err(e) => {
                self.release(ctx, &mut launch.reservation).await;
                // The lifecycle compensated. The snapshot is untouched.
                transition(instance, ServiceState::Suspended)?;
                self.save(instance).await?;
                return Err(e);
            }
        };
        warnings.extend(deployed.warnings.iter().cloned());
        let deployment = deployed.deployment;
        self.adopt(instance, &deployment, &launch);
        let saved = self.save(instance).await;
        self.release(ctx, &mut launch.reservation).await;

        let up = async {
            saved?;
            self.initialize(ctx, instance, &deployment, false, cancel)
                .await
        }
        .await;
        match up {
            Ok((_, health)) => {
                self.finish_resume(ctx, instance).await?;
                Ok(ServiceResumeResult {
                    instance: instance.clone(),
                    health,
                    skipped: launch.skipped,
                    warnings,
                })
            }
            Err(e) => {
                // Destroy the new runtime. The snapshot stays, so the
                // resume can be tried again.
                match self.destroy_runtime(&ctx.profile, instance).await {
                    Ok(Some(report)) if !report.is_clean() => {
                        transition(instance, ServiceState::Failed)?;
                        instance.failure = Some(bounded(&e.message));
                        self.save(instance).await?;
                        let mut clean = cleanup_error(&report);
                        clean.message = format!(
                            "{}; the failure was: {}",
                            clean.message,
                            bounded(&e.message)
                        );
                        Err(clean)
                    }
                    Ok(_) => {
                        transition(instance, ServiceState::Suspended)?;
                        instance.failure = Some(bounded(&e.message));
                        self.save(instance).await?;
                        let mut e = e;
                        e.message = format!(
                            "{}; the new runtime was destroyed and the instance is suspended on its snapshot",
                            e.message
                        );
                        Err(e)
                    }
                    Err(destroy) => {
                        transition(instance, ServiceState::Failed)?;
                        instance.failure = Some(bounded(&e.message));
                        self.save(instance).await?;
                        let mut e = e;
                        e.message = format!(
                            "{}; the new runtime could not be destroyed ({}) and may still bill",
                            e.message, destroy.message
                        );
                        Err(e.with_recovery(format!(
                            "scaleway-client service destroy {}",
                            instance.id
                        )))
                    }
                }
            }
        }
    }

    // --- destroy ----------------------------------------------------------------------

    /// Destroy the instance's runtime. Retained snapshots are deleted only
    /// with `delete_retained`; otherwise they are kept and reported as
    /// still billing. Persistent data is never deleted silently.
    pub async fn destroy(
        &self,
        instance: &str,
        options: DestroyOptions,
        agent: Option<&str>,
    ) -> AppResult<ServiceDestroyResult> {
        let found = self.load(instance).await?;
        // The service definition may be needed only for its name and
        // profile; an instance can be destroyed without the application.
        let profile = self.profile_of(Some(&found.profile))?;
        let actor = actor_of(agent.or(found.agent.as_deref()));
        let lease = self.lock(&profile, &found.service_name).await?;
        let result = async {
            let mut fresh = self.load(instance).await?;
            self.destroy_locked(&profile, &mut fresh, options).await
        }
        .await;
        self.unlock(lease).await;
        let (decision, detail) = match &result {
            Ok(r) => (
                "done",
                serde_json::json!({
                    "delete_retained": options.delete_retained,
                    "deleted_artifacts": r.deleted_artifacts,
                    "kept_artifacts": r.kept_artifacts.iter().map(|k| &k.artifact).collect::<Vec<_>>(),
                }),
            ),
            Err(e) => (
                "failed",
                serde_json::json!({ "error": bounded(&e.message) }),
            ),
        };
        self.audit(&actor, "service.destroy", instance, decision, detail)
            .await;
        result
    }

    async fn destroy_locked(
        &self,
        profile: &Profile,
        instance: &mut ServiceInstance,
        options: DestroyOptions,
    ) -> AppResult<ServiceDestroyResult> {
        let mut cleanup = None;
        if instance.state != ServiceState::Destroyed {
            if instance.state != ServiceState::Destroying {
                transition(instance, ServiceState::Destroying)?;
                self.save(instance).await?;
            }
            match self.destroy_runtime(profile, instance).await {
                Ok(Some(report)) if !report.is_clean() => {
                    transition(instance, ServiceState::Failed)?;
                    instance.failure = Some(bounded(
                        "cleanup of the runtime is incomplete; resources may still bill",
                    ));
                    self.save(instance).await?;
                    return Err(cleanup_error(&report));
                }
                Ok(report) => cleanup = report,
                Err(e) => {
                    transition(instance, ServiceState::Failed)?;
                    instance.failure = Some(bounded(&e.message));
                    self.save(instance).await?;
                    return Err(e.with_recovery(format!(
                        "scaleway-client service destroy {}",
                        instance.id
                    )));
                }
            }
            transition(instance, ServiceState::Destroyed)?;
            instance.lease_expires_at = None;
            instance.endpoints.clear();
            self.save(instance).await?;
        }

        // Retained snapshots, newest first: a newer one names the older
        // one as its parent, and a parent with a live child is refused.
        let mut held: Vec<SnapshotId> = instance.superseded_artifacts.clone();
        held.extend(instance.retained_artifact.iter().cloned());
        held.reverse();
        let mut deleted = Vec::new();
        let mut kept = Vec::new();
        if options.delete_retained && !held.is_empty() {
            // The per-instance resume environment refers to the snapshot.
            // With the runtime gone it has no open deployment left.
            self.drop_resume_environment(instance).await;
            for snapshot in &held {
                match self
                    .lifecycle
                    .delete_artifact(profile, snapshot.as_str(), true)
                    .await
                {
                    Ok(_) => {
                        deleted.push(snapshot.as_str().to_owned());
                        if instance.retained_artifact.as_ref() == Some(snapshot) {
                            instance.retained_artifact = None;
                        }
                        instance.superseded_artifacts.retain(|s| s != snapshot);
                        self.save(instance).await?;
                    }
                    Err(e) => kept.push(KeptArtifact {
                        artifact: snapshot.as_str().to_owned(),
                        note: format!(
                            "not deleted: {}; it still bills as snapshot storage",
                            bounded(&e.message)
                        ),
                    }),
                }
            }
        } else {
            for snapshot in &held {
                kept.push(KeptArtifact {
                    artifact: snapshot.as_str().to_owned(),
                    note: format!(
                        "kept: it still bills as snapshot storage. Delete it with: scaleway-client service destroy {} --delete-retained",
                        instance.id
                    ),
                });
            }
        }
        Ok(ServiceDestroyResult {
            instance: instance.clone(),
            cleanup,
            deleted_artifacts: deleted,
            kept_artifacts: kept,
        })
    }

    /// Remove the definition of the instance's resume environment, when it
    /// has no open deployment. Local write only.
    async fn drop_resume_environment(&self, instance: &ServiceInstance) {
        let short: String = instance
            .id
            .simple()
            .chars()
            .take(RESUME_ENV_ID_CHARS)
            .collect();
        let Ok(id) = EnvironmentId::new(format!("svc-{}-i-{short}", instance.service_name)) else {
            return;
        };
        let open = match self.ports.catalog.list_deployments().await {
            Ok(all) => all
                .iter()
                .any(|d| d.environment == id && d.state != DeploymentState::Closed),
            Err(_) => true,
        };
        if !open && let Err(e) = self.ports.catalog.delete_environment(&id).await {
            self.progress(format!("environment {id} was not removed: {e}"));
        }
    }

    // --- artifacts --------------------------------------------------------------------

    /// Add what the service knows to the artifact's provenance: the
    /// service, and the health evidence of the validated application.
    async fn enrich(
        &self,
        ctx: &Ctx,
        mut artifact: Artifact,
        health: Option<&HealthReport>,
    ) -> AppResult<Artifact> {
        let mut evidence = vec![format!("service={}", ctx.service.key())];
        if let Some(app) = &ctx.app {
            evidence.push(format!("application={}", app.key()));
        }
        if let Some(health) = health {
            evidence.extend(
                health
                    .checks
                    .iter()
                    .map(|c| format!("{}={}", c.name, if c.ok { "ok" } else { "failed" })),
            );
        }
        artifact.health_evidence = Some(evidence.join(", "));
        self.ports
            .catalog
            .put_artifact(&artifact)
            .await
            .map_err(store_error)?;
        Ok(artifact)
    }

    /// The gate for a capture: it creates billable snapshot storage.
    ///
    /// `deployment` is the runtime whose volume is captured, when it exists
    /// already: its size prices the snapshot when a storage rate is
    /// configured. Without a rate the request is allowed with a warning
    /// that storage is not estimated.
    async fn authorize_capture(
        &self,
        ctx: &Ctx,
        subject: &str,
        deployment: Option<&DeploymentId>,
    ) -> AppResult<()> {
        let bad = |e: BudgetError| AppError::usage(e.to_string());
        let mut request = SpendRequest::new("artifact.capture", subject)
            .with_scope(BudgetScope::service(&ctx.service.name).map_err(bad)?);
        if let Some(agent) = &ctx.agent {
            request = request.with_scope(BudgetScope::agent(agent).map_err(bad)?);
        }
        let budget = self.budget(&ctx.profile);
        let size = match deployment {
            Some(id) => budget.deployment_volume_bytes(id).await,
            None => None,
        };
        let request = budget.price_storage(request, StorageKind::Snapshot, size);
        budget.authorize(&request, &ctx.actor).await.map(|_| ())
    }

    /// Capture a validated `ready` instance and publish the snapshot as an
    /// artifact. The capture needs a quiet disk, so the server is stopped
    /// for it and started again afterwards.
    pub async fn artifact_capture(
        &self,
        instance: &str,
        options: ArtifactCaptureOptions,
        cancel: &CancellationToken,
    ) -> AppResult<ArtifactCaptureResult> {
        let found = self.load(instance).await?;
        let ctx = self.context_of(&found, options.agent.as_deref()).await?;
        let lease = self.lock(&ctx.profile, &ctx.service.name).await?;
        let result = async {
            let mut fresh = self.load(instance).await?;
            self.authorize_capture(&ctx, instance, fresh.deployment.as_ref())
                .await?;
            self.capture_locked(&ctx, &mut fresh, options.unprotected, true, cancel)
                .await
        }
        .await;
        self.unlock(lease).await;
        let (decision, detail) = match &result {
            Ok(r) => (
                "done",
                serde_json::json!({ "artifact": r.artifact.provider_id }),
            ),
            Err(e) => (
                "failed",
                serde_json::json!({ "error": bounded(&e.message) }),
            ),
        };
        self.audit(&ctx.actor, "artifact.capture", instance, decision, detail)
            .await;
        result
    }

    /// `restart`: bring the instance back to `ready` after the capture.
    /// Without it the instance is left suspended in place, for a caller
    /// that destroys it next.
    async fn capture_locked(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
        unprotected: bool,
        restart: bool,
        cancel: &CancellationToken,
    ) -> AppResult<ArtifactCaptureResult> {
        if instance.state != ServiceState::Ready {
            return Err(AppError::usage(format!(
                "service instance {} is {}; only a ready instance can be captured",
                instance.id, instance.state
            )));
        }
        let deployment_id = instance
            .deployment
            .ok_or_else(|| AppError::failure("the instance has no deployment"))?;
        // Validated: the application must be healthy right now.
        let mut health = None;
        if let Some(app) = &ctx.app {
            self.apps.capture_supported(app)?;
            let deployment = self.deployment(&deployment_id).await?;
            let target = self.target_of(&deployment).await?;
            let report = self.apps.health(app, &target).await?;
            if !report.is_healthy() {
                return Err(unhealthy(&report));
            }
            health = Some(report);
        }
        transition(instance, ServiceState::Suspending)?;
        self.save(instance).await?;
        let captured = self
            .capture_runtime(ctx, instance, &deployment_id, unprotected)
            .await;
        let artifact = match captured {
            Ok(a) => a,
            Err(e) => return Err(self.capture_failed(ctx, instance, &deployment_id, e).await),
        };
        let artifact = self.enrich(ctx, artifact, health.as_ref()).await?;
        // The server is stopped now.
        instance.stop_compute(self.ports.clock.now());
        transition(instance, ServiceState::Suspended)?;
        self.save(instance).await?;
        let mut warnings = Vec::new();
        if restart {
            match self.resume_in_place(ctx, instance, cancel).await {
                Ok(resumed) => health = resumed.health.or(health),
                Err(e) => warnings.push(format!(
                    "the artifact is registered, but the instance did not come back and is {}: {}. Resume it with: scaleway-client service resume {}",
                    instance.state,
                    bounded(&e.message),
                    instance.id
                )),
            }
        }
        Ok(ArtifactCaptureResult {
            artifact,
            instance: instance.clone(),
            health,
            warnings,
        })
    }

    /// Build an artifact: deploy the service from its clean image, install
    /// and validate the application, capture, register with provenance,
    /// then destroy the build runtime or keep it as a `ready` instance.
    pub async fn artifact_build(
        &self,
        service: &str,
        options: ArtifactBuildOptions,
        cancel: &CancellationToken,
    ) -> AppResult<ArtifactBuildResult> {
        let reference = CatalogRef::parse(service).map_err(|e| AppError::usage(e.to_string()))?;
        let ctx = self.context(&reference, options.agent.as_deref()).await?;
        if !matches!(ctx.service.base.source(), Some(ServiceBaseSource::Image(_))) {
            return Err(AppError::usage(format!(
                "service {} does not boot from an image label; an artifact is built from a clean image",
                ctx.service.name
            )));
        }
        let Some(app) = &ctx.app else {
            return Err(AppError::usage(format!(
                "service {} has no application; there is nothing to build",
                ctx.service.name
            )));
        };
        // Refused before any mutation.
        self.apps.capture_supported(app)?;
        let lease = self.lock(&ctx.profile, &ctx.service.name).await?;
        let result = self.build_locked(&ctx, &options, cancel).await;
        self.unlock(lease).await;
        let (decision, detail) = match &result {
            Ok(r) => (
                "done",
                serde_json::json!({
                    "artifact": r.artifact.provider_id,
                    "runtime": r.runtime,
                    "hardware": r.artifact.validated_hardware,
                }),
            ),
            Err(e) => (
                "failed",
                serde_json::json!({ "error": bounded(&e.message) }),
            ),
        };
        self.audit(
            &ctx.actor,
            "artifact.build",
            &ctx.service.key(),
            decision,
            detail,
        )
        .await;
        result
    }

    async fn build_locked(
        &self,
        ctx: &Ctx,
        options: &ArtifactBuildOptions,
        cancel: &CancellationToken,
    ) -> AppResult<ArtifactBuildResult> {
        self.authorize_capture(ctx, &ctx.service.key(), None)
            .await?;
        let deploy_options = DeployServiceOptions {
            agent: ctx.agent.clone(),
            lease_secs: None,
            reuse: Some(false),
        };
        let deployed = self
            .deploy_locked(ctx, &deploy_options, true, cancel)
            .await?;
        let mut instance = deployed.instance;
        let mut warnings = deployed.warnings;
        let captured = self
            .capture_locked(
                ctx,
                &mut instance,
                options.unprotected,
                options.keep_runtime,
                cancel,
            )
            .await;
        let captured = match captured {
            Ok(c) => c,
            Err(e) => {
                // No artifact: the build runtime is not left billing.
                let mut e = e;
                match self
                    .destroy_locked(&ctx.profile, &mut instance, DestroyOptions::default())
                    .await
                {
                    Ok(_) => {
                        e.message = format!("{}; the build runtime was destroyed", e.message);
                        return Err(e);
                    }
                    Err(destroy) => {
                        let mut destroy = destroy;
                        destroy.message = format!(
                            "{}; the build failed: {}",
                            destroy.message,
                            bounded(&e.message)
                        );
                        return Err(destroy);
                    }
                }
            }
        };
        warnings.extend(captured.warnings);
        let runtime = if options.keep_runtime {
            "kept"
        } else {
            let destroyed = self
                .destroy_locked(&ctx.profile, &mut instance, DestroyOptions::default())
                .await;
            if let Err(e) = destroyed {
                let mut e = e;
                e.message = format!(
                    "{}; artifact {} is registered",
                    e.message, captured.artifact.provider_id
                );
                return Err(e);
            }
            "destroyed"
        };
        Ok(ArtifactBuildResult {
            artifact: captured.artifact,
            instance,
            runtime: runtime.to_owned(),
            install: deployed.install,
            health: deployed.health,
            skipped: deployed.skipped,
            warnings,
        })
    }
}

// --- supervisor support -------------------------------------------------------------

/// What is known about the runtime of an instance that a process left in
/// a transitional state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeEvidence {
    /// No deployment is linked and no open deployment of the service
    /// exists without an owner, or the linked deployment is `Closed`
    /// (every owned resource verified absent).
    ProvablyAbsent,
    /// A deployment record is still open: something may exist and bill.
    MayExist,
}

/// A service instance left in `provisioning`, `initializing`, `suspending`,
/// `resuming` or `destroying` while no process holds its service lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptedInstance {
    pub instance: ServiceInstanceId,
    pub service: String,
    /// The state it was found in.
    pub state: ServiceState,
    pub runtime: RuntimeEvidence,
    /// True when this pass marked the instance `failed`. Only done when
    /// the runtime provably does not exist; nothing is ever deleted here.
    pub marked_failed: bool,
    pub note: String,
    /// Command that continues the recovery.
    pub recovery: String,
}

impl Services {
    /// Instances a crashed process left in a transitional state.
    ///
    /// An instance whose service lock is held is in progress and is not
    /// listed. With `apply`, an instance whose runtime provably does not
    /// exist is marked `failed`; everything else is only reported, with
    /// the command that recovers it. Nothing is deleted.
    pub async fn interrupted(&self, apply: bool) -> AppResult<Vec<InterruptedInstance>> {
        let mut out = Vec::new();
        let instances = self.instances().await?;
        let deployments = self
            .ports
            .catalog
            .list_deployments()
            .await
            .map_err(store_error)?;
        for found in &instances {
            if !matches!(
                found.state,
                ServiceState::Provisioning
                    | ServiceState::Initializing
                    | ServiceState::Suspending
                    | ServiceState::Resuming
                    | ServiceState::Destroying
            ) {
                continue;
            }
            let Ok(profile) = self.profile_of(Some(&found.profile)) else {
                continue;
            };
            // A held lock means a live process works on this service.
            let key = Self::lock_key(&profile, &found.service_name)?;
            let lease = match self.ports.locks.acquire(&key, 60).await {
                Ok(lease) => lease,
                Err(LockError::Busy { .. }) => continue,
                Err(e) => return Err(lock_error(e)),
            };
            let result = self
                .settle_interrupted(found, &instances, &deployments, apply)
                .await;
            if apply {
                self.release_orphaned_reservations(&profile, &found.service_name)
                    .await;
            }
            self.unlock(lease).await;
            if let Some(entry) = result? {
                out.push(entry);
            }
        }
        Ok(out)
    }

    /// Release the budget reservations a crashed process left for this
    /// service. Called under the service lock: a live deploy or resume of
    /// the service would hold that lock, so an open reservation for it has
    /// no owner. Without this the reservation would count against the
    /// concurrency limits until it expires.
    async fn release_orphaned_reservations(&self, profile: &Profile, service: &str) {
        let budget = self.budget(profile);
        let now = self.ports.clock.now();
        let Ok(open) = budget.reservations(now).await else {
            return;
        };
        for reservation in open {
            let request = &reservation.request;
            if request.subject != service || !request.operation.starts_with("service.") {
                continue;
            }
            match budget.release(&reservation.id).await {
                Ok(_) => self.progress(format!(
                    "released the orphaned budget reservation {} of service {service}",
                    reservation.id
                )),
                Err(e) => self.progress(format!(
                    "orphaned budget reservation {} was not released: {e}",
                    reservation.id
                )),
            }
        }
    }

    async fn settle_interrupted(
        &self,
        seen: &ServiceInstance,
        instances: &[ServiceInstance],
        deployments: &[DeploymentRecord],
        apply: bool,
    ) -> AppResult<Option<InterruptedInstance>> {
        // Read again under the lock: the holder may just have finished.
        let mut instance = self.load(&seen.id.to_string()).await?;
        if instance.state != seen.state {
            return Ok(None);
        }
        let state = instance.state;
        let id = instance.id;
        let runtime = match &instance.deployment {
            Some(linked) => {
                let closed = deployments
                    .iter()
                    .find(|d| &d.id == linked)
                    .is_none_or(|d| d.state == DeploymentState::Closed);
                // A missing record proves nothing (LIFE-07).
                let known = deployments.iter().any(|d| &d.id == linked);
                if closed && known {
                    RuntimeEvidence::ProvablyAbsent
                } else {
                    RuntimeEvidence::MayExist
                }
            }
            None => {
                // A deployment of this service that no instance owns may be
                // the one the crashed process was creating.
                let prefix = format!("svc-{}", instance.service_name);
                let unowned_open = deployments.iter().any(|d| {
                    let env = d.environment.as_str();
                    (env == prefix || env.starts_with(&format!("{prefix}-")))
                        && d.state != DeploymentState::Closed
                        && !instances.iter().any(|i| i.owns_deployment(&d.id))
                });
                // A retained snapshot means a resume from it was under way:
                // the instance is not failed, it is still suspended data.
                if unowned_open || state == ServiceState::Resuming {
                    RuntimeEvidence::MayExist
                } else {
                    RuntimeEvidence::ProvablyAbsent
                }
            }
        };
        let destroy = format!("scaleway-client service destroy {id}");
        let (note, recovery) = match (state, runtime) {
            (ServiceState::Suspending, RuntimeEvidence::MayExist) => (
                "a suspend was interrupted; the server may still run and bill".to_owned(),
                format!("scaleway-client service suspend {id}"),
            ),
            (ServiceState::Resuming, _) => (
                "a resume was interrupted; a server may run and bill, and the instance cannot be used as it is"
                    .to_owned(),
                format!("scaleway-client cleanup, then {destroy}"),
            ),
            (ServiceState::Destroying, _) => (
                "a destroy was interrupted".to_owned(),
                destroy.clone(),
            ),
            (_, RuntimeEvidence::MayExist) => (
                format!("a process stopped while the instance was {state}; its runtime may exist and bill"),
                format!("scaleway-client cleanup, then {destroy}"),
            ),
            (_, RuntimeEvidence::ProvablyAbsent) => (
                format!("a process stopped while the instance was {state}; no runtime exists for it"),
                destroy.clone(),
            ),
        };
        let mut marked_failed = false;
        if apply
            && runtime == RuntimeEvidence::ProvablyAbsent
            && state != ServiceState::Resuming
            && instance.set_state(ServiceState::Failed).is_ok()
        {
            instance.stop_compute(self.ports.clock.now());
            instance.failure = Some(bounded(&format!(
                "interrupted while {state}; marked failed by the supervisor because no runtime exists"
            )));
            self.save(&instance).await?;
            marked_failed = true;
            self.audit(
                "supervisor",
                "supervisor.recover",
                &id.to_string(),
                "done",
                serde_json::json!({ "from": state.as_str(), "to": "failed" }),
            )
            .await;
        }
        Ok(Some(InterruptedInstance {
            instance: id,
            service: instance.service_name.clone(),
            state,
            runtime,
            marked_failed,
            note,
            recovery,
        }))
    }

    /// Release the runtime of an instance and keep its data: snapshot
    /// first, then destroy the server, its volume and its IP. Used by the
    /// supervisor for `release_runtime`. A `ready` instance is suspended in
    /// `release` mode; an instance already suspended in place is captured
    /// as it is (its server is stopped). Retained snapshots are never
    /// deleted here.
    pub async fn release_instance(
        &self,
        instance: &str,
        reason: &str,
        agent: Option<&str>,
    ) -> AppResult<ServiceSuspendResult> {
        let found = self.load(instance).await?;
        let ctx = self.context_of(&found, agent).await?;
        let lease = self.lock(&ctx.profile, &ctx.service.name).await?;
        let result = async {
            let mut fresh = self.load(instance).await?;
            match (fresh.state, fresh.deployment) {
                (ServiceState::Ready | ServiceState::Suspending, _) => {
                    fresh.suspend_mode = SuspendMode::Release;
                    self.suspend_locked(&ctx, &mut fresh).await
                }
                (ServiceState::Suspended, Some(deployment)) => {
                    self.release_suspended(&ctx, &mut fresh, &deployment).await
                }
                (ServiceState::Suspended, None) => Err(AppError::usage(format!(
                    "service instance {} has no runtime left to release",
                    fresh.id
                ))),
                (state, _) => Err(AppError::usage(format!(
                    "service instance {} is {state}; only a ready or suspended instance can be released",
                    fresh.id
                ))),
            }
        }
        .await;
        self.unlock(lease).await;
        let (decision, detail) = match &result {
            Ok(r) => (
                "done",
                serde_json::json!({ "reason": bounded(reason), "artifact": r.artifact }),
            ),
            Err(e) => (
                "failed",
                serde_json::json!({ "reason": bounded(reason), "error": bounded(&e.message) }),
            ),
        };
        self.audit(&ctx.actor, "service.release", instance, decision, detail)
            .await;
        result
    }

    /// Capture the stopped runtime of a suspended instance, record the
    /// snapshot, then destroy the runtime. The instance stays `suspended`.
    async fn release_suspended(
        &self,
        ctx: &Ctx,
        instance: &mut ServiceInstance,
        deployment_id: &DeploymentId,
    ) -> AppResult<ServiceSuspendResult> {
        let record = self.deployment(deployment_id).await?;
        if record.state != DeploymentState::Ready {
            return Err(AppError::usage(format!(
                "the runtime of service instance {} is {}, not ready; nothing is released",
                instance.id, record.state
            )));
        }
        // The guest is down, so there is no guest-side preparation: the
        // snapshot is only ever used to resume this same instance.
        let artifact = self
            .lifecycle
            .capture(
                &ctx.profile,
                deployment_id,
                &CaptureOptions {
                    application: ctx.app.as_ref().map(|a| a.name.clone()),
                    application_version: ctx.app.as_ref().map(|a| a.version.to_string()),
                    unprotected: true,
                    snapshot_name: None,
                },
            )
            .await?;
        let snapshot = SnapshotId::new(artifact.provider_id.clone())
            .map_err(|e| AppError::failure(e.to_string()))?;
        let mut warnings = Vec::new();
        if let Some(previous) = instance.retained_artifact.replace(snapshot.clone())
            && previous != snapshot
        {
            warnings.push(format!(
                "the earlier retained snapshot {previous} is kept and still bills; it is deleted only by: scaleway-client service destroy {} --delete-retained",
                instance.id
            ));
            instance.superseded_artifacts.push(previous);
        }
        instance.suspend_mode = SuspendMode::Release;
        self.save(instance).await?;
        let destroyed = self.destroy_runtime(&ctx.profile, instance).await;
        match destroyed {
            Ok(Some(report)) if !report.is_clean() => {
                instance.failure = Some(bounded(
                    "the runtime was not fully destroyed after the snapshot; cleanup is incomplete",
                ));
                self.save(instance).await?;
                let mut e = cleanup_error(&report);
                e.message = format!(
                    "{}; snapshot {snapshot} is retained and safe; the instance is suspended",
                    e.message
                );
                Err(e)
            }
            Ok(_) => {
                instance.failure = None;
                self.save(instance).await?;
                Ok(ServiceSuspendResult {
                    instance: instance.clone(),
                    mode: SuspendMode::Release,
                    artifact: Some(artifact.provider_id),
                    residual: vec![format!(
                        "snapshot {snapshot} bills as snapshot storage; the server, its volume and its public IP are gone"
                    )],
                    warnings,
                })
            }
            Err(e) => {
                instance.failure = Some(bounded(&format!(
                    "the runtime was not destroyed after the snapshot: {}",
                    e.message
                )));
                self.save(instance).await?;
                Err(e.with_recovery(format!("scaleway-client service resume {}", instance.id)))
            }
        }
    }

    /// `max_runtime_secs` of the instance's service, when it sets one.
    pub async fn max_runtime_of(&self, instance: &ServiceInstance) -> AppResult<Option<u64>> {
        Ok(self
            .context_of(instance, None)
            .await?
            .service
            .policy
            .max_runtime_secs)
    }
}
