//! `service`: estimate, deploy, use, suspend, resume and destroy catalog
//! services (design v2, sections 5 and 6).

use super::{Ctx, read_text};
use crate::output;
use clap::{Args, Subcommand};
use rust_decimal::Decimal;
use scwc_application::error::{AppError, AppResult};
use scwc_application::guest::MAX_LOG_CHUNK_BYTES;
use scwc_application::ports::TunnelSpec;
use scwc_application::service::{DeployServiceOptions, DestroyOptions, InstanceFilter};
use scwc_domain::ServiceState;
use scwc_mcp_server::shared::{self, GuestSpec};
use serde_json::json;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

const STATES: [&str; 9] = [
    "provisioning",
    "initializing",
    "ready",
    "suspending",
    "suspended",
    "resuming",
    "destroying",
    "destroyed",
    "failed",
];

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// List service instances. Read only.
    List {
        /// Only instances of this service.
        #[arg(long)]
        service: Option<String>,
        /// Only instances in this state.
        #[arg(long, value_parser = STATES)]
        state: Option<String>,
        /// Include destroyed instances.
        #[arg(long)]
        all: bool,
    },
    /// ESTIMATE per hardware candidate: availability, rate, cost and the
    /// budget decision a deploy would get. Read only.
    Estimate {
        /// Catalog service: name or name@version.
        reference: String,
        /// Hours to estimate, a decimal number.
        #[arg(long, default_value = "1")]
        hours: Decimal,
    },
    /// BILLABLE. Deploy a service, or return a compatible ready instance.
    /// Budgets are enforced and can refuse.
    Deploy {
        /// Catalog service: name or name@version.
        reference: String,
        /// Lease in seconds. Default: the service's policy.
        #[arg(long)]
        lease_secs: Option<u64>,
        /// Always create a new instance, even if a compatible one is ready.
        #[arg(long)]
        no_reuse: bool,
    },
    /// One instance in detail, or every instance. Read only.
    Status {
        instance: Option<String>,
        /// Record a use of the instance, which postpones idle suspension.
        #[arg(long)]
        touch: bool,
    },
    /// Extend the lease of an instance.
    Renew {
        instance: String,
        /// Lease from now, in seconds. Default: the service's policy.
        #[arg(long)]
        secs: Option<u64>,
    },
    /// Guest write. Run a command or a script on a ready instance.
    /// Example: `service exec <instance> -- uname -a`.
    Exec {
        instance: String,
        #[command(flatten)]
        guest: GuestArgs,
    },
    /// Asynchronous jobs on an instance.
    Job {
        #[command(subcommand)]
        command: JobCommand,
    },
    /// Guest write. Copy a local file to an absolute path on the guest.
    Upload {
        instance: String,
        local: PathBuf,
        remote: String,
        /// Octal file mode on the guest.
        #[arg(long, default_value = "0644")]
        mode: String,
        /// Write the guest file as root.
        #[arg(long)]
        sudo: bool,
    },
    /// Copy a guest file to a new local file. Never overwrites.
    Download {
        instance: String,
        remote: String,
        local: PathBuf,
        /// Read the guest file as root.
        #[arg(long)]
        sudo: bool,
    },
    /// Forward a local port to a port of the instance. Runs in the
    /// foreground until Ctrl-C and prints the local address.
    Tunnel {
        instance: String,
        /// Port on the instance side.
        #[arg(long)]
        remote_port: u16,
        /// Local port on 127.0.0.1. 0 picks a free one.
        #[arg(long, default_value_t = 0)]
        local_port: u16,
        /// Host as seen from the instance.
        #[arg(long, default_value = "127.0.0.1")]
        remote_host: String,
    },
    /// Changes the runtime. Stop mode stops the server (volume and IP
    /// still bill); release mode snapshots and deletes the runtime.
    Suspend {
        instance: String,
        /// Why, for the audit log.
        #[arg(long, default_value = "requested")]
        reason: String,
    },
    /// BILLABLE. Resume a suspended instance. Budgets are enforced and can
    /// refuse.
    Resume { instance: String },
    /// DESTRUCTIVE. Destroy the runtime of an instance. Retained
    /// snapshots are kept unless --delete-retained is given.
    Destroy {
        instance: String,
        /// DESTRUCTIVE for retained data: also delete the snapshots this
        /// instance retained. Never implied.
        #[arg(long)]
        delete_retained: bool,
    },
}

