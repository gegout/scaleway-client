//! Budget engine tests (design v2, section 7): usage per scope, the spend
//! gate, reservations, audit and concurrency. All fakes (QA-03).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rust_decimal::Decimal;
use scwc_application::budget::*;
use scwc_application::error::ErrorKind;
use scwc_application::ports::*;
use scwc_application::records::*;
use scwc_domain::*;
use scwc_test_support::*;

const HOUR: i64 = 3600;

fn money(cents: i64, currency: &str) -> Money {
    Money::new(
        Decimal::new(cents, 2),
        Currency::new(currency).unwrap(),
        TaxTreatment::Excluded,
    )
    .unwrap()
}

fn eur(cents: i64) -> Money {
    money(cents, "EUR")
}

fn engine(h: &Harness) -> BudgetEngine {
    BudgetEngine::new(
        h.ports.clone(),
        BudgetSettings {
            scope: Some(h.scope()),
            stale_after_secs: 3600,
            ..Default::default()
        },
    )
}

/// A deployment created `age_secs` ago. `closed_ago`: closed that long ago.
async fn deployment(
    h: &Harness,
    environment: &str,
    rate: Option<Money>,
    age_secs: i64,
    closed_ago: Option<i64>,
) -> DeploymentRecord {
    let now = h.clock.now();
    let d = DeploymentRecord {
        id: DeploymentId::generate(),
        environment: EnvironmentId::new(environment).unwrap(),
        revision: 1,
        purpose: DeploymentPurpose::Deploy,
        profile: h.profile.name.clone(),
        organization: None,
        project: h.profile.project.clone(),
        zone: h.profile.zone.clone(),
        state: if closed_ago.is_some() {
            DeploymentState::Closed
        } else {
            DeploymentState::Ready
        },
        selected_hardware: Some(CommercialType::new("L4-1-24G").unwrap()),
        ready_attempt: None,
        public_ipv4: None,
        endpoint_base_url: None,
        failure_class: None,
        failure_message: None,
        hourly_rate: rate,
        created_at: Timestamp(now.0 - age_secs),
        updated_at: now,
        ready_at: None,
        closed_at: closed_ago.map(|ago| Timestamp(now.0 - ago)),
    };
    h.ports.catalog.insert_deployment(&d).await.unwrap();
    d
}

async fn save(h: &Harness, instance: &ServiceInstance) {
    h.ports
        .catalog
        .put_document(
            "service.instance",
            &instance.id.to_string(),
            &serde_json::to_string(instance).unwrap(),
            h.clock.now(),
        )
        .await
        .unwrap();
}

/// A Ready instance of `service`, linked to `d`, running since `d` started.
async fn instance(
    h: &Harness,
    service: &str,
    agent: Option<&str>,
    d: Option<&DeploymentRecord>,
) -> ServiceInstance {
    let mut i = ServiceInstance::new(
        service,
        Version::parse("1.0.0").unwrap(),
        agent.map(str::to_owned),
        h.profile.name.clone(),
        h.profile.project.clone(),
        h.profile.zone.clone(),
        SuspendMode::Stop,
        h.clock.now(),
    );
    i.state = ServiceState::Ready;
    if let Some(d) = d {
        i.link_deployment(d.id);
        i.start_compute(d.created_at);
        i.hourly_rate = d.hourly_rate.clone();
    }
    save(h, &i).await;
    i
}

fn day_policy(name: &str, scope: BudgetScope, limit_cents: i64) -> BudgetPolicy {
    let mut p = BudgetPolicy::new(name, scope);
    p.limits
        .push(BudgetLimit::new(BudgetWindow::Day, eur(limit_cents)));
    p
}

fn request(rate_cents: Option<i64>, hours: i64) -> SpendRequest {
    SpendRequest::new("service.deploy", "web-demo")
        .with_hardware(
            CommercialType::new("L4-1-24G").unwrap(),
            rate_cents.map(eur),
            1,
        )
        .with_hours(Decimal::from(hours))
}

async fn decisions(h: &Harness) -> Vec<AuditEntry> {
    h.ports
        .catalog
        .list_audit(100, Some(AUDIT_DECISION))
        .await
        .unwrap()
}

// The fake clock starts at 2026-12-12T09:10:00Z, a Saturday.

