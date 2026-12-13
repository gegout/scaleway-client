//! Typed operations over the upstream Scaleway MCP server. This is the only
//! implementation of the cloud ports that talks to the real provider.
//!
//! Sessions follow least privilege (DISC-04):
//! * `ReadOnly`: `read-only=true`, used for discovery, inventory, billing;
//! * `Runtime`: server, IP and volume mutations. Snapshots are filtered out
//!   of this session, so runtime cleanup cannot even see a snapshot tool;
//! * `Artifacts`: snapshot and volume creation;
//! * `SnapshotDelete`: the explicit artifact deletion flow only.
//!
//! Delegation (design v2, section 8) has its own sessions, apart from the
//! typed contract above:
//! * `ReadOnlyAll`: `read-only=true`, every namespace, for delegated reads;
//! * `Delegation(namespace)`: mutations of exactly one namespace, opened on
//!   demand;
//! * `Enumerate`: opened to list the full tool set, closed at once, never
//!   called.

use crate::contract::{AuxOp, CONTRACT_SOURCE, Key, LIST_SEPARATOR, Registry};
use crate::parse::{self, ToolFailure};
use crate::session::{SessionError, SessionInfo, ToolDescriptor, ToolReply, UpstreamSession};
use async_trait::async_trait;
use scwc_application::config::Profile;
use scwc_application::ports::*;
use scwc_application::redact::sanitize;
use scwc_domain::*;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SessionKind {
    ReadOnly,
    Runtime,
    Artifacts,
    SnapshotDelete,
    /// Delegated reads: `read-only=true` over every namespace. The server
    /// registers no mutating tool in it.
    ReadOnlyAll,
    /// Enumeration only: opened to list every tool, then closed. No tool
    /// is ever called on it.
    Enumerate,
    /// Delegated mutations, restricted to exactly one namespace.
    Delegation(String),
}

/// A namespace as it may appear in a `namespaces=` filter: one name, never
/// a list.
pub fn is_namespace_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl SessionKind {
    /// The sessions of the adapter's own typed contract.
    pub const ALL: [SessionKind; 4] = [
        Self::ReadOnly,
        Self::Runtime,
        Self::Artifacts,
        Self::SnapshotDelete,
    ];

    /// `scw mcp server serve` filter arguments (DISC-01, DISC-04).
    pub fn serve_filters(&self) -> Vec<String> {
        let f = |ns: &str, res: Option<&str>, verbs: Option<&str>, ro: bool| {
            let mut v = vec![format!("read-only={ro}"), format!("namespaces={ns}")];
            if let Some(r) = res {
                v.push(format!("resources={r}"));
            }
            if let Some(x) = verbs {
                v.push(format!("verbs={x}"));
            }
            v
        };
        match self {
            Self::ReadOnly => f("instance,block,billing,account", None, None, true),
            Self::Runtime => f(
                "instance,block",
                Some("server,ip,volume"),
                Some("create,start,stop,delete,attach,attach-volume,detach-volume,update,get,list"),
                false,
            ),
            Self::Artifacts => f(
                "block",
                Some("snapshot,volume"),
                Some("create,get,list"),
                false,
            ),
            Self::SnapshotDelete => f("block", Some("snapshot"), Some("delete,get,list"), false),
            Self::ReadOnlyAll => vec!["read-only=true".to_owned()],
            Self::Enumerate => vec!["read-only=false".to_owned()],
            Self::Delegation(namespace) => f(namespace, None, None, false),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::ReadOnly => "read-only".to_owned(),
            Self::Runtime => "runtime".to_owned(),
            Self::Artifacts => "artifacts".to_owned(),
            Self::SnapshotDelete => "snapshot-delete".to_owned(),
            Self::ReadOnlyAll => "read-only-all".to_owned(),
            Self::Enumerate => "enumerate".to_owned(),
            Self::Delegation(namespace) => format!("delegation:{namespace}"),
        }
    }
}

