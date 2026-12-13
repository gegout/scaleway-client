//! Inference appliance builder: manifest, build, validation, capture,
//! restore validation, GPU fallback, failure recovery and cleanup.
//! Everything runs against fakes (QA-03). No cloud call is made.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use scwc_application::app::App;
use scwc_application::app_inference::InferenceBuildOptions;
use scwc_application::error::ErrorKind;
use scwc_application::inference_build::*;
use scwc_application::ports::*;
use scwc_domain::*;
use scwc_test_support::*;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

const MANIFEST: &str = include_str!("../../../appliances/nemotron-3-nano.toml");
const L40S: &str = "L40S-1-48G";
const L40S_2: &str = "L40S-2-48G";
const H100: &str = "H100-1-80G";

struct Rig {
    h: Harness,
    app: App,
    recipe: Arc<FakeApplianceRecipe>,
}

fn rig() -> Rig {
    let recipe = Arc::new(FakeApplianceRecipe::new());
    let h = Harness::with_installers(Arc::new(StaticInstallers::default().with(recipe.clone())));
    recipe.guest.set(h.guest.clone()).ok();
    recipe.cloud.set(h.cloud.clone()).ok();
    h.guest.on(&["true"], vec![guest_ok("")]);
    h.guest.on(&["systemctl", "reboot"], vec![guest_ok("")]);
    h.inference.set_appliance(Some(ApplianceSim {
        public_port: 80,
        model: NEMOTRON_MODEL.to_owned(),
        accept_anonymous: false,
        open_ports: Vec::new(),
        certificate: None,
    }));
    let app = App::new(
        h.ports.clone(),
        test_config(),
        "test:1:0".into(),
        CancellationToken::new(),
    );
    Rig { h, app, recipe }
}

fn manifest() -> InferenceManifest {
    let mut m =
        scwc_adapters_local::config::parse_inference_manifest(MANIFEST, "nemotron").unwrap();
    // The fake recipe stands in for version 1 of the recipe: plain HTTP.
    m.network.allow_plain_http = true;
    m.ssh.key_ref = "/keys/id_ed25519".to_owned();
    m
}

fn full() -> InferenceBuildOptions {
    InferenceBuildOptions::default()
}

// --- manifest ---------------------------------------------------------------------

#[test]
fn manifest_the_shipped_nemotron_example_parses_and_validates() {
    let m = scwc_adapters_local::config::parse_inference_manifest(MANIFEST, "nemotron").unwrap();
    m.validate().unwrap();
    assert_eq!(m.name(), "nemotron");
    assert_eq!(m.inference.snap, "nemotron-3-nano");
    assert_eq!(m.compute.instance_types, [L40S, L40S_2, H100]);
    assert_eq!(m.storage.snapshot_name, "nemotron-root-v1");
    assert!(m.storage.protect_snapshot);

    let build = m.build_environment("default").unwrap();
    assert_eq!(build.name, "nemotron-build");
    assert_eq!(build.zone, "fr-par-2");
    assert_eq!(build.base.disk_gb, Some(200));
    let installer = build.installer.unwrap();
    // HTTPS on port 443 by default, with a certificate generated on the
    // instance.
    assert_eq!(
        (installer.recipe.as_str(), installer.version.as_str()),
        ("inference-snap-appliance", RECIPE_VERSION_TLS_SELF_SIGNED)
    );
    assert_eq!(installer.params["snap"], "nemotron-3-nano");
    // The ports of the snap come from the documented registry.
    assert_eq!(installer.params["backend_port"], "8330");
    assert_eq!(installer.params["management_port"], "8331");
    assert_eq!(installer.params["public_port"], "443");
    assert_eq!(installer.params["startup_timeout_secs"], "1200");
    // The manifest names no key: the reference is to a generated one.
    assert_eq!(
        build.secrets[secret::API_KEY],
        "generated:inference-snap.nemotron-build"
    );
    assert_eq!(build.secrets.len(), 1);
    assert!(!MANIFEST.contains("credential_ref"));
    assert!(!MANIFEST.contains("Bearer "));
}

#[test]
fn manifest_the_port_follows_the_transport() {
    let mut m = manifest();
    assert_eq!((m.scheme(), m.public_port()), (Scheme::Http, 80));
    assert_eq!(
        m.build_environment("default")
            .unwrap()
            .installer
            .unwrap()
            .version,
        RECIPE_VERSION
    );
    m.network.allow_plain_http = false;
    assert_eq!((m.scheme(), m.public_port()), (Scheme::Https, 443));
    let app = m
        .appliance_environment("default", "11111111-2222-3333-4444-555555555555", "m")
        .unwrap();
    assert_eq!(app.endpoints[0].port, 443);
    assert_eq!(app.endpoints[0].scheme, Scheme::Https);
    assert_eq!(
        app.secrets[secret::API_KEY],
        "generated:inference-snap.nemotron"
    );
    // The old way to choose a public port is refused, not ignored.
    let text = MANIFEST.replace("[inference]", "[inference]\npublic_port = 8330");
    assert!(scwc_adapters_local::config::parse_inference_manifest(&text, "x").is_err());
    let text = format!("{MANIFEST}\n[authentication]\ncredential_ref = \"k\"\n");
    assert!(scwc_adapters_local::config::parse_inference_manifest(&text, "x").is_err());
}

