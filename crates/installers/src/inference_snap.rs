//! Recipe `inference-snap`, version `1` (BUILD-03).
//!
//! Every command and configuration key used here is quoted from the official
//! Canonical inference snaps documentation or the snapd manual. The sources
//! are listed in `docs/installers.md`. What the documentation does not
//! confirm is gated and never guessed (OD-4).
//!
//! This recipe is for builds from a base image. Software inside an existing
//! snapshot is never reinstalled.

use crate::common::{
    EXIT_NOT_FOUND, Step, bad_value, gated, is_channel, is_revision, is_snap_name,
    normalize_channel, parse_gb, parse_port, parse_version, printable, probe_arch, probe_os,
    probe_time, reject_unknown_keys, require_free_disk, require_snapd, snap_installed,
};
use async_trait::async_trait;
use scwc_application::ports::{
    GuestCommand, InstallContext, InstallError, Installer, RecipeDescriptor, StepReport,
};
use scwc_domain::{EndpointDef, FailureClass, HealthCheck, HealthReport, Scheme};
use std::collections::BTreeMap;

pub const NAME: &str = "inference-snap";
/// How often `validate` asks for the model list before it gives up.
pub const READY_ATTEMPTS: u32 = 60;
/// Seconds between two attempts, waited on the guest.
pub const READY_INTERVAL_SECS: u64 = 10;
pub const VERSION: &str = "1";

/// Project default, not a documented figure: the documentation gives no
/// disk requirement. Override with `min_free_disk_gb`.
const DEFAULT_MIN_FREE_DISK_GB: u32 = 20;
/// "Inference snaps use CUDA Toolkit 12.9, so they need NVIDIA driver
/// version 575 or higher" (Install drivers how-to).
pub(crate) const MIN_NVIDIA_DRIVER: u32 = 575;
const INSTALL_TIMEOUT_SECS: u64 = 3600;

const KEYS: [&str; 10] = [
    "snap",
    "channel",
    "revision",
    "gpu",
    "min_free_disk_gb",
    "http_port",
    "http_host",
    "engine",
    "model",
    "auth_proxy",
];

const GATE_ENGINE: &str = "configure.engine";
const GATE_MODEL: &str = "configure.model";
const GATE_AUTH_PROXY: &str = "configure.auth_proxy";
const GATE_HTTP_HOST: &str = "configure.http_host_non_loopback";
const GATE_ENGINE_RESELECT: &str = "restore_finalize.engine_reselect";

const WHY_ENGINE: &str = "selecting an engine with `use-engine` is documented, but the \
     documentation says a confirmation prompt appears and documents no non-interactive option \
     for it; the engine chosen automatically at install is kept";
const WHY_MODEL: &str = "selecting a model with `use-model` appears in one how-to only, with a \
     restart prompt and no documented non-interactive option; the snap's default model is kept";
const WHY_AUTH_PROXY: &str = "the official documentation describes no authentication for the \
     API and no authenticated proxy; no configuration key is invented";
const WHY_HTTP_HOST: &str = "binding the API to a non-loopback address is documented \
     (`http.host=0.0.0.0`) but would expose an unauthenticated API, and the authenticated proxy \
     that must protect it is not documented";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gpu {
    Nvidia,
    None,
}

#[derive(Debug, Clone)]
struct Params {
    snap: String,
    channel: Option<String>,
    revision: Option<String>,
    gpu: Gpu,
    min_free_disk_gb: u32,
    http_port: Option<u16>,
    http_host: Option<String>,
    /// The first gated parameter that was supplied, as (gate, reason).
    gated: Option<(&'static str, &'static str)>,
}

fn is_loopback_literal(value: &str) -> bool {
    value == "127.0.0.1"
}

pub(crate) fn is_ipv4_literal(value: &str) -> bool {
    value.len() <= 15 && value.parse::<std::net::Ipv4Addr>().is_ok()
}

pub(crate) fn is_simple_word(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'-' | b'_'))
}

