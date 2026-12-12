//! The application engine (design v2, section 4.2): installs and operates
//! an [`ApplicationDef`] on a guest, with no Rust code per application.
//!
//! Order of installation: recipe, packages, snaps, files, containers,
//! steps, start. Every step is safe to repeat.
//!
//! Rules this module keeps:
//!
//! * The definition is validated again before anything reaches the guest.
//!   Package names, snap names and channels, image references, container
//!   names and port mappings match strict patterns and travel as separate
//!   arguments. They are never spliced into shell text.
//! * The only shell text that runs is the operator's own script content
//!   from the manifest (steps, start, stop, probes). It travels on standard
//!   input.
//! * Plain and secret environment values reach the guest in a 0600 file
//!   (through [`GuestService`]), never on a command line, and never appear
//!   in a result or a log line (INV-5). Secrets are resolved from their
//!   references at run time and are not stored.
//! * Guest output is untrusted data: bounded, sanitized, never followed.

use crate::error::{AppError, AppResult};
use crate::guest::{GuestService, JobId, RunRequest, RunResult};
use crate::ports::*;
use crate::redact::{redact_values, sanitize};
use scwc_domain::*;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const APT_TIMEOUT_SECS: u64 = 1800;
const SNAP_TIMEOUT_SECS: u64 = 1800;
const DOCKER_PULL_TIMEOUT_SECS: u64 = 3600;
const DOCKER_TIMEOUT_SECS: u64 = 300;
const SHORT_TIMEOUT_SECS: u64 = 60;
const PREPARE_TIMEOUT_SECS: u64 = 600;
const PROBE_TIMEOUT_SECS: u64 = 60;
const MAX_MESSAGE_CHARS: usize = 300;

/// What an install did, step by step. No secret values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallReport {
    pub application: String,
    pub version: Version,
    pub steps: Vec<StepReport>,
    /// Endpoints the recipe discovered on the guest, if it has a recipe.
    #[serde(default)]
    pub discovered_endpoints: Vec<EndpointDef>,
}

/// Environment of one application run: plain values and resolved secrets.
struct AppEnv {
    plain: BTreeMap<String, String>,
    secret: BTreeMap<String, SecretString>,
}

impl AppEnv {
    fn apply(&self, mut request: RunRequest) -> RunRequest {
        request.env = self.plain.clone();
        request.secret_env = self.secret.clone();
        request
    }

    fn secrets(&self) -> Vec<&str> {
        self.secret.values().map(|v| v.expose_secret()).collect()
    }
}

#[derive(Clone)]
pub struct AppEngine {
    ports: Ports,
    guest: GuestService,
}

fn bounded(text: &str) -> String {
    sanitize(text).chars().take(MAX_MESSAGE_CHARS).collect()
}

/// The first non-empty line a failed command printed, bounded.
fn said(result: &RunResult) -> String {
    let text = if result.stderr.trim().is_empty() {
        &result.stdout
    } else {
        &result.stderr
    };
    bounded(
        text.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(""),
    )
}

fn step_failed(app: &ApplicationDef, step: &str, result: &RunResult) -> AppError {
    let what = if result.timed_out {
        "timed out".to_owned()
    } else {
        format!("exit code {}", result.exit_code)
    };
    let said = said(result);
    let message = if said.is_empty() {
        format!("application {}: step {step} failed: {what}", app.name)
    } else {
        format!(
            "application {}: step {step} failed: {what}: {said}",
            app.name
        )
    };
    if result.timed_out {
        AppError::from_class(FailureClass::Timeout, message)
    } else {
        AppError::failure(message)
    }
}

fn step_error(app: &ApplicationDef, step: &str, error: AppError) -> AppError {
    let mut error = error;
    error.message = format!(
        "application {}: step {step} failed: {}",
        app.name,
        bounded(&error.message)
    );
    error
}

fn install_error(app: &ApplicationDef, e: InstallError) -> AppError {
    if e.gated {
        // INV-9: a gated step is unsupported. It never fakes a success.
        return AppError::unsupported(format!(
            "application {}: recipe step {} is gated (not verified) and was not run: {}",
            app.name,
            e.step,
            bounded(&e.message)
        ));
    }
    AppError::from_class(
        e.class,
        format!(
            "application {}: step recipe:{} failed: {}",
            app.name,
            e.step,
            bounded(&e.message)
        ),
    )
}