#[test]
fn manifest_the_snap_name_is_enough() {
    let request = SnapRequest {
        snap: "qwen3-6".into(),
        name: None,
        zone: None,
        ssh_key: "/keys/id_ed25519".into(),
        instance_types: Vec::new(),
        channel: None,
        cpu: false,
        allow_plain_http: false,
    };
    let m = InferenceManifest::for_snap(&request, "fr-par-2").unwrap();
    assert_eq!(m.name(), "qwen3-6");
    assert_eq!(m.compute.zone, "fr-par-2");
    assert_eq!(m.storage.snapshot_name, "qwen3-6-root-v1");
    assert_eq!(m.inference.model, None);
    let params = m
        .build_environment("default")
        .unwrap()
        .installer
        .unwrap()
        .params;
    // Qwen 3.6 is documented on ports 8342 and 8343.
    assert_eq!(params["backend_port"], "8342");
    assert_eq!(params["management_port"], "8343");
    assert_eq!(params["public_port"], "443");
    assert!(!params.contains_key("model"));
    assert!(!params.contains_key("engine"));

    let cpu = InferenceManifest::for_snap(
        &SnapRequest {
            snap: "smollm2".into(),
            cpu: true,
            allow_plain_http: true,
            instance_types: vec!["POP2-2C-8G".into()],
            name: Some("small".into()),
            zone: Some("fr-par-1".into()),
            ..request.clone()
        },
        "fr-par-2",
    )
    .unwrap();
    assert_eq!(cpu.name(), "small");
    assert_eq!(cpu.compute.zone, "fr-par-1");
    assert_eq!(cpu.compute.instance_types, ["POP2-2C-8G"]);
    let params = cpu
        .build_environment("default")
        .unwrap()
        .installer
        .unwrap()
        .params;
    assert_eq!(params["gpu"], "none");
    assert_eq!(params["backend_port"], "8344");
    assert_eq!(params["public_port"], "80");

    // A snap the documentation does not list: its port is read from the
    // installed snap ("auto"), unless the manifest gives one.
    let unknown = SnapRequest {
        snap: "my-own-snap".into(),
        channel: Some("beta".into()),
        ..request.clone()
    };
    let m = InferenceManifest::for_snap(&unknown, "fr-par-2").unwrap();
    assert_eq!(m.backend_port(), None);
    let params = m
        .build_environment("default")
        .unwrap()
        .installer
        .unwrap()
        .params;
    assert_eq!(params["backend_port"], "auto");
    assert_eq!(params["channel"], "beta");
    assert!(!params.contains_key("management_port"));
    let mut m = manifest();
    m.inference.snap = "my-own-snap".into();
    m.inference.backend_port = Some(9001);
    let params = m
        .build_environment("default")
        .unwrap()
        .installer
        .unwrap()
        .params;
    assert_eq!(params["backend_port"], "9001");
    assert!(!params.contains_key("management_port"));

    // A snap that does not serve chat completions is refused.
    let asr = SnapRequest {
        snap: "whisper-asr".into(),
        ..request
    };
    let e = InferenceManifest::for_snap(&asr, "fr-par-2").unwrap_err();
    assert!(e.message.contains("chat completions"), "{}", e.message);
}

#[test]
fn manifest_invalid_values_are_refused_before_anything_runs() {
    type Change = Box<dyn Fn(&mut InferenceManifest)>;
    let cases: Vec<(&str, Change)> = vec![
        (
            "keep one of them",
            Box::new(|m| {
                m.network.tls = Some(TlsSection {
                    certificate_ref: "c".into(),
                    private_key_ref: "k".into(),
                    public_host: None,
                });
            }),
        ),
        (
            "must all differ",
            Box::new(|m| m.inference.backend_port = Some(80)),
        ),
        (
            "at least one type",
            Box::new(|m| m.compute.instance_types.clear()),
        ),
        (
            "bearer",
            Box::new(|m| m.authentication.kind = "basic".into()),
        ),
        (
            "snapshot_name",
            Box::new(|m| m.storage.snapshot_name = "bad name!".into()),
        ),
        ("size_gb", Box::new(|m| m.storage.size_gb = 2)),
        (
            "startup_timeout_seconds",
            Box::new(|m| m.inference.startup_timeout_seconds = 5),
        ),
        (
            "architecture",
            Box::new(|m| m.compute.architecture = "riscv".into()),
        ),
        (
            "firewall",
            Box::new(|m| m.network.firewall = Some("iptables".into())),
        ),
        (
            "plain identifier",
            Box::new(|m| m.inference.model = Some("x; reboot".into())),
        ),
    ];
    for (needle, change) in cases {
        let mut m = manifest();
        change(&mut m);
        let e = m.validate().unwrap_err();
        assert_eq!(e.kind, ErrorKind::Usage, "{needle}");
        assert!(e.message.contains(needle), "{needle}: {}", e.message);
    }
    // Unknown keys are rejected by the parser.
    let text = MANIFEST.replace("[lifecycle]", "[lifecycle]\nsurprise = true");
    assert!(scwc_adapters_local::config::parse_inference_manifest(&text, "x").is_err());
}

#[test]
fn manifest_tls_selects_the_tls_recipe_and_three_secret_references() {
    let mut m = manifest();
    m.network.allow_plain_http = false;
    m.network.tls = Some(TlsSection {
        certificate_ref: "tls-cert".into(),
        private_key_ref: "keyring:svc/tls-key".into(),
        public_host: Some("nemotron.example.org".into()),
    });
    let build = m.build_environment("default").unwrap();
    assert_eq!(build.installer.unwrap().version, RECIPE_VERSION_TLS);
    assert_eq!(build.secrets[secret::TLS_CERTIFICATE], "file:tls-cert");
    assert_eq!(
        build.secrets[secret::TLS_PRIVATE_KEY],
        "keyring:svc/tls-key"
    );
    let app = m
        .appliance_environment("default", "11111111-2222-3333-4444-555555555555", "m")
        .unwrap();
    assert_eq!(app.endpoints[0].scheme, Scheme::Https);
    assert_eq!(app.endpoints[0].port, 443);
}

#[tokio::test]
async fn plan_validates_and_creates_nothing() {
    let r = rig();
    let plan = r.app.inference_plan(&manifest()).await.unwrap();
    assert_eq!(plan.build_environment, "nemotron-build");
    assert_eq!(plan.instance_types, [L40S, L40S_2, H100]);
    assert_eq!(plan.snapshot_name, "nemotron-root-v1");
    assert_eq!(
        plan.secret_references,
        ["generated:inference-snap.nemotron-build"]
    );
    assert!(plan.public_endpoint.ends_with(":80/v1"));
    assert_eq!(plan.phases.len(), 7);
    assert!(r.h.cloud.mutations().is_empty());
    assert!(r.app.list_environments().await.unwrap().is_empty());
    assert!(r.app.inference_list().await.unwrap().is_empty());
}

// --- full build -------------------------------------------------------------------

