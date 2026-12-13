//! Factory and artifact tests (spec 10.1 "Factory" row, AC-3, AC-4).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use scwc_application::error::ErrorKind;
use scwc_application::factory::{CaptureOptions, RuntimeDisposition};
use scwc_application::ports::*;
use scwc_domain::*;
use scwc_test_support::*;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

struct Rig {
    h: Harness,
    recipe: Arc<ScriptedInstaller>,
    env: EnvironmentRevision,
}

async fn rig(capture_supported: bool) -> Rig {
    let recipe = Arc::new(ScriptedInstaller::new(capture_supported));
    let h = Harness::with_installers(Arc::new(StaticInstallers::default().with(recipe.clone())));
    h.guest.on(&["true"], vec![guest_ok("")]);
    let env = build_env();
    h.ports.catalog.put_environment(&env).await.unwrap();
    Rig { h, recipe, env }
}

fn capture() -> Option<CaptureOptions> {
    Some(CaptureOptions {
        application: Some("demo".into()),
        application_version: Some("1.0".into()),
        unprotected: false,
        snapshot_name: None,
    })
}

fn none() -> CancellationToken {
    CancellationToken::new()
}

#[tokio::test]
async fn build_01_build_and_capture_records_provenance_then_destroys_the_runtime() {
    let r = rig(true).await;
    let result =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, capture(), &none())
            .await
            .unwrap();
    assert_eq!(
        r.recipe.steps(),
        [
            "preflight",
            "install",
            "configure",
            "validate",
            "discover_endpoints",
            "prepare_capture"
        ]
    );
    let artifact = result.artifact.unwrap();
    assert_eq!(artifact.state, ArtifactState::Available);
    assert!(artifact.managed && artifact.protected);
    assert_eq!(artifact.application.as_deref(), Some("demo"));
    assert_eq!(artifact.validated_hardware[0].as_str(), "GP1-XS");
    assert!(
        artifact
            .health_evidence
            .as_deref()
            .unwrap()
            .contains("service=ok")
    );
    assert!(artifact.captured_at.is_some());
    assert!(matches!(
        &artifact.lineage,
        Lineage::Captured { environment, revision: 1, source_volume: Some(_), .. } if environment.as_str() == "builder"
    ));
    // It is in the catalog and exists remotely.
    let stored =
        r.h.ports
            .catalog
            .get_artifact(&artifact.provider_id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(stored, artifact);
    assert!(r.h.cloud.snapshot_exists(&artifact.provider_id));
    // The source runtime was destroyed only after registration.
    assert!(matches!(
        result.runtime,
        RuntimeDisposition::Destroyed { .. }
    ));
    assert_eq!(r.h.billable_left(), 0);
    // The secret was resolved by reference for the recipe, by name only.
    assert_eq!(
        *r.recipe.secrets_seen.lock().unwrap(),
        vec!["license".to_owned()]
    );
    let rendered = serde_json::to_string(&stored).unwrap() + &r.h.progress.text();
    assert!(!rendered.contains(LICENSE_VALUE));
}

#[tokio::test]
async fn art_01_capture_is_consistent_quiesce_then_stop_then_snapshot() {
    let r = rig(true).await;
    r.h.lifecycle
        .build(&r.h.profile, &r.env, capture(), &none())
        .await
        .unwrap();
    let m: Vec<Op> = r.h.cloud.mutations().into_iter().map(|(o, _)| o).collect();
    let stop = m.iter().position(|o| *o == Op::StopServer).unwrap();
    let snap = m.iter().position(|o| *o == Op::CreateSnapshot).unwrap();
    let delete = m.iter().position(|o| *o == Op::DeleteServer).unwrap();
    assert!(stop < snap, "the guest is stopped before the snapshot");
    assert!(
        snap < delete,
        "the runtime is kept until the artifact exists"
    );
    // Stopped state was read back before the snapshot was requested.
    let calls = r.h.cloud.calls();
    let stop_i = calls
        .iter()
        .position(|(o, _)| *o == Op::StopServer)
        .unwrap();
    let snap_i = calls
        .iter()
        .position(|(o, _)| *o == Op::CreateSnapshot)
        .unwrap();
    assert!(
        calls[stop_i..snap_i]
            .iter()
            .any(|(o, _)| *o == Op::GetServer)
    );
    assert_eq!(r.recipe.steps().last().unwrap(), "prepare_capture");
}