#[tokio::test]
async fn bud_usage_is_attributed_per_scope_and_window() {
    let h = Harness::new();
    let e = engine(&h);
    let now = h.clock.now();
    // A service deployment for agent claude: 3.60 per hour, for two hours.
    let d1 = deployment(&h, "svc-web-demo", Some(eur(360)), 2 * HOUR, None).await;
    instance(&h, "web-demo", Some("claude"), Some(&d1)).await;
    // A plain environment deployment: 2.00 per hour, for one hour.
    let d2 = deployment(&h, "nemotron", Some(eur(200)), HOUR, None).await;

    let estimated = |scope: BudgetScope, window: BudgetWindow| {
        let e = e.clone();
        async move { e.usage(&scope, window, now).await.unwrap().estimated }
    };
    let day = BudgetWindow::Day;
    assert_eq!(estimated(BudgetScope::Account, day).await, Some(eur(920)));
    assert_eq!(estimated(BudgetScope::Project, day).await, Some(eur(920)));
    assert_eq!(
        estimated(BudgetScope::agent("claude").unwrap(), day).await,
        Some(eur(720))
    );
    assert_eq!(
        estimated(BudgetScope::service("web-demo").unwrap(), day).await,
        Some(eur(720))
    );
    assert_eq!(
        estimated(BudgetScope::Deployment(d2.id), day).await,
        Some(eur(200))
    );
    assert_eq!(
        estimated(BudgetScope::Deployment(d1.id), BudgetWindow::Deployment).await,
        Some(eur(720))
    );
    // Nothing is attributed to an agent or a service that ran nothing.
    assert_eq!(
        estimated(BudgetScope::agent("codex").unwrap(), day).await,
        None
    );
    assert_eq!(
        estimated(BudgetScope::service("other").unwrap(), day).await,
        None
    );
    // The hour window started at 09:00: ten minutes of each.
    assert_eq!(
        estimated(BudgetScope::Account, BudgetWindow::Hour)
            .await
            .unwrap()
            .amount
            .round_dp(4),
        Decimal::new(9333, 4)
    );
    assert_eq!(
        estimated(BudgetScope::Account, BudgetWindow::Week).await,
        Some(eur(920))
    );
    assert_eq!(
        estimated(BudgetScope::Account, BudgetWindow::Month).await,
        Some(eur(920))
    );

    // Projected = estimated + burn rate x the rest of the window.
    let u = e.usage(&BudgetScope::Account, day, now).await.unwrap();
    assert_eq!(u.window_start.unwrap().to_rfc3339(), "2026-12-12T00:00:00Z");
    assert_eq!(u.window_end.unwrap().to_rfc3339(), "2026-12-13T00:00:00Z");
    assert_eq!(u.burn_rate_hourly, Some(eur(560)));
    // 53 400 seconds are left in the day: 9.20 + 5.60 x 53400 / 3600.
    assert_eq!(u.window_end.unwrap().since(now), 53_400);
    assert_eq!(
        u.projected.as_ref().unwrap().amount.round_dp(4),
        Decimal::new(92_266_667, 6).round_dp(4)
    );
    assert_eq!(u.reserved, Some(eur(0)));
    // INV-8: nothing local is presented as provider-reported.
    assert_eq!(u.reported, None);
    assert!(
        u.incomplete
            .iter()
            .any(|n| n.contains("no provider-reported figure")),
        "{:?}",
        u.incomplete
    );
    assert!(
        u.incomplete
            .iter()
            .any(|n| n.contains("storage and public IP costs are not included"))
    );
    assert!(u.blocking.is_empty());
    // A deployment window has no end, so no projection.
    let u = e
        .usage(
            &BudgetScope::Deployment(d1.id),
            BudgetWindow::Deployment,
            now,
        )
        .await
        .unwrap();
    assert_eq!(u.projected, None);
    assert_eq!((u.window_start, u.window_end), (None, None));
}