fn parse_params(step: &str, raw: &BTreeMap<String, String>) -> Result<Params, InstallError> {
    reject_unknown_keys(step, raw, &KEYS)?;
    let get = |key: &str| raw.get(key).map(String::as_str);

    let snap = get("snap").ok_or_else(|| {
        crate::common::fail(
            step,
            FailureClass::Configuration,
            "required parameter snap is missing",
        )
    })?;
    if !is_snap_name(snap) {
        return Err(bad_value(
            step,
            "snap",
            snap,
            "a snap name matching ^[a-z0-9][a-z0-9-]{0,39}$",
        ));
    }
    let channel = get("channel");
    if let Some(c) = channel
        && !is_channel(c)
    {
        return Err(bad_value(
            step,
            "channel",
            c,
            "a channel such as stable or latest/stable",
        ));
    }
    let revision = get("revision");
    if let Some(r) = revision
        && !is_revision(r)
    {
        return Err(bad_value(step, "revision", r, "a positive decimal number"));
    }
    let gpu = match get("gpu") {
        None | Some("nvidia") => Gpu::Nvidia,
        Some("none") => Gpu::None,
        Some(other) => return Err(bad_value(step, "gpu", other, "nvidia or none")),
    };
    let min_free_disk_gb = match get("min_free_disk_gb") {
        None => DEFAULT_MIN_FREE_DISK_GB,
        Some(v) => parse_gb(v)
            .ok_or_else(|| bad_value(step, "min_free_disk_gb", v, "a number from 1 to 9999"))?,
    };
    let http_port = match get("http_port") {
        None => None,
        Some(v) => Some(
            parse_port(v)
                .ok_or_else(|| bad_value(step, "http_port", v, "a port from 1 to 65535"))?,
        ),
    };
    let http_host = get("http_host");
    if let Some(h) = http_host
        && !is_ipv4_literal(h)
    {
        return Err(bad_value(step, "http_host", h, "an IPv4 address"));
    }
    for key in ["engine", "model", "auth_proxy"] {
        if let Some(v) = get(key)
            && !is_simple_word(v)
        {
            return Err(bad_value(
                step,
                key,
                v,
                "a short word of letters, digits, dot, dash or underscore",
            ));
        }
    }

    let gated = if get("engine").is_some() {
        Some((GATE_ENGINE, WHY_ENGINE))
    } else if get("model").is_some() {
        Some((GATE_MODEL, WHY_MODEL))
    } else if get("auth_proxy").is_some() {
        Some((GATE_AUTH_PROXY, WHY_AUTH_PROXY))
    } else if http_host.is_some_and(|h| !is_loopback_literal(h)) {
        Some((GATE_HTTP_HOST, WHY_HTTP_HOST))
    } else {
        None
    };

    Ok(Params {
        snap: snap.to_owned(),
        channel: channel.map(str::to_owned),
        revision: revision.map(str::to_owned),
        gpu,
        min_free_disk_gb,
        http_port,
        http_host: http_host.map(str::to_owned),
        gated,
    })
}

/// Parameters, with a gated error when a gated parameter was supplied.
/// Nothing runs on the guest before this returns.
fn checked_params(step: &str, raw: &BTreeMap<String, String>) -> Result<Params, InstallError> {
    let params = parse_params(step, raw)?;
    if let Some((gate, why)) = params.gated {
        return Err(gated(gate, why));
    }
    Ok(params)
}

// ---------------------------------------------------------------------------
// `<inference-snap> status` parsing
// ---------------------------------------------------------------------------

/// The fields of the documented `status` output that the recipe reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapStatus {
    pub engine: Option<String>,
    pub server: Option<String>,
    pub openai_url: Option<String>,
    pub model: Option<String>,
}

/// Flatten the indented `key: value` status output into dotted keys. This
/// reads the documented example shape only. It is not a YAML parser.
fn flatten_status(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    for line in text.lines().take(200) {
        if line.trim().is_empty() || line.len() > 300 {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let key_ok = !key.is_empty()
            && key.len() <= 40
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if !key_ok {
            continue;
        }
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        let value = value.trim();
        if value.is_empty() {
            stack.push((indent, key.to_owned()));
        } else {
            let mut path: Vec<&str> = stack.iter().map(|(_, k)| k.as_str()).collect();
            path.push(key);
            out.insert(path.join("."), value.to_owned());
        }
    }
    out
}

pub fn parse_status(text: &str) -> SnapStatus {
    let flat = flatten_status(text);
    let word = |key: &str| {
        flat.get(key)
            .filter(|v| is_model_id(v))
            .map(|v| v.to_owned())
    };
    SnapStatus {
        engine: word("engine"),
        server: word("services.server"),
        openai_url: flat.get("entrypoints.openai.url").cloned(),
        model: word("model.name"),
    }
}

/// Model and engine names are data from the guest. Only a plain token is
/// accepted.
pub(crate) fn is_model_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'/'))
}

