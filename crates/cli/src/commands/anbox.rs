//! `anbox`: an on-demand ARM64 Android test environment on an Anbox Cloud
//! Appliance. `anbox run my-app.apk` is the whole workflow; the other
//! commands look at it, use it and end it.

use super::Ctx;
use crate::output;
use clap::{Args, Subcommand};
use scwc_application::anbox::{DeviceProfile, profile_from_device};
use scwc_application::app_anbox::{AnboxPrepareOptions, AnboxRunOptions};
use scwc_application::error::{AppError, AppResult};
use scwc_mcp_server::anbox_io::{self, AnboxOverrides};
use std::path::PathBuf;

/// Where and on what the appliance runs. Defaults: the profile's zone, the
/// cheapest ARM64 type with 8 vCPUs and 16 GB, the client's SSH key.
#[derive(Args, Clone, Default)]
pub struct Target {
    /// Configuration file with [settings] and [profile]. Default:
    /// ~/.config/scaleway-client/anbox.toml when it exists.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Zone; repeat for an ordered list of zones to try.
    #[arg(long = "zone")]
    zones: Vec<String>,
    /// ARM64 instance type; repeat for an ordered fallback list. Default:
    /// discovered from the zone's offer, cheapest first.
    #[arg(long = "type")]
    types: Vec<String>,
    /// SSH private key registered in the Scaleway project.
    #[arg(long)]
    ssh_key: Option<PathBuf>,
}

impl Target {
    fn overrides(&self) -> AnboxOverrides {
        AnboxOverrides {
            config: self.config.clone(),
            zones: self.zones.clone(),
            instance_types: self.types.clone(),
            ssh_key: self.ssh_key.clone(),
        }
    }
}

