//! Service lifecycle tests (design v2, sections 2, 5, 6 and 7): estimate,
//! deploy, use, suspend, resume, destroy, artifacts, budgets and leases.
//! Everything runs against fakes (QA-03): no cloud, no SSH, no network.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rust_decimal::Decimal;
use scwc_application::app::App;
use scwc_application::app_services::ManifestSource;
use scwc_application::budget::{BUDGET_RESERVATION_KIND, BudgetEngine, BudgetSettings};
use scwc_application::catalog::{ManifestFormat, SERVICE_INSTANCE_KIND};
use scwc_application::error::ErrorKind;
use scwc_application::guest::{JOB_HELPER_PATH, JobRequest, RUN_WRAPPER, RunRequest};
use scwc_application::lifecycle::deploy::DeployOptions;
use scwc_application::lifecycle::reconcile::ReconcileMode;
use scwc_application::ports::*;
use scwc_application::records::*;
use scwc_application::service::*;
use scwc_domain::*;
use scwc_test_support::*;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const TOKEN_VALUE: &str = API_KEY_VALUE;
const SMALL: &str = "GP1-XS";
const BIG: &str = "L40S-1-48G";

// --- rig ----------------------------------------------------------------------------

struct Rig {
    h: Harness,
    app: App,
    recipe: Arc<ScriptedInstaller>,
}

fn eur(cents: i64) -> Money {
    Money::new(
        Decimal::new(cents, 2),
        Currency::new("EUR").unwrap(),
        TaxTreatment::Excluded,
    )
    .unwrap()
}

fn product(rate_cents: i64, gpus: u32) -> ProductInfo {
    ProductInfo {
        availability: Availability::Available,
        hourly_rate: Some(eur(rate_cents)),
        architecture: Some("x86_64".into()),
        gpu_count: Some(gpus),
    }
}

/// Every guest command succeeds unless a longer prefix says otherwise.
fn guest_accepts_everything(h: &Harness) {
    h.guest.on(&["true"], vec![guest_ok("")]);
    h.guest.on(&["timeout"], vec![guest_ok("")]);
    h.guest.on(&["rm"], vec![guest_ok("")]);
    h.guest.on(&["curl"], vec![guest_ok("200")]);
}

fn rig() -> Rig {
    let recipe = Arc::new(ScriptedInstaller::new(true));
    let h = Harness::with_installers(Arc::new(StaticInstallers::default().with(recipe.clone())));
    guest_accepts_everything(&h);
    h.cloud.set_product(SMALL, Some(product(10, 0)));
    h.cloud.set_product(BIG, Some(product(140, 1)));
    let app = App::new(
        h.ports.clone(),
        test_config(),
        "test:1:0".into(),
        CancellationToken::new(),
    );
    Rig { h, app, recipe }
}

fn budget(h: &Harness) -> BudgetEngine {
    BudgetEngine::new(
        h.ports.clone(),
        BudgetSettings {
            scope: Some(h.scope()),
            stale_after_secs: 3600,
            ..Default::default()
        },
    )
}

fn wrapped(timeout_secs: u64, words: &[&str]) -> Vec<String> {
    let mut prefix: Vec<String> = ["timeout", "--signal=TERM", "--kill-after=5"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    prefix.push(timeout_secs.to_string());
    prefix.extend(
        ["bash", "-c", RUN_WRAPPER, "scwc-run", "-", "-"]
            .iter()
            .map(|s| (*s).to_owned()),
    );
    prefix.extend(words.iter().map(|s| (*s).to_owned()));
    prefix
}

fn on(h: &Harness, prefix: Vec<String>, responses: Vec<Result<GuestOutput, GuestError>>) {
    let prefix: Vec<&str> = prefix.iter().map(String::as_str).collect();
    h.guest.on(&prefix, responses);
}

/// Wrapped guest commands, without the fixed wrapper.
fn user_commands(h: &Harness) -> Vec<Vec<String>> {
    h.guest
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| {
            let a = &c.argv;
            a.len() > 10 && a[0] == "timeout" && a[4] == "bash" && a[6] == RUN_WRAPPER
        })
        .map(|c| c.argv[10..].to_vec())
        .collect()
}

fn ran(h: &Harness, first: &[&str]) -> usize {
    user_commands(h)
        .iter()
        .filter(|c| c.len() >= first.len() && c.iter().zip(first).all(|(a, b)| a == b))
        .count()
}

const APT_INSTALL: [&str; 4] = [
    "env",
    "DEBIAN_FRONTEND=noninteractive",
    "apt-get",
    "install",
];

// --- manifests ------------------------------------------------------------------------

const HARDWARE: &str = r#"
schema = "scaleway-client/v1"
kind = "hardware"
name = "cpu-pair"
version = "1.0.0"
description = "Small first, then a GPU type"
tags = ["demo"]
[[candidates]]
type = "GP1-XS"
[[candidates]]
type = "L40S-1-48G"
"#;

const APPLICATION: &str = r#"
schema = "scaleway-client/v1"
kind = "application"
name = "web"
version = "1.0.0"
description = "A web server"
tags = ["web", "demo"]
[install]
packages = ["nginx"]
[[install.steps]]
name = "configure"
run = "echo \"$API_TOKEN\" > /etc/web/token"
sudo = true
timeout_secs = 77
[env]
MODE = "production"
[secret_env]
API_TOKEN = "keyring:scaleway-client/nemotron-api-key"
[start]
run = "systemctl start nginx"
timeout_secs = 33
[stop]
run = "systemctl stop nginx"
timeout_secs = 34
[[health]]
name = "http"
kind = "http"
port = 8080
path = "/healthz"
retries = 2
interval_secs = 1
[[endpoints]]
name = "web"
scheme = "http"
port = 8080
base_path = "/"
[capture]
supported = true
prepare = "sync"
"#;

fn service(name: &str, extra: &str) -> String {
    format!(
        r#"
schema = "scaleway-client/v1"
kind = "service"
name = "{name}"
version = "1.0.0"
description = "Web demo"
tags = ["web", "demo"]
{extra}
"#
    )
}

const SSH: &str = "[ssh]\nuser = \"root\"\nkey_ref = \"/home/me/.ssh/id_ed25519\"\n";

fn web(name: &str, mode: &str, policy: &str) -> String {
    service(
        name,
        &format!(
            "hardware = \"cpu-pair\"\napplication = \"web\"\n[base]\nimage = \"ubuntu_noble\"\n{SSH}[policy]\nlease_secs = 3600\nidle_timeout_secs = 1800\nsuspend_mode = \"{mode}\"\n{policy}"
        ),
    )
}

async fn register(r: &Rig, text: &str) {
    let id = format!("reg-{}", OperationId::generate());
    r.app
        .catalog_register(
            &ManifestSource::Text {
                text: text.to_owned(),
                format: ManifestFormat::Toml,
                base_dir: None,
            },
            None,
            &id,
        )
        .await
        .unwrap();
}

/// A rig with the hardware, the application and one service registered.
async fn rig_with(name: &str, mode: &str, policy: &str) -> Rig {
    let r = rig();
    register(&r, HARDWARE).await;
    register(&r, APPLICATION).await;
    register(&r, &web(name, mode, policy)).await;
    r
}

/// Equal within a few seconds. A running operation has a cancellation
/// watcher that sleeps on the (fake) clock, so the clock drifts slightly
/// whenever an operation runs.
fn near(got: Option<Timestamp>, wanted: Timestamp) -> bool {
    got.is_some_and(|t| (wanted.seconds() - t.seconds()).abs() <= 10)
}

fn rid(prefix: &str) -> String {
    format!("{prefix}-{}", OperationId::generate())
}

async fn deploy(r: &Rig, name: &str) -> ServiceDeployResult {
    r.app
        .service_deploy(name, DeployServiceOptions::default(), &rid("deploy"))
        .await
        .unwrap()
        .result
}

async fn instance(r: &Rig, id: &ServiceInstanceId) -> ServiceInstance {
    r.app
        .service_status(&id.to_string(), false)
        .await
        .unwrap()
        .instance
}

async fn open_reservations(h: &Harness) -> usize {
    h.ports
        .catalog
        .list_documents(BUDGET_RESERVATION_KIND)
        .await
        .unwrap()
        .len()
}

async fn journal_kinds(h: &Harness, deployment: &DeploymentId) -> Vec<MutationKind> {
    let mut kinds = Vec::new();
    for attempt in h.ports.catalog.list_attempts(deployment).await.unwrap() {
        for entry in h
            .ports
            .journal
            .entries_for_attempt(&attempt.id)
            .await
            .unwrap()
        {
            assert_ne!(
                entry.status,
                JournalStatus::Intended,
                "an intent without an outcome"
            );
            kinds.push(entry.intent.kind);
        }
    }
    kinds
}

// --- end to end ------------------------------------------------------------------------

