//! Lifecycle test matrix (spec 10.1, "Lifecycle" row). Every case runs
//! against the scriptable fake cloud and a real SQLite store. No live call.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use scwc_application::error::{AppError, ErrorKind};
use scwc_application::lifecycle::deploy::{DeployOptions, DeployOutcome, DeployResult};
use scwc_application::lifecycle::reconcile::ReconcileMode;
use scwc_application::ports::*;
use scwc_application::records::*;
use scwc_domain::*;
use scwc_test_support::*;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const L40S1: &str = "L40S-1-48G";
const L40S2: &str = "L40S-2-48G";
const H100: &str = "H100-1-80G";

fn opts() -> DeployOptions {
    DeployOptions {
        plan_only: false,
        purpose: DeploymentPurpose::Deploy,
    }
}

async fn deploy(h: &Harness, env: &EnvironmentRevision) -> Result<DeployResult, AppError> {
    match h
        .lifecycle
        .deploy(&h.profile, env, opts(), &CancellationToken::new())
        .await?
    {
        DeployOutcome::Ready { deployment } => Ok(*deployment),
        DeployOutcome::Plan { .. } => panic!("expected a deployment, got a plan"),
    }
}

/// Index of the first mutation matching `op` (and target, when given).
fn pos(h: &Harness, op: Op, target: Option<&str>) -> Option<usize> {
    h.cloud
        .mutations()
        .iter()
        .position(|(o, t)| *o == op && target.is_none_or(|x| x == t))
}

fn assert_snapshot_untouched(h: &Harness) {
    assert!(h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
    assert_eq!(h.cloud.count(Op::DeleteSnapshot), 0, "INV-3");
    assert_eq!(h.cloud.count(Op::CreateSnapshot), 0);
    assert_eq!(h.cloud.snapshot_ids(), vec![NEMOTRON_SNAPSHOT.to_owned()]);
}

async fn states(h: &Harness) -> Vec<DeploymentState> {
    let mut out = Vec::new();
    for d in h.ports.catalog.list_deployments().await.unwrap() {
        for a in h.ports.catalog.list_attempts(&d.id).await.unwrap() {
            out.push(a.state);
        }
    }
    out
}

// --- happy paths and ordered fallback (AC-2, LIFE-02, LIFE-03) -----------------

#[tokio::test]
async fn life_03_first_gpu_succeeds() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    let r = deploy(&h, &env).await.unwrap();
    assert_eq!(r.deployment.state, DeploymentState::Ready);
    assert_eq!(
        r.deployment.selected_hardware.as_ref().unwrap().as_str(),
        L40S1
    );
    assert!(!r.reused);
    assert_eq!(r.attempts.len(), 1);
    let ip = r.deployment.public_ipv4.clone().unwrap();
    assert_eq!(
        r.deployment.endpoint_base_url.as_deref(),
        Some(format!("http://{ip}:8330/v1").as_str())
    );
    assert!(r.health.as_ref().unwrap().is_healthy());

    // LIFE-03 order: create, start, allocate IP after startup, attach.
    let m: Vec<Op> = h.cloud.mutations().into_iter().map(|(o, _)| o).collect();
    assert_eq!(
        m,
        vec![
            Op::CreateServer,
            Op::LabelVolume,
            Op::StartServer,
            Op::AllocateIp
        ]
    );
    // Ownership marker and provenance are on the server.
    let server = h.cloud.server_ids().remove(0);
    let obs = h
        .ports
        .inventory
        .get_server(&h.scope(), &InstanceId::new(server).unwrap())
        .await
        .unwrap()
        .unwrap();
    let attempt = h
        .ports
        .catalog
        .list_attempts(&r.deployment.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        attempt.marker().evidence(Some(&obs.name), &obs.tags),
        MarkerEvidence::Match
    );
    // The inference token was passed by reference and reached the client.
    assert!(h.inference.tokens_seen.lock().unwrap().iter().all(|t| *t));
    assert_snapshot_untouched(&h);
}

#[tokio::test]
async fn cat_04_intent_is_journaled_before_each_mutation_and_ids_right_after() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    let r = deploy(&h, &env).await.unwrap();
    let attempt = h
        .ports
        .catalog
        .list_attempts(&r.deployment.id)
        .await
        .unwrap()
        .remove(0);
    let entries = h
        .ports
        .journal
        .entries_for_attempt(&attempt.id)
        .await
        .unwrap();
    let kinds: Vec<MutationKind> = entries.iter().map(|e| e.intent.kind).collect();
    assert_eq!(
        kinds,
        vec![
            MutationKind::CreateServer,
            MutationKind::LabelVolume,
            MutationKind::StartServer,
            MutationKind::AllocateIp
        ]
    );
    for e in &entries {
        assert_eq!(e.status, JournalStatus::Succeeded);
        assert!(e.resource.is_some(), "provider ID persisted");
        assert_eq!(e.intent.marker, attempt.marker().resource_name());
        assert!(e.intent.scope.contains("fr-par-2"));
    }
    // Store call order: the intent write precedes its outcome write.
    let calls = h.store.calls.lock().unwrap().clone();
    let first_intent = calls.iter().position(|c| *c == "record_intent").unwrap();
    let first_outcome = calls.iter().position(|c| *c == "record_outcome").unwrap();
    assert!(first_intent < first_outcome);
}

#[tokio::test]
async fn life_04_l40s1_out_of_stock_then_l40s2_succeeds() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.out_of_stock(L40S1);
    let r = deploy(&h, &env).await.unwrap();
    assert_eq!(
        r.deployment.selected_hardware.as_ref().unwrap().as_str(),
        L40S2
    );
    assert_eq!(r.attempts.len(), 2);
    assert_eq!(r.attempts[0].failure_class, Some(FailureClass::Capacity));
    assert!(r.attempts[0].cleanup.as_ref().unwrap().is_clean());
    // The plan says L40S-2 may cost more (LIFE-02).
    assert!(r.warnings.iter().any(|w| w.contains("may cost more")));
    assert_eq!(
        states(&h).await,
        vec![DeploymentState::Closed, DeploymentState::Ready]
    );
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_snapshot_untouched(&h);
}