#[tokio::test]
async fn build_02_prerequisite_failure_applies_the_cleanup_policy() {
    let r = rig(true).await;
    r.recipe.fail_step("preflight", false);
    let err =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, capture(), &none())
            .await
            .unwrap_err();
    assert!(err.message.contains("preflight"));
    assert_eq!(
        r.recipe.steps(),
        ["preflight"],
        "nothing ran after the failed prerequisite"
    );
    assert_eq!(
        r.h.billable_left(),
        0,
        "default policy destroys the build runtime"
    );
    assert!(r.h.ports.catalog.list_artifacts().await.unwrap().is_empty());
    assert_eq!(r.h.cloud.count(Op::CreateSnapshot), 0);

    // With the explicit retention policy, the runtime is kept and reported.
    let r = rig(true).await;
    let mut env = r.env.clone();
    env.revision = 2;
    env.retention.build_cleanup = BuildCleanupPolicy::RetainOnFailure;
    r.h.ports.catalog.put_environment(&env).await.unwrap();
    r.recipe.fail_step("install", false);
    let err =
        r.h.lifecycle
            .build(&r.h.profile, &env, None, &none())
            .await
            .unwrap_err();
    assert!(err.recovery.unwrap().contains("env destroy"));
    assert_eq!(r.h.cloud.server_ids().len(), 1);
    assert!(r.h.progress.text().contains("still bills"));
}

#[tokio::test]
async fn inv_9_a_gated_step_is_unsupported_and_never_a_success() {
    let r = rig(true).await;
    r.recipe.fail_step("configure", true);
    let err =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, None, &none())
            .await
            .unwrap_err();
    assert_eq!(err.kind, ErrorKind::CapabilityUnsupported);
    assert!(err.message.contains("gated"));
    assert_eq!(r.h.billable_left(), 0);
}

#[tokio::test]
async fn build_01_unhealthy_validation_fails_the_build() {
    let r = rig(true).await;
    *r.recipe.unhealthy.lock().unwrap() = true;
    let err =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, capture(), &none())
            .await
            .unwrap_err();
    assert_eq!(err.class, Some(FailureClass::Health));
    assert!(r.h.ports.catalog.list_artifacts().await.unwrap().is_empty());
}

#[tokio::test]
async fn build_04_cloning_gate_refuses_capture_before_any_mutation() {
    let r = rig(false).await;
    let err =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, capture(), &none())
            .await
            .unwrap_err();
    assert_eq!(err.kind, ErrorKind::CapabilityUnsupported);
    assert!(err.message.contains("not verified as supported"));
    assert!(r.h.cloud.mutations().is_empty());
    // A build without capture still works: a reproducible install.
    let result =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, None, &none())
            .await
            .unwrap();
    assert!(result.artifact.is_none());
    assert!(matches!(result.runtime, RuntimeDisposition::Kept { .. }));
    // And capturing that deployment later is refused too.
    let err =
        r.h.lifecycle
            .capture(&r.h.profile, &result.deployment, &CaptureOptions::default())
            .await
            .unwrap_err();
    assert_eq!(err.kind, ErrorKind::CapabilityUnsupported);
    assert_eq!(r.h.cloud.count(Op::CreateSnapshot), 0);
}

#[tokio::test]
async fn art_01_failed_artifact_creation_is_reported_and_keeps_the_runtime() {
    // The create call fails: no artifact, runtime handled by policy.
    let r = rig(true).await;
    let mut env = r.env.clone();
    env.revision = 2;
    env.retention.build_cleanup = BuildCleanupPolicy::RetainOnFailure;
    r.h.ports.catalog.put_environment(&env).await.unwrap();
    r.h.cloud
        .fail(Op::CreateSnapshot, FailureClass::Permission, "denied");
    let err =
        r.h.lifecycle
            .build(&r.h.profile, &env, capture(), &none())
            .await
            .unwrap_err();
    assert!(err.message.contains("snapshot creation failed"));
    assert!(r.h.ports.catalog.list_artifacts().await.unwrap().is_empty());
    assert_eq!(r.h.cloud.server_ids().len(), 1, "source runtime kept");

    // The snapshot ends in error: recorded as failed, never as available.
    let r = rig(true).await;
    let mut env = r.env.clone();
    env.revision = 2;
    env.retention.build_cleanup = BuildCleanupPolicy::RetainOnFailure;
    r.h.ports.catalog.put_environment(&env).await.unwrap();
    r.h.cloud.set_snapshots_fail(true);
    let err =
        r.h.lifecycle
            .build(&r.h.profile, &env, capture(), &none())
            .await
            .unwrap_err();
    assert!(err.message.contains("capture failed"));
    let artifacts = r.h.ports.catalog.list_artifacts().await.unwrap();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0].state, ArtifactState::Failed);
    assert!(!artifacts[0].protected);
    assert_eq!(
        r.h.cloud.count(Op::DeleteSnapshot),
        0,
        "never deleted automatically"
    );
    assert_eq!(r.h.cloud.server_ids().len(), 1);
}