/// A value that becomes one argument of a fixed command. The domain
/// validation already restricts the alphabet; this is the last check
/// before the guest, and it also refuses anything that could be read as an
/// option.
fn argument(app: &ApplicationDef, what: &str, value: &str) -> AppResult<()> {
    let ok = !value.is_empty()
        && !value.starts_with('-')
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | '/' | ':' | '@' | '+' | '=' | '~')
        });
    if ok {
        Ok(())
    } else {
        Err(AppError::usage(format!(
            "application {}: {what} {:?} is not a safe argument",
            app.name,
            bounded(value)
        )))
    }
}

fn parse_mode(app: &ApplicationDef, file: &FileSpec) -> AppResult<u32> {
    u32::from_str_radix(&file.mode, 8)
        .ok()
        .filter(|m| *m <= 0o7777)
        .ok_or_else(|| {
            AppError::usage(format!(
                "application {}: file {} has an invalid mode",
                app.name,
                bounded(&file.dest)
            ))
        })
}

impl AppEngine {
    pub fn new(ports: Ports, guest: GuestService) -> Self {
        Self { ports, guest }
    }

    pub fn from_ports(ports: &Ports) -> Self {
        Self::new(ports.clone(), GuestService::from_ports(ports))
    }

    fn progress(&self, app: &ApplicationDef, message: &str) {
        self.ports.progress.emit(ProgressEvent {
            phase: "application".to_owned(),
            message: sanitize(&format!("{}: {message}", app.name)),
            elapsed_secs: None,
        });
    }

    /// Everything that must hold before a definition touches a guest.
    /// Nothing is sent to the guest when this fails.
    pub fn check(&self, app: &ApplicationDef) -> AppResult<()> {
        app.validate().map_err(|e| AppError::usage(e.to_string()))?;
        if app.has_unresolved_files() {
            return Err(AppError::usage(format!(
                "application {} still refers to local files; register it through the catalog so that their content is embedded",
                app.name
            )));
        }
        let install = &app.install;
        for p in &install.packages {
            argument(app, "package", p)?;
        }
        for s in &install.snaps {
            argument(app, "snap", &s.name)?;
            if let Some(channel) = &s.channel {
                argument(app, "snap channel", channel)?;
            }
        }
        for f in &install.files {
            parse_mode(app, f)?;
        }
        for c in &install.containers {
            argument(app, "container name", &c.name)?;
            argument(app, "container image", &c.image)?;
            argument(app, "container restart policy", &c.restart)?;
            for p in &c.ports {
                argument(app, "container port mapping", p)?;
            }
            for (name, value) in app.env.iter().chain(c.env.iter()) {
                if value.contains(['\n', '\r']) {
                    return Err(AppError::usage(format!(
                        "application {}: environment variable {name} holds a line break, which a container environment file cannot carry",
                        app.name
                    )));
                }
            }
        }
        if let Some(recipe) = &install.recipe
            && self
                .ports
                .installers
                .get(&recipe.name, &recipe.version)
                .is_none()
        {
            return Err(AppError::unsupported(format!(
                "application {}: installer recipe {} version {} is not available",
                app.name, recipe.name, recipe.version
            )));
        }
        Ok(())
    }

    /// Plain values, and secrets resolved from their references. The
    /// references stay in state; the values live only in memory.
    async fn environment(&self, app: &ApplicationDef) -> AppResult<AppEnv> {
        let mut secret = BTreeMap::new();
        for (name, reference) in &app.secret_env {
            let value = self
                .ports
                .credentials
                .resolve(reference)
                .await
                .map_err(|e| {
                    AppError::usage(format!("application {}: secret_env.{name}: {e}", app.name))
                })?;
            secret.insert(name.clone(), value);
        }
        Ok(AppEnv {
            plain: app.env.clone(),
            secret,
        })
    }

    fn recipe(&self, app: &ApplicationDef) -> AppResult<Option<Arc<dyn Installer>>> {
        let Some(recipe) = &app.install.recipe else {
            return Ok(None);
        };
        self.ports
            .installers
            .get(&recipe.name, &recipe.version)
            .map(Some)
            .ok_or_else(|| {
                AppError::unsupported(format!(
                    "application {}: installer recipe {} version {} is not available",
                    app.name, recipe.name, recipe.version
                ))
            })
    }