#[tokio::test]
async fn bud_usage_is_clipped_to_the_window_and_to_the_life_of_the_deployment() {
    let h = Harness::new();
    let e = engine(&h);
    let now = h.clock.now();
    // Created 12 hours ago (21:10 the day before), closed 8 hours ago
    // (01:10 today): 4 hours in total, 1 h 10 min of them today.
    deployment(&h, "nemotron", Some(eur(600)), 12 * HOUR, Some(8 * HOUR)).await;
    let today = e
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert_eq!(today.estimated, Some(eur(700)));
    // Closed: it burns nothing now, so the projection adds nothing.
    assert_eq!(today.burn_rate_hourly, Some(eur(0)));
    assert_eq!(today.projected, Some(eur(700)));
    let week = e
        .usage(&BudgetScope::Project, BudgetWindow::Week, now)
        .await
        .unwrap();
    assert_eq!(week.estimated, Some(eur(2400)));
    let hour = e
        .usage(&BudgetScope::Project, BudgetWindow::Hour, now)
        .await
        .unwrap();
    assert_eq!(hour.estimated, Some(eur(0)));
    // A deployment of another project is not in the project scope.
    let mut other = deployment(&h, "nemotron", Some(eur(100)), HOUR, None).await;
    other.project = ProjectId::new("another-project").unwrap();
    h.ports.catalog.update_deployment(&other).await.unwrap();
    let project = e
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert_eq!(project.estimated, Some(eur(700)));
    let account = e
        .usage(&BudgetScope::Account, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert_eq!(account.estimated, Some(eur(800)));
}

#[tokio::test]
async fn bud_suspended_time_is_not_counted_as_compute() {
    let h = Harness::new();
    let e = engine(&h);
    let now = h.clock.now();
    let d = deployment(&h, "svc-web-demo", Some(eur(100)), 4 * HOUR, None).await;
    let mut i = instance(&h, "web-demo", None, Some(&d)).await;
    // Ran one hour, was suspended for two, runs again since one hour.
    i.stop_compute(Timestamp(now.0 - 3 * HOUR));
    i.start_compute(Timestamp(now.0 - HOUR));
    save(&h, &i).await;

    let scope = BudgetScope::service("web-demo").unwrap();
    let u = e.usage(&scope, BudgetWindow::Day, now).await.unwrap();
    assert_eq!(
        u.estimated,
        Some(eur(200)),
        "two hours of compute, not four"
    );
    assert_eq!(u.burn_rate_hourly, Some(eur(100)));

    // Suspended now: the estimate stops growing and the burn rate is zero.
    i.stop_compute(now);
    i.state = ServiceState::Suspended;
    save(&h, &i).await;
    h.clock.advance(2 * HOUR);
    let later = h.clock.now();
    let u = e.usage(&scope, BudgetWindow::Day, later).await.unwrap();
    assert_eq!(u.estimated, Some(eur(200)));
    assert_eq!(u.burn_rate_hourly, Some(eur(0)));
    assert_eq!(u.projected, Some(eur(200)));
    // The same deployment without the instance record counts every hour.
    h.ports
        .catalog
        .delete_document("service.instance", &i.id.to_string())
        .await
        .unwrap();
    let u = e
        .usage(&BudgetScope::Project, BudgetWindow::Day, later)
        .await
        .unwrap();
    assert_eq!(u.estimated, Some(eur(600)));
}

#[tokio::test]
async fn inv_8_reported_comes_from_billing_only_for_project_or_account_and_month() {
    let h = Harness::new();
    let e = engine(&h);
    let now = h.clock.now();
    deployment(&h, "nemotron", Some(eur(100)), 2 * HOUR, None).await;
    let line = |m: Money, project: bool| ConsumptionLine {
        category: "Compute".into(),
        product: None,
        project: project.then(|| h.profile.project.as_str().to_owned()),
        money: m,
        quantity: None,
        unit: None,
    };
    h.cloud.set_billing(Ok(ConsumptionReport {
        period: "2026-12".into(),
        lines: vec![
            line(eur(1234), true),
            line(eur(100), true),
            line(eur(500), false),
            line(money(900, "USD"), true),
        ],
        updated_at: None,
    }));

    let project = e
        .usage(&BudgetScope::Project, BudgetWindow::Month, now)
        .await
        .unwrap();
    // Reported and estimated are separate figures, never added.
    assert_eq!(project.reported, Some(eur(1334)));
    assert_eq!(project.estimated, Some(eur(200)));
    // Currencies are never summed: the USD line is named, not converted.
    assert!(
        project.incomplete.iter().any(|n| n.contains("USD")),
        "{:?}",
        project.incomplete
    );
    assert!(
        project
            .incomplete
            .iter()
            .any(|n| n.contains("billing is delayed"))
    );
    // The account scope includes amounts not allocated to the project.
    let account = e
        .usage(&BudgetScope::Account, BudgetWindow::Month, now)
        .await
        .unwrap();
    assert_eq!(account.reported, Some(eur(1834)));

    // No reported figure for other windows or scopes.
    for (scope, window) in [
        (BudgetScope::Project, BudgetWindow::Day),
        (BudgetScope::Project, BudgetWindow::Week),
        (BudgetScope::agent("claude").unwrap(), BudgetWindow::Month),
        (
            BudgetScope::service("web-demo").unwrap(),
            BudgetWindow::Month,
        ),
    ] {
        let u = e.usage(&scope, window, now).await.unwrap();
        assert_eq!(u.reported, None, "{scope} {window}");
        assert!(
            u.incomplete
                .iter()
                .any(|n| n.contains("no provider-reported figure"))
        );
    }

    // A failed refresh keeps the last successful read and says so.
    h.clock.advance(2 * HOUR);
    h.cloud
        .set_billing(Err(BillingError::Failed("timeout".into())));
    let stale = e
        .usage(&BudgetScope::Project, BudgetWindow::Month, h.clock.now())
        .await
        .unwrap();
    assert_eq!(stale.reported, Some(eur(1334)));
    assert!(
        stale
            .incomplete
            .iter()
            .any(|n| n.contains("last successful read")),
        "{:?}",
        stale.incomplete
    );

    // The decision basis is the larger of the two, never their sum.
    let mut p = BudgetPolicy::new("month", BudgetScope::Project);
    p.limits
        .push(BudgetLimit::new(BudgetWindow::Month, eur(1500)));
    e.set(&p, "cli").await.unwrap();
    let status = e.status(h.clock.now()).await.unwrap();
    assert_eq!(status.policies[0].limits[0].basis, Some(eur(1334)));
    let err = e
        .authorize(&request(Some(200), 1), "cli")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
}

#[tokio::test]
async fn inv_8_without_billing_nothing_is_reported() {
    let h = Harness::new();
    let e = engine(&h);
    // The fake upstream has no billing tool by default.
    let u = e
        .usage(&BudgetScope::Project, BudgetWindow::Month, h.clock.now())
        .await
        .unwrap();
    assert_eq!(u.reported, None);
    assert!(
        u.incomplete
            .iter()
            .any(|n| n.contains("billing is unavailable")),
        "{:?}",
        u.incomplete
    );
    // Without a profile scope, billing is not read at all.
    let e = BudgetEngine::new(h.ports.clone(), BudgetSettings::default());
    let u = e
        .usage(&BudgetScope::Project, BudgetWindow::Month, h.clock.now())
        .await
        .unwrap();
    assert_eq!(u.reported, None);
    assert!(u.incomplete.iter().any(|n| n.contains("no profile scope")));
}

#[tokio::test]
async fn bud_storage_and_ip_are_estimated_only_with_a_configured_rate() {
    let h = Harness::new();
    let now = h.clock.now();
    let d = deployment(&h, "svc-web-demo", Some(eur(100)), 4 * HOUR, None).await;
    let mut i = instance(&h, "web-demo", None, Some(&d)).await;
    // Suspended after one hour: compute stops, the volume and the IP stay.
    i.stop_compute(Timestamp(now.0 - 3 * HOUR));
    i.state = ServiceState::Suspended;
    save(&h, &i).await;
    let attempt = AttemptRecord {
        id: AttemptId::generate(),
        deployment: d.id,
        seq: 1,
        commercial_type: CommercialType::new("L4-1-24G").unwrap(),
        state: DeploymentState::Ready,
        failure_class: None,
        failure_message: None,
        cleanup_status: CleanupStatus::NotRun,
        started_at: d.created_at,
        ended_at: None,
    };
    h.ports.catalog.insert_attempt(&attempt).await.unwrap();
    for (kind, id) in [
        (ResourceKind::Volume, "vol-1"),
        (ResourceKind::PublicIp, "ip-1"),
        (ResourceKind::Server, "srv-1"),
    ] {
        h.ports
            .catalog
            .upsert_resource(&ResourceRecord {
                attempt: attempt.id,
                resource: ResourceRef {
                    kind,
                    id: id.into(),
                },
                class: ResourceClass::parse("disposable").unwrap_or(ResourceClass::Retained),
                status: ResourceStatus::Present,
                updated_at: now,
            })
            .await
            .unwrap();
    }

    // No rate configured: compute only, flagged incomplete.
    let u = engine(&h)
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert_eq!(u.estimated, Some(eur(100)));
    assert!(
        u.incomplete
            .iter()
            .any(|n| n.contains("no rate is configured")),
        "{:?}",
        u.incomplete
    );

    // With rates: the volume and the IP bill for all four hours.
    let rated = BudgetEngine::new(
        h.ports.clone(),
        BudgetSettings {
            scope: Some(h.scope()),
            stale_after_secs: 3600,
            volume_hourly_rate: Some(eur(2)),
            ip_hourly_rate: Some(eur(1)),
            ..Default::default()
        },
    );
    let u = rated
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert_eq!(u.estimated, Some(eur(100 + 4 * 2 + 4)));
    assert!(
        !u.incomplete
            .iter()
            .any(|n| n.contains("no rate is configured"))
    );
    // Compute is stopped, but the residual still burns.
    assert_eq!(u.burn_rate_hourly, Some(eur(3)));
    // Egress is never estimated, and the figure says so.
    assert!(u.incomplete.iter().any(|n| n.contains("egress")));
}

#[tokio::test]
async fn bud_policies_are_stored_per_scope() {
    let h = Harness::new();
    let e = engine(&h);
    assert!(e.list().await.unwrap().is_empty());
    e.set(
        &day_policy("project-default", BudgetScope::Project, 500),
        "cli",
    )
    .await
    .unwrap();
    e.set(
        &day_policy("claude", BudgetScope::agent("claude").unwrap(), 200),
        "cli",
    )
    .await
    .unwrap();
    assert_eq!(e.list().await.unwrap().len(), 2);
    // Setting a scope again replaces its policy.
    e.set(
        &day_policy("project-default", BudgetScope::Project, 800),
        "claude",
    )
    .await
    .unwrap();
    assert_eq!(e.list().await.unwrap().len(), 2);
    let stored = e.get(&BudgetScope::Project).await.unwrap().unwrap();
    assert_eq!(stored.limits[0].money(), eur(800));
    // An invalid policy and a duplicate name are refused.
    let mut bad = day_policy("bad", BudgetScope::Account, 100);
    bad.thresholds.warn = Decimal::from(2);
    assert_eq!(e.set(&bad, "cli").await.unwrap_err().kind, ErrorKind::Usage);
    let dup = day_policy("claude", BudgetScope::Account, 100);
    assert!(
        e.set(&dup, "cli")
            .await
            .unwrap_err()
            .message
            .contains("already used")
    );

    assert!(
        e.remove(&BudgetScope::agent("claude").unwrap(), "cli")
            .await
            .unwrap()
    );
    assert!(
        !e.remove(&BudgetScope::agent("claude").unwrap(), "cli")
            .await
            .unwrap()
    );
    assert_eq!(e.list().await.unwrap().len(), 1);
    let audit = h
        .ports
        .catalog
        .list_audit(100, Some("budget."))
        .await
        .unwrap();
    let actions: Vec<&str> = audit.iter().rev().map(|a| a.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "budget.configure",
            "budget.configure",
            "budget.configure",
            "budget.remove"
        ]
    );
    assert_eq!(audit[1].actor, "claude");
}

