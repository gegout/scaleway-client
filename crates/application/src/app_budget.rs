//! Budgets, the supervisor, audit and upstream resource management on the
//! [`App`] facade (design v2, sections 7 and 8). Same rules as `app.rs`:
//! the CLI and the local MCP server call these methods and nothing else,
//! every mutation takes a client request ID and is a durable, replayable
//! operation, and every result is a serializable value without secrets.

use crate::app::{App, DEFAULT_ACTOR, OpResult};
use crate::app_services::ManifestSource;
use crate::budget::{BUDGET_CAVEATS, BudgetStatus};
use crate::delegate::{ManageRequest, ManageResult, ResourceCatalog, ToolDescription};
use crate::error::{AppError, AppResult};
use crate::lifecycle::deploy::store_error;
use crate::ports::AuditEntry;
use crate::records::{OperationKind, OperationRecord};
use crate::supervisor::{Supervisor, SupervisorReport, SupervisorStatus};
use scwc_domain::{BudgetPolicy, BudgetScope, Manifest, Notification, Timestamp, UsageFigures};
use serde::{Deserialize, Serialize};

const MAX_AUDIT_ENTRIES: u32 = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetRemoved {
    pub scope: String,
    /// False when the scope had no policy.
    pub removed: bool,
}

/// Projected spend of one scope. `projected` is a FORECAST and `estimated`
/// an ESTIMATE; neither is a provider-reported amount (INV-8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostForecast {
    pub scope: BudgetScope,
    /// Hour, day, week and month that contain now.
    pub windows: Vec<UsageFigures>,
    pub caveats: Vec<String>,
}

impl App {
    /// Attribute everything done through this facade to `actor` (an agent
    /// name). The default actor is `cli`. Any other actor is also the
    /// `agent:<name>` budget scope of the spend it causes.
    pub fn with_actor(mut self, actor: impl Into<String>) -> Self {
        let actor: String = crate::redact::sanitize(actor.into().trim())
            .chars()
            .take(64)
            .collect();
        self.actor = if actor.is_empty() {
            DEFAULT_ACTOR.to_owned()
        } else {
            actor
        };
        self
    }

    pub fn actor(&self) -> &str {
        &self.actor
    }

    /// The agent a call is attributed to: the one named in the call, or
    /// else the facade's actor when that is an agent. `None`: the CLI.
    pub(crate) fn agent_or_actor<'a>(&'a self, agent: Option<&'a str>) -> Option<&'a str> {
        agent.or((self.actor != DEFAULT_ACTOR).then_some(self.actor.as_str()))
    }

    /// The operation a client request ID started, if any. Lets a caller
    /// find its operation again after a lost answer.
    pub async fn operation_by_request(
        &self,
        request_id: &str,
    ) -> AppResult<Option<OperationRecord>> {
        crate::operations::check_request_id(request_id)?;
        self.ports
            .catalog
            .find_operation_by_request(request_id)
            .await
            .map_err(store_error)
    }

    /// The supervisor of this application, for `supervisor run`.
    pub fn supervisor(&self) -> Supervisor {
        Supervisor::new(
            self.ports.clone(),
            self.config.clone(),
            self.lifecycle.clone(),
            self.services.clone(),
            self.operations.owner(),
        )
    }

    // --- budgets ----------------------------------------------------------------------

    /// Every policy against current usage, plus whether enforcement is
    /// running. Reads provider billing through the default profile.
    pub async fn budget_status(&self) -> AppResult<BudgetStatus> {
        let profile = self.profile(None)?;
        let now = self.ports.clock.now();
        let mut status = self.budget(profile).status(now).await?;
        let supervisor = self.supervisor().status(now).await?;
        // The plain statement comes first: it decides how far the rest of
        // the status can be relied on.
        status.caveats.insert(0, supervisor.message.clone());
        if self.config.storage.is_empty() {
            status.caveats.push(
                "Snapshot/volume storage is not estimated: no storage rate configured ([policy.cost.storage])."
                    .to_owned(),
            );
        }
        status.supervisor = Some(supervisor);
        Ok(status)
    }

    pub async fn budget_list(&self) -> AppResult<Vec<BudgetPolicy>> {
        let profile = self.profile(None)?;
        self.budget(profile).list().await
    }

    /// Store a budget policy from a `kind = "budget"` manifest. There is
    /// one policy per scope: this replaces it. Local write only.
    pub async fn budget_set(
        &self,
        source: &ManifestSource,
        request_id: &str,
    ) -> AppResult<OpResult<BudgetPolicy>> {
        let manifest = match source {
            ManifestSource::File(path) => self.catalog.load(path).await?,
            ManifestSource::Text { text, format, .. } => {
                self.catalog.parse(text, *format, "manifest")?
            }
        };
        let Manifest::Budget(policy) = manifest else {
            return Err(AppError::usage(format!(
                "the manifest is a {}, not a budget policy (kind = \"budget\")",
                manifest.kind()
            )));
        };
        let profile = self.profile(None)?;
        let budget = self.budget(profile);
        let actor = self.actor.clone();
        self.run_op(
            OperationKind::BudgetWrite,
            request_id,
            &format!("budget-set:{}", policy.scope),
            |_cancel| async move {
                budget.set(&policy, &actor).await?;
                Ok(policy)
            },
        )
        .await
    }