    /// The context a recipe runs in. Its secrets are the entries of
    /// `secret_env` that the recipe's descriptor names.
    async fn recipe_context(
        &self,
        app: &ApplicationDef,
        installer: &Arc<dyn Installer>,
        target: &GuestTarget,
    ) -> AppResult<InstallContext> {
        let descriptor = installer.descriptor();
        let mut secrets = BTreeMap::new();
        for name in &descriptor.secret_refs {
            let reference = app.secret_env.get(name).ok_or_else(|| {
                AppError::usage(format!(
                    "application {}: recipe {} needs the secret reference {name:?} under [secret_env]",
                    app.name, descriptor.name
                ))
            })?;
            let secret = self
                .ports
                .credentials
                .resolve(reference)
                .await
                .map_err(|e| {
                    AppError::usage(format!("application {}: secret {name:?}: {e}", app.name))
                })?;
            secrets.insert(name.clone(), secret);
        }
        Ok(InstallContext {
            guest: self.ports.guest.clone(),
            target: target.clone(),
            params: app
                .install
                .recipe
                .as_ref()
                .map(|r| r.params.clone())
                .unwrap_or_default(),
            secrets,
            progress: self.ports.progress.clone(),
        })
    }

    /// Run one fixed command as root. `step` names it in errors.
    async fn fixed(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
        step: &str,
        argv: Vec<String>,
        timeout_secs: u64,
    ) -> AppResult<RunResult> {
        let request = RunRequest::argv(argv).sudo(true).timeout(timeout_secs);
        self.guest
            .run(target, &request)
            .await
            .map_err(|e| step_error(app, step, e))
    }

    async fn fixed_ok(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
        step: &str,
        argv: Vec<String>,
        timeout_secs: u64,
    ) -> AppResult<RunResult> {
        let result = self.fixed(app, target, step, argv, timeout_secs).await?;
        if result.exit_code != 0 {
            return Err(step_failed(app, step, &result));
        }
        Ok(result)
    }

    async fn apt_install(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
        step: &str,
        packages: &[String],
    ) -> AppResult<()> {
        let apt = |rest: &[&str]| -> Vec<String> {
            ["env", "DEBIAN_FRONTEND=noninteractive", "apt-get"]
                .iter()
                .chain(rest.iter())
                .map(|s| (*s).to_owned())
                .collect()
        };
        self.fixed_ok(app, target, step, apt(&["update"]), APT_TIMEOUT_SECS)
            .await?;
        let mut argv = apt(&["install", "-y"]);
        argv.extend(packages.iter().cloned());
        self.fixed_ok(app, target, step, argv, APT_TIMEOUT_SECS)
            .await?;
        Ok(())
    }