/// Opens upstream sessions. The real implementation spawns `scw`; tests
/// supply an in-process fake.
#[async_trait]
pub trait SessionFactory: Send + Sync {
    async fn open(
        &self,
        profile: &Profile,
        zone: &Zone,
        kind: SessionKind,
    ) -> Result<Arc<dyn UpstreamSession>, SessionError>;
    /// Version string of the pinned binary, when it can be read.
    async fn version(&self, profile: &Profile) -> Option<String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamSettings {
    pub api_timeout: Duration,
    /// Prefix of `root-volume` when booting from a snapshot. The former CLI
    /// usage was `block:<snapshot>` with `image=none` (LIFE-03 hint).
    pub root_volume_prefix: String,
    /// `perf-iops` for volumes restored from a snapshot.
    pub restore_perf_iops: u32,
    /// Where the last seen schema hashes are kept, to report drift.
    pub registry_cache: Option<PathBuf>,
}

impl Default for UpstreamSettings {
    fn default() -> Self {
        Self {
            api_timeout: Duration::from_secs(30),
            root_volume_prefix: "block".to_owned(),
            restore_perf_iops: 5000,
            registry_cache: None,
        }
    }
}

struct Live {
    session: Arc<dyn UpstreamSession>,
    registry: Registry,
    info: SessionInfo,
    /// Every tool this session discovered, by name.
    tools: BTreeMap<String, ToolDescriptor>,
}

type LiveKey = (ProfileName, Zone, SessionKind);
type CatalogKey = (ProfileName, Zone);

pub struct ScalewayAdapter {
    factory: Arc<dyn SessionFactory>,
    profiles: BTreeMap<ProfileName, Profile>,
    settings: UpstreamSettings,
    live: tokio::sync::Mutex<BTreeMap<LiveKey, Arc<Live>>>,
    /// Discovered tool catalog per profile and zone (delegation).
    catalog: tokio::sync::Mutex<BTreeMap<CatalogKey, Arc<Vec<UpstreamTool>>>>,
}

fn open_error(e: SessionError) -> CloudError {
    match e {
        SessionError::Spawn(_) => CloudError::new(FailureClass::Configuration, e.to_string()),
        SessionError::Timeout(_) => CloudError::new(FailureClass::Timeout, e.to_string()),
        _ => CloudError::new(FailureClass::Contract, e.to_string()),
    }
}

/// A mutation whose response never arrived has an unknown effect. It is
/// never classified as a clean failure.
fn transport_class(e: &SessionError, mutation: bool) -> FailureClass {
    match (e, mutation) {
        (SessionError::Protocol(_), _) => FailureClass::Contract,
        (_, true) => FailureClass::Ambiguous,
        (SessionError::Timeout(_), false) => FailureClass::Timeout,
        (_, false) => FailureClass::Network,
    }
}

enum CallError {
    NotFound,
    Cloud(CloudError),
}

impl From<CloudError> for CallError {
    fn from(e: CloudError) -> Self {
        Self::Cloud(e)
    }
}

fn not_found_is_error(e: CallError, what: &str) -> CloudError {
    match e {
        CallError::Cloud(c) => c,
        CallError::NotFound => CloudError::new(
            FailureClass::Configuration,
            format!("{what} was not found upstream"),
        ),
    }
}

impl ScalewayAdapter {
    pub fn new(
        factory: Arc<dyn SessionFactory>,
        profiles: BTreeMap<ProfileName, Profile>,
        settings: UpstreamSettings,
    ) -> Self {
        Self {
            factory,
            profiles,
            settings,
            live: tokio::sync::Mutex::new(BTreeMap::new()),
            catalog: tokio::sync::Mutex::new(BTreeMap::new()),
        }
    }

    fn profile(&self, scope: &Scope) -> Result<&Profile, CloudError> {
        let profile = self.profiles.get(&scope.profile).ok_or_else(|| {
            CloudError::new(
                FailureClass::Configuration,
                format!("profile {} is not configured", scope.profile),
            )
        })?;
        // The scope must be the profile's own project: nothing else is ever
        // addressed (SEC-05).
        if profile.project != scope.project {
            return Err(CloudError::new(
                FailureClass::Configuration,
                "scope project does not match the profile project",
            ));
        }
        Ok(profile)
    }

    async fn live(&self, scope: &Scope, kind: SessionKind) -> Result<Arc<Live>, CloudError> {
        let profile = self.profile(scope)?;
        let key = (scope.profile.clone(), scope.zone.clone(), kind.clone());
        let mut guard = self.live.lock().await;
        if let Some(l) = guard.get(&key) {
            return Ok(l.clone());
        }
        let session = self
            .factory
            .open(profile, &scope.zone, kind.clone())
            .await
            .map_err(open_error)?;
        let tools = session.list_tools().await.map_err(|e| {
            CloudError::new(
                FailureClass::Contract,
                format!("tool discovery failed: {e}"),
            )
        })?;
        let live = Arc::new(Live {
            info: session.info(),
            registry: Registry::build(&tools),
            session,
            tools: tools.into_iter().map(|t| (t.name.clone(), t)).collect(),
        });
        tracing::debug!(
            kind = kind.label(),
            tools = live.registry.discovered,
            "upstream session ready"
        );
        guard.insert(key, live.clone());
        Ok(live)
    }

    /// Drop a session after a transport failure so the next call restarts
    /// the child. Callers reconcile; nothing is replayed (SEC-02, LIFE-07).
    async fn discard(&self, scope: &Scope, kind: SessionKind) {
        let key = (scope.profile.clone(), scope.zone.clone(), kind);
        if let Some(l) = self.live.lock().await.remove(&key) {
            l.session.close().await;
        }
    }

    /// Close every session (process shutdown).
    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<Live>> = {
            let mut guard = self.live.lock().await;
            std::mem::take(&mut *guard).into_values().collect()
        };
        for l in sessions {
            l.session.close().await;
        }
    }

