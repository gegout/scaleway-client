//! `scaleway-client` binary (CLI-01..04). Parsing, wiring and rendering
//! only: every decision is made by the application services, which the
//! local MCP server shares.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod agents;
mod chat;
mod commands;
mod compose;
mod output;
mod progress;
mod skills;

use clap::{Args, Parser, Subcommand};
use commands::budget::BudgetCommand;
use commands::catalog::CatalogCommand;
use commands::inference::InferenceCommand;
use commands::resource::ResourceCommand;
use commands::service::ServiceCommand;
use commands::supervisor::SupervisorCommand;
use progress::TerminalProgress;
use scwc_adapters_local::config as local_config;
use scwc_application::app::{App, ExecRequest};
use scwc_application::config::LogLevel;
use scwc_application::error::{AppError, AppResult};
use scwc_application::factory::CaptureOptions;
use scwc_application::lifecycle::deploy::DeployOutcome;
use scwc_application::service::{ArtifactBuildOptions, ArtifactCaptureOptions};
use scwc_mcp_server::shared::InstanceSpec;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const GLOBAL: &str = "Global options";

#[derive(Parser)]
#[command(
    name = "scaleway-client",
    version,
    about = "Reusable Scaleway environments, safe lifecycle workflows, FinOps and a local MCP server",
    after_help = "Exit codes: 0 success, 1 failure, 2 usage or configuration, 3 capability unsupported upstream, 4 authentication or permission, 5 capacity exhausted on every candidate, 6 refused by policy or budget, 7 cleanup incomplete (resources may still bill), 8 ambiguous ownership, 9 busy, 130 interrupted."
)]
struct Cli {
    /// Configuration file. Default: ~/.config/scaleway-client/config.toml
    #[arg(long, global = true, help_heading = GLOBAL)]
    config: Option<PathBuf>,
    /// Profile alias. Default: the configured default profile.
    #[arg(long, global = true, help_heading = GLOBAL)]
    profile: Option<String>,
    /// Print one JSON document on stdout. Errors are JSON too.
    #[arg(long, global = true, help_heading = GLOBAL)]
    json: bool,
    /// More log output on stderr (-v debug, -vv trace).
    #[arg(short, long, global = true, action = clap::ArgAction::Count, help_heading = GLOBAL)]
    verbose: u8,
    /// Disable colors.
    #[arg(long, global = true, help_heading = GLOBAL)]
    no_color: bool,
    /// Request ID for a mutation. Repeating it replays the first result.
    #[arg(long, global = true, help_heading = GLOBAL)]
    request_id: Option<String>,
    /// Attribute usage to this agent, so that an `agent:<NAME>` budget
    /// counts it. Also read from SCALEWAY_CLIENT_AGENT. (Not the same as
    /// `agent install --agent`, which names the agent to configure.)
    #[arg(long, global = true, value_name = "NAME", help_heading = GLOBAL)]
    as_agent: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Report what the installed upstream server supports. No mutation.
    Discover,
    /// Configuration commands.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Environment definitions and their lifecycle.
    Env {
        #[command(subcommand)]
        command: EnvCommand,
    },
    /// Artifacts (snapshots) and their protection.
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
    /// Catalog of hardware profiles, applications, services and budgets.
    Catalog {
        #[command(subcommand)]
        command: CatalogCommand,
    },
    /// On-demand ARM64 Android test environment (Anbox Cloud Appliance):
    /// `anbox run my-app.apk` restores the appliance, installs the APK and
    /// prints a browser link.
    Anbox {
        #[command(subcommand)]
        command: commands::anbox::AnboxCommand,
    },
    /// Duration and cost estimates learned from earlier runs: the
    /// estimates file the client reads before a run and updates after it.
    Estimates {
        /// Write the shipped starting values to the estimates file if it
        /// does not exist yet. Never overwrites.
        #[arg(long)]
        init: bool,
    },
    /// Inference snap appliances: build a Canonical inference snap into a
    /// validated snapshot, then deploy it on demand.
    #[command(name = "inference-snap")]
    Inference {
        #[command(subcommand)]
        command: InferenceCommand,
    },
    /// Catalog services: estimate, deploy, use, suspend, resume, destroy.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Budgets: policies, usage, forecast, notifications, audit log.
    Budget {
        #[command(subcommand)]
        command: BudgetCommand,
    },
    /// The budget and lease supervisor. An explicit process, never
    /// started implicitly.
    Supervisor {
        #[command(subcommand)]
        command: SupervisorCommand,
    },
    /// Upstream resources by discovery, and delegated management behind
    /// the policy gate.
    Resource {
        #[command(subcommand)]
        command: ResourceCommand,
    },
    /// Inventory, deployment status, and direct instance commands.
    Instance {
        #[command(subcommand)]
        command: InstanceCommand,
    },
    /// Reconcile and clean failed or unfinished deployments.
    Cleanup {
        /// Observe only. Makes no mutation.
        #[arg(long)]
        dry_run: bool,
    },
    /// Provider-reported costs, estimated burn rate and forecast.
    Costs {
        /// Billing period, YYYY-MM.
        #[arg(long)]
        period: Option<String>,
    },
    /// Optimization plans.
    Optimize(OptimizeArgs),
    /// Observations and policy actions. Runs only while this process runs.
    Monitor {
        /// Keep refreshing until interrupted.
        #[arg(long)]
        watch: bool,
        /// Seconds between refreshes.
        #[arg(long, default_value_t = 300)]
        interval: u64,
    },
    /// Chat with an inference environment, for example `chat nemotron`.
    Chat { environment: String },
    /// Local MCP server.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    /// Register the local MCP server and the skills with an AI agent
    /// (claude, codex, opencode, antigravity, generic). Only on request.
    Agent {
        #[command(subcommand)]
        command: agents::AgentCommand,
    },
    /// Agent skills. Installed only on request.
    Skills {
        #[command(subcommand)]
        command: SkillsCommand,
    },
    /// Durable operations: status and cancellation.
    Operation {
        #[command(subcommand)]
        command: OperationCommand,
    },
    /// State database: backup, export, import.
    State {
        #[command(subcommand)]
        command: StateCommand,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Validate the configuration file. No network call.
    Validate,
}

#[derive(Subcommand)]
enum EnvCommand {
    List,
    Show {
        name: String,
    },
    /// Register an environment from a TOML manifest. Local write only.
    Register {
        manifest: PathBuf,
    },
    /// Remove a registered environment. Local write only. Refused while a
    /// deployment of it is still open.
    Unregister {
        name: String,
    },
    /// BILLABLE. Build an environment with its installer recipe.
    Build {
        name: String,
        /// Capture a protected artifact when the build validates.
        #[arg(long)]
        capture: bool,
    },
    /// BILLABLE (snapshot storage). Capture a Ready deployment.
    Capture {
        name: String,
        #[arg(long)]
        deployment: Option<String>,
        #[arg(long)]
        application: Option<String>,
        #[arg(long)]
        application_version: Option<String>,
        /// Do not protect the new artifact.
        #[arg(long)]
        unprotected: bool,
    },
    /// BILLABLE. Deploy with ordered hardware fallback.
    Deploy {
        name: String,
        /// Show the plan only. Makes no mutation.
        #[arg(long)]
        plan: bool,
    },
    /// DESTRUCTIVE. Delete the runtime of one deployment.
    Destroy {
        name: String,
        #[arg(long)]
        deployment: Option<String>,
    },
}

#[derive(Subcommand)]
enum ArtifactCommand {
    List,
    Show {
        id: String,
    },
    /// BILLABLE (volume storage). New writable volume from a snapshot.
    Restore {
        id: String,
    },
    /// Register an existing snapshot. Protected and unmanaged by default.
    Import {
        snapshot: String,
    },
    /// DESTRUCTIVE. Delete an unprotected, unreferenced, managed artifact.
    Delete {
        id: String,
        /// Explicit authorization.
        #[arg(long)]
        yes: bool,
    },
    /// Retention pruning plan for an environment. Read only.
    Prune {
        environment: String,
    },
    /// BILLABLE. Deploy a catalog service from its clean image, install,
    /// validate, capture and register the artifact with provenance.
    /// Budgets are enforced and can refuse.
    Build {
        /// Catalog service: name or name@version.
        service: String,
        /// Keep the build runtime as a ready instance (it keeps billing).
        #[arg(long)]
        keep_runtime: bool,
        /// Do not protect the new artifact.
        #[arg(long)]
        unprotected: bool,
    },
    /// BILLABLE (snapshot storage). Capture a ready service instance and
    /// publish the snapshot as an artifact.
    CaptureService {
        /// Service instance ID.
        instance: String,
        /// Do not protect the new artifact.
        #[arg(long)]
        unprotected: bool,
    },
}

#[derive(Subcommand)]
enum InstanceCommand {
    /// Inventory annotated with ownership.
    List,
    /// Deployments, or one deployment in detail.
    Status { deployment: Option<String> },
    /// BILLABLE. Create one tracked instance without writing a manifest:
    /// registers an environment called NAME and deploys it. With --script
    /// the script runs on the instance once it is reachable.
    Create(CreateArgs),
    /// Run a command or a script on a Ready deployment over SSH.
    /// Example: `instance exec --env web -- uname -a`.
    Exec(ExecArgs),
    /// BILLABLE (snapshot storage). Snapshot a Ready deployment. The server
    /// is stopped for the snapshot. Same as `env capture`.
    Snapshot {
        #[arg(long)]
        env: Option<String>,
        #[arg(long)]
        deployment: Option<String>,
        /// Do not protect the new artifact.
        #[arg(long)]
        unprotected: bool,
    },
}

#[derive(Args)]
struct CreateArgs {
    /// Name of the environment to register for this instance.
    name: String,
    /// Commercial type. Repeat for an ordered fallback list.
    #[arg(long = "type", required = true)]
    types: Vec<String>,
    /// Image label or ID to boot from. Default: ubuntu_resolute
    /// (Ubuntu 26.04) when neither --image nor --snapshot is given.
    #[arg(long, conflicts_with = "snapshot")]
    image: Option<String>,
    /// Block snapshot ID to boot from.
    #[arg(long)]
    snapshot: Option<String>,
    /// Zone. Defaults to the profile's zone.
    #[arg(long)]
    zone: Option<String>,
    /// SSH user for guest commands.
    #[arg(long, default_value = "root")]
    ssh_user: String,
    /// Path of the SSH private key whose public key the image accepts.
    #[arg(long)]
    ssh_key: Option<PathBuf>,
    /// Local script to run on the instance after boot (needs --ssh-key).
    #[arg(long, requires = "ssh_key")]
    script: Option<PathBuf>,
    /// Local script whose exit code 0 means the instance is healthy.
    #[arg(long, requires = "script")]
    validate: Option<PathBuf>,
}

#[derive(Args)]
struct ExecArgs {
    /// Environment with exactly one open deployment.
    #[arg(long)]
    env: Option<String>,
    #[arg(long)]
    deployment: Option<String>,
    /// Local script to run with bash on the guest.
    #[arg(long)]
    script: Option<PathBuf>,
    /// Run with sudo -n.
    #[arg(long)]
    sudo: bool,
    /// Seconds before the command is stopped.
    #[arg(long, default_value_t = 600)]
    timeout: u64,
    /// The command and its arguments, after `--`.
    #[arg(last = true)]
    command: Vec<String>,
}

impl CreateArgs {
    fn spec(&self) -> InstanceSpec {
        InstanceSpec {
            name: self.name.clone(),
            types: self.types.clone(),
            image: self.image.clone(),
            snapshot: self.snapshot.clone(),
            zone: self.zone.clone(),
            ssh_user: self.ssh_user.clone(),
            ssh_key: self.ssh_key.clone(),
            script: self.script.clone(),
            validate: self.validate.clone(),
        }
    }
}

#[derive(Args)]
struct OptimizeArgs {
    /// Produce a read-only plan.
    #[arg(long, conflicts_with = "apply")]
    dry_run: bool,
    /// DESTRUCTIVE. Apply a plan by ID. Every condition is rechecked.
    #[arg(long, value_name = "PLAN")]
    apply: Option<String>,
    /// Explicit authorization for --apply.
    #[arg(long)]
    yes: bool,
}

#[derive(Subcommand)]
enum McpCommand {
    /// Serve the local workflow tools on stdio. No network listener.
    Serve,
    /// List the local tools and their contracts.
    ListTools,
}

#[derive(Subcommand)]
enum SkillsCommand {
    List,
    /// Copy skills into an agent directory. Never overwrites.
    Install {
        names: Vec<String>,
        #[arg(long)]
        all: bool,
        /// claude, codex or antigravity.
        #[arg(long, default_value = "claude")]
        agent: String,
        /// Target directory. Required for agents other than claude.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum OperationCommand {
    Status { id: String },
    Cancel { id: String },
}

#[derive(Subcommand)]
enum StateCommand {
    /// Consistent copy of the state database. Never overwrites.
    Backup { target: PathBuf },
    /// Export every table as JSON. Never overwrites.
    Export { target: PathBuf },
    /// Import an export into an empty state database.
    Import { source: PathBuf },
}

fn init_logging(verbose: u8, configured: Option<LogLevel>, color: bool) {
    let level = match (verbose, configured) {
        (0, Some(LogLevel::Error)) => tracing::Level::ERROR,
        (0, Some(LogLevel::Warn)) | (0, None) => tracing::Level::WARN,
        (0, Some(LogLevel::Info)) => tracing::Level::INFO,
        (0, Some(LogLevel::Debug)) | (1, _) => tracing::Level::DEBUG,
        _ => tracing::Level::TRACE,
    };
    // Diagnostics go to stderr; stdout carries results (or MCP messages).
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(color)
        .with_max_level(level)
        .try_init();
}

fn local_only(cli: &Cli) -> Option<AppResult<()>> {
    match &cli.command {
        Command::Skills { command } => Some(match command {
            SkillsCommand::List => {
                output::print(&skills::list(), cli.json);
                Ok(())
            }
            SkillsCommand::Install {
                names,
                all,
                agent,
                dir,
            } => {
                let home = std::env::var_os("HOME").map(PathBuf::from);
                skills::agent_dir(agent, dir.as_deref(), home.as_deref())
                    .and_then(|target| skills::install(names, *all, &target))
                    .map(|outcomes| output::print(&outcomes, cli.json))
            }
        }),
        Command::Mcp {
            command: McpCommand::ListTools,
        } => {
            let defs: Vec<serde_json::Value> = scwc_mcp_server::tools::TOOLS
                .iter()
                .map(scwc_mcp_server::tools::definition)
                .collect();
            output::print(&defs, cli.json);
            Some(Ok(()))
        }
        _ => None,
    }
}

/// `--as-agent`, else SCALEWAY_CLIENT_AGENT. The name is checked with the
/// rule of the `agent:<name>` budget scope.
fn explicit_agent(cli: &Cli) -> AppResult<Option<String>> {
    let name = cli.as_agent.clone().or_else(|| {
        std::env::var("SCALEWAY_CLIENT_AGENT")
            .ok()
            .filter(|v| !v.is_empty())
    });
    match name {
        Some(name) if scwc_domain::BudgetScope::agent(&name).is_err() => Err(AppError::usage(
            "--as-agent (or SCALEWAY_CLIENT_AGENT) must be 1 to 63 characters of [A-Za-z0-9._-]",
        )),
        other => Ok(other),
    }
}

fn write_new(path: &std::path::Path, text: &str) -> AppResult<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| AppError::usage(format!("{}: {e}", path.display())))?;
    f.write_all(text.as_bytes())
        .map_err(|e| AppError::failure(format!("{}: {e}", path.display())))
}