#[tokio::test]
async fn svc_end_to_end_stop_mode_discover_estimate_deploy_execute_suspend_resume_destroy() {
    let r = rig_with("web-demo", "stop", "reuse = true\n").await;
    let h = &r.h;

    // Discover.
    let found = r
        .app
        .catalog_search("web", Some(EntityKind::Service), &[])
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "web-demo");

    // Estimate: read only.
    let estimate = r
        .app
        .service_estimate("web-demo", Decimal::from(10), Some("claude"))
        .await
        .unwrap();
    assert_eq!(estimate.candidates.len(), 2);
    let first = &estimate.candidates[0];
    assert_eq!(first.commercial_type.as_str(), SMALL);
    assert_eq!(first.zone, h.profile.zone);
    assert_eq!(first.availability, Availability::Available);
    assert_eq!(first.hourly_rate, Some(eur(10)));
    assert_eq!(first.rate_provenance, Some(RateProvenance::VerifiedRate));
    assert_eq!(first.compute_cost, Some(eur(100)));
    assert_eq!(first.budget, Some(SpendDecision::Allowed));
    assert_eq!(estimate.candidates[1].compute_cost, Some(eur(1400)));
    assert_eq!(estimate.cheapest_allowed, Some(1));
    assert!(estimate.residual_note.contains("volume and public IP bill"));
    assert!(
        h.cloud.mutations().is_empty(),
        "an estimate mutated the cloud"
    );
    assert_eq!(open_reservations(h).await, 0);
    assert!(
        h.ports
            .catalog
            .list_audit(100, Some("budget.decision"))
            .await
            .unwrap()
            .is_empty(),
        "a preview wrote an audit entry"
    );

    // Deploy: clean image, so the application is installed.
    let deployed = deploy(&r, "web-demo").await;
    let id = deployed.instance.id;
    assert!(!deployed.reused);
    assert_eq!(deployed.instance.state, ServiceState::Ready);
    assert_eq!(deployed.instance.hardware.as_ref().unwrap().as_str(), SMALL);
    assert_eq!(deployed.instance.hourly_rate, Some(eur(10)));
    assert_eq!(deployed.instance.endpoints.len(), 1);
    assert!(
        deployed.instance.endpoints[0].url.starts_with("http://"),
        "{:?}",
        deployed.instance.endpoints
    );
    assert!(deployed.instance.endpoints[0].url.ends_with(":8080"));
    assert!(deployed.health.as_ref().unwrap().is_healthy());
    let steps: Vec<String> = deployed
        .install
        .as_ref()
        .unwrap()
        .steps
        .iter()
        .map(|s| s.step.clone())
        .collect();
    assert_eq!(steps, ["packages", "step:configure", "start"]);
    assert!(near(
        deployed.instance.lease_expires_at,
        h.clock.now().plus_secs(3600)
    ));
    assert_eq!(h.cloud.server_ids().len(), 1);
    let server = h.cloud.server_ids()[0].clone();
    assert!(h.cloud.server_running(&server));
    assert_eq!(
        open_reservations(h).await,
        0,
        "the reservation was not released"
    );
    let deployment = deployed.instance.deployment.unwrap();
    let record = h
        .ports
        .catalog
        .get_deployment(&deployment)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.environment.as_str(), "svc-web-demo");
    assert_eq!(record.state, DeploymentState::Ready);

    // Execute: on the guest of the instance, and it counts as a use.
    on(h, wrapped(120, &["uname"]), vec![guest_ok("Linux\n")]);
    h.clock.advance(500);
    let run = r
        .app
        .service_execute(&id.to_string(), &RunRequest::argv(["uname", "-s"]))
        .await
        .unwrap();
    assert_eq!(run.result.exit_code, 0);
    assert_eq!(run.result.stdout, "Linux");
    assert!(near(instance(&r, &id).await.last_used_at, h.clock.now()));

    // Compute time runs while the instance is ready.
    let c0 = r
        .app
        .service_status(&id.to_string(), false)
        .await
        .unwrap()
        .compute_secs;
    h.clock.advance(1000);
    let status = r.app.service_status(&id.to_string(), false).await.unwrap();
    assert!((c0 + 1000..=c0 + 1010).contains(&status.compute_secs));
    assert_eq!(status.deployment.as_ref().unwrap().id, deployment);
    assert!(status.estimated_compute_cost.is_some());
    assert!(status.cost_note.contains("ESTIMATE"));
    assert_eq!(status.residual.len(), 2, "{:?}", status.residual);

    // Suspend: the server stops; the volume and the IP stay and bill.
    let suspended = r
        .app
        .service_suspend(
            &id.to_string(),
            "end of day",
            Some("claude"),
            &rid("suspend"),
        )
        .await
        .unwrap()
        .result;
    assert_eq!(suspended.mode, SuspendMode::Stop);
    assert_eq!(suspended.instance.state, ServiceState::Suspended);
    assert!(suspended.artifact.is_none());
    assert!(!h.cloud.server_running(&server));
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(h.cloud.volume_ids().len(), 1);
    assert_eq!(h.cloud.ip_ids().len(), 1);
    assert_eq!(suspended.residual.len(), 2, "{:?}", suspended.residual);
    assert!(suspended.residual.iter().all(|n| n.contains("still bills")));
    assert!(!suspended.instance.compute_running());
    // The application was stopped cleanly first (its stop timeout is 34).
    assert_eq!(
        h.guest
            .ran(&["timeout", "--signal=TERM", "--kill-after=5", "34"]),
        1
    );
    // The deployment stays Ready, and the stop is journaled.
    let record = h
        .ports
        .catalog
        .get_deployment(&deployment)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.state, DeploymentState::Ready);
    assert!(
        journal_kinds(h, &deployment)
            .await
            .contains(&MutationKind::StopServer)
    );

    // A suspended instance has no guest.
    let err = r
        .app
        .service_execute(&id.to_string(), &RunRequest::argv(["uname"]))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Usage);
    assert!(err.recovery.unwrap().contains("service resume"));

    // Suspended time is not compute time.
    let c1 = r
        .app
        .service_status(&id.to_string(), false)
        .await
        .unwrap()
        .compute_secs;
    h.clock.advance(5000);
    assert_eq!(
        r.app
            .service_status(&id.to_string(), false)
            .await
            .unwrap()
            .compute_secs,
        c1
    );

    // Resume: the same server starts again; nothing is installed twice.
    let installs = ran(h, &APT_INSTALL);
    let starts = h.cloud.count(Op::StartServer);
    let resumed = r
        .app
        .service_resume(&id.to_string(), None, &rid("resume"))
        .await
        .unwrap()
        .result;
    assert_eq!(resumed.instance.state, ServiceState::Ready);
    assert!(resumed.health.unwrap().is_healthy());
    assert!(h.cloud.server_running(&server));
    assert_eq!(h.cloud.server_ids(), std::slice::from_ref(&server));
    assert_eq!(h.cloud.count(Op::StartServer), starts + 1);
    assert_eq!(ran(h, &APT_INSTALL), installs);
    assert_eq!(resumed.instance.deployment, Some(deployment));
    assert_eq!(open_reservations(h).await, 0);
    let c2 = r
        .app
        .service_status(&id.to_string(), false)
        .await
        .unwrap()
        .compute_secs;
    assert!(c2 - c1 < 600, "suspended time was counted: {c1} -> {c2}");
    h.clock.advance(200);
    let c3 = r
        .app
        .service_status(&id.to_string(), false)
        .await
        .unwrap()
        .compute_secs;
    assert!((c2 + 200..=c2 + 210).contains(&c3), "{c2} -> {c3}");
    assert_eq!(resumed.instance.compute.len(), 2);

    // Destroy: nothing billable is left.
    let destroyed = r
        .app
        .service_destroy(
            &id.to_string(),
            DestroyOptions::default(),
            None,
            &rid("destroy"),
        )
        .await
        .unwrap()
        .result;
    assert_eq!(destroyed.instance.state, ServiceState::Destroyed);
    assert!(destroyed.cleanup.unwrap().is_clean());
    assert!(destroyed.kept_artifacts.is_empty());
    assert_eq!(h.billable_left(), 0);
    assert!(!destroyed.instance.compute_running());
    assert!(
        r.app
            .service_list(&InstanceFilter::default())
            .await
            .unwrap()
            .is_empty()
    );
    let all = r
        .app
        .service_list(&InstanceFilter {
            include_destroyed: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(all.len(), 1);

    // Each step left an audit line.
    for action in [
        "service.deploy",
        "service.suspend",
        "service.resume",
        "service.destroy",
    ] {
        let entries = h.ports.catalog.list_audit(10, Some(action)).await.unwrap();
        assert_eq!(entries.len(), 1, "{action}");
        assert_eq!(entries[0].decision, "done", "{action}");
    }
}

#[tokio::test]
async fn svc_end_to_end_release_mode_keeps_only_the_snapshot_and_resumes_from_it() {
    let r = rig_with("web-rel", "release", "").await;
    let h = &r.h;
    let deployed = deploy(&r, "web-rel").await;
    let id = deployed.instance.id;
    let first = deployed.instance.deployment.unwrap();
    assert_eq!(deployed.instance.suspend_mode, SuspendMode::Release);
    let before = h.cloud.snapshot_ids().len();

    // Suspend: snapshot, then the runtime is destroyed.
    let suspended = r
        .app
        .service_suspend(&id.to_string(), "idle", None, &rid("suspend"))
        .await
        .unwrap()
        .result;
    assert_eq!(suspended.instance.state, ServiceState::Suspended);
    let snapshot = suspended.artifact.clone().unwrap();
    assert_eq!(
        suspended
            .instance
            .retained_artifact
            .as_ref()
            .unwrap()
            .as_str(),
        snapshot
    );
    assert_eq!(suspended.instance.deployment, None);
    assert_eq!(suspended.instance.past_deployments, [first]);
    assert_eq!(h.billable_left(), 0, "only the snapshot may bill");
    assert_eq!(h.cloud.snapshot_ids().len(), before + 1);
    assert!(h.cloud.snapshot_exists(&snapshot));
    assert!(suspended.residual[0].contains("snapshot storage"));
    // The guest was prepared before the snapshot, and the snapshot is a
    // managed, registered artifact.
    let artifact = r.app.get_artifact(&snapshot).await.unwrap();
    assert!(artifact.managed);
    assert_eq!(artifact.state, ArtifactState::Available);
    assert_eq!(artifact.application.as_deref(), Some("web"));
    assert_eq!(artifact.application_version.as_deref(), Some("1.0.0"));
    // While the instance holds it, the generic artifact deletion refuses.
    let err = r
        .app
        .delete_artifact(None, &snapshot, true, &rid("delete"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(err.message.contains("service instance"), "{}", err.message);
    assert!(h.cloud.snapshot_exists(&snapshot));

    // Resume: a new runtime from the snapshot. No install; start, health.
    let installs = ran(h, &APT_INSTALL);
    let resumed = r
        .app
        .service_resume(&id.to_string(), None, &rid("resume"))
        .await
        .unwrap()
        .result;
    assert_eq!(resumed.instance.state, ServiceState::Ready);
    let second = resumed.instance.deployment.unwrap();
    assert_ne!(second, first);
    assert_eq!(
        ran(h, &APT_INSTALL),
        installs,
        "installed again on a restored disk"
    );
    assert_eq!(h.cloud.server_ids().len(), 1);
    let volumes = h.ports.inventory.list_volumes(&h.scope()).await.unwrap();
    assert_eq!(volumes.len(), 1);
    assert_eq!(
        volumes[0].parent_snapshot.as_ref().unwrap().as_str(),
        snapshot
    );
    assert!(h.cloud.snapshot_exists(&snapshot));
    assert_eq!(resumed.instance.compute.len(), 2);
    assert_eq!(open_reservations(h).await, 0);

    // Destroy keeps the snapshot and says that it still bills.
    let destroyed = r
        .app
        .service_destroy(
            &id.to_string(),
            DestroyOptions::default(),
            None,
            &rid("destroy"),
        )
        .await
        .unwrap()
        .result;
    assert_eq!(destroyed.instance.state, ServiceState::Destroyed);
    assert_eq!(h.billable_left(), 0);
    assert!(destroyed.deleted_artifacts.is_empty());
    assert_eq!(destroyed.kept_artifacts.len(), 1);
    assert_eq!(destroyed.kept_artifacts[0].artifact, snapshot);
    assert!(destroyed.kept_artifacts[0].note.contains("still bills"));
    assert!(h.cloud.snapshot_exists(&snapshot));
    assert_eq!(
        destroyed
            .instance
            .retained_artifact
            .as_ref()
            .unwrap()
            .as_str(),
        snapshot
    );

    // Only the explicit flag deletes it.
    let deleted = r
        .app
        .service_destroy(
            &id.to_string(),
            DestroyOptions {
                delete_retained: true,
            },
            None,
            &rid("destroy-all"),
        )
        .await
        .unwrap()
        .result;
    assert_eq!(deleted.deleted_artifacts, std::slice::from_ref(&snapshot));
    assert!(deleted.kept_artifacts.is_empty());
    assert!(!h.cloud.snapshot_exists(&snapshot));
    assert_eq!(deleted.instance.retained_artifact, None);
    assert_eq!(
        r.app.get_artifact(&snapshot).await.unwrap().state,
        ArtifactState::Deleted
    );
}

#[tokio::test]
async fn svc_a_second_release_suspend_keeps_the_earlier_snapshot_until_asked() {
    let r = rig_with("web-rel", "release", "").await;
    let h = &r.h;
    let id = deploy(&r, "web-rel").await.instance.id.to_string();
    let suspend = |n: u32| {
        let (app, id) = (r.app.clone(), id.clone());
        async move {
            app.service_suspend(&id, "idle", None, &format!("suspend-{n}"))
                .await
                .unwrap()
                .result
        }
    };
    let s1 = suspend(1).await.artifact.unwrap();
    r.app
        .service_resume(&id, None, &rid("resume"))
        .await
        .unwrap();
    let second = suspend(2).await;
    let s2 = second.artifact.clone().unwrap();
    assert_ne!(s1, s2);
    assert_eq!(second.instance.superseded_artifacts[0].as_str(), s1);
    assert!(
        second.warnings.iter().any(|w| w.contains(&s1)),
        "{:?}",
        second.warnings
    );
    assert!(h.cloud.snapshot_exists(&s1) && h.cloud.snapshot_exists(&s2));

    let destroyed = r
        .app
        .service_destroy(
            &id,
            DestroyOptions {
                delete_retained: true,
            },
            None,
            &rid("destroy"),
        )
        .await
        .unwrap()
        .result;
    assert_eq!(destroyed.deleted_artifacts, [s2.clone(), s1.clone()]);
    assert!(!h.cloud.snapshot_exists(&s1) && !h.cloud.snapshot_exists(&s2));
    assert_eq!(h.billable_left(), 0);
}

// --- bases and fallback ------------------------------------------------------------------

#[tokio::test]
async fn svc_snapshot_base_runs_start_and_health_only_and_never_changes_zone() {
    let r = rig();
    let h = &r.h;
    register(
        &r,
        &HARDWARE
            .replace("cpu-pair", "cpu-zonal")
            .replace("[[candidates]]\ntype = \"L40S-1-48G\"\n", ""),
    )
    .await;
    register(&r, APPLICATION).await;
    register(
        &r,
        &service(
            "web-snap",
            &format!(
                "hardware = \"cpu-zonal\"\napplication = \"web\"\n[base]\nsnapshot = \"{NEMOTRON_SNAPSHOT}\"\n{SSH}"
            ),
        ),
    )
    .await;
    // A later hardware version lists another zone first. The service
    // refers to the hardware without a version, so it now sees it.
    register(
        &r,
        r#"
schema = "scaleway-client/v1"
kind = "hardware"
name = "cpu-zonal"
version = "1.1.0"
[[candidates]]
type = "L40S-1-48G"
zone = "fr-par-1"
[[candidates]]
type = "GP1-XS"
"#,
    )
    .await;

    let estimate = r
        .app
        .service_estimate("web-snap", Decimal::ONE, None)
        .await
        .unwrap();
    let note = estimate.candidates[0].skipped.as_ref().unwrap();
    assert!(
        note.contains("zone fallback is allowed only for an image base"),
        "{note}"
    );
    assert_eq!(estimate.candidates[0].budget, None);
    assert_eq!(estimate.cheapest_allowed, Some(2));

    let deployed = deploy(&r, "web-snap").await;
    assert_eq!(deployed.instance.state, ServiceState::Ready);
    assert_eq!(deployed.instance.zone, h.profile.zone);
    assert_eq!(deployed.instance.hardware.as_ref().unwrap().as_str(), SMALL);
    // The other zone was skipped, explicitly, and never tried.
    assert_eq!(deployed.skipped.len(), 1);
    assert_eq!(deployed.skipped[0].stage, "zone");
    assert_eq!(deployed.skipped[0].zone.as_str(), "fr-par-1");
    assert!(deployed.skipped[0].reason.contains("snapshot"));
    let created: Vec<String> = h
        .cloud
        .calls()
        .into_iter()
        .filter(|(op, _)| *op == Op::CreateServer)
        .map(|(_, target)| target)
        .collect();
    assert_eq!(created, [SMALL]);
    // The disk already holds the application: no install, only start.
    assert!(deployed.install.is_none());
    assert_eq!(ran(h, &APT_INSTALL), 0);
    assert_eq!(
        h.guest
            .ran(&["timeout", "--signal=TERM", "--kill-after=5", "33"]),
        1
    );
    assert!(deployed.health.unwrap().is_healthy());
    let volumes = h.ports.inventory.list_volumes(&h.scope()).await.unwrap();
    assert_eq!(
        volumes[0].parent_snapshot.as_ref().unwrap().as_str(),
        NEMOTRON_SNAPSHOT
    );
}

#[tokio::test]
async fn life_04_hardware_fallback_on_capacity_selects_the_next_candidate() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    h.cloud.out_of_stock(SMALL);
    let deployed = deploy(&r, "web-demo").await;
    assert_eq!(deployed.instance.state, ServiceState::Ready);
    assert_eq!(deployed.instance.hardware.as_ref().unwrap().as_str(), BIG);
    assert_eq!(deployed.instance.hourly_rate, Some(eur(140)));
    assert_eq!(deployed.instance.gpu_count, 1);
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(
        h.cloud.server_type(&h.cloud.server_ids()[0]).as_deref(),
        Some(BIG)
    );
    // One deployment, two attempts: the lifecycle's own fallback.
    let attempts = h
        .ports
        .catalog
        .list_attempts(&deployed.instance.deployment.unwrap())
        .await
        .unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].failure_class, Some(FailureClass::Capacity));
}