#[tokio::test]
async fn bud_every_decision_is_audited_with_its_threshold() {
    let h = Harness::new();
    let e = engine(&h);
    let mut policy = day_policy("project-default", BudgetScope::Project, 1000);
    policy.actions.throttle = vec![BudgetAction::Notify, BudgetAction::CheaperHardware];
    e.set(&policy, "cli").await.unwrap();

    // No policy touches a request outside its scopes... but `project` is
    // touched by default: 1.00 of 10.00 is allowed.
    let d = e.authorize(&request(Some(100), 1), "claude").await.unwrap();
    assert_eq!(d, SpendDecision::Allowed);
    // 7.00 of 10.00 reaches the warn threshold.
    let d = e.authorize(&request(Some(100), 7), "claude").await.unwrap();
    assert!(
        matches!(&d, SpendDecision::Warned { messages } if messages[0].contains("70")),
        "{d:?}"
    );
    // 9.00 of 10.00 reaches the throttle threshold.
    let d = e.authorize(&request(Some(100), 9), "claude").await.unwrap();
    let SpendDecision::Throttled { actions, .. } = &d else {
        panic!("unexpected {d:?}")
    };
    assert_eq!(
        actions,
        &[BudgetAction::Notify, BudgetAction::CheaperHardware]
    );
    // 11.00 would exceed the limit: the existing policy-refused error.
    let err = e
        .authorize(&request(Some(100), 11), "codex")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert_eq!(err.kind.exit_code(), 6);
    assert!(
        err.message.contains("would exceed the day limit"),
        "{}",
        err.message
    );

    let audit = decisions(&h).await;
    assert_eq!(audit.len(), 4);
    let labels: Vec<&str> = audit.iter().rev().map(|a| a.decision.as_str()).collect();
    assert_eq!(labels, ["allowed", "warned", "throttled", "rejected"]);
    assert_eq!(audit[0].actor, "codex");
    assert_eq!(audit[0].subject, "service.deploy:web-demo");
    assert_eq!(audit[0].action, "budget.decision");
    let detail: serde_json::Value = serde_json::from_str(&audit[0].detail).unwrap();
    assert_eq!(detail["policies"], serde_json::json!(["project-default"]));
    assert_eq!(detail["decision"]["decision"], "rejected");
    assert_eq!(detail["hardware"], "L4-1-24G");
    assert_eq!(detail["scopes"], serde_json::json!(["account", "project"]));

    // With reject_new at throttle, the same 9.00 is refused.
    policy.actions.throttle.push(BudgetAction::RejectNew);
    e.set(&policy, "cli").await.unwrap();
    let err = e
        .authorize(&request(Some(100), 9), "claude")
        .await
        .unwrap_err();
    assert!(err.message.contains("rejects new spend"), "{}", err.message);
    assert_eq!(decisions(&h).await[0].decision, "rejected");
}