#[tokio::test]
async fn build_runs_the_whole_workflow_and_leaves_only_the_validated_snapshot() {
    let r = rig();
    let out = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap();
    let report = out.result;

    assert_eq!(report.state, ApplianceState::Validated);
    assert_eq!(report.hardware.as_deref(), Some(L40S));
    // Recipe order: install, validate, reboot, validate, seal, then on the
    // restored instance: finalize, validate, reboot, validate.
    assert_eq!(
        r.recipe.steps(),
        [
            "preflight",
            "install",
            "configure",
            "validate",
            "discover_endpoints",
            "validate",
            "validate",
            "prepare_capture",
            "restore_finalize",
            "validate",
            "validate",
        ]
    );
    assert_eq!(
        r.recipe.reboots(),
        2,
        "one reboot on the build, one on the restore"
    );
    assert_eq!(*r.recipe.secrets_seen.lock().unwrap(), [secret::API_KEY]);

    // Both validations passed, with a reboot and the external checks.
    for v in [
        report.build_validation.as_ref().unwrap(),
        report.restore_validation.as_ref().unwrap(),
    ] {
        assert!(v.passed && v.rebooted, "{:?}", v.failures());
        let names: Vec<&str> = v.extra.iter().map(|c| c.name.as_str()).collect();
        for needed in [
            check::REBOOT,
            check::AUTOSTART_AFTER_REBOOT,
            check::NO_DOWNLOAD_AFTER_REBOOT,
            check::EXTERNAL_MODELS,
            check::EXTERNAL_UNAUTHORIZED,
            check::EXTERNAL_STREAMING,
            check::EXTERNAL_BACKEND_CLOSED,
            check::EXTERNAL_MANAGEMENT_CLOSED,
        ] {
            assert!(names.contains(&needed), "missing {needed}");
        }
    }
    let restored = report.restore_validation.as_ref().unwrap();
    assert!(
        restored
            .extra
            .iter()
            .any(|c| c.name == check::WEIGHTS_MATCH_BUILD && c.ok)
    );

    // Snapshot metadata.
    let a = report.artifact.as_ref().unwrap();
    assert_eq!(a.snapshot_name, "nemotron-root-v1");
    assert_eq!(a.zone, "fr-par-2");
    assert_eq!(a.image, "ubuntu_noble_gpu_os_13_nvidia");
    assert_eq!(
        (a.os.as_deref(), a.os_version.as_deref()),
        (Some("ubuntu"), Some("24.04"))
    );
    assert_eq!(a.kernel.as_deref(), Some("6.8.0-90-generic"));
    assert_eq!(a.nvidia_driver.as_deref(), Some("580.196.07"));
    assert_eq!(a.snap, "nemotron-3-nano");
    assert_eq!(a.snap_revision.as_deref(), Some("41"));
    assert_eq!(a.snap_channel.as_deref(), Some("latest/stable"));
    assert_eq!(a.engine.as_deref(), Some("nvidia-gpu"));
    assert_eq!(a.model.as_deref(), Some(NEMOTRON_MODEL));
    assert_eq!(a.model_checksum.as_deref(), Some("9f86d081884c7d65"));
    // Validated and potential hardware are kept apart.
    assert_eq!(a.validated_hardware, [L40S]);
    assert_eq!(a.potential_hardware, [L40S_2, H100]);
    assert_eq!(a.endpoints[0].port, 80);
    assert!(a.health_checks.iter().any(|c| c == "streaming"));
    assert!(a.protected);

    // The provider snapshot exists under the requested name and is a
    // protected, managed artifact.
    assert!(r.h.cloud.snapshot_exists(&a.snapshot_id));
    let artifact = r.app.get_artifact(&a.snapshot_id).await.unwrap();
    assert!(artifact.protected && artifact.managed);
    assert_eq!(artifact.state, ArtifactState::Available);
    assert_eq!(artifact.os.as_deref(), Some("ubuntu 24.04"));
    assert!(
        artifact
            .health_evidence
            .unwrap()
            .contains("restore validation passed")
    );

    // Every temporary instance, volume and IP is gone, and verified.
    assert_eq!(r.h.billable_left(), 0);
    assert!(report.remaining.is_empty());
    assert_eq!(report.cleanup.len(), 2);
    assert!(report.cleanup.iter().all(|c| c.clean));
    assert_eq!(r.h.cloud.count(Op::CreateServer), 2, "build and restore");

    // Catalog record and environments.
    let record = r.app.inference_show("nemotron-root-v1").await.unwrap();
    assert_eq!(record.state, ApplianceState::Validated);
    assert!(record.build_deployment.is_none());
    let env = r.app.get_environment("nemotron").await.unwrap();
    assert_eq!(env.fixed_snapshot().unwrap().as_str(), a.snapshot_id);
    assert_eq!(env.chat.unwrap().model, NEMOTRON_MODEL);

    // The API key never reaches state, progress or the report.
    let dump = format!("{:?}{:?}", record, r.h.progress.text());
    assert!(!dump.contains(API_KEY_VALUE));
}

#[tokio::test]
async fn build_the_same_request_is_replayed_and_the_same_snapshot_is_never_rebuilt() {
    let r = rig();
    let first = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap();
    // A repeated request ID never builds twice: it is refused up front
    // because the snapshot exists, and nothing new is created.
    let servers = r.h.cloud.count(Op::CreateServer);
    let again = r
        .app
        .inference_build(&manifest(), full(), "b2")
        .await
        .unwrap_err();
    assert_eq!(again.kind, ErrorKind::Usage);
    assert!(again.message.contains("never rebuilt in place"));
    assert_eq!(r.h.cloud.count(Op::CreateServer), servers);
    assert_eq!(first.result.state, ApplianceState::Validated);
}

// --- hardware fallback ------------------------------------------------------------

#[tokio::test]
async fn fallback_uses_the_next_type_in_order_and_cleans_the_failed_attempt_first() {
    let r = rig();
    r.h.cloud.out_of_stock(L40S);
    let report = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap()
        .result;
    assert_eq!(report.state, ApplianceState::Validated);
    assert_eq!(report.hardware.as_deref(), Some(L40S_2));
    let a = report.artifact.unwrap();
    assert_eq!(a.validated_hardware, [L40S_2]);
    assert_eq!(a.potential_hardware, [L40S, H100]);
    // Nothing of the failed attempts is left, and no call left the zone.
    assert_eq!(r.h.billable_left(), 0);
    assert!(
        r.h.cloud
            .calls()
            .iter()
            .all(|(_, detail)| !detail.contains("fr-par-1") && !detail.contains("fr-par-3"))
    );
}

#[tokio::test]
async fn fallback_exhausted_fails_with_no_billable_resource_left() {
    let r = rig();
    for t in [L40S, L40S_2, H100] {
        r.h.cloud.out_of_stock(t);
    }
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(
        e.message.contains("out of stock") || e.kind != ErrorKind::Usage,
        "{e:?}"
    );
    assert_eq!(r.h.billable_left(), 0);
    assert!(
        r.h.cloud
            .snapshot_ids()
            .iter()
            .all(|s| s == NEMOTRON_SNAPSHOT)
    );
    let record = r.app.inference_show("nemotron").await.unwrap();
    assert_eq!(record.state, ApplianceState::Failed);
    assert!(record.artifact.is_none());
}

// --- failures ---------------------------------------------------------------------

