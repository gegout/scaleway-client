//! Generic `script` recipe (BUILD-02): run the operator's own script on the
//! guest.
//!
//! The operator names a local script file. The recipe uploads it over the
//! verified guest connection and runs it with `bash`. What the script does
//! is the operator's responsibility; the recipe only guarantees that
//!
//! * the script content travels on standard input, never on a command line;
//! * the guest command itself stays an argument vector;
//! * a non-zero exit code fails the step, so a failed script never yields a
//!   "ready" build (INV-9);
//! * output is redacted, sanitized and bounded like every other recipe.
//!
//! Parameters (`[installer.params]`):
//!
//! | Key | Meaning | Default |
//! |---|---|---|
//! | `script` | Local path of the install script. Required | none |
//! | `validate` | Local path of a script whose exit code 0 means healthy | none |
//! | `timeout_secs` | Longest run of one script, 10..=86400 | `3600` |
//! | `sudo` | `true` runs the scripts with `sudo -n` | `true` |

use crate::common::{Step, bad_value, fail, printable, probe_time, reject_unknown_keys};
use async_trait::async_trait;
use scwc_application::ports::{
    GuestCommand, InstallContext, InstallError, Installer, RecipeDescriptor, StepReport,
};
use scwc_domain::{EndpointDef, FailureClass, HealthCheck, HealthReport};
use secrecy::SecretString;
use std::collections::BTreeMap;

pub const NAME: &str = "script";
pub const VERSION: &str = "1";

const KEYS: [&str; 4] = ["script", "validate", "timeout_secs", "sudo"];
/// Largest script the recipe uploads.
pub const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 3600;
/// Directory on the guest that holds the uploaded scripts.
pub const REMOTE_DIR: &str = "/var/lib/scaleway-client";
const REMOTE_INSTALL: &str = "/var/lib/scaleway-client/install.sh";
const REMOTE_VALIDATE: &str = "/var/lib/scaleway-client/validate.sh";

pub struct Script;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Params {
    script: String,
    validate: Option<String>,
    timeout_secs: u64,
    sudo: bool,
}

fn checked_params(step: &str, raw: &BTreeMap<String, String>) -> Result<Params, InstallError> {
    reject_unknown_keys(step, raw, &KEYS)?;
    let script = raw
        .get("script")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            fail(
                step,
                FailureClass::Configuration,
                "parameter \"script\" is required: the local path of the script to run",
            )
        })?;
    let validate = raw
        .get("validate")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let timeout_secs = match raw.get("timeout_secs") {
        None => DEFAULT_TIMEOUT_SECS,
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if (10..=86_400).contains(&n) => n,
            _ => {
                return Err(bad_value(
                    step,
                    "timeout_secs",
                    v,
                    "a number of seconds from 10 to 86400",
                ));
            }
        },
    };
    let sudo = match raw.get("sudo").map(|s| s.trim()) {
        None | Some("true") => true,
        Some("false") => false,
        Some(v) => return Err(bad_value(step, "sudo", v, "true or false")),
    };
    Ok(Params {
        script,
        validate,
        timeout_secs,
        sudo,
    })
}

/// Read one local script. The content is returned as a secret so that it is
/// never logged.
async fn read_script(step: &str, path: &str) -> Result<SecretString, InstallError> {
    let shown = printable(path);
    let meta = tokio::fs::metadata(path).await.map_err(|e| {
        fail(
            step,
            FailureClass::Configuration,
            format!("script {shown} cannot be read: {e}"),
        )
    })?;
    if !meta.is_file() {
        return Err(fail(
            step,
            FailureClass::Configuration,
            format!("script {shown} is not a regular file"),
        ));
    }
    if meta.len() == 0 || meta.len() > MAX_SCRIPT_BYTES {
        return Err(fail(
            step,
            FailureClass::Configuration,
            format!(
                "script {shown} has {} bytes; it must have 1 to {MAX_SCRIPT_BYTES}",
                meta.len()
            ),
        ));
    }
    let text = tokio::fs::read_to_string(path).await.map_err(|e| {
        fail(
            step,
            FailureClass::Configuration,
            format!("script {shown} cannot be read as UTF-8 text: {e}"),
        )
    })?;
    Ok(SecretString::from(text))
}

fn with_sudo(command: GuestCommand, sudo: bool) -> GuestCommand {
    if sudo { command.sudo() } else { command }
}

/// Upload one script: the content goes through standard input into `tee`.
async fn upload(
    step: &mut Step<'_>,
    content: SecretString,
    remote: &str,
    sudo: bool,
) -> Result<(), InstallError> {
    step.run_ok(with_sudo(
        GuestCommand::new(["mkdir", "-p", "-m", "0700", REMOTE_DIR]),
        sudo,
    ))
    .await?;
    step.run_ok(
        with_sudo(GuestCommand::new(["tee", remote]), sudo)
            .stdin_secret(content)
            .timeout(120),
    )
    .await?;
    step.run_ok(with_sudo(
        GuestCommand::new(["chmod", "0700", remote]),
        sudo,
    ))
    .await?;
    Ok(())
}