const ZONED: &str = r#"
[[candidates]]
type = "GP1-XS"
zone = "fr-par-1"
[[candidates]]
type = "L40S-1-48G"
"#;

#[tokio::test]
async fn inv_7_zone_fallback_happens_for_an_image_base_after_capacity_exhaustion() {
    let r = rig();
    let h = &r.h;
    register(&r, APPLICATION).await;
    register(
        &r,
        &service(
            "web-zones",
            &format!("application = \"web\"\n{ZONED}[base]\nimage = \"ubuntu_noble\"\n{SSH}"),
        ),
    )
    .await;
    h.cloud.out_of_stock(SMALL);
    let deployed = deploy(&r, "web-zones").await;
    assert_eq!(deployed.instance.state, ServiceState::Ready);
    // Zones are tried in the order they first appear; the second one won.
    assert_eq!(deployed.instance.zone.as_str(), "fr-par-2");
    assert_eq!(deployed.instance.hardware.as_ref().unwrap().as_str(), BIG);
    let capacity: Vec<&SkippedCandidate> = deployed
        .skipped
        .iter()
        .filter(|s| s.stage == "capacity")
        .collect();
    assert_eq!(capacity.len(), 1);
    assert_eq!(capacity[0].zone.as_str(), "fr-par-1");
    // One environment per zone tried, through the ordinary lifecycle.
    let deployments = h.ports.catalog.list_deployments().await.unwrap();
    let mut seen: Vec<(String, String, DeploymentState)> = deployments
        .iter()
        .map(|d| (d.environment.to_string(), d.zone.to_string(), d.state))
        .collect();
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        seen,
        [
            (
                "svc-web-zones".to_owned(),
                "fr-par-2".to_owned(),
                DeploymentState::Ready
            ),
            (
                "svc-web-zones-fr-par-1".to_owned(),
                "fr-par-1".to_owned(),
                DeploymentState::Closed
            ),
        ]
    );
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(open_reservations(h).await, 0);
}

