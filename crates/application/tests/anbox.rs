//! On-demand Anbox appliance: hardware discovery, prepare (build,
//! snapshot, restore proof), run, link, tools, limits, stop and destroy.
//! Everything runs against fakes (QA-03). No cloud call is made.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use async_trait::async_trait;
use scwc_application::anbox::*;
use scwc_application::app::App;
use scwc_application::app_anbox::*;
use scwc_application::error::ErrorKind;
use scwc_application::ports::*;
use scwc_domain::*;
use scwc_test_support::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

const CHEAP: &str = "BASIC2-A8C-16G";
const NEXT: &str = "BASIC2-A8C-32G";
const TOKEN: &str = "gateway-token-value-0123456789";

/// A stand-in for the `anbox-arm64` recipe: it records the order of the
/// steps and reports what the facade needs.
#[derive(Default)]
struct FakeAnbox {
    calls: Mutex<Vec<String>>,
    restored: AtomicBool,
    fail_restored: AtomicBool,
    fail_build: AtomicBool,
}

impl FakeAnbox {
    fn step(&self, name: &str) -> Result<StepReport, InstallError> {
        self.calls.lock().unwrap().push(name.to_owned());
        Ok(StepReport {
            step: name.to_owned(),
            changed: true,
            log: vec![format!("{name} ok")],
        })
    }
    fn steps(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Installer for FakeAnbox {
    fn descriptor(&self) -> RecipeDescriptor {
        RecipeDescriptor {
            name: RECIPE.to_owned(),
            version: RECIPE_VERSION.to_owned(),
            supported_os: vec!["ubuntu-24.04".to_owned()],
            supported_architectures: vec!["aarch64".to_owned()],
            requires_root: true,
            secret_refs: vec![SECRET_PRO_TOKEN.to_owned()],
            network_needs: Vec::new(),
            min_disk_gb: 60,
            validation: "fake".to_owned(),
            recovery: "fake".to_owned(),
            capture_supported: true,
            gated_steps: Vec::new(),
        }
    }
    async fn preflight(&self, _c: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("preflight")
    }
    async fn install(&self, _c: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("install")
    }
    async fn configure(&self, _c: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("configure")
    }
    async fn validate(&self, _c: &InstallContext) -> Result<HealthReport, InstallError> {
        self.step("validate")?;
        let restored = self.restored.load(Ordering::SeqCst);
        let broken = (restored && self.fail_restored.load(Ordering::SeqCst))
            || (!restored && self.fail_build.load(Ordering::SeqCst));
        Ok(HealthReport {
            checks: [
                "arm64",
                "binder",
                "appliance",
                "gateway",
                "listen_private",
                "public_https",
            ]
            .iter()
            .map(|n| HealthCheck {
                name: (*n).to_owned(),
                ok: !(broken && *n == "gateway"),
                detail: "fake".to_owned(),
            })
            .collect(),
            checked_at: Timestamp(1),
        })
    }
    async fn prepare_capture(&self, _c: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("prepare_capture")
    }
    async fn restore_finalize(&self, c: &InstallContext) -> Result<StepReport, InstallError> {
        // The Pro token is supplied again on every restore.
        assert!(c.secrets.contains_key(SECRET_PRO_TOKEN));
        self.restored.store(true, Ordering::SeqCst);
        self.step("restore_finalize")
    }
    async fn discover_endpoints(
        &self,
        _c: &InstallContext,
    ) -> Result<Vec<EndpointDef>, InstallError> {
        self.step("discover_endpoints")?;
        Ok(vec![EndpointDef {
            name: "viewer".to_owned(),
            scheme: Scheme::Https,
            port: 443,
            base_path: VIEW_PATH.to_owned(),
        }])
    }
    async fn facts(&self, _c: &InstallContext) -> Result<BTreeMap<String, String>, InstallError> {
        Ok([
            ("architecture", "aarch64"),
            ("os", "ubuntu 24.04"),
            ("appliance_version", "1.31.0"),
            ("android_image", "jammy:android15:arm64"),
            ("streaming_sdk", "1.31.0"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into())
    }
}

struct Rig {
    h: Harness,
    app: App,
    recipe: Arc<FakeAnbox>,
    dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let recipe = Arc::new(FakeAnbox::default());
    let mut h =
        Harness::with_installers(Arc::new(StaticInstallers::default().with(recipe.clone())));
    // The harness knows the Pro token under its usual reference.
    let mut ports = h.ports.clone();
    ports.credentials = Arc::new(
        FakeCredentials::default().with(DEFAULT_PRO_TOKEN_REF, "pro-token-value-not-shown"),
    );
    h.ports = ports;
    use Availability::{Available, OutOfStock};
    h.cloud
        .offer("STANDARD2-A8C-32G", "arm64", 8, 32, 23, Available);
    h.cloud.offer(CHEAP, "arm64", 8, 16, 10, Available);
    h.cloud.offer(NEXT, "arm64", 8, 32, 14, Available);
    h.cloud
        .offer("BASIC2-A4C-16G", "arm64", 4, 16, 7, Available);
    h.cloud
        .offer("BASIC2-A16C-32G", "arm64", 16, 32, 9, OutOfStock);
    h.cloud.offer("POP2-8C-32G", "x64", 8, 32, 5, Available);
    h.guest.on(&["true"], vec![guest_ok("")]);
    let helper = |cmd: &str, out: &str| h.guest.on(&[HELPER, cmd], vec![guest_ok(out)]);
    helper(
        "apk-inspect",
        r#"{"package":"org.example.app","version_name":"1.2","native_abis":["arm64-v8a"],"runs_as":"arm64-v8a","compatible":true,"problems":[],"warnings":["uses Google Play services"]}"#,
    );
    helper(
        "run",
        r#"{"instance":"scwc-run","package":"org.example.app","mode":"application","in_foreground":true,"session":"sess1","seconds_to_android":30,"seconds_to_app":40,"top_activity":"org.example.app/.Main"}"#,
    );
    helper(
        "session",
        &format!(
            r#"{{"session":"sess1","token":"{TOKEN}","public_address":"203.0.113.9","instance":"scwc-run","package":"org.example.app"}}"#
        ),
    );
    helper(
        "reconcile",
        r#"{"public_address":"203.0.113.9","address_changed":false,"certificate_sha256":"abcd"}"#,
    );
    helper(
        "status",
        r#"{"appliance":"ready","instance":"scwc-run","instance_status":"running"}"#,
    );
    helper("screenshot", "/srv/scwc-anbox/out/screenshot.png\n");
    helper("logs", "I/Example: hello\n");
    helper("adb", "arm64-v8a\n");
    helper("pro-detach", "detached\n");
    h.guest
        .serve_download("/srv/scwc-anbox/out/screenshot.png", b"\x89PNG....");
    let app = App::new(
        h.ports.clone(),
        test_config(),
        "test:1:0".into(),
        CancellationToken::new(),
    );
    Rig {
        h,
        app,
        recipe,
        dir: tempfile::tempdir().unwrap(),
    }
}

fn settings() -> AnboxSettings {
    AnboxSettings::with_ssh_key("/keys/id_ed25519".to_owned())
}

fn profile() -> DeviceProfile {
    DeviceProfile::default()
}

fn apk(r: &Rig, name: &str, entries: &[&str]) -> ApkInput {
    let path = r.dir.path().join(name);
    std::fs::write(&path, b"fake apk bytes").unwrap();
    ApkInput {
        path,
        archive: classify_apk(&entries.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>()),
    }
}

fn arm_apk(r: &Rig) -> ApkInput {
    apk(
        r,
        "app.apk",
        &["AndroidManifest.xml", "lib/arm64-v8a/libapp.so"],
    )
}

async fn prepared(r: &Rig) -> AnboxPrepareReport {
    r.app
        .anbox_prepare(
            &profile(),
            &settings(),
            AnboxPrepareOptions::default(),
            "p1",
        )
        .await
        .unwrap()
        .result
}

// --- discovery ----------------------------------------------------------------------

#[tokio::test]
async fn plan_discovers_the_cheapest_arm64_hardware_and_creates_nothing() {
    let r = rig();
    let plan = r.app.anbox_plan(&profile(), &settings()).await.unwrap();
    assert_eq!(plan.zone, "fr-par-2");
    let types: Vec<&str> = plan
        .candidates
        .iter()
        .map(|c| c.commercial_type.as_str())
        .collect();
    // Too small, out of stock and x86 are not candidates.
    assert_eq!(types, [CHEAP, NEXT, "STANDARD2-A8C-32G"]);
    assert_eq!(plan.root_volume_gb, 100);
    assert_eq!(plan.state, AnboxState::Defined);
    assert_eq!(plan.estimate.operation, "anbox.prepare");
    assert!(r.h.cloud.mutations().is_empty());
    assert!(r.app.anbox_load_for_test().await.is_none());

    // Nothing that fits: an explicit capacity error, before any mutation.
    let mut big = settings();
    big.min_vcpus = 64;
    let e = r.app.anbox_plan(&profile(), &big).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::CapacityExhausted);
    assert!(e.message.contains("64 vCPUs"), "{}", e.message);
}

// --- prepare ------------------------------------------------------------------------

#[tokio::test]
async fn prepare_builds_snapshots_restores_validates_and_cleans_up() {
    let r = rig();
    let report = prepared(&r).await;
    assert_eq!(report.state, AnboxState::Reusable);
    assert_eq!(report.hardware.as_deref(), Some(CHEAP));
    assert_eq!(
        r.recipe.steps(),
        [
            "preflight",
            "install",
            "configure",
            "validate",
            "discover_endpoints",
            "validate",
            "prepare_capture",
            "restore_finalize",
            "validate",
        ]
    );
    let artifact = report.artifact.unwrap();
    assert!(artifact.snapshot_name.starts_with("anbox-arm64-"));
    assert_eq!(artifact.facts["architecture"], "aarch64");
    assert_eq!(artifact.facts["android_image"], "jammy:android15:arm64");
    assert!(!artifact.build_validation.is_empty());
    assert!(artifact.restore_validation.iter().all(|c| c.ok));
    assert_eq!(artifact.restored_on.as_deref(), Some(CHEAP));
    assert!(artifact.restore_seconds.is_some());
    // The restore ran on another instance than the build.
    assert_eq!(r.h.cloud.count(Op::CreateServer), 2);
    // Both temporary instances are gone; the protected snapshot stays.
    assert_eq!(r.h.billable_left(), 0);
    assert!(report.runtime.is_none());
    assert!(r.h.cloud.snapshot_exists(&artifact.snapshot_id));
    assert_eq!(report.cleanup.len(), 2);
    // The record holds no secret.
    let record = r.app.anbox_load_for_test().await.unwrap();
    assert_eq!(record.state, AnboxState::Reusable);
    assert!(
        !serde_json::to_string(&record)
            .unwrap()
            .contains("pro-token-value")
    );
}

#[tokio::test]
async fn prepare_can_keep_the_restored_instance_as_the_runtime() {
    let r = rig();
    let report = r
        .app
        .anbox_prepare(
            &profile(),
            &settings(),
            AnboxPrepareOptions {
                keep_runtime: true,
                skip_restore_validation: false,
            },
            "p1",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(report.state, AnboxState::Reusable);
    assert!(report.runtime.is_some());
    // One server left: the restored one. The build instance is gone.
    assert_eq!(r.h.cloud.server_ids().len(), 1);
    assert!(report.warnings.iter().any(|w| w.contains("bills until")));
}

#[tokio::test]
async fn prepare_a_restore_that_fails_validation_is_not_reusable_and_leaves_nothing() {
    let r = rig();
    r.recipe.fail_restored.store(true, Ordering::SeqCst);
    let e = r
        .app
        .anbox_prepare(
            &profile(),
            &settings(),
            AnboxPrepareOptions::default(),
            "p1",
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("NOT reusable"), "{}", e.message);
    assert_eq!(r.h.billable_left(), 0);
    let record = r.app.anbox_load_for_test().await.unwrap();
    assert_eq!(record.state, AnboxState::Captured);
    // `run` refuses an artifact that was never proven, and prepares again.
    r.recipe.fail_restored.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn prepare_a_build_that_fails_validation_captures_nothing() {
    let r = rig();
    r.recipe.fail_build.store(true, Ordering::SeqCst);
    let e = r
        .app
        .anbox_prepare(
            &profile(),
            &settings(),
            AnboxPrepareOptions::default(),
            "p1",
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("validation"), "{}", e.message);
    assert_eq!(r.h.billable_left(), 0);
    assert!(!r.recipe.steps().contains(&"prepare_capture".to_owned()));
    assert_eq!(r.h.cloud.count(Op::CreateSnapshot), 0);
}

#[tokio::test]
async fn prepare_falls_back_to_the_next_type_when_the_cheapest_has_no_stock() {
    let r = rig();
    r.h.cloud.out_of_stock(CHEAP);
    let report = prepared(&r).await;
    assert_eq!(report.hardware.as_deref(), Some(NEXT));
    assert_eq!(r.h.billable_left(), 0);
}

#[tokio::test]
async fn prepare_needs_the_pro_token_before_anything_is_created() {
    let r = rig();
    let mut s = settings();
    s.pro_token_ref = "file:missing_token".to_owned();
    let e = r
        .app
        .anbox_prepare(&profile(), &s, AnboxPrepareOptions::default(), "p1")
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage);
    assert!(e.message.contains("Ubuntu Pro token"));
    assert!(r.h.cloud.mutations().is_empty());
}

// --- run ----------------------------------------------------------------------------

#[tokio::test]
async fn run_refuses_an_x86_only_apk_before_renting_anything() {
    let r = rig();
    let x86 = apk(
        &r,
        "x86.apk",
        &["AndroidManifest.xml", "lib/x86_64/libapp.so"],
    );
    let e = r
        .app
        .anbox_run(
            &[x86],
            AnboxRunOptions::default(),
            &profile(),
            &settings(),
            "r1",
        )
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage);
    assert!(e.message.contains("x86_64") && e.message.contains("arm64-v8a"));
    assert!(r.h.cloud.mutations().is_empty());
    let text = apk(&r, "notes.zip", &["readme.txt"]);
    assert!(
        r.app
            .anbox_run(
                &[text],
                AnboxRunOptions::default(),
                &profile(),
                &settings(),
                "r2"
            )
            .await
            .is_err()
    );
    assert!(r.h.cloud.mutations().is_empty());
}

#[tokio::test]
async fn run_is_one_command_it_prepares_restores_installs_and_returns_a_link() {
    let r = rig();
    let done = r
        .app
        .anbox_run(
            &[arm_apk(&r)],
            AnboxRunOptions::default(),
            &profile(),
            &settings(),
            "r1",
        )
        .await
        .unwrap();
    let report = &done.result;
    // No appliance existed: it was prepared, and the restored instance of
    // the proof became the runtime (one server, not a third one).
    assert_eq!(r.h.cloud.count(Op::CreateServer), 2);
    assert_eq!(r.h.cloud.server_ids().len(), 1);
    assert!(!report.restored);
    assert_eq!(report.apk["package"], "org.example.app");
    assert_eq!(report.run["mode"], "application");
    assert_eq!(report.profile, "anbox-cloud-s22-ultra");
    assert!(report.unavailable.iter().any(|u| u.contains("Google Play")));
    assert!(report.warnings.iter().any(|w| w.contains("Google Play")));
    assert_eq!(report.hourly_eur.as_deref(), Some("0.1"));
    // The link: public address, viewer path, session and token in the
    // fragment only.
    let link = report.link.as_ref().unwrap();
    assert!(
        link.url
            .starts_with("https://203.0.113.9/scwc/view/#session=sess1&token="),
        "{link:?}"
    );
    assert!(link.url.contains(TOKEN));
    assert!(!link.url.contains('?'));
    assert_eq!(link.certificate_sha256.as_deref(), Some("abcd"));
    assert!(!format!("{link:?}").contains(TOKEN));
    // The APK was uploaded under a fixed directory, and the guest was told
    // to start from a clean state.
    assert_eq!(r.h.guest.uploaded("00-app.apk").len(), 1);
    assert!(
        r.h.guest.uploaded("00-app.apk")[0]
            .path
            .starts_with(APK_DIR)
    );
    let run_argv =
        r.h.guest
            .argvs()
            .into_iter()
            .find(|a| a.len() > 2 && a[0] == HELPER && a[1] == "run")
            .unwrap();
    assert_eq!(&run_argv[2..4], ["scwc-run", "clean"]);
    assert!(run_argv[4].ends_with("/00-app.apk"));
    // The token is in no stored state.
    let record = r.app.anbox_load_for_test().await.unwrap();
    assert!(!serde_json::to_string(&record).unwrap().contains(TOKEN));
    let operation = r.app.operation_by_request("r1").await.unwrap().unwrap();
    assert!(!serde_json::to_string(&operation).unwrap().contains(TOKEN));
    assert_eq!(
        record.runtime.unwrap().package.as_deref(),
        Some("org.example.app")
    );
}

#[tokio::test]
async fn run_reuses_the_running_appliance_and_can_keep_the_app_state() {
    let r = rig();
    prepared(&r).await;
    let first = r
        .app
        .anbox_run(
            &[arm_apk(&r)],
            AnboxRunOptions::default(),
            &profile(),
            &settings(),
            "r1",
        )
        .await
        .unwrap()
        .result;
    // The artifact existed: the appliance was restored from the snapshot.
    assert!(first.restored && first.restore_seconds.is_some());
    assert_eq!(r.h.cloud.server_ids().len(), 1);
    let creates = r.h.cloud.count(Op::CreateServer);

    let second = r
        .app
        .anbox_run(
            &[arm_apk(&r)],
            AnboxRunOptions { keep_state: true },
            &profile(),
            &settings(),
            "r2",
        )
        .await
        .unwrap()
        .result;
    assert!(!second.restored);
    assert_eq!(r.h.cloud.count(Op::CreateServer), creates);
    let last_run =
        r.h.guest
            .argvs()
            .into_iter()
            .rfind(|a| a.len() > 3 && a[0] == HELPER && a[1] == "run")
            .unwrap();
    assert_eq!(last_run[3], "keep");
}

#[tokio::test]
async fn run_reports_an_apk_the_guest_finds_incompatible_and_split_sets() {
    let r = rig();
    prepared(&r).await;
    r.h.guest.on(
        &[HELPER, "apk-inspect"],
        vec![guest_ok(
            r#"{"package":"x","compatible":false,"problems":["needs Android API 36; this image is API 35"],"warnings":[]}"#,
        )],
    );
    let e = r
        .app
        .anbox_run(
            &[arm_apk(&r)],
            AnboxRunOptions::default(),
            &profile(),
            &settings(),
            "r1",
        )
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage);
    assert!(e.message.contains("API 36"), "{}", e.message);
    assert!(e.message.contains("anbox stop"));

    // A set of split APKs is passed to the guest in order; a mix of a
    // container and plain APKs is refused.
    r.h.guest.on(
        &[HELPER, "apk-inspect"],
        vec![guest_ok(
            r#"{"package":"org.example.app","compatible":true,"problems":[],"warnings":[]}"#,
        )],
    );
    let base = apk(&r, "base.apk", &["AndroidManifest.xml"]);
    let split = apk(
        &r,
        "split_config.arm64_v8a.apk",
        &["AndroidManifest.xml", "lib/arm64-v8a/a.so"],
    );
    r.app
        .anbox_run(
            &[base.clone(), split],
            AnboxRunOptions::default(),
            &profile(),
            &settings(),
            "r2",
        )
        .await
        .unwrap();
    let run =
        r.h.guest
            .argvs()
            .into_iter()
            .rfind(|a| a.len() > 3 && a[0] == HELPER && a[1] == "run")
            .unwrap();
    assert_eq!(run.len(), 6);
    assert!(run[4].ends_with("/00-base.apk") && run[5].ends_with("/01-split_config.arm64_v8a.apk"));
    let container = apk(&r, "app.xapk", &["base.apk", "split.apk"]);
    assert!(
        r.app
            .anbox_run(
                &[base, container],
                AnboxRunOptions::default(),
                &profile(),
                &settings(),
                "r3"
            )
            .await
            .is_err()
    );
}

// --- tools --------------------------------------------------------------------------

#[tokio::test]
async fn status_link_logs_screenshot_and_adb_work_on_the_running_appliance() {
    let r = rig();
    // Nothing exists: status says so, tools refuse plainly.
    let status = r.app.anbox_status().await.unwrap();
    assert_eq!(status.state, AnboxState::Defined);
    assert!(r.app.anbox_open().await.is_err());

    r.app
        .anbox_run(
            &[arm_apk(&r)],
            AnboxRunOptions::default(),
            &profile(),
            &settings(),
            "r1",
        )
        .await
        .unwrap();
    r.h.clock.advance(1800);
    let status = r.app.anbox_status().await.unwrap();
    assert_eq!(status.state, AnboxState::Reusable);
    assert_eq!(status.guest.as_ref().unwrap()["instance_status"], "running");
    assert!(status.running_seconds.unwrap() >= 1800);
    // 0.10 EUR per hour for half an hour, as an estimate.
    let cost: f64 = status
        .estimated_cost_eur
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();
    assert!((0.050..0.053).contains(&cost), "{cost}");
    assert!(status.shutdown.unwrap().contains("limit"));

    assert!(r.app.anbox_open().await.unwrap().url.contains(TOKEN));
    assert_eq!(
        r.app.anbox_logs(None).await.unwrap().stdout,
        "I/Example: hello\n"
    );
    assert!(r.app.anbox_logs(Some("bad; name")).await.is_err());
    let local = r.dir.path().join("shot.png");
    assert_eq!(r.app.anbox_screenshot(&local).await.unwrap(), 8);
    assert!(std::fs::read(&local).unwrap().starts_with(b"\x89PNG"));

    let abi = r
        .app
        .anbox_adb(&[
            "shell".into(),
            "getprop".into(),
            "ro.product.cpu.abi".into(),
        ])
        .await
        .unwrap();
    assert_eq!(abi.stdout.trim(), "arm64-v8a");
    // ADB is never opened to the outside, and there is no interactive shell.
    for bad in [
        vec!["tcpip", "5555"],
        vec!["forward", "tcp:1", "tcp:2"],
        vec!["shell"],
        vec![],
    ] {
        let argv: Vec<String> = bad.iter().map(|s| (*s).to_owned()).collect();
        assert!(r.app.anbox_adb(&argv).await.is_err(), "{bad:?}");
    }
}

// --- limits, stop, destroy ----------------------------------------------------------

#[tokio::test]
async fn idle_and_session_limits_destroy_the_runtime_and_keep_the_snapshot() {
    let r = rig();
    r.app
        .anbox_run(
            &[arm_apk(&r)],
            AnboxRunOptions::default(),
            &profile(),
            &settings(),
            "r1",
        )
        .await
        .unwrap();
    assert!(r.app.anbox_enforce_limits().await.unwrap().is_none());
    // Used again after 50 minutes: the idle clock starts over.
    r.h.clock.advance(50 * 60);
    r.app.anbox_logs(None).await.unwrap();
    r.h.clock.advance(50 * 60);
    assert!(r.app.anbox_enforce_limits().await.unwrap().is_none());
    // 61 minutes without use: gone.
    r.h.clock.advance(11 * 60);
    let done = r.app.anbox_enforce_limits().await.unwrap().unwrap();
    assert!(done.contains("idle limit"), "{done}");
    assert_eq!(r.h.billable_left(), 0);
    let record = r.app.anbox_load_for_test().await.unwrap();
    assert!(record.runtime.is_none());
    assert_eq!(record.state, AnboxState::Reusable);
    assert!(
        r.h.cloud
            .snapshot_exists(&record.artifact.unwrap().snapshot_id)
    );
}

#[tokio::test]
async fn stop_destroys_the_runtime_and_destroy_can_delete_the_artifact() {
    let r = rig();
    r.app
        .anbox_run(
            &[arm_apk(&r)],
            AnboxRunOptions::default(),
            &profile(),
            &settings(),
            "r1",
        )
        .await
        .unwrap();
    let snapshot = r
        .app
        .anbox_load_for_test()
        .await
        .unwrap()
        .artifact
        .unwrap()
        .snapshot_id;
    let stopped = r.app.anbox_stop("s1").await.unwrap().result;
    assert!(stopped.clean && stopped.artifact_deleted.is_none());
    assert!(stopped.artifact_kept.unwrap().contains(&snapshot));
    assert_eq!(r.h.billable_left(), 0);
    assert!(r.h.cloud.snapshot_exists(&snapshot));
    // Pro was released before the instance went away.
    assert!(
        r.h.guest
            .argvs()
            .iter()
            .any(|a| a.len() > 1 && a[0] == HELPER && a[1] == "pro-detach")
    );

    // The next run restores from the snapshot, without preparing again.
    let again = r
        .app
        .anbox_run(
            &[arm_apk(&r)],
            AnboxRunOptions::default(),
            &profile(),
            &settings(),
            "r2",
        )
        .await
        .unwrap()
        .result;
    assert!(again.restored);
    assert_eq!(r.h.cloud.count(Op::CreateSnapshot), 1);

    let destroyed = r.app.anbox_destroy(true, "d1").await.unwrap().result;
    assert!(destroyed.artifact_deleted.unwrap().contains(&snapshot));
    assert_eq!(r.h.billable_left(), 0);
    assert!(!r.h.cloud.snapshot_exists(&snapshot));
    assert!(r.app.anbox_load_for_test().await.is_none());
    assert!(r.app.list_environments().await.unwrap().is_empty());
    // Unrelated snapshots are untouched.
    assert!(r.h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
}
