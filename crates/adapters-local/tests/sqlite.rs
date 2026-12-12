//! Durable state tests (CAT-04, CONC-01, OPS-01).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use scwc_adapters_local::{SqliteStore, SystemClock};
use scwc_application::ports::*;
use scwc_application::records::*;
use scwc_domain::*;
use std::sync::Arc;

fn clock() -> Arc<dyn Clock> {
    Arc::new(SystemClock)
}

fn deployment() -> DeploymentRecord {
    DeploymentRecord {
        id: DeploymentId::generate(),
        environment: EnvironmentId::new("nemotron").unwrap(),
        revision: 1,
        purpose: DeploymentPurpose::Deploy,
        profile: ProfileName::new("default").unwrap(),
        organization: None,
        project: ProjectId::new("p-1").unwrap(),
        zone: Zone::new("fr-par-2").unwrap(),
        state: DeploymentState::Planned,
        selected_hardware: None,
        ready_attempt: None,
        public_ipv4: None,
        endpoint_base_url: None,
        failure_class: None,
        failure_message: None,
        hourly_rate: None,
        created_at: Timestamp(100),
        updated_at: Timestamp(100),
        ready_at: None,
        closed_at: None,
    }
}

fn attempt(d: &DeploymentRecord) -> AttemptRecord {
    AttemptRecord {
        id: AttemptId::generate(),
        deployment: d.id,
        seq: 1,
        commercial_type: CommercialType::new("L40S-1-48G").unwrap(),
        state: DeploymentState::Planned,
        failure_class: None,
        failure_message: None,
        cleanup_status: CleanupStatus::NotRun,
        started_at: Timestamp(100),
        ended_at: None,
    }
}

fn env(revision: u32, description: &str) -> EnvironmentRevision {
    EnvironmentRevision {
        root_volume_gb: None,
        id: EnvironmentId::new("nemotron").unwrap(),
        revision,
        description: description.into(),
        profile: ProfileName::new("default").unwrap(),
        zone: Zone::new("fr-par-2").unwrap(),
        base: BaseSource::Snapshot(SnapshotId::new("snap-1").unwrap()),
        installer: None,
        candidates: vec![HardwareCandidate {
            commercial_type: CommercialType::new("L40S-1-48G").unwrap(),
            note: None,
            requires_inference_check: false,
        }],
        endpoints: vec![],
        health: HealthSpec::default(),
        chat: None,
        ssh: None,
        secret_refs: Default::default(),
        retained_volumes: vec![],
        cost: CostPolicy::default(),
        retention: RetentionPolicy::default(),
        exit_policy: ExitPolicy::KeepRunning,
    }
}

fn key() -> LeaseKey {
    LeaseKey {
        profile: ProfileName::new("default").unwrap(),
        project: ProjectId::new("p-1").unwrap(),
        environment: EnvironmentId::new("nemotron").unwrap(),
    }
}

#[tokio::test]
async fn migrations_apply_once_and_files_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let store = SqliteStore::open(&state, clock()).unwrap();
    assert_eq!(store.schema_version().await.unwrap(), 2);
    drop(store);
    // Re-opening migrates nothing and keeps data.
    let store = SqliteStore::open(&state, clock()).unwrap();
    assert_eq!(store.schema_version().await.unwrap(), 2);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state), 0o700);
        assert_eq!(mode(&state.join("state.sqlite")), 0o600);
    }
}

#[tokio::test]
async fn foreign_keys_are_enforced() {
    let store = SqliteStore::in_memory(clock()).unwrap();
    let d = deployment();
    // An attempt without its deployment is rejected.
    assert!(store.insert_attempt(&attempt(&d)).await.is_err());
    store.insert_deployment(&d).await.unwrap();
    store.insert_attempt(&attempt(&d)).await.unwrap();
    // A journal entry needs an existing attempt.
    let bad = JournalIntent {
        deployment: d.id,
        attempt: AttemptId::generate(),
        kind: MutationKind::CreateServer,
        scope: "{}".into(),
        marker: "m".into(),
        idempotency_key: None,
        target: None,
        at: Timestamp(1),
    };
    assert!(store.record_intent(&bad).await.is_err());
}