#[tokio::test]
async fn bud_without_a_policy_a_request_is_allowed_and_still_audited() {
    let h = Harness::new();
    let e = engine(&h);
    assert_eq!(
        e.authorize(&request(None, 1), "cli").await.unwrap(),
        SpendDecision::Allowed
    );
    let audit = decisions(&h).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].decision, "allowed");
    // A policy for another agent does not apply.
    e.set(
        &day_policy("codex", BudgetScope::agent("codex").unwrap(), 0),
        "cli",
    )
    .await
    .unwrap();
    assert_eq!(
        e.authorize(&request(None, 1), "cli").await.unwrap(),
        SpendDecision::Allowed
    );
    let mine = request(None, 1).with_scope(BudgetScope::agent("codex").unwrap());
    assert!(e.authorize(&mine, "codex").await.is_err());
}

#[tokio::test]
async fn bud_an_unknown_price_fails_closed_under_a_limit_or_a_ceiling() {
    let h = Harness::new();
    let e = engine(&h);
    e.set(
        &day_policy("project-default", BudgetScope::Project, 1000),
        "cli",
    )
    .await
    .unwrap();
    let err = e.authorize(&request(None, 1), "cli").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(
        err.message.contains("price of the request is unknown"),
        "{}",
        err.message
    );
    assert!(err.recovery.as_deref().unwrap().contains("budget status"));
    assert_eq!(decisions(&h).await[0].decision, "rejected");

    let mut ceiling = BudgetPolicy::new("ceiling", BudgetScope::Account);
    ceiling.max_hourly_price = Some(eur(150));
    e.remove(&BudgetScope::Project, "cli").await.unwrap();
    e.set(&ceiling, "cli").await.unwrap();
    let err = e.authorize(&request(None, 1), "cli").await.unwrap_err();
    assert!(
        err.message
            .contains("hourly price of the request is unknown"),
        "{}",
        err.message
    );
    let err = e
        .authorize(&request(Some(151), 1), "cli")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("exceeds max_hourly_price"),
        "{}",
        err.message
    );
    e.authorize(&request(Some(150), 1), "cli").await.unwrap();
}

#[tokio::test]
async fn bud_unknown_or_foreign_currency_spend_fails_closed() {
    let h = Harness::new();
    let e = engine(&h);
    let now = h.clock.now();
    e.set(
        &day_policy("project-default", BudgetScope::Project, 1000),
        "cli",
    )
    .await
    .unwrap();

    // A running deployment whose rate is unknown: the spend so far cannot
    // be counted, so the limit cannot be evaluated.
    let unknown = deployment(&h, "nemotron", None, HOUR, None).await;
    let u = e
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert!(
        u.blocking.iter().any(|n| n.contains("unknown hourly rate")),
        "{:?}",
        u.blocking
    );
    let err = e
        .authorize(&request(Some(100), 1), "cli")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(
        err.message.contains("unknown hourly rate"),
        "{}",
        err.message
    );
    let status = e.status(now).await.unwrap();
    assert!(status.policies[0].rejects_new);
    assert_eq!(status.policies[0].limits[0].basis, None);

    // Once it is closed, the gap is reported but no longer blocks.
    let mut closed = unknown.clone();
    closed.state = DeploymentState::Closed;
    closed.closed_at = Some(now);
    h.ports.catalog.update_deployment(&closed).await.unwrap();
    let u = e
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert!(u.blocking.is_empty());
    assert!(
        u.incomplete
            .iter()
            .any(|n| n.contains("unknown hourly rate"))
    );
    e.authorize(&request(Some(100), 1), "cli").await.unwrap();

    // A rate in another currency is never converted.
    deployment(&h, "nemotron", Some(money(100, "USD")), HOUR, None).await;
    let u = e
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert_eq!(u.estimated, Some(eur(0)));
    assert!(
        u.blocking.iter().any(|n| n.contains("USD")),
        "{:?}",
        u.blocking
    );
    let err = e
        .authorize(&request(Some(100), 1), "cli")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    // A request priced in another currency is refused too.
    let h2 = Harness::new();
    let e2 = engine(&h2);
    e2.set(
        &day_policy("project-default", BudgetScope::Project, 1000),
        "cli",
    )
    .await
    .unwrap();
    let mut usd = request(None, 1);
    usd.hourly_rate = Some(money(100, "USD"));
    let err = e2.authorize(&usd, "cli").await.unwrap_err();
    assert!(err.message.contains("never converted"), "{}", err.message);
}

