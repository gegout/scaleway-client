//! `supervisor`: the budget and lease control loop (design v2, section 7).
//! It is an explicit process. `install` writes a systemd user unit and
//! starts nothing; the owner runs the printed `systemctl` commands.

use super::Ctx;
use crate::output;
use clap::{Args, Subcommand};
use scwc_application::error::{AppError, AppResult};
use serde::Serialize;
use std::path::{Path, PathBuf};

pub const UNIT_NAME: &str = "scaleway-client-supervisor.service";

#[derive(Subcommand, Clone)]
pub enum SupervisorCommand {
    /// Run the supervisor in the foreground until interrupted: reconcile,
    /// recompute usage, evaluate budgets, suspend idle services and
    /// expired leases. It never deletes snapshots or foreign resources.
    Run {
        /// Seconds between ticks.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(10..=86_400))]
        interval: u64,
    },
    /// Run one tick.
    Once {
        /// Evaluate and report what would be done. Makes no mutation.
        #[arg(long)]
        dry_run: bool,
    },
    /// When the supervisor last ran and what it did. Read only.
    Status,
    /// Write the systemd user unit that runs `supervisor run`. Starts
    /// nothing: the `systemctl` commands to run are printed.
    Install(InstallArgs),
}

#[derive(Args, Clone)]
pub struct InstallArgs {
    /// Seconds between ticks.
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(10..=86_400))]
    pub interval: u64,
    /// Print the unit. Writes nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Replace an existing unit that differs.
    #[arg(long)]
    pub force: bool,
}

/// Everything `install` takes from the process environment.
pub struct InstallEnv {
    /// Absolute path of this binary.
    pub binary: PathBuf,
    /// `$XDG_CONFIG_HOME/systemd/user`, else `~/.config/systemd/user`.
    pub unit_dir: PathBuf,
    /// `XDG_STATE_HOME`, when set at install time.
    pub state_home: Option<String>,
    /// `--config`, when given.
    pub config: Option<PathBuf>,
    /// `--profile`, when given.
    pub profile: Option<String>,
}

impl InstallEnv {
    pub fn from_process(config: Option<&Path>, profile: Option<&str>) -> AppResult<Self> {
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let config_home = match var("XDG_CONFIG_HOME") {
            Some(dir) => dir,
            None => var("HOME")
                .ok_or_else(|| {
                    AppError::usage(
                        "HOME is not set, so the systemd user directory cannot be located",
                    )
                })?
                .join(".config"),
        };
        let binary = std::env::current_exe()
            .and_then(std::path::absolute)
            .map_err(|e| AppError::failure(format!("cannot locate this binary: {e}")))?;
        let config = config
            .map(std::path::absolute)
            .transpose()
            .map_err(|e| AppError::usage(format!("--config: {e}")))?;
        Ok(Self {
            binary,
            unit_dir: config_home.join("systemd").join("user"),
            state_home: var("XDG_STATE_HOME").map(|p| p.to_string_lossy().into_owned()),
            config,
            profile: profile.map(str::to_owned),
        })
    }
}

/// A value inside double quotes in a unit file. Characters that systemd
/// would expand or that end the quoting are refused, not escaped.
fn quoted(what: &str, value: &str) -> AppResult<String> {
    let bad = value.is_empty()
        || value
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\\' | '%' | '$'));
    if bad {
        return Err(AppError::usage(format!(
            "{what} contains a character that cannot be written to a systemd unit (control characters, quotes, backslash, % or $)"
        )));
    }
    Ok(format!("\"{value}\""))
}