#[tokio::test]
async fn journal_round_trips_intent_then_outcome() {
    let store = SqliteStore::in_memory(clock()).unwrap();
    let d = deployment();
    store.insert_deployment(&d).await.unwrap();
    let a = attempt(&d);
    store.insert_attempt(&a).await.unwrap();
    let id = store
        .record_intent(&JournalIntent {
            deployment: d.id,
            attempt: a.id,
            kind: MutationKind::CreateServer,
            scope: r#"{"zone":"fr-par-2"}"#.into(),
            marker: a.marker().resource_name(),
            idempotency_key: None,
            target: None,
            at: Timestamp(5),
        })
        .await
        .unwrap();
    let entries = store.entries_for_attempt(&a.id).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].status, JournalStatus::Intended);
    assert!(entries[0].resource.is_none());

    let server = ResourceRef {
        kind: ResourceKind::Server,
        id: "srv-1".into(),
    };
    store
        .record_outcome(
            id,
            &JournalOutcome {
                status: JournalStatus::Succeeded,
                resource: Some(server.clone()),
                detail: "created".into(),
                at: Timestamp(6),
            },
        )
        .await
        .unwrap();
    let entries = store.entries_for_attempt(&a.id).await.unwrap();
    assert_eq!(entries[0].status, JournalStatus::Succeeded);
    assert_eq!(entries[0].resource, Some(server));
    assert_eq!(entries[0].completed_at, Some(Timestamp(6)));
    // Unknown entry IDs are an error, not a silent no-op.
    let missing = store
        .record_outcome(
            JournalEntryId(999),
            &JournalOutcome {
                status: JournalStatus::Failed,
                resource: None,
                detail: String::new(),
                at: Timestamp(7),
            },
        )
        .await;
    assert!(missing.is_err());
}

#[tokio::test]
async fn a_deployed_revision_is_immutable() {
    let store = SqliteStore::in_memory(clock()).unwrap();
    store.put_environment(&env(1, "first")).await.unwrap();
    // Not deployed yet: it may still be corrected.
    store.put_environment(&env(1, "corrected")).await.unwrap();
    store.insert_deployment(&deployment()).await.unwrap();
    // Same content: fine. Different content: conflict.
    store.put_environment(&env(1, "corrected")).await.unwrap();
    let err = store.put_environment(&env(1, "changed")).await.unwrap_err();
    assert!(matches!(err, StoreError::Conflict(_)));
    // A new revision is the way forward.
    store.put_environment(&env(2, "changed")).await.unwrap();
    let latest = store
        .get_environment(&EnvironmentId::new("nemotron").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.revision, 2);
    assert_eq!(store.list_environments().await.unwrap().len(), 1);
}

#[tokio::test]
async fn leases_exclude_other_processes() {
    let dir = tempfile::tempdir().unwrap();
    let a = SqliteStore::open(dir.path(), clock()).unwrap();
    // A second handle on the same files, as a separate process would have.
    let b = SqliteStore::open(dir.path(), clock()).unwrap();
    let lease = a.acquire(&key(), 3600).await.unwrap();
    assert!(!lease.recovered_expired());
    assert!(matches!(
        b.acquire(&key(), 3600).await.err(),
        Some(LockError::Busy { .. })
    ));
    // Another environment is independent.
    let other = LeaseKey {
        environment: EnvironmentId::new("anbox").unwrap(),
        ..key()
    };
    b.acquire(&other, 3600)
        .await
        .unwrap()
        .release()
        .await
        .unwrap();

    lease.renew().await.unwrap();
    lease.release().await.unwrap();
    let lease_b = b.acquire(&key(), 3600).await.unwrap();
    assert!(!lease_b.recovered_expired());
    lease_b.release().await.unwrap();
}

#[tokio::test]
async fn a_dead_local_holder_is_recovered_and_flags_reconciliation() {
    let dir = tempfile::tempdir().unwrap();
    let a = SqliteStore::open(dir.path(), clock()).unwrap();
    // A holder on this host that died without releasing: its row remains,
    // its file lock is gone.
    let host = a.holder().split(':').next().unwrap().to_owned();
    let dead = a.with_holder(&format!("{host}:999999:00000000"));
    let lease = dead.acquire(&key(), 3600).await.unwrap();
    // Dropping the lease closes the file lock but leaves the row, exactly
    // like a killed process.
    drop(lease);
    let recovered = a.acquire(&key(), 3600).await.unwrap();
    assert!(
        recovered.recovered_expired(),
        "the new holder must reconcile first"
    );
}