    async fn call(
        &self,
        scope: &Scope,
        kind: SessionKind,
        key: Key,
        pairs: &[(&str, String)],
    ) -> Result<Value, CallError> {
        let live = self.live(scope, kind.clone()).await?;
        let (tool, args) = live.registry.arguments(key, pairs)?;
        let mutation = matches!(key, Key::Op(op) if op.is_mutation())
            || matches!(key, Key::Aux(AuxOp::InstanceVolumeDelete));
        let reply: ToolReply = match live
            .session
            .call_tool(&tool, args, self.settings.api_timeout)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let restart = matches!(e, SessionError::Transport(_) | SessionError::Timeout(_));
                if restart {
                    self.discard(scope, kind).await;
                }
                let class = transport_class(&e, mutation);
                return Err(CloudError::new(class, format!("{tool}: {e}")).into());
            }
        };
        if reply.is_error {
            return match parse::classify_tool_error(&reply.text) {
                ToolFailure::NotFound => Err(CallError::NotFound),
                ToolFailure::Class(class) => {
                    Err(CloudError::new(class, format!("{tool}: {}", sanitize(&reply.text))).into())
                }
            };
        }
        Ok(parse::payload(&reply, &tool)?)
    }

    fn zone(scope: &Scope) -> (&'static str, String) {
        ("zone", scope.zone.as_str().to_owned())
    }
    fn project(scope: &Scope) -> (&'static str, String) {
        ("project-id", scope.project.as_str().to_owned())
    }

    /// Authoritative absence: `get` says "not found" *and* a successful
    /// list of the scope does not contain the ID. Either alone proves
    /// nothing.
    async fn absent_or<T>(
        &self,
        get: Result<T, CallError>,
        listed: impl std::future::Future<Output = Result<bool, CloudError>>,
        what: &str,
    ) -> Result<Option<T>, CloudError> {
        match get {
            Ok(v) => Ok(Some(v)),
            Err(CallError::Cloud(e)) => Err(e),
            Err(CallError::NotFound) => {
                if listed.await? {
                    Err(CloudError::ambiguous(format!(
                        "{what}: upstream says not found, but the list still shows it"
                    )))
                } else {
                    Ok(None)
                }
            }
        }
    }
}

#[async_trait]
impl CapabilityProbe for ScalewayAdapter {
    async fn capabilities(&self, scope: &Scope) -> Result<CapabilityReport, CloudError> {
        let profile = self.profile(scope)?;
        let mut merged = Registry::default();
        let mut info = SessionInfo::default();
        let mut notes = vec![format!("expected contracts come from {CONTRACT_SOURCE}")];
        let mut tools = 0usize;
        let mut hashes: Vec<String> = Vec::new();
        let (mut resources, mut templates) = (0usize, 0usize);
        for kind in SessionKind::ALL {
            // Enumeration only. No tool is called on the mutating sessions.
            match self.live(scope, kind.clone()).await {
                Ok(live) => {
                    merged.merge(&live.registry);
                    tools += live.registry.discovered;
                    hashes.push(format!("{}:{}", kind.label(), live.registry.schema_hash));
                    if kind == SessionKind::ReadOnly {
                        info = live.info.clone();
                        resources = live.session.count_resources().await.unwrap_or(0);
                        templates = live.session.count_resource_templates().await.unwrap_or(0);
                    }
                }
                Err(e) if kind == SessionKind::ReadOnly => return Err(e),
                Err(e) => notes.push(format!("{} session unavailable: {e}", kind.label())),
            }
        }
        let schema_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(hashes.join("|").as_bytes());
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let scw_version = self.factory.version(profile).await;

        // Registry cache key (DISC-03): executable version, protocol
        // revision, account scope and schema hash. Any change is reported.
        if let Some(path) = &self.settings.registry_cache {
            let key = format!(
                "{}|{}|{}|{}",
                scw_version.clone().unwrap_or_default(),
                info.protocol_revision.clone().unwrap_or_default(),
                scope.project,
                schema_hash
            );
            let id = format!("{}/{}", scope.profile, scope.zone);
            let mut cache: BTreeMap<String, String> = tokio::fs::read_to_string(path)
                .await
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            match cache.get(&id) {
                Some(previous) if *previous != key => notes.push(
                    "upstream version, protocol, scope or tool schemas changed since the last discovery; the registry was rebuilt"
                        .to_owned(),
                ),
                _ => {}
            }
            cache.insert(id, key);
            if let Ok(text) = serde_json::to_string_pretty(&cache) {
                let _ = tokio::fs::write(path, text).await;
            }
        }

        let operations = LogicalOp::ALL
            .iter()
            .map(|op| OpCapability {
                op: *op,
                group: op.group().to_owned(),
                status: match merged.tools.get(&Key::Op(*op)) {
                    Some(t) => OpStatus::Supported {
                        tool: t.name.clone(),
                    },
                    None => OpStatus::Missing {
                        reason: merged
                            .missing
                            .get(&Key::Op(*op))
                            .cloned()
                            .unwrap_or_else(|| "not discovered".to_owned()),
                    },
                },
            })
            .collect();
        let marker_support = merged.marker_support();
        if !marker_support.server_tags {
            notes.push(
                "server tags cannot be set through the discovered schema; the ownership marker is carried by the resource name"
                    .to_owned(),
            );
        }
        Ok(CapabilityReport {
            scw_path: profile.scw_path.clone(),
            scw_version,
            protocol_revision: info.protocol_revision,
            server_name: info.server_name,
            tools_discovered: tools,
            resources_discovered: resources,
            resource_templates_discovered: templates,
            schema_hash,
            operations,
            marker_support,
            notes,
        })
    }
}

const RO: SessionKind = SessionKind::ReadOnly;