#[tokio::test]
async fn life_04_both_l40s_fail_then_h100_succeeds() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.out_of_stock(L40S1);
    h.cloud.out_of_stock(L40S2);
    let r = deploy(&h, &env).await.unwrap();
    assert_eq!(
        r.deployment.selected_hardware.as_ref().unwrap().as_str(),
        H100
    );
    // Exact fallback order, one attempt per candidate (CFG-03).
    let creates: Vec<String> = h
        .cloud
        .calls()
        .into_iter()
        .filter(|(o, _)| *o == Op::CreateServer)
        .map(|(_, t)| t)
        .collect();
    assert_eq!(creates, vec![L40S1, L40S2, H100]);
    // H100 passed the guest inference check.
    assert!(
        r.health
            .unwrap()
            .checks
            .iter()
            .any(|c| c.name == "smoke_test" && c.ok)
    );
}

#[tokio::test]
async fn life_04_h100_incompatible_ends_cleanly() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.out_of_stock(L40S1);
    h.cloud.out_of_stock(L40S2);
    h.cloud.script(
        Op::CreateServer,
        Some(H100),
        Effect::Fail(FailureClass::Incompatible, "boot type not supported".into()),
        1,
    );
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::CapacityExhausted);
    assert_eq!(h.billable_left(), 0);
    assert!(
        states(&h)
            .await
            .iter()
            .all(|s| *s == DeploymentState::Closed)
    );
}

#[tokio::test]
async fn life_04_h100_failing_inference_check_is_compensated() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.out_of_stock(L40S1);
    h.cloud.out_of_stock(L40S2);
    h.inference.set_chats(vec![Err(inference_error(
        InferenceErrorKind::Server,
        "CUDA error",
    ))]);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.class, Some(FailureClass::Health));
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn life_04_all_candidates_out_of_stock() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    for t in [L40S1, L40S2, H100] {
        h.cloud.out_of_stock(t);
    }
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::CapacityExhausted);
    assert_eq!(err.kind.exit_code(), 5);
    assert_eq!(h.cloud.count(Op::CreateServer), 3);
    assert_eq!(h.billable_left(), 0);
    let d = h.ports.catalog.list_deployments().await.unwrap().remove(0);
    assert_eq!(d.state, DeploymentState::Closed);
    assert_snapshot_untouched(&h);
}

#[tokio::test]
async fn life_04_non_capacity_error_stops_without_trying_the_next_candidate() {
    for (class, kind) in [
        (FailureClass::Permission, ErrorKind::AuthPermission),
        (FailureClass::Authentication, ErrorKind::AuthPermission),
        (FailureClass::Configuration, ErrorKind::Usage),
        (FailureClass::Contract, ErrorKind::CapabilityUnsupported),
    ] {
        let h = Harness::new();
        let env = h.register_nemotron().await;
        h.cloud.fail(Op::CreateServer, class, "denied");
        let err = deploy(&h, &env).await.unwrap_err();
        assert_eq!(err.kind, kind, "{class}");
        assert_eq!(h.cloud.count(Op::CreateServer), 1, "{class}: no fallback");
        assert_eq!(h.billable_left(), 0);
    }
}

// --- failure boundaries -----------------------------------------------------------

#[tokio::test]
async fn life_05_partial_resources_after_failed_create_are_found_and_cleaned() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    // The server and its volume exist, yet the call reports out of stock.
    h.cloud.script(
        Op::CreateServer,
        Some(L40S1),
        Effect::HappensThenFails(FailureClass::Capacity, "out of stock".into()),
        1,
    );
    let r = deploy(&h, &env).await.unwrap();
    assert_eq!(
        r.deployment.selected_hardware.as_ref().unwrap().as_str(),
        L40S2
    );
    let cleanup = r.attempts[0].cleanup.as_ref().unwrap();
    assert!(cleanup.is_clean());
    assert!(
        cleanup
            .warnings
            .iter()
            .any(|w| w.contains("ownership marker"))
    );
    // Only the L40S-2 server and its volume and IP remain.
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(h.cloud.volume_ids().len(), 1);
    assert_eq!(h.cloud.ip_ids().len(), 1);
}

#[tokio::test]
async fn life_06_lost_create_response_is_reconciled_by_marker_then_stops() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud
        .script(Op::CreateServer, Some(L40S1), Effect::LostResponse, 1);
    let err = deploy(&h, &env).await.unwrap_err();
    // Ambiguous: reconcile, compensate, stop. No next candidate.
    assert_eq!(err.class, Some(FailureClass::Ambiguous));
    assert_eq!(err.kind, ErrorKind::AmbiguousOwnership);
    assert_eq!(h.cloud.count(Op::CreateServer), 1);
    assert_eq!(
        h.billable_left(),
        0,
        "the orphan was found by marker and removed"
    );
    // The journal shows the unknown outcome.
    let d = h.ports.catalog.list_deployments().await.unwrap().remove(0);
    let a = h
        .ports
        .catalog
        .list_attempts(&d.id)
        .await
        .unwrap()
        .remove(0);
    let entries = h.ports.journal.entries_for_attempt(&a.id).await.unwrap();
    assert_eq!(entries[0].status, JournalStatus::Unknown);
    assert_eq!(a.state, DeploymentState::Closed);
}

#[tokio::test]
async fn life_04_boot_failure_times_out_and_compensates() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.set_never_running(true);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.class, Some(FailureClass::Timeout));
    assert_eq!(
        h.cloud.count(Op::CreateServer),
        1,
        "timeout does not fall back"
    );
    assert_eq!(h.billable_left(), 0);
    // The startup deadline of 1200 s was honoured on the fake clock.
    assert!(h.clock.slept_secs.load(std::sync::atomic::Ordering::SeqCst) >= 1200);
}

