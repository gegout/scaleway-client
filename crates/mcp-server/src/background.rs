//! Work a tool call started with `wait = false` (design v2, section 9).
//!
//! The work is the same facade call, run in a task of this server process.
//! Its progress and its result live in the durable operation record, which
//! the caller polls by `client_request_id`. Nothing here claims that work
//! survives the process: when the server stops, [`Background::shutdown`]
//! requests cancellation of what still runs and waits for it, so a
//! deployment cancelled before `ready` is compensated (INV-1) and its
//! operation record does not stay `running`.

use scwc_application::app::App;
use scwc_application::error::{AppError, AppResult};
use serde_json::{Value, json};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

struct Task {
    request_id: String,
    handle: JoinHandle<AppResult<Value>>,
}

#[derive(Clone, Default)]
pub struct Background {
    tasks: Arc<Mutex<Vec<Task>>>,
}

fn accepted(request_id: &str) -> Value {
    json!({
        "status": "accepted",
        "client_request_id": request_id,
        "poll": "get_operation_status"
    })
}

impl Background {
    fn tasks(&self) -> std::sync::MutexGuard<'_, Vec<Task>> {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn keep(&self, request_id: &str, handle: JoinHandle<AppResult<Value>>) {
        let mut tasks = self.tasks();
        tasks.retain(|t| !t.handle.is_finished());
        tasks.push(Task {
            request_id: request_id.to_owned(),
            handle,
        });
    }

    /// Number of tasks that still run.
    pub fn running(&self) -> usize {
        self.tasks()
            .iter()
            .filter(|t| !t.handle.is_finished())
            .count()
    }

    /// Start `work` and return as soon as its operation is recorded, so
    /// the caller can poll it. Work that ends before any operation exists
    /// (an argument the facade refuses, a plan) returns its own result.
    /// A request ID that already has an operation starts nothing.
    pub async fn start<F>(&self, app: &App, request_id: &str, work: F) -> AppResult<Value>
    where
        F: Future<Output = AppResult<Value>> + Send + 'static,
    {
        if app.operation_by_request(request_id).await?.is_some() {
            return Ok(accepted(request_id));
        }
        let handle = tokio::spawn(work);
        loop {
            let finished = handle.is_finished();
            match app.operation_by_request(request_id).await {
                Ok(Some(_)) => {
                    self.keep(request_id, handle);
                    return Ok(accepted(request_id));
                }
                Ok(None) if finished => {
                    return handle
                        .await
                        .map_err(|e| AppError::failure(format!("background task: {e}")))?;
                }
                Ok(None) => {}
                Err(error) => {
                    self.keep(request_id, handle);
                    return Err(error);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Request cancellation of everything that still runs, then wait for
    /// it to end.
    pub async fn shutdown(&self, app: &App) {
        let tasks = std::mem::take(&mut *self.tasks());
        for task in &tasks {
            if task.handle.is_finished() {
                continue;
            }
            if let Ok(Some(record)) = app.operation_by_request(&task.request_id).await {
                let _ = app.cancel_operation(&record.id.to_string()).await;
            }
        }
        for task in tasks {
            let _ = task.handle.await;
        }
    }
}