#[tokio::test]
async fn failure_checks_before_any_mutation_secret_and_capabilities() {
    let r = rig();
    // A supplied certificate whose reference does not resolve. (The API
    // key needs no check: it is generated when the build starts.)
    let mut m = manifest();
    m.network.allow_plain_http = false;
    m.network.tls = Some(TlsSection {
        certificate_ref: "keyring:missing/cert".into(),
        private_key_ref: "keyring:missing/key".into(),
        public_host: None,
    });
    let e = r.app.inference_build(&m, full(), "b1").await.unwrap_err();
    assert!(
        matches!(e.kind, ErrorKind::Usage | ErrorKind::CapabilityUnsupported),
        "{e:?}"
    );
    assert!(r.h.cloud.mutations().is_empty());

    r.h.cloud.set_missing_ops(&[LogicalOp::SnapshotCreate]);
    let e = r
        .app
        .inference_build(&manifest(), full(), "b2")
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::CapabilityUnsupported);
    assert!(r.h.cloud.mutations().is_empty());
    assert!(r.app.inference_list().await.unwrap().is_empty());
}

#[tokio::test]
async fn failure_build_validation_destroys_the_runtime_and_captures_nothing() {
    let r = rig();
    r.recipe.fail_build_checks.store(true, Ordering::SeqCst);
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(e.message.contains("validation failed"), "{}", e.message);
    assert_eq!(r.h.billable_left(), 0);
    assert_eq!(r.recipe.count("prepare_capture"), 0);
    assert!(
        r.h.cloud
            .snapshot_ids()
            .iter()
            .all(|s| s == NEMOTRON_SNAPSHOT)
    );
    let record = r.app.inference_show("nemotron").await.unwrap();
    assert_eq!(record.state, ApplianceState::Failed);
    assert!(record.last_error.is_some());
}

#[tokio::test]
async fn failure_no_automatic_startup_after_reboot_fails_the_build() {
    let r = rig();
    r.recipe.fail_after_reboot.store(true, Ordering::SeqCst);
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(
        e.message.contains(check::AUTOSTART_AFTER_REBOOT),
        "{}",
        e.message
    );
    assert_eq!(r.h.billable_left(), 0);
    assert_eq!(r.recipe.count("prepare_capture"), 0);
}

#[tokio::test]
async fn failure_an_unconfirmed_reboot_is_not_taken_for_a_reboot() {
    let r = rig();
    r.recipe.boot_id_frozen.store(true, Ordering::SeqCst);
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(e.message.contains(check::REBOOT), "{}", e.message);
    assert_eq!(r.h.billable_left(), 0);
}

#[tokio::test]
async fn failure_an_endpoint_that_accepts_anonymous_requests_is_never_captured() {
    let r = rig();
    r.h.inference.set_appliance(Some(ApplianceSim {
        public_port: 80,
        model: NEMOTRON_MODEL.to_owned(),
        accept_anonymous: true,
        open_ports: Vec::new(),
        certificate: None,
    }));
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(
        e.message.contains(check::EXTERNAL_UNAUTHORIZED),
        "{}",
        e.message
    );
    assert_eq!(r.h.billable_left(), 0);
    assert_eq!(r.recipe.count("prepare_capture"), 0);
}

#[tokio::test]
async fn failure_a_backend_port_reachable_from_outside_is_never_captured() {
    let r = rig();
    r.h.inference.set_appliance(Some(ApplianceSim {
        public_port: 80,
        model: NEMOTRON_MODEL.to_owned(),
        accept_anonymous: false,
        open_ports: vec![8330],
        certificate: None,
    }));
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(
        e.message.contains(check::EXTERNAL_BACKEND_CLOSED),
        "{}",
        e.message
    );
    assert_eq!(r.h.billable_left(), 0);
}

#[tokio::test]
async fn failure_cleanup_on_failure_false_keeps_the_runtime_and_names_the_command() {
    let r = rig();
    r.recipe.fail_build_checks.store(true, Ordering::SeqCst);
    let mut m = manifest();
    m.lifecycle.cleanup_on_failure = false;
    let e = r.app.inference_build(&m, full(), "b1").await.unwrap_err();
    assert!(e.message.contains("kept for inspection"), "{}", e.message);
    assert_eq!(
        e.recovery.as_deref(),
        Some("scaleway-client inference-snap destroy --env nemotron")
    );
    assert!(r.h.billable_left() > 0);

    // `inference destroy` removes it and verifies.
    let destroyed = r
        .app
        .inference_destroy("nemotron", "d1")
        .await
        .unwrap()
        .result;
    assert_eq!(destroyed.destroyed.len(), 1);
    assert!(destroyed.destroyed[0].clean);
    assert!(destroyed.remaining.is_empty());
    assert_eq!(r.h.billable_left(), 0);
}