async fn run(cli: &Cli, shutdown: CancellationToken) -> AppResult<()> {
    if let Some(done) = local_only(cli) {
        return done;
    }
    // Agent integration needs no configuration and no cloud. It does file
    // and subprocess work, so it runs on a blocking thread.
    if let Command::Agent { command } = &cli.command {
        let (command, json) = (command.clone(), cli.json);
        return tokio::task::spawn_blocking(move || agents::run(&command, json))
            .await
            .map_err(|e| AppError::failure(format!("agent command: {e}")))?;
    }
    if let Command::Supervisor {
        command: SupervisorCommand::Install(args),
    } = &cli.command
    {
        // A local file write: no configuration, no cloud.
        let env = commands::supervisor::InstallEnv::from_process(
            cli.config.as_deref(),
            cli.profile.as_deref(),
        )?;
        let (args, json) = (args.clone(), cli.json);
        let report =
            tokio::task::spawn_blocking(move || commands::supervisor::install(&env, &args))
                .await
                .map_err(|e| AppError::failure(format!("supervisor install: {e}")))??;
        commands::supervisor::print_install(&report, json);
        return Ok(());
    }
    // Arguments are checked before anything is loaded or contacted.
    let agent = explicit_agent(cli)?;
    match &cli.command {
        Command::Service { command } => commands::service::precheck(command)?,
        Command::Resource { command } => commands::resource::precheck(command)?,
        _ => {}
    }
    let config = compose::load_config(cli.config.as_deref())?;
    init_logging(cli.verbose, Some(config.log_level), !cli.no_color);
    let serving = matches!(
        cli.command,
        Command::Mcp {
            command: McpCommand::Serve
        }
    );
    let progress = Arc::new(TerminalProgress::new(cli.json || serving, !cli.no_color));
    let mut runtime = compose::compose(config, progress.clone(), shutdown.clone()).await?;
    if let (Some(agent), false) = (agent, serving) {
        runtime.app = runtime.app.with_actor(agent);
    }
    let result = dispatch(cli, &runtime, progress.clone(), shutdown).await;
    progress.finish();
    runtime.adapter.shutdown().await;
    result
}