#[async_trait]
impl CloudInventory for ScalewayAdapter {
    async fn validate_scope(&self, scope: &Scope) -> Result<ScopeValidation, CloudError> {
        let got = self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::ScopeProjectGet),
                &[Self::project(scope)],
            )
            .await;
        match got {
            Ok(v) => {
                let (id, organization) = parse::project(&v)?;
                Ok(ScopeValidation {
                    project_accessible: id == scope.project.as_str(),
                    organization_matches: match (&scope.organization, organization) {
                        (Some(want), Some(have)) => Some(want.as_str() == have),
                        _ => None,
                    },
                    detail: "project read through the upstream account tool".to_owned(),
                })
            }
            Err(CallError::NotFound) => Ok(ScopeValidation {
                project_accessible: false,
                organization_matches: None,
                detail: "project not found with these credentials".to_owned(),
            }),
            Err(CallError::Cloud(e))
                if matches!(
                    e.class,
                    FailureClass::Permission | FailureClass::Authentication
                ) =>
            {
                Ok(ScopeValidation {
                    project_accessible: false,
                    organization_matches: None,
                    detail: e.to_string(),
                })
            }
            Err(CallError::Cloud(e)) => Err(e),
        }
    }

    async fn list_servers(&self, scope: &Scope) -> Result<Vec<ServerObservation>, CloudError> {
        let v = self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::ServerList),
                &[Self::zone(scope), Self::project(scope)],
            )
            .await
            .map_err(|e| not_found_is_error(e, "server list"))?;
        parse::servers(&v)
    }

    async fn get_server(
        &self,
        scope: &Scope,
        id: &InstanceId,
    ) -> Result<Option<ServerObservation>, CloudError> {
        let got = match self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::ServerGet),
                &[("server-id", id.as_str().to_owned()), Self::zone(scope)],
            )
            .await
        {
            Ok(v) => Ok(parse::server(&v)?),
            Err(e) => Err(e),
        };
        self.absent_or(
            got,
            async { Ok(self.list_servers(scope).await?.iter().any(|s| s.id == *id)) },
            "server",
        )
        .await
    }

    async fn list_volumes(&self, scope: &Scope) -> Result<Vec<VolumeObservation>, CloudError> {
        let v = self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::VolumeList),
                &[Self::zone(scope), Self::project(scope)],
            )
            .await
            .map_err(|e| not_found_is_error(e, "volume list"))?;
        let mut volumes = parse::block_volumes(&v)?;
        // Local (Instance) volumes, when the tool exists.
        if self
            .live(scope, RO)
            .await?
            .registry
            .has(Key::Aux(AuxOp::InstanceVolumeList))
        {
            let v = self
                .call(
                    scope,
                    RO,
                    Key::Aux(AuxOp::InstanceVolumeList),
                    &[Self::zone(scope), Self::project(scope)],
                )
                .await
                .map_err(|e| not_found_is_error(e, "instance volume list"))?;
            for local in parse::instance_volumes(&v)? {
                if !volumes.iter().any(|b| b.id == local.id) {
                    volumes.push(local);
                }
            }
        }
        Ok(volumes)
    }

    async fn get_volume(
        &self,
        scope: &Scope,
        id: &VolumeId,
    ) -> Result<Option<VolumeObservation>, CloudError> {
        let block = match self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::VolumeGet),
                &[("volume-id", id.as_str().to_owned()), Self::zone(scope)],
            )
            .await
        {
            Ok(v) => Ok(parse::block_volume(&v)?),
            Err(e) => Err(e),
        };
        // `list_volumes` covers both Block Storage and local volumes, so a
        // local volume is never mistaken for an absent one.
        self.absent_or(
            block,
            async { Ok(self.list_volumes(scope).await?.iter().any(|v| v.id == *id)) },
            "volume",
        )
        .await
    }

    async fn list_snapshots(&self, scope: &Scope) -> Result<Vec<SnapshotObservation>, CloudError> {
        let v = self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::SnapshotList),
                &[Self::zone(scope), Self::project(scope)],
            )
            .await
            .map_err(|e| not_found_is_error(e, "snapshot list"))?;
        parse::snapshots(&v)
    }

    async fn get_snapshot(
        &self,
        scope: &Scope,
        id: &SnapshotId,
    ) -> Result<Option<SnapshotObservation>, CloudError> {
        let got = match self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::SnapshotGet),
                &[("snapshot-id", id.as_str().to_owned()), Self::zone(scope)],
            )
            .await
        {
            Ok(v) => Ok(parse::snapshot(&v)?),
            Err(e) => Err(e),
        };
        self.absent_or(
            got,
            async {
                Ok(self
                    .list_snapshots(scope)
                    .await?
                    .iter()
                    .any(|s| s.id == *id))
            },
            "snapshot",
        )
        .await
    }

    async fn list_ips(&self, scope: &Scope) -> Result<Vec<IpObservation>, CloudError> {
        let v = self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::IpList),
                &[Self::zone(scope), Self::project(scope)],
            )
            .await
            .map_err(|e| not_found_is_error(e, "ip list"))?;
        parse::ips(&v)
    }

    async fn get_ip(
        &self,
        scope: &Scope,
        id: &PublicIpId,
    ) -> Result<Option<IpObservation>, CloudError> {
        let got = match self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::IpGet),
                &[("ip", id.as_str().to_owned()), Self::zone(scope)],
            )
            .await
        {
            Ok(v) => Ok(parse::ip(&v)?),
            Err(e) => Err(e),
        };
        self.absent_or(
            got,
            async { Ok(self.list_ips(scope).await?.iter().any(|i| i.id == *id)) },
            "ip",
        )
        .await
    }

    async fn products(
        &self,
        scope: &Scope,
        types: &[CommercialType],
    ) -> Result<BTreeMap<CommercialType, ProductInfo>, CloudError> {
        let registry = &self.live(scope, RO).await?.registry;
        let has_list = registry.has(Key::Op(LogicalOp::ProductsList));
        let has_availability = registry.has(Key::Op(LogicalOp::ProductsAvailability));
        if !has_list && !has_availability {
            return Err(CloudError::contract(
                "no product metadata tool was discovered upstream",
            ));
        }
        let listing = if has_list {
            Some(
                self.call(
                    scope,
                    RO,
                    Key::Op(LogicalOp::ProductsList),
                    &[Self::zone(scope)],
                )
                .await
                .map_err(|e| not_found_is_error(e, "server types"))?,
            )
        } else {
            None
        };
        let availability = if has_availability {
            Some(
                self.call(
                    scope,
                    RO,
                    Key::Op(LogicalOp::ProductsAvailability),
                    &[Self::zone(scope)],
                )
                .await
                .map_err(|e| not_found_is_error(e, "server type availability"))?,
            )
        } else {
            None
        };
        parse::products(listing.as_ref(), availability.as_ref(), types)
    }

    async fn product_catalog(&self, scope: &Scope) -> Result<Vec<ProductSpec>, CloudError> {
        let registry = &self.live(scope, RO).await?.registry;
        if !registry.has(Key::Op(LogicalOp::ProductsList)) {
            return Err(CloudError::contract(
                "no server type list tool was discovered upstream",
            ));
        }
        let listing = self
            .call(
                scope,
                RO,
                Key::Op(LogicalOp::ProductsList),
                &[Self::zone(scope)],
            )
            .await
            .map_err(|e| not_found_is_error(e, "server types"))?;
        parse::product_catalog(&listing)
    }
}

