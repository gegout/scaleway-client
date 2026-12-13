//! `inference-snap`: build, validate, capture, deploy and destroy
//! inference snap appliances (a Canonical inference snap behind an
//! authenticated proxy, captured as a reusable snapshot).

use super::Ctx;
use crate::output;
use clap::Subcommand;
use scwc_adapters_local::config::load_inference_manifest;
use scwc_application::app_inference::InferenceBuildOptions;
use scwc_application::error::{AppError, AppResult};
use scwc_application::inference_snaps;
use scwc_mcp_server::shared::{self, SnapSpec};
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum InferenceCommand {
    /// Build an appliance from the name of an inference snap (or from a
    /// manifest): provision an instance with the ordered fallback, install
    /// the snap, validate, capture a snapshot, prove it by a restore,
    /// register it and clean up. Creates billed resources.
    Build {
        /// Name of the inference snap, for example `nemotron-3-nano`.
        /// Its ports come from the inference snaps documentation; its
        /// engine and model are read from the installed snap.
        #[arg(conflicts_with = "manifest")]
        snap: Option<String>,
        /// Inference appliance manifest (TOML), instead of a snap name.
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Appliance name. The snap name when absent. With a snap name only.
        #[arg(long, requires = "snap")]
        name: Option<String>,
        /// Zone. The zone of the profile when absent. With a snap name only.
        #[arg(long, requires = "snap")]
        zone: Option<String>,
        /// Instance type; repeat for an ordered fallback list. With a snap
        /// name only.
        #[arg(long = "type", requires = "snap")]
        types: Vec<String>,
        /// Snap channel, for example `beta`. With a snap name only.
        #[arg(long, requires = "snap")]
        channel: Option<String>,
        /// A CPU-only appliance on a plain Ubuntu image. With a snap name only.
        #[arg(long, requires = "snap")]
        cpu: bool,
        /// Serve plain HTTP on port 80 instead of HTTPS on port 443. The
        /// API key then travels unencrypted. With a snap name only.
        #[arg(long, requires = "snap")]
        allow_plain_http: bool,
        /// SSH private key registered in the Scaleway project. With a snap
        /// name only.
        #[arg(long, requires = "snap")]
        ssh_key: Option<PathBuf>,
        /// Validate the manifest and show the plan. Creates nothing.
        #[arg(long)]
        dry_run: bool,
        /// Stop after the build validation and keep the runtime running.
        #[arg(long)]
        no_capture: bool,
        /// Capture without the restore validation. The appliance is then
        /// registered as captured, not validated.
        #[arg(long)]
        skip_restore_validation: bool,
    },
    /// Validate the running runtime of an appliance: guest checks,
    /// external checks and, with --reboot, automatic startup.
    Validate {
        /// Appliance name.
        #[arg(long = "env")]
        env: String,
        #[arg(long)]
        deployment: Option<String>,
        /// Reboot the guest and repeat the checks.
        #[arg(long)]
        reboot: bool,
    },
    /// Capture the validated build runtime as a snapshot, prove it by a
    /// restore, register it and clean up. Creates billed resources.
    Capture {
        #[arg(long = "env")]
        env: String,
        #[arg(long)]
        skip_restore_validation: bool,
    },
    /// Start an instance from a validated appliance snapshot, generate its
    /// API key and print it with the endpoint. Creates billed resources.
    Deploy {
        /// Appliance name, snapshot name or snapshot ID.
        #[arg(long)]
        artifact: String,
        /// Deploy a snapshot whose restore was never validated.
        #[arg(long)]
        allow_unvalidated: bool,
        /// Label of one more, independent instance (1 to 16 lowercase
        /// letters and digits). Each label has its own address and API
        /// key. Without it the single default runtime is used.
        #[arg(long)]
        instance: Option<String>,
        /// Instance type for this instance; repeat for an ordered list.
        /// Replaces the appliance's own hardware list. With --instance only.
        #[arg(long = "type", requires = "instance")]
        types: Vec<String>,
    },
    /// Destroy every runtime of an appliance. The snapshot is kept,
    /// unless --delete-snapshot is given.
    Destroy {
        #[arg(long = "env")]
        env: String,
        /// Also delete the snapshot, permanently, and remove the appliance
        /// from the catalog, so that nothing of it bills any more.
        #[arg(long)]
        delete_snapshot: bool,
    },
    /// List appliances and their validation state. Read only.
    List,
    /// Show one appliance with its snapshot metadata. Read only.
    Show {
        /// Appliance name, snapshot name or snapshot ID.
        reference: String,
        /// Print the endpoint and the generated API key of each running
        /// runtime instead of the record.
        #[arg(long)]
        show_key: bool,
    },
    /// List the inference snaps this build knows by name, with their
    /// documented ports. Read only.
    Snaps,
    /// Expected duration and cost of an operation on an appliance, from
    /// the estimates file. Read only.
    Estimate {
        /// build, deploy, validate, capture or destroy.
        operation: String,
        /// Appliance name, snapshot name or snapshot ID.
        #[arg(long = "env")]
        env: String,
        /// Instance type. The appliance's validated type when absent.
        #[arg(long = "type")]
        hardware: Option<String>,
    },
}