#[tokio::test]
async fn failure_snapshot_creation_fails_and_the_runtime_is_still_cleaned() {
    let r = rig();
    r.h.cloud.set_snapshots_fail(true);
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(
        e.message.contains("capture failed") || e.message.contains("snapshot"),
        "{}",
        e.message
    );
    assert_eq!(r.h.billable_left(), 0);
    let record = r.app.inference_show("nemotron").await.unwrap();
    assert_eq!(record.state, ApplianceState::Failed);
    assert!(record.artifact.is_none());
    assert!(
        r.app
            .inference_deploy("nemotron", false, "x1")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn failure_a_snapshot_is_not_validated_until_inference_works_from_the_restore() {
    let r = rig();
    r.recipe.fail_restored_checks.store(true, Ordering::SeqCst);
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(e.message.contains("NOT validated"), "{}", e.message);

    // Both temporary runtimes are gone. The snapshot is kept as evidence
    // and stays protected, but the appliance is not validated.
    assert_eq!(r.h.billable_left(), 0);
    let record = r.app.inference_show("nemotron").await.unwrap();
    assert_eq!(record.state, ApplianceState::Failed);
    let a = record.artifact.clone().unwrap();
    assert!(r.h.cloud.snapshot_exists(&a.snapshot_id));
    assert!(!record.restore_validation.unwrap().passed);

    // It cannot be deployed by accident.
    let refused = r
        .app
        .inference_deploy("nemotron-root-v1", false, "x1")
        .await
        .unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Usage);
    assert!(refused.message.contains("not validated"));
    assert_eq!(r.h.billable_left(), 0);
}

#[tokio::test]
async fn failure_a_restore_that_downloads_again_is_not_validated() {
    let r = rig();
    r.recipe
        .weights_change_on_restore
        .store(true, Ordering::SeqCst);
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(
        e.message.contains(check::WEIGHTS_MATCH_BUILD),
        "{}",
        e.message
    );
    assert_eq!(r.h.billable_left(), 0);
    assert_eq!(
        r.app.inference_show("nemotron").await.unwrap().state,
        ApplianceState::Failed
    );
}

#[tokio::test]
async fn failure_restore_provisioning_fails_and_the_build_runtime_is_cleaned() {
    let r = rig();
    r.recipe.stock_out_at_capture.store(true, Ordering::SeqCst);
    let e = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(
        e.message.contains("restore validation could not provision"),
        "{}",
        e.message
    );
    // No GPU attempt left anything behind, and the build runtime is gone.
    assert_eq!(r.h.billable_left(), 0);
    let record = r.app.inference_show("nemotron").await.unwrap();
    assert_eq!(record.state, ApplianceState::Failed);
    // The snapshot exists but was never proven: it stays unvalidated.
    assert!(record.artifact.is_some());
    assert!(record.restore_validation.is_none());
}

// --- step by step -----------------------------------------------------------------

#[tokio::test]
async fn steps_build_validate_capture_as_separate_commands() {
    let r = rig();
    let built = r
        .app
        .inference_build(
            &manifest(),
            InferenceBuildOptions {
                no_capture: true,
                skip_restore_validation: false,
            },
            "b1",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(built.state, ApplianceState::Built);
    assert!(built.artifact.is_none());
    assert_eq!(
        built.remaining.len(),
        1,
        "the build runtime is kept and reported"
    );
    assert!(r.h.billable_left() > 0);
    assert_eq!(r.recipe.count("prepare_capture"), 0);

    // Validate again on demand, without a reboot.
    let reboots = r.recipe.reboots();
    let v = r
        .app
        .inference_validate("nemotron", None, false, "v1")
        .await
        .unwrap()
        .result;
    assert!(v.passed && !v.rebooted);
    assert_eq!(r.recipe.reboots(), reboots);

    // Capture: snapshot, restore validation, registration, cleanup.
    let captured = r
        .app
        .inference_capture("nemotron", false, "c1")
        .await
        .unwrap()
        .result;
    assert_eq!(captured.state, ApplianceState::Validated);
    assert_eq!(r.h.billable_left(), 0);
    assert_eq!(captured.artifact.unwrap().validated_hardware, [L40S]);

    // A second capture is refused: the snapshot exists.
    let again = r
        .app
        .inference_capture("nemotron", false, "c2")
        .await
        .unwrap_err();
    assert_eq!(again.kind, ErrorKind::Usage);
}

#[tokio::test]
async fn steps_skipping_the_restore_validation_leaves_the_appliance_unvalidated() {
    let r = rig();
    let report = r
        .app
        .inference_build(
            &manifest(),
            InferenceBuildOptions {
                no_capture: false,
                skip_restore_validation: true,
            },
            "b1",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(report.state, ApplianceState::Captured);
    assert!(report.restore_validation.is_none());
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("not") && w.contains("validated"))
    );
    assert_eq!(r.h.billable_left(), 0);
    assert_eq!(r.h.cloud.count(Op::CreateServer), 1);

    let refused = r
        .app
        .inference_deploy("nemotron", false, "x1")
        .await
        .unwrap_err();
    assert!(refused.message.contains("not validated"));
    // An explicit override deploys it.
    let deployed = r
        .app
        .inference_deploy("nemotron", true, "x2")
        .await
        .unwrap()
        .result;
    assert!(deployed.validation.unwrap().passed);
}

// --- deploy and destroy -----------------------------------------------------------

#[tokio::test]
async fn deploy_from_the_artifact_injects_the_key_validates_and_destroy_keeps_the_snapshot() {
    let r = rig();
    let built = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap()
        .result;
    let snapshot = built.artifact.unwrap().snapshot_id;
    let finalized = r.recipe.count("restore_finalize");

    let deployed = r
        .app
        .inference_deploy("nemotron-root-v1", false, "x1")
        .await
        .unwrap()
        .result;
    assert_eq!(deployed.appliance, "nemotron");
    assert!(!deployed.reused);
    assert_eq!(deployed.hardware.as_deref(), Some(L40S));
    assert_eq!(deployed.model.as_deref(), Some(NEMOTRON_MODEL));
    assert!(deployed.endpoint.unwrap().ends_with(":80/v1"));
    assert!(
        deployed
            .billing_warning
            .contains("inference-snap destroy --env nemotron")
    );
    // The key is injected after boot, on every new instance.
    assert_eq!(r.recipe.count("restore_finalize"), finalized + 1);
    let v = deployed.validation.unwrap();
    assert!(v.passed && !v.rebooted);
    assert!(r.h.billable_left() > 0);

    // The runtime shows up as an ordinary deployment of the environment.
    let listed = r.app.list_deployments().await.unwrap();
    assert!(
        listed
            .iter()
            .any(|d| d.environment.as_str() == "nemotron" && d.state == DeploymentState::Ready)
    );

    let destroyed = r
        .app
        .inference_destroy("nemotron", "d1")
        .await
        .unwrap()
        .result;
    assert_eq!(destroyed.destroyed.len(), 1);
    assert!(destroyed.destroyed.iter().all(|c| c.clean));
    assert!(
        destroyed
            .snapshot_kept
            .unwrap()
            .contains("nemotron-root-v1")
    );
    assert_eq!(r.h.billable_left(), 0);
    // The protected snapshot survives every destroy.
    assert!(r.h.cloud.snapshot_exists(&snapshot));
    assert_eq!(r.h.cloud.count(Op::DeleteSnapshot), 0);
    assert_eq!(
        r.app.inference_show("nemotron").await.unwrap().state,
        ApplianceState::Validated
    );
}

#[tokio::test]
async fn deploy_falls_back_in_order_and_a_failed_validation_leaves_nothing_behind() {
    let r = rig();
    r.app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap();

    r.h.cloud.out_of_stock(L40S);
    let deployed = r
        .app
        .inference_deploy("nemotron", false, "x1")
        .await
        .unwrap()
        .result;
    assert_eq!(deployed.hardware.as_deref(), Some(L40S_2));
    r.app.inference_destroy("nemotron", "d1").await.unwrap();
    assert_eq!(r.h.billable_left(), 0);

    r.recipe.fail_restored_checks.store(true, Ordering::SeqCst);
    let e = r
        .app
        .inference_deploy("nemotron", false, "x2")
        .await
        .unwrap_err();
    assert!(e.message.contains("failed validation"), "{}", e.message);
    assert!(e.message.contains("destroyed"), "{}", e.message);
    assert_eq!(r.h.billable_left(), 0);
}

#[tokio::test]
async fn destroy_never_touches_foreign_resources() {
    let r = rig();
    r.h.cloud.add_foreign_server(
        "99999999-9999-9999-9999-999999999999",
        "someone-else",
        &[],
        true,
    );
    r.h.cloud
        .add_volume("88888888-8888-8888-8888-888888888888", "someone-else-data");
    r.app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap();
    r.app
        .inference_deploy("nemotron", false, "x1")
        .await
        .unwrap();
    r.app.inference_destroy("nemotron", "d1").await.unwrap();
    assert_eq!(
        r.h.cloud.server_ids(),
        ["99999999-9999-9999-9999-999999999999"]
    );
    assert_eq!(
        r.h.cloud.volume_ids(),
        ["88888888-8888-8888-8888-888888888888"]
    );
    assert!(r.h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
}

#[tokio::test]
async fn unknown_appliances_are_reported_plainly() {
    let r = rig();
    for e in [
        r.app.inference_show("nope").await.unwrap_err(),
        r.app
            .inference_validate("nope", None, false, "v")
            .await
            .unwrap_err(),
        r.app
            .inference_capture("nope", false, "c")
            .await
            .unwrap_err(),
        r.app
            .inference_deploy("nope", false, "x")
            .await
            .unwrap_err(),
        r.app.inference_destroy("nope", "d").await.unwrap_err(),
    ] {
        assert_eq!(e.kind, ErrorKind::Usage);
        assert!(e.message.contains("no inference appliance"));
    }
    assert!(r.h.cloud.mutations().is_empty());
}

// --- generated API keys -----------------------------------------------------------

async fn stored_key(r: &Rig, environment: &str) -> Option<String> {
    r.h.ports
        .credentials
        .resolve(&api_key_reference(environment))
        .await
        .ok()
        .map(|k| secrecy::ExposeSecret::expose_secret(&k).to_owned())
}

#[tokio::test]
async fn keys_a_full_build_generates_its_own_keys_and_forgets_them() {
    let r = rig();
    let report = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap()
        .result;
    // One key for the build runtime, another for the restore runtime.
    let keys = r.recipe.keys();
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert_ne!(keys[0], keys[1]);
    // Nothing runs any more: nothing to hand out, nothing kept.
    assert!(report.access.is_empty());
    assert_eq!(stored_key(&r, "nemotron-build").await, None);
    assert_eq!(stored_key(&r, "nemotron").await, None);
}

#[tokio::test]
async fn keys_a_kept_build_runtime_is_handed_out_with_its_key() {
    let r = rig();
    let options = InferenceBuildOptions {
        no_capture: true,
        ..full()
    };
    let report = r
        .app
        .inference_build(&manifest(), options, "b1")
        .await
        .unwrap()
        .result;
    assert_eq!(report.access.len(), 1);
    let access = &report.access[0];
    assert_eq!(access.environment, "nemotron-build");
    let key = access.api_key.clone().unwrap();
    assert_eq!(Some(key.clone()), stored_key(&r, "nemotron-build").await);
    assert_eq!(r.recipe.keys(), std::slice::from_ref(&key));
    assert!(access.endpoint.as_deref().unwrap().ends_with(":80/v1"));
    // The debug form never shows it.
    assert!(!format!("{access:?}").contains(&key));

    r.app.inference_destroy("nemotron", "d1").await.unwrap();
    assert_eq!(stored_key(&r, "nemotron-build").await, None);
    assert!(r.app.inference_access("nemotron").await.unwrap().is_empty());
}

#[tokio::test]
async fn keys_each_deployment_gets_a_new_key_that_is_returned_and_never_stored_in_state() {
    let r = rig();
    r.app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap();

    let first = r
        .app
        .inference_deploy("nemotron", false, "x1")
        .await
        .unwrap();
    let access = first.result.access.clone().unwrap();
    let key = access.api_key.clone().unwrap();
    assert!(key.len() >= 16);
    assert_eq!(access.deployment, first.result.deployment);
    assert_eq!(access.model.as_deref(), Some(NEMOTRON_MODEL));
    assert_eq!(access.tls_certificate_pem, None);
    assert_eq!(Some(key.clone()), stored_key(&r, "nemotron").await);
    // The guest was given exactly this key.
    assert_eq!(r.recipe.keys().last(), Some(&key));

    // The same request again replays the stored result. The stored result
    // holds no key; the answer still carries it, read from the key store.
    let replayed = r
        .app
        .inference_deploy("nemotron", false, "x1")
        .await
        .unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.result.access.unwrap().api_key, Some(key.clone()));
    let operation = r.app.operation_by_request("x1").await.unwrap().unwrap();
    assert!(!serde_json::to_string(&operation).unwrap().contains(&key));
    let record = r.app.inference_show("nemotron").await.unwrap();
    assert!(!serde_json::to_string(&record).unwrap().contains(&key));

    // Asking again later gives the same key.
    let shown = r.app.inference_access("nemotron").await.unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].api_key, Some(key.clone()));

    // Destroy forgets it; the next deployment has another one.
    r.app.inference_destroy("nemotron", "d1").await.unwrap();
    assert_eq!(stored_key(&r, "nemotron").await, None);
    let second = r
        .app
        .inference_deploy("nemotron", false, "x2")
        .await
        .unwrap()
        .result;
    let other = second.access.unwrap().api_key.unwrap();
    assert_ne!(other, key);
    r.app.inference_destroy("nemotron", "d2").await.unwrap();
    assert_eq!(r.h.billable_left(), 0);
}