#[derive(Args)]
pub struct GuestArgs {
    /// Run as root with sudo -n.
    #[arg(long)]
    sudo: bool,
    /// Seconds before the command is stopped.
    #[arg(long)]
    timeout: Option<u64>,
    /// Absolute working directory on the guest.
    #[arg(long)]
    cwd: Option<String>,
    /// Environment variable. Not for secrets. Repeatable.
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
    /// Environment variable whose value is a secret REFERENCE
    /// (file:<key> or keyring:<service>/<account>), resolved locally. A
    /// literal secret value is refused. Repeatable.
    #[arg(long = "secret-env", value_name = "KEY=REF")]
    secret_env: Vec<String>,
    /// Local script to run with bash on the guest.
    #[arg(long)]
    script: Option<PathBuf>,
    /// The command and its arguments, after `--`.
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(Subcommand)]
pub enum JobCommand {
    /// Guest write. Start a detached job that survives the SSH session.
    Start {
        instance: String,
        /// Label of the job: 1 to 64 of A-Z a-z 0-9 . _ -
        #[arg(long)]
        name: String,
        /// Install the job as a systemd unit that survives a reboot.
        #[arg(long)]
        persistent: bool,
        #[command(flatten)]
        guest: GuestArgs,
    },
    /// State and exit code of a job. Read only.
    Status { instance: String, job: String },
    /// A bounded part of a job's log. Read only.
    Logs {
        instance: String,
        job: String,
        /// Byte offset to read from. Default: the tail.
        #[arg(long)]
        offset: Option<u64>,
        /// Largest chunk to read.
        #[arg(long)]
        max_bytes: Option<u64>,
        /// Keep printing new output until the job ends.
        #[arg(long)]
        follow: bool,
    },
    /// Guest write. Send TERM, then KILL, to the job's process group.
    Cancel { instance: String, job: String },
    /// Guest write. Remove a finished job's directory (and unit).
    Remove { instance: String, job: String },
    /// Jobs of an instance. Read only.
    List { instance: String },
}

impl GuestArgs {
    fn pairs(&self) -> AppResult<(shared::Pairs, shared::Pairs)> {
        let env = shared::key_values(&self.env, "--env")?;
        let secret_env = shared::key_values(&self.secret_env, "--secret-env")?;
        shared::check_secret_refs(&secret_env)?;
        Ok((env, secret_env))
    }

    async fn spec(&self) -> AppResult<GuestSpec> {
        let (env, secret_env) = self.pairs()?;
        let script = match &self.script {
            Some(path) => Some(read_text(path).await?),
            None => None,
        };
        Ok(GuestSpec {
            argv: self.command.clone(),
            script,
            sudo: self.sudo,
            timeout_secs: self.timeout,
            cwd: self.cwd.clone(),
            env,
            secret_env,
        })
    }
}

/// Argument checks that need no configuration, so that a bad argument is
/// a usage error before anything is loaded or contacted.
pub fn precheck(command: &ServiceCommand) -> AppResult<()> {
    match command {
        ServiceCommand::Exec { guest, .. }
        | ServiceCommand::Job {
            command: JobCommand::Start { guest, .. },
        } => {
            guest.pairs()?;
            if guest.command.is_empty() == guest.script.is_none() {
                return Err(AppError::usage(
                    "give either `-- <command>` or --script <file>, not both and not neither",
                ));
            }
            Ok(())
        }
        ServiceCommand::Upload { mode, .. } => shared::file_mode(mode).map(|_| ()),
        _ => Ok(()),
    }
}

const INSTANCES: [(&str, &str); 8] = [
    ("INSTANCE", "id"),
    ("SERVICE", "service_name"),
    ("VERSION", "service_version"),
    ("STATE", "state"),
    ("HARDWARE", "hardware"),
    ("ZONE", "zone"),
    ("AGENT", "agent"),
    ("LEASE-EXPIRES", "lease_expires_at"),
];

fn state(raw: Option<&str>) -> AppResult<Option<ServiceState>> {
    raw.map(|s| ServiceState::parse(s).ok_or_else(|| AppError::usage("unknown service state")))
        .transpose()
}