pub async fn run(ctx: &Ctx<'_>, command: &InferenceCommand) -> AppResult<()> {
    let (app, json) = (ctx.app, ctx.json);
    match command {
        InferenceCommand::Build {
            snap,
            manifest,
            name,
            zone,
            types,
            channel,
            cpu,
            allow_plain_http,
            ssh_key,
            dry_run,
            no_capture,
            skip_restore_validation,
        } => {
            let manifest = match (snap, manifest) {
                (None, Some(path)) => load_inference_manifest(path)?,
                (Some(snap), None) => shared::snap_manifest(
                    app,
                    &SnapSpec {
                        snap: snap.clone(),
                        name: name.clone(),
                        zone: zone.clone(),
                        ssh_key: ssh_key.clone(),
                        instance_types: types.clone(),
                        channel: channel.clone(),
                        cpu: *cpu,
                        allow_plain_http: *allow_plain_http,
                    },
                )?,
                _ => {
                    return Err(AppError::usage(
                        "name an inference snap (for example `inference-snap build \
                         nemotron-3-nano`) or give --manifest <file>",
                    ));
                }
            };
            if *dry_run {
                output::print(&app.inference_plan(&manifest).await?, json);
                return Ok(());
            }
            if let Some(estimate) = &app.inference_plan(&manifest).await?.estimate {
                ctx.estimate(estimate);
            }
            let options = InferenceBuildOptions {
                no_capture: *no_capture,
                skip_restore_validation: *skip_restore_validation,
            };
            let result = app.inference_build(&manifest, options, ctx.rid).await;
            ctx.done();
            let result = result?;
            if result.result.remaining.is_empty() {
                ctx.billing("no runtime of this appliance is left; the snapshot bills as storage.");
            } else {
                ctx.billing("a runtime of this appliance is still running and still bills.");
            }
            output::print(&result, json);
        }
        InferenceCommand::Validate {
            env,
            deployment,
            reboot,
        } => {
            if let Ok(estimate) = app.inference_estimate("validate", env, None).await {
                ctx.estimate(&estimate);
            }
            let result = app
                .inference_validate(env, deployment.as_deref(), *reboot, ctx.rid)
                .await;
            ctx.done();
            output::print(&result?, json);
        }
        InferenceCommand::Capture {
            env,
            skip_restore_validation,
        } => {
            if let Ok(estimate) = app.inference_estimate("capture", env, None).await {
                ctx.estimate(&estimate);
            }
            let result = app
                .inference_capture(env, *skip_restore_validation, ctx.rid)
                .await;
            ctx.done();
            let result = result?;
            ctx.billing("the snapshot bills as storage until the artifact is deleted.");
            output::print(&result, json);
        }
        InferenceCommand::Deploy {
            artifact,
            allow_unvalidated,
            instance,
            types,
        } => {
            if let Ok(estimate) = app
                .inference_estimate("deploy", artifact, types.first().map(String::as_str))
                .await
            {
                ctx.estimate(&estimate);
            }
            let result = app
                .inference_deploy_instance(
                    artifact,
                    instance.as_deref(),
                    types,
                    *allow_unvalidated,
                    ctx.rid,
                )
                .await;
            ctx.done();
            let result = result?;
            ctx.billing(&result.result.billing_warning);
            output::print(&result, json);
        }
        InferenceCommand::Destroy {
            env,
            delete_snapshot,
        } => {
            if let Ok(estimate) = app.inference_estimate("destroy", env, None).await {
                ctx.estimate(&estimate);
            }
            let result = app.inference_destroy(env, ctx.rid).await;
            if !*delete_snapshot {
                ctx.done();
                output::print(&result?, json);
                return Ok(());
            }
            let destroyed = match result {
                Ok(destroyed) => destroyed,
                Err(e) => {
                    ctx.done();
                    return Err(e);
                }
            };
            let removed = app
                .inference_remove(env, true, &format!("{}.remove", ctx.rid))
                .await;
            ctx.done();
            output::print(
                &serde_json::json!({"destroyed": destroyed, "removed": removed?}),
                json,
            );
        }
        InferenceCommand::List => {
            let rows: Vec<serde_json::Value> = app
                .inference_list()
                .await?
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "name": r.name,
                        "version": r.version,
                        "state": r.state.as_str(),
                        "snap": r.manifest.inference.snap,
                        "snapshot": r.artifact.as_ref().map(|a| a.snapshot_name.clone()),
                        "model": r.artifact.as_ref().and_then(|a| a.model.clone()),
                        "validated_hardware": r
                            .artifact
                            .as_ref()
                            .map(|a| a.validated_hardware.join(","))
                            .unwrap_or_default(),
                    })
                })
                .collect();
            output::print_table(
                &rows,
                json,
                &[
                    ("NAME", "name"),
                    ("VERSION", "version"),
                    ("STATE", "state"),
                    ("SNAP", "snap"),
                    ("SNAPSHOT", "snapshot"),
                    ("MODEL", "model"),
                    ("VALIDATED ON", "validated_hardware"),
                ],
            );
        }
        InferenceCommand::Show {
            reference,
            show_key,
        } => {
            if *show_key {
                output::print(&app.inference_access(reference).await?, json);
            } else {
                output::print(&app.inference_show(reference).await?, json);
            }
        }
        InferenceCommand::Estimate {
            operation,
            env,
            hardware,
        } => {
            output::print(
                &app.inference_estimate(operation, env, hardware.as_deref())
                    .await?,
                json,
            );
        }
        InferenceCommand::Snaps => {
            let rows: Vec<serde_json::Value> = inference_snaps::SNAPS
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "snap": s.name,
                        "title": s.title,
                        "api_port": s.api_port,
                        "reserved_port": s.reserved_port,
                        "supported": if s.chat { "yes" } else { "no: not a chat model" },
                    })
                })
                .collect();
            output::print_table(
                &rows,
                json,
                &[
                    ("SNAP", "snap"),
                    ("TITLE", "title"),
                    ("API PORT", "api_port"),
                    ("RESERVED", "reserved_port"),
                    ("APPLIANCE", "supported"),
                ],
            );
        }
    }
    Ok(())
}