#[tokio::test]
async fn keys_a_failed_deployment_leaves_no_key_behind() {
    let r = rig();
    r.app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap();
    r.recipe.fail_restored_checks.store(true, Ordering::SeqCst);
    r.app
        .inference_deploy("nemotron", false, "x1")
        .await
        .unwrap_err();
    assert_eq!(r.h.billable_left(), 0);
    assert_eq!(stored_key(&r, "nemotron").await, None);
}

// --- HTTPS with a generated certificate -------------------------------------------

fn https_rig() -> Rig {
    let recipe = Arc::new(FakeApplianceRecipe::self_signed());
    let h = Harness::with_installers(Arc::new(StaticInstallers::default().with(recipe.clone())));
    recipe.guest.set(h.guest.clone()).ok();
    recipe.cloud.set(h.cloud.clone()).ok();
    h.guest.on(&["true"], vec![guest_ok("")]);
    h.guest.on(&["systemctl", "reboot"], vec![guest_ok("")]);
    h.inference.set_appliance(Some(ApplianceSim {
        public_port: 443,
        model: NEMOTRON_MODEL.to_owned(),
        accept_anonymous: false,
        open_ports: Vec::new(),
        certificate: Some(FAKE_CERTIFICATE_PEM.to_owned()),
    }));
    let app = App::new(
        h.ports.clone(),
        test_config(),
        "test:1:0".into(),
        CancellationToken::new(),
    );
    Rig { h, app, recipe }
}