    /// Run the operator's script from the manifest, on standard input.
    #[allow(clippy::too_many_arguments)]
    async fn script(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
        env: &AppEnv,
        step: &str,
        text: &str,
        sudo: bool,
        timeout_secs: u64,
    ) -> AppResult<RunResult> {
        let request = env.apply(RunRequest::script(text).sudo(sudo).timeout(timeout_secs));
        let secrets = env.secrets();
        self.guest.run(target, &request).await.map_err(|mut e| {
            e.message = redact_values(&e.message, &secrets);
            step_error(app, step, e)
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn script_ok(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
        env: &AppEnv,
        step: &str,
        text: &str,
        sudo: bool,
        timeout_secs: u64,
    ) -> AppResult<()> {
        let result = self
            .script(app, target, env, step, text, sudo, timeout_secs)
            .await?;
        if result.exit_code != 0 {
            return Err(step_failed(app, step, &result));
        }
        Ok(())
    }

    async fn container(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
        env: &AppEnv,
        spec: &ContainerSpec,
    ) -> AppResult<()> {
        let step = format!("container:{}", spec.name);
        let docker = |rest: &[&str]| -> Vec<String> {
            std::iter::once("docker")
                .chain(rest.iter().copied())
                .map(str::to_owned)
                .collect()
        };
        self.fixed_ok(
            app,
            target,
            &step,
            docker(&["pull", &spec.image]),
            DOCKER_PULL_TIMEOUT_SECS,
        )
        .await?;
        // Remove a container of the same name, so that a repeat replaces
        // it. "No such container" is the normal first-run answer.
        let removed = self
            .fixed(
                app,
                target,
                &step,
                docker(&["rm", "-f", &spec.name]),
                DOCKER_TIMEOUT_SECS,
            )
            .await?;
        if removed.exit_code != 0 && !removed.stderr.contains("No such container") {
            return Err(step_failed(app, &step, &removed));
        }

        // The environment travels in a 0600 file, never in the arguments.
        let mut plain = env.plain.clone();
        plain.extend(spec.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        let mut lines: Vec<String> = plain
            .iter()
            .map(|(name, value)| format!("{name}={value}\n"))
            .collect();
        for (name, value) in &env.secret {
            if plain.contains_key(name) {
                continue;
            }
            let value = value.expose_secret();
            if value.contains(['\n', '\r']) {
                return Err(AppError::usage(format!(
                    "application {}: secret {name} holds a line break, which a container environment file cannot carry",
                    app.name
                )));
            }
            lines.push(format!("{name}={value}\n"));
        }
        let env_path = if lines.is_empty() {
            None
        } else {
            let path = format!("/tmp/scwc-container-{}.env", JobId::generate());
            let secrets = env.secrets();
            self.guest
                .upload(
                    target,
                    GuestContent::Bytes(lines.concat().into_bytes()),
                    &path,
                    0o600,
                    true,
                    crate::guest::MAX_ENV_BYTES as u64 * 4,
                )
                .await
                .map_err(|mut e| {
                    e.message = redact_values(&e.message, &secrets);
                    step_error(app, &step, e)
                })?;
            Some(path)
        };

        let mut argv = docker(&[
            "run",
            "-d",
            "--name",
            &spec.name,
            "--restart",
            &spec.restart,
        ]);
        for port in &spec.ports {
            argv.push("-p".to_owned());
            argv.push(port.clone());
        }
        if let Some(path) = &env_path {
            argv.push("--env-file".to_owned());
            argv.push(path.clone());
        }
        if spec.gpus {
            argv.push("--gpus".to_owned());
            argv.push("all".to_owned());
        }
        argv.push(spec.image.clone());
        argv.extend(spec.args.iter().cloned());
        let ran = self
            .fixed(app, target, &step, argv, DOCKER_TIMEOUT_SECS)
            .await;
        // Docker read the file at `run`. It is removed whatever happened.
        if let Some(path) = &env_path {
            let rm = vec![
                "rm".to_owned(),
                "-f".to_owned(),
                "--".to_owned(),
                path.clone(),
            ];
            let gone = matches!(
                self.fixed(app, target, &step, rm, SHORT_TIMEOUT_SECS).await,
                Ok(r) if r.exit_code == 0
            );
            if !gone {
                self.progress(
                    app,
                    &format!("the environment file {path} could not be removed from the guest"),
                );
            }
        }
        let ran = ran?;
        if ran.exit_code != 0 {
            return Err(step_failed(app, &step, &ran));
        }
        Ok(())
    }

    /// Install the application: recipe, packages, snaps, files,
    /// containers, steps, then start. Safe to repeat. The first failing
    /// step ends the install with its name and a bounded message.
    pub async fn install(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
        cancel: &CancellationToken,
    ) -> AppResult<InstallReport> {
        // Validation, secrets and the recipe are settled before the first
        // command reaches the guest.
        self.check(app)?;
        let env = self.environment(app).await?;
        let recipe = self.recipe(app)?;
        let install = &app.install;
        let mut report = InstallReport {
            application: app.name.clone(),
            version: app.version.clone(),
            steps: Vec::new(),
            discovered_endpoints: Vec::new(),
        };
        let cancelled = || {
            if cancel.is_cancelled() {
                Err(AppError::from_class(
                    FailureClass::Cancellation,
                    "cancelled during the application install",
                ))
            } else {
                Ok(())
            }
        };
        let done = |report: &mut InstallReport, step: String, detail: &str| {
            report.steps.push(StepReport {
                step,
                changed: true,
                log: vec![detail.to_owned()],
            });
        };

        // 1. Recipe.
        if let Some(installer) = &recipe {
            cancelled()?;
            let ctx = self.recipe_context(app, installer, target).await?;
            let fail = |e: InstallError| install_error(app, e);
            self.progress(app, "recipe preflight");
            report
                .steps
                .push(installer.preflight(&ctx).await.map_err(fail)?);
            self.progress(app, "recipe install");
            report
                .steps
                .push(installer.install(&ctx).await.map_err(fail)?);
            self.progress(app, "recipe configure");
            report
                .steps
                .push(installer.configure(&ctx).await.map_err(fail)?);
            self.progress(app, "recipe validate");
            let health = installer.validate(&ctx).await.map_err(fail)?;
            if !health.is_healthy() {
                let failed: Vec<String> = health
                    .checks
                    .iter()
                    .filter(|c| !c.ok)
                    .map(|c| format!("{}: {}", c.name, bounded(&c.detail)))
                    .collect();
                return Err(AppError::from_class(
                    FailureClass::Health,
                    format!(
                        "application {}: step recipe:validate failed: {}",
                        app.name,
                        failed.join("; ")
                    ),
                ));
            }
            report.discovered_endpoints = installer.discover_endpoints(&ctx).await.map_err(fail)?;
        }

        // 2. Packages.
        if !install.packages.is_empty() {
            cancelled()?;
            self.progress(app, "packages");
            self.apt_install(app, target, "packages", &install.packages)
                .await?;
            done(
                &mut report,
                "packages".to_owned(),
                &format!("{} installed with apt-get", install.packages.join(", ")),
            );
        }

        // 3. Snaps.
        for snap in &install.snaps {
            cancelled()?;
            let step = format!("snap:{}", snap.name);
            self.progress(app, &step);
            let mut argv = vec!["snap".to_owned(), "install".to_owned(), snap.name.clone()];
            if let Some(channel) = &snap.channel {
                argv.push(format!("--channel={channel}"));
            }
            if snap.classic {
                argv.push("--classic".to_owned());
            }
            self.fixed_ok(app, target, &step, argv, SNAP_TIMEOUT_SECS)
                .await?;
            done(&mut report, step, "installed with snap");
        }

        // 4. Files.
        for file in &install.files {
            cancelled()?;
            let step = format!("file:{}", file.dest);
            self.progress(app, &step);
            let content = file.content.clone().unwrap_or_default();
            let mode = parse_mode(app, file)?;
            if let Some((dir, _)) = file.dest.rsplit_once('/')
                && !dir.is_empty()
            {
                let mkdir = vec![
                    "mkdir".to_owned(),
                    "-p".to_owned(),
                    "--".to_owned(),
                    dir.to_owned(),
                ];
                self.fixed_ok(app, target, &step, mkdir, SHORT_TIMEOUT_SECS)
                    .await?;
            }
            let size = self
                .guest
                .upload(
                    target,
                    GuestContent::Bytes(content.into_bytes()),
                    &file.dest,
                    mode,
                    true,
                    MAX_EMBEDDED_BYTES as u64,
                )
                .await
                .map_err(|e| step_error(app, &step, e))?;
            done(
                &mut report,
                step,
                &format!("{size} bytes written with mode {}", file.mode),
            );
        }

        // 5. Containers. Docker is installed with apt when it is missing.
        if !install.containers.is_empty() {
            cancelled()?;
            let probe = self
                .fixed(
                    app,
                    target,
                    "docker",
                    vec!["docker".to_owned(), "--version".to_owned()],
                    SHORT_TIMEOUT_SECS,
                )
                .await?;
            if probe.exit_code != 0 {
                self.progress(app, "installing docker.io");
                self.apt_install(app, target, "docker", &["docker.io".to_owned()])
                    .await?;
                done(
                    &mut report,
                    "docker".to_owned(),
                    "docker.io installed with apt-get",
                );
            }
        }
        for spec in &install.containers {
            cancelled()?;
            self.progress(app, &format!("container:{}", spec.name));
            self.container(app, target, &env, spec).await?;
            done(
                &mut report,
                format!("container:{}", spec.name),
                &format!("running {}", spec.image),
            );
        }

        // 6. Steps.
        for step in &install.steps {
            cancelled()?;
            let name = format!("step:{}", step.name);
            self.progress(app, &name);
            let text = step.run.as_deref().unwrap_or_default();
            self.script_ok(app, target, &env, &name, text, step.sudo, step.timeout_secs)
                .await?;
            done(&mut report, name, "exit code 0");
        }

        // 7. Start.
        if let Some(start) = &app.start {
            cancelled()?;
            self.progress(app, "start");
            self.script_ok(
                app,
                target,
                &env,
                "start",
                &start.run,
                start.sudo,
                start.timeout_secs,
            )
            .await?;
            done(&mut report, "start".to_owned(), "exit code 0");
        }
        Ok(report)
    }

    /// Run the application's start command. `Ok(false)`: it has none.
    pub async fn start(&self, app: &ApplicationDef, target: &GuestTarget) -> AppResult<bool> {
        let Some(start) = &app.start else {
            return Ok(false);
        };
        self.check(app)?;
        let env = self.environment(app).await?;
        self.script_ok(
            app,
            target,
            &env,
            "start",
            &start.run,
            start.sudo,
            start.timeout_secs,
        )
        .await?;
        Ok(true)
    }

    /// Run the application's stop command. `Ok(false)`: it has none.
    pub async fn stop(&self, app: &ApplicationDef, target: &GuestTarget) -> AppResult<bool> {
        let Some(stop) = &app.stop else {
            return Ok(false);
        };
        self.check(app)?;
        let env = self.environment(app).await?;
        self.script_ok(
            app,
            target,
            &env,
            "stop",
            &stop.run,
            stop.sudo,
            stop.timeout_secs,
        )
        .await?;
        Ok(true)
    }

    async fn check_once(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
        env: &AppEnv,
        check: &HealthCheckDef,
    ) -> HealthCheck {
        let mut seen = match check.kind {
            HealthKind::Tcp => self.guest.probe_tcp(target, check.port.unwrap_or(0)).await,
            HealthKind::Http => {
                self.guest
                    .probe_http(
                        target,
                        check.port.unwrap_or(0),
                        check.http_path(),
                        check.http_status(),
                    )
                    .await
            }
            // A command check sees the application's environment.
            HealthKind::Command => {
                let run = self
                    .script(
                        app,
                        target,
                        env,
                        &format!("health:{}", check.name),
                        check.run.as_deref().unwrap_or_default(),
                        false,
                        PROBE_TIMEOUT_SECS,
                    )
                    .await;
                match run {
                    Ok(r) if r.exit_code == 0 => HealthCheck {
                        name: String::new(),
                        ok: true,
                        detail: "exit code 0".to_owned(),
                    },
                    Ok(r) => {
                        let said = said(&r);
                        let what = if r.timed_out {
                            "timed out".to_owned()
                        } else {
                            format!("exit code {}", r.exit_code)
                        };
                        HealthCheck {
                            name: String::new(),
                            ok: false,
                            detail: if said.is_empty() {
                                what
                            } else {
                                format!("{what}: {said}")
                            },
                        }
                    }
                    Err(e) => HealthCheck {
                        name: String::new(),
                        ok: false,
                        detail: bounded(&e.message),
                    },
                }
            }
        };
        seen.name = check.name.clone();
        seen.detail = bounded(&seen.detail);
        seen
    }

    /// Run every health check of the definition. A failing check is tried
    /// again after `interval_secs`, at most `retries` more times. An
    /// application without checks is reported as such, and counts as
    /// healthy.
    pub async fn health(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
    ) -> AppResult<HealthReport> {
        if app.health.is_empty() {
            return Ok(HealthReport {
                checks: vec![HealthCheck {
                    name: "none".to_owned(),
                    ok: true,
                    detail: "the application defines no health check".to_owned(),
                }],
                checked_at: self.ports.clock.now(),
            });
        }
        self.check(app)?;
        let env = self.environment(app).await?;
        let mut checks = Vec::with_capacity(app.health.len());
        for check in &app.health {
            let mut attempts: u32 = 0;
            let seen = loop {
                attempts += 1;
                let seen = self.check_once(app, target, &env, check).await;
                if seen.ok || attempts > check.retries {
                    break seen;
                }
                self.ports.clock.sleep(check.interval_secs).await;
            };
            let mut seen = seen;
            if attempts > 1 {
                seen.detail = format!("{} (attempt {attempts})", seen.detail);
            }
            checks.push(seen);
        }
        Ok(HealthReport {
            checks,
            checked_at: self.ports.clock.now(),
        })
    }

    /// Run the idle probe. `Ok(None)`: the application has none.
    /// `Ok(Some(true))`: the probe exited 0, the application says it is
    /// idle. An error means the probe could not run, which says nothing
    /// about idleness.
    pub async fn is_idle(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
    ) -> AppResult<Option<bool>> {
        let Some(idle) = &app.idle else {
            return Ok(None);
        };
        self.check(app)?;
        let env = self.environment(app).await?;
        let result = self
            .script(
                app,
                target,
                &env,
                "idle",
                &idle.probe,
                false,
                PROBE_TIMEOUT_SECS,
            )
            .await?;
        if result.timed_out {
            return Err(AppError::from_class(
                FailureClass::Timeout,
                format!("application {}: the idle probe timed out", app.name),
            ));
        }
        Ok(Some(result.exit_code == 0))
    }

    /// The application's endpoints on a public address, plus endpoints a
    /// recipe discovered that the definition does not name.
    pub fn endpoints(
        &self,
        app: &ApplicationDef,
        public_ip: Ipv4Addr,
        discovered: &[EndpointDef],
    ) -> Vec<ServiceEndpoint> {
        let mut out: Vec<ServiceEndpoint> = app
            .endpoints
            .iter()
            .map(|e| ServiceEndpoint {
                name: e.name.clone(),
                url: endpoint_base_url(&e.to_endpoint_def(), public_ip),
                protocol: e.protocol,
            })
            .collect();
        for e in discovered {
            if out.iter().any(|known| known.name == e.name) {
                continue;
            }
            out.push(ServiceEndpoint {
                name: e.name.clone(),
                url: endpoint_base_url(e, public_ip),
                protocol: EndpointProtocol::Http,
            });
        }
        out
    }

    /// Ask the recipe, if any, which endpoints exist on the guest.
    pub async fn discover_endpoints(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
    ) -> AppResult<Vec<EndpointDef>> {
        let Some(installer) = self.recipe(app)? else {
            return Ok(Vec::new());
        };
        let ctx = self.recipe_context(app, &installer, target).await?;
        installer
            .discover_endpoints(&ctx)
            .await
            .map_err(|e| install_error(app, e))
    }

    /// Whether the definition allows capture. Checked before any mutation.
    pub fn capture_supported(&self, app: &ApplicationDef) -> AppResult<()> {
        if app.capture.as_ref().is_some_and(|c| !c.supported) {
            return Err(AppError::unsupported(format!(
                "application {} declares capture.supported = false",
                app.name
            )));
        }
        if let Some(installer) = self.recipe(app)?
            && !installer.descriptor().capture_supported
        {
            return Err(AppError::unsupported(format!(
                "application {}: recipe {} does not support capture",
                app.name,
                installer.descriptor().name
            )));
        }
        Ok(())
    }

    /// Quiesce the guest before a snapshot: the recipe's procedure, then
    /// the definition's `capture.prepare` script.
    pub async fn prepare_capture(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
    ) -> AppResult<Vec<StepReport>> {
        self.check(app)?;
        self.capture_supported(app)?;
        let mut steps = Vec::new();
        if let Some(installer) = self.recipe(app)? {
            let ctx = self.recipe_context(app, &installer, target).await?;
            steps.push(
                installer
                    .prepare_capture(&ctx)
                    .await
                    .map_err(|e| install_error(app, e))?,
            );
        }
        if let Some(prepare) = app.capture.as_ref().and_then(|c| c.prepare.as_ref()) {
            let env = self.environment(app).await?;
            self.script_ok(
                app,
                target,
                &env,
                "capture.prepare",
                prepare,
                true,
                PREPARE_TIMEOUT_SECS,
            )
            .await?;
            steps.push(StepReport {
                step: "capture.prepare".to_owned(),
                changed: true,
                log: vec!["exit code 0".to_owned()],
            });
        }
        Ok(steps)
    }

    /// Finalize a guest that booted from a captured artifact: the recipe's
    /// procedure. `Ok(None)`: the application has no recipe.
    pub async fn restore_finalize(
        &self,
        app: &ApplicationDef,
        target: &GuestTarget,
    ) -> AppResult<Option<StepReport>> {
        let Some(installer) = self.recipe(app)? else {
            return Ok(None);
        };
        let ctx = self.recipe_context(app, &installer, target).await?;
        installer
            .restore_finalize(&ctx)
            .await
            .map(Some)
            .map_err(|e| install_error(app, e))
    }
}