#[tokio::test]
async fn bud_a_reservation_is_counted_and_expires() {
    let h = Harness::new();
    let e = engine(&h);
    let mut policy = day_policy("project-default", BudgetScope::Project, 1000);
    policy.reserve_hours = Some(Decimal::from(2));
    e.set(&policy, "cli").await.unwrap();

    let r = request(Some(100), 4);
    let decision = e.authorize(&r, "claude").await.unwrap();
    let id = e.reserve(&r, &decision, "claude").await.unwrap();
    let now = h.clock.now();
    let u = e
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert_eq!(u.reserved, Some(eur(400)));
    assert_eq!(u.estimated, Some(eur(0)));
    // The hour window holds at most one hour of it.
    let hour = e
        .usage(&BudgetScope::Project, BudgetWindow::Hour, now)
        .await
        .unwrap();
    assert_eq!(hour.reserved, Some(eur(100)));
    // Other scopes are not charged.
    let other = e
        .usage(
            &BudgetScope::agent("codex").unwrap(),
            BudgetWindow::Day,
            now,
        )
        .await
        .unwrap();
    assert_eq!(other.reserved, None);
    let open = e.reservations(now).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, id);
    assert_eq!(open[0].actor, "claude");
    assert_eq!(open[0].expires_at, now.plus_secs(4 * 3600));
    // The reservation counts against the limit: 4.00 + 7.00 > 10.00.
    assert!(e.authorize(&request(Some(100), 7), "codex").await.is_err());
    // It is one more instance for the concurrency limits.
    assert_eq!(
        e.status(now).await.unwrap().policies[0]
            .concurrency
            .instances,
        1
    );
    let audit = decisions(&h).await;
    let reserved: serde_json::Value = serde_json::from_str(&audit[1].detail).unwrap();
    assert_eq!(reserved["reservation"], id.to_string());

    // Just before 2 x reserve_hours it still holds; after, it is gone.
    h.clock.advance(4 * HOUR - 1);
    assert!(e.authorize(&request(Some(100), 7), "codex").await.is_err());
    h.clock.advance(1);
    let now = h.clock.now();
    let u = e
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert_eq!(u.reserved, Some(eur(0)));
    assert!(e.reservations(now).await.unwrap().is_empty());
    let r2 = request(Some(100), 7);
    let (_, id2) = e.authorize_and_reserve(&r2, "codex").await.unwrap();
    // Storing a reservation drops the expired ones.
    let docs = h
        .ports
        .catalog
        .list_documents(BUDGET_RESERVATION_KIND)
        .await
        .unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].0, id2.to_string());

    // Releasing frees the room at once.
    assert!(e.authorize(&request(Some(100), 4), "cli").await.is_err());
    assert!(e.release(&id2).await.unwrap());
    assert!(!e.release(&id2).await.unwrap());
    e.authorize(&request(Some(100), 4), "cli").await.unwrap();
    // A rejected decision cannot be turned into a reservation.
    let rejected = SpendDecision::Rejected {
        reason: "no".into(),
    };
    assert_eq!(
        e.reserve(&request(Some(100), 1), &rejected, "cli")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::PolicyRefused
    );
}

#[tokio::test]
async fn bud_max_instances_and_max_gpus_are_enforced() {
    let h = Harness::new();
    let e = engine(&h);
    let mut policy = BudgetPolicy::new("project-default", BudgetScope::Project);
    policy.max_instances = Some(2);
    policy.max_gpus = Some(2);
    e.set(&policy, "cli").await.unwrap();
    let mut agent = BudgetPolicy::new("claude", BudgetScope::agent("claude").unwrap());
    agent.max_instances = Some(1);
    e.set(&agent, "cli").await.unwrap();

    // One running instance with one GPU, owned by claude.
    let d = deployment(&h, "svc-web-demo", Some(eur(100)), HOUR, None).await;
    let mut running = instance(&h, "web-demo", Some("claude"), Some(&d)).await;
    running.gpu_count = 1;
    save(&h, &running).await;

    // The project has room for one more; claude does not.
    e.authorize(&request(Some(100), 1), "cli").await.unwrap();
    let as_claude = request(Some(100), 1).with_scope(BudgetScope::agent("claude").unwrap());
    let err = e.authorize(&as_claude, "claude").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(
        err.message
            .contains("budget claude (agent:claude): max_instances is 1"),
        "{}",
        err.message
    );

    // Two GPUs more would pass max_gpus.
    let mut two_gpus = request(Some(100), 1);
    two_gpus.gpu_count = 2;
    let err = e.authorize(&two_gpus, "cli").await.unwrap_err();
    assert!(err.message.contains("max_gpus is 2"), "{}", err.message);

    // A plain environment deployment is an instance too.
    deployment(&h, "nemotron", Some(eur(100)), HOUR, None).await;
    let err = e
        .authorize(&request(Some(100), 1), "cli")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("max_instances is 2"),
        "{}",
        err.message
    );

    // A suspended instance does not use compute: claude may deploy again.
    running.state = ServiceState::Suspended;
    save(&h, &running).await;
    let status = e.status(h.clock.now()).await.unwrap();
    let claude = status
        .policies
        .iter()
        .find(|p| p.policy.name == "claude")
        .unwrap();
    assert_eq!(
        claude.concurrency,
        ConcurrencyFigures {
            instances: 0,
            gpus: 0
        }
    );
    // The project still counts the plain deployment and the suspended
    // service's deployment is no longer an instance: room for one.
    e.authorize(&as_claude, "claude").await.unwrap();
    // An operation that starts no instance is never limited by them.
    running.state = ServiceState::Ready;
    save(&h, &running).await;
    let mut capture = SpendRequest::new("artifact.capture", "snap");
    capture.instances = 0;
    capture.one_off_cost = Some(eur(1));
    e.authorize(&capture, "cli").await.unwrap();
}

#[tokio::test]
async fn bud_the_strictest_of_several_policies_wins() {
    let h = Harness::new();
    let e = engine(&h);
    e.set(&day_policy("account", BudgetScope::Account, 100_000), "cli")
        .await
        .unwrap();
    e.set(
        &day_policy("project-default", BudgetScope::Project, 1000),
        "cli",
    )
    .await
    .unwrap();
    e.set(
        &day_policy("claude", BudgetScope::agent("claude").unwrap(), 200),
        "cli",
    )
    .await
    .unwrap();
    // 1.50: fine for the account and the project, 75 % of claude's budget.
    let r = request(Some(150), 1).with_scope(BudgetScope::agent("claude").unwrap());
    let d = e.authorize(&r, "claude").await.unwrap();
    let SpendDecision::Warned { messages } = &d else {
        panic!("unexpected {d:?}")
    };
    // One threshold message, from the only policy that is near its limit;
    // the rest says what the estimate leaves out.
    assert!(
        messages[0].contains("budget claude (agent:claude)"),
        "{messages:?}"
    );
    assert!(
        messages[1..]
            .iter()
            .all(|m| m.starts_with("estimate is incomplete")),
        "{messages:?}"
    );
    let detail: serde_json::Value = serde_json::from_str(&decisions(&h).await[0].detail).unwrap();
    assert_eq!(detail["policies"].as_array().unwrap().len(), 3);
    // 2.50 passes claude's limit although the others have room.
    let r = request(Some(250), 1).with_scope(BudgetScope::agent("claude").unwrap());
    let err = e.authorize(&r, "claude").await.unwrap_err();
    assert!(err.message.contains("budget claude"), "{}", err.message);
    assert!(!err.message.contains("project-default"), "{}", err.message);
    // Without the agent scope only the account and the project apply.
    assert_eq!(
        e.authorize(&request(Some(250), 1), "cli").await.unwrap(),
        SpendDecision::Allowed
    );
}