#[tokio::test]
async fn https_is_the_default_on_port_443_and_the_generated_certificate_is_trusted_and_returned() {
    let r = https_rig();
    let mut m = manifest();
    m.network.allow_plain_http = false;
    let report = r
        .app
        .inference_build(&m, full(), "b1")
        .await
        .unwrap()
        .result;
    assert_eq!(report.state, ApplianceState::Validated);
    let artifact = report.artifact.unwrap();
    assert_eq!(artifact.endpoints[0].port, 443);
    assert_eq!(artifact.endpoints[0].scheme, Scheme::Https);
    // The external checks ran through the certificate the guest reported;
    // the simulated endpoint refuses anything else.
    let v = report.restore_validation.unwrap();
    assert!(
        v.extra
            .iter()
            .any(|c| c.name == check::EXTERNAL_STREAMING && c.ok),
        "{:?}",
        v.failures()
    );

    let deployed = r
        .app
        .inference_deploy("nemotron", false, "x1")
        .await
        .unwrap()
        .result;
    let access = deployed.access.unwrap();
    assert!(access.endpoint.as_deref().unwrap().starts_with("https://"));
    assert!(access.endpoint.as_deref().unwrap().ends_with(":443/v1"));
    assert_eq!(
        access.tls_certificate_pem.as_deref(),
        Some(FAKE_CERTIFICATE_PEM)
    );
    assert_eq!(access.tls_certificate_sha256, Some("ab".repeat(32)));
    assert!(access.api_key.is_some());
    r.app.inference_destroy("nemotron", "d1").await.unwrap();
    assert_eq!(r.h.billable_left(), 0);
}

#[tokio::test]
async fn https_a_certificate_the_guest_did_not_report_fails_the_validation() {
    let r = https_rig();
    // The endpoint serves another certificate than the reported one.
    r.h.inference.set_appliance(Some(ApplianceSim {
        public_port: 443,
        model: NEMOTRON_MODEL.to_owned(),
        accept_anonymous: false,
        open_ports: Vec::new(),
        certificate: Some(
            "-----BEGIN CERTIFICATE-----\nb3RoZXI=\n-----END CERTIFICATE-----\n".into(),
        ),
    }));
    let mut m = manifest();
    m.network.allow_plain_http = false;
    let e = r.app.inference_build(&m, full(), "b1").await.unwrap_err();
    assert!(e.message.contains(check::EXTERNAL_MODELS), "{}", e.message);
    assert_eq!(r.h.billable_left(), 0);
    assert_eq!(r.recipe.count("prepare_capture"), 0);
}

// --- unified catalog --------------------------------------------------------------

#[tokio::test]
async fn catalog_a_validated_appliance_is_found_by_snap_model_or_purpose() {
    let r = rig();
    let built = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap()
        .result;
    let snapshot = built.artifact.unwrap().snapshot_id;
    for query in ["nemotron", "inference", NEMOTRON_MODEL, "nemotron-root-v1"] {
        let found = r
            .app
            .catalog_search(query, Some(EntityKind::Artifact), &[])
            .await
            .unwrap();
        let entry = found
            .iter()
            .find(|e| e.name == snapshot)
            .unwrap_or_else(|| panic!("{query}: {found:?}"));
        assert!(
            entry
                .description
                .contains("inference snap appliance nemotron")
        );
        assert!(entry.description.contains("validated by a restore"));
        assert!(entry.tags.iter().any(|t| t == "inference-snap-appliance"));
        assert_eq!(entry.details["model"], NEMOTRON_MODEL);
        assert_eq!(entry.details["snapshot_name"], "nemotron-root-v1");
        assert!(entry.details["deploy"].contains("inference-snap deploy --artifact nemotron"));
    }
}

// --- several instances, and removal -----------------------------------------------

#[tokio::test]
async fn instances_of_one_snapshot_are_independent_and_destroy_removes_them_all() {
    let r = rig();
    r.app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap();
    let mut keys = Vec::new();
    let mut deployments = Vec::new();
    for label in ["1", "2", "3"] {
        let out = r
            .app
            .inference_deploy_instance("nemotron", Some(label), &[], false, &format!("x{label}"))
            .await
            .unwrap()
            .result;
        assert!(!out.reused);
        let access = out.access.unwrap();
        assert_eq!(access.environment, format!("nemotron-{label}"));
        keys.push(access.api_key.unwrap());
        deployments.push(out.deployment);
    }
    // Three runtimes, three keys.
    deployments.dedup();
    assert_eq!(deployments.len(), 3);
    let mut unique = keys.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 3);
    assert_eq!(r.app.inference_access("nemotron").await.unwrap().len(), 3);
    // The same label again reuses its runtime and keeps its key.
    let again = r
        .app
        .inference_deploy_instance("nemotron", Some("2"), &[], false, "x2b")
        .await
        .unwrap()
        .result;
    assert!(again.reused);
    assert_eq!(again.access.unwrap().api_key.as_ref(), Some(&keys[1]));
    for bad in ["build", "A", "", "has-dash"] {
        assert!(
            r.app
                .inference_deploy_instance("nemotron", Some(bad), &[], false, "bad")
                .await
                .is_err(),
            "{bad}"
        );
    }

    // Removal is refused while anything runs.
    let e = r
        .app
        .inference_remove("nemotron", true, "rm0")
        .await
        .unwrap_err();
    assert!(e.message.contains("runtime"), "{}", e.message);

    let destroyed = r
        .app
        .inference_destroy("nemotron", "d1")
        .await
        .unwrap()
        .result;
    assert_eq!(destroyed.destroyed.len(), 3);
    assert!(destroyed.destroyed.iter().all(|c| c.clean));
    assert_eq!(r.h.billable_left(), 0);
    for label in ["1", "2", "3"] {
        assert_eq!(stored_key(&r, &format!("nemotron-{label}")).await, None);
    }
}