#[tokio::test]
async fn svc_capacity_exhausted_everywhere_fails_and_leaves_nothing() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    h.cloud.out_of_stock(SMALL);
    h.cloud.out_of_stock(BIG);
    let err = r
        .app
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::CapacityExhausted);
    assert_eq!(h.billable_left(), 0);
    assert_eq!(open_reservations(h).await, 0);
    let all = r
        .app
        .service_list(&InstanceFilter::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state, ServiceState::Failed);
    assert_eq!(all[0].deployment, None);
    // A failed instance does not count against max_instances.
    h.cloud.clear_scripts();
    let again = deploy(&r, "web-demo").await;
    assert_eq!(again.instance.state, ServiceState::Ready);
}

// --- budget ------------------------------------------------------------------------------

const BIG_FIRST: &str = r#"
[[candidates]]
type = "L40S-1-48G"
[[candidates]]
type = "GP1-XS"
"#;

async fn rig_big_first() -> Rig {
    let r = rig();
    register(&r, APPLICATION).await;
    register(
        &r,
        &service(
            "web-any",
            &format!("application = \"web\"\n{BIG_FIRST}[base]\nimage = \"ubuntu_noble\"\n{SSH}"),
        ),
    )
    .await;
    r
}

#[tokio::test]
async fn svc_a_candidate_refused_by_budget_is_skipped_for_a_cheaper_one() {
    let r = rig_big_first().await;
    let h = &r.h;
    let mut policy = BudgetPolicy::new("ceiling", BudgetScope::Project);
    policy.max_hourly_price = Some(eur(50));
    budget(h).set(&policy, "cli").await.unwrap();

    // The estimate already says so, and picks the cheaper one.
    let estimate = r
        .app
        .service_estimate("web-any", Decimal::ONE, None)
        .await
        .unwrap();
    assert!(matches!(
        estimate.candidates[0].budget,
        Some(SpendDecision::Rejected { .. })
    ));
    assert_eq!(estimate.candidates[1].budget, Some(SpendDecision::Allowed));
    assert_eq!(estimate.cheapest_allowed, Some(2));

    let deployed = deploy(&r, "web-any").await;
    assert_eq!(deployed.instance.hardware.as_ref().unwrap().as_str(), SMALL);
    assert_eq!(deployed.skipped.len(), 1);
    assert_eq!(deployed.skipped[0].commercial_type.as_str(), BIG);
    assert_eq!(deployed.skipped[0].stage, "budget");
    assert!(
        deployed.skipped[0]
            .reason
            .contains("exceeds max_hourly_price"),
        "{}",
        deployed.skipped[0].reason
    );
    // The refused type was never asked of the cloud.
    let created: Vec<String> = h
        .cloud
        .calls()
        .into_iter()
        .filter(|(op, _)| *op == Op::CreateServer)
        .map(|(_, target)| target)
        .collect();
    assert_eq!(created, [SMALL]);
    // Every decision is in the audit trail, the refusal included.
    let decisions: Vec<String> = h
        .ports
        .catalog
        .list_audit(100, Some("budget.decision"))
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.decision)
        .collect();
    assert!(decisions.contains(&"rejected".to_owned()), "{decisions:?}");
    assert!(decisions.contains(&"allowed".to_owned()), "{decisions:?}");
    assert_eq!(open_reservations(h).await, 0);
}

#[tokio::test]
async fn svc_all_candidates_refused_is_policy_refused_and_nothing_is_provisioned() {
    let r = rig_big_first().await;
    let h = &r.h;
    let mut policy = BudgetPolicy::new("ceiling", BudgetScope::Project);
    policy.max_hourly_price = Some(eur(5));
    budget(h).set(&policy, "cli").await.unwrap();
    h.cloud.clear_calls();

    let err = r
        .app
        .service_deploy("web-any", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(
        err.message.contains("nothing was provisioned"),
        "{}",
        err.message
    );
    assert!(err.recovery.unwrap().contains("service estimate"));
    assert!(h.cloud.mutations().is_empty(), "{:?}", h.cloud.mutations());
    assert_eq!(h.billable_left(), 0);
    assert_eq!(open_reservations(h).await, 0);
    assert!(
        h.ports
            .catalog
            .list_documents(SERVICE_INSTANCE_KIND)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(h.ports.catalog.list_deployments().await.unwrap().is_empty());
    assert!(h.guest.commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn svc_the_services_own_price_ceilings_gate_candidates() {
    let r = rig();
    let h = &r.h;
    register(&r, APPLICATION).await;
    register(
        &r,
        &service(
            "web-capped",
            &format!(
                "application = \"web\"\n{BIG_FIRST}[base]\nimage = \"ubuntu_noble\"\n{SSH}[policy]\nlease_secs = 36000\n[budget]\nmax_hourly_price = {{ amount = \"1.50\", currency = \"EUR\" }}\nmax_cost_per_deployment = {{ amount = \"2.00\", currency = \"EUR\" }}\n"
            ),
        ),
    )
    .await;
    // 1.40 an hour passes the hourly ceiling, but ten hours cost 14.00.
    let deployed = deploy(&r, "web-capped").await;
    assert_eq!(deployed.instance.hardware.as_ref().unwrap().as_str(), SMALL);
    assert!(
        deployed.skipped[0]
            .reason
            .contains("max_cost_per_deployment"),
        "{}",
        deployed.skipped[0].reason
    );
    assert_eq!(h.cloud.server_ids().len(), 1);
}

#[tokio::test]
async fn svc_resume_passes_the_budget_gate_first_and_a_refusal_leaves_it_suspended() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    let id = deploy(&r, "web-demo").await.instance.id.to_string();
    r.app
        .service_suspend(&id, "pause", None, &rid("suspend"))
        .await
        .unwrap();
    let mut policy = BudgetPolicy::new("ceiling", BudgetScope::Project);
    policy.max_hourly_price = Some(eur(5));
    budget(h).set(&policy, "cli").await.unwrap();
    let starts = h.cloud.count(Op::StartServer);

    let err = r
        .app
        .service_resume(&id, None, &rid("resume"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert_eq!(
        h.cloud.count(Op::StartServer),
        starts,
        "the server was started"
    );
    let found = r.app.service_status(&id, false).await.unwrap().instance;
    assert_eq!(found.state, ServiceState::Suspended);
    assert!(!found.compute_running());
    assert_eq!(open_reservations(h).await, 0);
}

// --- reuse, limits, leases ------------------------------------------------------------------

#[tokio::test]
async fn svc_a_ready_instance_is_reused_and_a_suspended_one_is_only_reported() {
    let r = rig_with("web-demo", "stop", "reuse = true\n").await;
    let h = &r.h;
    let first = deploy(&r, "web-demo").await;
    h.clock.advance(1000);
    let creates = h.cloud.count(Op::CreateServer);

    let second = deploy(&r, "web-demo").await;
    assert!(second.reused);
    assert_eq!(second.instance.id, first.instance.id);
    assert_eq!(h.cloud.count(Op::CreateServer), creates);
    assert!(near(second.instance.last_used_at, h.clock.now()));
    assert!(second.instance.last_used_at > first.instance.last_used_at);
    assert!(near(
        second.instance.lease_expires_at,
        h.clock.now().plus_secs(3600)
    ));
    assert!(second.instance.lease_expires_at > first.instance.lease_expires_at);

    // Reuse can be turned off per request; then max_instances applies.
    let err = r
        .app
        .service_deploy(
            "web-demo",
            DeployServiceOptions {
                reuse: Some(false),
                ..Default::default()
            },
            "deploy-no-reuse",
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(err.message.contains("allows 1 instance"), "{}", err.message);

    // A suspended instance is not resumed behind the caller's back.
    let id = first.instance.id.to_string();
    r.app
        .service_suspend(&id, "pause", None, &rid("suspend"))
        .await
        .unwrap();
    let starts = h.cloud.count(Op::StartServer);
    let err = r
        .app
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-3")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert_eq!(
        err.recovery.as_deref(),
        Some(format!("scaleway-client service resume {id}").as_str())
    );
    assert_eq!(h.cloud.count(Op::StartServer), starts);
    assert_eq!(h.cloud.count(Op::CreateServer), creates);
}

#[tokio::test]
async fn svc_max_instances_holds_for_two_concurrent_deploys() {
    let r = rig_with("web-demo", "stop", "max_instances = 1\n").await;
    let h = &r.h;
    let options = || DeployServiceOptions {
        reuse: Some(false),
        ..Default::default()
    };
    let (a, b) = tokio::join!(
        r.app.service_deploy("web-demo", options(), "deploy-a"),
        r.app.service_deploy("web-demo", options(), "deploy-b"),
    );
    let err = match (a, b) {
        (Err(e), Ok(_)) | (Ok(_), Err(e)) => e,
        other => panic!("exactly one deploy must fail: {other:?}"),
    };
    assert!(
        matches!(err.kind, ErrorKind::PolicyRefused | ErrorKind::Busy),
        "{err:?}"
    );
    // Never two runtimes.
    assert_eq!(h.cloud.count(Op::CreateServer), 1);
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(
        r.app
            .service_list(&InstanceFilter::default())
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(open_reservations(h).await, 0);
}

#[tokio::test]
async fn svc_two_concurrent_deploys_with_reuse_share_one_runtime() {
    let r = rig_with("web-demo", "stop", "reuse = true\n").await;
    let h = &r.h;
    let (a, b) = tokio::join!(
        r.app
            .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-a"),
        r.app
            .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-b"),
    );
    assert_eq!(h.cloud.count(Op::CreateServer), 1);
    assert_eq!(h.cloud.server_ids().len(), 1);
    // The second one either reused the instance or was told to wait.
    for result in [a, b] {
        match result {
            Ok(done) => assert_eq!(done.result.instance.state, ServiceState::Ready),
            Err(e) => assert_eq!(e.kind, ErrorKind::Busy, "{e:?}"),
        }
    }
}

#[tokio::test]
async fn svc_leases_expire_are_listed_and_can_be_renewed() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    let id = r
        .app
        .service_deploy(
            "web-demo",
            DeployServiceOptions {
                lease_secs: Some(600),
                ..Default::default()
            },
            "deploy-1",
        )
        .await
        .unwrap()
        .result
        .instance
        .id
        .to_string();
    assert!(r.app.service_expired_leases().await.unwrap().is_empty());
    let status = r.app.service_status(&id, false).await.unwrap();
    assert!(!status.lease_expired);
    assert!(
        status
            .lease_remaining_secs
            .is_some_and(|s| (580..=600).contains(&s))
    );

    h.clock.advance(601);
    let expired = r.app.service_expired_leases().await.unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].id.to_string(), id);
    assert!(
        r.app
            .service_status(&id, false)
            .await
            .unwrap()
            .lease_expired
    );
    // Expiry is only reported here: nothing was stopped or destroyed.
    assert_eq!(expired[0].state, ServiceState::Ready);
    assert!(h.cloud.server_running(&h.cloud.server_ids()[0]));

    let renewed = r
        .app
        .service_renew(&id, Some(900), "renew-1")
        .await
        .unwrap()
        .result;
    assert!(near(renewed.lease_expires_at, h.clock.now().plus_secs(900)));
    assert!(r.app.service_expired_leases().await.unwrap().is_empty());
    // Without a number, the service's default lease applies.
    let renewed = r
        .app
        .service_renew(&id, None, "renew-2")
        .await
        .unwrap()
        .result;
    assert!(near(
        renewed.lease_expires_at,
        h.clock.now().plus_secs(3600)
    ));
    assert_eq!(
        r.app
            .service_renew(&id, Some(0), "renew-3")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Usage
    );
}

// --- failures ------------------------------------------------------------------------------

#[tokio::test]
async fn inv_1_a_failure_during_install_destroys_the_runtime_and_releases_the_reservation() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    on(
        h,
        wrapped(1800, &APT_INSTALL),
        vec![guest_exit(100, "E: Unable to locate package nginx")],
    );
    let err = r
        .app
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Failure);
    assert!(
        err.message.contains("step packages failed"),
        "{}",
        err.message
    );
    assert!(err.recovery.unwrap().contains("service deploy web-demo"));
    // The runtime existed, and is gone.
    assert_eq!(h.cloud.count(Op::CreateServer), 1);
    assert_eq!(h.billable_left(), 0);
    assert_eq!(open_reservations(h).await, 0);
    let all = r
        .app
        .service_list(&InstanceFilter::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state, ServiceState::Failed);
    assert_eq!(all[0].deployment, None);
    assert!(!all[0].compute_running());
    assert!(
        all[0]
            .failure
            .as_ref()
            .unwrap()
            .contains("step packages failed")
    );
    let deployments = h.ports.catalog.list_deployments().await.unwrap();
    assert_eq!(deployments.len(), 1);
    assert_eq!(deployments[0].state, DeploymentState::Closed);
    // The failed operation is on record and replays as the same error.
    let replay = r
        .app
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap_err();
    assert_eq!(replay.message, err.message);
    assert_eq!(h.cloud.count(Op::CreateServer), 1);
}

#[tokio::test]
async fn inv_1_an_unhealthy_application_is_never_ready_and_leaves_nothing() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    h.guest.on(&["curl"], vec![guest_ok("503")]);
    let err = r
        .app
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("health validation failed"),
        "{}",
        err.message
    );
    assert_eq!(h.billable_left(), 0);
    assert_eq!(open_reservations(h).await, 0);
}

