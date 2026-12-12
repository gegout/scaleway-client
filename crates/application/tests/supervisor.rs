//! Supervisor tests (design v2, section 7): budget actions per threshold
//! level, leases, idle timeouts, max runtime, dry run, the global lease,
//! failing actions, enforcement during execution, the delegation gate and
//! crash recovery. Everything runs against fakes (QA-03): no cloud, no SSH,
//! no network.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rust_decimal::Decimal;
use scwc_application::app::App;
use scwc_application::app_services::ManifestSource;
use scwc_application::budget::{
    BUDGET_RESERVATION_KIND, BudgetEngine, BudgetSettings, NOTIFICATION_KIND,
};
use scwc_application::catalog::{ManifestFormat, SERVICE_INSTANCE_KIND};
use scwc_application::delegate::ManageRequest;
use scwc_application::error::ErrorKind;
use scwc_application::ports::*;
use scwc_application::service::*;
use scwc_application::supervisor::*;
use scwc_domain::*;
use scwc_test_support::upstream::{Reply, synthetic_tool};
use scwc_test_support::*;
use serde_json::json;
use tokio_util::sync::CancellationToken;

const SMALL: &str = "GP1-XS";
const BIG: &str = "L40S-1-48G";
const HOUR: i64 = 3600;

// --- rig ----------------------------------------------------------------------------

