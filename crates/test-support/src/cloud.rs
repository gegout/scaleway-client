//! A scriptable in-memory cloud. It implements every cloud port and can
//! fail, lose a response, or ignore a mutation at any step. Every call is
//! logged so tests can assert exact behaviour and the absence of calls.

use async_trait::async_trait;
use scwc_application::ports::*;
use scwc_domain::*;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Op {
    Capabilities,
    ValidateScope,
    Products,
    ListServers,
    GetServer,
    ListVolumes,
    GetVolume,
    ListSnapshots,
    GetSnapshot,
    ListIps,
    GetIp,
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
    Consumption,
}

impl Op {
    pub fn is_mutation(self) -> bool {
        matches!(
            self,
            Op::CreateServer
                | Op::StartServer
                | Op::StopServer
                | Op::DeleteServer
                | Op::AttachVolume
                | Op::DetachVolume
                | Op::DeleteVolume
                | Op::LabelVolume
                | Op::AllocateIp
                | Op::AttachIp
                | Op::DeleteIp
                | Op::CreateSnapshot
                | Op::CreateVolume
                | Op::DeleteSnapshot
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Return this error. Nothing happens remotely.
    Fail(FailureClass, String),
    /// The mutation happens, but the caller gets an ambiguous error.
    LostResponse,
    /// The mutation happens, then this error is returned.
    HappensThenFails(FailureClass, String),
    /// The call returns success, but nothing changes remotely.
    Ignored,
}

#[derive(Debug, Clone)]
struct Script {
    op: Op,
    /// Only for this commercial type (create) or resource ID.
    matching: Option<String>,
    effect: Effect,
    remaining: u32,
}

#[derive(Debug, Clone)]
struct Server {
    name: String,
    tags: Vec<String>,
    commercial_type: String,
    state: ServerState,
    volumes: Vec<String>,
    ips: Vec<String>,
    polls_to_running: u32,
}

#[derive(Debug, Clone)]
struct Volume {
    name: String,
    tags: Vec<String>,
    attached: Option<String>,
    parent_snapshot: Option<String>,
}

#[derive(Debug, Clone)]
struct Ip {
    address: Ipv4Addr,
    tags: Vec<String>,
    attached: Option<String>,
}

#[derive(Debug, Clone)]
struct Snapshot {
    name: String,
    tags: Vec<String>,
    status: String,
    parent_volume: Option<String>,
    polls_to_available: u32,
}

struct State {
    servers: BTreeMap<String, Server>,
    volumes: BTreeMap<String, Volume>,
    ips: BTreeMap<String, Ip>,
    snapshots: BTreeMap<String, Snapshot>,
    scripts: Vec<Script>,
    calls: Vec<(Op, String)>,
    next: u32,
    products: BTreeMap<String, ProductInfo>,
    /// Server types with their size, for selection by requirement.
    catalog: Vec<ProductSpec>,
    missing_ops: BTreeSet<LogicalOp>,
    marker_support: MarkerSupport,
    billing: Result<ConsumptionReport, BillingError>,
    boot_polls: u32,
    never_running: bool,
    attach_on_allocate: bool,
    snapshots_fail: bool,
    project_accessible: bool,
    organization_matches: Option<bool>,
}

pub struct FakeCloud {
    state: Mutex<State>,
}

fn cloud_err(class: FailureClass, message: &str) -> CloudError {
    CloudError::new(class, message)
}

impl Default for FakeCloud {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeCloud {
    pub fn new() -> Self {
        let product = |gpu: u32| ProductInfo {
            availability: Availability::Available,
            hourly_rate: None,
            architecture: Some("x86_64".to_owned()),
            gpu_count: Some(gpu),
        };
        let products = BTreeMap::from([
            ("L40S-1-48G".to_owned(), product(1)),
            ("L40S-2-48G".to_owned(), product(2)),
            ("H100-1-80G".to_owned(), product(1)),
            ("GP1-XS".to_owned(), product(0)),
        ]);
        Self {
            state: Mutex::new(State {
                servers: BTreeMap::new(),
                volumes: BTreeMap::new(),
                ips: BTreeMap::new(),
                snapshots: BTreeMap::new(),
                scripts: Vec::new(),
                calls: Vec::new(),
                next: 0,
                products,
                catalog: Vec::new(),
                missing_ops: BTreeSet::new(),
                marker_support: MarkerSupport {
                    server_tags: true,
                    ip_tags: true,
                    volume_tags: false,
                    snapshot_tags: true,
                },
                billing: Err(BillingError::Unavailable(
                    "fake upstream exposes no billing tool".to_owned(),
                )),
                boot_polls: 2,
                never_running: false,
                attach_on_allocate: true,
                snapshots_fail: false,
                project_accessible: true,
                organization_matches: Some(true),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // --- scripting -----------------------------------------------------------

    /// Apply `effect` to the next `times` calls of `op` (all when `times`
    /// is `u32::MAX`), optionally only for one commercial type or ID.
    pub fn script(&self, op: Op, matching: Option<&str>, effect: Effect, times: u32) {
        self.lock().scripts.push(Script {
            op,
            matching: matching.map(str::to_owned),
            effect,
            remaining: times,
        });
    }

    pub fn fail(&self, op: Op, class: FailureClass, message: &str) {
        self.script(op, None, Effect::Fail(class, message.to_owned()), 1);
    }

    /// Offer a server type in the catalog (and in the product table).
    pub fn offer(
        &self,
        commercial_type: &str,
        architecture: &str,
        vcpus: u32,
        ram_gb: u64,
        eur_cents_per_hour: i64,
        availability: Availability,
    ) {
        let rate = Money::new(
            rust_decimal::Decimal::new(eur_cents_per_hour, 2),
            Currency::new("EUR").unwrap_or_else(|_| unreachable!()),
            TaxTreatment::Excluded,
        )
        .ok();
        let mut s = self.lock();
        s.products.insert(
            commercial_type.to_owned(),
            ProductInfo {
                availability,
                hourly_rate: rate.clone(),
                architecture: Some(architecture.to_owned()),
                gpu_count: Some(0),
            },
        );
        if let Ok(ct) = CommercialType::new(commercial_type.to_owned()) {
            s.catalog.retain(|p| p.commercial_type != ct);
            s.catalog.push(ProductSpec {
                commercial_type: ct,
                architecture: Some(architecture.to_owned()),
                vcpus: Some(vcpus),
                ram_bytes: Some(ram_gb * 1024 * 1024 * 1024),
                gpu_count: Some(0),
                availability,
                hourly_rate: rate,
            });
        }
    }

    pub fn out_of_stock(&self, commercial_type: &str) {
        self.script(
            Op::CreateServer,
            Some(commercial_type),
            Effect::Fail(
                FailureClass::Capacity,
                format!("resource {commercial_type} is out of stock"),
            ),
            u32::MAX,
        );
    }

    pub fn clear_scripts(&self) {
        self.lock().scripts.clear();
    }

    pub fn set_never_running(&self, v: bool) {
        self.lock().never_running = v;
    }

    /// Whether IP allocation can attach to a server in the same call.
    pub fn set_attach_on_allocate(&self, v: bool) {
        self.lock().attach_on_allocate = v;
    }

    /// New snapshots end in the provider's `error` status.
    pub fn set_snapshots_fail(&self, v: bool) {
        self.lock().snapshots_fail = v;
    }

    pub fn set_marker_support(&self, m: MarkerSupport) {
        self.lock().marker_support = m;
    }

    pub fn set_missing_ops(&self, ops: &[LogicalOp]) {
        self.lock().missing_ops = ops.iter().copied().collect();
    }

    pub fn set_billing(&self, billing: Result<ConsumptionReport, BillingError>) {
        self.lock().billing = billing;
    }

    pub fn set_product(&self, commercial_type: &str, info: Option<ProductInfo>) {
        let mut s = self.lock();
        match info {
            Some(i) => {
                s.products.insert(commercial_type.to_owned(), i);
            }
            None => {
                s.products.remove(commercial_type);
            }
        }
    }

    pub fn set_scope(&self, project_accessible: bool, organization_matches: Option<bool>) {
        let mut s = self.lock();
        s.project_accessible = project_accessible;
        s.organization_matches = organization_matches;
    }

    // --- seeding and inspection ------------------------------------------------

    pub fn add_snapshot(&self, id: &str) {
        self.lock().snapshots.insert(
            id.to_owned(),
            Snapshot {
                name: "golden".to_owned(),
                tags: Vec::new(),
                status: "available".to_owned(),
                parent_volume: None,
                polls_to_available: 0,
            },
        );
    }

    pub fn add_volume(&self, id: &str, name: &str) {
        self.lock().volumes.insert(
            id.to_owned(),
            Volume {
                name: name.to_owned(),
                tags: Vec::new(),
                attached: None,
                parent_snapshot: None,
            },
        );
    }

    /// A server that scaleway-client did not create.
    pub fn add_foreign_server(&self, id: &str, name: &str, tags: &[&str], running: bool) {
        self.lock().servers.insert(
            id.to_owned(),
            Server {
                name: name.to_owned(),
                tags: tags.iter().map(|t| (*t).to_owned()).collect(),
                commercial_type: "GP1-XS".to_owned(),
                state: if running {
                    ServerState::Running
                } else {
                    ServerState::Stopped
                },
                volumes: Vec::new(),
                ips: Vec::new(),
                polls_to_running: 0,
            },
        );
    }

    pub fn add_ip(&self, id: &str, tags: &[&str]) {
        let mut s = self.lock();
        let n = s.ips.len() as u8;
        s.ips.insert(
            id.to_owned(),
            Ip {
                address: Ipv4Addr::new(51, 15, 9, n.wrapping_add(1)),
                tags: tags.iter().map(|t| (*t).to_owned()).collect(),
                attached: None,
            },
        );
    }

    pub fn rename_server(&self, id: &str, name: &str, tags: &[&str]) {
        if let Some(s) = self.lock().servers.get_mut(id) {
            s.name = name.to_owned();
            s.tags = tags.iter().map(|t| (*t).to_owned()).collect();
        }
    }

    pub fn set_server_state(&self, id: &str, state: ServerState) {
        if let Some(s) = self.lock().servers.get_mut(id) {
            s.state = state;
        }
    }

    pub fn remove_server(&self, id: &str) {
        let mut s = self.lock();
        s.servers.remove(id);
        for v in s.volumes.values_mut() {
            if v.attached.as_deref() == Some(id) {
                v.attached = None;
            }
        }
        for ip in s.ips.values_mut() {
            if ip.attached.as_deref() == Some(id) {
                ip.attached = None;
            }
        }
    }

    pub fn remove_snapshot(&self, id: &str) {
        self.lock().snapshots.remove(id);
    }

    pub fn server_ids(&self) -> Vec<String> {
        self.lock().servers.keys().cloned().collect()
    }
    pub fn volume_ids(&self) -> Vec<String> {
        self.lock().volumes.keys().cloned().collect()
    }
    pub fn ip_ids(&self) -> Vec<String> {
        self.lock().ips.keys().cloned().collect()
    }
    pub fn snapshot_ids(&self) -> Vec<String> {
        self.lock().snapshots.keys().cloned().collect()
    }
    pub fn snapshot_exists(&self, id: &str) -> bool {
        self.lock().snapshots.contains_key(id)
    }
    pub fn volume_attached_to(&self, id: &str) -> Option<String> {
        self.lock().volumes.get(id).and_then(|v| v.attached.clone())
    }
    pub fn server_type(&self, id: &str) -> Option<String> {
        self.lock()
            .servers
            .get(id)
            .map(|s| s.commercial_type.clone())
    }
    pub fn server_running(&self, id: &str) -> bool {
        self.lock()
            .servers
            .get(id)
            .is_some_and(|s| s.state == ServerState::Running)
    }

    pub fn calls(&self) -> Vec<(Op, String)> {
        self.lock().calls.clone()
    }
    pub fn mutations(&self) -> Vec<(Op, String)> {
        self.calls()
            .into_iter()
            .filter(|(op, _)| op.is_mutation())
            .collect()
    }
    pub fn count(&self, op: Op) -> usize {
        self.calls().iter().filter(|(o, _)| *o == op).count()
    }
    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }

    // --- internals -------------------------------------------------------------

    fn id(s: &mut State, prefix: &str) -> String {
        s.next += 1;
        format!("{prefix}-{:04}", s.next)
    }

    /// Log the call and pop a matching scripted effect.
    fn enter(s: &mut State, op: Op, target: &str) -> Option<Effect> {
        s.calls.push((op, target.to_owned()));
        let idx = s.scripts.iter().position(|sc| {
            sc.op == op && sc.remaining > 0 && sc.matching.as_deref().is_none_or(|m| m == target)
        })?;
        let script = &mut s.scripts[idx];
        if script.remaining != u32::MAX {
            script.remaining -= 1;
        }
        Some(script.effect.clone())
    }

    /// For reads: only `Fail` makes sense.
    fn read_gate(s: &mut State, op: Op, target: &str) -> Result<(), CloudError> {
        match Self::enter(s, op, target) {
            Some(Effect::Fail(class, msg)) | Some(Effect::HappensThenFails(class, msg)) => {
                Err(CloudError::new(class, msg))
            }
            Some(Effect::LostResponse) => {
                Err(CloudError::new(FailureClass::Timeout, "read timed out"))
            }
            _ => Ok(()),
        }
    }

    /// For mutations: decide whether the effect happens and what is returned.
    /// Returns `(apply, result_after)`.
    fn mutation_gate(s: &mut State, op: Op, target: &str) -> (bool, Result<(), CloudError>) {
        match Self::enter(s, op, target) {
            None => (true, Ok(())),
            Some(Effect::Fail(class, msg)) => (false, Err(CloudError::new(class, msg))),
            Some(Effect::LostResponse) => (
                true,
                Err(CloudError::new(
                    FailureClass::Ambiguous,
                    "transport closed before the response arrived",
                )),
            ),
            Some(Effect::HappensThenFails(class, msg)) => (true, Err(CloudError::new(class, msg))),
            Some(Effect::Ignored) => (false, Ok(())),
        }
    }

    fn server_obs(s: &State, id: &str, srv: &Server) -> Result<ServerObservation, CloudError> {
        let bad = |e: IdError| CloudError::contract(e.to_string());
        Ok(ServerObservation {
            id: InstanceId::new(id).map_err(bad)?,
            name: srv.name.clone(),
            state: srv.state.clone(),
            commercial_type: srv.commercial_type.clone(),
            tags: srv.tags.clone(),
            volumes: srv
                .volumes
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    Ok(AttachedVolume {
                        id: VolumeId::new(v.clone()).map_err(bad)?,
                        boot: i == 0,
                        volume_type: Some("sbs_volume".to_owned()),
                    })
                })
                .collect::<Result<_, CloudError>>()?,
            public_ips: srv
                .ips
                .iter()
                .map(|i| {
                    Ok(AttachedIp {
                        id: PublicIpId::new(i.clone()).map_err(bad)?,
                        address: s.ips.get(i).map(|ip| ip.address.to_string()),
                    })
                })
                .collect::<Result<_, CloudError>>()?,
        })
    }

    fn volume_obs(id: &str, v: &Volume) -> Result<VolumeObservation, CloudError> {
        let bad = |e: IdError| CloudError::contract(e.to_string());
        Ok(VolumeObservation {
            id: VolumeId::new(id).map_err(bad)?,
            name: v.name.clone(),
            tags: v.tags.clone(),
            size_bytes: Some(100_000_000_000),
            volume_type: Some("sbs_volume".to_owned()),
            status: if v.attached.is_some() {
                "in_use"
            } else {
                "available"
            }
            .to_owned(),
            attached_server: v
                .attached
                .as_ref()
                .map(|s| InstanceId::new(s.clone()).map_err(bad))
                .transpose()?,
            parent_snapshot: v
                .parent_snapshot
                .as_ref()
                .map(|s| SnapshotId::new(s.clone()).map_err(bad))
                .transpose()?,
        })
    }

    fn ip_obs(id: &str, ip: &Ip) -> Result<IpObservation, CloudError> {
        let bad = |e: IdError| CloudError::contract(e.to_string());
        Ok(IpObservation {
            id: PublicIpId::new(id).map_err(bad)?,
            address: Some(ip.address),
            tags: ip.tags.clone(),
            attached_server: ip
                .attached
                .as_ref()
                .map(|s| InstanceId::new(s.clone()).map_err(bad))
                .transpose()?,
        })
    }

    fn snapshot_obs(id: &str, sn: &Snapshot) -> Result<SnapshotObservation, CloudError> {
        let bad = |e: IdError| CloudError::contract(e.to_string());
        Ok(SnapshotObservation {
            id: SnapshotId::new(id).map_err(bad)?,
            name: sn.name.clone(),
            tags: sn.tags.clone(),
            size_bytes: Some(100_000_000_000),
            status: sn.status.clone(),
            parent_volume: sn
                .parent_volume
                .as_ref()
                .map(|v| VolumeId::new(v.clone()).map_err(bad))
                .transpose()?,
            storage_class: Some("sbs".to_owned()),
        })
    }
}

#[async_trait]
impl CapabilityProbe for FakeCloud {
    async fn capabilities(&self, _scope: &Scope) -> Result<CapabilityReport, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::Capabilities, "")?;
        let operations = LogicalOp::ALL
            .iter()
            .map(|op| OpCapability {
                op: *op,
                group: op.group().to_owned(),
                status: if s.missing_ops.contains(op) {
                    OpStatus::Missing {
                        reason: "tool not discovered".to_owned(),
                    }
                } else {
                    OpStatus::Supported {
                        tool: format!("fake_{}", op.name()),
                    }
                },
            })
            .collect();
        Ok(CapabilityReport {
            scw_path: "/fake/scw".to_owned(),
            scw_version: Some("fake".to_owned()),
            protocol_revision: Some("fake".to_owned()),
            server_name: Some("fake-cloud".to_owned()),
            tools_discovered: LogicalOp::ALL.len() - s.missing_ops.len(),
            resources_discovered: 0,
            resource_templates_discovered: 0,
            schema_hash: "fake".to_owned(),
            operations,
            marker_support: s.marker_support,
            notes: vec!["in-memory fake, not an upstream server".to_owned()],
        })
    }
}

#[async_trait]
impl CloudInventory for FakeCloud {
    async fn validate_scope(&self, _scope: &Scope) -> Result<ScopeValidation, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::ValidateScope, "")?;
        Ok(ScopeValidation {
            project_accessible: s.project_accessible,
            organization_matches: s.organization_matches,
            detail: "fake".to_owned(),
        })
    }