#[tokio::test]
async fn life_05_incomplete_cleanup_after_a_failed_install_keeps_the_exit_code() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    on(
        h,
        wrapped(1800, &APT_INSTALL),
        vec![guest_exit(100, "E: broken")],
    );
    h.cloud.script(
        Op::DeleteServer,
        None,
        Effect::Fail(FailureClass::Permission, "denied".into()),
        u32::MAX,
    );
    let err = r
        .app
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::CleanupIncomplete);
    assert_eq!(err.kind.exit_code(), 7);
    assert!(!err.remaining.is_empty());
    assert!(
        err.message.contains("step packages failed"),
        "{}",
        err.message
    );
    let all = r
        .app
        .service_list(&InstanceFilter::default())
        .await
        .unwrap();
    assert_eq!(all[0].state, ServiceState::Failed);
    // The runtime is still on record, so it can be destroyed later.
    assert!(all[0].deployment.is_some());
    assert_eq!(open_reservations(h).await, 0);

    h.cloud.clear_scripts();
    let destroyed = r
        .app
        .service_destroy(
            &all[0].id.to_string(),
            DestroyOptions::default(),
            None,
            "destroy-1",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(destroyed.instance.state, ServiceState::Destroyed);
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn svc_a_failure_after_the_release_snapshot_never_loses_the_snapshot() {
    let r = rig_with("web-rel", "release", "").await;
    let h = &r.h;
    let id = deploy(&r, "web-rel").await.instance.id.to_string();
    // The snapshot succeeds; destroying the runtime afterwards does not.
    h.cloud.script(
        Op::DeleteServer,
        None,
        Effect::Fail(FailureClass::Permission, "denied".into()),
        u32::MAX,
    );
    let err = r
        .app
        .service_suspend(&id, "idle", None, "suspend-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::CleanupIncomplete);
    assert!(
        err.message.contains("is retained and safe"),
        "{}",
        err.message
    );
    assert!(!err.remaining.is_empty(), "what is left must be reported");

    let found = r.app.service_status(&id, false).await.unwrap();
    let snapshot = found.instance.retained_artifact.clone().unwrap();
    assert!(h.cloud.snapshot_exists(snapshot.as_str()));
    assert_eq!(found.instance.state, ServiceState::Suspended);
    assert!(!found.instance.compute_running());
    assert!(found.instance.failure.is_some());
    assert_eq!(
        r.app.get_artifact(snapshot.as_str()).await.unwrap().state,
        ArtifactState::Available
    );
    assert!(
        found.residual.iter().any(|n| n.contains(snapshot.as_str())),
        "{:?}",
        found.residual
    );

    // Once the cloud answers again, the resume cleans what was left and
    // boots from the very same snapshot.
    h.cloud.clear_scripts();
    let resumed = r
        .app
        .service_resume(&id, None, "resume-1")
        .await
        .unwrap()
        .result;
    assert_eq!(resumed.instance.state, ServiceState::Ready);
    assert_eq!(h.cloud.server_ids().len(), 1);
    let volumes = h.ports.inventory.list_volumes(&h.scope()).await.unwrap();
    assert_eq!(volumes.len(), 1);
    assert_eq!(
        volumes[0].parent_snapshot.as_ref().unwrap().as_str(),
        snapshot.as_str()
    );
    assert!(h.cloud.snapshot_exists(snapshot.as_str()));
}

#[tokio::test]
async fn svc_a_failed_snapshot_leaves_the_instance_suspended_in_place_with_its_data() {
    let r = rig_with("web-rel", "release", "").await;
    let h = &r.h;
    let id = deploy(&r, "web-rel").await.instance.id.to_string();
    h.cloud.set_snapshots_fail(true);
    let err = r
        .app
        .service_suspend(&id, "idle", None, "suspend-1")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("suspended in place"),
        "{}",
        err.message
    );
    let found = r.app.service_status(&id, false).await.unwrap().instance;
    // Nothing was destroyed: the volume is the only copy of the data.
    assert_eq!(found.state, ServiceState::Suspended);
    assert_eq!(found.retained_artifact, None);
    assert!(found.deployment.is_some());
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(h.cloud.volume_ids().len(), 1);
    assert!(!h.cloud.server_running(&h.cloud.server_ids()[0]));

    // It resumes in place.
    h.cloud.set_snapshots_fail(false);
    let resumed = r
        .app
        .service_resume(&id, None, "resume-1")
        .await
        .unwrap()
        .result;
    assert_eq!(resumed.instance.state, ServiceState::Ready);
    assert!(h.cloud.server_running(&h.cloud.server_ids()[0]));
}

#[tokio::test]
async fn svc_a_failed_stop_leaves_the_instance_ready() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    let id = deploy(&r, "web-demo").await.instance.id.to_string();
    h.cloud
        .fail(Op::StopServer, FailureClass::Permission, "denied");
    let err = r
        .app
        .service_suspend(&id, "pause", None, "suspend-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AuthPermission);
    let found = r.app.service_status(&id, false).await.unwrap().instance;
    assert_eq!(found.state, ServiceState::Ready);
    assert!(found.compute_running());
    assert!(h.cloud.server_running(&h.cloud.server_ids()[0]));
    // The failed stop is journaled with its outcome.
    let kinds = journal_kinds(h, &found.deployment.unwrap()).await;
    assert!(kinds.contains(&MutationKind::StopServer));
}

#[tokio::test]
async fn svc_a_resume_that_is_not_healthy_stops_the_server_again() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    let id = deploy(&r, "web-demo").await.instance.id.to_string();
    r.app
        .service_suspend(&id, "pause", None, "suspend-1")
        .await
        .unwrap();
    h.guest.on(&["curl"], vec![guest_ok("503")]);
    let err = r
        .app
        .service_resume(&id, None, "resume-1")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("health validation failed"),
        "{}",
        err.message
    );
    assert!(err.message.contains("stopped again"), "{}", err.message);
    let found = r.app.service_status(&id, false).await.unwrap().instance;
    assert_eq!(found.state, ServiceState::Suspended);
    assert!(!found.compute_running());
    assert!(!h.cloud.server_running(&h.cloud.server_ids()[0]));
    assert_eq!(open_reservations(h).await, 0);
}

// --- reconcile ---------------------------------------------------------------------------

