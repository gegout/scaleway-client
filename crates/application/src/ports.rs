//! Outbound ports (spec 2.3). Traits are owned by the inner layers; adapters
//! implement them.
//!
//! Rules encoded here:
//! * read and mutation capabilities are separate traits;
//! * methods are narrow and typed. The one exception is [`UpstreamGateway`]
//!   (design v2, section 8), which only [`crate::delegate::Delegation`]
//!   may call, behind policy, ownership protection and the mutation gate;
//! * [`CloudProvisioner`], the port runtime cleanup uses, has no way to
//!   delete a snapshot. Snapshot deletion lives in [`SnapshotDeleter`].

use crate::records::*;
use async_trait::async_trait;
use scwc_domain::*;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Scope and cloud errors
// ---------------------------------------------------------------------------

/// The exact account scope a call is allowed to touch.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Scope {
    pub profile: ProfileName,
    pub organization: Option<OrganizationId>,
    pub project: ProjectId,
    pub zone: Zone,
}

/// Error returned by cloud ports. Adapters classify structurally (LIFE-04).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{class}: {message}")]
pub struct CloudError {
    pub class: FailureClass,
    /// Sanitized message.
    pub message: String,
}

impl CloudError {
    pub fn new(class: FailureClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
        }
    }
    pub fn contract(message: impl Into<String>) -> Self {
        Self::new(FailureClass::Contract, message)
    }
    pub fn ambiguous(message: impl Into<String>) -> Self {
        Self::new(FailureClass::Ambiguous, message)
    }
    /// Transient classes on which a *read* may be retried.
    pub fn is_transient(&self) -> bool {
        matches!(self.class, FailureClass::Network | FailureClass::Timeout)
    }
}

// ---------------------------------------------------------------------------
// Observations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    Running,
    Stopped,
    StoppedInPlace,
    Starting,
    Stopping,
    Locked,
    Unknown(String),
}