    async fn list_servers(&self, _scope: &Scope) -> Result<Vec<ServerObservation>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::ListServers, "")?;
        s.servers
            .iter()
            .map(|(id, srv)| Self::server_obs(&s, id, srv))
            .collect()
    }

    async fn get_server(
        &self,
        _scope: &Scope,
        id: &InstanceId,
    ) -> Result<Option<ServerObservation>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::GetServer, id.as_str())?;
        let never = s.never_running;
        if let Some(srv) = s.servers.get_mut(id.as_str()) {
            match srv.state {
                ServerState::Starting if !never => {
                    if srv.polls_to_running == 0 {
                        srv.state = ServerState::Running;
                    } else {
                        srv.polls_to_running -= 1;
                    }
                }
                ServerState::Stopping => srv.state = ServerState::Stopped,
                _ => {}
            }
        }
        match s.servers.get(id.as_str()) {
            Some(srv) => Self::server_obs(&s, id.as_str(), srv).map(Some),
            None => Ok(None),
        }
    }

    async fn list_volumes(&self, _scope: &Scope) -> Result<Vec<VolumeObservation>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::ListVolumes, "")?;
        s.volumes
            .iter()
            .map(|(id, v)| Self::volume_obs(id, v))
            .collect()
    }

    async fn get_volume(
        &self,
        _scope: &Scope,
        id: &VolumeId,
    ) -> Result<Option<VolumeObservation>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::GetVolume, id.as_str())?;
        s.volumes
            .get(id.as_str())
            .map(|v| Self::volume_obs(id.as_str(), v))
            .transpose()
    }

    async fn list_snapshots(&self, _scope: &Scope) -> Result<Vec<SnapshotObservation>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::ListSnapshots, "")?;
        s.snapshots
            .iter()
            .map(|(id, sn)| Self::snapshot_obs(id, sn))
            .collect()
    }

    async fn get_snapshot(
        &self,
        _scope: &Scope,
        id: &SnapshotId,
    ) -> Result<Option<SnapshotObservation>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::GetSnapshot, id.as_str())?;
        let fail = s.snapshots_fail;
        if let Some(sn) = s.snapshots.get_mut(id.as_str())
            && sn.status == "creating"
        {
            if sn.polls_to_available == 0 {
                sn.status = if fail { "error" } else { "available" }.to_owned();
            } else {
                sn.polls_to_available -= 1;
            }
        }
        s.snapshots
            .get(id.as_str())
            .map(|sn| Self::snapshot_obs(id.as_str(), sn))
            .transpose()
    }

    async fn list_ips(&self, _scope: &Scope) -> Result<Vec<IpObservation>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::ListIps, "")?;
        s.ips.iter().map(|(id, ip)| Self::ip_obs(id, ip)).collect()
    }

    async fn get_ip(
        &self,
        _scope: &Scope,
        id: &PublicIpId,
    ) -> Result<Option<IpObservation>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::GetIp, id.as_str())?;
        s.ips
            .get(id.as_str())
            .map(|ip| Self::ip_obs(id.as_str(), ip))
            .transpose()
    }

    async fn products(
        &self,
        _scope: &Scope,
        types: &[CommercialType],
    ) -> Result<BTreeMap<CommercialType, ProductInfo>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::Products, "")?;
        Ok(types
            .iter()
            .filter_map(|t| s.products.get(t.as_str()).map(|p| (t.clone(), p.clone())))
            .collect())
    }

    async fn product_catalog(&self, _scope: &Scope) -> Result<Vec<ProductSpec>, CloudError> {
        let mut s = self.lock();
        Self::read_gate(&mut s, Op::Products, "")?;
        Ok(s.catalog.clone())
    }
}