/// A local API URL as documented: `http://localhost:<port>/<base-path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalUrl {
    pub port: u16,
    /// Starts with `/` or is empty.
    pub base_path: String,
}

impl LocalUrl {
    pub fn render(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port, self.base_path)
    }
}

/// Accept only a plain-HTTP loopback URL. Anything else is not contacted.
pub fn parse_local_url(url: &str) -> Option<LocalUrl> {
    let rest = url.trim().strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let (host, port) = authority.split_once(':')?;
    if host != "127.0.0.1" && host != "localhost" {
        return None;
    }
    let port = parse_port(port)?;
    let path = path.trim_end_matches('/');
    let path_ok = path.len() <= 64
        && !path.contains("//")
        && !path.contains("..")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_'));
    if !path_ok {
        return None;
    }
    Some(LocalUrl {
        port,
        base_path: path.to_owned(),
    })
}

pub(crate) fn first_model_id(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let id = value
        .get("data")?
        .as_array()?
        .first()?
        .get("id")?
        .as_str()?;
    is_model_id(id).then(|| id.to_owned())
}

pub(crate) fn choices_count(body: &str) -> Option<usize> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    Some(value.get("choices")?.as_array()?.len())
}

pub(crate) fn check(name: &str, ok: bool, detail: String) -> HealthCheck {
    HealthCheck {
        name: name.to_owned(),
        ok,
        detail,
    }
}

/// Install the snap, or refresh it to the wanted revision. Shared with the
/// `inference-snap-appliance` recipe. Returns whether anything changed.
pub(crate) async fn install_snap(
    step: &mut Step<'_>,
    snap: &str,
    channel: Option<&str>,
    revision: Option<&str>,
) -> Result<bool, InstallError> {
    let channel = channel.map(str::to_owned);
    let revision = revision.map(str::to_owned);
    let mut flags: Vec<String> = Vec::new();
    if let Some(c) = &channel {
        flags.push(format!("--channel={c}"));
    }
    if let Some(r) = &revision {
        flags.push(format!("--revision={r}"));
    }

    let changed = match snap_installed(step, snap).await? {
        None => {
            let mut argv = vec!["snap".to_owned(), "install".to_owned(), snap.to_owned()];
            argv.extend(flags);
            step.run_ok(GuestCommand::new(argv).sudo().timeout(INSTALL_TIMEOUT_SECS))
                .await?;
            true
        }
        Some(row) => {
            let revision_differs = revision.as_ref().is_some_and(|r| *r != row.revision);
            if revision_differs {
                let mut argv = vec!["snap".to_owned(), "refresh".to_owned(), snap.to_owned()];
                argv.extend(flags);
                step.run_ok(GuestCommand::new(argv).sudo().timeout(INSTALL_TIMEOUT_SECS))
                    .await?;
                true
            } else {
                if let Some(c) = &channel
                    && normalize_channel(c) != normalize_channel(&row.tracking)
                {
                    return Err(step.err(
                        FailureClass::Configuration,
                        &format!(
                            "snap {snap} is already installed and tracks {}, not {c}; this \
                             recipe does not switch the channel of an existing install",
                            row.tracking
                        ),
                    ));
                }
                step.note(&format!(
                    "snap {snap} already installed at revision {}; nothing to install",
                    row.revision
                ));
                false
            }
        }
    };

    if changed {
        let Some(row) = snap_installed(step, snap).await? else {
            return Err(step.err(
                FailureClass::Health,
                &format!("snap {snap} is not installed after the install command"),
            ));
        };
        if let Some(r) = &revision
            && *r != row.revision
        {
            return Err(step.err(
                FailureClass::Health,
                &format!(
                    "snap {snap} is at revision {} after install, expected {r}",
                    row.revision
                ),
            ));
        }
        step.note(&format!(
            "snap {snap} installed: version {}, revision {}, tracking {}",
            row.version, row.revision, row.tracking
        ));
    }
    Ok(changed)
}

