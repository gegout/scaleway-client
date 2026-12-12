//! FinOps tests (spec 10.1 "FinOps" row, AC-5) and facade tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rust_decimal::Decimal;
use scwc_application::app::App;
use scwc_application::error::ErrorKind;
use scwc_application::finops::*;
use scwc_application::lifecycle::deploy::DeployOutcome;
use scwc_application::ports::*;
use scwc_application::records::*;
use scwc_domain::*;
use scwc_test_support::*;
use tokio_util::sync::CancellationToken;

fn money(v: i64, cur: &str) -> Money {
    Money::new(
        Decimal::new(v, 2),
        Currency::new(cur).unwrap(),
        TaxTreatment::Excluded,
    )
    .unwrap()
}

fn app(h: &Harness) -> App {
    App::new(
        h.ports.clone(),
        test_config(),
        "test:1:0".into(),
        CancellationToken::new(),
    )
}

fn line(category: &str, m: Money, project: bool) -> ConsumptionLine {
    ConsumptionLine {
        category: category.into(),
        product: None,
        project: project.then(|| "22222222-2222-2222-2222-222222222222".to_owned()),
        money: m,
        quantity: None,
        unit: None,
    }
}

async fn rated_env(h: &Harness) -> EnvironmentRevision {
    let mut env = nemotron();
    env.cost.configured_hourly_rates.insert(
        CommercialType::new("L40S-1-48G").unwrap(),
        money(140, "EUR"),
    );
    h.ports.catalog.put_environment(&env).await.unwrap();
    env
}

async fn deploy(a: &App, req: &str) -> DeploymentRecord {
    match a.deploy("nemotron", None, req).await.unwrap().result {
        DeployOutcome::Ready { deployment } => deployment.deployment,
        DeployOutcome::Plan { .. } => panic!("plan"),
    }
}

#[tokio::test]
async fn fin_02_actual_estimated_and_forecast_stay_separate() {
    let h = Harness::new();
    rated_env(&h).await;
    let a = app(&h);
    deploy(&a, "r1").await;
    h.clock.advance(7200);
    h.cloud.set_billing(Ok(ConsumptionReport {
        period: "2026-12".into(),
        lines: vec![
            line("Compute", money(1234, "EUR"), true),
            line("Network", money(100, "EUR"), true),
            line("Support", money(500, "USD"), false),
        ],
        updated_at: Some("2026-12-12T08:00:00Z".into()),
    }));
    let v = a.costs(None, None).await.unwrap();
    let ReportedCosts::Available {
        lines,
        totals,
        stale,
        ..
    } = &v.reported
    else {
        panic!("reported should be available");
    };
    assert!(!stale);
    assert!(lines.iter().all(|l| l.kind == CostKind::ProviderReported));
    assert!(
        lines
            .iter()
            .all(|l| l.provenance == RateProvenance::ProviderBilling)
    );
    // Never sum currencies: one total per currency.
    assert_eq!(totals.len(), 2);
    assert!(totals.contains(&money(1334, "EUR")));
    assert!(totals.contains(&money(500, "USD")));
    // The unallocated line is labelled.
    assert_eq!(lines[2].coverage, Coverage::Unallocated);
    // Estimates are a different kind, with their provenance.
    let est = &v.estimated[0];
    let hourly = est.hourly.as_ref().unwrap();
    assert_eq!(hourly.kind, CostKind::EstimatedBurnRate);
    assert_eq!(hourly.money, money(140, "EUR"));
    // Two hours and a few seconds of readiness polling at 1.40 per hour.
    let accrued = est.accrued.as_ref().unwrap().amount;
    assert!(
        accrued >= Decimal::new(280, 2) && accrued < Decimal::new(281, 2),
        "{accrued}"
    );
    assert_eq!(v.forecast[0].kind, CostKind::Forecast);
    assert_eq!(v.forecast[0].money.amount, Decimal::new(3360, 2));
    // INV-8: nothing estimated appears among the reported lines.
    let json = serde_json::to_value(&v).unwrap();
    assert_eq!(json["reported"]["lines"][0]["kind"], "provider_reported");
    assert_eq!(
        json["estimated"][0]["hourly"]["kind"],
        "estimated_burn_rate"
    );
    assert!(
        v.notes
            .iter()
            .any(|n| n.contains("never provider-reported"))
    );
}