#[derive(Subcommand)]
pub enum AnboxCommand {
    /// Build the reusable appliance once: ARM64 instance, Ubuntu 24.04,
    /// Anbox Cloud Appliance, Android image, validation, snapshot, and a
    /// restore on another instance that proves the snapshot. Creates
    /// billed resources.
    Prepare {
        #[command(flatten)]
        target: Target,
        /// Show the zone, the hardware and the estimate. Creates nothing.
        #[arg(long)]
        dry_run: bool,
        /// Keep the restored instance running as the appliance.
        #[arg(long)]
        keep_runtime: bool,
        /// Do not prove the snapshot by a restore (it stays "captured").
        #[arg(long)]
        skip_restore_validation: bool,
    },
    /// Run an APK: restore or reuse the appliance, check the APK, install
    /// it, launch Android with the device profile and print a browser
    /// link. Prepares the appliance first when none exists. Creates billed
    /// resources.
    Run {
        /// One .apk, several split .apk files, or one .apks/.xapk container.
        #[arg(required = true)]
        apks: Vec<PathBuf>,
        #[command(flatten)]
        target: Target,
        /// Keep the Android instance and its data and replace the APK in
        /// it. Default: a clean application state for every run.
        #[arg(long)]
        keep_state: bool,
        /// Open the link in the local browser.
        #[arg(long)]
        open: bool,
    },
    /// The appliance: artifact, runtime, Android instance, cost so far,
    /// when it will be shut down. Read only.
    Status,
    /// A new browser link to the running Android instance.
    Open {
        /// Open the link in the local browser.
        #[arg(long)]
        browser: bool,
    },
    /// Logcat of the app of the last run.
    Logs {
        /// Another package than the one of the last run.
        #[arg(long)]
        package: Option<String>,
    },
    /// Run an adb command against the Android instance, for example
    /// `anbox adb -- shell pm list packages`. ADB is bridged on the
    /// appliance and never exposed.
    Adb {
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Take a screenshot of the Android instance and download it.
    Screenshot {
        /// Local file. Default: anbox-screenshot.png in the current folder.
        #[arg(long, default_value = "anbox-screenshot.png")]
        output: PathBuf,
    },
    /// Destroy the running appliance (instance, IP, volume). The snapshot
    /// is kept, so the next `anbox run` starts in a few minutes.
    Stop,
    /// Destroy every runtime of the appliance. With --delete-artifact the
    /// snapshot is deleted too, permanently, and nothing bills any more.
    Destroy {
        #[arg(long)]
        delete_artifact: bool,
    },
    /// Show the device profile. With --from-adb, read a profile from a
    /// phone connected to this computer and print it as configuration.
    Profile {
        #[arg(long)]
        config: Option<PathBuf>,
        /// Read `getprop`, `wm size` and `wm density` from a device over
        /// the local adb.
        #[arg(long)]
        from_adb: bool,
        /// Serial of the device, when several are connected.
        #[arg(long, requires = "from_adb")]
        serial: Option<String>,
    },
}

fn open_browser(url: &str) {
    // The URL is one argument of the opener; nothing is passed to a shell.
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_err()
    {
        eprintln!("No local browser could be started ({opener}); open the link yourself.");
    }
}

fn local_adb(serial: Option<&str>, args: &[&str]) -> AppResult<String> {
    let mut command = std::process::Command::new("adb");
    if let Some(serial) = serial {
        command.args(["-s", serial]);
    }
    let out = command
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| AppError::usage(format!("adb could not be run on this computer: {e}")))?;
    if !out.status.success() {
        return Err(AppError::usage(format!(
            "adb {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn profile_toml(profile: &DeviceProfile) -> String {
    let list: Vec<String> = profile
        .unavailable
        .iter()
        .map(|u| format!("    {u:?},"))
        .collect();
    format!(
        "[profile]\nname = {:?}\nreference_device = {:?}\narchitecture = {:?}\nreference_processor = {:?}\n\
         reference_android = {:?}\nimage = {:?}\nnative_width = {}\nnative_height = {}\nnative_density = {}\n\
         stream_width = {}\nstream_height = {}\ndensity = {}\nfps = {}\ncpus = {}\nmemory_gb = {}\ndisk_gb = {}\n\
         unavailable = [\n{}\n]\n",
        profile.name,
        profile.reference_device,
        profile.architecture,
        profile.reference_processor,
        profile.reference_android,
        profile.image,
        profile.native_width,
        profile.native_height,
        profile.native_density,
        profile.stream_width,
        profile.stream_height,
        profile.density,
        profile.fps,
        profile.cpus,
        profile.memory_gb,
        profile.disk_gb,
        list.join("\n"),
    )
}

pub async fn run(ctx: &Ctx<'_>, command: &AnboxCommand) -> AppResult<()> {
    let (app, json) = (ctx.app, ctx.json);
    match command {
        AnboxCommand::Prepare {
            target,
            dry_run,
            keep_runtime,
            skip_restore_validation,
        } => {
            let (profile, settings) = anbox_io::load(&target.overrides())?;
            let plan = app.anbox_plan(&profile, &settings).await?;
            if *dry_run {
                output::print(&plan, json);
                return Ok(());
            }
            ctx.estimate(&plan.estimate);
            let result = app
                .anbox_prepare(
                    &profile,
                    &settings,
                    AnboxPrepareOptions {
                        keep_runtime: *keep_runtime,
                        skip_restore_validation: *skip_restore_validation,
                    },
                    ctx.rid,
                )
                .await;
            ctx.done();
            let result = result?;
            if result.result.runtime.is_some() {
                ctx.billing("the appliance is running and bills until `scaleway-client anbox stop`; the snapshot bills as storage.");
            } else {
                ctx.billing("no runtime is left; the snapshot bills as storage until `scaleway-client anbox destroy --delete-artifact`.");
            }
            output::print(&result, json);
        }
        AnboxCommand::Run {
            apks,
            target,
            keep_state,
            open,
        } => {
            let inputs = apks
                .iter()
                .map(|p| anbox_io::apk_input(p))
                .collect::<AppResult<Vec<_>>>()?;
            let (profile, settings) = anbox_io::load(&target.overrides())?;
            let result = app
                .anbox_run(
                    &inputs,
                    AnboxRunOptions {
                        keep_state: *keep_state,
                    },
                    &profile,
                    &settings,
                    ctx.rid,
                )
                .await;
            ctx.done();
            let result = result?;
            ctx.billing("the appliance is running and bills until `scaleway-client anbox stop`.");
            if let Some(link) = &result.result.link {
                if !json {
                    eprintln!(
                        "Open in a browser (valid {} minutes): {}",
                        link.expires_minutes, link.url
                    );
                }
                if *open {
                    open_browser(&link.url);
                }
            }
            output::print(&result, json);
        }
        AnboxCommand::Status => output::print(&app.anbox_status().await?, json),
        AnboxCommand::Open { browser } => {
            let link = app.anbox_open().await?;
            if *browser {
                open_browser(&link.url);
            }
            output::print(&link, json);
        }
        AnboxCommand::Logs { package } => {
            let out = app.anbox_logs(package.as_deref()).await?;
            if json {
                output::print(&out, json);
            } else {
                print!("{}", out.stdout);
            }
        }
        AnboxCommand::Adb { args } => {
            let out = app.anbox_adb(args).await?;
            if json {
                output::print(&out, json);
            } else {
                print!("{}", out.stdout);
                if !out.stderr.trim().is_empty() {
                    eprintln!("{}", out.stderr.trim());
                }
            }
            if out.exit_code != 0 {
                return Err(AppError::failure(format!(
                    "adb exited with status {}",
                    out.exit_code
                )));
            }
        }
        AnboxCommand::Screenshot { output: file } => {
            let local = std::path::absolute(file)
                .map_err(|e| AppError::usage(format!("{}: {e}", file.display())))?;
            let bytes = app.anbox_screenshot(&local).await?;
            output::print(
                &serde_json::json!({"file": local.display().to_string(), "bytes": bytes}),
                json,
            );
        }
        AnboxCommand::Stop => {
            let result = app.anbox_stop(ctx.rid).await;
            ctx.done();
            output::print(&result?, json);
        }
        AnboxCommand::Destroy { delete_artifact } => {
            let result = app.anbox_destroy(*delete_artifact, ctx.rid).await;
            ctx.done();
            output::print(&result?, json);
        }
        AnboxCommand::Profile {
            config,
            from_adb,
            serial,
        } => {
            let (base, _) = anbox_io::load(&AnboxOverrides {
                config: config.clone(),
                ..AnboxOverrides::default()
            })
            .or_else(|e| {
                // Showing a profile needs no SSH key.
                if config.is_none() {
                    Ok((
                        DeviceProfile::default(),
                        scwc_application::anbox::AnboxSettings::with_ssh_key("unused".to_owned()),
                    ))
                } else {
                    Err(e)
                }
            })?;
            let profile = if *from_adb {
                let serial = serial.as_deref();
                profile_from_device(
                    &base,
                    &local_adb(serial, &["shell", "getprop"])?,
                    &local_adb(serial, &["shell", "wm", "size"])?,
                    &local_adb(serial, &["shell", "wm", "density"])?,
                )?
            } else {
                base
            };
            if json {
                output::print(&profile, json);
            } else {
                if *from_adb {
                    println!(
                        "# Read from the connected device. Put this in ~/.config/scaleway-client/anbox.toml."
                    );
                    println!("# `image` and the resources are not read from a device: check them.");
                }
                print!("{}", profile_toml(&profile));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_printed_profile_parses_back_to_the_same_profile() {
        let profile = DeviceProfile::default();
        let (parsed, _) = anbox_io::parse_config(&profile_toml(&profile), "t").unwrap();
        assert_eq!(parsed, profile);
    }
}
