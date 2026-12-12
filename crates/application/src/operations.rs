//! Durable operations (OPS-01): ID, kind, client request ID, phase,
//! progress, timestamps, cancellation flag and final outcome.
//!
//! Long workflows run synchronously in the calling process. Nothing here
//! claims that work continues after the process exits: an operation whose
//! owner is gone is marked `Interrupted`.

use crate::error::{AppError, AppResult, ErrorKind};
use crate::lifecycle::deploy::store_error;
use crate::ports::*;
use crate::records::*;
use scwc_domain::*;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct Operations {
    ports: Ports,
    /// `<host>:<pid>:<nonce>` of this process.
    owner: String,
    /// Cancellation tokens of operations running in this process.
    tokens: Arc<Mutex<BTreeMap<OperationId, CancellationToken>>>,
    /// Cancelled when the process receives SIGINT or SIGTERM.
    shutdown: CancellationToken,
}

pub enum Begin {
    New(Box<OperationRecord>, CancellationToken),
    /// The client request ID was already used: the request is a replay.
    Existing(Box<OperationRecord>),
}

pub fn check_request_id(id: &str) -> AppResult<()> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'));
    if ok {
        Ok(())
    } else {
        Err(AppError::usage(
            "client_request_id must be 1 to 128 characters of [A-Za-z0-9._:-]",
        ))
    }
}

impl Operations {
    pub fn new(ports: Ports, owner: String, shutdown: CancellationToken) -> Self {
        Self {
            ports,
            owner,
            tokens: Arc::new(Mutex::new(BTreeMap::new())),
            shutdown,
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    fn tokens(&self) -> std::sync::MutexGuard<'_, BTreeMap<OperationId, CancellationToken>> {
        self.tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub async fn begin(
        &self,
        kind: OperationKind,
        client_request_id: &str,
        subject: &str,
    ) -> AppResult<Begin> {
        check_request_id(client_request_id)?;
        if let Some(existing) = self
            .ports
            .catalog
            .find_operation_by_request(client_request_id)
            .await
            .map_err(store_error)?
        {
            if existing.kind != kind || existing.subject != subject {
                return Err(AppError::usage(format!(
                    "client_request_id {client_request_id:?} was already used for {} on {}",
                    existing.kind.as_str(),
                    existing.subject
                )));
            }
            return Ok(Begin::Existing(Box::new(existing)));
        }
        let now = self.ports.clock.now();
        let record = OperationRecord {
            id: OperationId::generate(),
            kind,
            client_request_id: client_request_id.to_owned(),
            owner: self.owner.clone(),
            subject: subject.to_owned(),
            phase: "started".to_owned(),
            progress: String::new(),
            cancel_requested: false,
            outcome: OperationOutcome::Running,
            result: None,
            deployment: None,
            started_at: now,
            updated_at: now,
            finished_at: None,
        };
        match self.ports.catalog.insert_operation(&record).await {
            Ok(()) => {}
            // Lost a race with a concurrent identical request.
            Err(StoreError::Conflict(_)) => {
                if let Some(existing) = self
                    .ports
                    .catalog
                    .find_operation_by_request(client_request_id)
                    .await
                    .map_err(store_error)?
                {
                    return Ok(Begin::Existing(Box::new(existing)));
                }
                return Err(AppError::new(ErrorKind::Busy, "operation is being created"));
            }
            Err(e) => return Err(store_error(e)),
        }
        let token = self.shutdown.child_token();
        self.tokens().insert(record.id, token.clone());
        // Watch the durable flag, so another process can cancel this one.
        let (ports, id, watch) = (self.ports.clone(), record.id, token.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = watch.cancelled() => break,
                    _ = ports.clock.sleep(2) => {}
                }
                match ports.catalog.get_operation(&id).await {
                    Ok(Some(op)) if op.outcome != OperationOutcome::Running => break,
                    Ok(Some(op)) if op.cancel_requested => {
                        watch.cancel();
                        break;
                    }
                    _ => {}
                }
            }
        });
        Ok(Begin::New(Box::new(record), token))
    }

    /// Record the final outcome with a sanitized JSON result.
    pub async fn finish<T: Serialize>(
        &self,
        mut record: OperationRecord,
        result: &AppResult<T>,
    ) -> OperationRecord {
        let now = self.ports.clock.now();
        record.updated_at = now;
        record.finished_at = Some(now);
        match result {
            Ok(value) => {
                record.outcome = OperationOutcome::Succeeded;
                record.phase = "finished".to_owned();
                record.result = serde_json::to_string(value).ok();
            }
            Err(e) => {
                record.outcome = if e.kind == ErrorKind::Interrupted {
                    OperationOutcome::Cancelled
                } else {
                    OperationOutcome::Failed
                };
                record.phase = "failed".to_owned();
                record.result = serde_json::to_string(e).ok();
            }
        }
        if let Some(token) = self.tokens().remove(&record.id) {
            // Stops the watcher task.
            token.cancel();
        }
        if let Err(e) = self.ports.catalog.update_operation(&record).await {
            self.ports.progress.emit(ProgressEvent {
                phase: "operation".to_owned(),
                message: format!("operation outcome could not be persisted: {e}"),
                elapsed_secs: None,
            });
        }
        record
    }

    pub async fn status(&self, id: &OperationId) -> AppResult<OperationRecord> {
        self.ports
            .catalog
            .get_operation(id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| AppError::usage(format!("operation {id} is not known")))
    }

    /// Request cancellation. The flag is durable; a workflow running in
    /// this process is signalled at once, one in another process within its
    /// next poll.
    pub async fn cancel(&self, id: &OperationId) -> AppResult<OperationRecord> {
        if !self
            .ports
            .catalog
            .request_cancel(id)
            .await
            .map_err(store_error)?
        {
            return Err(AppError::usage(format!("operation {id} is not known")));
        }
        if let Some(token) = self.tokens().get(id) {
            token.cancel();
        }
        self.status(id).await
    }

    /// Mark operations whose owning process is gone as `Interrupted`.
    /// `alive` answers for an owner string; `None` means "cannot tell".
    pub async fn sweep(&self, alive: impl Fn(&str) -> Option<bool>) -> AppResult<Vec<OperationId>> {
        let mut swept = Vec::new();
        for mut op in self
            .ports
            .catalog
            .list_operations(500)
            .await
            .map_err(store_error)?
        {
            if op.outcome != OperationOutcome::Running || op.owner == self.owner {
                continue;
            }
            if alive(&op.owner) == Some(false) {
                let now = self.ports.clock.now();
                op.outcome = OperationOutcome::Interrupted;
                op.phase = "interrupted".to_owned();
                op.progress = "the process that ran this operation is gone; no worker continues it"
                    .to_owned();
                op.updated_at = now;
                op.finished_at = Some(now);
                self.ports
                    .catalog
                    .update_operation(&op)
                    .await
                    .map_err(store_error)?;
                swept.push(op.id);
            }
        }
        Ok(swept)
    }
}
