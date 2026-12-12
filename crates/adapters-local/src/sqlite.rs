//! SQLite catalog, journal and leases (CAT-04, CONC-01, OPS-01).
//!
//! * versioned migrations, foreign keys on, WAL, restrictive permissions;
//! * every call runs on the blocking pool, never on an executor thread;
//! * leases are rows guarded by an immediate transaction, paired with a
//!   cross-process file lock.

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use scwc_application::ports::*;
use scwc_application::records::*;
use scwc_domain::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../../../migrations/0001_init.sql")),
    (
        2,
        include_str!("../../../migrations/0002_catalog_budget.sql"),
    ),
];

fn fail(e: impl std::fmt::Display) -> StoreError {
    StoreError::Failure(e.to_string())
}

fn to_json<T: Serialize>(value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(fail)
}

fn from_json<T: DeserializeOwned>(json: &str) -> Result<T, StoreError> {
    serde_json::from_str(json).map_err(|e| StoreError::Failure(format!("corrupt record: {e}")))
}

fn ts(t: Timestamp) -> i64 {
    t.seconds()
}

#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    lock_dir: Option<PathBuf>,
    clock: Arc<dyn Clock>,
    holder: String,
}

/// Identity of this process as a lease holder: `<host>:<pid>:<nonce>`.
pub fn process_identity() -> String {
    let host = std::fs::read_to_string("/etc/hostname")
        .map(|h| h.trim().to_owned())
        .unwrap_or_else(|_| "localhost".to_owned());
    format!(
        "{host}:{}:{:08x}",
        std::process::id(),
        rand::random::<u32>()
    )
}

fn host_of(holder: &str) -> &str {
    holder.split(':').next().unwrap_or("")
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS schema_migrations (
             version INTEGER PRIMARY KEY,
             applied_at INTEGER NOT NULL
         );",
    )
    .map_err(fail)?;
    let current: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |r| r.get(0),
        )
        .map_err(fail)?;
    let latest = MIGRATIONS.iter().map(|(v, _)| *v).max().unwrap_or(0);
    if current > latest {
        return Err(StoreError::Failure(format!(
            "state database is at schema version {current}, newer than this binary supports ({latest}); upgrade scaleway-client"
        )));
    }
    for (version, sql) in MIGRATIONS {
        if *version <= current {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(fail)?;
        tx.execute_batch(sql).map_err(fail)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, strftime('%s','now'))",
            params![version],
        )
        .map_err(fail)?;
        tx.commit().map_err(fail)?;
    }
    Ok(())
}