struct Rig {
    h: Harness,
    app: App,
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

fn rig() -> Rig {
    let h = Harness::new();
    // 0.10 EUR per hour for the small type, 1.40 for the GPU type.
    h.cloud.set_product(SMALL, Some(product(10, 0)));
    h.cloud.set_product(BIG, Some(product(140, 1)));
    let app = App::new(
        h.ports.clone(),
        test_config(),
        "test:1:0".into(),
        CancellationToken::new(),
    );
    Rig { h, app }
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

const HARDWARE: &str = r#"
schema = "scaleway-client/v1"
kind = "hardware"
name = "small"
version = "1.0.0"
[[candidates]]
type = "GP1-XS"
"#;

fn rid(prefix: &str) -> String {
    format!("{prefix}-{}", OperationId::generate())
}

async fn register(r: &Rig, text: &str) {
    r.app
        .catalog_register(
            &ManifestSource::Text {
                text: text.to_owned(),
                format: ManifestFormat::Toml,
                base_dir: None,
            },
            None,
            &rid("reg"),
        )
        .await
        .unwrap();
}

/// A service without an application: no guest is needed, and idle is
/// decided by recorded use alone.
async fn service(r: &Rig, name: &str, policy: &str) {
    register(
        r,
        &format!(
            r#"
schema = "scaleway-client/v1"
kind = "service"
name = "{name}"
version = "1.0.0"
hardware = "small"
[base]
image = "ubuntu_noble"
[policy]
reuse = false
{policy}
"#
        ),
    )
    .await;
}

async fn rig_with(services: &[(&str, &str)]) -> Rig {
    let r = rig();
    register(&r, HARDWARE).await;
    for (name, policy) in services {
        service(&r, name, policy).await;
    }
    r
}

async fn deploy_as(r: &Rig, name: &str, agent: Option<&str>) -> ServiceInstance {
    r.app
        .service_deploy(
            name,
            DeployServiceOptions {
                agent: agent.map(str::to_owned),
                ..Default::default()
            },
            &rid("deploy"),
        )
        .await
        .unwrap()
        .result
        .instance
}

async fn deploy(r: &Rig, name: &str) -> ServiceInstance {
    deploy_as(r, name, None).await
}

async fn state_of(r: &Rig, id: &ServiceInstanceId) -> ServiceState {
    r.app
        .service_status(&id.to_string(), false)
        .await
        .unwrap()
        .instance
        .state
}

async fn current(r: &Rig, id: &ServiceInstanceId) -> ServiceInstance {
    r.app
        .service_status(&id.to_string(), false)
        .await
        .unwrap()
        .instance
}

fn server_of(h: &Harness) -> Vec<String> {
    h.cloud.server_ids()
}

async fn set_policy(
    h: &Harness,
    name: &str,
    scope: BudgetScope,
    day_limit_cents: Option<i64>,
    edit: impl FnOnce(&mut BudgetPolicy),
) {
    let mut policy = BudgetPolicy::new(name, scope);
    if let Some(cents) = day_limit_cents {
        policy
            .limits
            .push(BudgetLimit::new(BudgetWindow::Day, eur(cents)));
    }
    edit(&mut policy);
    budget(h).set(&policy, "cli").await.unwrap();
}

async fn tick(r: &Rig) -> SupervisorReport {
    r.app.supervisor_tick(None, false).await.unwrap()
}

async fn notifications(h: &Harness) -> usize {
    h.ports
        .catalog
        .list_documents(NOTIFICATION_KIND)
        .await
        .unwrap()
        .len()
}

async fn audit(h: &Harness, prefix: &str) -> Vec<AuditEntry> {
    h.ports
        .catalog
        .list_audit(1000, Some(prefix))
        .await
        .unwrap()
}

fn actions(records: &[ActionRecord]) -> Vec<(&str, &str)> {
    records
        .iter()
        .map(|r| (r.action.as_str(), r.target.as_str()))
        .collect()
}

fn destructive_calls(h: &Harness) -> usize {
    h.cloud.count(Op::DeleteServer)
        + h.cloud.count(Op::DeleteVolume)
        + h.cloud.count(Op::DeleteIp)
        + h.cloud.count(Op::DeleteSnapshot)
}

// --- threshold levels, dedupe, enforcement during execution ----------------------------

#[tokio::test]
async fn sup_each_threshold_level_applies_exactly_the_configured_actions() {
    let r = rig_with(&[("web", "")]).await;
    let h = &r.h;
    set_policy(h, "project-day", BudgetScope::Project, Some(100), |p| {
        p.actions.throttle = vec![
            BudgetAction::Notify,
            BudgetAction::RejectNew,
            BudgetAction::CheaperHardware,
        ];
        p.actions.hard_stop = vec![
            BudgetAction::Notify,
            BudgetAction::RejectNew,
            BudgetAction::StopRunning,
        ];
    })
    .await;
    // Deployed under budget: 0.10 EUR/h against 1.00 EUR per day.
    let instance = deploy(&r, "web").await;
    let id = instance.id;
    let target = id.to_string();

    // Under every threshold: nothing happens.
    let report = tick(&r).await;
    assert_eq!(report.policies.len(), 1);
    let p = &report.policies[0];
    assert_eq!(p.level, ThresholdLevel::Ok);
    assert!(p.applied.is_empty() && p.planned.is_empty() && p.failed.is_empty());
    assert_eq!(report.notifications_written, 0);
    assert_eq!(notifications(h).await, 0);

    // 7.2 hours later: 0.72 EUR, the warn threshold (0.7). Notify only.
    h.clock.advance(7 * HOUR + 720);
    let report = tick(&r).await;
    let p = &report.policies[0];
    assert_eq!(p.level, ThresholdLevel::Warn);
    assert_eq!(actions(&p.applied), vec![("notify", "project")]);
    assert!(p.failed.is_empty());
    assert_eq!(report.notifications_written, 1);
    assert_eq!(state_of(&r, &id).await, ServiceState::Ready);

    // The same level in the same window is not announced again.
    for _ in 0..3 {
        let report = tick(&r).await;
        let p = &report.policies[0];
        assert_eq!(p.level, ThresholdLevel::Warn);
        assert!(p.applied.is_empty(), "{:?}", p.applied);
        assert_eq!(report.notifications_written, 0);
        assert!(
            p.reported
                .iter()
                .any(|a| a.action == "notify" && a.reason.contains("already notified"))
        );
    }
    assert_eq!(notifications(h).await, 1);

    // 9.2 hours: throttle. Exactly the throttle list: notify is applied,
    // reject_new and cheaper_hardware have nothing to do at tick time.
    h.clock.advance(2 * HOUR);
    let report = tick(&r).await;
    let p = &report.policies[0];
    assert_eq!(p.level, ThresholdLevel::Throttle);
    assert_eq!(actions(&p.applied), vec![("notify", "project")]);
    let reported: Vec<&str> = p.reported.iter().map(|a| a.action.as_str()).collect();
    assert_eq!(reported, vec!["reject_new", "cheaper_hardware"]);
    assert_eq!(state_of(&r, &id).await, ServiceState::Ready);
    assert_eq!(notifications(h).await, 2);
    let again = tick(&r).await;
    assert_eq!(again.notifications_written, 0);

    // 10.2 hours: the instance deployed under budget has crossed the
    // limit while running. Hard stop: notify, and stop what runs.
    h.clock.advance(HOUR);
    let servers = server_of(h);
    let volumes = h.cloud.volume_ids();
    let report = tick(&r).await;
    let p = &report.policies[0];
    assert_eq!(p.level, ThresholdLevel::HardStop);
    assert_eq!(
        actions(&p.applied),
        vec![("notify", "project"), ("stop_running", target.as_str())]
    );
    assert!(p.reported.iter().any(|a| a.action == "reject_new"));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(state_of(&r, &id).await, ServiceState::Suspended);
    // Stopped, not deleted: the server, its volume and its IP remain.
    assert_eq!(server_of(h), servers);
    assert_eq!(h.cloud.volume_ids(), volumes);
    assert!(!h.cloud.server_running(&servers[0]));
    assert_eq!(destructive_calls(h), 0);
    // Notify + the stop notification the agent can read.
    assert_eq!(report.notifications_written, 2);
    let read = r.app.notifications(None).await.unwrap();
    assert!(
        read.iter()
            .any(|n| n.action == Some(BudgetAction::StopRunning) && n.message.contains(&target))
    );

    // Every action is audited under `supervisor.`.
    let audited: Vec<String> = audit(h, "supervisor.")
        .await
        .into_iter()
        .map(|e| format!("{} {}", e.action, e.decision))
        .collect();
    assert_eq!(
        audited
            .iter()
            .filter(|a| *a == "supervisor.notify done")
            .count(),
        3
    );
    assert!(audited.contains(&"supervisor.stop_running done".to_owned()));

    // Still at hard stop on the next tick: nothing is repeated.
    let report = tick(&r).await;
    assert_eq!(report.policies[0].level, ThresholdLevel::HardStop);
    assert!(report.policies[0].applied.is_empty());
    assert_eq!(report.notifications_written, 0);

    // Resuming is refused while the limit is exhausted...
    let err = r
        .app
        .service_resume(&target, None, &rid("resume"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert_eq!(state_of(&r, &id).await, ServiceState::Suspended);

    // ...and allowed again once a new window has started.
    h.clock.advance(15 * HOUR);
    let report = tick(&r).await;
    assert_eq!(report.policies[0].level, ThresholdLevel::Ok);
    r.app
        .service_resume(&target, None, &rid("resume"))
        .await
        .unwrap();
    assert_eq!(state_of(&r, &id).await, ServiceState::Ready);
    assert!(h.cloud.server_running(&servers[0]));
}

// --- suspend_idle and scopes -----------------------------------------------------------

#[tokio::test]
async fn sup_suspend_idle_touches_only_idle_instances_in_the_policy_scope() {
    let idle = "idle_timeout_secs = 1800\n";
    let r = rig_with(&[("a", idle), ("b", idle), ("c", idle), ("d", "")]).await;
    let h = &r.h;
    let a = deploy_as(&r, "a", Some("alpha")).await.id;
    let b = deploy_as(&r, "b", Some("beta")).await.id;
    let c = deploy_as(&r, "c", Some("alpha")).await.id;
    // No idle timeout: its idle state is unknown.
    let d = deploy_as(&r, "d", Some("alpha")).await.id;
    set_policy(
        h,
        "alpha-day",
        BudgetScope::agent("alpha").unwrap(),
        Some(1),
        |p| p.actions.hard_stop = vec![BudgetAction::SuspendIdle],
    )
    .await;

    h.clock.advance(HOUR);
    // `c` was used a moment ago.
    r.app.service_status(&c.to_string(), true).await.unwrap();
    let report = tick(&r).await;

    let p = &report.policies[0];
    assert_eq!(p.scope, BudgetScope::agent("alpha").unwrap());
    assert_eq!(p.level, ThresholdLevel::HardStop);
    // Only the idle instance of agent alpha is suspended by the policy.
    let a_text = a.to_string();
    assert_eq!(actions(&p.applied), vec![("suspend_idle", a_text.as_str())]);
    assert_eq!(state_of(&r, &a).await, ServiceState::Suspended);
    // Active: untouched.
    assert_eq!(state_of(&r, &c).await, ServiceState::Ready);
    // Unknown idle state: reported, never suspended.
    assert_eq!(state_of(&r, &d).await, ServiceState::Ready);
    assert!(p.reported.iter().any(|x| x.action == "suspend_idle"
        && x.target == d.to_string()
        && x.reason.contains("unknown")));
    // `b` belongs to another agent: the policy did not touch it. It is
    // idle past its own service's timeout, which is a separate rule.
    assert!(!p.applied.iter().any(|x| x.target == b.to_string()));
    assert_eq!(
        actions(&report.idle_suspensions),
        vec![("idle_timeout", b.to_string().as_str())]
    );
    assert_eq!(state_of(&r, &b).await, ServiceState::Suspended);
    assert!(
        report
            .idle_unknown
            .iter()
            .any(|x| x.target == d.to_string())
    );
    assert_eq!(destructive_calls(h), 0);
}

#[tokio::test]
async fn sup_a_project_policy_covers_every_agent() {
    let idle = "idle_timeout_secs = 1800\n";
    let r = rig_with(&[("a", idle), ("b", idle)]).await;
    let h = &r.h;
    let a = deploy_as(&r, "a", Some("alpha")).await.id;
    let b = deploy_as(&r, "b", Some("beta")).await.id;
    set_policy(h, "project-day", BudgetScope::Project, Some(1), |p| {
        p.actions.hard_stop = vec![BudgetAction::SuspendIdle];
    })
    .await;
    h.clock.advance(HOUR);
    let report = tick(&r).await;
    let mut suspended: Vec<String> = report.policies[0]
        .applied
        .iter()
        .filter(|x| x.action == "suspend_idle")
        .map(|x| x.target.clone())
        .collect();
    suspended.sort();
    let mut wanted = vec![a.to_string(), b.to_string()];
    wanted.sort();
    assert_eq!(suspended, wanted);
    assert!(report.idle_suspensions.is_empty());
}

// --- reduce_concurrency ----------------------------------------------------------------

#[tokio::test]
async fn sup_reduce_concurrency_suspends_idle_first_then_least_recently_used() {
    let r = rig_with(&[
        ("idle", "idle_timeout_secs = 1800\n"),
        ("old", ""),
        ("recent", ""),
    ])
    .await;
    let h = &r.h;
    let idle = deploy(&r, "idle").await.id;
    let old = deploy(&r, "old").await.id;
    let recent = deploy(&r, "recent").await.id;
    h.clock.advance(1900);
    r.app.service_status(&old.to_string(), true).await.unwrap();
    h.clock.advance(100);
    r.app
        .service_status(&recent.to_string(), true)
        .await
        .unwrap();
    // Three run, one is allowed.
    set_policy(h, "one-at-a-time", BudgetScope::Project, None, |p| {
        p.max_instances = Some(1);
        p.actions.throttle = vec![BudgetAction::ReduceConcurrency];
    })
    .await;

    let report = tick(&r).await;
    let p = &report.policies[0];
    assert_eq!(p.level, ThresholdLevel::Throttle);
    let idle_text = idle.to_string();
    let old_text = old.to_string();
    assert_eq!(
        actions(&p.applied),
        vec![
            ("reduce_concurrency", idle_text.as_str()),
            ("reduce_concurrency", old_text.as_str())
        ]
    );
    assert!(p.applied[0].reason.contains("idle"));
    assert!(p.applied[1].reason.contains("least recently used"));
    assert_eq!(state_of(&r, &idle).await, ServiceState::Suspended);
    assert_eq!(state_of(&r, &old).await, ServiceState::Suspended);
    assert_eq!(state_of(&r, &recent).await, ServiceState::Ready);

    // Within the limit now: nothing more is suspended.
    let report = tick(&r).await;
    assert!(report.policies[0].applied.is_empty());
    assert_eq!(state_of(&r, &recent).await, ServiceState::Ready);
}

// --- hard stop never deletes; release_runtime only when listed -------------------------

fn plain_env() -> EnvironmentRevision {
    let mut env = build_env();
    env.id = EnvironmentId::new("plain").unwrap();
    env.installer = None;
    env.ssh = None;
    env.secret_refs.clear();
    env
}

#[tokio::test]
async fn sup_hard_stop_suspends_and_never_deletes_and_release_needs_the_policy() {
    let r = rig_with(&[("run", ""), ("kept", "suspend_mode = \"release\"\n")]).await;
    let h = &r.h;
    // A protected artifact, a foreign server, and a snapshot an instance
    // retains from an earlier release suspend.
    r.app
        .import_artifact(None, NEMOTRON_SNAPSHOT)
        .await
        .unwrap();
    h.cloud
        .add_foreign_server("foreign-1", "someone-elses-db", &[], true);
    let kept = deploy(&r, "kept").await.id;
    let suspended = r
        .app
        .service_suspend(&kept.to_string(), "test", None, &rid("suspend"))
        .await
        .unwrap()
        .result;
    let retained = suspended.artifact.expect("a retained snapshot");
    assert!(h.cloud.snapshot_exists(&retained));
    // A running service instance and a plain environment deployment.
    let run = deploy(&r, "run").await.id;
    h.ports.catalog.put_environment(&plain_env()).await.unwrap();
    let plain = r.app.deploy("plain", None, "deploy-plain").await.unwrap();
    let scwc_application::lifecycle::deploy::DeployOutcome::Ready { deployment } = plain.result
    else {
        panic!("not ready");
    };
    let plain_id = deployment.deployment.id;
    let run_server = {
        let status = r.app.service_status(&run.to_string(), false).await.unwrap();
        status
            .resources
            .iter()
            .find(|x| x.resource.kind == ResourceKind::Server)
            .unwrap()
            .resource
            .id
            .clone()
    };
    let plain_server = r
        .app
        .get_deployment(&plain_id.to_string())
        .await
        .unwrap()
        .resources
        .iter()
        .find(|x| x.resource.kind == ResourceKind::Server)
        .unwrap()
        .resource
        .id
        .clone();
    set_policy(h, "project-day", BudgetScope::Project, Some(1), |p| {
        p.actions.hard_stop = vec![BudgetAction::Notify, BudgetAction::StopRunning];
    })
    .await;
    h.clock.advance(HOUR);
    let deletes = destructive_calls(h);
    let snapshots = h.cloud.snapshot_ids();
    let servers = h.cloud.server_ids();

    let report = tick(&r).await;
    let p = &report.policies[0];
    assert_eq!(p.level, ThresholdLevel::HardStop);
    assert!(p.failed.is_empty(), "{:?}", p.failed);
    let stopped: Vec<&str> = p
        .applied
        .iter()
        .filter(|a| a.action == "stop_running")
        .map(|a| a.target.as_str())
        .collect();
    assert_eq!(stopped.len(), 2, "{:?}", p.applied);
    assert!(stopped.contains(&run.to_string().as_str()));
    assert!(stopped.contains(&format!("deployment {plain_id}").as_str()));
    assert_eq!(state_of(&r, &run).await, ServiceState::Suspended);
    assert!(!h.cloud.server_running(&run_server));
    assert!(!h.cloud.server_running(&plain_server));
    // The plain deployment is stopped, not closed.
    let plain_record = r
        .app
        .get_deployment(&plain_id.to_string())
        .await
        .unwrap()
        .deployment;
    assert_eq!(plain_record.state, DeploymentState::Ready);
    // Nothing was deleted, and nothing foreign was touched.
    assert_eq!(destructive_calls(h), deletes);
    assert_eq!(h.cloud.snapshot_ids(), snapshots);
    assert_eq!(h.cloud.server_ids(), servers);
    assert!(h.cloud.server_running("foreign-1"));
    assert!(h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
    assert!(h.cloud.snapshot_exists(&retained));
    // release_runtime is not listed: the stopped runtime stays.
    assert!(!p.applied.iter().any(|a| a.action == "release_runtime"));
    assert!(current(&r, &run).await.deployment.is_some());

    // Listed: the suspended runtime is snapshotted, then destroyed.
    set_policy(h, "project-day", BudgetScope::Project, Some(1), |p| {
        p.actions.hard_stop = vec![
            BudgetAction::Notify,
            BudgetAction::StopRunning,
            BudgetAction::ReleaseRuntime,
        ];
    })
    .await;
    let report = tick(&r).await;
    let p = &report.policies[0];
    assert!(p.failed.is_empty(), "{:?}", p.failed);
    let released: Vec<&str> = p
        .applied
        .iter()
        .filter(|a| a.action == "release_runtime")
        .map(|a| a.target.as_str())
        .collect();
    assert_eq!(released, vec![run.to_string().as_str()]);
    let after = current(&r, &run).await;
    assert_eq!(after.state, ServiceState::Suspended);
    assert!(after.deployment.is_none());
    let new_snapshot = after
        .retained_artifact
        .expect("the data is kept")
        .to_string();
    assert!(h.cloud.snapshot_exists(&new_snapshot));
    assert!(!h.cloud.server_ids().contains(&run_server));
    // Never deleted: retained snapshots, the protected artifact, the
    // foreign server. The plain deployment is not a service instance and
    // is not released.
    assert_eq!(h.cloud.count(Op::DeleteSnapshot), 0);
    assert!(h.cloud.snapshot_exists(&retained));
    assert!(h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
    assert!(h.cloud.server_running("foreign-1"));
    assert!(h.cloud.server_ids().contains(&plain_server));
    assert_eq!(
        current(&r, &kept)
            .await
            .retained_artifact
            .unwrap()
            .to_string(),
        retained
    );
    // The instance can still be resumed from its snapshot later.
    assert_eq!(
        audit(h, "supervisor.release_runtime").await[0].decision,
        "done"
    );
}

// --- leases, idle timeout, max runtime -------------------------------------------------

#[tokio::test]
async fn sup_lease_idle_and_max_runtime_suspend_and_unknown_idle_does_not() {
    let r = rig_with(&[
        ("leased", "lease_secs = 600\n"),
        ("idle", "idle_timeout_secs = 1800\n"),
        ("long", "max_runtime_secs = 3000\n"),
        ("untimed", ""),
    ])
    .await;
    let h = &r.h;
    let leased = deploy(&r, "leased").await.id;
    let idle = deploy(&r, "idle").await.id;
    let long = deploy(&r, "long").await.id;
    let untimed = deploy(&r, "untimed").await.id;

    let report = tick(&r).await;
    assert!(report.lease_expirations.is_empty());
    assert!(report.idle_suspensions.is_empty());
    assert!(report.runtime_limits.is_empty());

    h.clock.advance(700);
    let report = tick(&r).await;
    assert_eq!(
        actions(&report.lease_expirations),
        vec![("lease_expired", leased.to_string().as_str())]
    );
    assert_eq!(report.lease_expirations[0].outcome, ActionOutcome::Applied);
    assert!(report.idle_suspensions.is_empty());
    assert_eq!(state_of(&r, &leased).await, ServiceState::Suspended);
    assert_eq!(state_of(&r, &idle).await, ServiceState::Ready);

    h.clock.advance(1300);
    let report = tick(&r).await;
    assert_eq!(
        actions(&report.idle_suspensions),
        vec![("idle_timeout", idle.to_string().as_str())]
    );
    assert_eq!(state_of(&r, &idle).await, ServiceState::Suspended);
    assert_eq!(state_of(&r, &long).await, ServiceState::Ready);

    h.clock.advance(1100);
    let report = tick(&r).await;
    assert_eq!(
        actions(&report.runtime_limits),
        vec![("max_runtime", long.to_string().as_str())]
    );
    assert_eq!(state_of(&r, &long).await, ServiceState::Suspended);

    // An unknown idle state never suspends: it is reported every tick.
    h.clock.advance(30 * HOUR);
    let report = tick(&r).await;
    assert_eq!(state_of(&r, &untimed).await, ServiceState::Ready);
    assert!(
        report
            .idle_unknown
            .iter()
            .any(|x| x.target == untimed.to_string() && x.outcome == ActionOutcome::Reported)
    );
    // Suspended, never destroyed.
    assert_eq!(destructive_calls(h), 0);
    assert_eq!(h.cloud.server_ids().len(), 4);
    // Each suspension is audited and leaves a notification.
    for action in [
        "supervisor.lease_expired",
        "supervisor.idle_timeout",
        "supervisor.max_runtime",
    ] {
        let entries = audit(h, action).await;
        assert_eq!(entries.len(), 1, "{action}");
        assert_eq!(entries[0].actor, SUPERVISOR_ACTOR);
        assert_eq!(entries[0].decision, "done");
    }
    assert_eq!(notifications(h).await, 3);
}

// --- dry run ---------------------------------------------------------------------------

async fn documents(h: &Harness) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for kind in [
        SERVICE_INSTANCE_KIND,
        NOTIFICATION_KIND,
        BUDGET_RESERVATION_KIND,
        SUPERVISOR_NOTICE_KIND,
        "budget.policy",
    ] {
        for (key, json) in h.ports.catalog.list_documents(kind).await.unwrap() {
            out.push((kind.to_owned(), key, json));
        }
    }
    out
}

#[tokio::test]
async fn sup_dry_run_changes_nothing_but_the_status_document() {
    let r = rig_with(&[("web", "lease_secs = 600\n"), ("other", "")]).await;
    let h = &r.h;
    let web = deploy(&r, "web").await.id;
    let other = deploy(&r, "other").await.id;
    // A reservation a crashed deploy left behind, already expired below.
    budget(h)
        .authorize_and_reserve(
            &SpendRequest::new("service.deploy", "crashed").with_hardware(
                CommercialType::new(SMALL).unwrap(),
                Some(eur(10)),
                0,
            ),
            "cli",
        )
        .await
        .unwrap();
    // A stuck instance that an enforcing tick would mark failed.
    let stuck = ServiceInstance::new(
        "web",
        Version::parse("1.0.0").unwrap(),
        None,
        h.profile.name.clone(),
        h.profile.project.clone(),
        h.profile.zone.clone(),
        SuspendMode::Stop,
        h.clock.now(),
    );
    h.ports
        .catalog
        .put_document(
            SERVICE_INSTANCE_KIND,
            &stuck.id.to_string(),
            &serde_json::to_string(&stuck).unwrap(),
            h.clock.now(),
        )
        .await
        .unwrap();
    set_policy(h, "project-day", BudgetScope::Project, Some(1), |p| {
        p.actions.hard_stop = vec![
            BudgetAction::Notify,
            BudgetAction::StopRunning,
            BudgetAction::ReleaseRuntime,
        ];
    })
    .await;
    h.clock.advance(3 * HOUR);

    let before_docs = documents(h).await;
    let before_audit = audit(h, "").await.len();
    let before_mutations = h.cloud.mutations().len();

    let report = r.app.supervisor_tick(None, true).await.unwrap();
    assert!(report.dry_run);
    let p = &report.policies[0];
    assert_eq!(p.level, ThresholdLevel::HardStop);
    assert!(p.applied.is_empty() && p.failed.is_empty());
    let planned: Vec<&str> = p.planned.iter().map(|a| a.action.as_str()).collect();
    assert_eq!(
        planned,
        vec![
            "notify",
            "stop_running",
            "stop_running",
            "release_runtime",
            "release_runtime"
        ]
    );
    assert_eq!(report.reservations_expired, 1);
    assert_eq!(report.notifications_written, 0);
    assert_eq!(report.count(ActionOutcome::Applied), 0);
    assert_eq!(report.reconcile.interrupted.len(), 1);
    assert!(!report.reconcile.interrupted[0].marked_failed);

    assert_eq!(h.cloud.mutations().len(), before_mutations);
    assert_eq!(documents(h).await, before_docs);
    assert_eq!(audit(h, "").await.len(), before_audit);
    assert_eq!(state_of(&r, &web).await, ServiceState::Ready);
    assert_eq!(state_of(&r, &other).await, ServiceState::Ready);

    // Only the status document says a dry run happened; it does not count
    // as enforcement.
    let status = r.app.supervisor_status().await.unwrap();
    assert!(status.last_dry_run_at.is_some());
    assert_eq!(status.ticks, 0);
    assert_eq!(status.last_tick_at, None);
    assert!(status.stale);
    assert!(
        status.message.contains("last tick: never"),
        "{}",
        status.message
    );
}

// --- status ----------------------------------------------------------------------------

#[tokio::test]
async fn sup_status_says_plainly_when_enforcement_is_not_running() {
    let r = rig_with(&[]).await;
    let h = &r.h;
    let status = r.app.supervisor_status().await.unwrap();
    assert!(status.stale);
    assert_eq!(status.ticks, 0);
    assert!(status.message.contains("NOT running"));
    assert!(status.message.contains("last tick: never"));
    let shown = r.app.budget_status().await.unwrap();
    assert!(shown.caveats[0].contains("only enforced while the supervisor runs"));
    assert!(shown.supervisor.as_ref().unwrap().stale);
    // No storage rate is configured: said in the status.
    assert!(
        shown
            .caveats
            .iter()
            .any(|c| c.contains("storage is not estimated"))
    );

    tick(&r).await;
    let status = r.app.supervisor_status().await.unwrap();
    assert!(!status.stale);
    assert_eq!(status.ticks, 1);
    assert_eq!(status.last_tick_at, status.last_success_at);
    assert_eq!(status.last_error, None);
    assert_eq!(status.running_pid, None);

    h.clock.advance(20 * 60);
    let status = r.app.supervisor_status().await.unwrap();
    assert!(status.stale);
    assert!(
        status.message.contains("20 minutes ago"),
        "{}",
        status.message
    );
    assert!(r.app.budget_status().await.unwrap().caveats[0].contains("NOT running"),);
}

#[tokio::test]
async fn sup_the_loop_ticks_until_cancelled_and_records_who_runs_it() {
    let r = rig_with(&[("web", "lease_secs = 600\n")]).await;
    let h = &r.h;
    let web = deploy(&r, "web").await.id;
    let cancel = CancellationToken::new();
    let supervisor = r.app.supervisor();
    let handle = {
        let cancel = cancel.clone();
        tokio::spawn(async move { supervisor.run_loop(None, 60, cancel).await })
    };
    // The fake clock advances when the loop sleeps: wait for a few ticks.
    let mut seen = None;
    for _ in 0..10_000 {
        let status = r.app.supervisor_status().await.unwrap();
        if status.ticks >= 12 {
            seen = Some(status);
            break;
        }
        tokio::task::yield_now().await;
    }
    let status = seen.expect("the loop ticks");
    assert!(!status.stale);
    assert_eq!(status.running_host.as_deref(), Some("test:1"));
    assert_eq!(status.running_pid, Some(0));
    assert_eq!(status.interval_secs, Some(60));
    // While the loop holds the lease, a single tick is refused.
    let busy = r.app.supervisor_tick(None, false).await.unwrap_err();
    assert_eq!(busy.kind, ErrorKind::Busy);

    cancel.cancel();
    let summary = handle.await.unwrap().unwrap();
    assert!(summary.ticks >= 12);
    assert_eq!(summary.failed_ticks, 0);
    // More than ten minutes of fake time passed: the lease ran out.
    assert_eq!(state_of(&r, &web).await, ServiceState::Suspended);
    // The lease is free again and the status no longer names a loop.
    let status = r.app.supervisor_status().await.unwrap();
    assert_eq!(status.running_pid, None);
    tick(&r).await;
    let _ = h;
}

// --- the global lease ------------------------------------------------------------------

#[tokio::test]
async fn sup_two_concurrent_ticks_one_is_busy_and_does_nothing() {
    let r = rig_with(&[("web", "lease_secs = 600\n")]).await;
    let h = &r.h;
    let web = deploy(&r, "web").await.id;
    h.clock.advance(700);

    let (first, second) = tokio::join!(
        r.app.supervisor_tick(None, false),
        r.app.supervisor_tick(None, false)
    );
    let (ok, busy) = match (first, second) {
        (Ok(report), Err(e)) | (Err(e), Ok(report)) => (report, e),
        other => panic!("exactly one tick must run: {other:?}"),
    };
    assert_eq!(busy.kind, ErrorKind::Busy);
    assert_eq!(busy.kind.exit_code(), 9);
    assert_eq!(ok.lease_expirations.len(), 1);
    assert_eq!(state_of(&r, &web).await, ServiceState::Suspended);
    // One stop, one audit entry, one notification: nothing ran twice.
    assert_eq!(h.cloud.count(Op::StopServer), 1);
    assert_eq!(audit(h, "supervisor.lease_expired").await.len(), 1);
    assert_eq!(r.app.supervisor_status().await.unwrap().ticks, 1);
    // The lease is released: the next tick runs.
    tick(&r).await;
}

// --- a failing action ------------------------------------------------------------------

#[tokio::test]
async fn sup_a_tick_survives_a_failing_action_and_reports_it() {
    let r = rig_with(&[("one", "lease_secs = 600\n"), ("two", "lease_secs = 600\n")]).await;
    let h = &r.h;
    let one = deploy(&r, "one").await.id;
    let two = deploy(&r, "two").await.id;
    h.clock.advance(700);
    // The first stop is refused by the provider.
    h.cloud
        .fail(Op::StopServer, FailureClass::Permission, "denied");

    let report = tick(&r).await;
    assert_eq!(report.lease_expirations.len(), 2);
    let failed: Vec<&ActionRecord> = report
        .lease_expirations
        .iter()
        .filter(|a| a.outcome == ActionOutcome::Failed)
        .collect();
    let applied: Vec<&ActionRecord> = report
        .lease_expirations
        .iter()
        .filter(|a| a.outcome == ActionOutcome::Applied)
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(applied.len(), 1);
    assert!(failed[0].detail.as_deref().unwrap().contains("denied"));
    assert_eq!(report.errors.len(), 1);
    assert!(report.errors[0].contains("lease_expired"));
    let states = [state_of(&r, &one).await, state_of(&r, &two).await];
    assert!(states.contains(&ServiceState::Ready));
    assert!(states.contains(&ServiceState::Suspended));
    let entries = audit(h, "supervisor.lease_expired").await;
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().any(|e| e.decision == "failed"));
    let status = r.app.supervisor_status().await.unwrap();
    assert!(status.last_error.as_deref().unwrap().contains("denied"));
    assert_eq!(status.last_success_at, None);

    // The next tick tries again and succeeds.
    let report = tick(&r).await;
    assert_eq!(report.count(ActionOutcome::Applied), 1);
    assert!(report.errors.is_empty());
    assert_eq!(state_of(&r, &one).await, ServiceState::Suspended);
    assert_eq!(state_of(&r, &two).await, ServiceState::Suspended);
    let status = r.app.supervisor_status().await.unwrap();
    assert_eq!(status.last_error, None);
    assert!(status.last_success_at.is_some());
}

// --- crash recovery --------------------------------------------------------------------

#[tokio::test]
async fn sup_a_reservation_left_by_a_crashed_deploy_expires_and_stops_counting() {
    let r = rig_with(&[]).await;
    let h = &r.h;
    set_policy(h, "project-day", BudgetScope::Project, Some(100), |_| {}).await;
    // The deploy was authorized and reserved, then the process died.
    let request = SpendRequest::new("service.deploy", "crashed")
        .with_hardware(CommercialType::new(SMALL).unwrap(), Some(eur(10)), 0)
        .with_hours(Decimal::from(8));
    budget(h)
        .authorize_and_reserve(&request, "cli")
        .await
        .unwrap();
    let usage = budget(h)
        .usage(&BudgetScope::Project, BudgetWindow::Day, h.clock.now())
        .await
        .unwrap();
    assert_eq!(usage.reserved, Some(eur(80)));
    // 0.80 is held: a second 8 hour request does not fit under 1.00.
    assert!(budget(h).authorize(&request, "cli").await.is_err());

    // Still open: a tick leaves it alone.
    let report = tick(&r).await;
    assert_eq!(report.reservations_expired, 0);

    // It expires after 2 x reserve_hours.
    h.clock.advance(2 * HOUR + 60);
    let report = tick(&r).await;
    assert_eq!(report.reservations_expired, 1);
    assert!(
        h.ports
            .catalog
            .list_documents(BUDGET_RESERVATION_KIND)
            .await
            .unwrap()
            .is_empty()
    );
    let usage = budget(h)
        .usage(&BudgetScope::Project, BudgetWindow::Day, h.clock.now())
        .await
        .unwrap();
    assert_eq!(usage.reserved, Some(eur(0)));
    budget(h).authorize(&request, "cli").await.unwrap();
}

/// Found live on 12 December 2026: a deploy killed while provisioning left
/// its reservation behind, and it counted against `max_instances` until it
/// expired two hours later.
#[tokio::test]
async fn sup_a_crashed_deploy_s_reservation_is_released_when_its_instance_is_settled() {
    let r = rig_with(&[("web", "max_instances = 5\n")]).await;
    let h = &r.h;
    set_policy(h, "project-day", BudgetScope::Project, Some(100), |_| {}).await;
    let ghost = ServiceInstance::new(
        "web",
        Version::parse("1.0.0").unwrap(),
        Some("alpha".into()),
        h.profile.name.clone(),
        h.profile.project.clone(),
        h.profile.zone.clone(),
        SuspendMode::Stop,
        h.clock.now(),
    );
    h.ports
        .catalog
        .put_document(
            SERVICE_INSTANCE_KIND,
            &ghost.id.to_string(),
            &serde_json::to_string(&ghost).unwrap(),
            h.clock.now(),
        )
        .await
        .unwrap();
    let reserve = |subject: &'static str| async move {
        let request = SpendRequest::new("service.deploy", subject)
            .with_hardware(CommercialType::new(SMALL).unwrap(), Some(eur(1)), 0)
            .with_hours(Decimal::from(1));
        budget(h)
            .authorize_and_reserve(&request, "cli")
            .await
            .unwrap()
            .1
    };
    reserve("web").await;
    let other = reserve("another-service").await;

    let report = tick(&r).await;
    assert!(report.reconcile.interrupted[0].marked_failed);
    // Only the reservation of the settled service is gone. The other one
    // may belong to a live process and is left to expire.
    let left = budget(h).reservations(h.clock.now()).await.unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].id, other);
    assert_eq!(report.reservations_expired, 0);
}

async fn force_state(h: &Harness, id: &ServiceInstanceId, state: ServiceState) {
    let json = h
        .ports
        .catalog
        .get_document(SERVICE_INSTANCE_KIND, &id.to_string())
        .await
        .unwrap()
        .unwrap();
    let mut instance: ServiceInstance = serde_json::from_str(&json).unwrap();
    instance.state = state;
    h.ports
        .catalog
        .put_document(
            SERVICE_INSTANCE_KIND,
            &id.to_string(),
            &serde_json::to_string(&instance).unwrap(),
            h.clock.now(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn sup_instances_left_mid_operation_by_a_crash_are_reported_and_failed_only_when_provably_gone()
 {
    let r = rig_with(&[("web", "max_instances = 5\n")]).await;
    let h = &r.h;
    // Crashed before anything was created: no deployment at all.
    let ghost = ServiceInstance::new(
        "web",
        Version::parse("1.0.0").unwrap(),
        Some("alpha".into()),
        h.profile.name.clone(),
        h.profile.project.clone(),
        h.profile.zone.clone(),
        SuspendMode::Stop,
        h.clock.now(),
    );
    h.ports
        .catalog
        .put_document(
            SERVICE_INSTANCE_KIND,
            &ghost.id.to_string(),
            &serde_json::to_string(&ghost).unwrap(),
            h.clock.now(),
        )
        .await
        .unwrap();
    // Crashed in the middle of a suspend and of a resume: a real runtime
    // exists for each.
    let suspending = deploy(&r, "web").await.id;
    force_state(h, &suspending, ServiceState::Suspending).await;
    let resuming = deploy(&r, "web").await.id;
    r.app
        .service_suspend(&resuming.to_string(), "test", None, &rid("suspend"))
        .await
        .unwrap();
    force_state(h, &resuming, ServiceState::Resuming).await;
    let servers = h.cloud.server_ids();
    let deletes = destructive_calls(h);

    let report = tick(&r).await;
    let found = &report.reconcile.interrupted;
    assert_eq!(found.len(), 3, "{found:?}");
    let of = |id: &ServiceInstanceId| found.iter().find(|f| &f.instance == id).unwrap();

    // No runtime can exist: marked failed, with the command to clear it.
    let g = of(&ghost.id);
    assert_eq!(g.state, ServiceState::Provisioning);
    assert_eq!(g.runtime, RuntimeEvidence::ProvablyAbsent);
    assert!(g.marked_failed);
    assert_eq!(
        g.recovery,
        format!("scaleway-client service destroy {}", ghost.id)
    );
    let after = current(&r, &ghost.id).await;
    assert_eq!(after.state, ServiceState::Failed);
    assert!(after.failure.unwrap().contains("interrupted"));

    // A runtime exists: reported with a recovery command, state untouched.
    let s = of(&suspending);
    assert_eq!(s.runtime, RuntimeEvidence::MayExist);
    assert!(!s.marked_failed);
    assert_eq!(
        s.recovery,
        format!("scaleway-client service suspend {suspending}")
    );
    assert_eq!(state_of(&r, &suspending).await, ServiceState::Suspending);
    let m = of(&resuming);
    assert!(!m.marked_failed);
    assert!(m.recovery.contains("scaleway-client"));
    assert_eq!(state_of(&r, &resuming).await, ServiceState::Resuming);

    // Nothing ambiguous was deleted.
    assert_eq!(h.cloud.server_ids(), servers);
    assert_eq!(destructive_calls(h), deletes);
    for command in [&g.recovery, &s.recovery, &m.recovery] {
        assert!(report.reconcile.recovery.contains(command));
    }
    // The agent can read about it, once.
    let told = r.app.notifications(None).await.unwrap();
    assert_eq!(
        told.iter()
            .filter(|n| n.message.contains("Recover with"))
            .count(),
        3
    );
    assert_eq!(audit(h, "supervisor.recover").await.len(), 1);
    let again = tick(&r).await;
    // The failed one is settled; the other two are still reported, but
    // not announced again.
    assert_eq!(again.reconcile.interrupted.len(), 2);
    assert_eq!(again.notifications_written, 0);

    // The recovery command of the interrupted suspend works.
    r.app
        .service_suspend(&suspending.to_string(), "recover", None, &rid("suspend"))
        .await
        .unwrap();
    assert_eq!(state_of(&r, &suspending).await, ServiceState::Suspended);
}

#[tokio::test]
async fn sup_unresolved_cleanup_and_orphans_are_reported_and_never_cleaned() {
    let r = rig_with(&[]).await;
    let h = &r.h;
    let env = h.register_nemotron().await;
    h.cloud
        .fail(Op::AllocateIp, FailureClass::Capacity, "no ip");
    h.cloud.script(
        Op::DeleteVolume,
        None,
        Effect::Fail(FailureClass::Network, "reset".into()),
        u32::MAX,
    );
    let err = r
        .app
        .deploy(env.id.as_str(), None, "deploy-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::CleanupIncomplete);
    h.cloud.clear_scripts();
    let volumes = h.cloud.volume_ids();
    assert_eq!(volumes.len(), 1);

    let report = tick(&r).await;
    assert!(report.reconcile.ran);
    assert_eq!(report.reconcile.unresolved.len(), 1);
    assert!(
        report
            .reconcile
            .recovery
            .contains(&"scaleway-client cleanup".to_owned())
    );
    // Observe mode: the supervisor does not clean, even though it could.
    assert_eq!(h.cloud.volume_ids(), volumes);
}

// --- the delegation gate ---------------------------------------------------------------

fn manage(tool: &str, pairs: &[(&str, &str)]) -> ManageRequest {
    ManageRequest {
        tool: tool.to_owned(),
        arguments: pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        confirm_foreign: false,
        dry_run: false,
        actor: String::new(),
    }
}

#[tokio::test]
async fn gate_a_billable_create_is_refused_over_budget_with_no_upstream_call() {
    let r = rig();
    let h = &r.h;
    let app = r.app.clone().with_actor("agent-a");
    assert_eq!(app.actor(), "agent-a");
    h.upstream.on(
        "instance_server_create",
        vec![Reply::Json(json!({"server": {"id": "srv-1"}}))],
    );
    // The agent may spend 0.50 EUR per day. The GPU type costs 1.40/h.
    set_policy(
        h,
        "agent-a-day",
        BudgetScope::agent("agent-a").unwrap(),
        Some(50),
        |_| {},
    )
    .await;

    let err = app
        .resource_manage(
            None,
            manage(
                "instance_server_create",
                &[("type", BIG), ("image", "ubuntu_noble")],
            ),
            "create-big",
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(err.message.contains("agent-a-day"), "{}", err.message);
    assert!(h.upstream.calls_of("instance_server_create").is_empty());
    let decisions = audit(h, "budget.decision").await;
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].decision, "rejected");
    assert_eq!(decisions[0].actor, "agent-a");

    // A dry run is refused the same way, and audits nothing.
    let mut preview = manage(
        "instance_server_create",
        &[("type", BIG), ("image", "ubuntu_noble")],
    );
    preview.dry_run = true;
    let err = app
        .resource_manage(None, preview, "preview-big")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert_eq!(audit(h, "budget.decision").await.len(), 1);

    // An unknown commercial type has an unknown price: fail closed.
    let err = app
        .resource_manage(
            None,
            manage(
                "instance_server_create",
                &[("type", "MYSTERY-1"), ("image", "ubuntu_noble")],
            ),
            "create-mystery",
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(err.message.contains("unknown"), "{}", err.message);
    assert!(
        h.upstream
            .calls()
            .iter()
            .all(|(tool, _)| tool != "instance_server_create")
    );

    // Under budget: allowed, called once, and audited.
    let done = app
        .resource_manage(
            None,
            manage(
                "instance_server_create",
                &[("type", SMALL), ("image", "ubuntu_noble")],
            ),
            "create-small",
        )
        .await
        .unwrap();
    assert!(done.result.executed);
    assert!(done.result.creates_billable);
    assert_eq!(h.upstream.calls_of("instance_server_create").len(), 1);
    let decisions = audit(h, "budget.decision").await;
    let allowed = decisions.iter().find(|e| e.decision == "allowed").unwrap();
    assert!(
        allowed.detail.contains("\"hardware\":\"GP1-XS\""),
        "{}",
        allowed.detail
    );
    assert!(allowed.detail.contains("agent:agent-a"));
    let upstream = audit(h, "upstream.").await;
    assert_eq!(upstream.len(), 1);
    assert_eq!(upstream[0].action, "upstream.create");
    assert_eq!(upstream[0].decision, "done");
    assert_eq!(upstream[0].actor, "agent-a");
    assert!(upstream[0].subject.contains("instance_server_create"));
    assert!(upstream[0].detail.contains("srv-1"));

    // The same request ID replays the stored result: no second call.
    let replay = app
        .resource_manage(
            None,
            manage(
                "instance_server_create",
                &[("type", SMALL), ("image", "ubuntu_noble")],
            ),
            "create-small",
        )
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(h.upstream.calls_of("instance_server_create").len(), 1);
    assert!(
        app.operation_by_request("create-small")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn gate_inv_2_refuses_a_billable_create_while_a_cleanup_is_unresolved() {
    let r = rig();
    let h = &r.h;
    let env = h.register_nemotron().await;
    h.cloud
        .fail(Op::AllocateIp, FailureClass::Capacity, "no ip");
    h.cloud.script(
        Op::DeleteVolume,
        None,
        Effect::Fail(FailureClass::Network, "reset".into()),
        u32::MAX,
    );
    let err = r
        .app
        .deploy(env.id.as_str(), None, "deploy-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::CleanupIncomplete);

    let err = r
        .app
        .resource_manage(
            None,
            manage(
                "instance_server_create",
                &[("type", SMALL), ("image", "ubuntu_noble")],
            ),
            "create-1",
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::CleanupIncomplete);
    assert!(err.message.contains("INV-2"), "{}", err.message);
    assert_eq!(err.recovery.as_deref(), Some("scaleway-client cleanup"));
    assert!(h.upstream.calls_of("instance_server_create").is_empty());

    // After the cleanup is resolved the create goes through.
    h.cloud.clear_scripts();
    r.app.cleanup(None, false, "cleanup-1").await.unwrap();
    h.upstream.on(
        "instance_server_create",
        vec![Reply::Json(json!({"server": {"id": "srv-1"}}))],
    );
    r.app
        .resource_manage(
            None,
            manage(
                "instance_server_create",
                &[("type", SMALL), ("image", "ubuntu_noble")],
            ),
            "create-2",
        )
        .await
        .unwrap();
    assert_eq!(h.upstream.calls_of("instance_server_create").len(), 1);
}

#[tokio::test]
async fn gate_cost_raising_updates_pass_the_budget_gate() {
    let r = rig();
    let h = &r.h;
    h.upstream.add_tools(vec![
        // SYNTHETIC: `instance_server_update` is not in the recorded
        // v2.68.0 schemas; `block_volume_update` uses the recorded names.
        synthetic_tool(
            "instance",
            "server",
            "update",
            &["server-id", "commercial-type", "name", "zone"],
            &["server-id"],
            false,
        ),
        synthetic_tool(
            "block",
            "volume",
            "update",
            &["volume-id", "size", "perf-iops", "name", "zone"],
            &["volume-id"],
            false,
        ),
    ]);
    h.upstream.on(
        "instance_server_update",
        vec![Reply::Json(json!({"server": {"id": "srv-9"}}))],
    );
    h.upstream.on(
        "block_volume_update",
        vec![Reply::Json(json!({"id": "vol-9"}))],
    );
    set_policy(h, "project", BudgetScope::Project, Some(1000), |p| {
        p.max_hourly_price = Some(eur(50));
    })
    .await;
    let foreign = |tool: &str, pairs: &[(&str, &str)]| ManageRequest {
        confirm_foreign: true,
        actor: "agent-a".to_owned(),
        ..manage(tool, pairs)
    };

    // A rename is not a spend: no budget decision.
    let renamed = r
        .app
        .resource_manage(
            None,
            foreign(
                "instance_server_update",
                &[("server-id", "srv-9"), ("name", "web")],
            ),
            "rename",
        )
        .await
        .unwrap();
    assert!(!renamed.result.creates_billable);
    assert!(audit(h, "budget.decision").await.is_empty());

    // A resize to a type above the hourly ceiling is refused, unsent.
    let calls = h.upstream.calls_of("instance_server_update").len();
    let err = r
        .app
        .resource_manage(
            None,
            foreign(
                "instance_server_update",
                &[("server-id", "srv-9"), ("commercial-type", BIG)],
            ),
            "resize-big",
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(err.message.contains("max_hourly_price"), "{}", err.message);
    assert_eq!(h.upstream.calls_of("instance_server_update").len(), calls);

    // A resize within the ceiling is allowed and audited as billable.
    let resized = r
        .app
        .resource_manage(
            None,
            foreign(
                "instance_server_update",
                &[("server-id", "srv-9"), ("commercial-type", SMALL)],
            ),
            "resize-small",
        )
        .await
        .unwrap();
    assert!(resized.result.creates_billable);
    assert_eq!(
        h.upstream.calls_of("instance_server_update").len(),
        calls + 1
    );

    // Growing a volume goes through the gate. No storage rate is
    // configured: warned that storage is not estimated, not refused.
    let grown = r
        .app
        .resource_manage(
            None,
            foreign(
                "block_volume_update",
                &[("volume-id", "vol-9"), ("size", "40GB")],
            ),
            "grow",
        )
        .await
        .unwrap();
    assert!(grown.result.creates_billable);
    let decisions = audit(h, "budget.decision").await;
    let warned = decisions.iter().find(|e| e.decision == "warned").unwrap();
    assert!(warned.subject.contains("block_volume_update"));
    assert!(
        warned
            .detail
            .contains("storage is not estimated: no storage rate configured")
    );
    assert_eq!(
        audit(h, "upstream.update")
            .await
            .iter()
            .filter(|e| e.decision == "done")
            .count(),
        3
    );
}

// --- storage rates, attribution, the planner ------------------------------------------

#[tokio::test]
async fn fin_storage_is_priced_when_a_rate_is_configured_and_warned_when_not() {
    let h = Harness::new();
    h.cloud.set_product("GP1-XS", Some(product(10, 0)));
    let mut config = test_config();
    // 73 EUR per GB and month is 0.10 EUR per GB and hour (month = 730 h):
    // an absurd price that makes the arithmetic visible.
    config.storage.snapshot_gb_month = Some(eur(7300));
    let app = App::new(
        h.ports.clone(),
        config,
        "test:1:0".into(),
        CancellationToken::new(),
    );
    h.ports.catalog.put_environment(&plain_env()).await.unwrap();
    let done = app.deploy("plain", None, "deploy-1").await.unwrap();
    let scwc_application::lifecycle::deploy::DeployOutcome::Ready { deployment } = done.result
    else {
        panic!("not ready");
    };
    let id = deployment.deployment.id.to_string();
    let volume = h.cloud.volume_ids()[0].clone();
    let size = h
        .ports
        .inventory
        .get_volume(&h.scope(), &VolumeId::new(volume).unwrap())
        .await
        .unwrap()
        .unwrap()
        .size_bytes;

    // A limit far above the estimate: allowed, with the price on record.
    set_policy(&h, "day", BudgetScope::Project, Some(100_000_000), |_| {}).await;
    let snapshots = h.cloud.snapshot_ids().len();
    let captured = app
        .capture(None, Some(&id), Default::default(), "capture-1")
        .await;
    let decisions = audit(&h, "budget.decision").await;
    let capture = decisions
        .iter()
        .find(|e| e.subject.starts_with("artifact.capture:"))
        .unwrap();
    match size {
        Some(bytes) => {
            // Priced: an hourly ESTIMATE from size and rate, no warning.
            captured.unwrap();
            assert_eq!(capture.decision, "allowed", "{}", capture.detail);
            let detail: serde_json::Value = serde_json::from_str(&capture.detail).unwrap();
            let rate: Decimal = detail["hourly_rate"]["amount"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let gb = Decimal::from(bytes) / Decimal::from(1_000_000_000u64);
            assert_eq!(rate, (gb * Decimal::new(1, 1)).normalize().round_dp(6));
            assert!(
                detail
                    .get("incomplete")
                    .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
            );
            assert_eq!(h.cloud.snapshot_ids().len(), snapshots + 1);

            // A limit below one hour of that storage: refused, nothing made.
            set_policy(&h, "day", BudgetScope::Project, Some(1), |_| {}).await;
            h.ports.catalog.put_environment(&plain_env()).await.unwrap();
            let err = app
                .capture(None, Some(&id), Default::default(), "capture-2")
                .await
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::PolicyRefused);
            assert_eq!(h.cloud.snapshot_ids().len(), snapshots + 1);
        }
        None => {
            // The fake reports no size: said so, and not refused.
            captured.unwrap();
            assert_eq!(capture.decision, "warned");
            assert!(capture.detail.contains("the size is not known"));
        }
    }
}

#[tokio::test]
async fn fin_an_agent_facade_attributes_spend_to_its_agent_scope() {
    let r = rig();
    let h = &r.h;
    h.ports.catalog.put_environment(&plain_env()).await.unwrap();
    let app = r.app.clone().with_actor("claude");
    // The agent may only use hardware cheaper than anything on offer.
    set_policy(
        h,
        "claude-none",
        BudgetScope::agent("claude").unwrap(),
        None,
        |p| p.max_hourly_price = Some(eur(1)),
    )
    .await;
    let err = app.deploy("plain", None, "deploy-1").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(err.message.contains("claude-none"), "{}", err.message);
    assert_eq!(h.cloud.count(Op::CreateServer), 0);
    let decision = &audit(h, "budget.decision").await[0];
    assert_eq!(decision.actor, "claude");
    assert!(decision.detail.contains("agent:claude"));

    // The default facade is the CLI: the agent's policy does not apply.
    assert_eq!(r.app.actor(), "cli");
    r.app.deploy("plain", None, "deploy-2").await.unwrap();

    // Facade methods with an `agent` parameter default to the actor.
    register(&r, HARDWARE).await;
    service(&r, "web", "").await;
    let err = app
        .service_deploy("web", DeployServiceOptions::default(), "svc-1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    let estimate = app
        .service_estimate("web", Decimal::ONE, None)
        .await
        .unwrap();
    assert!(matches!(
        estimate.candidates[0].budget,
        Some(SpendDecision::Rejected { .. })
    ));
}

#[tokio::test]
async fn fin_the_planner_does_not_propose_destroying_a_suspended_service_runtime() {
    use scwc_application::finops::{PlannedAction, WasteKind};
    let r = rig_with(&[("web", "")]).await;
    let h = &r.h;
    let web = deploy(&r, "web").await.id;
    r.app
        .service_suspend(&web.to_string(), "test", None, &rid("suspend"))
        .await
        .unwrap();
    // A plain deployment whose server was stopped behind our back is
    // still reported as waste with an action (OD-6).
    h.ports.catalog.put_environment(&plain_env()).await.unwrap();
    r.app.deploy("plain", None, "deploy-plain").await.unwrap();
    let plain_server = h
        .cloud
        .server_ids()
        .into_iter()
        .find(|s| h.cloud.server_running(s))
        .unwrap();
    h.cloud
        .set_server_state(&plain_server, ServerState::Stopped);

    let plan = r.app.plan_optimization(None).await.unwrap();
    let stopped: Vec<_> = plan
        .findings
        .iter()
        .filter(|f| f.kind == WasteKind::StoppedInstance)
        .collect();
    assert_eq!(stopped.len(), 2, "{stopped:?}");
    let service_runtime = stopped
        .iter()
        .find(|f| {
            f.evidence
                .iter()
                .any(|e| e.contains("suspended service runtime"))
        })
        .expect("the suspended instance is reported as such");
    assert_eq!(service_runtime.action, None);
    assert!(service_runtime.evidence[0].contains("resume or destroy with the service commands"));
    assert!(service_runtime.evidence[0].contains(&web.to_string()));
    let plain = stopped
        .iter()
        .find(|f| f.resource.as_ref().is_some_and(|x| x.id == plain_server))
        .unwrap();
    assert!(matches!(
        plain.action,
        Some(PlannedAction::DestroyDeployment { .. })
    ));
}
