#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! BUILD-02: the generic `script` recipe against the mock guest.

mod support;

use scwc_application::ports::{Installer, InstallerRegistry};
use scwc_domain::FailureClass;
use scwc_installers::builtin;
use scwc_test_support::{FakeGuest, guest_exit, guest_ok};
use secrecy::ExposeSecret;
use std::sync::Arc;
use support::*;

fn recipe() -> Arc<dyn Installer> {
    builtin().get("script", "1").unwrap()
}

fn guest() -> Arc<FakeGuest> {
    let g = Arc::new(FakeGuest::default());
    g.on(&["bash", "--version"], vec![guest_ok("GNU bash 5.2")]);
    g.on(&["true"], vec![guest_ok("")]);
    g.on(&["mkdir"], vec![guest_ok("")]);
    g.on(&["tee"], vec![guest_ok("")]);
    g.on(&["chmod"], vec![guest_ok("")]);
    g.on(&["sync"], vec![guest_ok("")]);
    g.on(&["date", "+%s"], vec![guest_ok("1797000000\n")]);
    g.on(
        &["bash", "/var/lib/scaleway-client/install.sh"],
        vec![guest_ok("step one\ninstalled\n")],
    );
    g.on(
        &["bash", "/var/lib/scaleway-client/validate.sh"],
        vec![guest_ok("all good\n")],
    );
    g
}

fn file(dir: &tempfile::TempDir, name: &str, body: &str) -> String {
    let path = dir.path().join(name);
    std::fs::write(&path, body).unwrap();
    path.to_string_lossy().into_owned()
}

#[tokio::test]
async fn build_02_script_is_uploaded_on_stdin_and_run_as_an_argument_vector() {
    let dir = tempfile::tempdir().unwrap();
    let script = file(&dir, "install.sh", "#!/bin/bash\necho installed\n");
    let g = guest();
    let c = ctx(&g, &[("script", &script)], &[]);
    recipe().preflight(&c).await.unwrap();
    let report = recipe().install(&c).await.unwrap();
    assert!(report.changed);
    assert!(report.log.join("\n").contains("script: installed"));

    let commands = g.commands.lock().unwrap().clone();
    let tee = commands.iter().find(|c| c.argv[0] == "tee").unwrap();
    // The content travels on stdin, never in the argument vector.
    assert_eq!(tee.argv, ["tee", "/var/lib/scaleway-client/install.sh"]);
    assert!(
        tee.stdin_secret
            .as_ref()
            .unwrap()
            .expose_secret()
            .contains("echo installed")
    );
    let run = commands
        .iter()
        .find(|c| c.argv == ["bash", "/var/lib/scaleway-client/install.sh"])
        .unwrap();
    assert!(run.sudo);
    assert_eq!(run.timeout_secs, 3600);
    // Nothing in the logs shows the script body.
    assert!(!report.log.join("\n").contains("#!/bin/bash"));
}

#[tokio::test]
async fn build_02_a_failing_script_fails_the_step() {
    let dir = tempfile::tempdir().unwrap();
    let script = file(&dir, "install.sh", "exit 3\n");
    let g = guest();
    g.on(
        &["bash", "/var/lib/scaleway-client/install.sh"],
        vec![guest_exit(3, "boom")],
    );
    let e = recipe()
        .install(&ctx(&g, &[("script", &script)], &[]))
        .await
        .unwrap_err();
    assert_eq!(e.step, "install");
    assert!(!e.gated);
    assert!(e.message.contains("exit 3"), "{}", e.message);
}

#[tokio::test]
async fn build_02_missing_or_bad_parameters_fail_before_any_guest_command() {
    let dir = tempfile::tempdir().unwrap();
    let script = file(&dir, "install.sh", "true\n");
    let empty = file(&dir, "empty.sh", "");
    let missing = dir.path().join("absent.sh").to_string_lossy().into_owned();
    let cases: Vec<Vec<(&str, &str)>> = vec![
        vec![],
        vec![("script", &missing)],
        vec![("script", &empty)],
        vec![("script", &script), ("timeout_secs", "1")],
        vec![("script", &script), ("sudo", "maybe")],
        vec![("script", &script), ("unknown", "x")],
        vec![("script", &script), ("validate", &missing)],
    ];
    for params in cases {
        let g = guest();
        let e = recipe()
            .preflight(&ctx(&g, &params, &[]))
            .await
            .unwrap_err();
        assert_eq!(e.class, FailureClass::Configuration, "{params:?}");
        assert!(g.argvs().is_empty(), "{params:?} reached the guest");
    }
}

#[tokio::test]
async fn build_02_validation_follows_the_validate_script_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let script = file(&dir, "install.sh", "true\n");
    let check = file(&dir, "validate.sh", "test -f /opt/app\n");

    // No validate script: the install exit code is the only evidence.
    let g = guest();
    let health = recipe()
        .validate(&ctx(&g, &[("script", &script)], &[]))
        .await
        .unwrap();
    assert!(health.is_healthy());
    assert_eq!(health.checks[0].name, "install-script");

    let params = [("script", script.as_str()), ("validate", check.as_str())];
    let g = guest();
    let health = recipe().validate(&ctx(&g, &params, &[])).await.unwrap();
    assert!(health.is_healthy());

    let g = guest();
    g.on(
        &["bash", "/var/lib/scaleway-client/validate.sh"],
        vec![guest_exit(1, "missing")],
    );
    let health = recipe().validate(&ctx(&g, &params, &[])).await.unwrap();
    assert!(!health.is_healthy());
    assert!(health.checks[0].detail.contains("exit 1"));
}

#[tokio::test]
async fn build_02_sudo_false_runs_without_sudo_and_capture_only_syncs() {
    let dir = tempfile::tempdir().unwrap();
    let script = file(&dir, "install.sh", "true\n");
    let g = guest();
    let c = ctx(&g, &[("script", &script), ("sudo", "false")], &[]);
    recipe().install(&c).await.unwrap();
    recipe().prepare_capture(&c).await.unwrap();
    assert!(g.commands.lock().unwrap().iter().all(|c| !c.sudo));
    assert_eq!(g.ran(&["sync"]), 1);
    assert!(recipe().descriptor().capture_supported);
    assert!(recipe().discover_endpoints(&c).await.unwrap().is_empty());
}