#[tokio::test]
async fn art_01_artifact_is_registered_only_after_the_snapshot_is_verified() {
    let r = rig(true).await;
    // The snapshot never becomes available.
    r.h.cloud.script(
        Op::GetSnapshot,
        None,
        Effect::Fail(FailureClass::Network, "down".into()),
        u32::MAX,
    );
    let mut env = r.env.clone();
    env.revision = 2;
    env.retention.build_cleanup = BuildCleanupPolicy::RetainOnFailure;
    r.h.ports.catalog.put_environment(&env).await.unwrap();
    let err =
        r.h.lifecycle
            .build(&r.h.profile, &env, capture(), &none())
            .await
            .unwrap_err();
    assert!(err.message.contains("capture failed"));
    let artifacts = r.h.ports.catalog.list_artifacts().await.unwrap();
    assert!(
        artifacts
            .iter()
            .all(|a| a.state != ArtifactState::Available)
    );
}

#[tokio::test]
async fn art_03_upgrades_create_new_artifacts_with_lineage() {
    let r = rig(true).await;
    let first =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, capture(), &none())
            .await
            .unwrap()
            .artifact
            .unwrap();
    // Revision 2 builds on top of the first artifact.
    let mut env = r.env.clone();
    env.revision = 2;
    env.base = BaseSource::Snapshot(SnapshotId::new(first.provider_id.clone()).unwrap());
    r.h.ports.catalog.put_environment(&env).await.unwrap();
    let second =
        r.h.lifecycle
            .build(&r.h.profile, &env, capture(), &none())
            .await
            .unwrap()
            .artifact
            .unwrap();
    assert_ne!(first.provider_id, second.provider_id);
    assert!(matches!(
        &second.lineage,
        Lineage::Captured { revision: 2, parent: Some(p), .. } if *p == first.provider_id
    ));
    // The protected first version was not overwritten or deleted.
    assert!(r.h.cloud.snapshot_exists(&first.provider_id));
    assert_eq!(
        r.h.ports
            .catalog
            .get_artifact(&first.provider_id)
            .await
            .unwrap()
            .unwrap(),
        first
    );
    assert_eq!(r.h.cloud.count(Op::DeleteSnapshot), 0);
}

#[tokio::test]
async fn art_03_artifact_deletion_refuses_protected_referenced_and_unauthorized() {
    let r = rig(true).await;
    let protected =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, capture(), &none())
            .await
            .unwrap()
            .artifact
            .unwrap();
    let id = protected.provider_id.clone();
    let lc = &r.h.lifecycle;
    // Protected: refused even with authorization (AC-4).
    let err = lc
        .delete_artifact(&r.h.profile, &id, true)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(err.message.contains("protected"));

    // Unprotect it, then reference it from an environment.
    let mut unprotected = protected.clone();
    unprotected.protected = false;
    r.h.ports.catalog.put_artifact(&unprotected).await.unwrap();
    let mut env = r.env.clone();
    env.revision = 2;
    env.base = BaseSource::Snapshot(SnapshotId::new(id.clone()).unwrap());
    r.h.ports.catalog.put_environment(&env).await.unwrap();
    let err = lc
        .delete_artifact(&r.h.profile, &id, true)
        .await
        .unwrap_err();
    assert!(err.message.contains("referenced"));

    // Unreferenced but not authorized.
    let mut env3 = r.env.clone();
    env3.revision = 3;
    r.h.ports.catalog.put_environment(&env3).await.unwrap();
    let err = lc
        .delete_artifact(&r.h.profile, &id, false)
        .await
        .unwrap_err();
    assert!(err.message.contains("not explicitly authorized"));
    assert_eq!(r.h.cloud.count(Op::DeleteSnapshot), 0);

    // Authorized, unprotected, unreferenced, managed: deleted and verified.
    let deleted = lc.delete_artifact(&r.h.profile, &id, true).await.unwrap();
    assert_eq!(deleted.state, ArtifactState::Deleted);
    assert!(!r.h.cloud.snapshot_exists(&id));

    // The imported golden snapshot is protected and unmanaged: never.
    let golden = Artifact::imported(
        NEMOTRON_SNAPSHOT.into(),
        ArtifactKind::Snapshot,
        r.h.profile.project.clone(),
        r.h.profile.zone.clone(),
    );
    r.h.ports.catalog.put_artifact(&golden).await.unwrap();
    assert!(
        lc.delete_artifact(&r.h.profile, NEMOTRON_SNAPSHOT, true)
            .await
            .is_err()
    );
    let mut forced = golden.clone();
    forced.protected = false;
    r.h.ports.catalog.put_artifact(&forced).await.unwrap();
    let err = lc
        .delete_artifact(&r.h.profile, NEMOTRON_SNAPSHOT, true)
        .await
        .unwrap_err();
    assert!(err.message.contains("not managed"));
    assert!(r.h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
}