#[tokio::test]
async fn life_04_start_failure_compensates() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud
        .fail(Op::StartServer, FailureClass::Network, "connection reset");
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.class, Some(FailureClass::Network));
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn life_04_ip_allocation_and_attach_failures_compensate() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud
        .fail(Op::AllocateIp, FailureClass::Permission, "quota");
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::AuthPermission);
    assert_eq!(h.billable_left(), 0);

    let h = Harness::new();
    let env = h.register_nemotron().await;
    // An upstream that cannot attach at allocation needs a separate step.
    h.cloud.set_attach_on_allocate(false);
    h.cloud.fail(Op::AttachIp, FailureClass::Network, "reset");
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.class, Some(FailureClass::Network));
    assert_eq!(
        h.cloud.count(Op::DeleteIp),
        1,
        "the allocated IP is released"
    );
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn life_06_lost_ip_allocation_response_is_found_by_tag() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud
        .script(Op::AllocateIp, None, Effect::LostResponse, 1);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.class, Some(FailureClass::Ambiguous));
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn life_06_lost_ip_allocation_without_tags_is_found_on_our_own_server() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.set_marker_support(MarkerSupport::default());
    // The IP was allocated and attached, and the response was lost.
    h.cloud
        .script(Op::AllocateIp, None, Effect::LostResponse, 1);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.class, Some(FailureClass::Ambiguous));
    // Derived ownership: journaled allocation, attached to our marked server.
    assert_eq!(h.billable_left(), 0);
    assert_eq!(states(&h).await, vec![DeploymentState::Closed]);
}

#[tokio::test]
async fn life_06_lost_ip_allocation_that_cannot_be_traced_is_flagged_not_guessed() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    // No tags, and no attach at allocation: the IP is untraceable.
    h.cloud.set_marker_support(MarkerSupport::default());
    h.cloud.set_attach_on_allocate(false);
    h.cloud
        .script(Op::AllocateIp, None, Effect::LostResponse, 1);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::AmbiguousOwnership);
    // The untagged IP is still there, and it was not deleted on a guess.
    assert_eq!(h.cloud.ip_ids().len(), 1);
    assert_eq!(h.cloud.count(Op::DeleteIp), 0);
    assert!(
        err.remaining
            .iter()
            .any(|r| r.kind == ResourceKind::PublicIp)
    );
    assert_eq!(states(&h).await, vec![DeploymentState::CleanupIncomplete]);
}

#[tokio::test]
async fn chat_02_health_failures_compensate_and_401_stops_at_once() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.inference.set_models(vec![Err(inference_error(
        InferenceErrorKind::Unauthorized,
        "401",
    ))]);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::AuthPermission);
    assert_eq!(
        h.inference
            .models_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "401 is never retried"
    );
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn chat_02_readiness_retries_503_then_requires_the_expected_model() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.inference.set_models(vec![
        Err(inference_error(InferenceErrorKind::NotReady, "503")),
        Err(inference_error(
            InferenceErrorKind::NotReady,
            "connection refused",
        )),
        Ok(vec!["some-other-model".to_owned()]),
        Ok(vec![NEMOTRON_MODEL.to_owned()]),
    ]);
    let r = deploy(&h, &env).await.unwrap();
    assert_eq!(r.deployment.state, DeploymentState::Ready);
    assert_eq!(
        h.inference
            .models_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        4
    );
}

#[tokio::test]
async fn life_07_cancellation_before_ready_compensates() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.set_never_running(true);
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let cloud = h.cloud.clone();
    let watcher = tokio::spawn(async move {
        // SIGINT arrives while the server is booting.
        while cloud.count(Op::StartServer) == 0 {
            tokio::task::yield_now().await;
        }
        trigger.cancel();
    });
    let err = h
        .lifecycle
        .deploy(&h.profile, &env, opts(), &cancel)
        .await
        .unwrap_err();
    watcher.await.unwrap();
    assert_eq!(err.kind, ErrorKind::Interrupted);
    assert_eq!(err.kind.exit_code(), 130);
    assert_eq!(h.billable_left(), 0, "bounded cleanup ran after the signal");
    assert_eq!(states(&h).await, vec![DeploymentState::Closed]);
}