#[tokio::test]
async fn life_06_reconcile_reports_a_suspended_service_runtime_as_suspended_not_broken() {
    let r = rig_with("web-demo", "stop", "max_instances = 2\n").await;
    let h = &r.h;
    let first = deploy(&r, "web-demo").await.instance;
    let id = first.id.to_string();
    r.app
        .service_suspend(&id, "pause", None, "suspend-1")
        .await
        .unwrap();

    let report = h
        .lifecycle
        .reconcile(&h.scope(), ReconcileMode::Repair)
        .await
        .unwrap();
    assert_eq!(report.ready.len(), 1);
    let seen = &report.ready[0];
    assert_eq!(seen.service_instance, Some(first.id));
    assert!(seen.suspended);
    assert_eq!(seen.observed, "suspended");
    assert!(seen.cost_exposure.as_ref().unwrap().contains("still bill"));
    assert!(!report.blocks_provisioning());
    // Reconciliation did not touch the stopped server.
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(h.cloud.count(Op::DeleteServer), 0);

    // A second instance of the same service is not blocked by it, and
    // does not silently take over its runtime.
    let second = r
        .app
        .service_deploy(
            "web-demo",
            DeployServiceOptions {
                reuse: Some(false),
                ..Default::default()
            },
            "deploy-2",
        )
        .await
        .unwrap()
        .result
        .instance;
    assert_ne!(second.deployment, first.deployment);
    assert_eq!(h.cloud.server_ids().len(), 2);

    // A plain environment deploy does not reuse a service's runtime
    // either: with a stopped server on record it would have been refused
    // before this change.
    let env = h
        .ports
        .catalog
        .get_environment(&EnvironmentId::new("svc-web-demo").unwrap())
        .await
        .unwrap()
        .unwrap();
    let plan = h
        .lifecycle
        .deploy(
            &h.profile,
            &env,
            DeployOptions {
                plan_only: true,
                purpose: DeploymentPurpose::Deploy,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    match plan {
        scwc_application::lifecycle::deploy::DeployOutcome::Plan { plan } => {
            assert_eq!(plan.reusable_deployment, None);
        }
        other => panic!("not a plan: {other:?}"),
    }

    // Without a suspended instance, a stopped server is still reported as
    // stopped: the existing rule is unchanged.
    let third = second.id.to_string();
    h.cloud
        .set_server_state(&h.cloud.server_ids()[1], ServerState::Stopped);
    let report = h
        .lifecycle
        .reconcile(&h.scope(), ReconcileMode::Observe)
        .await
        .unwrap();
    let other = report
        .ready
        .iter()
        .find(|o| o.service_instance.map(|i| i.to_string()) == Some(third.clone()))
        .unwrap();
    assert!(!other.suspended);
    assert_eq!(other.observed, "stopped");
}

// --- guest operations --------------------------------------------------------------------

#[tokio::test]
async fn svc_guest_operations_resolve_the_instance_and_record_each_use() {
    let r = rig_with("web-demo", "stop", "max_instances = 2\n").await;
    let h = &r.h;
    let first = deploy(&r, "web-demo").await.instance;
    let id = first.id.to_string();
    let used = |r: &Rig, id: String| {
        let app = r.app.clone();
        async move {
            app.service_status(&id, false)
                .await
                .unwrap()
                .instance
                .last_used_at
        }
    };

    // Jobs.
    h.guest.on(
        &["bash", JOB_HELPER_PATH, "start"],
        vec![guest_ok("started=1\n")],
    );
    h.clock.advance(100);
    let job = r
        .app
        .service_job_start(&id, &JobRequest::script("train", "sleep 1"), "job-1")
        .await
        .unwrap()
        .result;
    assert_eq!(job.deployment, first.deployment.unwrap());
    assert!(near(used(&r, id.clone()).await, h.clock.now()));
    let jobs = r.app.service_job_list(&id).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, job.id);
    // The same request ID replays the same job; nothing starts twice.
    let again = r
        .app
        .service_job_start(&id, &JobRequest::script("train", "sleep 1"), "job-1")
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.result.id, job.id);
    assert_eq!(h.guest.ran(&["bash", JOB_HELPER_PATH, "start"]), 1);

    // A job of another instance is refused before the guest is asked.
    let other = r
        .app
        .service_deploy(
            "web-demo",
            DeployServiceOptions {
                reuse: Some(false),
                ..Default::default()
            },
            "deploy-2",
        )
        .await
        .unwrap()
        .result
        .instance
        .id
        .to_string();
    let helper_calls = h.guest.ran(&["bash", JOB_HELPER_PATH]);
    let err = r
        .app
        .service_job_status(&other, job.id.as_str())
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Usage);
    assert!(err.message.contains("does not belong"), "{}", err.message);
    assert_eq!(h.guest.ran(&["bash", JOB_HELPER_PATH]), helper_calls);
    assert!(r.app.service_job_list(&other).await.unwrap().is_empty());

    // Upload and download.
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("model.bin");
    std::fs::write(&local, b"weights").unwrap();
    h.clock.advance(100);
    let up = r
        .app
        .service_upload(&id, &local, "/srv/model.bin", 0o640, true, None, "upload-1")
        .await
        .unwrap()
        .result;
    assert_eq!(up.bytes, 7);
    let sent = h.guest.uploaded("/srv/model.bin");
    assert_eq!(sent[0].mode, 0o640);
    assert_eq!(sent[0].bytes, b"weights");
    assert!(near(used(&r, id.clone()).await, h.clock.now()));

    h.guest.serve_download("/srv/out.txt", b"done");
    let target = dir.path().join("out.txt");
    let down = r
        .app
        .service_download(&id, "/srv/out.txt", &target, false, None)
        .await
        .unwrap();
    assert_eq!(down.bytes, 4);
    assert_eq!(std::fs::read(&target).unwrap(), b"done");

    // Tunnel.
    h.clock.advance(100);
    let tunnel = r
        .app
        .service_tunnel(&id, &TunnelSpec::new(0, 8080))
        .await
        .unwrap();
    assert_eq!(h.guest.open_tunnels(), 1);
    assert!(near(used(&r, id.clone()).await, h.clock.now()));
    drop(tunnel);
    assert_eq!(h.guest.open_tunnels(), 0);

    // Status with touch records a use; without, it does not.
    h.clock.advance(100);
    let before = used(&r, id.clone()).await;
    r.app.service_status(&id, false).await.unwrap();
    assert_eq!(used(&r, id.clone()).await, before);
    let touched = r.app.service_status(&id, true).await.unwrap();
    assert!(near(touched.instance.last_used_at, h.clock.now()));
    assert!(touched.instance.last_used_at > before);

    // An unknown instance is a usage error.
    let err = r
        .app
        .service_execute(
            &ServiceInstanceId::generate().to_string(),
            &RunRequest::argv(["true"]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Usage);
}

// --- idle ----------------------------------------------------------------------------------

const IDLE_APP: &str = r#"
schema = "scaleway-client/v1"
kind = "application"
name = "worker"
version = "1.0.0"
[start]
run = "systemctl start worker"
timeout_secs = 33
[idle]
probe = "test \"$(nproc)\" -gt 0"
"#;

#[tokio::test]
async fn svc_idle_state_needs_no_activity_and_the_probes_agreement() {
    let r = rig();
    let h = &r.h;
    register(&r, HARDWARE).await;
    register(&r, APPLICATION).await;
    register(&r, IDLE_APP).await;
    let with = |name: &str, app: &str, policy: &str| {
        service(
            name,
            &format!(
                "hardware = \"cpu-pair\"\napplication = \"{app}\"\n[base]\nimage = \"ubuntu_noble\"\n{SSH}[policy]\n{policy}"
            ),
        )
    };
    register(&r, &with("probed", "worker", "idle_timeout_secs = 1800\n")).await;
    register(&r, &with("unprobed", "web", "idle_timeout_secs = 1800\n")).await;
    register(&r, &with("untimed", "web", "max_runtime_secs = 9999\n")).await;
    let probed = deploy(&r, "probed").await.instance;
    let unprobed = deploy(&r, "unprobed").await.instance.id.to_string();
    let untimed = deploy(&r, "untimed").await.instance.id.to_string();
    let id = probed.id.to_string();
    let idle = |id: String| {
        let app = r.app.clone();
        async move { app.service_idle_state(&id).await.unwrap() }
    };

    // Used recently: active, and the probe is not even run.
    let probes = h
        .guest
        .ran(&["timeout", "--signal=TERM", "--kill-after=5", "60"]);
    assert_eq!(idle(id.clone()).await, IdleState::Active);
    assert_eq!(
        h.guest
            .ran(&["timeout", "--signal=TERM", "--kill-after=5", "60"]),
        probes
    );
    // No idle_timeout_secs: unknown, whatever the time.
    h.clock.advance(1801);
    assert!(
        matches!(idle(untimed).await, IdleState::Unknown { why } if why.contains("idle_timeout_secs"))
    );
    // No probe: no activity for the timeout is enough.
    let since = r
        .app
        .service_status(&unprobed, false)
        .await
        .unwrap()
        .instance
        .last_used_at;
    assert_eq!(
        idle(unprobed.clone()).await,
        IdleState::Idle {
            since: since.unwrap()
        }
    );
    // With a probe, the probe must agree.
    assert_eq!(
        idle(id.clone()).await,
        IdleState::Idle {
            since: probed.last_used_at.unwrap()
        }
    );
    h.guest.on(
        &["timeout", "--signal=TERM", "--kill-after=5", "60"],
        vec![guest_exit(1, "")],
    );
    assert_eq!(idle(id.clone()).await, IdleState::Active);
    h.guest.on(
        &["timeout", "--signal=TERM", "--kill-after=5", "60"],
        vec![Err(GuestError {
            class: FailureClass::Network,
            message: "connection timed out".into(),
        })],
    );
    assert!(
        matches!(idle(id.clone()).await, IdleState::Unknown { why } if why.contains("idle probe"))
    );
    // A use makes it active again.
    r.app.service_status(&id, true).await.unwrap();
    assert_eq!(idle(id.clone()).await, IdleState::Active);
    // Not ready: unknown.
    r.app
        .service_suspend(&id, "pause", None, "suspend-1")
        .await
        .unwrap();
    assert!(matches!(idle(id).await, IdleState::Unknown { why } if why.contains("suspended")));
}

