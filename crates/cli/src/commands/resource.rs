//! `resource`: upstream resource kinds by discovery, and delegated
//! management behind the application's policy gate (design v2, section 8).

use super::Ctx;
use crate::output;
use clap::Subcommand;
use scwc_application::delegate::ManageRequest;
use scwc_application::error::AppResult;
use scwc_mcp_server::shared;

#[derive(Subcommand)]
pub enum ResourceCommand {
    /// Resource kinds and verbs the installed upstream server exposes,
    /// with the policy decision for each. Read only.
    Discover {
        /// Only this namespace, for example `instance` or `block`.
        #[arg(long)]
        namespace: Option<String>,
    },
    /// One discovered upstream tool: class, confirmation, input schema.
    /// Read only.
    Describe { tool: String },
    /// List resources of a kind (server, volume, snapshot, ip,
    /// security-group, private-network, ssh-key, image...). Read only.
    List { kind: String },
    /// BILLABLE or DESTRUCTIVE, by verb. Run one discovered upstream tool
    /// through the policy gate. Budgets are enforced and can refuse.
    Manage {
        /// Discovered upstream tool name, from `resource discover`.
        tool: String,
        /// Tool arguments.
        #[arg(value_name = "KEY=VALUE")]
        arguments: Vec<String>,
        /// Validate and show what would be sent. Calls nothing.
        #[arg(long)]
        dry_run: bool,
        /// Explicit confirmation for a delete, or for changing a resource
        /// this client does not own.
        #[arg(long)]
        yes_foreign: bool,
    },
}

/// Argument checks that need no configuration.
pub fn precheck(command: &ResourceCommand) -> AppResult<()> {
    match command {
        ResourceCommand::Manage { arguments, .. } => {
            shared::key_values(arguments, "an argument").map(|_| ())
        }
        _ => Ok(()),
    }
}

pub async fn run(ctx: &Ctx<'_>, command: &ResourceCommand) -> AppResult<()> {
    let (app, json, profile) = (ctx.app, ctx.json, ctx.profile);
    match command {
        ResourceCommand::Discover { namespace } => {
            let mut catalog = app.resource_discover(profile).await?;
            ctx.done();
            if let Some(namespace) = namespace {
                catalog.namespaces.retain(|n| &n.name == namespace);
            }
            if json {
                output::print(&catalog, true);
            } else {
                println!(
                    "{} tools discovered, {} read-only, {} denied by policy.",
                    catalog.tools, catalog.read_only, catalog.denied
                );
                let rows: Vec<serde_json::Value> = catalog
                    .namespaces
                    .iter()
                    .flat_map(|n| {
                        n.resources.iter().map(move |r| {
                            serde_json::json!({
                                "namespace": n.name,
                                "resource": r.name,
                                "mutations": n.mutations_allowed,
                                "verbs": r.verbs.iter().map(|v| v.verb.as_str()).collect::<Vec<_>>(),
                            })
                        })
                    })
                    .collect();
                output::print_table(
                    &rows,
                    false,
                    &[
                        ("NAMESPACE", "namespace"),
                        ("RESOURCE", "resource"),
                        ("MUTATIONS-ALLOWED", "mutations"),
                        ("VERBS", "verbs"),
                    ],
                );
            }
        }
        ResourceCommand::Describe { tool } => {
            let description = app.resource_describe(profile, tool).await?;
            ctx.done();
            output::print(&description, json);
        }
        ResourceCommand::List { kind } => {
            let list = app.resource_list(profile, kind).await?;
            ctx.done();
            output::print(&list, json);
        }
        ResourceCommand::Manage {
            tool,
            arguments,
            dry_run,
            yes_foreign,
        } => {
            let request = ManageRequest {
                tool: tool.clone(),
                arguments: shared::key_values(arguments, "an argument")?,
                confirm_foreign: *yes_foreign,
                dry_run: *dry_run,
                actor: app.actor().to_owned(),
            };
            let result = app.resource_manage(profile, request, ctx.rid).await?;
            ctx.done();
            if result.result.executed && result.result.creates_billable {
                ctx.billing(
                    "what this call created bills until it is deleted; `scaleway-client instance list` shows it.",
                );
            }
            output::print(&result, json);
        }
    }
    Ok(())
}
