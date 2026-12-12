//! `budget`: policies, usage, forecast, notifications and the audit log
//! (design v2, section 7).

use super::Ctx;
use crate::output;
use clap::Subcommand;
use scwc_application::app_services::ManifestSource;
use scwc_application::error::AppResult;
use scwc_domain::Timestamp;
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum BudgetCommand {
    /// Every policy against current usage: reported, ESTIMATED and
    /// projected figures, kept apart. Read only.
    Status,
    /// The stored policies. Read only.
    List,
    /// Set the policy of a scope from a budget manifest. Local write only.
    Set { file: PathBuf },
    /// Remove the policy of a scope (account, project, agent:<name>,
    /// service:<name>, deployment:<id>). Local write only.
    Remove { scope: String },
    /// FORECAST to the end of each window from the current burn rate.
    /// Read only.
    Forecast {
        /// Only this scope.
        #[arg(long)]
        scope: Option<String>,
    },
    /// What the supervisor reported. Read only.
    Notifications {
        /// Only the last N hours.
        #[arg(long)]
        since_hours: Option<u64>,
    },
    /// The append-only audit log, newest first. Read only.
    Audit {
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Only actions with this prefix, for example `budget.` or
        /// `service.deploy`.
        #[arg(long, value_name = "PREFIX")]
        action: Option<String>,
    },
}

const LIMITS: &str = "A budget is a control loop, not a guarantee: billing is delayed, storage and IPs bill while compute is stopped, and enforcement works only while `scaleway-client supervisor run` is running.";

pub async fn run(ctx: &Ctx<'_>, command: &BudgetCommand) -> AppResult<()> {
    let (app, json) = (ctx.app, ctx.json);
    match command {
        BudgetCommand::Status => {
            let status = app.budget_status().await?;
            ctx.done();
            if !json {
                println!("Three separate figures: provider-reported, ESTIMATE, projected.");
            }
            output::print(&status, json);
            if !json {
                eprintln!("{LIMITS}");
            }
        }
        BudgetCommand::List => output::print_table(
            &app.budget_list().await?,
            json,
            &[
                ("SCOPE", "scope"),
                ("NAME", "name"),
                ("VERSION", "version"),
                ("MAX-HOURLY", "max_hourly_price"),
                ("MAX-INSTANCES", "max_instances"),
                ("MAX-GPUS", "max_gpus"),
                ("DESCRIPTION", "description"),
            ],
        ),
        BudgetCommand::Set { file } => {
            let source = ManifestSource::File(file.clone());
            output::print(&app.budget_set(&source, ctx.rid).await?, json);
            if !json {
                eprintln!("{LIMITS}");
            }
        }
        BudgetCommand::Remove { scope } => {
            output::print(&app.budget_remove(scope, ctx.rid).await?, json);
        }
        BudgetCommand::Forecast { scope } => {
            let forecast = app.cost_forecast(scope.as_deref()).await?;
            ctx.done();
            if !json {
                println!("FORECAST from the current burn rate. Not a provider-reported cost.");
            }
            output::print(&forecast, json);
        }
        BudgetCommand::Notifications { since_hours } => {
            let since = since_hours.map(|hours| {
                let secs = i64::try_from(hours.saturating_mul(3600)).unwrap_or(i64::MAX);
                Timestamp(app.ports.clock.now().seconds().saturating_sub(secs))
            });
            output::print_table(
                &app.notifications(since).await?,
                json,
                &[
                    ("AT", "at"),
                    ("SEVERITY", "severity"),
                    ("SCOPE", "scope"),
                    ("ACTION", "action"),
                    ("MESSAGE", "message"),
                ],
            );
        }
        BudgetCommand::Audit { limit, action } => output::print_table(
            &app.audit_log(*limit, action.as_deref()).await?,
            json,
            &[
                ("ID", "id"),
                ("AT", "at"),
                ("ACTOR", "actor"),
                ("ACTION", "action"),
                ("SUBJECT", "subject"),
                ("DECISION", "decision"),
            ],
        ),
    }
    Ok(())
}