// --- artifacts ------------------------------------------------------------------------------

#[tokio::test]
async fn svc_artifact_build_then_two_independent_instances_boot_from_the_artifact() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    let built = r
        .app
        .artifact_build("web-demo", ArtifactBuildOptions::default(), "build-1")
        .await
        .unwrap()
        .result;
    // Deploy from the clean image, install, validate, capture, destroy.
    assert_eq!(built.runtime, "destroyed");
    assert_eq!(built.instance.state, ServiceState::Destroyed);
    assert_eq!(h.billable_left(), 0);
    assert_eq!(ran(h, &APT_INSTALL), 1);
    assert!(built.health.unwrap().is_healthy());
    let artifact = built.artifact;
    assert_eq!(artifact.state, ArtifactState::Available);
    assert!(artifact.managed && artifact.protected);
    assert_eq!(artifact.application.as_deref(), Some("web"));
    assert_eq!(artifact.application_version.as_deref(), Some("1.0.0"));
    assert_eq!(artifact.validated_hardware[0].as_str(), SMALL);
    let evidence = artifact.health_evidence.clone().unwrap();
    assert!(evidence.contains("service=web-demo@1.0.0"), "{evidence}");
    assert!(evidence.contains("application=web@1.0.0"), "{evidence}");
    assert!(evidence.contains("http=ok"), "{evidence}");
    assert!(matches!(
        &artifact.lineage,
        Lineage::Captured { environment, source_volume: Some(_), .. }
            if environment.as_str() == "svc-web-demo"
    ));
    assert!(h.cloud.snapshot_exists(&artifact.provider_id));
    assert_eq!(
        r.app.get_artifact(&artifact.provider_id).await.unwrap(),
        artifact
    );
    // The build runtime left nothing that counts as an instance.
    assert!(
        r.app
            .service_list(&InstanceFilter::default())
            .await
            .unwrap()
            .is_empty()
    );

    // A service that boots from the registered artifact.
    register(
        &r,
        &service(
            "web-golden",
            &format!(
                "hardware = \"cpu-pair\"\napplication = \"web\"\n[base]\nartifact = \"{}\"\n{SSH}[policy]\nmax_instances = 2\n",
                artifact.provider_id
            ),
        ),
    )
    .await;
    let one = deploy(&r, "web-golden").await;
    let two = deploy(&r, "web-golden").await;
    assert!(!one.reused && !two.reused);
    assert_ne!(one.instance.id, two.instance.id);
    assert_ne!(one.instance.deployment, two.instance.deployment);
    assert_eq!(h.cloud.server_ids().len(), 2);
    assert_eq!(
        ran(h, &APT_INSTALL),
        1,
        "an artifact-based instance was installed"
    );
    let volumes = h.ports.inventory.list_volumes(&h.scope()).await.unwrap();
    assert_eq!(volumes.len(), 2);
    for v in &volumes {
        assert_eq!(
            v.parent_snapshot.as_ref().unwrap().as_str(),
            artifact.provider_id
        );
    }
    // max_instances still holds.
    let err = r
        .app
        .service_deploy("web-golden", DeployServiceOptions::default(), "deploy-3")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);

    // Independent: destroying one leaves the other and the artifact.
    r.app
        .service_destroy(
            &one.instance.id.to_string(),
            DestroyOptions {
                delete_retained: true,
            },
            None,
            "destroy-1",
        )
        .await
        .unwrap();
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert!(h.cloud.snapshot_exists(&artifact.provider_id));
    let other = instance(&r, &two.instance.id).await;
    assert_eq!(other.state, ServiceState::Ready);
}

#[tokio::test]
async fn svc_artifact_capture_publishes_a_ready_instance_and_brings_it_back() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    let id = deploy(&r, "web-demo").await.instance.id.to_string();
    let captured = r
        .app
        .artifact_capture(
            &id,
            ArtifactCaptureOptions {
                unprotected: true,
                ..Default::default()
            },
            "capture-1",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(captured.artifact.state, ArtifactState::Available);
    assert!(!captured.artifact.protected);
    assert!(captured.warnings.is_empty(), "{:?}", captured.warnings);
    assert!(h.cloud.snapshot_exists(&captured.artifact.provider_id));
    // The capture is published, not retained by the instance.
    assert_eq!(captured.instance.retained_artifact, None);
    // The disk was quiet for the snapshot, and the instance is back.
    assert_eq!(captured.instance.state, ServiceState::Ready);
    assert!(h.cloud.server_running(&h.cloud.server_ids()[0]));
    assert_eq!(captured.instance.compute.len(), 2);
    assert!(captured.health.unwrap().is_healthy());
    // Its prepare script ran before the server stopped.
    let events = h.guest.events.lock().unwrap().clone();
    assert!(
        events.iter().any(|e| e.contains(" 600 bash -c")),
        "{events:#?}"
    );

    // Only a ready instance can be captured.
    r.app
        .service_suspend(&id, "pause", None, "suspend-1")
        .await
        .unwrap();
    let err = r
        .app
        .artifact_capture(&id, ArtifactCaptureOptions::default(), "capture-2")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Usage);
}

#[tokio::test]
async fn svc_artifact_build_needs_an_image_base_an_application_and_capture_support() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    register(
        &r,
        &service(
            "bare",
            "hardware = \"cpu-pair\"\n[base]\nimage = \"ubuntu_noble\"\n",
        ),
    )
    .await;
    register(
        &r,
        &APPLICATION
            .replace("name = \"web\"", "name = \"fixed\"")
            .replace("supported = true\nprepare = \"sync\"", "supported = false"),
    )
    .await;
    register(
        &r,
        &service(
            "uncapturable",
            &format!("hardware = \"cpu-pair\"\napplication = \"fixed\"\n[base]\nimage = \"ubuntu_noble\"\n{SSH}"),
        ),
    )
    .await;
    let kinds = [
        ("bare", ErrorKind::Usage),
        ("uncapturable", ErrorKind::CapabilityUnsupported),
    ];
    for (name, kind) in kinds {
        let err = r
            .app
            .artifact_build(name, ArtifactBuildOptions::default(), &rid("build"))
            .await
            .unwrap_err();
        assert_eq!(err.kind, kind, "{name}: {err:?}");
    }
    assert!(h.cloud.mutations().is_empty());

    // A service without an application and without SSH still deploys: the
    // runtime itself is the service.
    let bare = deploy(&r, "bare").await;
    assert_eq!(bare.instance.state, ServiceState::Ready);
    assert!(bare.install.is_none() && bare.health.is_none());
    assert!(h.guest.commands.lock().unwrap().is_empty());
}

// --- recipe ----------------------------------------------------------------------------------

#[tokio::test]
async fn svc_a_recipe_application_is_installed_on_an_image_and_finalized_on_a_snapshot() {
    let r = rig();
    let h = &r.h;
    register(&r, HARDWARE).await;
    register(
        &r,
        r#"
schema = "scaleway-client/v1"
kind = "application"
name = "appliance"
version = "1.0.0"
[install]
recipe = { name = "fake-recipe", version = "1" }
[secret_env]
license = "keyring:scaleway-client/license"
"#,
    )
    .await;
    register(
        &r,
        &service(
            "appliance",
            &format!(
                "hardware = \"cpu-pair\"\napplication = \"appliance\"\n[base]\nimage = \"ubuntu_noble\"\n{SSH}[policy]\nsuspend_mode = \"release\"\n"
            ),
        ),
    )
    .await;
    let id = deploy(&r, "appliance").await.instance.id.to_string();
    assert_eq!(
        r.recipe.steps(),
        [
            "preflight",
            "install",
            "configure",
            "validate",
            "discover_endpoints"
        ]
    );
    r.app
        .service_suspend(&id, "idle", None, "suspend-1")
        .await
        .unwrap();
    assert_eq!(r.recipe.steps().last().unwrap(), "prepare_capture");
    r.app.service_resume(&id, None, "resume-1").await.unwrap();
    let steps = r.recipe.steps();
    assert_eq!(
        steps[steps.len() - 2..],
        ["restore_finalize", "discover_endpoints"]
    );
    // The recipe was not installed a second time.
    assert_eq!(steps.iter().filter(|s| *s == "install").count(), 1);
    assert_eq!(h.cloud.server_ids().len(), 1);
}

// --- secrets -----------------------------------------------------------------------------------