const RT: SessionKind = SessionKind::Runtime;

impl ScalewayAdapter {
    async fn unit(
        &self,
        scope: &Scope,
        kind: SessionKind,
        op: LogicalOp,
        pairs: &[(&str, String)],
        what: &str,
    ) -> Result<(), CloudError> {
        self.call(scope, kind, Key::Op(op), pairs)
            .await
            .map(|_| ())
            .map_err(|e| not_found_is_error(e, what))
    }
}

#[async_trait]
impl CloudProvisioner for ScalewayAdapter {
    async fn create_server(
        &self,
        scope: &Scope,
        req: &CreateServerRequest,
    ) -> Result<ServerObservation, CloudError> {
        let registry = &self.live(scope, RT).await?.registry;
        let key = Key::Op(LogicalOp::ServerCreate);
        let mut pairs: Vec<(&str, String)> = vec![
            ("type", req.commercial_type.as_str().to_owned()),
            ("name", req.name.clone()),
            // No public IP at creation: one is allocated after startup.
            ("ip", "none".to_owned()),
            ("dynamic-ip-required", "false".to_owned()),
            // Created stopped; powered on by its own journaled step.
            ("stopped", "true".to_owned()),
            Self::zone(scope),
            Self::project(scope),
        ];
        match &req.boot {
            BaseSource::Snapshot(snapshot) => {
                if !registry.has_property(key, "root-volume") {
                    return Err(CloudError::contract(
                        "upstream cannot create a server directly from a snapshot (no root-volume property)",
                    ));
                }
                // Never an OS image on top of the artifact (LIFE-03).
                pairs.push(("image", "none".to_owned()));
                pairs.push((
                    "root-volume",
                    format!("{}:{}", self.settings.root_volume_prefix, snapshot),
                ));
            }
            BaseSource::Image(label) => {
                pairs.push(("image", label.clone()));
                if let Some(gb) = req.root_volume_gb {
                    if !registry.has_property(key, "root-volume") {
                        return Err(CloudError::contract(
                            "upstream cannot size the root volume (no root-volume property)",
                        ));
                    }
                    // Block storage root volume of the requested size.
                    pairs.push(("root-volume", format!("sbs:{gb}GB")));
                }
            }
        }
        if registry.marker_support().server_tags && !req.tags.is_empty() {
            pairs.push(("tags", req.tags.join(&LIST_SEPARATOR.to_string())));
        }
        let v = self
            .call(scope, RT, key, &pairs)
            .await
            .map_err(|e| not_found_is_error(e, "server create"))?;
        let server = parse::server(&v)?;
        if server.name != req.name {
            // The marker did not land. The caller must not trust this server.
            return Err(CloudError::ambiguous(format!(
                "upstream created server {} without the requested name",
                server.id
            )));
        }
        Ok(server)
    }

    async fn start_server(&self, scope: &Scope, id: &InstanceId) -> Result<(), CloudError> {
        self.unit(
            scope,
            RT,
            LogicalOp::ServerStart,
            &[("server-id", id.as_str().to_owned()), Self::zone(scope)],
            "server",
        )
        .await
    }

    async fn stop_server(&self, scope: &Scope, id: &InstanceId) -> Result<(), CloudError> {
        self.unit(
            scope,
            RT,
            LogicalOp::ServerStop,
            &[("server-id", id.as_str().to_owned()), Self::zone(scope)],
            "server",
        )
        .await
    }