impl SqliteStore {
    /// Open (and migrate) the state database under `state_dir`.
    pub fn open(state_dir: &Path, clock: Arc<dyn Clock>) -> Result<Self, StoreError> {
        std::fs::create_dir_all(state_dir).map_err(fail)?;
        restrict(state_dir, 0o700).map_err(fail)?;
        let lock_dir = state_dir.join("locks");
        std::fs::create_dir_all(&lock_dir).map_err(fail)?;
        restrict(&lock_dir, 0o700).map_err(fail)?;
        let path = state_dir.join("state.sqlite");
        let mut conn = Connection::open(&path).map_err(fail)?;
        restrict(&path, 0o600).map_err(fail)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))
            .map_err(fail)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(fail)?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(fail)?;
        migrate(&mut conn)?;
        for suffix in ["-wal", "-shm"] {
            let side = state_dir.join(format!("state.sqlite{suffix}"));
            if side.exists() {
                restrict(&side, 0o600).map_err(fail)?;
            }
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            lock_dir: Some(lock_dir),
            clock,
            holder: process_identity(),
        })
    }

    /// In-memory store for tests. Leases work; file locks are skipped.
    pub fn in_memory(clock: Arc<dyn Clock>) -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory().map_err(fail)?;
        migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            lock_dir: None,
            clock,
            holder: process_identity(),
        })
    }

    /// A second handle on the same database acting as another process.
    pub fn with_holder(&self, holder: &str) -> Self {
        Self {
            holder: holder.to_owned(),
            ..self.clone()
        }
    }

    pub fn holder(&self) -> &str {
        &self.holder
    }

    async fn with<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StoreError::Failure("state database mutex poisoned".into()))?;
            f(&mut guard)
        })
        .await
        .map_err(fail)?
    }

    pub async fn schema_version(&self) -> Result<i64, StoreError> {
        self.with(|c| {
            c.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .map_err(fail)
        })
        .await
    }

    /// Consistent backup copy of the database (CAT-04).
    pub async fn backup_to(&self, target: &Path) -> Result<(), StoreError> {
        if target.exists() {
            return Err(StoreError::Conflict(format!(
                "{} already exists; refusing to overwrite",
                target.display()
            )));
        }
        let t = target.to_string_lossy().into_owned();
        let target = target.to_path_buf();
        self.with(move |c| {
            c.execute("VACUUM INTO ?1", params![t]).map_err(fail)?;
            restrict(&target, 0o600).map_err(fail)
        })
        .await
    }

    /// Explicit export of every table as one JSON document (CAT-04).
    pub async fn export_json(&self) -> Result<String, StoreError> {
        self.with(|c| {
            let mut doc = serde_json::Map::new();
            doc.insert("format".into(), "scaleway-client-state".into());
            let latest = MIGRATIONS.iter().map(|(v, _)| *v).max().unwrap_or(0);
            doc.insert("schema_version".into(), latest.into());
            for table in TABLES {
                let mut stmt = c.prepare(&format!("SELECT * FROM {table}")).map_err(fail)?;
                let names: Vec<String> = stmt.column_names().map(|s| s.to_owned()).collect();
                let rows = stmt
                    .query_map([], |row| {
                        let mut obj = serde_json::Map::new();
                        for (i, name) in names.iter().enumerate() {
                            let v: rusqlite::types::Value = row.get(i)?;
                            let j = match v {
                                rusqlite::types::Value::Null => serde_json::Value::Null,
                                rusqlite::types::Value::Integer(n) => n.into(),
                                rusqlite::types::Value::Real(f) => f.into(),
                                rusqlite::types::Value::Text(s) => s.into(),
                                rusqlite::types::Value::Blob(_) => serde_json::Value::Null,
                            };
                            obj.insert(name.clone(), j);
                        }
                        Ok(serde_json::Value::Object(obj))
                    })
                    .map_err(fail)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(fail)?;
                doc.insert((*table).to_owned(), serde_json::Value::Array(rows));
            }
            serde_json::to_string_pretty(&serde_json::Value::Object(doc)).map_err(fail)
        })
        .await
    }

    /// Import an export into an *empty* database. Leases are not imported:
    /// the importing process must reconcile against inventory first.
    pub async fn import_json(&self, json: &str) -> Result<usize, StoreError> {
        let doc: serde_json::Value = serde_json::from_str(json).map_err(fail)?;
        if doc.get("format").and_then(|v| v.as_str()) != Some("scaleway-client-state") {
            return Err(StoreError::Failure(
                "not a scaleway-client state export".into(),
            ));
        }
        let now = ts(self.clock.now());
        self.with(move |c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(fail)?;
            for table in TABLES {
                let n: i64 = tx
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .map_err(fail)?;
                if n > 0 && *table != "leases" {
                    return Err(StoreError::Conflict(format!(
                        "table {table} is not empty; import needs an empty state database"
                    )));
                }
            }
            let mut count = 0usize;
            for table in TABLES {
                if *table == "leases" {
                    continue;
                }
                let Some(rows) = doc.get(*table).and_then(|v| v.as_array()) else {
                    continue;
                };
                for row in rows {
                    let Some(obj) = row.as_object() else { continue };
                    let cols: Vec<&String> = obj.keys().collect();
                    if cols.iter().any(|c| !c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')) {
                        return Err(StoreError::Failure("invalid column name in export".into()));
                    }
                    let sql = format!(
                        "INSERT INTO {table} ({}) VALUES ({})",
                        cols.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(", "),
                        (1..=cols.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ")
                    );
                    let values: Vec<rusqlite::types::Value> = cols
                        .iter()
                        .map(|c| match &obj[c.as_str()] {
                            serde_json::Value::Null => rusqlite::types::Value::Null,
                            serde_json::Value::Number(n) if n.is_i64() => {
                                rusqlite::types::Value::Integer(n.as_i64().unwrap_or(0))
                            }
                            serde_json::Value::Number(n) => {
                                rusqlite::types::Value::Real(n.as_f64().unwrap_or(0.0))
                            }
                            serde_json::Value::String(s) => rusqlite::types::Value::Text(s.clone()),
                            other => rusqlite::types::Value::Text(other.to_string()),
                        })
                        .collect();
                    tx.execute(&sql, rusqlite::params_from_iter(values)).map_err(fail)?;
                    count += 1;
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO documents (kind, key, json, updated_at) VALUES ('meta', 'imported', '{\"reconcile_required\":true}', ?1)",
                params![now],
            )
            .map_err(fail)?;
            tx.commit().map_err(fail)?;
            Ok(count)
        })
        .await
    }
}