pub async fn run(ctx: &Ctx<'_>, command: &ServiceCommand) -> AppResult<()> {
    let (app, json, rid) = (ctx.app, ctx.json, ctx.rid);
    match command {
        ServiceCommand::List {
            service,
            state: wanted,
            all,
        } => {
            let filter = InstanceFilter {
                service: service.clone(),
                agent: None,
                state: state(wanted.as_deref())?,
                include_destroyed: *all,
            };
            output::print_table(&app.service_list(&filter).await?, json, &INSTANCES);
        }
        ServiceCommand::Status {
            instance: None,
            touch,
        } => {
            if *touch {
                return Err(AppError::usage("--touch needs an instance"));
            }
            let list = app.service_list(&InstanceFilter::default()).await?;
            output::print_table(&list, json, &INSTANCES);
        }
        ServiceCommand::Status {
            instance: Some(instance),
            touch,
        } => {
            let status = app.service_status(instance, *touch).await?;
            ctx.done();
            output::print(&status, json);
        }
        ServiceCommand::Estimate { reference, hours } => {
            let estimate = app.service_estimate(reference, *hours, ctx.agent()).await?;
            ctx.done();
            if json {
                output::print(&estimate, true);
            } else {
                println!(
                    "ESTIMATE for {}@{} over {} hour(s). Not a provider-reported cost.",
                    estimate.service, estimate.version, estimate.hours
                );
                output::print_table(
                    &estimate.candidates,
                    false,
                    &[
                        ("#", "order"),
                        ("TYPE", "commercial_type"),
                        ("ZONE", "zone"),
                        ("AVAILABILITY", "availability"),
                        ("RATE/HOUR", "hourly_rate"),
                        ("COMPUTE", "compute_cost"),
                        ("BUDGET", "budget.decision"),
                        ("SKIPPED", "skipped"),
                    ],
                );
                output::print(
                    &json!({
                        "cheapest_allowed": estimate.cheapest_allowed,
                        "residual": estimate.residual_note,
                        "note": estimate.note,
                        "notes": estimate.notes,
                    }),
                    false,
                );
            }
        }
        ServiceCommand::Deploy {
            reference,
            lease_secs,
            no_reuse,
        } => {
            let options = DeployServiceOptions {
                agent: ctx.agent().map(str::to_owned),
                lease_secs: *lease_secs,
                reuse: no_reuse.then_some(false),
            };
            let result = app.service_deploy(reference, options, rid).await?;
            ctx.done();
            let id = &result.result.instance.id;
            ctx.billing(&format!(
                "instance {id} bills until `scaleway-client service destroy {id}`; `service suspend {id}` stops compute, storage and IP may still bill."
            ));
            output::print(&result, json);
        }
        ServiceCommand::Renew { instance, secs } => {
            output::print(&app.service_renew(instance, *secs, rid).await?, json);
        }
        ServiceCommand::Exec { instance, guest } => {
            let request = shared::run_request(app, &guest.spec().await?).await?;
            let result = app.service_execute(instance, &request).await?;
            ctx.done();
            if json {
                output::print(&result, true);
            } else {
                output::guest_streams(&result.result.stdout, &result.result.stderr);
                for warning in &result.result.warnings {
                    eprintln!("warning: {warning}");
                }
            }
            if result.result.exit_code != 0 {
                return Err(AppError::failure(format!(
                    "guest command exited with {}",
                    result.result.exit_code
                )));
            }
        }
        ServiceCommand::Job { command } => job(ctx, command).await?,
        ServiceCommand::Upload {
            instance,
            local,
            remote,
            mode,
            sudo,
        } => {
            let mode = shared::file_mode(mode)?;
            let result = app
                .service_upload(instance, local, remote, mode, *sudo, None, rid)
                .await?;
            ctx.done();
            output::print(&result, json);
        }
        ServiceCommand::Download {
            instance,
            remote,
            local,
            sudo,
        } => {
            let result = app
                .service_download(instance, remote, local, *sudo, None)
                .await?;
            ctx.done();
            output::print(&result, json);
        }
        ServiceCommand::Tunnel {
            instance,
            remote_port,
            local_port,
            remote_host,
        } => {
            let mut spec = TunnelSpec::new(*local_port, *remote_port);
            spec.remote_host = remote_host.clone();
            let mut tunnel = app.service_tunnel(instance, &spec).await?;
            ctx.done();
            let address = format!("127.0.0.1:{}", tunnel.local_port());
            if json {
                output::print(
                    &json!({
                        "instance": instance,
                        "local_address": address,
                        "local_port": tunnel.local_port(),
                        "remote_host": remote_host,
                        "remote_port": remote_port,
                    }),
                    true,
                );
            } else {
                println!("{address}");
                eprintln!(
                    "Forwarding {address} to {remote_host}:{remote_port} on instance {instance}. Ctrl-C closes the tunnel."
                );
            }
            let _ = std::io::stdout().flush();
            let ended = tokio::select! {
                _ = ctx.shutdown.cancelled() => None,
                ended = tunnel.wait() => Some(ended),
            };
            let closed = tunnel.close().await;
            match ended {
                None => closed.map_err(|e| AppError::failure(format!("tunnel: {e}")))?,
                Some(Ok(())) => return Err(AppError::failure("the tunnel ended on its own")),
                Some(Err(e)) => return Err(AppError::failure(format!("tunnel: {e}"))),
            }
        }
        ServiceCommand::Suspend { instance, reason } => {
            let result = app
                .service_suspend(instance, reason, ctx.agent(), rid)
                .await?;
            ctx.done();
            output::print(&result, json);
        }
        ServiceCommand::Resume { instance } => {
            let result = app.service_resume(instance, ctx.agent(), rid).await?;
            ctx.done();
            ctx.billing(&format!(
                "instance {instance} bills again until it is suspended or destroyed."
            ));
            output::print(&result, json);
        }
        ServiceCommand::Destroy {
            instance,
            delete_retained,
        } => {
            let options = DestroyOptions {
                delete_retained: *delete_retained,
            };
            let result = app
                .service_destroy(instance, options, ctx.agent(), rid)
                .await?;
            ctx.done();
            output::print(&result, json);
        }
    }
    Ok(())
}

