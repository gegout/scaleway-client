//! A ready-made set of ports wired to fakes, plus the reference
//! environment, for integration tests.

use crate::cloud::FakeCloud;
use crate::fakes::*;
use scwc_adapters_local::SqliteStore;
use scwc_application::config::{EnvironmentManifest, Profile};
use scwc_application::lifecycle::Lifecycle;
use scwc_application::ports::*;
use scwc_domain::*;
use std::sync::Arc;

pub const NEMOTRON_SNAPSHOT: &str = "1b552e81-401d-4c15-b0b2-3c89e2d46c28";
pub const NEMOTRON_MODEL: &str = "nemotron-3-nano-30b-a3b-q4-k-m";
pub const API_KEY_REF: &str = "keyring:scaleway-client/nemotron-api-key";
pub const API_KEY_VALUE: &str = "tok-nemotron-SECRET-9f8e7d";
pub const LICENSE_REF: &str = "keyring:scaleway-client/license";
pub const LICENSE_VALUE: &str = "lic-SECRET-41c2";
pub const NEMOTRON_MANIFEST: &str = include_str!("../../../environments/nemotron.example.toml");

pub struct Harness {
    pub cloud: Arc<FakeCloud>,
    pub clock: Arc<FakeClock>,
    pub store: Arc<FaultyStore>,
    pub inference: Arc<FakeInference>,
    pub guest: Arc<FakeGuest>,
    pub progress: Arc<RecordingProgress>,
    /// The fake upstream MCP server behind `ports.upstream` (delegation).
    pub upstream: crate::upstream::FakeUpstream,
    pub upstream_factory: Arc<crate::upstream::FakeFactory>,
    pub ports: Ports,
    pub lifecycle: Lifecycle,
    pub profile: Profile,
}

pub fn profile() -> Profile {
    // Fixed test values; IDs are validated strings.
    #[allow(clippy::expect_used)]
    Profile {
        name: ProfileName::new("default").expect("valid"),
        organization: OrganizationId::new("11111111-1111-1111-1111-111111111111").expect("valid"),
        project: ProjectId::new("22222222-2222-2222-2222-222222222222").expect("valid"),
        zone: Zone::new("fr-par-2").expect("valid"),
        access_key_ref: "keyring:scaleway-client/default-access-key".to_owned(),
        secret_key_ref: "keyring:scaleway-client/default-secret-key".to_owned(),
        scw_path: "/fake/scw".to_owned(),
    }
}

/// The Nemotron reference environment, parsed from the shipped example.
#[allow(clippy::expect_used)]
pub fn nemotron() -> EnvironmentRevision {
    let manifest: EnvironmentManifest =
        scwc_adapters_local::config::parse_manifest(NEMOTRON_MANIFEST, "nemotron.example.toml")
            .expect("example manifest parses");
    manifest
        .to_revision(1, &CostPolicy::default())
        .expect("example manifest is valid")
}

impl Default for Harness {
    fn default() -> Self {
        Self::new()
    }
}

impl Harness {
    #[allow(clippy::expect_used)]
    pub fn new() -> Self {
        Self::with_installers(Arc::new(StaticInstallers::default()))
    }