    async fn delete_server(&self, scope: &Scope, id: &InstanceId) -> Result<(), CloudError> {
        self.unit(
            scope,
            RT,
            LogicalOp::ServerDelete,
            &[
                ("server-id", id.as_str().to_owned()),
                // Explicitly no cascade (LIFE-05).
                ("with-volumes", "none".to_owned()),
                ("with-ip", "false".to_owned()),
                Self::zone(scope),
            ],
            "server",
        )
        .await
    }

    async fn attach_volume(
        &self,
        scope: &Scope,
        server: &InstanceId,
        volume: &VolumeId,
    ) -> Result<(), CloudError> {
        self.unit(
            scope,
            RT,
            LogicalOp::ServerAttachVolume,
            &[
                ("server-id", server.as_str().to_owned()),
                ("volume-id", volume.as_str().to_owned()),
                Self::zone(scope),
            ],
            "volume attachment",
        )
        .await
    }

    async fn detach_volume(
        &self,
        scope: &Scope,
        server: &InstanceId,
        volume: &VolumeId,
    ) -> Result<(), CloudError> {
        self.unit(
            scope,
            RT,
            LogicalOp::ServerDetachVolume,
            &[
                ("server-id", server.as_str().to_owned()),
                ("volume-id", volume.as_str().to_owned()),
                Self::zone(scope),
            ],
            "volume attachment",
        )
        .await
    }

    async fn delete_volume(&self, scope: &Scope, id: &VolumeId) -> Result<(), CloudError> {
        let pairs = [("volume-id", id.as_str().to_owned()), Self::zone(scope)];
        match self
            .call(scope, RT, Key::Op(LogicalOp::VolumeDelete), &pairs)
            .await
        {
            Ok(_) => Ok(()),
            Err(CallError::Cloud(e)) => Err(e),
            Err(CallError::NotFound) => {
                // Not a Block Storage volume. Try the local volume tool.
                if self
                    .live(scope, RT)
                    .await?
                    .registry
                    .has(Key::Aux(AuxOp::InstanceVolumeDelete))
                {
                    self.call(scope, RT, Key::Aux(AuxOp::InstanceVolumeDelete), &pairs)
                        .await
                        .map(|_| ())
                        .map_err(|e| not_found_is_error(e, "volume"))
                } else {
                    Err(CloudError::new(
                        FailureClass::Configuration,
                        "volume was not found in Block Storage",
                    ))
                }
            }
        }
    }

    async fn label_volume(
        &self,
        scope: &Scope,
        id: &VolumeId,
        name: &str,
    ) -> Result<(), CloudError> {
        self.unit(
            scope,
            RT,
            LogicalOp::VolumeLabel,
            &[
                ("volume-id", id.as_str().to_owned()),
                ("name", name.to_owned()),
                Self::zone(scope),
            ],
            "volume",
        )
        .await
    }

    async fn allocate_ip(
        &self,
        scope: &Scope,
        tags: &[String],
        attach_to: Option<&InstanceId>,
    ) -> Result<IpObservation, CloudError> {
        let registry = &self.live(scope, RT).await?.registry;
        let key = Key::Op(LogicalOp::IpAllocate);
        let mut pairs: Vec<(&str, String)> = vec![Self::zone(scope), Self::project(scope)];
        if registry.has_property(key, "type") {
            pairs.push(("type", "routed_ipv4".to_owned()));
        }
        // Attaching at allocation ties the IP to our marked server, which
        // makes it discoverable even if this response is lost.
        if let Some(server) = attach_to
            && registry.has_property(key, "server")
        {
            pairs.push(("server", server.as_str().to_owned()));
        }
        if registry.marker_support().ip_tags && !tags.is_empty() {
            pairs.push(("tags", tags.join(&LIST_SEPARATOR.to_string())));
        }
        let v = self
            .call(scope, RT, key, &pairs)
            .await
            .map_err(|e| not_found_is_error(e, "ip allocation"))?;
        parse::ip(&v)
    }

    async fn attach_ip(
        &self,
        scope: &Scope,
        ip: &PublicIpId,
        server: &InstanceId,
    ) -> Result<(), CloudError> {
        self.unit(
            scope,
            RT,
            LogicalOp::IpAttach,
            &[
                ("ip", ip.as_str().to_owned()),
                ("server-id", server.as_str().to_owned()),
                Self::zone(scope),
            ],
            "ip attachment",
        )
        .await
    }

    async fn delete_ip(&self, scope: &Scope, id: &PublicIpId) -> Result<(), CloudError> {
        self.unit(
            scope,
            RT,
            LogicalOp::IpDelete,
            &[("ip", id.as_str().to_owned()), Self::zone(scope)],
            "ip",
        )
        .await
    }
}

#[async_trait]
impl ArtifactStore for ScalewayAdapter {
    async fn create_snapshot(
        &self,
        scope: &Scope,
        volume: &VolumeId,
        name: &str,
        tags: &[String],
    ) -> Result<SnapshotObservation, CloudError> {
        let kind = SessionKind::Artifacts;
        let registry = &self.live(scope, kind.clone()).await?.registry;
        let mut pairs: Vec<(&str, String)> = vec![
            ("volume-id", volume.as_str().to_owned()),
            ("name", name.to_owned()),
            Self::project(scope),
            Self::zone(scope),
        ];
        if registry.marker_support().snapshot_tags && !tags.is_empty() {
            pairs.push(("tags", tags.join(&LIST_SEPARATOR.to_string())));
        }
        let v = self
            .call(scope, kind, Key::Op(LogicalOp::SnapshotCreate), &pairs)
            .await
            .map_err(|e| not_found_is_error(e, "source volume"))?;
        parse::snapshot(&v)
    }