#[async_trait]
impl CloudProvisioner for FakeCloud {
    async fn create_server(
        &self,
        _scope: &Scope,
        req: &CreateServerRequest,
    ) -> Result<ServerObservation, CloudError> {
        let mut s = self.lock();
        let (apply, result) =
            Self::mutation_gate(&mut s, Op::CreateServer, req.commercial_type.as_str());
        if !apply {
            result?;
            return Err(cloud_err(FailureClass::Ambiguous, "create was ignored"));
        }
        let parent = match &req.boot {
            BaseSource::Snapshot(id) => {
                if !s.snapshots.contains_key(id.as_str()) {
                    return Err(cloud_err(FailureClass::Configuration, "snapshot not found"));
                }
                Some(id.as_str().to_owned())
            }
            BaseSource::Image(_) => None,
        };
        let sid = Self::id(&mut s, "srv");
        let vid = Self::id(&mut s, "vol");
        let support = s.marker_support;
        s.volumes.insert(
            vid.clone(),
            Volume {
                // Generated boot volumes carry no marker.
                name: "boot-volume".to_owned(),
                tags: Vec::new(),
                attached: Some(sid.clone()),
                parent_snapshot: parent,
            },
        );
        let boot_polls = s.boot_polls;
        s.servers.insert(
            sid.clone(),
            Server {
                name: req.name.clone(),
                tags: if support.server_tags {
                    req.tags.clone()
                } else {
                    Vec::new()
                },
                commercial_type: req.commercial_type.as_str().to_owned(),
                state: ServerState::Stopped,
                volumes: vec![vid],
                ips: Vec::new(),
                polls_to_running: boot_polls,
            },
        );
        result?;
        let srv = s.servers.get(&sid).cloned();
        match srv {
            Some(srv) => Self::server_obs(&s, &sid, &srv),
            None => Err(cloud_err(FailureClass::Ambiguous, "server vanished")),
        }
    }