#[async_trait]
impl Installer for Script {
    fn descriptor(&self) -> RecipeDescriptor {
        RecipeDescriptor {
            name: NAME.to_owned(),
            version: VERSION.to_owned(),
            supported_os: vec!["any Linux guest with bash".to_owned()],
            supported_architectures: vec!["any".to_owned()],
            requires_root: false,
            secret_refs: Vec::new(),
            network_needs: vec!["whatever the operator's script needs".to_owned()],
            min_disk_gb: 0,
            validation: "the optional `validate` script exits 0; without it the only check is \
                         that the install script exited 0"
                .to_owned(),
            recovery: "the script is run again on every install, so it must be safe to repeat; \
                       a failed script fails the build and the cleanup policy decides"
                .to_owned(),
            // Whether a clone of the result works is up to the script. The
            // capture itself (stop, snapshot) is the standard path.
            capture_supported: true,
            gated_steps: Vec::new(),
        }
    }

    async fn preflight(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = checked_params("preflight", &ctx.params)?;
        // Fail before anything runs on the guest when a file is missing.
        read_script("preflight", &params.script).await?;
        if let Some(v) = &params.validate {
            read_script("preflight", v).await?;
        }
        let mut step = Step::new(ctx, "preflight");
        step.run_ok(GuestCommand::new(["bash", "--version"]).timeout(30))
            .await?;
        if params.sudo {
            step.run_ok(GuestCommand::new(["true"]).sudo().timeout(30))
                .await?;
        }
        Ok(step.finish(false))
    }

    async fn install(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = checked_params("install", &ctx.params)?;
        let content = read_script("install", &params.script).await?;
        let mut step = Step::new(ctx, "install");
        upload(&mut step, content, REMOTE_INSTALL, params.sudo).await?;
        let out = step
            .run_ok(
                with_sudo(GuestCommand::new(["bash", REMOTE_INSTALL]), params.sudo)
                    .timeout(params.timeout_secs),
            )
            .await?;
        for line in out
            .stdout
            .lines()
            .rev()
            .take(10)
            .collect::<Vec<_>>()
            .iter()
            .rev()
        {
            step.note(&format!("script: {line}"));
        }
        Ok(step.finish(true))
    }

    async fn configure(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        checked_params("configure", &ctx.params)?;
        let mut step = Step::new(ctx, "configure");
        step.note("nothing to configure: the install script does all the work");
        Ok(step.finish(false))
    }

    async fn validate(&self, ctx: &InstallContext) -> Result<HealthReport, InstallError> {
        let params = checked_params("validate", &ctx.params)?;
        let mut step = Step::new(ctx, "validate");
        let checked_at = probe_time(&mut step).await?;
        let check = match &params.validate {
            None => HealthCheck {
                name: "install-script".to_owned(),
                ok: true,
                detail: "the install script exited 0; no validate script is configured".to_owned(),
            },
            Some(path) => {
                let content = read_script("validate", path).await?;
                upload(&mut step, content, REMOTE_VALIDATE, params.sudo).await?;
                let out = step
                    .run(
                        with_sudo(GuestCommand::new(["bash", REMOTE_VALIDATE]), params.sudo)
                            .timeout(params.timeout_secs),
                    )
                    .await?;
                HealthCheck {
                    name: "validate-script".to_owned(),
                    ok: out.success(),
                    detail: step.clean(&format!(
                        "exit {}: {}",
                        out.exit_code,
                        out.stdout.lines().last().unwrap_or("")
                    )),
                }
            }
        };
        let _ = step.finish(false);
        Ok(HealthReport {
            checks: vec![check],
            checked_at,
        })
    }

    async fn prepare_capture(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = checked_params("prepare_capture", &ctx.params)?;
        let mut step = Step::new(ctx, "prepare_capture");
        // Flush file system buffers before the volume is snapshotted.
        step.run_ok(with_sudo(GuestCommand::new(["sync"]), params.sudo).timeout(120))
            .await?;
        Ok(step.finish(false))
    }

    async fn restore_finalize(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        checked_params("restore_finalize", &ctx.params)?;
        let mut step = Step::new(ctx, "restore_finalize");
        step.note("nothing to finalize after a restore");
        Ok(step.finish(false))
    }

    async fn discover_endpoints(
        &self,
        _ctx: &InstallContext,
    ) -> Result<Vec<EndpointDef>, InstallError> {
        // Endpoints come from the manifest only.
        Ok(Vec::new())
    }
}