#[tokio::test]
async fn fin_01_missing_billing_is_unavailable_and_nothing_is_invented() {
    let h = Harness::new();
    h.register_nemotron().await;
    let a = app(&h);
    deploy(&a, "r1").await;
    let v = a.costs(None, None).await.unwrap();
    assert!(
        matches!(&v.reported, ReportedCosts::Unavailable { reason } if reason.contains("no billing tool"))
    );
    // Unknown rate: the estimate is absent, never zero.
    assert!(v.estimated[0].hourly.is_none());
    assert!(v.estimated[0].accrued.is_none());
    assert!(v.estimated_hourly_totals.is_empty());
    assert!(v.forecast.is_empty());
    assert!(v.notes.iter().any(|n| n.contains("unknown rate")));

    h.cloud
        .set_billing(Err(BillingError::Permission("BillingReadOnly".into())));
    let v = a.costs(None, None).await.unwrap();
    assert!(
        matches!(&v.reported, ReportedCosts::Unavailable { reason } if reason.contains("permission"))
    );
    assert!(a.costs(None, Some("december")).await.is_err());
}

#[tokio::test]
async fn fin_06_stale_data_is_reported_as_stale() {
    let h = Harness::new();
    h.register_nemotron().await;
    let a = app(&h);
    h.cloud.set_billing(Ok(ConsumptionReport {
        period: "2026-12".into(),
        lines: vec![line("Compute", money(1000, "EUR"), true)],
        updated_at: None,
    }));
    a.costs(None, None).await.unwrap();
    // The next refresh fails: the cached copy is shown, flagged stale.
    h.cloud
        .set_billing(Err(BillingError::Failed("timeout".into())));
    h.clock.advance(60);
    let v = a.costs(None, None).await.unwrap();
    let ReportedCosts::Available {
        stale,
        note,
        totals,
        ..
    } = &v.reported
    else {
        panic!("cached copy expected");
    };
    assert!(stale);
    assert!(note.as_deref().unwrap().contains("refresh failed"));
    assert_eq!(totals, &vec![money(1000, "EUR")]);

    // Monitoring persists last success and reports staleness.
    let m = a.monitor_once(None, 300).await.unwrap();
    assert!(m.state.last_success.is_some());
    assert_eq!(m.state.next_due.unwrap(), h.clock.now().plus_secs(300));
    assert!(m.note.contains("only while this process is alive"));
    h.cloud.fail(Op::ListServers, FailureClass::Network, "down");
    h.clock.advance(7200);
    let m = a.monitor_once(None, 300).await.unwrap();
    assert!(m.stale, "last success is older than the freshness limit");
    assert!(m.state.last_error.is_some());
    assert!(!m.state.incomplete.is_empty());
}