async fn job(ctx: &Ctx<'_>, command: &JobCommand) -> AppResult<()> {
    let (app, json, rid) = (ctx.app, ctx.json, ctx.rid);
    match command {
        JobCommand::Start {
            instance,
            name,
            persistent,
            guest,
        } => {
            let request = shared::job_request(app, name, *persistent, &guest.spec().await?).await?;
            let result = app.service_job_start(instance, &request, rid).await?;
            ctx.done();
            output::print(&result, json);
        }
        JobCommand::Status { instance, job } => {
            output::print(&app.service_job_status(instance, job).await?, json);
        }
        JobCommand::Logs {
            instance,
            job,
            offset,
            max_bytes,
            follow,
        } => {
            let max = max_bytes.unwrap_or(MAX_LOG_CHUNK_BYTES);
            if !*follow {
                let chunk = app.service_job_logs(instance, job, *offset, max).await?;
                ctx.done();
                if json {
                    output::print(&chunk, true);
                } else {
                    output::guest_streams(&chunk.text, "");
                    if chunk.truncated {
                        eprintln!("more output follows: --offset {}", chunk.next_offset);
                    }
                }
                return Ok(());
            }
            if json {
                return Err(AppError::usage(
                    "--follow streams text; with --json read chunks with --offset <next_offset>",
                ));
            }
            // Poll until the job is terminal and its log is read to the end.
            let mut offset = *offset;
            let mut ended = false;
            loop {
                let chunk = app.service_job_logs(instance, job, offset, max).await?;
                ctx.done();
                print!("{}", chunk.text);
                let _ = std::io::stdout().flush();
                offset = Some(chunk.next_offset);
                if chunk.truncated {
                    continue;
                }
                if ended {
                    break;
                }
                let status = app.service_job_status(instance, job).await?;
                if status.state.is_terminal() {
                    // One more read: output written since the last chunk.
                    ended = true;
                    continue;
                }
                tokio::select! {
                    _ = ctx.shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        }
        JobCommand::Cancel { instance, job } => {
            output::print(&app.service_job_cancel(instance, job, rid).await?, json);
        }
        JobCommand::Remove { instance, job } => {
            output::print(&app.service_job_remove(instance, job, rid).await?, json);
        }
        JobCommand::List { instance } => {
            output::print_table(
                &app.service_job_list(instance).await?,
                json,
                &[
                    ("JOB", "id"),
                    ("NAME", "name"),
                    ("STATE", "last_known_state"),
                    ("PERSISTENT", "persistent"),
                    ("CREATED", "created_at"),
                ],
            );
        }
    }
    Ok(())
}