    #[allow(clippy::expect_used)]
    pub fn with_installers(installers: Arc<dyn InstallerRegistry>) -> Self {
        let cloud = Arc::new(FakeCloud::new());
        cloud.add_snapshot(NEMOTRON_SNAPSHOT);
        let clock = Arc::new(FakeClock::new(1_797_066_600));
        let sqlite = SqliteStore::in_memory(clock.clone()).expect("in-memory store");
        let store = Arc::new(FaultyStore::new(sqlite.clone()));
        let inference = Arc::new(FakeInference::healthy(NEMOTRON_MODEL));
        let guest = Arc::new(FakeGuest::default());
        let progress = Arc::new(RecordingProgress::default());
        // Delegation goes through the real adapter over the in-process
        // fake server, so session filters are exercised too.
        let upstream = crate::upstream::FakeUpstream::with_delegation_tools();
        let upstream_factory = Arc::new(crate::upstream::FakeFactory::new(upstream.clone()));
        let gateway = {
            let p = profile();
            Arc::new(scwc_adapters_scaleway::ScalewayAdapter::new(
                upstream_factory.clone(),
                std::collections::BTreeMap::from([(p.name.clone(), p)]),
                scwc_adapters_scaleway::UpstreamSettings::default(),
            ))
        };
        let ports = Ports {
            capabilities: cloud.clone(),
            inventory: cloud.clone(),
            provisioner: cloud.clone(),
            artifacts: cloud.clone(),
            snapshot_deleter: cloud.clone(),
            upstream: gateway,
            billing: cloud.clone(),
            guest: guest.clone(),
            installers,
            inference: inference.clone(),
            credentials: Arc::new(
                FakeCredentials::default()
                    .with(API_KEY_REF, API_KEY_VALUE)
                    .with(LICENSE_REF, LICENSE_VALUE),
            ),
            catalog: store.clone(),
            journal: store.clone(),
            locks: Arc::new(sqlite),
            clock: clock.clone(),
            progress: progress.clone(),
            manifests: Arc::new(scwc_adapters_local::LocalManifestIo),
            estimates: Arc::new(crate::fakes::MemoryEstimates::default()),
        };
        let lifecycle = Lifecycle::new(ports.clone(), Timeouts::spec_defaults(), 3600);
        Self {
            cloud,
            clock,
            store,
            inference,
            guest,
            progress,
            upstream,
            upstream_factory,
            ports,
            lifecycle,
            profile: profile(),
        }
    }

    pub fn scope(&self) -> Scope {
        self.profile.scope()
    }

    /// Register the reference environment and return it.
    #[allow(clippy::expect_used)]
    pub async fn register_nemotron(&self) -> EnvironmentRevision {
        let env = nemotron();
        self.ports
            .catalog
            .put_environment(&env)
            .await
            .expect("environment registers");
        env
    }

    /// Servers, volumes and IPs left in the fake cloud.
    pub fn billable_left(&self) -> usize {
        self.cloud.server_ids().len() + self.cloud.volume_ids().len() + self.cloud.ip_ids().len()
    }
}

/// A build environment: base image, the scripted recipe, an SSH section.
#[allow(clippy::expect_used)]
pub fn build_env() -> EnvironmentRevision {
    let mut env = nemotron();
    env.id = EnvironmentId::new("builder").expect("valid");
    env.base = BaseSource::Image("ubuntu_noble".to_owned());
    env.candidates.truncate(1);
    env.candidates[0].commercial_type = CommercialType::new("GP1-XS").expect("valid");
    env.chat = None;
    env.endpoints.clear();
    env.health = HealthSpec::default();
    env.installer = Some(InstallerRef {
        recipe: "fake-recipe".to_owned(),
        version: "1".to_owned(),
        params: Default::default(),
    });
    env.ssh = Some(SshSpec {
        user: "ubuntu".to_owned(),
        port: 22,
        key_ref: "/keys/id_ed25519".to_owned(),
        pinned_host_key: None,
    });
    env.secret_refs
        .insert("license".to_owned(), LICENSE_REF.to_owned());
    env
}

/// A validated configuration with the test profile.
pub fn test_config() -> scwc_application::config::AppConfig {
    let p = profile();
    scwc_application::config::AppConfig {
        default_profile: p.name.clone(),
        profiles: std::collections::BTreeMap::from([(p.name.clone(), p)]),
        timeouts: Timeouts::spec_defaults(),
        log_level: scwc_application::config::LogLevel::Info,
        protected_secrets_file: None,
        default_cost: CostPolicy::default(),
        lease_ttl_secs: 3600,
        stale_after_secs: 3600,
        upstream: Default::default(),
        storage: Default::default(),
    }
}

/// A delegation gate that authorizes everything and records nothing. For
/// tests only: production code must be given the real budget and audit gate.
#[derive(Debug, Default, Clone, Copy)]
pub struct AllowAllGate;

#[async_trait::async_trait]
impl scwc_application::delegate::MutationGate for AllowAllGate {
    async fn authorize(
        &self,
        _intent: &scwc_application::delegate::DelegatedIntent,
    ) -> scwc_application::error::AppResult<()> {
        Ok(())
    }
    async fn record(
        &self,
        _intent: &scwc_application::delegate::DelegatedIntent,
        _outcome: &scwc_application::delegate::DelegatedOutcome,
    ) {
    }
}
