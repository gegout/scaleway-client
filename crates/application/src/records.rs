//! Durable records (CAT-03, CAT-04, OPS-01). These are what the catalog and
//! the journal store. They never contain secrets.

use scwc_domain::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentPurpose {
    Deploy,
    Build,
    /// A volume restored from an artifact, tracked like a deployment.
    Restore,
}

impl DeploymentPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deploy => "deploy",
            Self::Build => "build",
            Self::Restore => "restore",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        match v {
            "deploy" => Some(Self::Deploy),
            "build" => Some(Self::Build),
            "restore" => Some(Self::Restore),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentRecord {
    pub id: DeploymentId,
    pub environment: EnvironmentId,
    pub revision: u32,
    pub purpose: DeploymentPurpose,
    pub profile: ProfileName,
    pub organization: Option<OrganizationId>,
    pub project: ProjectId,
    pub zone: Zone,
    /// Mirrors the state of the current attempt.
    pub state: DeploymentState,
    pub selected_hardware: Option<CommercialType>,
    pub ready_attempt: Option<AttemptId>,
    pub public_ipv4: Option<String>,
    pub endpoint_base_url: Option<String>,
    pub failure_class: Option<FailureClass>,
    pub failure_message: Option<String>,
    /// Hourly rate used for cost attribution, when known.
    pub hourly_rate: Option<Money>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub ready_at: Option<Timestamp>,
    pub closed_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStatus {
    /// No cleanup has run for this attempt.
    NotRun,
    /// Every owned resource was verified absent.
    Verified,
    /// Something could not be verified absent or deleted.
    Incomplete,
}

impl CleanupStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::Verified => "verified",
            Self::Incomplete => "incomplete",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        match v {
            "not_run" => Some(Self::NotRun),
            "verified" => Some(Self::Verified),
            "incomplete" => Some(Self::Incomplete),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub id: AttemptId,
    pub deployment: DeploymentId,
    /// 1-based position in the fallback order.
    pub seq: u32,
    pub commercial_type: CommercialType,
    pub state: DeploymentState,
    pub failure_class: Option<FailureClass>,
    pub failure_message: Option<String>,
    pub cleanup_status: CleanupStatus,
    pub started_at: Timestamp,
    pub ended_at: Option<Timestamp>,
}

impl AttemptRecord {
    pub fn marker(&self) -> OwnershipMarker {
        OwnershipMarker::new(self.deployment, self.id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceStatus {
    /// Believed to exist.
    Present,
    /// Authoritatively verified absent.
    VerifiedAbsent,
    /// Retained resource, verified detached and still present.
    RetainedDetached,
}

impl ResourceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::VerifiedAbsent => "verified_absent",
            Self::RetainedDetached => "retained_detached",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        match v {
            "present" => Some(Self::Present),
            "verified_absent" => Some(Self::VerifiedAbsent),
            "retained_detached" => Some(Self::RetainedDetached),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRecord {
    pub attempt: AttemptId,
    pub resource: ResourceRef,
    pub class: ResourceClass,
    pub status: ResourceStatus,
    pub updated_at: Timestamp,
}

// --- journal ---------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationKind {
    CreateServer,
    StartServer,
    StopServer,
    DeleteServer,
    AttachVolume,
    DetachVolume,
    DeleteVolume,
    LabelVolume,
    AllocateIp,
    AttachIp,
    DeleteIp,
    CreateSnapshot,
    CreateVolume,
    DeleteSnapshot,
}

impl MutationKind {
    pub const ALL: [MutationKind; 14] = [
        Self::CreateServer,
        Self::StartServer,
        Self::StopServer,
        Self::DeleteServer,
        Self::AttachVolume,
        Self::DetachVolume,
        Self::DeleteVolume,
        Self::LabelVolume,
        Self::AllocateIp,
        Self::AttachIp,
        Self::DeleteIp,
        Self::CreateSnapshot,
        Self::CreateVolume,
        Self::DeleteSnapshot,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CreateServer => "create_server",
            Self::StartServer => "start_server",
            Self::StopServer => "stop_server",
            Self::DeleteServer => "delete_server",
            Self::AttachVolume => "attach_volume",
            Self::DetachVolume => "detach_volume",
            Self::DeleteVolume => "delete_volume",
            Self::LabelVolume => "label_volume",
            Self::AllocateIp => "allocate_ip",
            Self::AttachIp => "attach_ip",
            Self::DeleteIp => "delete_ip",
            Self::CreateSnapshot => "create_snapshot",
            Self::CreateVolume => "create_volume",
            Self::DeleteSnapshot => "delete_snapshot",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == v)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JournalEntryId(pub i64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalIntent {
    pub deployment: DeploymentId,
    pub attempt: AttemptId,
    pub kind: MutationKind,
    /// Exact intended scope: profile, project, zone and target, as JSON.
    pub scope: String,
    /// Marker name written on (or expected on) the resource.
    pub marker: String,
    /// Upstream idempotency key, when upstream supports one. The Scaleway
    /// MCP tools discovered so far expose none.
    pub idempotency_key: Option<String>,
    /// Target resource, when known before the call.
    pub target: Option<ResourceRef>,
    pub at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalStatus {
    /// Intent written; no outcome recorded. After a crash this means the
    /// response was lost (LIFE-06).
    Intended,
    Succeeded,
    Failed,
    /// The call returned, but its effect is unknown.
    Unknown,
}

impl JournalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Intended => "intended",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        match v {
            "intended" => Some(Self::Intended),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalOutcome {
    pub status: JournalStatus,
    pub resource: Option<ResourceRef>,
    /// Sanitized detail.
    pub detail: String,
    pub at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: JournalEntryId,
    pub intent: JournalIntent,
    pub status: JournalStatus,
    pub resource: Option<ResourceRef>,
    pub detail: Option<String>,
    pub completed_at: Option<Timestamp>,
}

// --- operations (OPS-01) -----------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Deploy,
    Destroy,
    Build,
    Capture,
    Restore,
    Install,
    Cleanup,
    Optimize,
    ArtifactDelete,
    // Added by design v2. Older stored values stay readable.
    CatalogWrite,
    ServiceDeploy,
    ServiceRenew,
    ServiceGuest,
    ServiceSuspend,
    ServiceResume,
    ServiceDestroy,
    ArtifactBuild,
    ArtifactCapture,
    BudgetWrite,
    ResourceManage,
}

impl OperationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deploy => "deploy",
            Self::Destroy => "destroy",
            Self::Build => "build",
            Self::Capture => "capture",
            Self::Restore => "restore",
            Self::Install => "install",
            Self::Cleanup => "cleanup",
            Self::Optimize => "optimize",
            Self::ArtifactDelete => "artifact_delete",
            Self::CatalogWrite => "catalog_write",
            Self::ServiceDeploy => "service_deploy",
            Self::ServiceRenew => "service_renew",
            Self::ServiceGuest => "service_guest",
            Self::ServiceSuspend => "service_suspend",
            Self::ServiceResume => "service_resume",
            Self::ServiceDestroy => "service_destroy",
            Self::ArtifactBuild => "artifact_build",
            Self::ArtifactCapture => "artifact_capture",
            Self::BudgetWrite => "budget_write",
            Self::ResourceManage => "resource_manage",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        [
            Self::Deploy,
            Self::Destroy,
            Self::Build,
            Self::Capture,
            Self::Restore,
            Self::Install,
            Self::Cleanup,
            Self::Optimize,
            Self::ArtifactDelete,
            Self::CatalogWrite,
            Self::ServiceDeploy,
            Self::ServiceRenew,
            Self::ServiceGuest,
            Self::ServiceSuspend,
            Self::ServiceResume,
            Self::ServiceDestroy,
            Self::ArtifactBuild,
            Self::ArtifactCapture,
            Self::BudgetWrite,
            Self::ResourceManage,
        ]
        .into_iter()
        .find(|k| k.as_str() == v)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationOutcome {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    /// The process that ran the operation is gone and no worker continues
    /// it. Nothing claims the work is still going (OPS-01).
    Interrupted,
}

impl OperationOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        match v {
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "interrupted" => Some(Self::Interrupted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecord {
    pub id: OperationId,
    pub kind: OperationKind,
    /// Supplied by the caller; makes mutation requests idempotent (MCP-04).
    pub client_request_id: String,
    /// Process that runs the operation: `<hostname>:<pid>`.
    pub owner: String,
    pub subject: String,
    pub phase: String,
    pub progress: String,
    pub cancel_requested: bool,
    pub outcome: OperationOutcome,
    /// Sanitized JSON result or error.
    pub result: Option<String>,
    pub deployment: Option<DeploymentId>,
    pub started_at: Timestamp,
    pub updated_at: Timestamp,
    pub finished_at: Option<Timestamp>,
}