// ---------------------------------------------------------------------------
// The recipe
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy)]
pub struct InferenceSnap;

impl InferenceSnap {
    async fn status(step: &mut Step<'_>, snap: &str) -> Result<SnapStatus, InstallError> {
        let out = step
            .run_ok(GuestCommand::new([snap, "status"]).timeout(60))
            .await?;
        Ok(parse_status(&out.stdout))
    }

    async fn check_gpu(step: &mut Step<'_>) -> Result<(), InstallError> {
        let out = step
            .run(
                GuestCommand::new([
                    "nvidia-smi",
                    "--query-gpu=name,driver_version",
                    "--format=csv,noheader",
                ])
                .timeout(60),
            )
            .await?;
        if out.exit_code == EXIT_NOT_FOUND {
            return Err(step.err(
                FailureClass::Contract,
                "GPU status is unknown: nvidia-smi is not available on the guest. Install the \
                 NVIDIA driver in the base image, or set gpu=none for a CPU-only build",
            ));
        }
        if !out.success() {
            return Err(step.command_failed("nvidia-smi", &out));
        }
        let line = out.stdout.lines().next().unwrap_or("").trim().to_owned();
        let driver_major = line
            .rsplit_once(',')
            .and_then(|(_, v)| v.trim().split('.').next())
            .filter(|m| !m.is_empty() && m.len() <= 4 && m.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|m| m.parse::<u32>().ok());
        let Some(major) = driver_major else {
            return Err(step.err(
                FailureClass::Contract,
                "GPU status is unknown: nvidia-smi output has no driver version",
            ));
        };
        if major < MIN_NVIDIA_DRIVER {
            return Err(step.err(
                FailureClass::Configuration,
                &format!(
                    "NVIDIA driver {major} is too old: the documentation requires version \
                     {MIN_NVIDIA_DRIVER} or higher"
                ),
            ));
        }
        step.note(&format!("gpu: NVIDIA present, driver {major}"));
        Ok(())
    }
}

#[async_trait]
impl Installer for InferenceSnap {
    fn descriptor(&self) -> RecipeDescriptor {
        RecipeDescriptor {
            name: NAME.to_owned(),
            version: VERSION.to_owned(),
            supported_os: vec!["ubuntu-24.04-or-newer".to_owned()],
            supported_architectures: vec!["x86_64".to_owned(), "aarch64".to_owned()],
            requires_root: true,
            secret_refs: Vec::new(),
            network_needs: vec![
                "outbound HTTPS from the guest to the Snap Store (snap and engine components)"
                    .to_owned(),
                "the API listens on 127.0.0.1 only; nothing is exposed by this recipe".to_owned(),
            ],
            min_disk_gb: DEFAULT_MIN_FREE_DISK_GB,
            validation: "`<snap> status` reports services.server active and a loopback OpenAI \
                         URL; GET <url>/models returns a model id; POST <url>/chat/completions \
                         returns a choices array"
                .to_owned(),
            recovery: "every step is idempotent and can be run again; a failed install leaves \
                       the guest as it is and the build's cleanup policy decides; nothing is \
                       reinstalled inside an existing snapshot"
                .to_owned(),
            capture_supported: true,
            gated_steps: vec![
                format!("{GATE_ENGINE}: {WHY_ENGINE}"),
                format!("{GATE_MODEL}: {WHY_MODEL}"),
                format!("{GATE_AUTH_PROXY}: {WHY_AUTH_PROXY}"),
                format!("{GATE_HTTP_HOST}: {WHY_HTTP_HOST}"),
                format!(
                    "{GATE_ENGINE_RESELECT}: `use-engine --auto` after a restore on other \
                     hardware prompts for confirmation; it is skipped and the skip is logged"
                ),
            ],
        }
    }