#[tokio::test]
async fn bud_two_concurrent_requests_cannot_both_take_the_last_room() {
    let h = Harness::new();
    let e = engine(&h);
    // 5.00 a day; each request needs 3.00. Only one fits.
    let mut policy = day_policy("project-default", BudgetScope::Project, 500);
    policy.thresholds = Thresholds {
        warn: Decimal::ONE,
        throttle: Decimal::ONE,
        hard_stop: Decimal::ONE,
    };
    e.set(&policy, "cli").await.unwrap();
    let r = request(Some(100), 3);

    // Atomic form: the decision and the reservation under one lease.
    let (a, b, c) = tokio::join!(
        e.authorize_and_reserve(&r, "claude"),
        e.authorize_and_reserve(&r, "codex"),
        e.authorize_and_reserve(&r, "opencode"),
    );
    let results = [a, b, c];
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    for failed in results.iter().filter_map(|r| r.as_ref().err()) {
        assert_eq!(failed.kind, ErrorKind::PolicyRefused, "{failed:?}");
    }
    let now = h.clock.now();
    assert_eq!(e.reservations(now).await.unwrap().len(), 1);
    let u = e
        .usage(&BudgetScope::Project, BudgetWindow::Day, now)
        .await
        .unwrap();
    assert_eq!(u.reserved, Some(eur(300)));
    let audit = decisions(&h).await;
    assert_eq!(audit.len(), 3);
    assert_eq!(audit.iter().filter(|a| a.decision == "rejected").count(), 2);

    // Two-step form: both are authorized while nothing is reserved, but
    // `reserve` decides again under the lease, so only one reservation is
    // handed out.
    let (won, _) = results.into_iter().flatten().next().unwrap();
    assert_eq!(won, SpendDecision::Allowed);
    let held = e.reservations(now).await.unwrap()[0].id;
    e.release(&held).await.unwrap();
    let (first, second) = tokio::join!(e.authorize(&r, "claude"), e.authorize(&r, "codex"));
    let (first, second) = (first.unwrap(), second.unwrap());
    let (x, y) = tokio::join!(
        e.reserve(&r, &first, "claude"),
        e.reserve(&r, &second, "codex")
    );
    assert_eq!(
        [x.is_ok(), y.is_ok()].iter().filter(|ok| **ok).count(),
        1,
        "{x:?} {y:?}"
    );
    assert_eq!(e.reservations(now).await.unwrap().len(), 1);
    // The lease is released: the gate still answers.
    assert!(e.authorize(&r, "cli").await.is_err());
    assert!(e.authorize(&request(Some(100), 2), "cli").await.is_ok());
}

#[tokio::test]
async fn bud_a_decision_that_cannot_be_audited_is_not_handed_out() {
    let h = Harness::new();
    let e = engine(&h);
    h.store.fail("append_audit", 1);
    let err = e
        .authorize(&request(Some(100), 1), "cli")
        .await
        .unwrap_err();
    assert_ne!(err.kind, ErrorKind::PolicyRefused);
    // The lease was released on the error path.
    assert_eq!(
        e.authorize(&request(Some(100), 1), "cli").await.unwrap(),
        SpendDecision::Allowed
    );
}