#[tokio::test]
async fn art_03_prune_is_plan_first_and_reference_aware() {
    let r = rig(true).await;
    let mut env = r.env.clone();
    env.retention.keep_last = Some(1);
    let mut ids = Vec::new();
    for _ in 0..2 {
        r.h.clock.advance(10);
        let a =
            r.h.lifecycle
                .build(&r.h.profile, &r.env, capture(), &none())
                .await
                .unwrap()
                .artifact
                .unwrap();
        ids.push(a.provider_id);
    }
    let plan = r.h.lifecycle.plan_prune(&env).await.unwrap();
    assert_eq!(plan.candidates.len(), 1);
    assert_eq!(plan.candidates[0].artifact, ids[0], "the older one");
    // Protected: listed, and not deletable.
    assert!(!plan.candidates[0].deletable);
    assert_eq!(
        r.h.cloud.count(Op::DeleteSnapshot),
        0,
        "a plan deletes nothing"
    );
}

#[tokio::test]
async fn art_02_restore_creates_a_disposable_volume_and_never_touches_the_snapshot() {
    let h = Harness::new();
    let golden = Artifact::imported(
        NEMOTRON_SNAPSHOT.into(),
        ArtifactKind::Snapshot,
        h.profile.project.clone(),
        h.profile.zone.clone(),
    );
    h.ports.catalog.put_artifact(&golden).await.unwrap();
    let (deployment, volume) = h
        .lifecycle
        .restore_volume(&h.profile, NEMOTRON_SNAPSHOT)
        .await
        .unwrap();
    assert_eq!(volume.parent_snapshot.unwrap().as_str(), NEMOTRON_SNAPSHOT);
    assert!(
        volume.name.starts_with("scwc-"),
        "carries the ownership marker"
    );
    assert_eq!(deployment.state, DeploymentState::Ready);
    assert_eq!(h.cloud.mutations().len(), 1);
    assert!(h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
    // It is cleaned through the standard, ownership-checked path.
    let report = h
        .lifecycle
        .destroy(&h.profile, &deployment.id)
        .await
        .unwrap();
    assert!(report.is_clean());
    assert!(h.cloud.volume_ids().is_empty());
    assert!(h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
    assert_eq!(h.cloud.count(Op::DeleteSnapshot), 0);
    // An unregistered snapshot is refused.
    assert!(
        h.lifecycle
            .restore_volume(&h.profile, "snap-unknown")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn art_02_restore_finalization_runs_on_a_restored_guest() {
    let r = rig(true).await;
    let first =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, capture(), &none())
            .await
            .unwrap()
            .artifact
            .unwrap();
    let mut env = r.env.clone();
    env.revision = 2;
    env.base = BaseSource::Snapshot(SnapshotId::new(first.provider_id).unwrap());
    r.h.ports.catalog.put_environment(&env).await.unwrap();
    let app = scwc_application::app::App::new(
        r.h.ports.clone(),
        test_config(),
        "test:1:0".into(),
        CancellationToken::new(),
    );
    app.deploy("builder", None, "req-restore-1").await.unwrap();
    assert_eq!(r.recipe.steps().last().unwrap(), "restore_finalize");
    // The guest connection verified the host identity per deployment.
    let commands = r.h.guest.commands.lock().unwrap();
    assert!(!commands.is_empty());
}

#[tokio::test]
async fn sec_04_a_changed_host_key_stops_the_build_at_once() {
    let r = rig(true).await;
    r.h.guest.on(
        &["true"],
        vec![Err(GuestError {
            class: FailureClass::Authentication,
            message: "SSH host key verification failed".into(),
        })],
    );
    let err =
        r.h.lifecycle
            .build(&r.h.profile, &r.env, None, &none())
            .await
            .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AuthPermission);
    assert_eq!(r.h.guest.ran(&["true"]), 1, "not retried");
    assert!(r.recipe.steps().is_empty());
    assert_eq!(r.h.billable_left(), 0);
}