    async fn preflight(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = checked_params("preflight", &ctx.params)?;
        let mut step = Step::new(ctx, "preflight");

        let os = probe_os(&mut step).await?;
        let version = parse_version(&os.version_id);
        if os.id != "ubuntu" || !version.is_some_and(|v| v >= (24, 4)) {
            return Err(step.err(
                FailureClass::Configuration,
                &format!(
                    "unsupported operating system {} {}: the documentation supports Ubuntu \
                     24.04 LTS and says older Ubuntu versions are not supported",
                    os.id, os.version_id
                ),
            ));
        }
        step.note(&format!("os: {} {}", os.id, os.version_id));

        let arch = probe_arch(&mut step).await?;
        if arch != "x86_64" && arch != "aarch64" {
            return Err(step.err(
                FailureClass::Configuration,
                &format!(
                    "unsupported architecture {arch}: inference snaps are published for amd64 \
                     and arm64"
                ),
            ));
        }
        step.note(&format!("arch: {arch}"));

        require_free_disk(&mut step, "/", params.min_free_disk_gb).await?;
        require_snapd(&mut step).await?;

        match params.gpu {
            Gpu::Nvidia => Self::check_gpu(&mut step).await?,
            Gpu::None => step.note("gpu: not required (gpu=none), not probed"),
        }
        Ok(step.finish(false))
    }

    async fn install(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = checked_params("install", &ctx.params)?;
        let mut step = Step::new(ctx, "install");
        let snap = params.snap.as_str();

        let changed = install_snap(
            &mut step,
            snap,
            params.channel.as_deref(),
            params.revision.as_deref(),
        )
        .await?;
        Ok(step.finish(changed))
    }

    async fn configure(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = checked_params("configure", &ctx.params)?;
        let mut step = Step::new(ctx, "configure");
        let snap = params.snap.as_str();

        let mut wanted: Vec<(&str, String)> = Vec::new();
        if let Some(port) = params.http_port {
            wanted.push(("http.port", port.to_string()));
        }
        if let Some(host) = &params.http_host {
            wanted.push(("http.host", host.clone()));
        }
        if wanted.is_empty() {
            step.note(
                "no documented configuration was requested; the engine selected automatically \
                 at install and the snap defaults are kept; no command was run",
            );
            return Ok(step.finish(false));
        }

        let mut changed = false;
        for (key, value) in &wanted {
            let current = step
                .run_ok(GuestCommand::new([snap, "get", key]).timeout(60))
                .await?;
            if current.stdout.trim() == value {
                step.note(&format!("{key} is already {value}"));
                continue;
            }
            step.run_ok(
                GuestCommand::new([snap.to_owned(), "set".to_owned(), format!("{key}={value}")])
                    .sudo()
                    .timeout(120),
            )
            .await?;
            changed = true;
        }
        if changed {
            // "You'll need to restart the server to apply the changes".
            step.run_ok(
                GuestCommand::new(["snap", "restart", snap])
                    .sudo()
                    .timeout(300),
            )
            .await?;
            for (key, value) in &wanted {
                let now = step
                    .run_ok(GuestCommand::new([snap, "get", key]).timeout(60))
                    .await?;
                if now.stdout.trim() != value {
                    return Err(step.err(
                        FailureClass::Health,
                        &format!("{key} is not {value} after set and restart"),
                    ));
                }
            }
        }
        Ok(step.finish(changed))
    }