#[tokio::test]
async fn life_07_state_write_failure_after_remote_success_still_compensates() {
    // The resource record cannot be written right after creation.
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.store.fail("upsert_resource", 1);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.class, Some(FailureClass::StateWrite));
    assert_eq!(h.cloud.count(Op::CreateServer), 1);
    assert_eq!(h.billable_left(), 0, "compensated from in-memory IDs");

    // The journal outcome cannot be written right after creation.
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.store.fail("record_outcome", 1);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.class, Some(FailureClass::StateWrite));
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn life_07_total_state_outage_after_create_still_cleans_the_cloud() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    // Let the deployment, the attempt and the create intent be written,
    // then lose the store entirely.
    let cloud = h.cloud.clone();
    let store = h.store.clone();
    let watcher = tokio::spawn(async move {
        while cloud.count(Op::CreateServer) == 0 {
            tokio::task::yield_now().await;
        }
        for m in [
            "record_outcome",
            "record_intent",
            "upsert_resource",
            "update_attempt",
            "update_deployment",
            "list_resources",
            "entries_for_attempt",
            "get_artifact",
        ] {
            store.fail(m, u32::MAX);
        }
    });
    // Make the create call yield so the watcher can run right after it.
    h.cloud.set_never_running(true);
    let err = deploy(&h, &env).await.unwrap_err();
    watcher.await.unwrap();
    // Whatever class surfaced, the cloud must be clean: compensation used
    // the in-memory IDs although nothing could be read or written locally.
    assert!(h.cloud.server_ids().is_empty());
    assert_eq!(h.billable_left(), 0, "{err:?}");
    assert_snapshot_untouched(&h);
    h.store.heal();
    let report = h
        .lifecycle
        .reconcile(&h.scope(), ReconcileMode::Repair)
        .await
        .unwrap();
    assert!(report.unresolved.is_empty(), "{report:?}");
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn life_05_partial_cleanup_failure_keeps_ids_and_blocks_new_work() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud
        .fail(Op::AllocateIp, FailureClass::Capacity, "no ip");
    h.cloud.script(
        Op::DeleteVolume,
        None,
        Effect::Fail(FailureClass::Network, "reset".into()),
        u32::MAX,
    );
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::CleanupIncomplete);
    assert_eq!(err.kind.exit_code(), 7);
    // Independent safe steps continued: the server is gone.
    assert!(h.cloud.server_ids().is_empty());
    assert_eq!(h.cloud.volume_ids().len(), 1);
    assert_eq!(err.remaining.len(), 1);
    assert_eq!(err.remaining[0].kind, ResourceKind::Volume);
    assert!(err.cost_exposure.is_some());
    assert!(
        err.recovery
            .as_deref()
            .unwrap()
            .contains("scaleway-client cleanup")
    );
    // Capacity would allow a fallback, but not before verified cleanup.
    assert_eq!(h.cloud.count(Op::CreateServer), 1, "INV-2");
    assert_eq!(states(&h).await, vec![DeploymentState::CleanupIncomplete]);

    // A new deployment is refused while cleanup is unresolved (INV-2).
    let again = deploy(&h, &env).await.unwrap_err();
    assert_eq!(again.kind, ErrorKind::CleanupIncomplete);
    assert_eq!(h.cloud.count(Op::CreateServer), 1);

    // Later reconciliation verifies absence and closes the attempt.
    h.cloud.clear_scripts();
    let report = h
        .lifecycle
        .reconcile(&h.scope(), ReconcileMode::Repair)
        .await
        .unwrap();
    assert_eq!(report.cleaned.len(), 1);
    assert_eq!(states(&h).await, vec![DeploymentState::Closed]);
    assert_eq!(h.billable_left(), 0);
    // And now provisioning works again.
    assert!(deploy(&h, &env).await.is_ok());
}

#[tokio::test]
async fn life_05_delete_accepted_but_resource_stays_is_never_marked_clean() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.fail(Op::AllocateIp, FailureClass::Network, "reset");
    // Upstream answers "ok" to the delete, and the server remains.
    h.cloud
        .script(Op::DeleteServer, None, Effect::Ignored, u32::MAX);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::CleanupIncomplete);
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert!(err.remaining.iter().any(|r| r.kind == ResourceKind::Server));
    // The cleanup deadline of 600 s bounded the polling.
    assert!(h.clock.slept_secs.load(std::sync::atomic::Ordering::SeqCst) >= 600);
}

#[tokio::test]
async fn life_05_already_absent_resources_count_as_success() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    let r = deploy(&h, &env).await.unwrap();
    // Someone removed everything by hand.
    for id in h.cloud.server_ids() {
        h.cloud.remove_server(&id);
    }
    let scope = h.scope();
    for id in h.cloud.volume_ids() {
        h.ports
            .provisioner
            .delete_volume(&scope, &VolumeId::new(id).unwrap())
            .await
            .unwrap();
    }
    for id in h.cloud.ip_ids() {
        h.ports
            .provisioner
            .delete_ip(&scope, &PublicIpId::new(id).unwrap())
            .await
            .unwrap();
    }
    h.cloud.clear_calls();
    let report = h
        .lifecycle
        .destroy(&h.profile, &r.deployment.id)
        .await
        .unwrap();
    assert!(report.is_clean());
    assert_eq!(report.verified_absent.len(), 3);
    assert!(h.cloud.mutations().is_empty(), "nothing left to delete");
}

#[tokio::test]
async fn inv_3_retained_volume_and_protected_snapshot_are_untouched() {
    let h = Harness::new();
    h.cloud.add_volume("vol-retained", "customer-data");
    let mut env = nemotron();
    env.retained_volumes = vec![VolumeId::new("vol-retained").unwrap()];
    h.ports.catalog.put_environment(&env).await.unwrap();

    // Failure after the retained volume was attached.
    h.cloud.fail(Op::AllocateIp, FailureClass::Network, "reset");
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.class, Some(FailureClass::Network));
    assert_eq!(h.cloud.volume_ids(), vec!["vol-retained".to_owned()]);
    assert_eq!(h.cloud.volume_attached_to("vol-retained"), None, "detached");
    assert!(
        !h.cloud
            .mutations()
            .iter()
            .any(|(o, t)| *o == Op::DeleteVolume && t == "vol-retained")
    );
    assert_eq!(h.cloud.count(Op::DetachVolume), 1);
    assert_snapshot_untouched(&h);

    // Success, then destroy: same guarantees.
    let r = deploy(&h, &env).await.unwrap();
    assert_eq!(
        h.cloud.volume_attached_to("vol-retained"),
        Some(h.cloud.server_ids().remove(0))
    );
    let report = h
        .lifecycle
        .destroy(&h.profile, &r.deployment.id)
        .await
        .unwrap();
    assert!(report.is_clean());
    assert_eq!(report.retained.len(), 1);
    assert_eq!(report.protected_artifacts_verified, Some(true));
    assert_eq!(h.cloud.volume_ids(), vec!["vol-retained".to_owned()]);
    assert_snapshot_untouched(&h);
}

#[tokio::test]
async fn art_02_retained_volume_attachment_must_be_exclusive() {
    let h = Harness::new();
    h.cloud.add_volume("vol-retained", "customer-data");
    h.cloud.add_foreign_server("srv-other", "web-1", &[], true);
    let scope = h.scope();
    h.ports
        .provisioner
        .attach_volume(
            &scope,
            &InstanceId::new("srv-other").unwrap(),
            &VolumeId::new("vol-retained").unwrap(),
        )
        .await
        .unwrap();
    h.cloud.clear_calls();
    let mut env = nemotron();
    env.retained_volumes = vec![VolumeId::new("vol-retained").unwrap()];
    h.ports.catalog.put_environment(&env).await.unwrap();
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Usage);
    assert!(h.cloud.mutations().is_empty(), "refused in preflight");
}