const TABLES: &[&str] = &[
    "environments",
    "artifacts",
    "deployments",
    "attempts",
    "resources",
    "journal",
    "operations",
    "documents",
    "audit",
    "leases",
];

fn json_rows<T: DeserializeOwned>(
    c: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<T>, StoreError> {
    let mut stmt = c.prepare(sql).map_err(fail)?;
    let rows = stmt
        .query_map(params, |r| r.get::<_, String>(0))
        .map_err(fail)?
        .collect::<Result<Vec<String>, _>>()
        .map_err(fail)?;
    rows.iter().map(|j| from_json(j)).collect()
}

fn json_row<T: DeserializeOwned>(
    c: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Option<T>, StoreError> {
    let row: Option<String> = c
        .query_row(sql, params, |r| r.get(0))
        .optional()
        .map_err(fail)?;
    row.as_deref().map(from_json).transpose()
}

fn must_change(changed: usize, what: &str) -> Result<(), StoreError> {
    if changed == 0 {
        Err(StoreError::NotFound(what.to_owned()))
    } else {
        Ok(())
    }
}

#[async_trait]
impl CatalogRepository for SqliteStore {
    async fn put_environment(&self, env: &EnvironmentRevision) -> Result<(), StoreError> {
        let json = to_json(env)?;
        let (id, revision) = (env.id.as_str().to_owned(), env.revision);
        let now = ts(self.clock.now());
        self.with(move |c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(fail)?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT json FROM environments WHERE id = ?1 AND revision = ?2",
                    params![id, revision],
                    |r| r.get(0),
                )
                .optional()
                .map_err(fail)?;
            match existing {
                Some(e) if e == json => {}
                Some(_) => {
                    let used: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM deployments WHERE environment = ?1 AND revision = ?2",
                            params![id, revision],
                            |r| r.get(0),
                        )
                        .map_err(fail)?;
                    if used > 0 {
                        return Err(StoreError::Conflict(format!(
                            "environment {id} revision {revision} was deployed and is immutable"
                        )));
                    }
                    tx.execute(
                        "UPDATE environments SET json = ?3 WHERE id = ?1 AND revision = ?2",
                        params![id, revision, json],
                    )
                    .map_err(fail)?;
                }
                None => {
                    tx.execute(
                        "INSERT INTO environments (id, revision, json, created_at) VALUES (?1, ?2, ?3, ?4)",
                        params![id, revision, json, now],
                    )
                    .map_err(fail)?;
                }
            }
            tx.commit().map_err(fail)
        })
        .await
    }

    async fn get_environment(
        &self,
        id: &EnvironmentId,
    ) -> Result<Option<EnvironmentRevision>, StoreError> {
        let id = id.as_str().to_owned();
        self.with(move |c| {
            json_row(
                c,
                "SELECT json FROM environments WHERE id = ?1 ORDER BY revision DESC LIMIT 1",
                params![id],
            )
        })
        .await
    }

    async fn get_environment_revision(
        &self,
        id: &EnvironmentId,
        revision: u32,
    ) -> Result<Option<EnvironmentRevision>, StoreError> {
        let id = id.as_str().to_owned();
        self.with(move |c| {
            json_row(
                c,
                "SELECT json FROM environments WHERE id = ?1 AND revision = ?2",
                params![id, revision],
            )
        })
        .await
    }

    async fn list_environments(&self) -> Result<Vec<EnvironmentRevision>, StoreError> {
        self.with(|c| {
            json_rows(
                c,
                "SELECT e.json FROM environments e
                 WHERE e.revision = (SELECT MAX(revision) FROM environments WHERE id = e.id)
                 ORDER BY e.id",
                [],
            )
        })
        .await
    }

    async fn delete_environment(&self, id: &EnvironmentId) -> Result<u32, StoreError> {
        let id = id.as_str().to_owned();
        self.with(move |c| {
            let n = c
                .execute("DELETE FROM environments WHERE id = ?1", params![id])
                .map_err(fail)?;
            Ok(u32::try_from(n).unwrap_or(u32::MAX))
        })
        .await
    }

    async fn put_artifact(&self, artifact: &Artifact) -> Result<(), StoreError> {
        let json = to_json(artifact)?;
        let a = artifact.clone();
        self.with(move |c| {
            c.execute(
                "INSERT INTO artifacts (provider_id, kind, protected, state, json) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (provider_id) DO UPDATE SET kind = ?2, protected = ?3, state = ?4, json = ?5",
                params![a.provider_id, a.kind.as_str(), a.protected, a.state.as_str(), json],
            )
            .map(|_| ())
            .map_err(fail)
        })
        .await
    }

    async fn get_artifact(&self, provider_id: &str) -> Result<Option<Artifact>, StoreError> {
        let id = provider_id.to_owned();
        self.with(move |c| {
            json_row(
                c,
                "SELECT json FROM artifacts WHERE provider_id = ?1",
                params![id],
            )
        })
        .await
    }

    async fn list_artifacts(&self) -> Result<Vec<Artifact>, StoreError> {
        self.with(|c| json_rows(c, "SELECT json FROM artifacts ORDER BY provider_id", []))
            .await
    }

    async fn insert_deployment(&self, d: &DeploymentRecord) -> Result<(), StoreError> {
        let json = to_json(d)?;
        let d = d.clone();
        self.with(move |c| {
            c.execute(
                "INSERT INTO deployments (id, environment, revision, profile, project, state, created_at, json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    d.id.to_string(),
                    d.environment.as_str(),
                    d.revision,
                    d.profile.as_str(),
                    d.project.as_str(),
                    d.state.as_str(),
                    ts(d.created_at),
                    json
                ],
            )
            .map(|_| ())
            .map_err(fail)
        })
        .await
    }

    async fn update_deployment(&self, d: &DeploymentRecord) -> Result<(), StoreError> {
        let json = to_json(d)?;
        let (id, state) = (d.id.to_string(), d.state.as_str());
        self.with(move |c| {
            let n = c
                .execute(
                    "UPDATE deployments SET state = ?2, json = ?3 WHERE id = ?1",
                    params![id, state, json],
                )
                .map_err(fail)?;
            must_change(n, "deployment")
        })
        .await
    }

    async fn get_deployment(
        &self,
        id: &DeploymentId,
    ) -> Result<Option<DeploymentRecord>, StoreError> {
        let id = id.to_string();
        self.with(move |c| json_row(c, "SELECT json FROM deployments WHERE id = ?1", params![id]))
            .await
    }

    async fn list_deployments(&self) -> Result<Vec<DeploymentRecord>, StoreError> {
        self.with(|c| {
            json_rows(
                c,
                "SELECT json FROM deployments ORDER BY created_at, id",
                [],
            )
        })
        .await
    }

    async fn insert_attempt(&self, a: &AttemptRecord) -> Result<(), StoreError> {
        let json = to_json(a)?;
        let a = a.clone();
        self.with(move |c| {
            c.execute(
                "INSERT INTO attempts (id, deployment_id, seq, state, json) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![a.id.to_string(), a.deployment.to_string(), a.seq, a.state.as_str(), json],
            )
            .map(|_| ())
            .map_err(fail)
        })
        .await
    }

    async fn update_attempt(&self, a: &AttemptRecord) -> Result<(), StoreError> {
        let json = to_json(a)?;
        let (id, state) = (a.id.to_string(), a.state.as_str());
        self.with(move |c| {
            let n = c
                .execute(
                    "UPDATE attempts SET state = ?2, json = ?3 WHERE id = ?1",
                    params![id, state, json],
                )
                .map_err(fail)?;
            must_change(n, "attempt")
        })
        .await
    }

    async fn list_attempts(
        &self,
        deployment: &DeploymentId,
    ) -> Result<Vec<AttemptRecord>, StoreError> {
        let id = deployment.to_string();
        self.with(move |c| {
            json_rows(
                c,
                "SELECT json FROM attempts WHERE deployment_id = ?1 ORDER BY seq",
                params![id],
            )
        })
        .await
    }

    async fn upsert_resource(&self, r: &ResourceRecord) -> Result<(), StoreError> {
        let r = r.clone();
        self.with(move |c| {
            c.execute(
                "INSERT INTO resources (attempt_id, kind, provider_id, class, status, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (attempt_id, kind, provider_id)
                 DO UPDATE SET class = ?4, status = ?5, updated_at = ?6",
                params![
                    r.attempt.to_string(),
                    r.resource.kind.as_str(),
                    r.resource.id,
                    r.class.as_str(),
                    r.status.as_str(),
                    ts(r.updated_at)
                ],
            )
            .map(|_| ())
            .map_err(fail)
        })
        .await
    }

    async fn list_resources(&self, attempt: &AttemptId) -> Result<Vec<ResourceRecord>, StoreError> {
        let attempt = *attempt;
        self.with(move |c| {
            let mut stmt = c
                .prepare(
                    "SELECT kind, provider_id, class, status, updated_at FROM resources
                     WHERE attempt_id = ?1 ORDER BY kind, provider_id",
                )
                .map_err(fail)?;
            let rows = stmt
                .query_map(params![attempt.to_string()], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .map_err(fail)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(fail)?;
            rows.into_iter()
                .map(|(kind, id, class, status, at)| {
                    Ok(ResourceRecord {
                        attempt,
                        resource: ResourceRef {
                            kind: ResourceKind::parse(&kind)
                                .ok_or_else(|| fail("corrupt resource kind"))?,
                            id,
                        },
                        class: ResourceClass::parse(&class)
                            .ok_or_else(|| fail("corrupt resource class"))?,
                        status: ResourceStatus::parse(&status)
                            .ok_or_else(|| fail("corrupt resource status"))?,
                        updated_at: Timestamp(at),
                    })
                })
                .collect()
        })
        .await
    }

    async fn insert_operation(&self, o: &OperationRecord) -> Result<(), StoreError> {
        let json = to_json(o)?;
        let o = o.clone();
        self.with(move |c| {
            c.execute(
                "INSERT INTO operations (id, client_request_id, kind, outcome, cancel_requested, started_at, json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    o.id.to_string(),
                    o.client_request_id,
                    o.kind.as_str(),
                    o.outcome.as_str(),
                    o.cancel_requested,
                    ts(o.started_at),
                    json
                ],
            )
            .map(|_| ())
            .map_err(|e| match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::ConstraintViolation) => {
                    StoreError::Conflict("client request id was already used".into())
                }
                _ => fail(e),
            })
        })
        .await
    }

    async fn update_operation(&self, o: &OperationRecord) -> Result<(), StoreError> {
        // The durable cancel flag is owned by `request_cancel`; an update
        // from the running workflow must not clear it.
        let o = o.clone();
        self.with(move |c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(fail)?;
            let flag: Option<bool> = tx
                .query_row(
                    "SELECT cancel_requested FROM operations WHERE id = ?1",
                    params![o.id.to_string()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(fail)?;
            let Some(flag) = flag else {
                return Err(StoreError::NotFound("operation".into()));
            };
            let mut o = o;
            o.cancel_requested = o.cancel_requested || flag;
            let json = to_json(&o)?;
            tx.execute(
                "UPDATE operations SET outcome = ?2, cancel_requested = ?3, json = ?4 WHERE id = ?1",
                params![o.id.to_string(), o.outcome.as_str(), o.cancel_requested, json],
            )
            .map_err(fail)?;
            tx.commit().map_err(fail)
        })
        .await
    }

    async fn get_operation(&self, id: &OperationId) -> Result<Option<OperationRecord>, StoreError> {
        let id = id.to_string();
        self.with(move |c| {
            let row: Option<(String, bool)> = c
                .query_row(
                    "SELECT json, cancel_requested FROM operations WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(fail)?;
            row.map(|(json, flag)| {
                let mut o: OperationRecord = from_json(&json)?;
                o.cancel_requested = flag;
                Ok(o)
            })
            .transpose()
        })
        .await
    }

    async fn find_operation_by_request(
        &self,
        client_request_id: &str,
    ) -> Result<Option<OperationRecord>, StoreError> {
        let rid = client_request_id.to_owned();
        self.with(move |c| {
            let row: Option<(String, bool)> = c
                .query_row(
                    "SELECT json, cancel_requested FROM operations WHERE client_request_id = ?1",
                    params![rid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(fail)?;
            row.map(|(json, flag)| {
                let mut o: OperationRecord = from_json(&json)?;
                o.cancel_requested = flag;
                Ok(o)
            })
            .transpose()
        })
        .await
    }

    async fn list_operations(&self, limit: u32) -> Result<Vec<OperationRecord>, StoreError> {
        self.with(move |c| {
            json_rows(
                c,
                "SELECT json FROM operations ORDER BY started_at DESC, id LIMIT ?1",
                params![limit],
            )
        })
        .await
    }

    async fn request_cancel(&self, id: &OperationId) -> Result<bool, StoreError> {
        let id = id.to_string();
        self.with(move |c| {
            c.execute(
                "UPDATE operations SET cancel_requested = 1 WHERE id = ?1",
                params![id],
            )
            .map(|n| n > 0)
            .map_err(fail)
        })
        .await
    }

    async fn put_document(
        &self,
        kind: &str,
        key: &str,
        json: &str,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        let (kind, key, json) = (kind.to_owned(), key.to_owned(), json.to_owned());
        self.with(move |c| {
            c.execute(
                "INSERT INTO documents (kind, key, json, updated_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (kind, key) DO UPDATE SET json = ?3, updated_at = ?4",
                params![kind, key, json, ts(at)],
            )
            .map(|_| ())
            .map_err(fail)
        })
        .await
    }

    async fn get_document(&self, kind: &str, key: &str) -> Result<Option<String>, StoreError> {
        let (kind, key) = (kind.to_owned(), key.to_owned());
        self.with(move |c| {
            c.query_row(
                "SELECT json FROM documents WHERE kind = ?1 AND key = ?2",
                params![kind, key],
                |r| r.get(0),
            )
            .optional()
            .map_err(fail)
        })
        .await
    }

    async fn list_documents(&self, kind: &str) -> Result<Vec<(String, String)>, StoreError> {
        let kind = kind.to_owned();
        self.with(move |c| {
            let mut stmt = c
                .prepare("SELECT key, json FROM documents WHERE kind = ?1 ORDER BY key")
                .map_err(fail)?;
            stmt.query_map(params![kind], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(fail)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(fail)
        })
        .await
    }

    async fn delete_document(&self, kind: &str, key: &str) -> Result<bool, StoreError> {
        let (kind, key) = (kind.to_owned(), key.to_owned());
        self.with(move |c| {
            c.execute(
                "DELETE FROM documents WHERE kind = ?1 AND key = ?2",
                params![kind, key],
            )
            .map(|n| n > 0)
            .map_err(fail)
        })
        .await
    }

    async fn append_audit(&self, entry: &AuditEntry) -> Result<(), StoreError> {
        let e = entry.clone();
        self.with(move |c| {
            c.execute(
                "INSERT INTO audit (at, actor, action, subject, decision, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![ts(e.at), e.actor, e.action, e.subject, e.decision, e.detail],
            )
            .map(|_| ())
            .map_err(fail)
        })
        .await
    }

    async fn list_audit(
        &self,
        limit: u32,
        action_prefix: Option<&str>,
    ) -> Result<Vec<AuditEntry>, StoreError> {
        let prefix = action_prefix.unwrap_or("").to_owned();
        self.with(move |c| {
            // `substr` instead of LIKE: the prefix is compared literally.
            let mut stmt = c
                .prepare(
                    "SELECT id, at, actor, action, subject, decision, detail FROM audit
                     WHERE substr(action, 1, length(?1)) = ?1
                     ORDER BY id DESC LIMIT ?2",
                )
                .map_err(fail)?;
            stmt.query_map(params![prefix, limit], |r| {
                Ok(AuditEntry {
                    id: r.get(0)?,
                    at: Timestamp(r.get(1)?),
                    actor: r.get(2)?,
                    action: r.get(3)?,
                    subject: r.get(4)?,
                    decision: r.get(5)?,
                    detail: r.get(6)?,
                })
            })
            .map_err(fail)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(fail)
        })
        .await
    }
}

fn opt_ref(kind: Option<String>, id: Option<String>) -> Option<ResourceRef> {
    Some(ResourceRef {
        kind: ResourceKind::parse(&kind?)?,
        id: id?,
    })
}

#[async_trait]
impl OperationJournal for SqliteStore {
    async fn record_intent(&self, intent: &JournalIntent) -> Result<JournalEntryId, StoreError> {
        let i = intent.clone();
        self.with(move |c| {
            c.execute(
                "INSERT INTO journal (deployment_id, attempt_id, kind, scope, marker, idempotency_key,
                                      target_kind, target_id, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'intended', ?9)",
                params![
                    i.deployment.to_string(),
                    i.attempt.to_string(),
                    i.kind.as_str(),
                    i.scope,
                    i.marker,
                    i.idempotency_key,
                    i.target.as_ref().map(|t| t.kind.as_str()),
                    i.target.as_ref().map(|t| t.id.clone()),
                    ts(i.at)
                ],
            )
            .map_err(fail)?;
            Ok(JournalEntryId(c.last_insert_rowid()))
        })
        .await
    }

    async fn record_outcome(
        &self,
        entry: JournalEntryId,
        outcome: &JournalOutcome,
    ) -> Result<(), StoreError> {
        let o = outcome.clone();
        self.with(move |c| {
            let n = c
                .execute(
                    "UPDATE journal SET status = ?2, resource_kind = ?3, resource_id = ?4, detail = ?5, completed_at = ?6
                     WHERE id = ?1",
                    params![
                        entry.0,
                        o.status.as_str(),
                        o.resource.as_ref().map(|t| t.kind.as_str()),
                        o.resource.as_ref().map(|t| t.id.clone()),
                        o.detail,
                        ts(o.at)
                    ],
                )
                .map_err(fail)?;
            must_change(n, "journal entry")
        })
        .await
    }

    async fn entries_for_attempt(
        &self,
        attempt: &AttemptId,
    ) -> Result<Vec<JournalEntry>, StoreError> {
        let attempt = *attempt;
        self.with(move |c| {
            let mut stmt = c
                .prepare(
                    "SELECT id, deployment_id, kind, scope, marker, idempotency_key, target_kind, target_id,
                            status, resource_kind, resource_id, detail, created_at, completed_at
                     FROM journal WHERE attempt_id = ?1 ORDER BY id",
                )
                .map_err(fail)?;
            type Row = (
                i64,
                String,
                String,
                String,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                i64,
                Option<i64>,
            );
            let rows: Vec<Row> = stmt
                .query_map(params![attempt.to_string()], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                        r.get(11)?,
                        r.get(12)?,
                        r.get(13)?,
                    ))
                })
                .map_err(fail)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(fail)?;
            rows.into_iter()
                .map(|r| {
                    Ok(JournalEntry {
                        id: JournalEntryId(r.0),
                        intent: JournalIntent {
                            deployment: DeploymentId::parse(&r.1).map_err(fail)?,
                            attempt,
                            kind: MutationKind::parse(&r.2)
                                .ok_or_else(|| fail("corrupt journal kind"))?,
                            scope: r.3,
                            marker: r.4,
                            idempotency_key: r.5,
                            target: opt_ref(r.6, r.7),
                            at: Timestamp(r.12),
                        },
                        status: JournalStatus::parse(&r.8)
                            .ok_or_else(|| fail("corrupt journal status"))?,
                        resource: opt_ref(r.9, r.10),
                        detail: r.11,
                        completed_at: r.13.map(Timestamp),
                    })
                })
                .collect()
        })
        .await
    }
}