#[tokio::test]
async fn fin_03_idle_needs_evidence_and_foreign_resources_get_no_action() {
    let h = Harness::new();
    let mut env = rated_env(&h).await;
    env.revision = 2;
    env.cost.idle_timeout_secs = Some(600);
    env.cost.max_runtime_secs = Some(3600);
    h.ports.catalog.put_environment(&env).await.unwrap();
    let a = app(&h);
    let d = deploy(&a, "r1").await;
    h.cloud
        .add_foreign_server("srv-web", "web-1", &["prod"], true);
    h.cloud.add_ip("ip-web", &["prod"]);
    h.cloud.add_volume("vol-web", "web-data");
    let ghost = OwnershipMarker::new(DeploymentId::generate(), AttemptId::generate());
    h.cloud
        .add_foreign_server("srv-ghost", &ghost.resource_name(), &[], true);

    let idle = a.find_idle(None).await.unwrap();
    // Missing telemetry means unknown, not idle; no action is offered.
    assert_eq!(idle.len(), 1);
    assert_eq!(idle[0].kind, WasteKind::IdleUnknown);
    assert!(idle[0].action.is_none());
    assert!(idle[0].evidence[0].contains("unknown, not idle"));

    h.clock.advance(4000);
    let idle = a.find_idle(None).await.unwrap();
    let over = idle
        .iter()
        .find(|f| f.kind == WasteKind::MaxRuntimeExceeded)
        .unwrap();
    assert_eq!(
        over.action,
        Some(PlannedAction::DestroyDeployment { deployment: d.id })
    );
    assert_eq!(over.hourly_saving, Some(money(140, "EUR")));

    let orphans = a.find_orphans(None).await.unwrap();
    let by = |id: &str| {
        orphans
            .iter()
            .find(|f| f.resource.as_ref().is_some_and(|r| r.id == id))
    };
    // Foreign unattached IP: reported, never actionable.
    let ip = by("ip-web").unwrap();
    assert_eq!(ip.ownership, OwnershipVerdict::Foreign);
    assert!(ip.action.is_none());
    // Marked without a record: ambiguous, never actionable.
    let g = by("srv-ghost").unwrap();
    assert_eq!(g.ownership, OwnershipVerdict::Ambiguous);
    assert!(g.action.is_none());
    // Plain foreign server and volume: not even listed.
    assert!(by("srv-web").is_none());
    assert!(by("vol-web").is_none());
}