    async fn validate(&self, ctx: &InstallContext) -> Result<HealthReport, InstallError> {
        let params = checked_params("validate", &ctx.params)?;
        let mut step = Step::new(ctx, "validate");
        let snap = params.snap.as_str();
        let checked_at = probe_time(&mut step).await?;
        let mut checks = Vec::new();

        let status = Self::status(&mut step, snap).await?;
        let engine = status
            .engine
            .clone()
            .unwrap_or_else(|| "unknown".to_owned());
        let server = status
            .server
            .clone()
            .unwrap_or_else(|| "unknown".to_owned());
        checks.push(check(
            "service",
            status.server.as_deref() == Some("active"),
            format!(
                "services.server: {server}; engine: {engine} (engine name is recorded, not judged)"
            ),
        ));

        let local = status.openai_url.as_deref().and_then(parse_local_url);
        let Some(local) = local else {
            let detail = match &status.openai_url {
                None => "status reports no openai entrypoint; no request was sent".to_owned(),
                Some(u) => format!(
                    "status reports an endpoint that is not a plain loopback URL ({}); it was \
                     not contacted",
                    printable(u)
                ),
            };
            checks.push(check("endpoint", false, detail));
            return Ok(HealthReport { checks, checked_at });
        };
        let url = local.render();
        checks.push(check("endpoint", true, format!("openai endpoint: {url}")));

        // Observed live (L4, gemma3): right after `snap install` the server
        // answers before the model is loaded, and `/models` has no model id
        // yet. Wait for it, within a bound, instead of failing at once.
        let mut attempt = 0;
        let models = loop {
            attempt += 1;
            let models = step
                .run(
                    GuestCommand::new([
                        "curl".to_owned(),
                        "--silent".to_owned(),
                        "--show-error".to_owned(),
                        "--max-time".to_owned(),
                        "30".to_owned(),
                        format!("{url}/models"),
                    ])
                    .machine_output()
                    .timeout(60),
                )
                .await?;
            let ready = models.success() && first_model_id(&models.stdout).is_some();
            if ready || models.exit_code == EXIT_NOT_FOUND || attempt >= READY_ATTEMPTS {
                break models;
            }
            // The wait happens on the guest; a failed `sleep` only makes the
            // next attempt come sooner.
            let _ = step
                .run(
                    GuestCommand::new(["sleep".to_owned(), READY_INTERVAL_SECS.to_string()])
                        .timeout(READY_INTERVAL_SECS + 30),
                )
                .await;
        };
        if attempt > 1 {
            step.note(&format!("models endpoint polled {attempt} times"));
        }
        if models.exit_code == EXIT_NOT_FOUND {
            checks.push(check(
                "models",
                false,
                "curl is not available on the guest; the local request could not be sent"
                    .to_owned(),
            ));
            return Ok(HealthReport { checks, checked_at });
        }
        let model_id = if models.success() {
            first_model_id(&models.stdout)
        } else {
            None
        };
        let Some(model_id) = model_id else {
            checks.push(check(
                "models",
                false,
                format!(
                    "GET {url}/models returned no usable model id after {attempt} attempts (curl exit {})",
                    models.exit_code
                ),
            ));
            return Ok(HealthReport { checks, checked_at });
        };
        let status_model = status.model.clone().unwrap_or_else(|| "unknown".to_owned());
        checks.push(check(
            "models",
            true,
            format!("model id: {model_id}; status model name: {status_model}; endpoint: {url}"),
        ));

        let body = serde_json::json!({
            "model": model_id,
            "messages": [{"role": "user", "content": "Hi there!"}],
            "max_tokens": 16,
            "temperature": 0.7,
        })
        .to_string();
        let chat = step
            .run(
                GuestCommand::new([
                    "curl".to_owned(),
                    "--silent".to_owned(),
                    "--show-error".to_owned(),
                    "--max-time".to_owned(),
                    "120".to_owned(),
                    format!("{url}/chat/completions"),
                    "-H".to_owned(),
                    "Content-Type: application/json".to_owned(),
                    "-d".to_owned(),
                    body,
                ])
                .machine_output()
                .timeout(150),
            )
            .await?;
        let choices = if chat.success() {
            choices_count(&chat.stdout)
        } else {
            None
        };
        checks.push(match choices {
            Some(n) if n > 0 => check(
                "inference",
                true,
                format!(
                    "chat completion returned {n} choice(s); model id: {model_id}; endpoint: {url}"
                ),
            ),
            _ => check(
                "inference",
                false,
                format!(
                    "POST {url}/chat/completions returned no choices (curl exit {})",
                    chat.exit_code
                ),
            ),
        });
        Ok(HealthReport { checks, checked_at })
    }