async fn dispatch(
    cli: &Cli,
    runtime: &compose::Runtime,
    progress: Arc<TerminalProgress>,
    shutdown: CancellationToken,
) -> AppResult<()> {
    let app: &App = &runtime.app;
    let json = cli.json;
    let profile = cli.profile.as_deref();
    let rid = cli
        .request_id
        .clone()
        .unwrap_or_else(|| format!("cli-{}", uuid::Uuid::new_v4()));
    let show = |progress: &TerminalProgress| progress.finish();
    let ctx = commands::Ctx {
        app,
        json,
        profile,
        rid: &rid,
        progress: &progress,
        shutdown: shutdown.clone(),
    };
    match &cli.command {
        Command::Discover => {
            let report = app.discover(profile).await?;
            show(&progress);
            output::print(&report, json);
        }
        Command::Config {
            command: ConfigCommand::Validate,
        } => {
            output::print(&app.config_summary().await?, json);
        }
        Command::Env { command } => match command {
            EnvCommand::List => output::print(&app.list_environments().await?, json),
            EnvCommand::Show { name } => output::print(&app.get_environment(name).await?, json),
            EnvCommand::Register { manifest } => {
                let parsed = local_config::load_manifest(manifest)?;
                output::print(&app.register_environment(&parsed, &rid).await?, json);
            }
            EnvCommand::Unregister { name } => {
                output::print(&app.unregister_environment(name, &rid).await?, json);
            }
            EnvCommand::Build { name, capture } => {
                let options = capture.then(CaptureOptions::default);
                let result = app.build(name, profile, options, &rid).await?;
                show(&progress);
                output::print(&result, json);
            }
            EnvCommand::Capture {
                name,
                deployment,
                application,
                application_version,
                unprotected,
            } => {
                let result = app
                    .capture(
                        Some(name),
                        deployment.as_deref(),
                        CaptureOptions {
                            application: application.clone(),
                            application_version: application_version.clone(),
                            unprotected: *unprotected,
                            snapshot_name: None,
                        },
                        &rid,
                    )
                    .await?;
                show(&progress);
                output::print(&result, json);
            }
            EnvCommand::Deploy { name, plan } => {
                if *plan {
                    let outcome = app.plan_deployment(name, profile).await?;
                    show(&progress);
                    output::print(&outcome, json);
                } else {
                    let result = app.deploy(name, profile, &rid).await?;
                    show(&progress);
                    if let DeployOutcome::Ready { deployment } = &result.result
                        && !json
                    {
                        eprintln!(
                            "Ready on {}. This runtime bills until it is destroyed.",
                            deployment
                                .deployment
                                .selected_hardware
                                .as_ref()
                                .map(|h| h.as_str())
                                .unwrap_or("-")
                        );
                    }
                    output::print(&result, json);
                }
            }
            EnvCommand::Destroy { name, deployment } => {
                let result = app.destroy(Some(name), deployment.as_deref(), &rid).await?;
                show(&progress);
                output::print(&result, json);
            }
        },
        Command::Artifact { command } => match command {
            ArtifactCommand::List => output::print(&app.list_artifacts().await?, json),
            ArtifactCommand::Show { id } => output::print(&app.get_artifact(id).await?, json),
            ArtifactCommand::Restore { id } => {
                let result = app.restore_volume(profile, id, &rid).await?;
                show(&progress);
                output::print(&result, json);
            }
            ArtifactCommand::Import { snapshot } => {
                output::print(&app.import_artifact(profile, snapshot).await?, json);
            }
            ArtifactCommand::Delete { id, yes } => {
                let result = app.delete_artifact(profile, id, *yes, &rid).await?;
                show(&progress);
                output::print(&result, json);
            }
            ArtifactCommand::Prune { environment } => {
                output::print(&app.plan_prune(environment).await?, json);
            }
            ArtifactCommand::Build {
                service,
                keep_runtime,
                unprotected,
            } => {
                let options = ArtifactBuildOptions {
                    agent: ctx.agent().map(str::to_owned),
                    keep_runtime: *keep_runtime,
                    unprotected: *unprotected,
                };
                let result = app.artifact_build(service, options, &rid).await?;
                show(&progress);
                ctx.billing(if *keep_runtime {
                    "the snapshot bills as storage and the kept build runtime bills until it is destroyed."
                } else {
                    "the snapshot bills as storage until the artifact is deleted."
                });
                output::print(&result, json);
            }
            ArtifactCommand::CaptureService {
                instance,
                unprotected,
            } => {
                let options = ArtifactCaptureOptions {
                    agent: ctx.agent().map(str::to_owned),
                    unprotected: *unprotected,
                };
                let result = app.artifact_capture(instance, options, &rid).await?;
                show(&progress);
                ctx.billing("the snapshot bills as storage until the artifact is deleted.");
                output::print(&result, json);
            }
        },
        Command::Catalog { command } => commands::catalog::run(&ctx, command).await?,
        Command::Inference { command } => commands::inference::run(&ctx, command).await?,
        Command::Anbox { command } => commands::anbox::run(&ctx, command).await?,
        Command::Estimates { init } => {
            let location = app.estimates_location();
            let exists = std::path::Path::new(&location).exists();
            let book = app.estimate_book().await;
            if *init && !exists {
                app.save_estimates(&book).await?;
            }
            output::print(
                &serde_json::json!({
                    "file": location,
                    "exists": exists || *init,
                    "note": "ESTIMATES from earlier runs, excluding tax; not provider-reported billing. \
                             Read before a run and updated after it. Editable.",
                    "estimates": book,
                }),
                ctx.json,
            );
        }
        Command::Service { command } => commands::service::run(&ctx, command).await?,
        Command::Budget { command } => commands::budget::run(&ctx, command).await?,
        Command::Supervisor { command } => commands::supervisor::run(&ctx, command).await?,
        Command::Resource { command } => commands::resource::run(&ctx, command).await?,
        Command::Instance { command } => match command {
            InstanceCommand::List => output::print(&app.list_resources(profile).await?, json),
            InstanceCommand::Status {
                deployment: Some(id),
            } => {
                output::print(&app.get_deployment(id).await?, json);
            }
            InstanceCommand::Status { deployment: None } => {
                output::print(&app.list_deployments().await?, json);
            }
            InstanceCommand::Create(args) => {
                let result =
                    scwc_mcp_server::shared::instance_create(app, profile, &args.spec(), &rid)
                        .await?;
                show(&progress);
                output::print(&result, json);
                if !json {
                    eprintln!(
                        "This instance bills until `scaleway-client env destroy {}`.",
                        args.name
                    );
                }
            }
            InstanceCommand::Exec(args) => {
                let script = match &args.script {
                    Some(path) => Some(secrecy::SecretString::from(
                        tokio::fs::read_to_string(path)
                            .await
                            .map_err(|e| AppError::usage(format!("{}: {e}", path.display())))?,
                    )),
                    None => None,
                };
                let result = app
                    .exec(
                        args.env.as_deref(),
                        args.deployment.as_deref(),
                        ExecRequest {
                            argv: args.command.clone(),
                            script,
                            sudo: args.sudo,
                            timeout_secs: args.timeout,
                        },
                    )
                    .await?;
                show(&progress);
                if json {
                    output::print(&result, true);
                } else {
                    output::guest_streams(&result.stdout, &result.stderr);
                }
                if result.exit_code != 0 {
                    return Err(AppError::failure(format!(
                        "guest command exited with {}",
                        result.exit_code
                    )));
                }
            }
            InstanceCommand::Snapshot {
                env,
                deployment,
                unprotected,
            } => {
                let result = app
                    .capture(
                        env.as_deref(),
                        deployment.as_deref(),
                        CaptureOptions {
                            unprotected: *unprotected,
                            ..CaptureOptions::default()
                        },
                        &rid,
                    )
                    .await?;
                show(&progress);
                output::print(&result, json);
            }
        },
        Command::Cleanup { dry_run } => {
            let result = app.cleanup(profile, *dry_run, &rid).await?;
            show(&progress);
            output::print(&result, json);
            // The report is printed first; the exit code still says that
            // resources may bill or that an operator is needed.
            if !*dry_run && let Some(e) = App::reconcile_error(&result.result) {
                return Err(e);
            }
        }
        Command::Costs { period } => {
            let view = app.costs(profile, period.as_deref()).await?;
            if !json {
                println!(
                    "Three separate figures: provider-reported, ESTIMATE (burn rate), FORECAST."
                );
            }
            output::print(&view, json);
        }
        Command::Optimize(args) => match (&args.apply, args.dry_run) {
            (Some(plan), _) => {
                let result = app
                    .apply_optimization(profile, plan, args.yes, &rid)
                    .await?;
                show(&progress);
                output::print(&result, json);
            }
            (None, true) => output::print(&app.plan_optimization(profile).await?, json),
            (None, false) => {
                return Err(AppError::usage(
                    "use `optimize --dry-run` or `optimize --apply <plan>`",
                ));
            }
        },
        Command::Monitor { watch, interval } => loop {
            let report = app.monitor_once(profile, *interval).await?;
            show(&progress);
            output::print(&report, json);
            if !*watch {
                break;
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(std::time::Duration::from_secs((*interval).max(10))) => {}
            }
        },
        Command::Chat { environment } => {
            chat::run(app, environment, progress.clone(), shutdown).await?;
        }
        Command::Mcp {
            command: McpCommand::Serve,
        } => {
            // The server attributes each call itself: to `--as-agent` when
            // given, else to the MCP client's own name.
            let options = scwc_mcp_server::ServeOptions {
                actor: explicit_agent(cli)?,
                script_dir: Some(local_config::default_state_dir()?.join("instance-scripts")),
            };
            scwc_mcp_server::serve_stdio(app.clone(), options)
                .await
                .map_err(AppError::failure)?;
        }
        Command::Operation { command } => match command {
            OperationCommand::Status { id } => {
                output::print(&app.operation_status(id).await?, json)
            }
            OperationCommand::Cancel { id } => {
                output::print(&app.cancel_operation(id).await?, json)
            }
        },
        Command::State { command } => match command {
            StateCommand::Backup { target } => {
                runtime
                    .store
                    .backup_to(target)
                    .await
                    .map_err(|e| AppError::usage(e.to_string()))?;
                output::print(
                    &serde_json::json!({"backup": target.display().to_string()}),
                    json,
                );
            }
            StateCommand::Export { target } => {
                let text = runtime
                    .store
                    .export_json()
                    .await
                    .map_err(|e| AppError::failure(e.to_string()))?;
                write_new(target, &text)?;
                output::print(
                    &serde_json::json!({"export": target.display().to_string()}),
                    json,
                );
            }
            StateCommand::Import { source } => {
                let text = std::fs::read_to_string(source)
                    .map_err(|e| AppError::usage(format!("{}: {e}", source.display())))?;
                let rows = runtime
                    .store
                    .import_json(&text)
                    .await
                    .map_err(|e| AppError::usage(e.to_string()))?;
                output::print(
                    &serde_json::json!({
                        "imported_rows": rows,
                        "next": "run `scaleway-client cleanup --dry-run` to reconcile against inventory"
                    }),
                    json,
                );
            }
        },
        // Handled before configuration is loaded.
        Command::Skills { .. }
        | Command::Agent { .. }
        | Command::Mcp {
            command: McpCommand::ListTools,
        } => {}
    }
    Ok(())
}