    /// Remove the policy of a scope (`account`, `project`, `agent:<name>`,
    /// `service:<name>`, `deployment:<id>`). Local write only.
    pub async fn budget_remove(
        &self,
        scope: &str,
        request_id: &str,
    ) -> AppResult<OpResult<BudgetRemoved>> {
        let parsed = BudgetScope::parse(scope).map_err(|e| AppError::usage(e.to_string()))?;
        let profile = self.profile(None)?;
        let budget = self.budget(profile);
        let actor = self.actor.clone();
        self.run_op(
            OperationKind::BudgetWrite,
            request_id,
            &format!("budget-remove:{parsed}"),
            |_cancel| async move {
                let removed = budget.remove(&parsed, &actor).await?;
                Ok(BudgetRemoved {
                    scope: parsed.to_string(),
                    removed,
                })
            },
        )
        .await
    }

    /// Projected spend of a scope (`None`: the project) for the hour, day,
    /// week and month that contain now.
    pub async fn cost_forecast(&self, scope: Option<&str>) -> AppResult<CostForecast> {
        let scope = match scope {
            Some(text) => BudgetScope::parse(text).map_err(|e| AppError::usage(e.to_string()))?,
            None => BudgetScope::Project,
        };
        let profile = self.profile(None)?;
        let now = self.ports.clock.now();
        let windows = self.budget(profile).forecast(&scope, now).await?;
        let mut caveats = vec![
            "FORECAST: `projected` is the local estimate plus the current burn rate to the end of each window. It is not a provider-reported cost."
                .to_owned(),
        ];
        caveats.extend(BUDGET_CAVEATS.iter().map(|c| (*c).to_owned()));
        Ok(CostForecast {
            scope,
            windows,
            caveats,
        })
    }

    /// Notifications at or after `since`, oldest first.
    pub async fn notifications(&self, since: Option<Timestamp>) -> AppResult<Vec<Notification>> {
        let profile = self.profile(None)?;
        self.budget(profile).notifications(since).await
    }

    /// The newest `limit` audit entries, optionally only those whose
    /// action starts with `action_prefix` (`budget.`, `supervisor.`,
    /// `upstream.`, `service.`).
    pub async fn audit_log(
        &self,
        limit: u32,
        action_prefix: Option<&str>,
    ) -> AppResult<Vec<AuditEntry>> {
        self.ports
            .catalog
            .list_audit(limit.clamp(1, MAX_AUDIT_ENTRIES), action_prefix)
            .await
            .map_err(store_error)
    }

    // --- supervisor -------------------------------------------------------------------

    /// One supervisor pass. Changes runtimes (suspends, and releases where
    /// a policy lists it) unless `dry_run`. A concurrent tick gets `Busy`.
    pub async fn supervisor_tick(
        &self,
        profile: Option<&str>,
        dry_run: bool,
    ) -> AppResult<SupervisorReport> {
        // The Anbox appliance has limits of its own (idle time, session
        // duration). The supervisor is what enforces them when nobody runs
        // an `anbox` command. A failure here never hides the budget tick.
        if !dry_run && let Ok(Some(done)) = self.anbox_enforce_limits().await {
            self.ports.progress.emit(crate::ports::ProgressEvent {
                phase: "anbox".to_owned(),
                message: crate::redact::sanitize(&done),
                elapsed_secs: None,
            });
        }
        self.supervisor()
            .tick(profile, dry_run, self.ports.clock.now())
            .await
    }

    /// Whether enforcement is running: last tick, last error, the loop
    /// that holds the lease, and `stale` when nothing enforces budgets.
    pub async fn supervisor_status(&self) -> AppResult<SupervisorStatus> {
        self.supervisor().status(self.ports.clock.now()).await
    }

    // --- upstream resources (design section 8) ----------------------------------------

    /// Everything the installed upstream server exposes, by discovery,
    /// with what policy allows. Read only.
    pub async fn resource_discover(&self, profile: Option<&str>) -> AppResult<ResourceCatalog> {
        let scope = self.profile(profile)?.scope();
        self.delegation.discover(&scope).await
    }

    pub async fn resource_describe(
        &self,
        profile: Option<&str>,
        tool: &str,
    ) -> AppResult<ToolDescription> {
        let scope = self.profile(profile)?.scope();
        self.delegation.describe(&scope, tool).await
    }

    /// List resources of a kind through the read-only session. The result
    /// is sanitized, bounded upstream data: untrusted.
    pub async fn resource_list(
        &self,
        profile: Option<&str>,
        kind: &str,
    ) -> AppResult<serde_json::Value> {
        let scope = self.profile(profile)?.scope();
        self.delegation.list(&scope, kind).await
    }

    /// BILLABLE or DESTRUCTIVE, by verb. Run one upstream tool: policy,
    /// schema, ownership, budget gate, call, audit. `request.actor`
    /// defaults to the facade's actor. A dry run is not recorded as an
    /// operation.
    pub async fn resource_manage(
        &self,
        profile: Option<&str>,
        mut request: ManageRequest,
        request_id: &str,
    ) -> AppResult<OpResult<ManageResult>> {
        let scope = self.profile(profile)?.scope();
        if request.actor.trim().is_empty() {
            request.actor = self.actor.clone();
        }
        if request.dry_run {
            crate::operations::check_request_id(request_id)?;
            let result = self.delegation.manage(&scope, request).await?;
            return Ok(OpResult {
                operation: scwc_domain::OperationId::generate(),
                replayed: false,
                result,
            });
        }
        let delegation = self.delegation.clone();
        let subject = format!("resource-manage:{}", request.tool);
        self.run_op(
            OperationKind::ResourceManage,
            request_id,
            &subject,
            |_cancel| async move { delegation.manage(&scope, request).await },
        )
        .await
    }
}
