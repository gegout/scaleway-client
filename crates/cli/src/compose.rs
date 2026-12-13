//! Composition root: the only place where concrete adapters are wired
//! together (spec 2.1). No logic lives here.

use scwc_adapters_local::credentials::{LocalCredentialStore, SystemKeyring};
use scwc_adapters_local::ssh::OpenSshExecutor;
use scwc_adapters_local::{SqliteStore, SystemClock, config as local_config};
use scwc_adapters_scaleway::{ScalewayAdapter, ScwLauncher, UpstreamSettings};
use scwc_application::app::App;
use scwc_application::config::AppConfig;
use scwc_application::error::{AppError, AppResult};
use scwc_application::ports::{Ports, ProgressSink};
use scwc_inference::{HttpInferenceClient, InferenceLimits};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct Runtime {
    pub app: App,
    pub adapter: Arc<ScalewayAdapter>,
    pub store: SqliteStore,
}

pub fn config_path(explicit: Option<&Path>) -> AppResult<PathBuf> {
    match explicit {
        Some(p) => Ok(p.to_path_buf()),
        None => local_config::default_config_path(),
    }
}

pub fn load_config(explicit: Option<&Path>) -> AppResult<AppConfig> {
    let path = config_path(explicit)?;
    if !path.exists() {
        return Err(AppError::usage(format!(
            "configuration file {} does not exist; copy config.example.toml there and fill it in",
            path.display()
        )));
    }
    local_config::load_config(&path)
}

/// Whether the process named by a lease or operation owner still runs on
/// this host. `None`: cannot tell (another host).
fn owner_alive(me: &str, owner: &str) -> Option<bool> {
    let mut mine = me.split(':');
    let mut theirs = owner.split(':');
    if mine.next()? != theirs.next()? {
        return None;
    }
    let pid = theirs.next()?;
    if !pid.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(Path::new("/proc").join(pid).exists() || !Path::new("/proc/self").exists())
}

pub async fn compose(
    config: AppConfig,
    progress: Arc<dyn ProgressSink>,
    shutdown: CancellationToken,
) -> AppResult<Runtime> {
    let state_dir = local_config::default_state_dir()?;
    let clock = Arc::new(SystemClock);
    let store = SqliteStore::open(&state_dir, clock.clone())
        .map_err(|e| AppError::failure(format!("state database: {e}")))?;

    let protected_file = config
        .protected_secrets_file
        .as_deref()
        .map(local_config::expand_home)
        .transpose()?;
    let mut credentials = LocalCredentialStore::new(Arc::new(SystemKeyring), protected_file);
    // Keys this client generates live next to the configuration, never in
    // the state database.
    if let Some(dir) = local_config::default_config_path()?.parent() {
        credentials = credentials.with_generated_dir(dir.join("generated-keys"));
    }
    let credentials = Arc::new(credentials);

    let launcher = Arc::new(ScwLauncher::new(
        credentials.clone(),
        state_dir.join("scw-isolation"),
        Duration::from_secs(config.timeouts.api_call_secs.max(10)),
    ));
    let adapter = Arc::new(ScalewayAdapter::new(
        launcher,
        config.profiles.clone(),
        UpstreamSettings {
            api_timeout: Duration::from_secs(config.timeouts.api_call_secs),
            registry_cache: Some(state_dir.join("registry-cache.json")),
            ..UpstreamSettings::default()
        },
    ));
    let inference = HttpInferenceClient::new(InferenceLimits::default())
        .map_err(|e| AppError::failure(format!("inference client: {}", e.message)))?;

    let ports = Ports {
        capabilities: adapter.clone(),
        inventory: adapter.clone(),
        provisioner: adapter.clone(),
        artifacts: adapter.clone(),
        snapshot_deleter: adapter.clone(),
        upstream: adapter.clone(),
        billing: adapter.clone(),
        guest: Arc::new(OpenSshExecutor::new(
            "/usr/bin/ssh",
            state_dir.join("known_hosts"),
        )),
        installers: Arc::new(scwc_installers::builtin()),
        inference: Arc::new(inference),
        credentials,
        catalog: Arc::new(store.clone()),
        journal: Arc::new(store.clone()),
        locks: Arc::new(store.clone()),
        clock,
        progress,
        manifests: Arc::new(scwc_adapters_local::LocalManifestIo),
        estimates: Arc::new(scwc_adapters_local::estimates::TomlEstimateStore::new(
            local_config::default_config_path()?.with_file_name("estimates.toml"),
        )),
    };
    let owner = store.holder().to_owned();
    let app = App::new(ports, config, owner.clone(), shutdown);
    // OPS-01: nothing may claim to be running after its process is gone.
    let _ = app
        .operations
        .sweep(|other| owner_alive(&owner, other))
        .await;
    Ok(Runtime {
        app,
        adapter,
        store,
    })
}