#[tokio::test]
async fn fin_05_plan_is_read_only_expires_and_needs_authorization() {
    let h = Harness::new();
    let mut env = rated_env(&h).await;
    env.revision = 2;
    env.cost.max_runtime_secs = Some(3600);
    h.ports.catalog.put_environment(&env).await.unwrap();
    let a = app(&h);
    let d = deploy(&a, "r1").await;
    h.clock.advance(4000);
    h.cloud.clear_calls();
    let plan = a.plan_optimization(None).await.unwrap();
    assert!(h.cloud.mutations().is_empty(), "a plan is read only");
    assert_eq!(plan.expires_at, plan.created_at.plus_secs(900));
    let f = plan.findings.iter().find(|f| f.action.is_some()).unwrap();
    assert_eq!(f.ownership, OwnershipVerdict::Owned);
    assert!(!f.evidence.is_empty() && !f.risks.is_empty() && f.policy_basis.is_some());

    // Not authorized: refused, nothing happens.
    let err = a
        .apply_optimization(None, &plan.id, false, "a1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(h.cloud.mutations().is_empty());
    assert!(
        a.apply_optimization(None, "plan-unknown", true, "a2")
            .await
            .is_err()
    );

    // Authorized: applied, with verified cleanup.
    let report = a
        .apply_optimization(None, &plan.id, true, "a3")
        .await
        .unwrap()
        .result;
    assert_eq!(report.actions.len(), 1);
    assert!(report.actions[0].applied, "{:?}", report.actions);
    assert_eq!(h.billable_left(), 0);
    let closed = a.get_deployment(&d.id.to_string()).await.unwrap();
    assert_eq!(closed.deployment.state, DeploymentState::Closed);
    // Historical summaries survive the deletion (FIN-07).
    let v = a.costs(None, None).await.unwrap();
    assert_eq!(v.history.len(), 1);
    assert!(v.history[0].accrued.is_some());
    assert!(v.estimated.is_empty());
    // A plan is applied at most once.
    assert!(
        a.apply_optimization(None, &plan.id, true, "a4")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn fin_05_expired_plan_and_changed_conditions_are_not_applied() {
    let h = Harness::new();
    let mut env = rated_env(&h).await;
    env.revision = 2;
    env.cost.max_runtime_secs = Some(3600);
    h.ports.catalog.put_environment(&env).await.unwrap();
    let a = app(&h);
    deploy(&a, "r1").await;
    h.clock.advance(4000);
    let plan = a.plan_optimization(None).await.unwrap();
    h.clock.advance(901);
    let err = a
        .apply_optimization(None, &plan.id, true, "a1")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(err.message.contains("expired"));

    // New plan; then the condition changes before it is applied: the
    // server now carries someone else's marker.
    let plan = a.plan_optimization(None).await.unwrap();
    let server = h.cloud.server_ids().remove(0);
    let other = OwnershipMarker::new(DeploymentId::generate(), AttemptId::generate());
    h.cloud.rename_server(&server, &other.resource_name(), &[]);
    h.cloud.clear_calls();
    let report = a
        .apply_optimization(None, &plan.id, true, "a2")
        .await
        .unwrap()
        .result;
    // The recheck still sees an owned record, so destroy runs, and the
    // ownership proof inside cleanup refuses the server.
    assert!(
        report.actions.iter().all(|x| !x.applied),
        "{:?}",
        report.actions
    );
    assert_eq!(h.cloud.count(Op::DeleteServer), 0);
    assert_eq!(h.cloud.server_ids().len(), 1);
}

#[tokio::test]
async fn fin_05_a_recommendation_never_deletes_a_protected_or_referenced_artifact() {
    let h = Harness::new();
    let mut env = nemotron();
    env.retention.keep_last = Some(0);
    h.ports.catalog.put_environment(&env).await.unwrap();
    let a = app(&h);
    // A managed, protected artifact captured for this environment.
    h.cloud.add_snapshot("snap-old");
    let mut artifact = Artifact::imported(
        "snap-old".into(),
        ArtifactKind::Snapshot,
        h.profile.project.clone(),
        h.profile.zone.clone(),
    );
    artifact.managed = true;
    artifact.lineage = Lineage::Captured {
        environment: env.id.clone(),
        revision: 1,
        parent: None,
        source_volume: None,
    };
    artifact.captured_at = Some(h.clock.now());
    h.ports.catalog.put_artifact(&artifact).await.unwrap();
    let plan = a.plan_optimization(None).await.unwrap();
    let f = plan
        .findings
        .iter()
        .find(|f| f.kind == WasteKind::RetentionExceeded)
        .unwrap();
    assert!(f.action.is_none(), "protected: no action is even offered");
    let report = a
        .apply_optimization(None, &plan.id, true, "a1")
        .await
        .unwrap()
        .result;
    assert!(report.actions.is_empty());
    assert!(h.cloud.snapshot_exists("snap-old"));
    assert_eq!(h.cloud.count(Op::DeleteSnapshot), 0);
}

#[tokio::test]
async fn fin_04_estimate_uses_verified_then_configured_rates_and_says_unknown() {
    let h = Harness::new();
    rated_env(&h).await;
    h.cloud.set_product(
        "L40S-2-48G",
        Some(ProductInfo {
            availability: Availability::Available,
            hourly_rate: Some(money(280, "EUR")),
            architecture: None,
            gpu_count: Some(2),
        }),
    );
    let a = app(&h);
    let e = a
        .estimate_cost("nemotron", Decimal::from(10))
        .await
        .unwrap();
    assert_eq!(
        e.candidates[0].provenance,
        Some(RateProvenance::ConfiguredRate)
    );
    assert_eq!(e.candidates[0].forecast, Some(money(1400, "EUR")));
    assert_eq!(
        e.candidates[1].provenance,
        Some(RateProvenance::VerifiedRate)
    );
    assert_eq!(e.candidates[2].hourly, None);
    assert_eq!(e.candidates[2].forecast, None);
    assert!(e.note.contains("FORECAST"));
}

// --- facade: operations, idempotency, scope ------------------------------------------

#[tokio::test]
async fn ops_01_a_repeated_request_id_replays_and_never_provisions_twice() {
    let h = Harness::new();
    h.register_nemotron().await;
    let a = app(&h);
    let first = a.deploy("nemotron", None, "req-42").await.unwrap();
    assert!(!first.replayed);
    h.cloud.clear_calls();
    let second = a.deploy("nemotron", None, "req-42").await.unwrap();
    assert!(second.replayed);
    assert_eq!(second.operation, first.operation);
    assert_eq!(second.result, first.result);
    assert!(h.cloud.calls().is_empty(), "a replay touches nothing");
    // The same request ID cannot be reused for something else.
    assert!(a.destroy(Some("nemotron"), None, "req-42").await.is_err());
    // Status is durable and carries the outcome.
    let op = a
        .operation_status(&first.operation.to_string())
        .await
        .unwrap();
    assert_eq!(op.outcome, OperationOutcome::Succeeded);
    assert_eq!(op.kind, OperationKind::Deploy);
    assert!(a.deploy("nemotron", None, "bad id!").await.is_err());
}

#[tokio::test]
async fn ops_01_a_failed_operation_replays_its_structured_error() {
    let h = Harness::new();
    h.register_nemotron().await;
    for t in ["L40S-1-48G", "L40S-2-48G", "H100-1-80G"] {
        h.cloud.out_of_stock(t);
    }
    let a = app(&h);
    let e1 = a.deploy("nemotron", None, "req-1").await.unwrap_err();
    h.cloud.clear_calls();
    let e2 = a.deploy("nemotron", None, "req-1").await.unwrap_err();
    assert_eq!(e1, e2);
    assert_eq!(e2.kind, ErrorKind::CapacityExhausted);
    assert!(h.cloud.calls().is_empty());
}

#[tokio::test]
async fn ops_01_cancel_operation_compensates_and_records_cancelled() {
    let h = Harness::new();
    h.register_nemotron().await;
    h.cloud.set_never_running(true);
    let a = app(&h);
    let canceller = a.clone();
    let cloud = h.cloud.clone();
    let task = tokio::spawn(async move {
        while cloud.count(Op::StartServer) == 0 {
            tokio::task::yield_now().await;
        }
        let ops = canceller.ports.catalog.list_operations(10).await.unwrap();
        canceller
            .cancel_operation(&ops[0].id.to_string())
            .await
            .unwrap()
    });
    let err = a.deploy("nemotron", None, "req-c").await.unwrap_err();
    let flagged = task.await.unwrap();
    assert!(flagged.cancel_requested);
    assert_eq!(err.kind, ErrorKind::Interrupted);
    assert_eq!(h.billable_left(), 0);
    let op = a.operation_status(&flagged.id.to_string()).await.unwrap();
    assert_eq!(op.outcome, OperationOutcome::Cancelled);
}

#[tokio::test]
async fn ops_01_operations_of_a_dead_process_are_marked_interrupted() {
    let h = Harness::new();
    let a = app(&h);
    let other = scwc_application::operations::Operations::new(
        h.ports.clone(),
        "test:999:dead".into(),
        CancellationToken::new(),
    );
    let scwc_application::operations::Begin::New(record, _) = other
        .begin(OperationKind::Deploy, "req-dead", "deploy:x")
        .await
        .unwrap()
    else {
        panic!("new operation expected");
    };
    let swept = a
        .operations
        .sweep(|owner| Some(owner != "test:999:dead"))
        .await
        .unwrap();
    assert_eq!(swept, vec![record.id]);
    let op = a.operation_status(&record.id.to_string()).await.unwrap();
    assert_eq!(op.outcome, OperationOutcome::Interrupted);
    assert!(op.progress.contains("no worker continues it"));
}

#[tokio::test]
async fn cli_03_destroy_needs_an_explicit_and_unambiguous_scope() {
    let h = Harness::new();
    h.register_nemotron().await;
    let a = app(&h);
    assert!(a.destroy(None, None, "d0").await.is_err());
    assert!(
        a.destroy(Some("nemotron"), None, "d1").await.is_err(),
        "nothing open"
    );
    let d = deploy(&a, "r1").await;
    assert!(
        a.destroy(Some("other-env"), Some(&d.id.to_string()), "d2")
            .await
            .is_err()
    );
    let report = a
        .destroy(Some("nemotron"), None, "d3")
        .await
        .unwrap()
        .result;
    assert!(report.is_clean());
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn cat_01_register_keeps_identical_content_and_versions_changes() {
    let h = Harness::new();
    let a = app(&h);
    let manifest = scwc_adapters_local::config::parse_manifest(NEMOTRON_MANIFEST, "x").unwrap();
    let r1 = a
        .register_environment(&manifest, "reg-1")
        .await
        .unwrap()
        .result;
    assert_eq!(r1.revision, 1);
    let same = a
        .register_environment(&manifest, "reg-2")
        .await
        .unwrap()
        .result;
    assert_eq!(same.revision, 1);
    let mut changed = manifest.clone();
    changed.description = "changed".into();
    let r2 = a
        .register_environment(&changed, "reg-3")
        .await
        .unwrap()
        .result;
    assert_eq!(r2.revision, 2);
    // Unknown profile and unknown recipe are rejected before any write.
    let mut bad = manifest.clone();
    bad.name = "other".into();
    bad.profile = "nope".into();
    assert!(a.register_environment(&bad, "reg-4").await.is_err());
    assert_eq!(a.list_environments().await.unwrap().len(), 1);
}

#[tokio::test]
async fn chat_01_connect_reuses_the_runtime_and_warns_about_plain_http_every_session() {
    let h = Harness::new();
    h.register_nemotron().await;
    let a = app(&h);
    let c1 = a.chat_connect("nemotron", "chat-1").await.unwrap();
    assert!(!c1.reused);
    assert!(c1.endpoint.base_url.starts_with("http://51.15.0."));
    assert!(c1.endpoint.base_url.ends_with(":8330/v1"));
    assert!(c1.endpoint.token.is_some());
    assert!(c1.warnings.iter().any(|w| w.contains("plain HTTP")));
    h.cloud.clear_calls();
    let c2 = a.chat_connect("nemotron", "chat-2").await.unwrap();
    assert!(c2.reused);
    assert_eq!(c2.deployment.id, c1.deployment.id);
    assert!(c2.warnings.iter().any(|w| w.contains("plain HTTP")));
    assert!(h.cloud.mutations().is_empty());
}

#[tokio::test]
async fn cat_03_inventory_marks_ownership_without_claiming_foreign_resources() {
    let h = Harness::new();
    h.register_nemotron().await;
    let a = app(&h);
    let d = deploy(&a, "r1").await;
    h.cloud.add_foreign_server("srv-web", "web-1", &[], true);
    a.import_artifact(None, NEMOTRON_SNAPSHOT).await.unwrap();
    let list = a.list_resources(None).await.unwrap();
    let own = list
        .servers
        .iter()
        .find(|s| s.resource.id.as_str() != "srv-web")
        .unwrap();
    assert_eq!(own.ownership, format!("owned by deployment {}", d.id));
    let web = list
        .servers
        .iter()
        .find(|s| s.resource.id.as_str() == "srv-web")
        .unwrap();
    assert_eq!(web.ownership, "foreign");
    assert_eq!(
        list.snapshots[0].ownership,
        "registered artifact (protected)"
    );
    assert!(list.note.contains("not proof of ownership"));
    // Imported artifacts default to protected and unmanaged.
    let art = a.get_artifact(NEMOTRON_SNAPSHOT).await.unwrap();
    assert!(art.protected && !art.managed);
}

const ADHOC_MANIFEST: &str = r#"
name = "adhoc"
profile = "default"
zone = "fr-par-2"
[base]
image = "ubuntu_noble"
[[candidates]]
type = "GP1-XS"
[ssh]
user = "ubuntu"
key_ref = "/keys/id_ed25519"
"#;

#[tokio::test]
async fn cat_01_unregister_is_refused_while_a_deployment_is_open_and_keeps_history() {
    let h = Harness::new();
    let a = app(&h);
    let manifest = scwc_adapters_local::config::parse_manifest(ADHOC_MANIFEST, "x").unwrap();
    a.register_environment(&manifest, "reg").await.unwrap();
    assert!(matches!(
        a.deploy("adhoc", None, "dep").await.unwrap().result,
        DeployOutcome::Ready { .. }
    ));

    // INV-1: the definition is needed to clean the runtime, so it stays.
    let refused = a.unregister_environment("adhoc", "un-1").await.unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Usage);
    assert!(refused.message.contains("open deployments"));
    assert_eq!(a.list_environments().await.unwrap().len(), 1);

    assert!(
        a.destroy(Some("adhoc"), None, "des")
            .await
            .unwrap()
            .result
            .is_clean()
    );
    let done = a
        .unregister_environment("adhoc", "un-2")
        .await
        .unwrap()
        .result;
    assert_eq!(done.revisions_removed, 1);
    assert!(a.list_environments().await.unwrap().is_empty());
    assert!(a.unregister_environment("adhoc", "un-3").await.is_err());

    // Revision 1 was deployed. A new definition under the same name does
    // not reuse that number.
    let mut changed = manifest.clone();
    changed.description = "second life".into();
    let again = a
        .register_environment(&changed, "reg-2")
        .await
        .unwrap()
        .result;
    assert_eq!(again.revision, 2);
}

#[tokio::test]
async fn build_01_exec_runs_one_command_or_one_script_on_a_ready_deployment() {
    use scwc_application::app::ExecRequest;
    use secrecy::{ExposeSecret, SecretString};
    let h = Harness::new();
    let a = app(&h);
    let manifest = scwc_adapters_local::config::parse_manifest(ADHOC_MANIFEST, "x").unwrap();
    a.register_environment(&manifest, "reg").await.unwrap();

    // No deployment yet: nothing reaches a guest.
    let request = |argv: &[&str], script: Option<&str>| ExecRequest {
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        script: script.map(SecretString::from),
        sudo: script.is_some(),
        timeout_secs: 30,
    };
    assert!(
        a.exec(Some("adhoc"), None, request(&["uname"], None))
            .await
            .is_err()
    );
    a.deploy("adhoc", None, "dep").await.unwrap();

    h.guest
        .on(&["uname", "-a"], vec![guest_ok("Linux guest\n")]);
    let out = a
        .exec(Some("adhoc"), None, request(&["uname", "-a"], None))
        .await
        .unwrap();
    assert_eq!((out.exit_code, out.stdout.as_str()), (0, "Linux guest\n"));

    // A script travels on stdin to `bash -s`; a non-zero exit is reported.
    h.guest.on(&["bash", "-s"], vec![guest_exit(4, "nope")]);
    let out = a
        .exec(Some("adhoc"), None, request(&[], Some("exit 4\n")))
        .await
        .unwrap();
    assert_eq!(out.exit_code, 4);
    {
        let commands = h.guest.commands.lock().unwrap();
        let last = commands.last().unwrap();
        assert_eq!(last.argv, ["bash", "-s"]);
        assert!(last.sudo);
        assert_eq!(
            last.stdin_secret.as_ref().unwrap().expose_secret(),
            "exit 4\n"
        );
    }

    // Neither or both is a usage error and runs nothing.
    let before = h.guest.argvs().len();
    for bad in [request(&[], None), request(&["ls"], Some("ls\n"))] {
        let e = a.exec(Some("adhoc"), None, bad).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Usage);
    }
    assert_eq!(h.guest.argvs().len(), before);
}
