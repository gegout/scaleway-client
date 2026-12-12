//! Process-level tests of child isolation and scoped credentials (SEC-02),
//! using the fake `scw` binary. No real `scw` and no network are involved.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use scwc_adapters_scaleway::launcher::{ENV_ALLOWLIST, ScwLauncher};
use scwc_adapters_scaleway::{ScalewayAdapter, SessionFactory, SessionKind, UpstreamSettings};
use scwc_application::ports::*;
use scwc_test_support::FakeCredentials;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const ACCESS: &str = "SCWFAKEACCESSKEY00001";
const SECRET: &str = "fake-secret-7c1d2e3f-not-a-real-key";

struct Rig {
    _dir: tempfile::TempDir,
    bin_dir: PathBuf,
    isolation: PathBuf,
    launcher: Arc<ScwLauncher>,
    profile: scwc_application::config::Profile,
}

/// One trusted (0755) copy of the fake binary per test process. Each test
/// hard-links it into its own directory. Copying per test would leave a
/// write handle open while another test forks, and exec then fails with
/// "text file busy".
fn prepared_fake(source: &std::path::Path) -> &'static std::path::Path {
    use std::os::unix::fs::PermissionsExt;
    static PREPARED: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
    let (_, path) = PREPARED.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake-scw");
        std::fs::copy(source, &path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, path)
    });
    path
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let scw = bin_dir.join("scw");
    std::fs::hard_link(
        prepared_fake(std::path::Path::new(env!("CARGO_BIN_EXE_fake-scw"))),
        &scw,
    )
    .unwrap();
    let isolation = dir.path().join("isolated-home");
    let mut profile = scwc_test_support::profile();
    profile.scw_path = scw.to_string_lossy().into_owned();
    let credentials = FakeCredentials::default()
        .with(&profile.access_key_ref, ACCESS)
        .with(&profile.secret_key_ref, SECRET);
    let launcher = Arc::new(ScwLauncher::new(
        Arc::new(credentials),
        isolation.clone(),
        Duration::from_secs(20),
    ));
    Rig {
        _dir: dir,
        bin_dir,
        isolation,
        launcher,
        profile,
    }
}

fn records(bin_dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(bin_dir.join("calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn sec_02_child_gets_a_cleared_environment_plus_the_allowlist() {
    let r = rig();
    let zone = r.profile.zone.clone();
    let session = r
        .launcher
        .open(&r.profile, &zone, SessionKind::ReadOnly)
        .await
        .unwrap();
    assert_eq!(
        session.info().protocol_revision.as_deref(),
        Some("2026-07-28")
    );
    let tools = session.list_tools().await.unwrap();
    assert!(tools.iter().all(|t| t.read_only_hint == Some(true)));
    // Diagnostics came through stderr; the protocol stream stayed clean.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        session
            .diagnostics()
            .iter()
            .any(|l| l.contains("Starting MCP server"))
    );
    session.close().await;

    let start = &records(&r.bin_dir)[0];
    let env = start["env"].as_object().unwrap();
    for key in env.keys() {
        assert!(
            ENV_ALLOWLIST.contains(&key.as_str()),
            "unexpected variable {key}"
        );
    }
    // Nothing from the parent leaked through.
    assert!(
        std::env::var_os("CARGO_PKG_NAME").is_some(),
        "test precondition"
    );
    assert!(!env.contains_key("CARGO_PKG_NAME"));
    assert!(!env.contains_key("USER"));
    assert!(!env.contains_key("SCW_PROFILE"));
    // Scoped credentials and scope, for this child only.
    assert_eq!(env["SCW_ACCESS_KEY"], ACCESS);
    assert_eq!(env["SCW_SECRET_KEY"], SECRET);
    assert_eq!(env["SCW_DEFAULT_PROJECT_ID"], r.profile.project.as_str());
    assert_eq!(
        env["SCW_DEFAULT_ORGANIZATION_ID"],
        r.profile.organization.as_str()
    );
    assert_eq!(env["SCW_DEFAULT_ZONE"], "fr-par-2");
    assert_eq!(env["SCW_DEFAULT_REGION"], "fr-par");
    // The child cannot read the user's global scw configuration.
    let iso = r.isolation.to_string_lossy().into_owned();
    assert_eq!(env["HOME"], iso.as_str());
    assert_ne!(Some(iso.as_str()), std::env::var("HOME").ok().as_deref());
    let config = env["SCW_CONFIG_PATH"].as_str().unwrap();
    assert!(config.starts_with(&iso));
    assert_eq!(std::fs::read(config).unwrap(), b"", "an empty config file");
    assert!(env["XDG_CONFIG_HOME"].as_str().unwrap().starts_with(&iso));

    // Exact argument vector: stdio, read-only, narrow namespaces.
    let argv: Vec<&str> = start["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        argv,
        [
            "mcp",
            "server",
            "serve",
            "transport=stdio",
            "read-only=true",
            "namespaces=instance,block,billing,account"
        ]
    );
}

#[tokio::test]
async fn sec_02_version_check_runs_without_credentials() {
    let r = rig();
    assert_eq!(
        r.launcher.version(&r.profile).await.as_deref(),
        Some("2.68.0-fake")
    );
    let start = &records(&r.bin_dir)[0];
    assert_eq!(start["argv"], serde_json::json!(["version"]));
    let env = start["env"].as_object().unwrap();
    assert!(!env.contains_key("SCW_SECRET_KEY"));
    assert!(!env.contains_key("SCW_ACCESS_KEY"));
}

#[tokio::test]
async fn disc_05_discovery_through_the_real_child_path_reports_and_never_calls_a_tool() {
    let r = rig();
    let adapter = ScalewayAdapter::new(
        r.launcher.clone(),
        BTreeMap::from([(r.profile.name.clone(), r.profile.clone())]),
        UpstreamSettings::default(),
    );
    let scope = r.profile.scope();
    let report = adapter.capabilities(&scope).await.unwrap();
    for op in LogicalOp::ALL {
        assert!(report.supports(op), "{op:?}");
    }
    assert_eq!(report.scw_version.as_deref(), Some("2.68.0-fake"));
    adapter.shutdown().await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let all = records(&r.bin_dir);
    // No tool was called during discovery (AC-1).
    assert!(all.iter().all(|rec| rec.get("tool").is_none()), "{all:?}");
    // The upstream server was never started in HTTP mode (SEC-03), and every
    // session was filtered.
    for rec in all.iter().filter(|rec| rec["argv"][0] == "mcp") {
        let argv: Vec<&str> = rec["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(argv.contains(&"transport=stdio"));
        assert!(
            !argv
                .iter()
                .any(|a| a.contains("http") || a.starts_with("address"))
        );
        assert!(argv.iter().any(|a| a.starts_with("namespaces=")));
    }
    // The secret never shows up in anything the adapter reports.
    let rendered = serde_json::to_string(&report).unwrap();
    assert!(!rendered.contains(SECRET) && !rendered.contains(ACCESS));
}

#[tokio::test]
async fn sec_02_missing_credentials_fail_before_the_child_starts() {
    let r = rig();
    let launcher = ScwLauncher::new(
        Arc::new(FakeCredentials::default()),
        r.isolation.clone(),
        Duration::from_secs(5),
    );
    let zone = r.profile.zone.clone();
    let err = launcher
        .open(&r.profile, &zone, SessionKind::ReadOnly)
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("credentials"));
    assert!(
        records(&r.bin_dir).is_empty(),
        "the child was never spawned"
    );
}