    async fn start_server(&self, _scope: &Scope, id: &InstanceId) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::StartServer, id.as_str());
        if apply {
            let polls = s.boot_polls;
            match s.servers.get_mut(id.as_str()) {
                Some(srv) => {
                    srv.state = ServerState::Starting;
                    srv.polls_to_running = polls;
                }
                None => return Err(cloud_err(FailureClass::Configuration, "server not found")),
            }
        }
        result
    }

    async fn stop_server(&self, _scope: &Scope, id: &InstanceId) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::StopServer, id.as_str());
        if apply && let Some(srv) = s.servers.get_mut(id.as_str()) {
            srv.state = ServerState::Stopping;
        }
        result
    }

    async fn delete_server(&self, _scope: &Scope, id: &InstanceId) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::DeleteServer, id.as_str());
        if apply {
            let stopped = s.servers.get(id.as_str()).map(|srv| srv.state.is_stopped());
            match stopped {
                Some(false) => {
                    return Err(cloud_err(
                        FailureClass::Configuration,
                        "server must be stopped before deletion",
                    ));
                }
                Some(true) => {
                    drop(s);
                    self.remove_server(id.as_str());
                    return result;
                }
                None => {}
            }
        }
        result
    }

    async fn attach_volume(
        &self,
        _scope: &Scope,
        server: &InstanceId,
        volume: &VolumeId,
    ) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::AttachVolume, volume.as_str());
        if apply {
            if !s.servers.contains_key(server.as_str()) {
                return Err(cloud_err(FailureClass::Configuration, "server not found"));
            }
            match s.volumes.get_mut(volume.as_str()) {
                Some(v) if v.attached.is_none() => v.attached = Some(server.as_str().to_owned()),
                Some(_) => {
                    return Err(cloud_err(
                        FailureClass::Configuration,
                        "volume already attached",
                    ));
                }
                None => return Err(cloud_err(FailureClass::Configuration, "volume not found")),
            }
            if let Some(srv) = s.servers.get_mut(server.as_str()) {
                srv.volumes.push(volume.as_str().to_owned());
            }
        }
        result
    }

    async fn detach_volume(
        &self,
        _scope: &Scope,
        server: &InstanceId,
        volume: &VolumeId,
    ) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::DetachVolume, volume.as_str());
        if apply {
            if let Some(v) = s.volumes.get_mut(volume.as_str()) {
                v.attached = None;
            }
            if let Some(srv) = s.servers.get_mut(server.as_str()) {
                srv.volumes.retain(|v| v != volume.as_str());
            }
        }
        result
    }

    async fn delete_volume(&self, _scope: &Scope, id: &VolumeId) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::DeleteVolume, id.as_str());
        if apply {
            if s.volumes
                .get(id.as_str())
                .is_some_and(|v| v.attached.is_some())
            {
                return Err(cloud_err(FailureClass::Configuration, "volume is attached"));
            }
            s.volumes.remove(id.as_str());
        }
        result
    }

    async fn label_volume(
        &self,
        _scope: &Scope,
        id: &VolumeId,
        name: &str,
    ) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::LabelVolume, id.as_str());
        if apply {
            match s.volumes.get_mut(id.as_str()) {
                Some(v) => v.name = name.to_owned(),
                None => return Err(cloud_err(FailureClass::Configuration, "volume not found")),
            }
        }
        result
    }

    async fn allocate_ip(
        &self,
        _scope: &Scope,
        tags: &[String],
        attach_to: Option<&InstanceId>,
    ) -> Result<IpObservation, CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::AllocateIp, "");
        if !apply {
            result?;
            return Err(cloud_err(FailureClass::Ambiguous, "allocation was ignored"));
        }
        let id = Self::id(&mut s, "ip");
        let n = s.next as u8;
        let support = s.marker_support;
        let attach = attach_to
            .filter(|_| s.attach_on_allocate)
            .map(|a| a.as_str().to_owned())
            .filter(|a| s.servers.contains_key(a));
        let ip = Ip {
            address: Ipv4Addr::new(51, 15, 0, n),
            tags: if support.ip_tags {
                tags.to_vec()
            } else {
                Vec::new()
            },
            attached: attach.clone(),
        };
        s.ips.insert(id.clone(), ip.clone());
        if let Some(server) = attach
            && let Some(srv) = s.servers.get_mut(&server)
        {
            srv.ips.push(id.clone());
        }
        result?;
        Self::ip_obs(&id, &ip)
    }

    async fn attach_ip(
        &self,
        _scope: &Scope,
        ip: &PublicIpId,
        server: &InstanceId,
    ) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::AttachIp, ip.as_str());
        if apply {
            if !s.servers.contains_key(server.as_str()) {
                return Err(cloud_err(FailureClass::Configuration, "server not found"));
            }
            match s.ips.get_mut(ip.as_str()) {
                Some(i) => i.attached = Some(server.as_str().to_owned()),
                None => return Err(cloud_err(FailureClass::Configuration, "ip not found")),
            }
            if let Some(srv) = s.servers.get_mut(server.as_str()) {
                srv.ips.push(ip.as_str().to_owned());
            }
        }
        result
    }

    async fn delete_ip(&self, _scope: &Scope, id: &PublicIpId) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::DeleteIp, id.as_str());
        if apply {
            s.ips.remove(id.as_str());
            for srv in s.servers.values_mut() {
                srv.ips.retain(|i| i != id.as_str());
            }
        }
        result
    }
}