#[tokio::test]
async fn operations_are_idempotent_by_request_id_and_cancellable() {
    let store = SqliteStore::in_memory(clock()).unwrap();
    let op = OperationRecord {
        id: OperationId::generate(),
        kind: OperationKind::Deploy,
        client_request_id: "req-1".into(),
        owner: "host:1".into(),
        subject: "nemotron".into(),
        phase: "planned".into(),
        progress: String::new(),
        cancel_requested: false,
        outcome: OperationOutcome::Running,
        result: None,
        deployment: None,
        started_at: Timestamp(1),
        updated_at: Timestamp(1),
        finished_at: None,
    };
    store.insert_operation(&op).await.unwrap();
    let dup = OperationRecord {
        id: OperationId::generate(),
        ..op.clone()
    };
    assert!(matches!(
        store.insert_operation(&dup).await,
        Err(StoreError::Conflict(_))
    ));
    let found = store
        .find_operation_by_request("req-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, op.id);

    assert!(store.request_cancel(&op.id).await.unwrap());
    assert!(
        !store
            .request_cancel(&OperationId::generate())
            .await
            .unwrap()
    );
    // A progress update from the running workflow does not clear the flag.
    let mut progress = op.clone();
    progress.phase = "booting".into();
    store.update_operation(&progress).await.unwrap();
    let seen = store.get_operation(&op.id).await.unwrap().unwrap();
    assert!(seen.cancel_requested);
    assert_eq!(seen.phase, "booting");
}

#[tokio::test]
async fn backup_export_and_import_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("a"), clock()).unwrap();
    let d = deployment();
    store.insert_deployment(&d).await.unwrap();
    let a = attempt(&d);
    store.insert_attempt(&a).await.unwrap();
    store.put_environment(&env(1, "x")).await.unwrap();

    let backup = dir.path().join("backup.sqlite");
    store.backup_to(&backup).await.unwrap();
    assert!(backup.exists());
    // Never overwrites an existing file.
    assert!(store.backup_to(&backup).await.is_err());

    let json = store.export_json().await.unwrap();
    let fresh = SqliteStore::open(&dir.path().join("b"), clock()).unwrap();
    assert!(fresh.import_json(&json).await.unwrap() >= 3);
    assert_eq!(fresh.list_deployments().await.unwrap(), vec![d.clone()]);
    assert_eq!(fresh.list_attempts(&d.id).await.unwrap(), vec![a]);
    // The import flags that reconciliation is required.
    let flag = fresh
        .get_document("meta", "imported")
        .await
        .unwrap()
        .unwrap();
    assert!(flag.contains("reconcile_required"));
    // Import into a non-empty database is refused.
    assert!(matches!(
        fresh.import_json(&json).await,
        Err(StoreError::Conflict(_))
    ));
    assert!(fresh.import_json("{}").await.is_err());
}

#[tokio::test]
async fn resources_upsert_and_documents_persist() {
    let store = SqliteStore::in_memory(clock()).unwrap();
    let d = deployment();
    store.insert_deployment(&d).await.unwrap();
    let a = attempt(&d);
    store.insert_attempt(&a).await.unwrap();
    let mut r = ResourceRecord {
        attempt: a.id,
        resource: ResourceRef {
            kind: ResourceKind::Volume,
            id: "vol-1".into(),
        },
        class: ResourceClass::Disposable,
        status: ResourceStatus::Present,
        updated_at: Timestamp(1),
    };
    store.upsert_resource(&r).await.unwrap();
    r.status = ResourceStatus::VerifiedAbsent;
    store.upsert_resource(&r).await.unwrap();
    assert_eq!(store.list_resources(&a.id).await.unwrap(), vec![r]);

    store
        .put_document("monitor", "state", "{\"a\":1}", Timestamp(2))
        .await
        .unwrap();
    store
        .put_document("monitor", "state", "{\"a\":2}", Timestamp(3))
        .await
        .unwrap();
    assert_eq!(
        store
            .get_document("monitor", "state")
            .await
            .unwrap()
            .as_deref(),
        Some("{\"a\":2}")
    );
    assert_eq!(store.list_documents("monitor").await.unwrap().len(), 1);
    assert!(
        store
            .get_document("monitor", "nope")
            .await
            .unwrap()
            .is_none()
    );
}

// --- schema version 2 (design v2, section 3) ----------------------------------