#[tokio::test]
async fn bud_status_shows_figures_thresholds_actions_and_caveats() {
    let h = Harness::new();
    let e = engine(&h);
    let policy: BudgetPolicy = serde_json::from_value(serde_json::json!({
        "name": "project-default",
        "scope": "project",
        "limits": [
            {"window": "day", "amount": "5.00", "currency": "EUR"},
            {"window": "month", "amount": "60.00", "currency": "EUR"}
        ],
        "max_instances": 2,
        "actions": {
            "throttle": ["notify", "reject_new", "suspend_idle"],
            "hard_stop": ["notify", "reject_new", "suspend_idle", "stop_running"]
        }
    }))
    .unwrap();
    e.set(&policy, "cli").await.unwrap();
    // 1.00 per hour since 4 h 36 min: 4.60 of 5.00 today, 92 %.
    deployment(&h, "nemotron", Some(eur(100)), 4 * HOUR + 36 * 60, None).await;
    e.notify(
        &BudgetScope::Project,
        Severity::Warning,
        "92% of the day limit",
        Some(BudgetAction::Notify),
    )
    .await
    .unwrap();
    e.notify(
        &BudgetScope::agent("claude").unwrap(),
        Severity::Info,
        "other scope",
        None,
    )
    .await
    .unwrap();

    let now = h.clock.now();
    let status = e.status(now).await.unwrap();
    assert_eq!(status.generated_at, now);
    assert_eq!(status.policies.len(), 1);
    let p = &status.policies[0];
    assert_eq!(p.level, ThresholdLevel::Throttle);
    assert_eq!(
        p.actions,
        [
            BudgetAction::Notify,
            BudgetAction::RejectNew,
            BudgetAction::SuspendIdle
        ]
    );
    assert!(p.rejects_new);
    assert_eq!(p.concurrency.instances, 1);
    let day = p
        .limits
        .iter()
        .find(|l| l.window == BudgetWindow::Day)
        .unwrap();
    assert_eq!(day.limit, eur(500));
    assert_eq!(day.usage.estimated, Some(eur(460)));
    assert_eq!(day.usage.reported, None);
    assert!(day.usage.projected.as_ref().unwrap().amount > Decimal::new(460, 2));
    assert_eq!(day.basis, Some(eur(460)));
    assert_eq!(day.ratio, Some(Decimal::new(92, 2)));
    assert_eq!(day.level, ThresholdLevel::Throttle);
    let month = p
        .limits
        .iter()
        .find(|l| l.window == BudgetWindow::Month)
        .unwrap();
    assert_eq!(month.level, ThresholdLevel::Ok);
    assert!(
        p.messages.iter().any(|m| m.contains("92")),
        "{:?}",
        p.messages
    );
    assert_eq!(p.recent_notifications.len(), 1);
    assert_eq!(p.recent_notifications[0].message, "92% of the day limit");
    // The limits of what can be promised.
    assert_eq!(status.caveats.len(), 4);
    for needle in ["delayed", "Storage", "supervisor", "not a guarantee"] {
        assert!(
            status.caveats.iter().any(|c| c.contains(needle)),
            "{needle}"
        );
    }
    // INV-8 in the serialized form: three separate keys.
    let json = serde_json::to_value(&status).unwrap();
    let usage = &json["policies"][0]["limits"][0]["usage"];
    assert!(usage["reported"].is_null());
    assert_eq!(usage["estimated"]["amount"], "4.60");
    assert_eq!(usage["estimated"]["currency"], "EUR");
    assert!(usage["projected"]["amount"].is_string());

    // The supervisor sees the same evaluation.
    let all = e.evaluate_all(now).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].0.name, "project-default");
    assert_eq!(all[0].1.assessment.level, ThresholdLevel::Throttle);
    assert_eq!(all[0].1.usage.len(), 2);
    assert_eq!(all[0].1.concurrency.instances, 1);

    // At the hard stop the hard-stop actions apply.
    h.clock.advance(24 * 60);
    let status = e.status(h.clock.now()).await.unwrap();
    assert_eq!(status.policies[0].level, ThresholdLevel::HardStop);
    assert!(
        status.policies[0]
            .actions
            .contains(&BudgetAction::StopRunning)
    );
}

#[tokio::test]
async fn bud_forecast_projects_each_calendar_window() {
    let h = Harness::new();
    let e = engine(&h);
    let now = h.clock.now();
    deployment(&h, "nemotron", Some(eur(100)), 2 * HOUR, None).await;
    let forecast = e.forecast(&BudgetScope::Project, now).await.unwrap();
    let windows: Vec<BudgetWindow> = forecast.iter().map(|f| f.window).collect();
    assert_eq!(windows, BudgetWindow::CALENDAR);
    for f in &forecast {
        let estimated = f.estimated.as_ref().unwrap().amount;
        let remaining = Decimal::from(f.window_end.unwrap().since(now)) / Decimal::from(3600);
        assert_eq!(
            f.projected.as_ref().unwrap().amount.round_dp(4),
            (estimated + remaining).round_dp(4),
            "{}",
            f.window
        );
        assert_eq!(f.burn_rate_hourly, Some(eur(100)));
    }
    // 50 minutes are left in the hour, 14 h 50 min in the day.
    assert_eq!(
        forecast[0].projected.as_ref().unwrap().amount.round_dp(2),
        Decimal::new(100, 2)
    );
    assert_eq!(
        forecast[1].projected.as_ref().unwrap().amount.round_dp(2),
        Decimal::new(1683, 2)
    );
    assert!(
        forecast[3].projected.as_ref().unwrap().amount
            > forecast[2].projected.as_ref().unwrap().amount
    );
    // Nothing runs for this agent: nothing to project.
    let none = e
        .forecast(&BudgetScope::agent("codex").unwrap(), now)
        .await
        .unwrap();
    assert!(
        none.iter()
            .all(|f| f.projected.is_none() && f.estimated.is_none())
    );
}

#[tokio::test]
async fn bud_notifications_are_stored_sanitized_and_listed_by_time() {
    let h = Harness::new();
    let e = engine(&h);
    let first = e
        .notify(
            &BudgetScope::Project,
            Severity::Warning,
            "70% of the day limit",
            Some(BudgetAction::Notify),
        )
        .await
        .unwrap();
    assert_eq!(first.at, h.clock.now());
    h.clock.advance(600);
    let cut = h.clock.now();
    e.notify(
        &BudgetScope::service("web-demo").unwrap(),
        Severity::Critical,
        "suspended web-demo; secret_key=SCW-SECRET-VALUE-12345678",
        Some(BudgetAction::SuspendIdle),
    )
    .await
    .unwrap();

    let all = e.notifications(None).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0], first);
    assert_eq!(all[1].severity, Severity::Critical);
    assert_eq!(all[1].action, Some(BudgetAction::SuspendIdle));
    // INV-5: a secret-looking value never reaches storage.
    assert!(
        !all[1].message.contains("SCW-SECRET-VALUE-12345678"),
        "{}",
        all[1].message
    );
    let raw = h
        .ports
        .catalog
        .list_documents(NOTIFICATION_KIND)
        .await
        .unwrap();
    assert!(
        raw.iter()
            .all(|(_, json)| !json.contains("SCW-SECRET-VALUE-12345678"))
    );
    assert!(raw[0].0 < raw[1].0, "keys sort by time");

    let recent = e.notifications(Some(cut)).await.unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].scope, BudgetScope::service("web-demo").unwrap());
    assert!(
        e.notifications(Some(Timestamp(cut.0 + 1)))
            .await
            .unwrap()
            .is_empty()
    );
}