// --- leases -------------------------------------------------------------------

struct SqliteLease {
    store: SqliteStore,
    key: String,
    ttl_secs: u64,
    recovered: bool,
    /// Cross-process file lock, held for the life of the lease.
    file: Mutex<Option<File>>,
}

#[async_trait]
impl Lease for SqliteLease {
    fn recovered_expired(&self) -> bool {
        self.recovered
    }

    async fn renew(&self) -> Result<(), LockError> {
        let (key, holder) = (self.key.clone(), self.store.holder.clone());
        let expires = ts(self.store.clock.now().plus_secs(self.ttl_secs));
        let n = self
            .store
            .with(move |c| {
                c.execute(
                    "UPDATE leases SET expires_at = ?3 WHERE key = ?1 AND holder = ?2",
                    params![key, holder, expires],
                )
                .map_err(fail)
            })
            .await
            .map_err(|e| LockError::Failure(e.to_string()))?;
        if n == 0 {
            return Err(LockError::Failure(
                "lease was lost to another holder".into(),
            ));
        }
        Ok(())
    }

    async fn release(&self) -> Result<(), LockError> {
        let (key, holder) = (self.key.clone(), self.store.holder.clone());
        self.store
            .with(move |c| {
                c.execute(
                    "DELETE FROM leases WHERE key = ?1 AND holder = ?2",
                    params![key, holder],
                )
                .map_err(fail)
            })
            .await
            .map_err(|e| LockError::Failure(e.to_string()))?;
        if let Ok(mut guard) = self.file.lock()
            && let Some(file) = guard.take()
        {
            let _ = file.unlock();
        }
        Ok(())
    }
}