/// A command line clap refused. Under `--json` the error is one JSON
/// document on stdout, like every other error (CLI-03). Help and version
/// are not errors.
fn usage_exit(error: clap::Error) -> ExitCode {
    let wants_json = std::env::args_os()
        .skip(1)
        .take_while(|a| a != "--")
        .any(|a| a == "--json");
    if !error.use_stderr() || !wants_json {
        error.exit();
    }
    let text = error.render().to_string();
    let message = text.trim().strip_prefix("error: ").unwrap_or(text.trim());
    let usage = AppError::usage(message);
    output::print_error(&usage, true);
    ExitCode::from(usage.kind.exit_code())
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return usage_exit(error),
    };
    let shutdown = CancellationToken::new();
    // LIFE-07: SIGINT or SIGTERM cancels new work. Workflows that already
    // mutated reconcile and run bounded cleanup before the process exits.
    let signal_token = shutdown.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let term = signal(SignalKind::terminate());
            match term {
                Ok(mut term) => {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = term.recv() => {}
                    }
                }
                Err(_) => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        eprintln!(
            "Interrupted: cancelling new work; cleanup of anything already created continues."
        );
        signal_token.cancel();
    });
    match run(&cli, shutdown).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            output::print_error(&error, cli.json);
            ExitCode::from(error.kind.exit_code())
        }
    }
}