#[tokio::test]
async fn remove_deletes_the_snapshot_only_on_explicit_request_and_leaves_nothing() {
    let r = rig();
    let built = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap()
        .result;
    let snapshot = built.artifact.unwrap().snapshot_id;
    r.app
        .inference_deploy_instance("nemotron", Some("1"), &[], false, "x1")
        .await
        .unwrap();
    r.app.inference_destroy("nemotron", "d1").await.unwrap();

    // Without the explicit flag the protected snapshot stays.
    let e = r
        .app
        .inference_remove("nemotron", false, "rm1")
        .await
        .unwrap_err();
    assert!(e.message.contains("--delete-snapshot"), "{}", e.message);
    assert!(r.h.cloud.snapshot_exists(&snapshot));

    let removed = r
        .app
        .inference_remove("nemotron", true, "rm2")
        .await
        .unwrap()
        .result;
    assert!(removed.snapshot_deleted.unwrap().contains(&snapshot));
    assert!(!r.h.cloud.snapshot_exists(&snapshot));
    assert!(r.app.inference_list().await.unwrap().is_empty());
    let environments = r.app.list_environments().await.unwrap();
    assert!(environments.is_empty(), "{environments:?}");
    // Other snapshots are untouched.
    assert!(r.h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
}

#[tokio::test]
async fn instances_can_each_name_their_own_hardware() {
    let r = rig();
    r.app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap();
    let on_h100 = r
        .app
        .inference_deploy_instance("nemotron", Some("big"), &[H100.to_owned()], false, "x1")
        .await
        .unwrap()
        .result;
    assert_eq!(on_h100.hardware.as_deref(), Some(H100));
    // The default runtime has no label, so it cannot take a type list.
    let e = r
        .app
        .inference_deploy_instance("nemotron", None, &[H100.to_owned()], false, "x2")
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage);
    r.app.inference_destroy("nemotron", "d1").await.unwrap();
    assert_eq!(r.h.billable_left(), 0);
}

// --- estimates --------------------------------------------------------------------

#[tokio::test]
async fn estimates_are_given_before_a_run_and_updated_after_it() {
    use scwc_application::app_inference::op;
    let r = rig();
    // Before anything ran: the plan carries the shipped starting value for
    // a snap never built here, and says that it was not measured.
    let plan = r.app.inference_plan(&manifest()).await.unwrap();
    let before = plan.estimate.unwrap();
    assert_eq!(before.operation, op::BUILD);
    assert_eq!(before.subject, "nemotron-3-nano");
    assert_eq!(before.hardware.as_deref(), Some(L40S));
    assert!(before.duration_seconds.is_some());
    assert_eq!(before.samples, 0);
    assert!(
        before.basis.contains("not measured yet"),
        "{}",
        before.basis
    );
    assert!(before.note.contains("ESTIMATE"));
    // 200 GB of snapshot at the recorded storage price.
    assert!(before.storage_eur_per_day.unwrap() > 0.0);

    let built = r
        .app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap();
    let actual = built.result.actual.clone().unwrap();
    assert!(actual.duration_seconds > 0);
    // Two instances existed for part of the run.
    assert!(actual.compute_seconds >= actual.duration_seconds);
    assert_eq!(built.result.estimate.unwrap().samples, 0);

    // The file now holds one measured build of this snap on this hardware,
    // and the next plan uses it.
    let book = r.app.estimate_book().await;
    let (entry, _) = book
        .lookup(op::BUILD, "nemotron-3-nano", Some(L40S))
        .unwrap();
    assert_eq!(entry.samples, 1);
    assert_eq!(entry.duration_seconds, actual.duration_seconds);
    assert_eq!(entry.hardware, L40S);
    let after = r
        .app
        .inference_plan(&manifest())
        .await
        .unwrap()
        .estimate
        .unwrap();
    assert_eq!(after.samples, 1);
    assert_eq!(after.duration_seconds, Some(actual.duration_seconds));

    // Deploy: estimated before (it will keep running), measured after.
    let expected = r
        .app
        .inference_estimate("deploy", "nemotron", None)
        .await
        .unwrap();
    assert_eq!(expected.operation, op::DEPLOY);
    assert_eq!(expected.hardware.as_deref(), Some(L40S));
    let deployed = r
        .app
        .inference_deploy("nemotron", false, "x1")
        .await
        .unwrap()
        .result;
    assert!(deployed.estimate.is_some());
    assert!(deployed.actual.unwrap().duration_seconds > 0);
    // A replayed request is not a new run: nothing measured, nothing added.
    let replay = r
        .app
        .inference_deploy("nemotron", false, "x1")
        .await
        .unwrap();
    assert!(replay.replayed && replay.result.actual.is_none());
    let book = r.app.estimate_book().await;
    assert_eq!(
        book.lookup(op::DEPLOY, "nemotron-3-nano", Some(L40S))
            .unwrap()
            .0
            .samples,
        1
    );
    r.app.inference_destroy("nemotron", "d1").await.unwrap();
    assert!(
        r.app
            .inference_estimate("teleport", "nemotron", None)
            .await
            .is_err()
    );
    // A failed run teaches nothing.
    let r = rig();
    r.recipe.fail_build_checks.store(true, Ordering::SeqCst);
    r.app
        .inference_build(&manifest(), full(), "b1")
        .await
        .unwrap_err();
    assert!(
        r.app
            .estimate_book()
            .await
            .lookup(op::BUILD, "nemotron-3-nano", Some(L40S))
            .is_none_or(|(e, _)| e.subject == "*")
    );
}

// --- the shipped catalog of appliances --------------------------------------------

#[tokio::test]
async fn catalog_every_shipped_appliance_manifest_parses_validates_and_plans() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../appliances");
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = std::fs::read_to_string(&path).unwrap();
        let m = scwc_adapters_local::config::parse_inference_manifest(&text, &file)
            .unwrap_or_else(|e| panic!("{file}: {e:?}"));
        m.validate().unwrap_or_else(|e| panic!("{file}: {e:?}"));
        // The file is named after the snap, and holds no credential.
        assert_eq!(format!("{}.toml", m.inference.snap), file);
        assert!(
            !text.contains("api_key") && !text.contains("credential_ref"),
            "{file}"
        );
        // Each compiles to a build and to an appliance environment.
        let build = m.build_environment("default").unwrap();
        assert_eq!(build.installer.unwrap().recipe, RECIPE, "{file}");
        m.appliance_environment("default", "11111111-2222-3333-4444-555555555555", "m")
            .unwrap();
        names.push(m.inference.snap.clone());
    }
    names.sort();
    assert_eq!(names, ["nemotron-3-nano", "qwen3-6", "smollm2", "smollm3"]);
}