/// The unit text. A pure function of its inputs.
pub fn unit(env: &InstallEnv, interval: u64) -> AppResult<String> {
    let mut exec = quoted("the binary path", &env.binary.to_string_lossy())?;
    if let Some(config) = &env.config {
        exec.push_str(" --config ");
        exec.push_str(&quoted("--config", &config.to_string_lossy())?);
    }
    if let Some(profile) = &env.profile {
        exec.push_str(" --profile ");
        exec.push_str(&quoted("--profile", profile)?);
    }
    exec.push_str(&format!(" supervisor run --interval {interval}"));
    let environment = match &env.state_home {
        Some(dir) => format!(
            "Environment={}\n",
            quoted("XDG_STATE_HOME", &format!("XDG_STATE_HOME={dir}"))?
        ),
        None => String::new(),
    };
    Ok(format!(
        "# Written by `scaleway-client supervisor install`. Budgets and leases are\n\
         # enforced only while this unit runs.\n\
         [Unit]\n\
         Description=scaleway-client supervisor (budgets, leases, idle suspension)\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         {environment}\
         Restart=on-failure\n\
         RestartSec=30\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    ))
}

#[derive(Debug, Serialize)]
pub struct InstallReport {
    pub unit_path: String,
    /// `dry-run`, `written`, `replaced` or `unchanged`.
    pub action: &'static str,
    pub unit: String,
    /// Commands for the owner to run. This program does not run them.
    pub next: Vec<String>,
    pub note: &'static str,
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> AppError + '_ {
    move |e| AppError::failure(format!("{}: {e}", path.display()))
}

/// Write the unit, or say what would be written. Blocking file work: call
/// it from a blocking thread.
pub fn install(env: &InstallEnv, args: &InstallArgs) -> AppResult<InstallReport> {
    let text = unit(env, args.interval)?;
    let path = env.unit_dir.join(UNIT_NAME);
    let existing = match std::fs::read_to_string(&path) {
        Ok(found) => Some(found),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io(&path)(e)),
    };
    let action = match (&existing, args.dry_run) {
        (_, true) => "dry-run",
        (Some(found), false) if *found == text => "unchanged",
        (Some(_), false) if !args.force => {
            return Err(AppError::usage(format!(
                "{} exists and differs from the unit this command would write; compare it with `supervisor install --dry-run`, then pass --force to replace it",
                path.display()
            )));
        }
        (Some(_), false) => "replaced",
        (None, false) => "written",
    };
    if matches!(action, "written" | "replaced") {
        std::fs::create_dir_all(&env.unit_dir).map_err(io(&env.unit_dir))?;
        let partial = env.unit_dir.join(format!(".{UNIT_NAME}.partial"));
        std::fs::write(&partial, &text).map_err(io(&partial))?;
        std::fs::rename(&partial, &path).map_err(io(&path))?;
    }
    Ok(InstallReport {
        unit_path: path.display().to_string(),
        action,
        unit: text,
        next: vec![
            "systemctl --user daemon-reload".to_owned(),
            format!("systemctl --user enable --now {UNIT_NAME}"),
        ],
        note: "Nothing was started. `loginctl enable-linger` keeps a user unit running after logout.",
    })
}

pub fn print_install(report: &InstallReport, json: bool) {
    if json {
        return output::print(report, true);
    }
    match report.action {
        "dry-run" => {
            print!("{}", report.unit);
            eprintln!("dry run: {} was not written", report.unit_path);
        }
        action => println!("{action}: {}", report.unit_path),
    }
    eprintln!("Run these yourself to load and start it:");
    for command in &report.next {
        eprintln!("  {command}");
    }
    eprintln!("{}", report.note);
}

pub async fn run(ctx: &Ctx<'_>, command: &SupervisorCommand) -> AppResult<()> {
    let (app, json, profile) = (ctx.app, ctx.json, ctx.profile);
    match command {
        SupervisorCommand::Run { interval } => {
            // The loop, its lease and its retry policy are the
            // application's. Each tick is reported on the progress sink.
            if !json {
                eprintln!(
                    "Supervisor running every {interval}s. Budgets and leases are enforced only while it runs. Ctrl-C stops it."
                );
            }
            let summary = app
                .supervisor()
                .run_loop(profile, *interval, &ctx.shutdown)
                .await?;
            ctx.done();
            output::print(&summary, json);
        }
        SupervisorCommand::Once { dry_run } => {
            let report = app.supervisor_tick(profile, *dry_run).await?;
            ctx.done();
            output::print(&report, json);
        }
        SupervisorCommand::Status => output::print(&app.supervisor_status().await?, json),
        // Handled before configuration is loaded.
        SupervisorCommand::Install(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(dir: &Path) -> InstallEnv {
        InstallEnv {
            binary: PathBuf::from("/opt/my tools/scaleway-client"),
            unit_dir: dir.join("systemd/user"),
            state_home: Some("/srv/state".to_owned()),
            config: None,
            profile: None,
        }
    }

    fn args(dry_run: bool, force: bool) -> InstallArgs {
        InstallArgs {
            interval: 120,
            dry_run,
            force,
        }
    }

    #[test]
    fn the_unit_runs_the_absolute_binary_and_passes_the_state_home_through() {
        let dir = tempfile::tempdir().unwrap();
        let text = unit(&env(dir.path()), 120).unwrap();
        assert!(text.contains(
            "ExecStart=\"/opt/my tools/scaleway-client\" supervisor run --interval 120\n"
        ));
        assert!(text.contains("Environment=\"XDG_STATE_HOME=/srv/state\"\n"));
        assert!(text.contains("Restart=on-failure\n"));
        assert!(text.contains("WantedBy=default.target\n"));
        let mut e = env(dir.path());
        e.state_home = None;
        e.config = Some(PathBuf::from("/etc/sc/config.toml"));
        e.profile = Some("work".to_owned());
        let text = unit(&e, 300).unwrap();
        assert!(!text.contains("Environment="));
        assert!(text.contains(
            "\" --config \"/etc/sc/config.toml\" --profile \"work\" supervisor run --interval 300\n"
        ));
        // Nothing systemd would expand is written.
        e.binary = PathBuf::from("/opt/%h/scaleway-client");
        assert!(unit(&e, 300).is_err());
        e.binary = PathBuf::from("/opt/a\nExecStartPre=/bin/x");
        assert!(unit(&e, 300).is_err());
    }

    #[test]
    fn install_is_idempotent_and_never_replaces_a_differing_unit_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let e = env(dir.path());
        let path = e.unit_dir.join(UNIT_NAME);
        assert_eq!(install(&e, &args(true, false)).unwrap().action, "dry-run");
        assert!(!e.unit_dir.exists(), "a dry run writes nothing");
        assert_eq!(install(&e, &args(false, false)).unwrap().action, "written");
        let first = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            install(&e, &args(false, false)).unwrap().action,
            "unchanged"
        );
        std::fs::write(&path, "edited by the owner").unwrap();
        let refused = install(&e, &args(false, false)).unwrap_err();
        assert!(refused.message.contains("--force"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "edited by the owner"
        );
        assert_eq!(install(&e, &args(false, true)).unwrap().action, "replaced");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        let names: Vec<_> = std::fs::read_dir(&e.unit_dir)
            .unwrap()
            .map(|f| f.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "no partial file is left");
    }
}