#[async_trait]
impl ArtifactStore for FakeCloud {
    async fn create_snapshot(
        &self,
        _scope: &Scope,
        volume: &VolumeId,
        name: &str,
        tags: &[String],
    ) -> Result<SnapshotObservation, CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::CreateSnapshot, volume.as_str());
        if !apply {
            result?;
            return Err(cloud_err(
                FailureClass::Ambiguous,
                "snapshot creation was ignored",
            ));
        }
        if !s.volumes.contains_key(volume.as_str()) {
            return Err(cloud_err(FailureClass::Configuration, "volume not found"));
        }
        let id = Self::id(&mut s, "snap");
        let sn = Snapshot {
            name: name.to_owned(),
            tags: tags.to_vec(),
            status: "creating".to_owned(),
            parent_volume: Some(volume.as_str().to_owned()),
            polls_to_available: 1,
        };
        s.snapshots.insert(id.clone(), sn.clone());
        result?;
        Self::snapshot_obs(&id, &sn)
    }

    async fn create_volume_from_snapshot(
        &self,
        _scope: &Scope,
        snapshot: &SnapshotId,
        name: &str,
        tags: &[String],
    ) -> Result<VolumeObservation, CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::CreateVolume, snapshot.as_str());
        if !apply {
            result?;
            return Err(cloud_err(
                FailureClass::Ambiguous,
                "volume creation was ignored",
            ));
        }
        if !s.snapshots.contains_key(snapshot.as_str()) {
            return Err(cloud_err(FailureClass::Configuration, "snapshot not found"));
        }
        let id = Self::id(&mut s, "vol");
        let v = Volume {
            name: name.to_owned(),
            tags: tags.to_vec(),
            attached: None,
            parent_snapshot: Some(snapshot.as_str().to_owned()),
        };
        s.volumes.insert(id.clone(), v.clone());
        result?;
        Self::volume_obs(&id, &v)
    }
}

#[async_trait]
impl SnapshotDeleter for FakeCloud {
    async fn delete_snapshot(&self, _scope: &Scope, id: &SnapshotId) -> Result<(), CloudError> {
        let mut s = self.lock();
        let (apply, result) = Self::mutation_gate(&mut s, Op::DeleteSnapshot, id.as_str());
        if apply {
            s.snapshots.remove(id.as_str());
        }
        result
    }
}

#[async_trait]
impl BillingReader for FakeCloud {
    async fn consumption(
        &self,
        _scope: &Scope,
        period: &str,
    ) -> Result<ConsumptionReport, BillingError> {
        let mut s = self.lock();
        s.calls.push((Op::Consumption, period.to_owned()));
        s.billing.clone()
    }
}