#[tokio::test]
async fn cat_05_ambiguous_ownership_is_never_deleted() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    let r = deploy(&h, &env).await.unwrap();
    let server = h.cloud.server_ids().remove(0);
    // The server now carries another deployment's marker.
    let other = OwnershipMarker::new(DeploymentId::generate(), AttemptId::generate());
    let tags = other.tags();
    let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
    h.cloud
        .rename_server(&server, &other.resource_name(), &tag_refs);
    h.cloud.clear_calls();
    let report = h
        .lifecycle
        .destroy(&h.profile, &r.deployment.id)
        .await
        .unwrap();
    assert!(!report.is_clean());
    assert!(report.ambiguous_ownership);
    assert_eq!(report.final_state, DeploymentState::CleanupIncomplete);
    assert_eq!(h.cloud.count(Op::DeleteServer), 0);
    assert_eq!(h.cloud.count(Op::StopServer), 0);
    assert_eq!(h.cloud.server_ids().len(), 1);
    // Its volume is attached to a server we do not own: untouched too.
    assert_eq!(h.cloud.count(Op::DeleteVolume), 0);
}

#[tokio::test]
async fn cat_05_a_matching_name_without_a_journal_record_is_not_deleted() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    // A marked server exists, but this state database never created it.
    let ghost = OwnershipMarker::new(DeploymentId::generate(), AttemptId::generate());
    h.cloud
        .add_foreign_server("srv-ghost", &ghost.resource_name(), &[], true);
    let err = deploy(&h, &env).await.unwrap_err();
    // LIFE-06: missing local state means reconcile, never adopt; blocks.
    assert_eq!(err.kind, ErrorKind::AmbiguousOwnership);
    assert_eq!(err.kind.exit_code(), 8);
    assert!(h.cloud.mutations().is_empty());
    assert_eq!(h.cloud.server_ids(), vec!["srv-ghost".to_owned()]);
}

#[tokio::test]
async fn inv_3_foreign_resources_are_ignored_and_untouched() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud
        .add_foreign_server("srv-web", "web-1", &["prod"], true);
    h.cloud.add_ip("ip-web", &["prod"]);
    h.cloud.add_volume("vol-web", "web-data");
    h.cloud.out_of_stock(L40S1);
    let r = deploy(&h, &env).await.unwrap();
    h.lifecycle
        .destroy(&h.profile, &r.deployment.id)
        .await
        .unwrap();
    assert_eq!(h.cloud.server_ids(), vec!["srv-web".to_owned()]);
    assert_eq!(h.cloud.ip_ids(), vec!["ip-web".to_owned()]);
    assert_eq!(h.cloud.volume_ids(), vec!["vol-web".to_owned()]);
    for (op, target) in h.cloud.mutations() {
        assert!(
            !["srv-web", "ip-web", "vol-web"].contains(&target.as_str()),
            "{op:?} touched a foreign resource"
        );
    }
}

// --- concurrency, restart, ordering ---------------------------------------------------

#[tokio::test]
async fn conc_01_concurrent_processes_cannot_deploy_the_same_environment() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    // Another process holds the lease.
    let other = h.store.inner.with_holder("otherhost:4242:deadbeef");
    let key = LeaseKey {
        profile: h.profile.name.clone(),
        project: h.profile.project.clone(),
        environment: env.id.clone(),
    };
    let lease = other.acquire(&key, 3600).await.unwrap();
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Busy);
    assert!(h.cloud.mutations().is_empty());

    // After release, the deployment proceeds.
    lease.release().await.unwrap();
    assert!(deploy(&h, &env).await.is_ok());
}

/// One more environment like the reference one, under another name.
async fn register_copy(h: &Harness, name: &str) -> EnvironmentRevision {
    let mut env = scwc_test_support::nemotron();
    env.id = EnvironmentId::new(name.to_owned()).unwrap();
    h.ports.catalog.put_environment(&env).await.unwrap();
    env
}

/// The same durable state and the same cloud, seen by another process.
fn other_process(h: &Harness, holder: &str) -> scwc_application::lifecycle::Lifecycle {
    let mut ports = h.ports.clone();
    ports.locks = Arc::new(h.store.inner.with_holder(holder));
    scwc_application::lifecycle::Lifecycle::new(ports, Timeouts::spec_defaults(), 3600)
}