    async fn create_volume_from_snapshot(
        &self,
        scope: &Scope,
        snapshot: &SnapshotId,
        name: &str,
        tags: &[String],
    ) -> Result<VolumeObservation, CloudError> {
        let kind = SessionKind::Artifacts;
        let registry = &self.live(scope, kind.clone()).await?.registry;
        let mut pairs: Vec<(&str, String)> = vec![
            ("name", name.to_owned()),
            ("perf-iops", self.settings.restore_perf_iops.to_string()),
            Self::project(scope),
            ("from-snapshot.snapshot-id", snapshot.as_str().to_owned()),
            Self::zone(scope),
        ];
        if registry.marker_support().volume_tags && !tags.is_empty() {
            pairs.push(("tags", tags.join(&LIST_SEPARATOR.to_string())));
        }
        let v = self
            .call(scope, kind, Key::Op(LogicalOp::VolumeRestore), &pairs)
            .await
            .map_err(|e| not_found_is_error(e, "source snapshot"))?;
        parse::block_volume(&v)
    }
}

#[async_trait]
impl SnapshotDeleter for ScalewayAdapter {
    async fn delete_snapshot(&self, scope: &Scope, id: &SnapshotId) -> Result<(), CloudError> {
        self.unit(
            scope,
            SessionKind::SnapshotDelete,
            LogicalOp::SnapshotDelete,
            &[("snapshot-id", id.as_str().to_owned()), Self::zone(scope)],
            "snapshot",
        )
        .await
    }
}

#[async_trait]
impl BillingReader for ScalewayAdapter {
    async fn consumption(
        &self,
        scope: &Scope,
        period: &str,
    ) -> Result<ConsumptionReport, BillingError> {
        let live = self
            .live(scope, RO)
            .await
            .map_err(|e| BillingError::Failed(e.to_string()))?;
        let key = Key::Op(LogicalOp::BillingConsumption);
        if !live.registry.has(key) {
            // FIN-01: no tool, no numbers. Nothing is invented or scraped.
            return Err(BillingError::Unavailable(
                live.registry
                    .missing
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| "no billing tool was discovered".to_owned()),
            ));
        }
        let Some(organization) = &scope.organization else {
            return Err(BillingError::Unavailable(
                "the profile has no organization ID".to_owned(),
            ));
        };
        // The API takes the organization or the project, never both: sending
        // both is rejected with "field already set for oneof
        // project_identifier" (observed live, scw 2.68.0). The project is the
        // narrower scope, so it wins when the schema has it.
        let mut pairs: Vec<(&str, String)> = vec![("billing-period", period.to_owned())];
        if live.registry.has_property(key, "project-id") {
            pairs.push(Self::project(scope));
        } else {
            pairs.push(("organization-id", organization.as_str().to_owned()));
        }
        match self.call(scope, RO, key, &pairs).await {
            Ok(v) => {
                parse::consumption(&v, period).map_err(|e| BillingError::Failed(e.to_string()))
            }
            Err(CallError::NotFound) => {
                Err(BillingError::Failed("billing scope not found".to_owned()))
            }
            Err(CallError::Cloud(e))
                if matches!(
                    e.class,
                    FailureClass::Permission | FailureClass::Authentication
                ) =>
            {
                Err(BillingError::Permission(e.message))
            }
            Err(CallError::Cloud(e)) => Err(BillingError::Failed(e.to_string())),
        }
    }
}

// ---------------------------------------------------------------------------
// Delegation (design v2, section 8)
// ---------------------------------------------------------------------------

/// One discovered tool as the port describes it. Namespace, resource and
/// verb come from the server's `_meta`; a server that does not publish it
/// gets the split of the tool name, which the namespace-filtered session
/// then has to confirm before anything is called.
fn upstream_tool(tool: &ToolDescriptor, read_only: bool) -> UpstreamTool {
    let (namespace, resource, verb) = scwc_application::delegate::split_tool_name(&tool.name);
    let pick = |meta: &Option<String>, fallback: &str| {
        meta.as_deref()
            .filter(|m| !m.is_empty())
            .unwrap_or(fallback)
            .to_owned()
    };
    UpstreamTool {
        name: tool.name.clone(),
        namespace: pick(&tool.meta.namespace, namespace),
        resource: pick(&tool.meta.resource, resource),
        verb: pick(&tool.meta.verb, verb),
        description: sanitize(&tool.description),
        input_schema: tool.input_schema.clone(),
        read_only,
    }
}