    async fn prepare_capture(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = checked_params("prepare_capture", &ctx.params)?;
        let mut step = Step::new(ctx, "prepare_capture");
        let snap = params.snap.as_str();

        // Documented: "To stop and disable the service".
        step.run_ok(
            GuestCommand::new(["snap", "stop", "--disable", snap])
                .sudo()
                .timeout(300),
        )
        .await?;
        // cloud-init reference: "Best practice when cloning a golden image".
        step.run_ok(
            GuestCommand::new(["cloud-init", "clean", "--logs", "--machine-id"])
                .sudo()
                .timeout(120),
        )
        .await?;
        step.run_ok(GuestCommand::new(["sync"]).timeout(300))
            .await?;
        step.note(
            "service stopped and disabled; machine-id and cloud-init state reset by cloud-init \
             clean; storage flushed",
        );
        step.note(
            "not changed: snapd's own device identity. No supported procedure for it was found \
             in the documentation, so clones share it",
        );
        Ok(step.finish(true))
    }

    async fn restore_finalize(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = checked_params("restore_finalize", &ctx.params)?;
        let mut step = Step::new(ctx, "restore_finalize");
        let snap = params.snap.as_str();

        step.run_ok(
            GuestCommand::new(["snap", "start", "--enable", snap])
                .sudo()
                .timeout(300),
        )
        .await?;
        step.note(&format!(
            "{GATE_ENGINE_RESELECT}: skipped. `use-engine --auto` is the documented way to \
             re-select an engine on new hardware, but it prompts for confirmation. The engine \
             chosen at build time is kept; restore on the same hardware type"
        ));
        Ok(step.finish(true))
    }

    async fn discover_endpoints(
        &self,
        ctx: &InstallContext,
    ) -> Result<Vec<EndpointDef>, InstallError> {
        let params = checked_params("discover_endpoints", &ctx.params)?;
        let mut step = Step::new(ctx, "discover_endpoints");
        let status = Self::status(&mut step, &params.snap).await?;
        let endpoints = status
            .openai_url
            .as_deref()
            .and_then(parse_local_url)
            .map(|local| EndpointDef {
                name: "openai".to_owned(),
                scheme: Scheme::Http,
                port: local.port,
                base_path: if local.base_path.is_empty() {
                    "/".to_owned()
                } else {
                    local.base_path
                },
            })
            .into_iter()
            .collect();
        Ok(endpoints)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "engine: nvidia-gpu\nservices:\n    server: active\n    server-webui: active\nentrypoints:\n    openai:\n        url: http://127.0.0.1:8336/v1\n    webui:\n        url: http://127.0.0.1:8337\nmodel:\n    name: gemma4-e4b\n";

    #[test]
    fn documented_status_example_is_parsed() {
        let s = parse_status(STATUS);
        assert_eq!(s.engine.as_deref(), Some("nvidia-gpu"));
        assert_eq!(s.server.as_deref(), Some("active"));
        assert_eq!(s.openai_url.as_deref(), Some("http://127.0.0.1:8336/v1"));
        assert_eq!(s.model.as_deref(), Some("gemma4-e4b"));
    }

    #[test]
    fn only_loopback_http_urls_are_accepted() {
        let u = parse_local_url("http://127.0.0.1:8336/v1").unwrap();
        assert_eq!(u.port, 8336);
        assert_eq!(u.base_path, "/v1");
        assert_eq!(u.render(), "http://127.0.0.1:8336/v1");
        assert!(parse_local_url("http://localhost:8326/v3").is_some());
        assert!(parse_local_url("http://203.0.113.9:80/v1").is_none());
        assert!(parse_local_url("https://127.0.0.1:8336/v1").is_none());
        assert!(parse_local_url("http://127.0.0.1:8336/v1?x=$(reboot)").is_none());
        assert!(parse_local_url("http://127.0.0.1@evil.example:80/v1").is_none());
        assert!(parse_local_url("http://127.0.0.1:8336/../etc").is_none());
    }

    #[test]
    fn model_id_comes_from_the_documented_field() {
        let body = r#"{"object":"list","data":[{"id":"gemma4-e4b","object":"model"}]}"#;
        assert_eq!(first_model_id(body).as_deref(), Some("gemma4-e4b"));
        assert!(first_model_id(r#"{"data":[{"id":"x y; reboot"}]}"#).is_none());
        assert!(first_model_id("not json").is_none());
        assert_eq!(choices_count(r#"{"choices":[{}]}"#), Some(1));
    }
}