/// A database written by a version-1 binary: only migration 1 applied, with
/// one environment row.
fn version_1_database(state: &std::path::Path) {
    std::fs::create_dir_all(state).unwrap();
    let conn = rusqlite::Connection::open(state.join("state.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);",
    )
    .unwrap();
    conn.execute_batch(include_str!("../../../migrations/0001_init.sql"))
        .unwrap();
    conn.execute(
        "INSERT INTO schema_migrations (version, applied_at) VALUES (1, 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO environments (id, revision, json, created_at) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            "nemotron",
            1,
            serde_json::to_string(&env(1, "written by version 1")).unwrap(),
            100
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO documents (kind, key, json, updated_at) VALUES ('monitor', 'k', '{\"a\":1}', 5)",
        [],
    )
    .unwrap();
    let has_audit: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'audit'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(has_audit, 0);
}

#[tokio::test]
async fn cat_04_a_version_1_database_migrates_to_version_2_with_its_data() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    version_1_database(&state);

    let store = SqliteStore::open(&state, clock()).unwrap();
    assert_eq!(store.schema_version().await.unwrap(), 2);
    let kept = store
        .get_environment(&EnvironmentId::new("nemotron").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept, env(1, "written by version 1"));
    assert_eq!(
        store.get_document("monitor", "k").await.unwrap().as_deref(),
        Some("{\"a\":1}")
    );
    // The new table is there and usable.
    assert!(store.list_audit(10, None).await.unwrap().is_empty());
    store
        .append_audit(&AuditEntry::new(
            Timestamp(7),
            "cli",
            "budget.decision",
            "web-demo",
            "allowed",
        ))
        .await
        .unwrap();
    drop(store);
    // Opening again migrates nothing and keeps everything.
    let store = SqliteStore::open(&state, clock()).unwrap();
    assert_eq!(store.schema_version().await.unwrap(), 2);
    assert_eq!(store.list_environments().await.unwrap().len(), 1);
    assert_eq!(store.list_audit(10, None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn audit_is_append_only_newest_first_and_filtered_by_action_prefix() {
    let store = SqliteStore::in_memory(clock()).unwrap();
    for (i, (action, decision)) in [
        ("budget.decision", "allowed"),
        ("service.deploy", "done"),
        ("budget.decision", "rejected"),
        ("budget_x", "done"),
        ("catalog.register", "done"),
    ]
    .into_iter()
    .enumerate()
    {
        let entry = AuditEntry::new(Timestamp(i as i64), "claude", action, "subject", decision)
            .with_detail(&serde_json::json!({ "n": i }));
        store.append_audit(&entry).await.unwrap();
    }
    let all = store.list_audit(100, None).await.unwrap();
    assert_eq!(all.len(), 5);
    assert_eq!(all[0].action, "catalog.register");
    assert!(all.windows(2).all(|w| w[0].id > w[1].id));
    assert_eq!(all[4].detail, "{\"n\":0}");
    assert_eq!(all[4].actor, "claude");

    let budget = store.list_audit(100, Some("budget.")).await.unwrap();
    assert_eq!(budget.len(), 2);
    assert_eq!(budget[0].decision, "rejected");
    assert_eq!(budget[1].decision, "allowed");
    // The prefix is literal: `%` and `_` are not wildcards.
    assert!(store.list_audit(100, Some("%")).await.unwrap().is_empty());
    assert_eq!(
        store.list_audit(100, Some("budget_")).await.unwrap().len(),
        1
    );
    assert_eq!(store.list_audit(2, None).await.unwrap().len(), 2);
    assert_eq!(store.list_audit(0, None).await.unwrap().len(), 0);
}

#[tokio::test]
async fn documents_can_be_deleted() {
    let store = SqliteStore::in_memory(clock()).unwrap();
    store
        .put_document("catalog.hardware", "gpu-l4@1.0.0", "{}", Timestamp(1))
        .await
        .unwrap();
    store
        .put_document("catalog.service", "gpu-l4@1.0.0", "{}", Timestamp(1))
        .await
        .unwrap();
    assert!(
        store
            .delete_document("catalog.hardware", "gpu-l4@1.0.0")
            .await
            .unwrap()
    );
    assert!(
        !store
            .delete_document("catalog.hardware", "gpu-l4@1.0.0")
            .await
            .unwrap()
    );
    assert!(
        store
            .get_document("catalog.hardware", "gpu-l4@1.0.0")
            .await
            .unwrap()
            .is_none()
    );
    // Same key under another kind is untouched.
    assert_eq!(
        store.list_documents("catalog.service").await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn audit_is_part_of_backup_export_and_import() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("a"), clock()).unwrap();
    let entry = AuditEntry::new(Timestamp(9), "cli", "budget.decision", "web-demo", "warned")
        .with_detail(&serde_json::json!({ "messages": ["70% of the day limit"] }));
    store.append_audit(&entry).await.unwrap();

    let export = store.export_json().await.unwrap();
    let doc: serde_json::Value = serde_json::from_str(&export).unwrap();
    assert_eq!(doc["schema_version"], 2);
    assert_eq!(doc["audit"][0]["decision"], "warned");

    let target = SqliteStore::open(&dir.path().join("b"), clock()).unwrap();
    target.import_json(&export).await.unwrap();
    let imported = target.list_audit(10, None).await.unwrap();
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0].subject, "web-demo");
    assert_eq!(imported[0].detail, entry.detail);
    // A non-empty audit table refuses an import, like every other table.
    assert!(target.import_json(&export).await.is_err());

    let backup = dir.path().join("backup.sqlite");
    store.backup_to(&backup).await.unwrap();
    let conn = rusqlite::Connection::open(&backup).unwrap();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM audit", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
}