#[tokio::test]
async fn inv_5_secret_values_never_reach_documents_operations_audit_or_results() {
    let r = rig_with("web-rel", "release", "").await;
    let h = &r.h;
    // The guest prints the secret; output is untrusted data.
    h.guest.on(
        &["timeout"],
        vec![guest_ok(&format!("token is {TOKEN_VALUE}\n"))],
    );
    let mut results: Vec<String> = Vec::new();
    let deployed = r
        .app
        .service_deploy("web-rel", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap();
    let id = deployed.result.instance.id.to_string();
    results.push(serde_json::to_string(&deployed).unwrap());
    let run = r
        .app
        .service_execute(
            &id,
            &RunRequest::script("cat /etc/web/token").secret_env(
                "API_TOKEN",
                secrecy::SecretString::from(TOKEN_VALUE.to_owned()),
            ),
        )
        .await
        .unwrap();
    assert!(!run.result.stdout.is_empty());
    results.push(serde_json::to_string(&run).unwrap());
    results.push(serde_json::to_string(&r.app.service_status(&id, true).await.unwrap()).unwrap());
    results.push(
        serde_json::to_string(
            &r.app
                .service_suspend(&id, "idle", None, "suspend-1")
                .await
                .unwrap(),
        )
        .unwrap(),
    );
    results.push(
        serde_json::to_string(&r.app.service_resume(&id, None, "resume-1").await.unwrap()).unwrap(),
    );
    results.push(
        serde_json::to_string(
            &r.app
                .service_destroy(&id, DestroyOptions::default(), None, "destroy-1")
                .await
                .unwrap(),
        )
        .unwrap(),
    );
    for result in &results {
        assert!(
            !result.contains(TOKEN_VALUE),
            "secret in a result: {result}"
        );
    }

    // The secret did reach the guest, in an environment file.
    assert!(
        h.guest
            .uploads
            .lock()
            .unwrap()
            .iter()
            .any(|u| u.text().contains(TOKEN_VALUE) && u.mode == 0o600)
    );
    for arg in h.guest.all_arguments() {
        assert!(!arg.contains(TOKEN_VALUE), "secret in argv: {arg}");
    }
    // Local state: every document kind, operations, audit, journal, logs.
    for kind in [
        SERVICE_INSTANCE_KIND,
        BUDGET_RESERVATION_KIND,
        "catalog.application",
        "catalog.service",
        "catalog.hardware",
        "guest.job",
        "notification",
    ] {
        for (key, json) in h.ports.catalog.list_documents(kind).await.unwrap() {
            assert!(!json.contains(TOKEN_VALUE), "secret in {kind}/{key}");
        }
    }
    let operations = h.ports.catalog.list_operations(1000).await.unwrap();
    assert!(operations.len() >= 5);
    for operation in &operations {
        let json = serde_json::to_string(operation).unwrap();
        assert!(
            !json.contains(TOKEN_VALUE),
            "secret in operation {}",
            operation.id
        );
    }
    for entry in h.ports.catalog.list_audit(1000, None).await.unwrap() {
        assert!(
            !entry.detail.contains(TOKEN_VALUE),
            "secret in audit {}",
            entry.action
        );
    }
    for env in h.ports.catalog.list_environments().await.unwrap() {
        assert!(!serde_json::to_string(&env).unwrap().contains(TOKEN_VALUE));
    }
    assert!(!h.progress.text().contains(TOKEN_VALUE));
    // The application document holds the reference.
    let app = h
        .ports
        .catalog
        .get_document("catalog.application", "web@1.0.0")
        .await
        .unwrap()
        .unwrap();
    assert!(app.contains(API_KEY_REF));
}

// --- facade: operations and the existing commands ----------------------------------------------

#[tokio::test]
async fn ops_01_service_mutations_are_durable_and_replay_for_a_repeated_request_id() {
    let r = rig_with("web-demo", "stop", "").await;
    let h = &r.h;
    let first = r
        .app
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap();
    assert!(!first.replayed);
    let again = r
        .app
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.operation, first.operation);
    assert_eq!(again.result, first.result);
    assert_eq!(h.cloud.count(Op::CreateServer), 1);
    let record = r
        .app
        .operation_status(&first.operation.to_string())
        .await
        .unwrap();
    assert_eq!(record.kind, OperationKind::ServiceDeploy);
    assert_eq!(record.outcome, OperationOutcome::Succeeded);
    // A request ID cannot be reused for something else.
    let err = r
        .app
        .service_deploy("other", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Usage);
    // New operation kinds round-trip through their stored names, and the
    // old ones still parse.
    for kind in [
        OperationKind::CatalogWrite,
        OperationKind::ServiceDeploy,
        OperationKind::ServiceRenew,
        OperationKind::ServiceGuest,
        OperationKind::ServiceSuspend,
        OperationKind::ServiceResume,
        OperationKind::ServiceDestroy,
        OperationKind::ArtifactBuild,
        OperationKind::ArtifactCapture,
        OperationKind::Deploy,
        OperationKind::ArtifactDelete,
    ] {
        assert_eq!(OperationKind::parse(kind.as_str()), Some(kind));
    }
}

#[tokio::test]
async fn cat_catalog_facade_registers_validates_lists_removes_exports_and_imports() {
    let r = rig();
    let text = |t: &str| ManifestSource::Text {
        text: t.to_owned(),
        format: ManifestFormat::Toml,
        base_dir: None,
    };
    let would = r.app.catalog_validate(&text(HARDWARE)).await.unwrap();
    assert_eq!(would.name, "cpu-pair");
    assert!(r.app.catalog_list(None).await.unwrap().is_empty());
    let done = r
        .app
        .catalog_register(&text(HARDWARE), Some("claude"), "reg-1")
        .await
        .unwrap();
    assert_eq!(done.result.key, "cpu-pair@1.0.0");
    assert!(
        r.app
            .catalog_register(&text(HARDWARE), Some("claude"), "reg-1")
            .await
            .unwrap()
            .replayed
    );
    register(&r, APPLICATION).await;
    register(&r, &web("web-demo", "stop", "")).await;
    assert_eq!(r.app.catalog_list(None).await.unwrap().len(), 3);
    assert!(matches!(
        r.app.catalog_get(EntityKind::Service, "web-demo").await.unwrap(),
        scwc_application::catalog::CatalogItem::Service(s) if s.name == "web-demo"
    ));
    assert_eq!(
        r.app
            .catalog_search("", None, &["demo".to_owned()])
            .await
            .unwrap()
            .len(),
        3
    );

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("export");
    let exported = r.app.catalog_export(&out).await.unwrap();
    assert_eq!(exported.files.len(), 3);

    // Removal is refused while a service refers to the hardware.
    let err = r
        .app
        .catalog_remove(EntityKind::Hardware, "cpu-pair", None, "rm-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    let removed = r
        .app
        .catalog_remove(EntityKind::Service, "web-demo", None, "rm-2")
        .await
        .unwrap()
        .result;
    assert_eq!(removed.key, "web-demo@1.0.0");

    // A fresh catalog imports the export.
    let other = rig();
    let imported = other
        .app
        .catalog_import(&out, None, "import-1")
        .await
        .unwrap()
        .result;
    assert_eq!(imported.len(), 3);
    assert_eq!(other.app.catalog_list(None).await.unwrap().len(), 3);
}

fn plain_env() -> EnvironmentRevision {
    let mut env = build_env();
    env.id = EnvironmentId::new("plain").unwrap();
    env.installer = None;
    env.ssh = None;
    env.secret_refs.clear();
    env
}

#[tokio::test]
async fn fin_the_existing_cost_generating_commands_pass_the_budget_gate() {
    let r = rig();
    let h = &r.h;
    h.ports.catalog.put_environment(&plain_env()).await.unwrap();

    // Without a policy: as before, and the decision is audited.
    let done = r.app.deploy("plain", None, "deploy-1").await.unwrap();
    let scwc_application::lifecycle::deploy::DeployOutcome::Ready { deployment } = done.result
    else {
        panic!("not ready");
    };
    let audit = h
        .ports
        .catalog
        .list_audit(10, Some("budget.decision"))
        .await
        .unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].subject, "environment.deploy:plain");
    assert_eq!(audit[0].decision, "allowed");
    r.app
        .destroy(
            None,
            Some(&deployment.deployment.id.to_string()),
            "destroy-1",
        )
        .await
        .unwrap();

    // With a policy the price is looked up, and a refusal stops the
    // operation before anything is created.
    let mut policy = BudgetPolicy::new("ceiling", BudgetScope::Project);
    policy.max_hourly_price = Some(eur(5));
    budget(h).set(&policy, "cli").await.unwrap();
    let creates = h.cloud.count(Op::CreateServer);
    let err = r.app.deploy("plain", None, "deploy-2").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(
        err.message.contains("exceeds max_hourly_price"),
        "{}",
        err.message
    );
    assert_eq!(h.cloud.count(Op::CreateServer), creates);
    assert_eq!(h.billable_left(), 0);
    let err = r
        .app
        .build("plain", None, None, "build-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);

    // Capture and volume restore create storage. No storage rate is
    // configured here, so under a monetary limit they are evaluated at
    // zero and WARNED that storage is not estimated: not refused (design
    // v2 section 7, `[policy.cost.storage]`). Unknown compute prices still
    // fail closed (asserted above and in tests/budget.rs).
    budget(h)
        .remove(&BudgetScope::Project, "cli")
        .await
        .unwrap();
    let done = r.app.deploy("plain", None, "deploy-3").await.unwrap();
    let scwc_application::lifecycle::deploy::DeployOutcome::Ready { deployment } = done.result
    else {
        panic!("not ready");
    };
    let id = deployment.deployment.id.to_string();
    let mut limit = BudgetPolicy::new("day", BudgetScope::Project);
    limit
        .limits
        .push(BudgetLimit::new(BudgetWindow::Day, eur(10_000)));
    budget(h).set(&limit, "cli").await.unwrap();
    let artifact = r
        .app
        .capture(None, Some(&id), Default::default(), "capture-1")
        .await
        .unwrap()
        .result;
    assert_eq!(artifact.state, ArtifactState::Available);
    r.app
        .import_artifact(None, NEMOTRON_SNAPSHOT)
        .await
        .unwrap();
    r.app
        .restore_volume(None, NEMOTRON_SNAPSHOT, "restore-1")
        .await
        .unwrap();
    assert_eq!(h.cloud.count(Op::CreateVolume), 1);
    let warned: Vec<_> = h
        .ports
        .catalog
        .list_audit(100, Some("budget.decision"))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.decision == "warned")
        .collect();
    assert_eq!(warned.len(), 2, "{warned:?}");
    for entry in &warned {
        assert!(
            entry
                .detail
                .contains("storage is not estimated: no storage rate configured"),
            "{}",
            entry.detail
        );
    }
    let decisions: Vec<String> = h
        .ports
        .catalog
        .list_audit(100, Some("budget.decision"))
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.subject)
        .collect();
    for subject in [
        "environment.build:plain",
        "volume.restore:",
        "artifact.capture:",
    ] {
        assert!(
            decisions.iter().any(|s| s.starts_with(subject)),
            "{subject} is not audited: {decisions:?}"
        );
    }
}
