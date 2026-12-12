//! Provisioning, fallback, central cleanup and reconciliation (spec
//! section 5). This is the heart of the product.
//!
//! Structure that enforces the no-zombie policy:
//!
//! * [`deploy`] runs each attempt through `provision`, which returns a
//!   `Result`. The *only* caller handles `Err` by calling central cleanup.
//!   An early `?` inside `provision` therefore cannot skip compensation
//!   (LIFE-04).
//! * [`cleanup`] never returns an error: every failure lands in the
//!   [`cleanup::CleanupReport`], and state is cleared only after
//!   authoritative absence (LIFE-05).
//! * [`reconcile`] runs before any new work (LIFE-06).

pub mod cleanup;
pub mod deploy;
pub mod reconcile;
pub mod runtime;

use crate::ports::*;
use crate::records::*;
use crate::redact::sanitize;
use scwc_domain::*;
use std::future::Future;

/// A failed step of an attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub class: FailureClass,
    pub message: String,
}

impl Failure {
    pub fn new(class: FailureClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: sanitize(&message.into()),
        }
    }
    pub fn state_write(e: StoreError) -> Self {
        Self::new(FailureClass::StateWrite, e.to_string())
    }
    pub fn cancelled() -> Self {
        Self::new(FailureClass::Cancellation, "cancelled before Ready")
    }
}

impl From<CloudError> for Failure {
    fn from(e: CloudError) -> Self {
        Self::new(e.class, e.message)
    }
}

/// Resource IDs known in memory for the running attempt. Compensation uses
/// them even when the catalog or journal cannot be written (LIFE-07).
#[derive(Debug, Clone, Default)]
pub struct AttemptMemory {
    pub resources: Vec<(ResourceRef, ResourceClass)>,
    pub create_attempted: bool,
    pub ip_allocation_attempted: bool,
}

impl AttemptMemory {
    pub fn remember(&mut self, resource: ResourceRef, class: ResourceClass) {
        if !self.resources.iter().any(|(r, _)| *r == resource) {
            self.resources.push((resource, class));
        }
    }
}

#[derive(Clone)]
pub struct Lifecycle {
    pub(crate) ports: Ports,
    pub(crate) timeouts: Timeouts,
    pub(crate) lease_ttl_secs: u64,
}

impl Lifecycle {
    pub fn new(ports: Ports, timeouts: Timeouts, lease_ttl_secs: u64) -> Self {
        Self {
            ports,
            timeouts,
            lease_ttl_secs,
        }
    }

    /// Store an environment definition. Identical content keeps its
    /// revision; changed content becomes a new revision, because a revision
    /// is immutable (CAT-01). `draft.revision` is ignored.
    pub async fn register_revision(
        &self,
        draft: EnvironmentRevision,
    ) -> crate::error::AppResult<EnvironmentRevision> {
        use deploy::store_error;
        let catalog = &self.ports.catalog;
        let latest = catalog
            .get_environment(&draft.id)
            .await
            .map_err(store_error)?;
        let revision = match latest {
            None => {
                // A name that was unregistered keeps its history:
                // revisions already used by deployments are not
                // reused for a different definition (CAT-01).
                let used = catalog
                    .list_deployments()
                    .await
                    .map_err(store_error)?
                    .iter()
                    .filter(|d| d.environment == draft.id)
                    .map(|d| d.revision)
                    .max()
                    .unwrap_or(0);
                let mut first = draft;
                first.revision = used + 1;
                first
            }
            Some(existing) => {
                let mut same = draft.clone();
                same.revision = existing.revision;
                if same == existing {
                    return Ok(existing);
                }
                let mut next = draft;
                next.revision = existing.revision + 1;
                next
            }
        };
        catalog
            .put_environment(&revision)
            .await
            .map_err(store_error)?;
        Ok(revision)
    }

    pub(crate) fn progress(&self, phase: &str, message: impl Into<String>) {
        self.ports.progress.emit(ProgressEvent {
            phase: phase.to_owned(),
            message: sanitize(&message.into()),
            elapsed_secs: None,
        });
    }

    /// Retry a *read* with bounded exponential backoff and jitter (LIFE-07).
    /// Mutations never go through this.
    pub(crate) async fn read_retry<T, F, Fut>(&self, mut f: F) -> Result<T, CloudError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, CloudError>>,
    {
        const TRIES: u32 = 3;
        let mut delay_ms: u64 = 500;
        let mut attempt = 1;
        loop {
            match f().await {
                Ok(v) => return Ok(v),
                Err(e) if e.is_transient() && attempt < TRIES => {
                    let jitter = self.ports.clock.jitter_ms(delay_ms);
                    self.ports.clock.sleep_ms(delay_ms + jitter).await;
                    delay_ms = delay_ms.saturating_mul(2);
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) fn scope_json(scope: &Scope, target: &str) -> String {
        serde_json::json!({
            "profile": scope.profile.as_str(),
            "project": scope.project.as_str(),
            "zone": scope.zone.as_str(),
            "target": target,
        })
        .to_string()
    }

    /// Write the intention durably before a remote mutation (CAT-04).
    pub(crate) async fn journal_intent(
        &self,
        scope: &Scope,
        attempt: &AttemptRecord,
        kind: MutationKind,
        target: Option<ResourceRef>,
    ) -> Result<JournalEntryId, StoreError> {
        let target_label = target
            .as_ref()
            .map(|t| t.to_string())
            .unwrap_or_else(|| "new".to_owned());
        self.ports
            .journal
            .record_intent(&JournalIntent {
                deployment: attempt.deployment,
                attempt: attempt.id,
                kind,
                scope: Self::scope_json(scope, &target_label),
                marker: attempt.marker().resource_name(),
                idempotency_key: None,
                target,
                at: self.ports.clock.now(),
            })
            .await
    }

    pub(crate) async fn journal_outcome(
        &self,
        entry: JournalEntryId,
        status: JournalStatus,
        resource: Option<ResourceRef>,
        detail: &str,
    ) -> Result<(), StoreError> {
        self.ports
            .journal
            .record_outcome(
                entry,
                &JournalOutcome {
                    status,
                    resource,
                    detail: sanitize(detail),
                    at: self.ports.clock.now(),
                },
            )
            .await
    }

    /// Journal status for a failed mutation: a failure whose effect is not
    /// known is recorded as `Unknown`, never as a clean failure.
    pub(crate) fn failed_status(e: &CloudError) -> JournalStatus {
        match e.class {
            FailureClass::Ambiguous | FailureClass::Timeout | FailureClass::Network => {
                JournalStatus::Unknown
            }
            _ => JournalStatus::Failed,
        }
    }
}