/// Flat string arguments in the JSON types the discovered schema asks for.
fn typed_arguments(
    tool: &str,
    schema: &Value,
    arguments: &BTreeMap<String, String>,
) -> Result<serde_json::Map<String, Value>, CloudError> {
    let bad = |name: &str, what: &str| {
        CloudError::new(
            FailureClass::Configuration,
            format!("{tool}: argument {name:?} must be {what}"),
        )
    };
    let mut out = serde_json::Map::new();
    for (name, value) in arguments {
        let declared = schema
            .get("properties")
            .and_then(|p| p.get(name))
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str);
        let json = match declared {
            Some("string") | None => Value::String(value.clone()),
            Some("boolean") => match value.as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return Err(bad(name, "true or false")),
            },
            Some("integer") => value
                .parse::<i64>()
                .map(Value::from)
                .map_err(|_| bad(name, "an integer"))?,
            Some("number") => value
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .ok_or_else(|| bad(name, "a number"))?,
            Some(other) => {
                // INV-9: nothing is coerced into a shape that was not verified.
                return Err(CloudError::contract(format!(
                    "{tool}: argument {name:?} has schema type {other:?}, which delegation does not support"
                )));
            }
        };
        out.insert(name.clone(), json);
    }
    Ok(out)
}

impl ScalewayAdapter {
    /// Every tool of the installed server, with whether the read-only
    /// session has it. Listed once per profile and zone.
    async fn tool_catalog(&self, scope: &Scope) -> Result<Arc<Vec<UpstreamTool>>, CloudError> {
        let profile = self.profile(scope)?;
        let key = (scope.profile.clone(), scope.zone.clone());
        let mut guard = self.catalog.lock().await;
        if let Some(catalog) = guard.get(&key) {
            return Ok(catalog.clone());
        }
        let read_only = self.live(scope, SessionKind::ReadOnlyAll).await?;
        // Enumeration only: list, then close. No tool is called here, and
        // the session is not kept.
        let session = self
            .factory
            .open(profile, &scope.zone, SessionKind::Enumerate)
            .await
            .map_err(open_error)?;
        let listed = session.list_tools().await;
        session.close().await;
        let all = listed.map_err(|e| {
            CloudError::new(
                FailureClass::Contract,
                format!("tool discovery failed: {e}"),
            )
        })?;
        let mut tools: BTreeMap<String, UpstreamTool> = all
            .iter()
            .map(|t| {
                (
                    t.name.clone(),
                    upstream_tool(t, read_only.tools.contains_key(&t.name)),
                )
            })
            .collect();
        for t in read_only.tools.values() {
            tools
                .entry(t.name.clone())
                .or_insert_with(|| upstream_tool(t, true));
        }
        let catalog = Arc::new(tools.into_values().collect::<Vec<_>>());
        guard.insert(key, catalog.clone());
        Ok(catalog)
    }
}

#[async_trait]
impl UpstreamGateway for ScalewayAdapter {
    async fn list_tools(&self, scope: &Scope) -> Result<Vec<UpstreamTool>, CloudError> {
        Ok(self.tool_catalog(scope).await?.as_ref().clone())
    }

    async fn call(
        &self,
        scope: &Scope,
        tool: &str,
        arguments: &BTreeMap<String, String>,
        class: DelegationClass,
    ) -> Result<Value, CloudError> {
        let mutation = class.is_mutation();
        // A read can only run where the server registered no mutating
        // tool. A mutation only sees the namespace of its own tool.
        let kind = if mutation {
            let catalog = self.tool_catalog(scope).await?;
            let found = catalog.iter().find(|t| t.name == tool).ok_or_else(|| {
                CloudError::contract(format!(
                    "{}: tool was not discovered upstream",
                    sanitize(tool)
                ))
            })?;
            if !is_namespace_name(&found.namespace) {
                return Err(CloudError::contract(format!(
                    "{}: discovered namespace cannot be used as a session filter",
                    found.name
                )));
            }
            SessionKind::Delegation(found.namespace.clone())
        } else {
            SessionKind::ReadOnlyAll
        };
        let live = self.live(scope, kind.clone()).await?;
        let Some(descriptor) = live.tools.get(tool) else {
            return Err(CloudError::contract(format!(
                "{}: tool is not available in the {} session",
                sanitize(tool),
                kind.label()
            )));
        };
        // Nothing is sent unless it fits the schema this session discovered.
        let prepared = scwc_application::delegate::prepare_arguments(
            tool,
            &descriptor.input_schema,
            scope,
            arguments,
        )?;
        let args = typed_arguments(tool, &descriptor.input_schema, &prepared)?;
        let reply = match live
            .session
            .call_tool(tool, args, self.settings.api_timeout)
            .await
        {
            Ok(reply) => reply,
            Err(e) => {
                if matches!(e, SessionError::Transport(_) | SessionError::Timeout(_)) {
                    self.discard(scope, kind).await;
                }
                return Err(CloudError::new(
                    transport_class(&e, mutation),
                    format!("{tool}: {e}"),
                ));
            }
        };
        if reply.is_error {
            return Err(match parse::classify_tool_error(&reply.text) {
                ToolFailure::NotFound => CloudError::new(
                    FailureClass::Configuration,
                    format!("{tool}: {}", sanitize(&reply.text)),
                ),
                ToolFailure::Class(class) => {
                    CloudError::new(class, format!("{tool}: {}", sanitize(&reply.text)))
                }
            });
        }
        // The call succeeded. A result that is not JSON is still returned,
        // as text: a mutation must never be reported as failed after it ran.
        Ok(parse::payload(&reply, tool)
            .unwrap_or_else(|_| Value::String(sanitize(reply.text.trim()))))
    }
}