#[tokio::test]
async fn conc_02_unfinished_work_of_another_live_process_is_left_alone() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    // Environment `nemotron` is mid-provisioning: a server exists and its
    // attempt never reached Ready. (Built like the restart test: the
    // attempt is left unfinished with its server.)
    h.cloud.set_never_running(true);
    let cloud = h.cloud.clone();
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let watcher = tokio::spawn(async move {
        while cloud.count(Op::StartServer) == 0 {
            tokio::task::yield_now().await;
        }
        trigger.cancel();
    });
    for op in [
        Op::StopServer,
        Op::DeleteServer,
        Op::DeleteVolume,
        Op::DeleteIp,
    ] {
        h.cloud.script(
            op,
            None,
            Effect::Fail(FailureClass::Network, "not yet".into()),
            u32::MAX,
        );
    }
    let _ = h.lifecycle.deploy(&h.profile, &env, opts(), &cancel).await;
    watcher.await.unwrap();
    h.cloud.clear_scripts();
    h.cloud.set_never_running(false);
    let in_progress = h.cloud.server_ids();
    assert_eq!(in_progress.len(), 1);

    // Another live process holds the lease of that environment: it is the
    // one working on it.
    let other = h.store.inner.with_holder("otherhost:4242:deadbeef");
    let key = LeaseKey {
        profile: h.profile.name.clone(),
        project: h.profile.project.clone(),
        environment: env.id.clone(),
    };
    let working = other.acquire(&key, 3600).await.unwrap();

    // This process deploys a different environment. It must neither delete
    // the other process's server nor refuse to provision because of it.
    let second = register_copy(&h, "second").await;
    h.cloud.clear_calls();
    let ready = deploy(&h, &second).await.unwrap();
    assert_eq!(ready.deployment.state, DeploymentState::Ready);
    assert_eq!(h.cloud.count(Op::DeleteServer), 0);
    assert_eq!(h.cloud.count(Op::StopServer), 0);
    assert!(h.cloud.server_ids().contains(&in_progress[0]));
    assert_eq!(h.cloud.server_ids().len(), 2);
    // The explicit cleanup command leaves it alone too, and says why.
    let report = h
        .lifecycle
        .reconcile(&h.scope(), ReconcileMode::Repair)
        .await
        .unwrap();
    assert!(!report.blocks_provisioning(), "{report:?}");
    assert!(report.cleaned.is_empty());
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("in progress in another process")),
        "{:?}",
        report.notes
    );
    assert_eq!(h.cloud.server_ids().len(), 2);

    // Once nobody holds the lease, the same unfinished attempt is what it
    // looks like, a leftover, and it is cleaned.
    working.release().await.unwrap();
    let report = h
        .lifecycle
        .reconcile(&h.scope(), ReconcileMode::Repair)
        .await
        .unwrap();
    assert_eq!(report.cleaned.len(), 1, "{report:?}");
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert!(!h.cloud.server_ids().contains(&in_progress[0]));
    // The lease borrowed for the repair was given back.
    assert!(deploy(&h, &env).await.is_ok());
}

#[tokio::test]
async fn conc_02_several_processes_provision_different_environments_at_the_same_time() {
    let h = Harness::new();
    let mut runs = Vec::new();
    for i in 0..6 {
        let env = register_copy(&h, &format!("parallel-{i}")).await;
        let lifecycle = other_process(&h, &format!("host-{i}:{}:cafe", 1000 + i));
        let profile = h.profile.clone();
        runs.push(tokio::spawn(async move {
            lifecycle
                .deploy(&profile, &env, opts(), &CancellationToken::new())
                .await
        }));
    }
    let mut ready = 0;
    for run in runs {
        match run.await.unwrap() {
            Ok(DeployOutcome::Ready { deployment }) => {
                assert_eq!(deployment.deployment.state, DeploymentState::Ready);
                ready += 1;
            }
            Ok(DeployOutcome::Plan { .. }) => panic!("plan"),
            Err(e) => panic!("a parallel deployment failed: {e:?}"),
        }
    }
    assert_eq!(ready, 6);
    // Six servers, none deleted by a neighbour, nothing left unfinished.
    assert_eq!(h.cloud.server_ids().len(), 6);
    assert_eq!(h.cloud.count(Op::DeleteServer), 0);
    let s = states(&h).await;
    assert_eq!(s.len(), 6);
    assert!(
        s.iter().all(|state| *state == DeploymentState::Ready),
        "{s:?}"
    );
    let report = h
        .lifecycle
        .reconcile(&h.scope(), ReconcileMode::Repair)
        .await
        .unwrap();
    assert!(!report.blocks_provisioning(), "{report:?}");
    assert_eq!(report.ready.len(), 6);
}

#[tokio::test]
async fn conc_01_expired_lease_is_recovered_only_with_reconciliation() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    let other = h.store.inner.with_holder("otherhost:4242:deadbeef");
    let key = LeaseKey {
        profile: h.profile.name.clone(),
        project: h.profile.project.clone(),
        environment: env.id.clone(),
    };
    let _stale = other.acquire(&key, 60).await.unwrap();
    assert_eq!(deploy(&h, &env).await.unwrap_err().kind, ErrorKind::Busy);
    h.clock.advance(120);
    // The lease expired. The new holder reconciles before creating anything.
    h.cloud.clear_calls();
    assert!(deploy(&h, &env).await.is_ok());
    let calls = h.cloud.calls();
    let first_create = calls
        .iter()
        .position(|(o, _)| *o == Op::CreateServer)
        .unwrap();
    let reconcile_scan = calls
        .iter()
        .position(|(o, _)| *o == Op::ListServers)
        .unwrap();
    assert!(reconcile_scan < first_create);
    assert!(h.progress.text().contains("lease expired"));
}

#[tokio::test]
async fn life_06_restart_resumes_cleanup_of_an_attempt_that_never_reached_ready() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    // Simulate a crash mid-attempt: resources exist, attempt is "booting",
    // and nothing cleaned up (the store dies right when cleanup starts).
    h.cloud.set_never_running(true);
    let cloud = h.cloud.clone();
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let watcher = tokio::spawn(async move {
        while cloud.count(Op::StartServer) == 0 {
            tokio::task::yield_now().await;
        }
        trigger.cancel();
    });
    // Cleanup cannot delete anything: the process "dies" here.
    for op in [
        Op::StopServer,
        Op::DeleteServer,
        Op::DeleteVolume,
        Op::DeleteIp,
    ] {
        h.cloud.script(
            op,
            None,
            Effect::Fail(FailureClass::Network, "process killed".into()),
            u32::MAX,
        );
    }
    let _ = h.lifecycle.deploy(&h.profile, &env, opts(), &cancel).await;
    watcher.await.unwrap();
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(states(&h).await, vec![DeploymentState::CleanupIncomplete]);

    // "Next run": a fresh lifecycle over the same durable state.
    h.cloud.clear_scripts();
    h.cloud.set_never_running(false);
    let restarted = scwc_application::lifecycle::Lifecycle::new(
        h.ports.clone(),
        Timeouts::spec_defaults(),
        3600,
    );
    let r = match restarted
        .deploy(&h.profile, &env, opts(), &CancellationToken::new())
        .await
        .unwrap()
    {
        DeployOutcome::Ready { deployment } => *deployment,
        DeployOutcome::Plan { .. } => panic!("plan"),
    };
    assert_eq!(r.deployment.state, DeploymentState::Ready);
    // The leftover was cleaned before the new server was created.
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(h.cloud.volume_ids().len(), 1);
    let s = states(&h).await;
    assert!(s.contains(&DeploymentState::Closed) && s.contains(&DeploymentState::Ready));
}