impl ServerState {
    pub fn is_stopped(&self) -> bool {
        matches!(self, Self::Stopped | Self::StoppedInPlace)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedVolume {
    pub id: VolumeId,
    pub boot: bool,
    pub volume_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedIp {
    pub id: PublicIpId,
    pub address: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerObservation {
    pub id: InstanceId,
    pub name: String,
    pub state: ServerState,
    pub commercial_type: String,
    pub tags: Vec<String>,
    pub volumes: Vec<AttachedVolume>,
    pub public_ips: Vec<AttachedIp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeObservation {
    pub id: VolumeId,
    pub name: String,
    pub tags: Vec<String>,
    pub size_bytes: Option<u64>,
    pub volume_type: Option<String>,
    pub status: String,
    pub attached_server: Option<InstanceId>,
    pub parent_snapshot: Option<SnapshotId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotObservation {
    pub id: SnapshotId,
    pub name: String,
    pub tags: Vec<String>,
    pub size_bytes: Option<u64>,
    pub status: String,
    pub parent_volume: Option<VolumeId>,
    pub storage_class: Option<String>,
}

impl SnapshotObservation {
    /// Status values that mean the snapshot can be used.
    pub fn is_available(&self) -> bool {
        matches!(self.status.as_str(), "available" | "in_use")
    }
    pub fn is_failed(&self) -> bool {
        self.status == "error"
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpObservation {
    pub id: PublicIpId,
    pub address: Option<Ipv4Addr>,
    pub tags: Vec<String>,
    pub attached_server: Option<InstanceId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductInfo {
    pub availability: Availability,
    /// Verified rate from provider metadata, when exposed.
    pub hourly_rate: Option<Money>,
    pub architecture: Option<String>,
    pub gpu_count: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeValidation {
    pub project_accessible: bool,
    /// `None`: the organization association could not be checked.
    pub organization_matches: Option<bool>,
    pub detail: String,
}

// ---------------------------------------------------------------------------
// Capability discovery (DISC-03, DISC-05)
// ---------------------------------------------------------------------------

/// Logical upstream operations scaleway-client needs (DISC-03 table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogicalOp {
    ScopeProjectGet,
    ProductsList,
    ProductsAvailability,
    ServerList,
    ServerGet,
    ServerCreate,
    ServerStart,
    ServerStop,
    ServerDelete,
    ServerAttachVolume,
    ServerDetachVolume,
    IpList,
    IpGet,
    IpAllocate,
    IpAttach,
    IpDelete,
    SnapshotList,
    SnapshotGet,
    SnapshotCreate,
    SnapshotDelete,
    VolumeList,
    VolumeGet,
    VolumeRestore,
    VolumeDelete,
    /// Rename a volume so it carries the ownership marker.
    VolumeLabel,
    BillingConsumption,
}

impl LogicalOp {
    pub const ALL: [LogicalOp; 26] = [
        Self::ScopeProjectGet,
        Self::ProductsList,
        Self::ProductsAvailability,
        Self::ServerList,
        Self::ServerGet,
        Self::ServerCreate,
        Self::ServerStart,
        Self::ServerStop,
        Self::ServerDelete,
        Self::ServerAttachVolume,
        Self::ServerDetachVolume,
        Self::IpList,
        Self::IpGet,
        Self::IpAllocate,
        Self::IpAttach,
        Self::IpDelete,
        Self::SnapshotList,
        Self::SnapshotGet,
        Self::SnapshotCreate,
        Self::SnapshotDelete,
        Self::VolumeList,
        Self::VolumeGet,
        Self::VolumeRestore,
        Self::VolumeDelete,
        Self::VolumeLabel,
        Self::BillingConsumption,
    ];

    /// Group label from the DISC-03 table.
    pub fn group(self) -> &'static str {
        match self {
            Self::ScopeProjectGet => "scope",
            Self::ProductsList | Self::ProductsAvailability => "products",
            Self::ServerList | Self::ServerGet => "inventory",
            Self::ServerCreate
            | Self::ServerStart
            | Self::ServerStop
            | Self::ServerDelete
            | Self::ServerAttachVolume
            | Self::ServerDetachVolume => "server",
            Self::IpList | Self::IpGet | Self::IpAllocate | Self::IpAttach | Self::IpDelete => "ip",
            Self::SnapshotList
            | Self::SnapshotGet
            | Self::SnapshotCreate
            | Self::SnapshotDelete => "snapshot",
            Self::VolumeList
            | Self::VolumeGet
            | Self::VolumeRestore
            | Self::VolumeDelete
            | Self::VolumeLabel => "volume",
            Self::BillingConsumption => "billing",
        }
    }

    pub fn is_mutation(self) -> bool {
        matches!(
            self,
            Self::ServerCreate
                | Self::ServerStart
                | Self::ServerStop
                | Self::ServerDelete
                | Self::ServerAttachVolume
                | Self::ServerDetachVolume
                | Self::IpAllocate
                | Self::IpAttach
                | Self::IpDelete
                | Self::SnapshotCreate
                | Self::SnapshotDelete
                | Self::VolumeRestore
                | Self::VolumeDelete
                | Self::VolumeLabel
        )
    }

    pub fn name(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum OpStatus {
    /// The tool was discovered and its schema matches the adapter contract.
    Supported { tool: String },
    /// The tool was not discovered, or its schema drifted.
    Missing { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpCapability {
    pub op: LogicalOp,
    pub group: String,
    #[serde(flatten)]
    pub status: OpStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityReport {
    pub scw_path: String,
    pub scw_version: Option<String>,
    pub protocol_revision: Option<String>,
    pub server_name: Option<String>,
    pub tools_discovered: usize,
    pub resources_discovered: usize,
    pub resource_templates_discovered: usize,
    /// Hash of the discovered tool schemas (registry cache key, DISC-03).
    pub schema_hash: String,
    pub operations: Vec<OpCapability>,
    /// Whether tags can carry the ownership marker, per resource type.
    pub marker_support: MarkerSupport,
    pub notes: Vec<String>,
}

impl CapabilityReport {
    pub fn status(&self, op: LogicalOp) -> Option<&OpStatus> {
        self.operations
            .iter()
            .find(|c| c.op == op)
            .map(|c| &c.status)
    }

    pub fn supports(&self, op: LogicalOp) -> bool {
        matches!(self.status(op), Some(OpStatus::Supported { .. }))
    }

    /// Operations from `required` that are not supported.
    pub fn missing(&self, required: &[LogicalOp]) -> Vec<LogicalOp> {
        required
            .iter()
            .copied()
            .filter(|op| !self.supports(*op))
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MarkerSupport {
    pub server_tags: bool,
    pub ip_tags: bool,
    pub volume_tags: bool,
    pub snapshot_tags: bool,
}

/// Read-only capability discovery. Never mutates (AC-1).
#[async_trait]
pub trait CapabilityProbe: Send + Sync {
    async fn capabilities(&self, scope: &Scope) -> Result<CapabilityReport, CloudError>;
}

// ---------------------------------------------------------------------------
// Cloud ports
// ---------------------------------------------------------------------------

/// Read-only inventory. `get_*` returns `Ok(None)` only on authoritative
/// absence; any uncertainty is an `Err`.
#[async_trait]
pub trait CloudInventory: Send + Sync {
    async fn validate_scope(&self, scope: &Scope) -> Result<ScopeValidation, CloudError>;
    async fn list_servers(&self, scope: &Scope) -> Result<Vec<ServerObservation>, CloudError>;
    async fn get_server(
        &self,
        scope: &Scope,
        id: &InstanceId,
    ) -> Result<Option<ServerObservation>, CloudError>;
    async fn list_volumes(&self, scope: &Scope) -> Result<Vec<VolumeObservation>, CloudError>;
    async fn get_volume(
        &self,
        scope: &Scope,
        id: &VolumeId,
    ) -> Result<Option<VolumeObservation>, CloudError>;
    async fn list_snapshots(&self, scope: &Scope) -> Result<Vec<SnapshotObservation>, CloudError>;
    async fn get_snapshot(
        &self,
        scope: &Scope,
        id: &SnapshotId,
    ) -> Result<Option<SnapshotObservation>, CloudError>;
    async fn list_ips(&self, scope: &Scope) -> Result<Vec<IpObservation>, CloudError>;
    async fn get_ip(
        &self,
        scope: &Scope,
        id: &PublicIpId,
    ) -> Result<Option<IpObservation>, CloudError>;
    /// Product metadata for the given types. A type missing from the map is
    /// not offered in the zone.
    async fn products(
        &self,
        scope: &Scope,
        types: &[CommercialType],
    ) -> Result<BTreeMap<CommercialType, ProductInfo>, CloudError>;

    /// Every server type the zone of `scope` offers, with its size. Used
    /// to choose hardware by requirement instead of by name.
    async fn product_catalog(&self, scope: &Scope) -> Result<Vec<ProductSpec>, CloudError> {
        let _ = scope;
        Err(CloudError::contract(
            "this provider adapter cannot list server types",
        ))
    }
}

/// One server type as the provider lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductSpec {
    pub commercial_type: CommercialType,
    /// As the provider spells it: `arm64`, `x64`, `x86_64`.
    pub architecture: Option<String>,
    pub vcpus: Option<u32>,
    pub ram_bytes: Option<u64>,
    pub gpu_count: Option<u32>,
    pub availability: Availability,
    /// Verified rate from provider metadata, when exposed.
    pub hourly_rate: Option<Money>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateServerRequest {
    pub name: String,
    pub tags: Vec<String>,
    pub commercial_type: CommercialType,
    pub boot: BaseSource,
    /// Root volume size in GB for an image boot. `None` keeps the default.
    pub root_volume_gb: Option<u32>,
}

/// Mutations used by provisioning and by runtime cleanup. There is
/// deliberately no snapshot deletion here (ART-03, INV-3).
#[async_trait]
pub trait CloudProvisioner: Send + Sync {
    /// Create a stopped server, with no public IP, booting from `req.boot`.
    async fn create_server(
        &self,
        scope: &Scope,
        req: &CreateServerRequest,
    ) -> Result<ServerObservation, CloudError>;
    async fn start_server(&self, scope: &Scope, id: &InstanceId) -> Result<(), CloudError>;
    async fn stop_server(&self, scope: &Scope, id: &InstanceId) -> Result<(), CloudError>;
    /// Delete the server only. Never cascades to volumes or IPs.
    async fn delete_server(&self, scope: &Scope, id: &InstanceId) -> Result<(), CloudError>;
    async fn attach_volume(
        &self,
        scope: &Scope,
        server: &InstanceId,
        volume: &VolumeId,
    ) -> Result<(), CloudError>;
    async fn detach_volume(
        &self,
        scope: &Scope,
        server: &InstanceId,
        volume: &VolumeId,
    ) -> Result<(), CloudError>;
    async fn delete_volume(&self, scope: &Scope, id: &VolumeId) -> Result<(), CloudError>;
    /// Rename a volume this attempt created, so that it carries the
    /// ownership marker (CAT-05).
    async fn label_volume(
        &self,
        scope: &Scope,
        id: &VolumeId,
        name: &str,
    ) -> Result<(), CloudError>;
    /// Allocate a new public IP. When `attach_to` is given and upstream can
    /// attach at allocation, the returned IP is already attached; callers
    /// check `attached_server` and attach separately otherwise.
    async fn allocate_ip(
        &self,
        scope: &Scope,
        tags: &[String],
        attach_to: Option<&InstanceId>,
    ) -> Result<IpObservation, CloudError>;
    async fn attach_ip(
        &self,
        scope: &Scope,
        ip: &PublicIpId,
        server: &InstanceId,
    ) -> Result<(), CloudError>;
    async fn delete_ip(&self, scope: &Scope, id: &PublicIpId) -> Result<(), CloudError>;
}

/// Artifact creation (capture and restore). No deletion.
#[async_trait]
pub trait ArtifactStore: Send + Sync {
    async fn create_snapshot(
        &self,
        scope: &Scope,
        volume: &VolumeId,
        name: &str,
        tags: &[String],
    ) -> Result<SnapshotObservation, CloudError>;
    /// Create a new writable volume from a snapshot. Never touches the
    /// snapshot itself.
    async fn create_volume_from_snapshot(
        &self,
        scope: &Scope,
        snapshot: &SnapshotId,
        name: &str,
        tags: &[String],
    ) -> Result<VolumeObservation, CloudError>;
}

/// The only way to delete a snapshot. Used exclusively by the explicit,
/// plan-first artifact deletion flow (ART-03). Runtime cleanup never
/// receives this port.
#[async_trait]
pub trait SnapshotDeleter: Send + Sync {
    async fn delete_snapshot(&self, scope: &Scope, id: &SnapshotId) -> Result<(), CloudError>;
}

// ---------------------------------------------------------------------------
// Upstream delegation (design v2, section 8)
// ---------------------------------------------------------------------------

/// What a delegated upstream tool does, from least to most dangerous. The
/// order matters: anything that cannot be classified is `Delete`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationClass {
    /// Present in the read-only session's discovered tool list.
    Read,
    Create,
    Update,
    /// Start, stop, reboot, attach and similar state changes.
    Action,
    /// Destroys or detaches data, or could not be classified.
    Delete,
}

impl DelegationClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Create => "create",
            Self::Update => "update",
            Self::Action => "action",
            Self::Delete => "delete",
        }
    }
    pub fn is_mutation(self) -> bool {
        self != Self::Read
    }
}

/// One tool of the installed upstream server, exactly as discovered (INV-4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamTool {
    pub name: String,
    pub namespace: String,
    pub resource: String,
    pub verb: String,
    /// Untrusted upstream text, sanitized.
    pub description: String,
    pub input_schema: serde_json::Value,
    /// The tool is in the read-only session's discovered list. Discovered,
    /// never guessed from the name.
    pub read_only: bool,
}

/// Controlled access to upstream tools that have no typed port. This port
/// holds no policy: [`crate::delegate::Delegation`] is its only intended
/// caller and decides what may be called. The adapter still enforces the
/// session split: a `Read` can only run in the read-only session, and a
/// mutation only in a session restricted to the tool's own namespace.
#[async_trait]
pub trait UpstreamGateway: Send + Sync {
    /// Every tool the installed server exposes for this scope.
    async fn list_tools(&self, scope: &Scope) -> Result<Vec<UpstreamTool>, CloudError>;
    /// Call one discovered tool. Arguments are validated against the
    /// discovered input schema first; nothing is sent when they do not fit.
    async fn call(
        &self,
        scope: &Scope,
        tool: &str,
        arguments: &BTreeMap<String, String>,
        class: DelegationClass,
    ) -> Result<serde_json::Value, CloudError>;
}

// ---------------------------------------------------------------------------
// Billing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumptionLine {
    pub category: String,
    pub product: Option<String>,
    pub project: Option<String>,
    pub money: Money,
    pub quantity: Option<String>,
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumptionReport {
    pub period: String,
    pub lines: Vec<ConsumptionLine>,
    /// Provider's "last updated" marker, verbatim, when present.
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BillingError {
    /// The installed upstream exposes no usable billing tool (FIN-01).
    #[error("billing is unavailable: {0}")]
    Unavailable(String),
    #[error("billing permission denied: {0}")]
    Permission(String),
    #[error("billing read failed: {0}")]
    Failed(String),
}

#[async_trait]
pub trait BillingReader: Send + Sync {
    async fn consumption(
        &self,
        scope: &Scope,
        period: &str,
    ) -> Result<ConsumptionReport, BillingError>;
}

// ---------------------------------------------------------------------------
// Guests and installers (BUILD-01, BUILD-02)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyPolicy {
    /// `known_hosts` line(s) pinned in the manifest.
    Pinned(String),
    /// Record the key at first contact of this deployment; refuse any change.
    RecordForDeployment(DeploymentId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestTarget {
    pub host: Ipv4Addr,
    pub port: u16,
    pub user: String,
    pub key_ref: String,
    pub host_key: HostKeyPolicy,
}

/// One command for a guest. `argv` is an argument vector; adapters quote it
/// for the remote side. There is no free-form shell string.
#[derive(Debug, Clone)]
pub struct GuestCommand {
    pub argv: Vec<String>,
    pub sudo: bool,
    /// Secret piped on stdin, never placed in argv.
    pub stdin_secret: Option<SecretString>,
    pub timeout_secs: u64,
    /// Environment variables for the command that must not appear on any
    /// command line. Adapters deliver them out of band (OpenSSH: on standard
    /// input, ahead of `stdin_secret`). Names match `[A-Za-z_][A-Za-z0-9_]*`;
    /// values hold no NUL and no line break.
    pub env: Vec<(String, SecretString)>,
    /// The caller parses standard output as data (a JSON body, an event
    /// stream) and never shows it as is. Adapters then return it whole, up
    /// to their size cap, instead of shortening each line for display.
    /// Control characters are still removed.
    pub machine_output: bool,
}

impl GuestCommand {
    pub fn new<I, S>(argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            argv: argv.into_iter().map(Into::into).collect(),
            sudo: false,
            stdin_secret: None,
            timeout_secs: 120,
            env: Vec::new(),
            machine_output: false,
        }
    }
    /// Standard output is data for a parser, not text for a person.
    pub fn machine_output(mut self) -> Self {
        self.machine_output = true;
        self
    }
    /// Add one environment variable that never reaches a command line.
    pub fn env(mut self, name: impl Into<String>, value: SecretString) -> Self {
        self.env.push((name.into(), value));
        self
    }
    pub fn sudo(mut self) -> Self {
        self.sudo = true;
        self
    }
    pub fn timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }
    pub fn stdin_secret(mut self, secret: SecretString) -> Self {
        self.stdin_secret = Some(secret);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestOutput {
    pub exit_code: i32,
    /// Bounded output. Treated as untrusted data (SEC-05).
    pub stdout: String,
    pub stderr: String,
}

impl GuestOutput {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{class}: {message}")]
pub struct GuestError {
    pub class: FailureClass,
    pub message: String,
}

/// What an upload sends. In-memory bytes may be secret: implementations
/// never log them, and `Debug` shows only the length.
#[derive(Clone, PartialEq, Eq)]
pub enum GuestContent {
    LocalFile(std::path::PathBuf),
    Bytes(Vec<u8>),
}

impl std::fmt::Debug for GuestContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalFile(p) => f.debug_tuple("LocalFile").field(p).finish(),
            Self::Bytes(b) => write!(f, "Bytes({} bytes)", b.len()),
        }
    }
}

/// A local TCP port forwarded to a port reachable from the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelSpec {
    /// Local port on 127.0.0.1. `0` lets the adapter choose a free one.
    pub local_port: u16,
    /// Host as seen from the guest. Default `127.0.0.1`.
    pub remote_host: String,
    pub remote_port: u16,
}

impl TunnelSpec {
    /// Forward `local_port` to `127.0.0.1:remote_port` on the guest.
    pub fn new(local_port: u16, remote_port: u16) -> Self {
        Self {
            local_port,
            remote_host: "127.0.0.1".to_owned(),
            remote_port,
        }
    }
    pub fn remote_host(mut self, host: impl Into<String>) -> Self {
        self.remote_host = host.into();
        self
    }
}

/// An open tunnel. Dropping it closes it.
#[async_trait]
pub trait Tunnel: Send {
    /// The local port actually bound on 127.0.0.1.
    fn local_port(&self) -> u16;
    /// Wait until the tunnel ends on its own. An unexpected end is an error.
    async fn wait(&mut self) -> Result<(), GuestError>;
    /// Close the tunnel. Closing twice is harmless.
    async fn close(&mut self) -> Result<(), GuestError>;
}

#[async_trait]
pub trait GuestExecutor: Send + Sync {
    async fn run(
        &self,
        target: &GuestTarget,
        command: &GuestCommand,
    ) -> Result<GuestOutput, GuestError>;

    /// Write `content` to `remote_path` on the guest with `mode`, over the
    /// same verified connection as `run`. Missing parent directories are
    /// created. The content never appears on a command line.
    async fn upload(
        &self,
        target: &GuestTarget,
        content: GuestContent,
        remote_path: &str,
        mode: u32,
        sudo: bool,
    ) -> Result<(), GuestError>;

    /// Copy `remote_path` to a new local file and return its size. An
    /// existing local file is never overwritten. A remote file larger than
    /// `max_bytes` fails and leaves no local file behind.
    async fn download(
        &self,
        target: &GuestTarget,
        remote_path: &str,
        local_path: &std::path::Path,
        max_bytes: u64,
        sudo: bool,
    ) -> Result<u64, GuestError>;

    /// Forward a local port to the guest. The host key is verified exactly
    /// as for `run`.
    async fn open_tunnel(
        &self,
        target: &GuestTarget,
        spec: &TunnelSpec,
    ) -> Result<Box<dyn Tunnel>, GuestError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeDescriptor {
    pub name: String,
    pub version: String,
    pub supported_os: Vec<String>,
    pub supported_architectures: Vec<String>,
    pub requires_root: bool,
    /// Names of secret references the recipe needs.
    pub secret_refs: Vec<String>,
    pub network_needs: Vec<String>,
    pub min_disk_gb: u32,
    pub validation: String,
    pub recovery: String,
    /// Whether capturing and cloning an installed guest is supported.
    pub capture_supported: bool,
    /// Steps that are implemented but not verified against a live guest or
    /// official documentation. They refuse to run unless explicitly allowed.
    pub gated_steps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepReport {
    pub step: String,
    pub changed: bool,
    /// Redacted, bounded log lines.
    pub log: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error("{step}: {message}")]
pub struct InstallError {
    pub step: String,
    pub class: FailureClass,
    pub message: String,
    /// The step is gated: it is not verified and was not run (INV-9).
    pub gated: bool,
}

pub struct InstallContext {
    pub guest: Arc<dyn GuestExecutor>,
    pub target: GuestTarget,
    pub params: BTreeMap<String, String>,
    /// Secrets resolved from references, by reference name.
    pub secrets: BTreeMap<String, SecretString>,
    pub progress: Arc<dyn ProgressSink>,
}

/// One installer recipe (BUILD-02).
#[async_trait]
pub trait Installer: Send + Sync {
    fn descriptor(&self) -> RecipeDescriptor;
    async fn preflight(&self, ctx: &InstallContext) -> Result<StepReport, InstallError>;
    async fn install(&self, ctx: &InstallContext) -> Result<StepReport, InstallError>;
    async fn configure(&self, ctx: &InstallContext) -> Result<StepReport, InstallError>;
    async fn validate(&self, ctx: &InstallContext) -> Result<HealthReport, InstallError>;
    async fn prepare_capture(&self, ctx: &InstallContext) -> Result<StepReport, InstallError>;
    async fn restore_finalize(&self, ctx: &InstallContext) -> Result<StepReport, InstallError>;
    async fn discover_endpoints(
        &self,
        ctx: &InstallContext,
    ) -> Result<Vec<EndpointDef>, InstallError>;
    /// Facts about the installed guest, read from the guest itself: OS,
    /// kernel, driver, package revision and the like. Recorded as artifact
    /// metadata. Keys are stable per recipe. A recipe with nothing to
    /// report returns an empty map.
    async fn facts(&self, _ctx: &InstallContext) -> Result<BTreeMap<String, String>, InstallError> {
        Ok(BTreeMap::new())
    }
}

pub trait InstallerRegistry: Send + Sync {
    fn get(&self, recipe: &str, version: &str) -> Option<Arc<dyn Installer>>;
    fn list(&self) -> Vec<RecipeDescriptor>;
}

// ---------------------------------------------------------------------------
// Inference (spec section 8)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct InferenceEndpoint {
    pub base_url: String,
    pub token: Option<SecretString>,
    /// A PEM certificate to trust for this endpoint in addition to the
    /// system roots: the self-signed certificate of an appliance. Public
    /// data. Certificate verification itself is never switched off.
    pub trusted_certificate_pem: Option<String>,
}

impl InferenceEndpoint {
    pub fn new(base_url: impl Into<String>, token: Option<SecretString>) -> Self {
        Self {
            base_url: base_url.into(),
            token,
            trusted_certificate_pem: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub temperature: f64,
    pub max_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ChatUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatCompletion {
    pub content: String,
    pub finish_reason: Option<String>,
    pub usage: Option<ChatUsage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InferenceErrorKind {
    /// 503, connection refused or a transient timeout: retry while polling.
    NotReady,
    /// 401 or 403: stop, never retry.
    Unauthorized,
    Timeout,
    Cancelled,
    /// Malformed stream or body.
    Protocol,
    /// Structured error returned by the server.
    Server,
    /// A configured bound (memory, idle or total time) was exceeded.
    LimitExceeded,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct InferenceError {
    pub kind: InferenceErrorKind,
    pub message: String,
    /// Text already delivered to the sink before the failure. A response
    /// with partial output is never retried automatically (CHAT-03).
    pub partial: String,
    /// Server-provided retry delay, when present.
    pub retry_after_secs: Option<u64>,
}

/// Receives streamed text as it arrives.
pub trait ChunkSink: Send {
    fn on_text(&mut self, text: &str);
    /// Reasoning ("thinking") text that a reasoning model streams before
    /// its answer. It is not part of the answer; a sink may ignore it.
    fn on_reasoning(&mut self, text: &str) {
        let _ = text;
    }
}

#[async_trait]
pub trait InferenceClient: Send + Sync {
    async fn list_models(
        &self,
        endpoint: &InferenceEndpoint,
    ) -> Result<Vec<String>, InferenceError>;
    async fn chat_stream(
        &self,
        endpoint: &InferenceEndpoint,
        request: &ChatRequest,
        sink: &mut dyn ChunkSink,
        cancel: &CancellationToken,
    ) -> Result<ChatCompletion, InferenceError>;
}

// ---------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    #[error(
        "secret reference {0:?} is not supported; use keyring:<service>/<account> or file:<key>"
    )]
    UnsupportedReference(String),
    #[error("secret {0:?} was not found")]
    NotFound(String),
    #[error("secret store is unavailable: {0}")]
    Unavailable(String),
    #[error("secret file is not protected: {0}")]
    Unprotected(String),
}

/// Scheme of a reference to a key this client generated itself.
pub const GENERATED_SCHEME: &str = "generated:";

/// Resolves secret *references*. Values never leave as plain strings.
///
/// A store may also generate keys. A generated key is created by this
/// client for something it deploys (the API key of an inference snap
/// appliance); it is kept outside the state database and is read back with
/// the reference `generated:<name>`.
#[async_trait]
pub trait CredentialStore: Send + Sync {
    async fn resolve(&self, reference: &str) -> Result<SecretString, CredentialError>;

    /// Create a new random key under `name`, replacing an older one.
    async fn generate(&self, name: &str) -> Result<SecretString, CredentialError> {
        let _ = name;
        Err(CredentialError::Unavailable(
            "this secret store cannot generate keys".to_owned(),
        ))
    }

    /// Remove the generated key `name`. Absent is not an error.
    async fn forget(&self, name: &str) -> Result<(), CredentialError> {
        let _ = name;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Durable state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("state store failure: {0}")]
    Failure(String),
    #[error("state conflict: {0}")]
    Conflict(String),
    #[error("not found: {0}")]
    NotFound(String),
}

/// One row of the append-only `audit` table (design v2, section 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Assigned by the store. 0 before the entry is written.
    #[serde(default)]
    pub id: i64,
    pub at: Timestamp,
    /// Agent name, or `cli`.
    pub actor: String,
    /// E.g. `service.deploy`, `budget.decision`.
    pub action: String,
    /// Stable identifier of what was acted on.
    pub subject: String,
    /// `allowed`, `warned`, `throttled`, `rejected`, `done` or `failed`.
    pub decision: String,
    /// JSON. Sanitized, no secrets (INV-5).
    pub detail: String,
}

impl AuditEntry {
    pub fn new(at: Timestamp, actor: &str, action: &str, subject: &str, decision: &str) -> Self {
        Self {
            id: 0,
            at,
            actor: actor.to_owned(),
            action: action.to_owned(),
            subject: subject.to_owned(),
            decision: decision.to_owned(),
            detail: "{}".to_owned(),
        }
    }

    pub fn with_detail(mut self, detail: &serde_json::Value) -> Self {
        self.detail = detail.to_string();
        self
    }
}

#[async_trait]
pub trait CatalogRepository: Send + Sync {
    /// Store a revision. Storing a different definition under an already
    /// deployed revision number is a conflict (CAT-01).
    async fn put_environment(&self, env: &EnvironmentRevision) -> Result<(), StoreError>;
    async fn get_environment(
        &self,
        id: &EnvironmentId,
    ) -> Result<Option<EnvironmentRevision>, StoreError>;
    async fn get_environment_revision(
        &self,
        id: &EnvironmentId,
        revision: u32,
    ) -> Result<Option<EnvironmentRevision>, StoreError>;
    async fn list_environments(&self) -> Result<Vec<EnvironmentRevision>, StoreError>;
    /// Remove every revision of an environment. Returns how many revisions
    /// were removed. Deployment and artifact records are not touched.
    async fn delete_environment(&self, id: &EnvironmentId) -> Result<u32, StoreError>;

    async fn put_artifact(&self, artifact: &Artifact) -> Result<(), StoreError>;
    async fn get_artifact(&self, provider_id: &str) -> Result<Option<Artifact>, StoreError>;
    async fn list_artifacts(&self) -> Result<Vec<Artifact>, StoreError>;

    async fn insert_deployment(&self, deployment: &DeploymentRecord) -> Result<(), StoreError>;
    async fn update_deployment(&self, deployment: &DeploymentRecord) -> Result<(), StoreError>;
    async fn get_deployment(
        &self,
        id: &DeploymentId,
    ) -> Result<Option<DeploymentRecord>, StoreError>;
    async fn list_deployments(&self) -> Result<Vec<DeploymentRecord>, StoreError>;

    async fn insert_attempt(&self, attempt: &AttemptRecord) -> Result<(), StoreError>;
    async fn update_attempt(&self, attempt: &AttemptRecord) -> Result<(), StoreError>;
    async fn list_attempts(
        &self,
        deployment: &DeploymentId,
    ) -> Result<Vec<AttemptRecord>, StoreError>;

    async fn upsert_resource(&self, resource: &ResourceRecord) -> Result<(), StoreError>;
    async fn list_resources(&self, attempt: &AttemptId) -> Result<Vec<ResourceRecord>, StoreError>;

    async fn insert_operation(&self, operation: &OperationRecord) -> Result<(), StoreError>;
    async fn update_operation(&self, operation: &OperationRecord) -> Result<(), StoreError>;
    async fn get_operation(&self, id: &OperationId) -> Result<Option<OperationRecord>, StoreError>;
    async fn find_operation_by_request(
        &self,
        client_request_id: &str,
    ) -> Result<Option<OperationRecord>, StoreError>;
    async fn list_operations(&self, limit: u32) -> Result<Vec<OperationRecord>, StoreError>;
    /// Set the durable cancellation flag. Returns false for unknown IDs.
    async fn request_cancel(&self, id: &OperationId) -> Result<bool, StoreError>;

    /// Small durable key/value records (monitor state, plans, summaries).
    async fn put_document(
        &self,
        kind: &str,
        key: &str,
        json: &str,
        at: Timestamp,
    ) -> Result<(), StoreError>;
    async fn get_document(&self, kind: &str, key: &str) -> Result<Option<String>, StoreError>;
    async fn list_documents(&self, kind: &str) -> Result<Vec<(String, String)>, StoreError>;
    /// Remove one document. Returns false when it did not exist.
    async fn delete_document(&self, kind: &str, key: &str) -> Result<bool, StoreError>;

    /// Append to the audit table. Entries are never updated or deleted.
    async fn append_audit(&self, entry: &AuditEntry) -> Result<(), StoreError>;
    /// Newest first. `action_prefix` keeps actions that start with it.
    async fn list_audit(
        &self,
        limit: u32,
        action_prefix: Option<&str>,
    ) -> Result<Vec<AuditEntry>, StoreError>;
}

#[async_trait]
pub trait OperationJournal: Send + Sync {
    /// Durably record the intention *before* a remote mutation (CAT-04).
    async fn record_intent(&self, intent: &JournalIntent) -> Result<JournalEntryId, StoreError>;
    /// Record the sanitized outcome and the provider ID right after the
    /// response.
    async fn record_outcome(
        &self,
        entry: JournalEntryId,
        outcome: &JournalOutcome,
    ) -> Result<(), StoreError>;
    async fn entries_for_attempt(
        &self,
        attempt: &AttemptId,
    ) -> Result<Vec<JournalEntry>, StoreError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LeaseKey {
    pub profile: ProfileName,
    pub project: ProjectId,
    pub environment: EnvironmentId,
}

impl LeaseKey {
    pub fn render(&self) -> String {
        format!("{}/{}/{}", self.profile, self.project, self.environment)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LockError {
    #[error("{key} is locked by {holder} until {until}")]
    Busy {
        key: String,
        holder: String,
        until: Timestamp,
    },
    #[error("lock failure: {0}")]
    Failure(String),
}

#[async_trait]
pub trait Lease: Send + Sync {
    /// True when this lease replaced an expired one. The holder must
    /// reconcile remote state before doing new work (CONC-01).
    fn recovered_expired(&self) -> bool;
    async fn renew(&self) -> Result<(), LockError>;
    async fn release(&self) -> Result<(), LockError>;
}

#[async_trait]
pub trait LockProvider: Send + Sync {
    async fn acquire(&self, key: &LeaseKey, ttl_secs: u64) -> Result<Box<dyn Lease>, LockError>;
}

// ---------------------------------------------------------------------------
// Clock and progress
// ---------------------------------------------------------------------------

#[async_trait]
pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
    async fn sleep(&self, secs: u64);
    /// A value in `0..=max_ms`, for backoff jitter.
    fn jitter_ms(&self, max_ms: u64) -> u64;
    async fn sleep_ms(&self, ms: u64);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub phase: String,
    /// Sanitized message.
    pub message: String,
    pub elapsed_secs: Option<u64>,
}

/// Progress publishing. It has no effect on domain behaviour (spec 2.4).
pub trait ProgressSink: Send + Sync {
    fn emit(&self, event: ProgressEvent);
}

pub struct NullProgress;
impl ProgressSink for NullProgress {
    fn emit(&self, _event: ProgressEvent) {}
}

/// Everything a use case may reach. Built once in the composition root.
#[derive(Clone)]
pub struct Ports {
    pub capabilities: Arc<dyn CapabilityProbe>,
    pub inventory: Arc<dyn CloudInventory>,
    pub provisioner: Arc<dyn CloudProvisioner>,
    pub artifacts: Arc<dyn ArtifactStore>,
    pub snapshot_deleter: Arc<dyn SnapshotDeleter>,
    pub upstream: Arc<dyn UpstreamGateway>,
    pub billing: Arc<dyn BillingReader>,
    pub guest: Arc<dyn GuestExecutor>,
    pub installers: Arc<dyn InstallerRegistry>,
    pub inference: Arc<dyn InferenceClient>,
    pub credentials: Arc<dyn CredentialStore>,
    pub catalog: Arc<dyn CatalogRepository>,
    pub journal: Arc<dyn OperationJournal>,
    pub locks: Arc<dyn LockProvider>,
    pub clock: Arc<dyn Clock>,
    pub progress: Arc<dyn ProgressSink>,
    /// Manifest parsing and local manifest files (design v2, section 4).
    pub manifests: Arc<dyn crate::catalog::ManifestIo>,
    /// Duration and cost estimates learned from earlier runs.
    pub estimates: Arc<dyn crate::estimates::EstimateStore>,
}