#[async_trait]
impl LockProvider for SqliteStore {
    async fn acquire(&self, key: &LeaseKey, ttl_secs: u64) -> Result<Box<dyn Lease>, LockError> {
        let rendered = key.render();

        // 1. Local cross-process lock. A live process on this machine that
        //    holds the same key keeps the file locked.
        let mut file_lock: Option<File> = None;
        let mut local_holder_alive = false;
        if let Some(dir) = &self.lock_dir {
            let digest = Sha256::digest(rendered.as_bytes());
            let name: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
            let path = dir.join(format!("{name}.lock"));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(|e| LockError::Failure(e.to_string()))?;
            restrict(&path, 0o600).map_err(|e| LockError::Failure(e.to_string()))?;
            match file.try_lock() {
                Ok(()) => file_lock = Some(file),
                Err(std::fs::TryLockError::WouldBlock) => local_holder_alive = true,
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(LockError::Failure(e.to_string()));
                }
            }
        }

        // 2. Database lease.
        let now = self.clock.now();
        let expires = now.plus_secs(ttl_secs);
        let (k, holder) = (rendered.clone(), self.holder.clone());
        let have_file_lock = file_lock.is_some();
        let outcome = self
            .with(move |c| {
                let tx = c
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(fail)?;
                let existing: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT holder, expires_at FROM leases WHERE key = ?1",
                        params![k],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(fail)?;
                let mut recovered = false;
                if local_holder_alive {
                    // A live local process holds the file lock for this key.
                    let (other, until) =
                        existing.unwrap_or_else(|| ("another local process".to_owned(), ts(now)));
                    return Ok(Err((other, Timestamp(until))));
                }
                if let Some((other, until)) = existing {
                    let expired = until <= ts(now);
                    // An unexpired lease whose holder ran on this host and no
                    // longer holds the file lock belongs to a dead process.
                    let dead_local =
                        have_file_lock && other != holder && host_of(&other) == host_of(&holder);
                    if !(expired || dead_local) {
                        return Ok(Err((other, Timestamp(until))));
                    }
                    recovered = true;
                }
                tx.execute(
                    "INSERT INTO leases (key, holder, acquired_at, expires_at) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (key) DO UPDATE SET holder = ?2, acquired_at = ?3, expires_at = ?4",
                    params![k, holder, ts(now), ts(expires)],
                )
                .map_err(fail)?;
                tx.commit().map_err(fail)?;
                Ok(Ok(recovered))
            })
            .await
            .map_err(|e| LockError::Failure(e.to_string()))?;

        match outcome {
            Ok(recovered) => Ok(Box::new(SqliteLease {
                store: self.clone(),
                key: rendered,
                ttl_secs,
                recovered,
                file: Mutex::new(file_lock),
            })),
            Err((holder, until)) => Err(LockError::Busy {
                key: rendered,
                holder,
                until,
            }),
        }
    }
}