#[tokio::test]
async fn life_06_crash_between_intent_and_response_is_detected_by_marker_on_restart() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    // The create happened, the response was lost, and the process could not
    // even list servers before dying.
    h.cloud
        .script(Op::CreateServer, Some(L40S1), Effect::LostResponse, 1);
    h.cloud.script(
        Op::ListServers,
        None,
        Effect::Fail(FailureClass::Network, "down".into()),
        // Reconcile scan (1 call), then the three tries of the cleanup scan.
        4,
    );
    // First call is the pre-deploy reconcile scan; let that one pass.
    h.cloud.clear_scripts();
    h.cloud
        .script(Op::CreateServer, Some(L40S1), Effect::LostResponse, 1);
    let cloud = h.cloud.clone();
    let watcher = tokio::spawn(async move {
        while cloud.count(Op::CreateServer) == 0 {
            tokio::task::yield_now().await;
        }
        cloud.script(
            Op::ListServers,
            None,
            Effect::Fail(FailureClass::Network, "down".into()),
            u32::MAX,
        );
    });
    h.cloud.set_never_running(true);
    let err = deploy(&h, &env).await.unwrap_err();
    watcher.abort();
    let _ = watcher.await;
    if h.cloud.server_ids().is_empty() {
        // The scan ran before the fault was injected; nothing to restart.
        assert_eq!(err.class, Some(FailureClass::Ambiguous));
        return;
    }
    assert_eq!(err.kind, ErrorKind::CleanupIncomplete);
    assert_eq!(
        h.cloud.server_ids().len(),
        1,
        "orphan exists, ID unknown locally"
    );

    // Restart: the journal has an intent without an outcome.
    h.cloud.clear_scripts();
    let report = h
        .lifecycle
        .reconcile(&h.scope(), ReconcileMode::Repair)
        .await
        .unwrap();
    assert_eq!(report.cleaned.len(), 1);
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn inv_2_no_next_candidate_before_verified_cleanup() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    // L40S-1 leaves a server behind and reports out of stock.
    h.cloud.script(
        Op::CreateServer,
        Some(L40S1),
        Effect::HappensThenFails(FailureClass::Capacity, "out of stock".into()),
        1,
    );
    deploy(&h, &env).await.unwrap();
    let calls = h.cloud.calls();
    let second_create = calls
        .iter()
        .position(|(o, t)| *o == Op::CreateServer && t == L40S2)
        .unwrap();
    let delete = calls
        .iter()
        .position(|(o, _)| *o == Op::DeleteServer)
        .unwrap();
    // After the delete, absence was read back before the next create.
    let verified = calls[delete..second_create]
        .iter()
        .any(|(o, _)| *o == Op::GetServer);
    assert!(delete < second_create);
    assert!(
        verified,
        "absence must be verified before the next candidate"
    );
    assert!(
        pos(&h, Op::DeleteVolume, None).unwrap() < pos(&h, Op::CreateServer, Some(L40S2)).unwrap()
    );
}

#[tokio::test]
async fn inv_7_fixed_snapshot_and_zone_never_change_during_fallback() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.out_of_stock(L40S1);
    h.cloud.out_of_stock(L40S2);
    let r = deploy(&h, &env).await.unwrap();
    assert_eq!(r.deployment.zone.as_str(), "fr-par-2");
    // The surviving boot volume descends from the one fixed snapshot.
    let scope = h.scope();
    let vols = h.ports.inventory.list_volumes(&scope).await.unwrap();
    assert_eq!(vols.len(), 1);
    assert_eq!(
        vols[0].parent_snapshot.as_ref().unwrap().as_str(),
        NEMOTRON_SNAPSHOT
    );
    assert_snapshot_untouched(&h);
}

// --- reuse, stopped runtimes, plan mode, preflight ----------------------------------------

#[tokio::test]
async fn life_06_owned_healthy_ready_deployment_is_reused() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    let first = deploy(&h, &env).await.unwrap();
    h.cloud.clear_calls();
    let second = deploy(&h, &env).await.unwrap();
    assert!(second.reused);
    assert_eq!(second.deployment.id, first.deployment.id);
    assert!(h.cloud.mutations().is_empty(), "no duplicate provisioning");
}

#[tokio::test]
async fn od_6_formerly_ready_runtime_found_stopped_is_reported_never_deleted() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    let first = deploy(&h, &env).await.unwrap();
    let server = h.cloud.server_ids().remove(0);
    h.cloud.set_server_state(&server, ServerState::Stopped);
    h.cloud.clear_calls();
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(err.message.contains("stopped"));
    assert!(err.message.contains("bill"), "cost exposure is reported");
    assert!(
        err.recovery
            .unwrap()
            .contains(&first.deployment.id.to_string())
    );
    assert!(h.cloud.mutations().is_empty());
    assert_eq!(h.cloud.server_ids().len(), 1);
    assert_eq!(states(&h).await, vec![DeploymentState::Ready]);
}

#[tokio::test]
async fn life_01_plan_mode_makes_no_mutation_and_reports_unknowns() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.set_product(
        L40S1,
        Some(ProductInfo {
            availability: Availability::OutOfStock,
            hourly_rate: None,
            architecture: Some("x86_64".into()),
            gpu_count: Some(1),
        }),
    );
    h.cloud.set_product(H100, None);
    let outcome = h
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
    let DeployOutcome::Plan { plan } = outcome else {
        panic!("expected a plan");
    };
    assert!(h.cloud.mutations().is_empty());
    assert!(h.ports.catalog.list_deployments().await.unwrap().is_empty());
    assert_eq!(plan.candidates.len(), 3);
    // "Offered" is distinct from "capacity now"; unknown is not "proven".
    assert_eq!(plan.candidates[0].availability, Availability::OutOfStock);
    assert_eq!(plan.candidates[1].availability, Availability::Available);
    assert_eq!(plan.candidates[2].availability, Availability::NotOffered);
    assert!(
        plan.candidates
            .iter()
            .all(|c| c.compatibility == Compatibility::Unknown)
    );
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.contains("unknown, not proven"))
    );
    assert!(
        plan.candidates[1]
            .note
            .as_deref()
            .unwrap()
            .contains("may cost more")
    );
}

#[tokio::test]
async fn disc_05_missing_capability_fails_preflight_before_any_mutation() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.set_missing_ops(&[LogicalOp::IpAllocate]);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::CapabilityUnsupported);
    assert_eq!(err.kind.exit_code(), 3);
    assert!(err.message.contains("ip_allocate"));
    assert!(h.cloud.mutations().is_empty());
    assert!(h.ports.catalog.list_deployments().await.unwrap().is_empty());
}

#[tokio::test]
async fn life_01_preflight_rejects_missing_snapshot_scope_and_secret() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.remove_snapshot(NEMOTRON_SNAPSHOT);
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Usage);
    assert!(err.message.contains("was not found in zone fr-par-2"));
    assert!(h.cloud.mutations().is_empty());

    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.set_scope(true, Some(false));
    let err = deploy(&h, &env).await.unwrap_err();
    assert!(err.message.contains("organization"));
    assert!(h.cloud.mutations().is_empty());

    let h = Harness::new();
    let mut env = nemotron();
    env.chat.as_mut().unwrap().api_key_ref = Some("keyring:scaleway-client/absent".into());
    h.ports.catalog.put_environment(&env).await.unwrap();
    let err = deploy(&h, &env).await.unwrap_err();
    assert!(err.message.contains("inference API key"));
    assert!(h.cloud.mutations().is_empty());
}

#[tokio::test]
async fn fin_04_unevaluable_hard_limit_fails_closed_before_the_expensive_mutation() {
    use rust_decimal::Decimal;
    let h = Harness::new();
    let mut env = nemotron();
    env.cost.hourly_ceiling = Some(
        Money::new(
            Decimal::new(200, 2),
            Currency::new("EUR").unwrap(),
            TaxTreatment::Excluded,
        )
        .unwrap(),
    );
    h.ports.catalog.put_environment(&env).await.unwrap();
    // No verified and no configured rate: every candidate is refused.
    let err = deploy(&h, &env).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert_eq!(err.kind.exit_code(), 6);
    assert!(h.cloud.mutations().is_empty());

    // With configured rates, the cheaper candidates pass and H100 does not.
    let rate = |v: i64| {
        Money::new(
            Decimal::new(v, 2),
            Currency::new("EUR").unwrap(),
            TaxTreatment::Excluded,
        )
        .unwrap()
    };
    let h = Harness::new();
    let mut env = nemotron();
    env.cost.hourly_ceiling = Some(rate(200));
    for (t, r) in [(L40S1, 140), (L40S2, 280), (H100, 273)] {
        env.cost
            .configured_hourly_rates
            .insert(CommercialType::new(t).unwrap(), rate(r));
    }
    h.ports.catalog.put_environment(&env).await.unwrap();
    h.cloud.out_of_stock(L40S1);
    let err = deploy(&h, &env).await.unwrap_err();
    // L40S-1 had no stock; L40S-2 and H100 exceed the ceiling and were
    // never created.
    assert_eq!(err.kind, ErrorKind::CapacityExhausted);
    assert_eq!(h.cloud.count(Op::CreateServer), 1);
}

#[tokio::test]
async fn life_05_destroy_ready_deployment_closes_it() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    let r = deploy(&h, &env).await.unwrap();
    let report = h
        .lifecycle
        .destroy(&h.profile, &r.deployment.id)
        .await
        .unwrap();
    assert!(report.is_clean());
    assert_eq!(report.final_state, DeploymentState::Closed);
    assert_eq!(h.billable_left(), 0);
    let d = h
        .ports
        .catalog
        .get_deployment(&r.deployment.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.state, DeploymentState::Closed);
    assert!(d.closed_at.is_some());
    // Stop precedes delete, and there is no cascade: volume and IP are
    // deleted by their own verified steps.
    let m: Vec<Op> = h.cloud.mutations().into_iter().map(|(o, _)| o).collect();
    let tail = &m[m.len() - 4..];
    assert_eq!(
        tail,
        [
            Op::StopServer,
            Op::DeleteServer,
            Op::DeleteVolume,
            Op::DeleteIp
        ]
    );
    // Destroying again is a usage error, not a silent success.
    assert!(
        h.lifecycle
            .destroy(&h.profile, &r.deployment.id)
            .await
            .is_err()
    );
    assert_snapshot_untouched(&h);
}

#[tokio::test]
async fn inv_5_no_secret_reaches_state_progress_or_errors() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    h.cloud.fail(
        Op::AllocateIp,
        FailureClass::Network,
        &format!("upstream said: Authorization: Bearer {API_KEY_VALUE}"),
    );
    let err = deploy(&h, &env).await.unwrap_err();
    let state = h.store.inner.export_json().await.unwrap();
    let progress = h.progress.text();
    let error = serde_json::to_string(&err).unwrap();
    for (what, text) in [
        ("state", &state),
        ("progress", &progress),
        ("error", &error),
    ] {
        assert!(!text.contains(API_KEY_VALUE), "secret leaked into {what}");
    }
    // The reference itself may appear; the value never does.
    assert!(state.contains(API_KEY_REF));
}
