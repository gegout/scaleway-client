//! Recipe `inference-snap-appliance`: versions `1` (HTTP, port 80),
//! `1-tls-selfsigned` (HTTPS, port 443, certificate generated on the guest)
//! and `1-tls` (HTTPS, port 443, certificate supplied by reference).
//!
//! It turns a guest into a remote inference appliance:
//!
//! ```text
//! client -> nginx  <listen_address>:<public_port>  (Bearer key, no buffering)
//!             -> inference snap  127.0.0.1:<backend_port>
//!        second port of the snap 127.0.0.1:<management_port>  (local only)
//! ```
//!
//! Sources are listed in `docs/installers.md` section 2b. Commands the
//! official reference does not list (`use-model`, `--assume-yes`) are
//! discovered from the snap's own `--help` at run time. When one is absent
//! the step fails with class `Contract`; nothing is guessed and no command
//! that could prompt is run.
//!
//! The API key is never part of a snapshot: `prepare_capture` replaces it
//! with a placeholder and `restore_finalize` injects it again.
//!
//! The whole recipe has run against the fake guest only.

use crate::common::{
    EXIT_NOT_FOUND, Step, bad_value, fail, is_channel, is_revision, is_snap_name, parse_gb,
    parse_port, parse_version, printable, probe_arch, probe_os, probe_time, reject_unknown_keys,
    require_free_disk, require_snapd, snap_installed,
};
use crate::inference_snap::{
    MIN_NVIDIA_DRIVER, SnapStatus, check, choices_count, install_snap, is_ipv4_literal,
    is_model_id, is_simple_word, parse_local_url, parse_status,
};
use async_trait::async_trait;
use scwc_application::ports::{
    GuestCommand, GuestContent, GuestOutput, InstallContext, InstallError, Installer,
    RecipeDescriptor, StepReport,
};
use scwc_domain::{EndpointDef, FailureClass, HealthCheck, HealthReport, Scheme};
use secrecy::{ExposeSecret, SecretString};
use std::collections::BTreeMap;

pub const NAME: &str = "inference-snap-appliance";
pub const VERSION: &str = "1";
pub const VERSION_TLS: &str = "1-tls";
pub const VERSION_TLS_SELF_SIGNED: &str = "1-tls-selfsigned";

/// Secret reference names.
pub const SECRET_API_KEY: &str = "api_key";
pub const SECRET_TLS_CERTIFICATE: &str = "tls_certificate";
pub const SECRET_TLS_PRIVATE_KEY: &str = "tls_private_key";

/// Files on the guest.
pub const CONFIG_DIR: &str = "/etc/scaleway-client/inference";
pub const AUTH_FILE: &str = "/etc/scaleway-client/inference/auth.conf";
pub const TLS_CERT_FILE: &str = "/etc/scaleway-client/inference/tls.crt";
pub const TLS_KEY_FILE: &str = "/etc/scaleway-client/inference/tls.key";
pub const TLS_REQUEST_FILE: &str = "/etc/scaleway-client/inference/tls-request.cnf";
pub const NGINX_CONF: &str = "/etc/nginx/conf.d/scaleway-client-inference.conf";
pub const NGINX_DEFAULT_SITE: &str = "/etc/nginx/sites-enabled/default";
pub const SNAPS_DIR: &str = "/var/lib/snapd/snaps";

/// Content of `auth.conf` in a sealed image: no key, so every request is
/// answered 401.
pub const SEALED_AUTH: &str = "# sealed: no API key is installed; every request is rejected\n";

/// Seconds between two attempts of a readiness poll, waited on the guest.
pub const POLL_INTERVAL_SECS: u64 = 10;

/// Names of the health checks, in report order.
pub mod checks {
    pub const GPU: &str = "gpu";
    pub const ENGINE: &str = "engine";
    pub const MODEL_LOCAL: &str = "model_local";
    pub const WEIGHTS_ON_BOOT_VOLUME: &str = "weights_on_boot_volume";
    pub const SERVICE: &str = "service";
    pub const PORTS_LOCAL_ONLY: &str = "ports_local_only";
    pub const FIREWALL: &str = "firewall";
    pub const UNAUTHORIZED_REJECTED: &str = "unauthorized_rejected";
    pub const MODELS: &str = "models";
    pub const INFERENCE: &str = "inference";
    pub const STREAMING: &str = "streaming";
    pub const AUTOSTART_ENABLED: &str = "autostart_enabled";

    /// Every check of a report, in order.
    pub const ALL: [&str; 12] = [
        GPU,
        ENGINE,
        MODEL_LOCAL,
        WEIGHTS_ON_BOOT_VOLUME,
        SERVICE,
        PORTS_LOCAL_ONLY,
        FIREWALL,
        UNAUTHORIZED_REJECTED,
        MODELS,
        INFERENCE,
        STREAMING,
        AUTOSTART_ENABLED,
    ];
}

/// Keys of the map returned by `facts`.
pub mod fact {
    pub const OS: &str = "os";
    pub const OS_VERSION: &str = "os_version";
    pub const KERNEL: &str = "kernel";
    pub const ARCHITECTURE: &str = "architecture";
    pub const GPU_NAME: &str = "gpu_name";
    pub const NVIDIA_DRIVER: &str = "nvidia_driver";
    pub const SNAP: &str = "snap";
    pub const SNAP_VERSION: &str = "snap_version";
    pub const SNAP_REVISION: &str = "snap_revision";
    pub const SNAP_CHANNEL: &str = "snap_channel";
    pub const ENGINE: &str = "engine";
    pub const MODEL: &str = "model";
    pub const WEIGHTS_FINGERPRINT: &str = "weights_fingerprint";
    pub const MODEL_CHECKSUM: &str = "model_checksum";
    pub const BOOT_ID: &str = "boot_id";
    /// Loopback port of the snap's API, as the appliance uses it.
    pub const BACKEND_PORT: &str = "backend_port";
    /// SHA-256 of the DER certificate the proxy serves, in hex.
    pub const TLS_CERTIFICATE_SHA256: &str = "tls_certificate_sha256";
    /// The PEM certificate the proxy serves. It is public data: the
    /// private key is never read.
    pub const TLS_CERTIFICATE_PEM: &str = "tls_certificate_pem";
}

/// Project default, not a documented figure. Model weights are tens of GiB.
const DEFAULT_MIN_FREE_DISK_GB: u32 = 40;
const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 1200;
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 3600;
/// `use-engine` and `use-model` download engine and model components.
const SELECT_TIMEOUT_SECS: u64 = 5400;
/// A fixed value that is not a valid key: it is shorter than the minimum.
const WRONG_KEY: &str = "scwc-wrong-key";

const KEYS: [&str; 17] = [
    "snap",
    "channel",
    "revision",
    "gpu",
    "nvidia_userspace",
    "engine",
    "model",
    "backend_port",
    "management_port",
    "public_port",
    "listen_address",
    "firewall",
    "ssh_port",
    "startup_timeout_secs",
    "request_timeout_secs",
    "min_free_disk_gb",
    "reselect_engine",
];

/// Fixed program run on the guest by `facts`. Its only argument is the snap
/// name. It prints one JSON object: the number of `<snap>_*` and `<snap>+*`
/// regular files in the snap directory, the SHA-256 of their sorted
/// "name size" listing, and the SHA-256 of the largest of them.
pub const WEIGHTS_PROBE: &str = r#"import hashlib, json, os, sys
snap = sys.argv[1]
root = "/var/lib/snapd/snaps"
files = []
for name in sorted(os.listdir(root)):
    if not name.startswith(snap) or name[len(snap):len(snap) + 1] not in ("_", "+"):
        continue
    path = os.path.join(root, name)
    if os.path.islink(path) or not os.path.isfile(path):
        continue
    files.append((name, os.path.getsize(path)))
listing = "".join("%s %d\n" % f for f in files)
out = {"count": len(files), "fingerprint": hashlib.sha256(listing.encode()).hexdigest()}
if files:
    largest = max(files, key=lambda f: (f[1], f[0]))
    digest = hashlib.sha256()
    try:
        with open(os.path.join(root, largest[0]), "rb") as handle:
            for block in iter(lambda: handle.read(1 << 20), b""):
                digest.update(block)
        out["checksum"] = digest.hexdigest()
    except OSError:
        pass
print(json.dumps(out))
"#;

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gpu {
    Nvidia,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Engine {
    Auto,
    Named(String),
}

#[derive(Debug, Clone)]
struct Params {
    snap: String,
    channel: Option<String>,
    revision: Option<String>,
    gpu: Gpu,
    nvidia_userspace: bool,
    engine: Engine,
    model: Option<String>,
    backend_port: u16,
    /// `backend_port = "auto"`: the port is the one the installed snap
    /// reports (`<snap> get http.port`) and is never changed. Until a step
    /// has read it, `backend_port` is 0.
    backend_auto: bool,
    management_port: Option<u16>,
    public_port: u16,
    listen_address: String,
    ufw: bool,
    ssh_port: u16,
    startup_timeout_secs: u64,
    request_timeout_secs: u64,
    min_free_disk_gb: u32,
    reselect_engine: bool,
}

impl Params {
    /// Address on the guest itself that reaches the proxy.
    fn local_host(&self) -> &str {
        if self.listen_address == "0.0.0.0" {
            "127.0.0.1"
        } else {
            &self.listen_address
        }
    }

    fn backend_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.backend_port)
    }

    fn poll_attempts(&self) -> u32 {
        u32::try_from(self.startup_timeout_secs / POLL_INTERVAL_SECS)
            .unwrap_or(u32::MAX)
            .max(1)
    }
}

fn parse_range(value: &str, low: u64, high: u64) -> Option<u64> {
    if value.is_empty()
        || value.len() > 6
        || value.starts_with('0')
        || !value.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|v| (low..=high).contains(v))
}

/// A model id the operator asks for. It is passed as one argument, so it
/// must start with a letter or digit.
fn is_model_param(value: &str) -> bool {
    value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
}

fn parse_params(step: &str, raw: &BTreeMap<String, String>) -> Result<Params, InstallError> {
    reject_unknown_keys(step, raw, &KEYS)?;
    let get = |key: &str| raw.get(key).map(String::as_str);
    let required = |key: &str| {
        get(key).ok_or_else(|| {
            fail(
                step,
                FailureClass::Configuration,
                format!("required parameter {key} is missing"),
            )
        })
    };
    let port = |key: &str, value: &str| {
        parse_port(value).ok_or_else(|| bad_value(step, key, value, "a port from 1 to 65535"))
    };
    let choice = |key: &str, first: &str, second: &str| match get(key) {
        None => Ok(true),
        Some(v) if v == first => Ok(true),
        Some(v) if v == second => Ok(false),
        Some(other) => Err(bad_value(step, key, other, &format!("{first} or {second}"))),
    };

    let snap = required("snap")?;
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
    let gpu = if choice("gpu", "nvidia", "none")? {
        Gpu::Nvidia
    } else {
        Gpu::None
    };
    let nvidia_userspace = choice("nvidia_userspace", "auto", "skip")?;
    let engine = match get("engine") {
        None | Some("auto") => Engine::Auto,
        Some(v) if is_simple_word(v) => Engine::Named(v.to_owned()),
        Some(v) => {
            return Err(bad_value(
                step,
                "engine",
                v,
                "auto or an engine name of letters, digits, dot, dash or underscore",
            ));
        }
    };
    let model = get("model");
    if let Some(m) = model
        && !is_model_param(m)
    {
        return Err(bad_value(
            step,
            "model",
            m,
            "a model id of letters, digits, dot, dash, underscore or colon",
        ));
    }
    let backend_raw = required("backend_port")?;
    let backend_auto = backend_raw == "auto";
    let backend_port = if backend_auto {
        0
    } else {
        port("backend_port", backend_raw)?
    };
    let public_port = port("public_port", required("public_port")?)?;
    let management_port = match get("management_port") {
        None => None,
        Some(v) => Some(port("management_port", v)?),
    };
    if backend_port == public_port
        || management_port.is_some_and(|m| m == backend_port || m == public_port)
    {
        return Err(fail(
            step,
            FailureClass::Configuration,
            "backend_port, management_port and public_port must be distinct: the proxy and the \
             snap cannot share a port",
        ));
    }
    let listen_address = get("listen_address").unwrap_or("0.0.0.0");
    if !is_ipv4_literal(listen_address) {
        return Err(bad_value(
            step,
            "listen_address",
            listen_address,
            "an IPv4 address",
        ));
    }
    let ufw = choice("firewall", "ufw", "none")?;
    let ssh_port = match get("ssh_port") {
        None => 22,
        Some(v) => port("ssh_port", v)?,
    };
    let startup_timeout_secs = match get("startup_timeout_secs") {
        None => DEFAULT_STARTUP_TIMEOUT_SECS,
        Some(v) => parse_range(v, 60, 7200).ok_or_else(|| {
            bad_value(step, "startup_timeout_secs", v, "a number from 60 to 7200")
        })?,
    };
    let request_timeout_secs = match get("request_timeout_secs") {
        None => DEFAULT_REQUEST_TIMEOUT_SECS,
        Some(v) => parse_range(v, 60, 86400).ok_or_else(|| {
            bad_value(step, "request_timeout_secs", v, "a number from 60 to 86400")
        })?,
    };
    let min_free_disk_gb = match get("min_free_disk_gb") {
        None => DEFAULT_MIN_FREE_DISK_GB,
        Some(v) => parse_gb(v)
            .ok_or_else(|| bad_value(step, "min_free_disk_gb", v, "a number from 1 to 9999"))?,
    };
    // `choice` returns true for the first word; the default here is false.
    let reselect_engine =
        get("reselect_engine").is_some() && choice("reselect_engine", "true", "false")?;

    Ok(Params {
        snap: snap.to_owned(),
        channel: channel.map(str::to_owned),
        revision: revision.map(str::to_owned),
        gpu,
        nvidia_userspace,
        engine,
        model: model.map(str::to_owned),
        backend_port,
        backend_auto,
        management_port,
        public_port,
        listen_address: listen_address.to_owned(),
        ufw,
        ssh_port,
        startup_timeout_secs,
        request_timeout_secs,
        min_free_disk_gb,
        reselect_engine,
    })
}

// ---------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------

/// An API key is 16 to 256 characters of `[A-Za-z0-9._~+/=-]`. Every one of
/// them is literal inside an nginx quoted string and a curl config string.
pub fn is_api_key(value: &str) -> bool {
    (16..=256).contains(&value.len())
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
        })
}

fn api_key<'a>(step: &str, ctx: &'a InstallContext) -> Result<&'a SecretString, InstallError> {
    let key = ctx.secrets.get(SECRET_API_KEY).ok_or_else(|| {
        fail(
            step,
            FailureClass::Configuration,
            format!(
                "the API key (reference name: {SECRET_API_KEY}) was not supplied; the proxy cannot \
                 authenticate"
            ),
        )
    })?;
    if !is_api_key(key.expose_secret()) {
        return Err(fail(
            step,
            FailureClass::Configuration,
            format!(
                "the API key (reference name: {SECRET_API_KEY}) is not well formed: 16 to 256 \
                 characters of letters, \
                 digits and ._~+/=- are expected; the value is not shown"
            ),
        ));
    }
    Ok(key)
}

fn pem_secret<'a>(
    step: &str,
    ctx: &'a InstallContext,
    name: &str,
    label_end: &str,
) -> Result<&'a SecretString, InstallError> {
    let value = ctx.secrets.get(name).ok_or_else(|| {
        fail(
            step,
            FailureClass::Configuration,
            format!("the secret (reference name: {name}) was not supplied; version {VERSION_TLS} needs it"),
        )
    })?;
    let text = value.expose_secret();
    let looks_pem = text.len() <= 64 * 1024
        && text.trim_start().starts_with("-----BEGIN ")
        && text.contains(label_end);
    if !looks_pem {
        return Err(fail(
            step,
            FailureClass::Configuration,
            format!(
                "the secret (reference name: {name}) is not a PEM block; the value is not shown"
            ),
        ));
    }
    Ok(value)
}

/// The secrets a step needs, checked before anything runs.
struct Secrets<'a> {
    api_key: &'a SecretString,
    tls: Option<(&'a SecretString, &'a SecretString)>,
}

fn secrets<'a>(
    step: &str,
    ctx: &'a InstallContext,
    tls: bool,
) -> Result<Secrets<'a>, InstallError> {
    let api_key = api_key(step, ctx)?;
    let tls = if tls {
        Some((
            pem_secret(step, ctx, SECRET_TLS_CERTIFICATE, "CERTIFICATE-----")?,
            pem_secret(step, ctx, SECRET_TLS_PRIVATE_KEY, "PRIVATE KEY-----")?,
        ))
    } else {
        None
    };
    Ok(Secrets { api_key, tls })
}

// ---------------------------------------------------------------------------
// Pure parsers and renderers
// ---------------------------------------------------------------------------

/// Command names in a `--help` text: the first word of each indented line.
pub fn help_commands(help: &str) -> Vec<String> {
    help.lines()
        .take(300)
        .filter(|l| l.starts_with([' ', '\t']))
        .filter_map(|l| l.split_whitespace().next())
        .filter(|w| {
            w.len() <= 40
                && w.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        .map(str::to_owned)
        .collect()
}

/// Whether a `--help` text shows `flag` as a whole word.
pub fn help_has_flag(help: &str, flag: &str) -> bool {
    help.lines().take(300).any(|l| {
        l.split(|c: char| c.is_whitespace() || matches!(c, ',' | '=' | '[' | ']' | '|'))
            .any(|w| w == flag)
    })
}

/// Configuration keys in the table printed by `<snap> get`: the first word
/// of each line when it looks like a dotted lower-case key.
pub fn config_keys(table: &str) -> Vec<String> {
    table
        .lines()
        .take(300)
        .filter_map(|l| l.split_whitespace().next())
        .map(|w| w.trim_end_matches(':'))
        .filter(|w| {
            w.len() <= 64
                && w.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && w.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
                })
        })
        .map(str::to_owned)
        .collect()
}

/// Engine names in `list-engines` output: the first word of each line, when
/// it is a lower-case name. Header lines are in upper case and are skipped.
pub fn engine_names(listing: &str) -> Vec<String> {
    listing
        .lines()
        .take(300)
        .filter_map(|l| l.split_whitespace().next())
        .filter(|w| is_simple_word(w) && !w.bytes().any(|b| b.is_ascii_uppercase()))
        .map(str::to_owned)
        .collect()
}

/// An engine that does not use a GPU. Engine names are not listed in the
/// documentation; the one rule here is a `cpu` part in the name.
pub fn is_cpu_engine(engine: &str) -> bool {
    engine.split(['-', '_', '.']).any(|part| part == "cpu")
}

/// GPU name and driver version from
/// `nvidia-smi --query-gpu=name,driver_version --format=csv,noheader`.
pub fn parse_nvidia_smi(stdout: &str) -> Option<(String, String)> {
    let line = stdout.lines().next()?.trim();
    let (name, driver) = line.rsplit_once(',')?;
    let driver = driver.trim();
    if !is_driver_version(driver) {
        return None;
    }
    let name = fact_value(name)?;
    Some((name, driver.to_owned()))
}

/// `580.95.05` or `580.95`.
fn is_driver_version(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit()))
}

fn driver_major(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

/// Guest data kept as a fact: at most 128 characters, letters, digits and
/// ` ._-:/+`. Other characters become `_`. Empty input gives `None`.
pub fn fact_value(raw: &str) -> Option<String> {
    let value: String = raw
        .trim()
        .chars()
        .take(128)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | ':' | '/' | '+') {
                c
            } else {
                '_'
            }
        })
        .collect();
    (!value.is_empty()).then_some(value)
}

/// Every model id of an OpenAI `/models` response.
pub fn model_ids(body: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    value
        .get("data")
        .and_then(|d| d.as_array())
        .map(|items| {
            items
                .iter()
                .take(100)
                .filter_map(|i| i.get("id")?.as_str())
                .filter(|id| is_model_id(id))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// TCP listeners from `ss -Hltn`: `(address, port)`.
pub fn parse_listeners(stdout: &str) -> Vec<(String, u16)> {
    stdout
        .lines()
        .take(2000)
        .filter_map(|line| {
            let local = line.split_whitespace().nth(3)?;
            let (address, port) = local.rsplit_once(':')?;
            let address = address.split('%').next()?;
            Some((printable(address), parse_port(port)?))
        })
        .collect()
}

fn is_loopback_address(address: &str) -> bool {
    address == "[::1]"
        || address
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|a| a.is_loopback())
}

/// What `ufw status` says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UfwStatus {
    pub active: bool,
    /// A rule allows every port (its target is `Anywhere`).
    pub allow_all: bool,
    /// Allowed port ranges, inclusive.
    pub allowed: Vec<(u16, u16)>,
}

impl UfwStatus {
    pub fn allows(&self, port: u16) -> bool {
        self.allow_all
            || self
                .allowed
                .iter()
                .any(|(low, high)| (*low..=*high).contains(&port))
    }
}

pub fn parse_ufw_status(stdout: &str) -> UfwStatus {
    let mut status = UfwStatus::default();
    for line in stdout.lines().take(2000) {
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.as_slice() == ["Status:", "active"] {
            status.active = true;
            continue;
        }
        let Some(action) = words.iter().position(|w| *w == "ALLOW") else {
            continue;
        };
        if action == 0 {
            continue;
        }
        let Some(target) = words.first() else {
            continue;
        };
        if *target == "Anywhere" {
            status.allow_all = true;
            continue;
        }
        let ports = target.split('/').next().unwrap_or("");
        for spec in ports.split(',') {
            let range = match spec.split_once(':') {
                Some((low, high)) => parse_port(low).zip(parse_port(high)),
                None => parse_port(spec).map(|p| (p, p)),
            };
            if let Some(range) = range {
                status.allowed.push(range);
            }
        }
    }
    status
}

/// Whether `snap changes` shows a change that has not finished.
pub fn change_in_progress(stdout: &str) -> bool {
    stdout.lines().take(2000).any(|l| {
        matches!(
            l.split_whitespace().nth(1),
            Some("Doing" | "Do" | "Undoing")
        )
    })
}

/// Rows of `snap services <snap>`: `(service, startup, current)`.
pub fn parse_snap_services(stdout: &str, snap: &str) -> Vec<(String, String, String)> {
    let prefix = format!("{snap}.");
    stdout
        .lines()
        .take(200)
        .filter_map(|l| {
            let words: Vec<&str> = l.split_whitespace().collect();
            let name = words.first()?;
            if !name.starts_with(&prefix) {
                return None;
            }
            Some((
                printable(name),
                printable(words.get(1)?),
                printable(words.get(2)?),
            ))
        })
        .collect()
}

/// Whether the snap's server starts at boot.
fn snap_autostart(rows: &[(String, String, String)], snap: &str) -> bool {
    let server = format!("{snap}.server");
    match rows.iter().find(|(name, _, _)| *name == server) {
        Some((_, startup, _)) => startup == "enabled",
        None => !rows.is_empty() && rows.iter().all(|(_, startup, _)| startup == "enabled"),
    }
}

/// A file of the snap in the snap directory: the snap itself
/// (`<snap>_<rev>.snap`) or one of its components (`<snap>+<name>_<rev>.comp`).
pub fn is_snap_file(name: &str, snap: &str) -> bool {
    name.strip_prefix(snap)
        .is_some_and(|rest| rest.starts_with(['_', '+']))
}

/// A stream is complete when it has at least two `data:` lines and ends
/// with the `[DONE]` marker.
pub fn stream_summary(body: &str) -> (usize, bool) {
    let mut events = 0;
    let mut done = false;
    for line in body.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("data:") {
            events += 1;
            if rest.trim() == "[DONE]" {
                done = true;
            }
        }
    }
    (events, done)
}

/// The line of `auth.conf` that admits one key.
fn auth_line(key: &SecretString) -> SecretString {
    SecretString::from(format!("\"Bearer {}\" 1;\n", key.expose_secret()))
}

fn render_nginx(p: &Params, tls: bool) -> String {
    let listen = if tls {
        format!(
            "    listen {}:{} ssl;\n    ssl_certificate {TLS_CERT_FILE};\n    \
             ssl_certificate_key {TLS_KEY_FILE};\n",
            p.listen_address, p.public_port
        )
    } else {
        format!("    listen {}:{};\n", p.listen_address, p.public_port)
    };
    format!(
        "# Written by scaleway-client, recipe {NAME}. Do not edit: it is replaced.\n\
         # A long key needs a larger bucket than the nginx default.\n\
         map_hash_bucket_size 512;\n\
         map $http_authorization $scwc_auth_ok {{\n\
         \x20   default 0;\n\
         \x20   include {AUTH_FILE};\n\
         }}\n\
         server {{\n\
         {listen}\
         \x20   location / {{\n\
         \x20       if ($scwc_auth_ok = 0) {{ return 401; }}\n\
         \x20       proxy_pass http://127.0.0.1:{backend};\n\
         \x20       proxy_http_version 1.1;\n\
         \x20       proxy_set_header Connection \"\";\n\
         \x20       proxy_set_header Host $host;\n\
         \x20       proxy_set_header Authorization \"\";\n\
         \x20       proxy_buffering off;\n\
         \x20       proxy_cache off;\n\
         \x20       proxy_request_buffering off;\n\
         \x20       proxy_read_timeout {timeout}s;\n\
         \x20       proxy_send_timeout {timeout}s;\n\
         \x20       client_max_body_size 32m;\n\
         \x20   }}\n\
         }}\n",
        backend = p.backend_port,
        timeout = p.request_timeout_secs,
    )
}

// ---------------------------------------------------------------------------
// Guest helpers
// ---------------------------------------------------------------------------

fn noninteractive(command: GuestCommand) -> GuestCommand {
    command.env(
        "DEBIAN_FRONTEND",
        SecretString::from("noninteractive".to_owned()),
    )
}

async fn sudo_ok(
    step: &mut Step<'_>,
    argv: &[&str],
    timeout: u64,
) -> Result<GuestOutput, InstallError> {
    step.run_ok(
        GuestCommand::new(argv.iter().copied())
            .sudo()
            .timeout(timeout),
    )
    .await
}

/// Run a command whose failure is acceptable. A transport failure still
/// ends the step.
async fn sudo_try(step: &mut Step<'_>, argv: &[&str], timeout: u64) -> Result<(), InstallError> {
    step.run(
        GuestCommand::new(argv.iter().copied())
            .sudo()
            .timeout(timeout),
    )
    .await
    .map(|_| ())
}

/// Write a root-owned file. The content never reaches a command line or a
/// log.
async fn put(
    step: &mut Step<'_>,
    ctx: &InstallContext,
    path: &str,
    bytes: Vec<u8>,
    mode: u32,
) -> Result<(), InstallError> {
    match ctx
        .guest
        .upload(&ctx.target, GuestContent::Bytes(bytes), path, mode, true)
        .await
    {
        Ok(()) => {
            step.note(&format!("wrote {path} (mode {mode:o}; content not logged)"));
            Ok(())
        }
        Err(e) => Err(step.err(
            e.class,
            &format!("could not write {path} on the guest: {}", e.message),
        )),
    }
}

async fn status_of(step: &mut Step<'_>, snap: &str) -> Result<SnapStatus, InstallError> {
    let out = step
        .run_ok(GuestCommand::new([snap, "status"]).timeout(60))
        .await?;
    Ok(parse_status(&out.stdout))
}

/// `Ok(Err(reason))` when the GPU state cannot be read.
async fn probe_gpu(step: &mut Step<'_>) -> Result<Result<(String, String), String>, InstallError> {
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
        return Ok(Err("nvidia-smi is not available on the guest".to_owned()));
    }
    if !out.success() {
        return Ok(Err(format!(
            "nvidia-smi failed with exit {}",
            out.exit_code
        )));
    }
    Ok(parse_nvidia_smi(&out.stdout)
        .ok_or_else(|| "nvidia-smi output has no GPU name and driver version".to_owned()))
}

async fn mount_source(step: &mut Step<'_>, path: &str) -> Result<Option<String>, InstallError> {
    let out = step
        .run(GuestCommand::new(["findmnt", "-n", "-o", "SOURCE", "--target", path]).timeout(30))
        .await?;
    let source = out.stdout.trim();
    let usable = out.success()
        && !source.is_empty()
        && source.len() <= 200
        && !source.contains(char::is_whitespace);
    Ok(usable.then(|| printable(source)))
}

/// `Ok(Ok(source))` when `/var/lib/snapd` is on the root filesystem.
async fn snapd_on_root(step: &mut Step<'_>) -> Result<Result<String, String>, InstallError> {
    let snapd = mount_source(step, "/var/lib/snapd").await?;
    let root = mount_source(step, "/").await?;
    Ok(match (snapd, root) {
        (Some(s), Some(r)) if s == r => Ok(r),
        (Some(s), Some(r)) => Err(format!(
            "/var/lib/snapd is on {s}, not on the root filesystem {r}: model weights would not \
             be on the boot volume"
        )),
        _ => Err("the filesystem of /var/lib/snapd is unknown: findmnt gave no source".to_owned()),
    })
}

/// Ask an endpoint for its models until `ready` accepts the answer.
async fn poll_models(
    step: &mut Step<'_>,
    command: &GuestCommand,
    attempts: u32,
    ready: &(dyn Fn(&[String]) -> bool + Sync),
) -> Result<(GuestOutput, Vec<String>, u32), InstallError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let out = step.run(command.clone()).await?;
        let ids = if out.success() {
            model_ids(&out.stdout)
        } else {
            Vec::new()
        };
        if ready(&ids) || out.exit_code == EXIT_NOT_FOUND || attempt >= attempts {
            if attempt > 1 {
                step.note(&format!("models endpoint polled {attempt} times"));
            }
            return Ok((out, ids, attempt));
        }
        // The wait happens on the guest; a failed `sleep` only makes the
        // next attempt come sooner.
        let _ = step
            .run(
                GuestCommand::new(["sleep".to_owned(), POLL_INTERVAL_SECS.to_string()])
                    .timeout(POLL_INTERVAL_SECS + 30),
            )
            .await;
    }
}

fn contract(step: &Step<'_>, message: &str) -> InstallError {
    step.err(FailureClass::Contract, message)
}

/// `<snap> <command> --help` must show `--assume-yes`; otherwise the command
/// could prompt and is not run.
async fn require_assume_yes(
    step: &mut Step<'_>,
    snap: &str,
    commands: &[String],
    command: &str,
) -> Result<(), InstallError> {
    if !commands.iter().any(|c| c == command) {
        return Err(contract(
            step,
            &format!(
                "the help of snap {snap} does not list the command {command}; it is not run on \
                 a guess"
            ),
        ));
    }
    let help = step
        .run(GuestCommand::new([snap, command, "--help"]).timeout(60))
        .await?;
    if !help.success() || !help_has_flag(&help.stdout, "--assume-yes") {
        return Err(contract(
            step,
            &format!(
                "`{snap} {command} --help` does not show --assume-yes; the command would prompt \
                 for confirmation, so it is not run"
            ),
        ));
    }
    Ok(())
}

/// The recipe. `tls` selects HTTPS; `self_signed` then selects version
/// `1-tls-selfsigned`, whose certificate is generated on the guest, over
/// version `1-tls`, whose certificate is supplied by reference.
#[derive(Debug, Default, Clone, Copy)]
pub struct InferenceAppliance {
    pub tls: bool,
    pub self_signed: bool,
}

impl InferenceAppliance {
    fn scheme(self) -> &'static str {
        if self.tls { "https" } else { "http" }
    }

    fn version(self) -> &'static str {
        match (self.tls, self.self_signed) {
            (false, _) => VERSION,
            (true, false) => VERSION_TLS,
            (true, true) => VERSION_TLS_SELF_SIGNED,
        }
    }

    /// Whether the certificate comes from secret references.
    fn supplied_certificate(self) -> bool {
        self.tls && !self.self_signed
    }

    /// With `backend_port = "auto"`, read the port the snap itself uses.
    /// Nothing is changed on the guest: a snap outside the documented
    /// registry keeps the port its publisher gave it.
    async fn with_backend(step: &mut Step<'_>, mut p: Params) -> Result<Params, InstallError> {
        if !p.backend_auto {
            return Ok(p);
        }
        let snap = p.snap.clone();
        let out = step
            .run(GuestCommand::new([snap.as_str(), "get", "http.port"]).timeout(60))
            .await?;
        let port = out
            .stdout
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0 && out.success());
        let Some(port) = port else {
            return Err(contract(
                step,
                &format!(
                    "`{snap} get http.port` did not give a port; the port of this snap is not \
                     documented, so give backend_port explicitly"
                ),
            ));
        };
        if port == p.public_port || p.management_port == Some(port) {
            return Err(step.err(
                FailureClass::Configuration,
                &format!("the snap's own port {port} collides with another port of the appliance"),
            ));
        }
        p.backend_port = port;
        Ok(p)
    }

    /// A certificate for this instance only. It names the address this
    /// client reaches the guest at, so a client that trusts the certificate
    /// can verify it against the bare IP address. The private key never
    /// leaves the guest and is never part of a snapshot.
    async fn self_signed_certificate(
        step: &mut Step<'_>,
        ctx: &InstallContext,
    ) -> Result<(), InstallError> {
        // A fixed configuration, so the result does not depend on the
        // guest's own openssl.cnf. The certificate is an end-entity
        // certificate (CA:FALSE): clients add it itself to their trust.
        let config = format!(
            "[req]\ndistinguished_name = dn\nx509_extensions = ext\nprompt = no\n\
             [dn]\nCN = {host}\n\
             [ext]\nsubjectAltName = IP:{host}\nbasicConstraints = critical,CA:FALSE\n\
             keyUsage = critical,digitalSignature\nextendedKeyUsage = serverAuth\n",
            host = ctx.target.host
        );
        put(step, ctx, TLS_REQUEST_FILE, config.into_bytes(), 0o600).await?;
        sudo_ok(
            step,
            &[
                "openssl",
                "req",
                "-x509",
                "-config",
                TLS_REQUEST_FILE,
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-sha256",
                "-days",
                "825",
                "-keyout",
                TLS_KEY_FILE,
                "-out",
                TLS_CERT_FILE,
            ],
            120,
        )
        .await?;
        sudo_ok(step, &["chmod", "0600", TLS_KEY_FILE, TLS_CERT_FILE], 30).await?;
        step.note(
            "a self-signed certificate was generated on the guest for its public address; its \
             private key stays on the guest",
        );
        Ok(())
    }

    fn public_url(self, p: &Params) -> String {
        format!(
            "{}://{}:{}/v1",
            self.scheme(),
            p.local_host(),
            p.public_port
        )
    }

    /// `curl` arguments common to every request through the proxy.
    /// `--insecure` is used for version `1-tls` only, and only towards the
    /// guest's own address: the certificate names the public host.
    fn curl(self, first: &[&str], max_time: u32) -> Vec<String> {
        let mut argv = vec!["curl".to_owned()];
        argv.extend(first.iter().map(|s| (*s).to_owned()));
        argv.extend([
            "--silent".to_owned(),
            "--show-error".to_owned(),
            "--max-time".to_owned(),
            max_time.to_string(),
        ]);
        if self.tls {
            argv.push("--insecure".to_owned());
        }
        argv
    }

    /// A request that carries the key. The header travels in a curl config
    /// on standard input, never in argv.
    fn with_key(
        argv: Vec<String>,
        tail: Vec<String>,
        key: &SecretString,
        timeout: u64,
    ) -> GuestCommand {
        let mut argv = argv;
        argv.extend(["--config".to_owned(), "-".to_owned()]);
        argv.extend(tail);
        GuestCommand::new(argv)
            .stdin_secret(SecretString::from(format!(
                "header = \"Authorization: Bearer {}\"\n",
                key.expose_secret()
            )))
            .timeout(timeout)
            // The body is parsed (JSON, event stream), never shown.
            .machine_output()
    }

    async fn http_code(
        self,
        step: &mut Step<'_>,
        url: &str,
        wrong_key: bool,
    ) -> Result<String, InstallError> {
        let mut argv = self.curl(&[], 20);
        argv.extend([
            "--output".to_owned(),
            "/dev/null".to_owned(),
            "--write-out".to_owned(),
            "%{http_code}".to_owned(),
            url.to_owned(),
        ]);
        if wrong_key {
            argv.extend([
                "-H".to_owned(),
                format!("Authorization: Bearer {WRONG_KEY}"),
            ]);
        }
        let out = step.run(GuestCommand::new(argv).timeout(60)).await?;
        let code = out.stdout.trim();
        Ok(
            if out.success() && code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()) {
                code.to_owned()
            } else {
                format!("no answer (curl exit {})", out.exit_code)
            },
        )
    }

    /// The NVIDIA userspace fix for snaps (verified live on Scaleway GPU
    /// images). Returns whether packages were installed.
    async fn nvidia_userspace(
        step: &mut Step<'_>,
        snap: &str,
        arch: &str,
    ) -> Result<bool, InstallError> {
        let Some(library) = Self::glcore_library(step, arch).await? else {
            return Ok(false);
        };
        step.note(&format!(
            "{library} is missing: snapd would not expose the GPU to the snap; installing the \
             matching NVIDIA userspace"
        ));
        let loaded = Self::loaded_driver(step).await?;
        let Some(major) = driver_major(&loaded) else {
            return Err(contract(
                step,
                "the NVIDIA module version has no major number",
            ));
        };
        step.run_ok(noninteractive(
            GuestCommand::new(["apt-get", "update", "-qq"])
                .sudo()
                .timeout(900),
        ))
        .await?;
        let mut argv: Vec<String> = ["apt-get", "install", "-y", "-qq"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        argv.extend([
            format!("libnvidia-gl-{major}-server"),
            format!("nvidia-headless-{major}-server-open"),
            format!("nvidia-compute-utils-{major}-server"),
            format!("libnvidia-compute-{major}-server"),
            format!("nvidia-utils-{major}-server"),
        ]);
        step.run_ok(noninteractive(GuestCommand::new(argv).sudo().timeout(1800)))
            .await?;
        // Nothing may hold the modules while they are reloaded. These fail
        // when the service, the snap or the module is absent: that is fine.
        sudo_try(step, &["systemctl", "stop", "nvidia-persistenced"], 120).await?;
        sudo_try(step, &["snap", "stop", snap], 300).await?;
        for module in ["nvidia_uvm", "nvidia_drm", "nvidia_modeset", "nvidia"] {
            sudo_try(step, &["modprobe", "-r", module], 120).await?;
        }
        sudo_ok(step, &["modprobe", "nvidia"], 120).await?;
        sudo_ok(step, &["modprobe", "nvidia_uvm"], 120).await?;
        Ok(true)
    }

    async fn loaded_driver(step: &mut Step<'_>) -> Result<String, InstallError> {
        let out = step
            .run_ok(GuestCommand::new(["cat", "/sys/module/nvidia/version"]).timeout(30))
            .await?;
        let version = out.stdout.trim();
        if !is_driver_version(version) {
            return Err(contract(
                step,
                "the loaded NVIDIA module version is unknown: unexpected content in \
                 /sys/module/nvidia/version",
            ));
        }
        Ok(version.to_owned())
    }

    /// `Ok(Some(path))` when the GL library of the loaded module version is
    /// missing, `Ok(None)` when it is present.
    async fn glcore_library(
        step: &mut Step<'_>,
        arch: &str,
    ) -> Result<Option<String>, InstallError> {
        let loaded = Self::loaded_driver(step).await?;
        let library = format!("/usr/lib/{arch}-linux-gnu/libnvidia-glcore.so.{loaded}");
        let out = step
            .run(GuestCommand::new(["test", "-e", &library]).timeout(30))
            .await?;
        match out.exit_code {
            0 => {
                step.note(&format!("driver {loaded} has its GL library"));
                Ok(None)
            }
            1 => Ok(Some(library)),
            _ => Err(step.command_failed("test -e", &out)),
        }
    }

    async fn package_installed(step: &mut Step<'_>, package: &str) -> Result<bool, InstallError> {
        let out = step
            .run(
                GuestCommand::new([
                    "dpkg-query",
                    "--show",
                    "--showformat=${db:Status-Status}",
                    package,
                ])
                .timeout(60),
            )
            .await?;
        if out.exit_code == EXIT_NOT_FOUND {
            return Err(contract(step, "dpkg-query is not available on the guest"));
        }
        Ok(out.success() && out.stdout.trim() == "installed")
    }

    /// Engine selection. Returns whether the engine was changed.
    async fn select_engine(
        step: &mut Step<'_>,
        p: &Params,
        commands: &[String],
        engines: &[String],
    ) -> Result<bool, InstallError> {
        let snap = p.snap.as_str();
        let current = status_of(step, snap).await?.engine;
        let shown = current.clone().unwrap_or_else(|| "none".to_owned());
        let target = match &p.engine {
            Engine::Auto => {
                let cpu_on_gpu =
                    p.gpu == Gpu::Nvidia && current.as_deref().is_some_and(is_cpu_engine);
                if current.is_some() && !cpu_on_gpu {
                    step.note(&format!("engine {shown} is kept (engine=auto)"));
                    return Ok(false);
                }
                "--auto".to_owned()
            }
            Engine::Named(name) => {
                if current.as_deref() == Some(name.as_str()) {
                    step.note(&format!("engine {name} is already active"));
                    return Ok(false);
                }
                if !engines.iter().any(|e| e == name) {
                    return Err(step.err(
                        FailureClass::Configuration,
                        &format!(
                            "engine {name} is not in the output of `{snap} list-engines`; engines \
                             listed: {}",
                            engines.join(", ")
                        ),
                    ));
                }
                name.clone()
            }
        };
        require_assume_yes(step, snap, commands, "use-engine").await?;
        step.note(&format!("engine is {shown}; selecting {target}"));
        sudo_ok(
            step,
            &[snap, "use-engine", &target, "--assume-yes"],
            SELECT_TIMEOUT_SECS,
        )
        .await?;
        let now = status_of(step, snap).await?.engine;
        match (&p.engine, now) {
            (Engine::Named(name), now) if now.as_deref() != Some(name.as_str()) => Err(step.err(
                FailureClass::Health,
                &format!("engine {name} is not active after use-engine"),
            )),
            (_, Some(now)) => {
                step.note(&format!("engine is now {now}"));
                Ok(true)
            }
            (_, None) => Err(step.err(
                FailureClass::Health,
                "status reports no engine after use-engine --auto",
            )),
        }
    }

    /// Model selection. Runs only when `model` is given. Returns whether a
    /// model was selected.
    async fn select_model(
        step: &mut Step<'_>,
        p: &Params,
        commands: &[String],
    ) -> Result<bool, InstallError> {
        let Some(wanted) = &p.model else {
            return Ok(false);
        };
        let snap = p.snap.as_str();
        let url = p.backend_url();
        let command = GuestCommand::new([
            "curl".to_owned(),
            "--silent".to_owned(),
            "--show-error".to_owned(),
            "--max-time".to_owned(),
            "30".to_owned(),
            format!("{url}/models"),
        ])
        .machine_output()
        .timeout(60);
        // The server answers before the model is loaded: wait for any model.
        let (out, ids, _) =
            poll_models(step, &command, p.poll_attempts(), &|ids| !ids.is_empty()).await?;
        if out.exit_code == EXIT_NOT_FOUND {
            return Err(contract(step, "curl is not available on the guest"));
        }
        if ids.iter().any(|id| id == wanted) {
            step.note(&format!("model {wanted} is served"));
            return Ok(false);
        }
        let served = if ids.is_empty() {
            "no model".to_owned()
        } else {
            ids.join(", ")
        };
        if !commands.iter().any(|c| c == "use-model") {
            return Err(contract(
                step,
                &format!(
                    "model {wanted} was requested but the snap serves {served}, and the help of \
                     snap {snap} lists no use-model command; the model is not switched on a guess"
                ),
            ));
        }
        require_assume_yes(step, snap, commands, "use-model").await?;
        step.note(&format!("the snap serves {served}; selecting {wanted}"));
        sudo_ok(
            step,
            &[snap, "use-model", wanted, "--assume-yes"],
            SELECT_TIMEOUT_SECS,
        )
        .await?;
        let (_, ids, attempts) = poll_models(step, &command, p.poll_attempts(), &|ids| {
            ids.iter().any(|id| id == wanted)
        })
        .await?;
        if !ids.iter().any(|id| id == wanted) {
            return Err(step.err(
                FailureClass::Health,
                &format!(
                    "model {wanted} is not served after use-model and {attempts} attempts; \
                     served: {}",
                    if ids.is_empty() {
                        "no model".to_owned()
                    } else {
                        ids.join(", ")
                    }
                ),
            ));
        }
        Ok(true)
    }

    /// Write the proxy configuration and the secrets, test, then restart.
    async fn apply_proxy(
        self,
        step: &mut Step<'_>,
        ctx: &InstallContext,
        p: &Params,
        secrets: &Secrets<'_>,
    ) -> Result<(), InstallError> {
        sudo_ok(
            step,
            &[
                "install", "-d", "-m", "0700", "-o", "root", "-g", "root", CONFIG_DIR,
            ],
            30,
        )
        .await?;
        put(
            step,
            ctx,
            AUTH_FILE,
            auth_line(secrets.api_key)
                .expose_secret()
                .as_bytes()
                .to_vec(),
            0o600,
        )
        .await?;
        if let Some((certificate, private_key)) = secrets.tls {
            put(
                step,
                ctx,
                TLS_CERT_FILE,
                certificate.expose_secret().as_bytes().to_vec(),
                0o600,
            )
            .await?;
            put(
                step,
                ctx,
                TLS_KEY_FILE,
                private_key.expose_secret().as_bytes().to_vec(),
                0o600,
            )
            .await?;
        } else if self.tls {
            Self::self_signed_certificate(step, ctx).await?;
        }
        put(
            step,
            ctx,
            NGINX_CONF,
            render_nginx(p, self.tls).into_bytes(),
            0o644,
        )
        .await?;
        sudo_ok(step, &["rm", "-f", NGINX_DEFAULT_SITE], 30).await?;
        sudo_ok(step, &["nginx", "-t"], 60).await?;
        Ok(())
    }

    /// The SSH rule comes first: enabling the firewall must not cut the
    /// connection this client uses.
    async fn apply_firewall(
        step: &mut Step<'_>,
        ctx: &InstallContext,
        p: &Params,
    ) -> Result<(), InstallError> {
        if !p.ufw {
            step.note("firewall=none: no firewall rule is written by this recipe");
            return Ok(());
        }
        let mut ssh_ports = vec![p.ssh_port];
        if ctx.target.port != p.ssh_port {
            // The port this client is connected to stays open as well.
            ssh_ports.push(ctx.target.port);
        }
        for port in ssh_ports {
            sudo_ok(step, &["ufw", "allow", &format!("{port}/tcp")], 60).await?;
        }
        sudo_ok(
            step,
            &["ufw", "allow", &format!("{}/tcp", p.public_port)],
            60,
        )
        .await?;
        sudo_ok(step, &["ufw", "--force", "enable"], 60).await?;
        Ok(())
    }

    async fn start_services(step: &mut Step<'_>, snap: &str) -> Result<(), InstallError> {
        sudo_ok(step, &["snap", "start", "--enable", snap], 300).await?;
        sudo_ok(step, &["systemctl", "enable", "nginx"], 60).await?;
        sudo_ok(step, &["systemctl", "restart", "nginx"], 120).await?;
        Ok(())
    }
}

#[async_trait]
impl Installer for InferenceAppliance {
    fn descriptor(&self) -> RecipeDescriptor {
        let mut secret_refs = vec![SECRET_API_KEY.to_owned()];
        if self.supplied_certificate() {
            secret_refs.push(SECRET_TLS_CERTIFICATE.to_owned());
            secret_refs.push(SECRET_TLS_PRIVATE_KEY.to_owned());
        }
        RecipeDescriptor {
            name: NAME.to_owned(),
            version: self.version().to_owned(),
            supported_os: vec!["ubuntu-24.04-or-newer".to_owned()],
            supported_architectures: vec!["x86_64".to_owned(), "aarch64".to_owned()],
            requires_root: true,
            secret_refs,
            network_needs: vec![
                "outbound HTTPS from the guest to the Snap Store and the Ubuntu archive".to_owned(),
                format!(
                    "inbound TCP to public_port ({}), authenticated by a Bearer key; the snap \
                     itself listens on 127.0.0.1 only",
                    self.scheme()
                ),
                "inbound TCP to ssh_port".to_owned(),
            ],
            min_disk_gb: DEFAULT_MIN_FREE_DISK_GB,
            validation: format!(
                "twelve checks, in this order: {}; requests go through the proxy on the guest's \
                 own address",
                checks::ALL.join(", ")
            ),
            recovery: "every step is idempotent and can be run again; prepare_capture removes \
                       the API key and TLS files from the image and restore_finalize injects \
                       them again; a sealed image answers 401 to every request"
                .to_owned(),
            capture_supported: true,
            gated_steps: Vec::new(),
        }
    }

    async fn preflight(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let p = parse_params("preflight", &ctx.params)?;
        secrets("preflight", ctx, self.supplied_certificate())?;
        let mut step = Step::new(ctx, "preflight");

        let os = probe_os(&mut step).await?;
        if os.id != "ubuntu" || !parse_version(&os.version_id).is_some_and(|v| v >= (24, 4)) {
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

        require_free_disk(&mut step, "/", p.min_free_disk_gb).await?;
        require_snapd(&mut step).await?;

        match snapd_on_root(&mut step).await? {
            Ok(source) => step.note(&format!(
                "/var/lib/snapd is on the root filesystem ({source})"
            )),
            Err(reason) => return Err(step.err(FailureClass::Configuration, &reason)),
        }

        match p.gpu {
            Gpu::None => step.note("gpu: not required (gpu=none), not probed"),
            Gpu::Nvidia => {
                let (name, driver) = match probe_gpu(&mut step).await? {
                    Ok(found) => found,
                    Err(reason) => {
                        return Err(contract(
                            &step,
                            &format!(
                                "GPU status is unknown: {reason}. Use a GPU image, or set \
                                 gpu=none for a CPU-only build"
                            ),
                        ));
                    }
                };
                let major = driver_major(&driver).unwrap_or(0);
                if major < MIN_NVIDIA_DRIVER {
                    return Err(step.err(
                        FailureClass::Configuration,
                        &format!(
                            "NVIDIA driver {major} is too old: the documentation requires \
                             version {MIN_NVIDIA_DRIVER} or higher"
                        ),
                    ));
                }
                step.note(&format!("gpu: {name}, driver {driver}"));
            }
        }
        Ok(step.finish(false))
    }

    async fn install(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let p = parse_params("install", &ctx.params)?;
        let mut step = Step::new(ctx, "install");
        let snap = p.snap.as_str();
        let mut changed = false;

        let mut userspace_fixed = false;
        if p.gpu == Gpu::Nvidia && p.nvidia_userspace {
            let arch = probe_arch(&mut step).await?;
            userspace_fixed = Self::nvidia_userspace(&mut step, snap, &arch).await?;
            changed |= userspace_fixed;
        } else {
            step.note(
                "NVIDIA userspace for snaps: not checked (gpu=none or nvidia_userspace=skip)",
            );
        }

        changed |=
            install_snap(&mut step, snap, p.channel.as_deref(), p.revision.as_deref()).await?;

        if userspace_fixed {
            // The snap's mount namespace still shows the old driver files.
            sudo_try(&mut step, &["/usr/lib/snapd/snap-discard-ns", snap], 120).await?;
            sudo_try(&mut step, &["snap", "start", snap], 300).await?;
            let arch = probe_arch(&mut step).await?;
            if let Some(library) = Self::glcore_library(&mut step, &arch).await? {
                return Err(step.err(
                    FailureClass::Health,
                    &format!(
                        "{library} is still missing after the NVIDIA packages were installed and \
                         the modules reloaded; the snap would not see the GPU"
                    ),
                ));
            }
        }

        let mut packages = vec!["nginx"];
        if self.self_signed {
            packages.push("openssl");
        }
        if p.ufw {
            packages.push("ufw");
        }
        let mut missing = Vec::new();
        for package in packages {
            if Self::package_installed(&mut step, package).await? {
                step.note(&format!("{package} is already installed"));
            } else {
                missing.push(package);
            }
        }
        if !missing.is_empty() {
            step.run_ok(noninteractive(
                GuestCommand::new(["apt-get", "update", "-qq"])
                    .sudo()
                    .timeout(900),
            ))
            .await?;
            let mut argv = vec!["apt-get", "install", "-y"];
            argv.extend(missing);
            step.run_ok(noninteractive(GuestCommand::new(argv).sudo().timeout(1800)))
                .await?;
            changed = true;
        }
        Ok(step.finish(changed))
    }

    async fn configure(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let p = parse_params("configure", &ctx.params)?;
        let secrets = secrets("configure", ctx, self.supplied_certificate())?;
        let mut step = Step::new(ctx, "configure");
        let p = Self::with_backend(&mut step, p).await?;
        let snap = p.snap.as_str();
        // (1) Discovery. Nothing below uses a command or key that was not
        // seen here.
        let help = step
            .run(GuestCommand::new([snap, "--help"]).timeout(60))
            .await?;
        if !help.success() {
            return Err(contract(
                &step,
                &format!("`{snap} --help` failed; the snap's commands cannot be discovered"),
            ));
        }
        let commands = help_commands(&help.stdout);
        step.note(&format!("discovered commands: {}", commands.join(" ")));
        let table = step
            .run(GuestCommand::new([snap, "get"]).timeout(60))
            .await?;
        let keys = if table.success() {
            config_keys(&table.stdout)
        } else {
            Vec::new()
        };
        step.note(&format!(
            "discovered configuration keys: {}",
            keys.join(" ")
        ));
        let listing = step
            .run(GuestCommand::new([snap, "list-engines"]).timeout(60))
            .await?;
        let engines = if listing.success() {
            engine_names(&listing.stdout)
        } else {
            Vec::new()
        };
        step.note(&format!("discovered engines: {}", engines.join(" ")));
        let machine = step
            .run(GuestCommand::new([snap, "show-machine"]).timeout(60))
            .await?;
        if machine.success() {
            step.note(&format!("machine: {}", machine.stdout.trim()));
        }

        // (2) Engine.
        Self::select_engine(&mut step, &p, &commands, &engines).await?;

        // (3) Ports. The public port may be the snap's registered port, so
        // the snap always moves to backend_port on loopback.
        let mut wanted: Vec<(&str, String)> = vec![
            ("http.port", p.backend_port.to_string()),
            ("http.host", "127.0.0.1".to_owned()),
        ];
        match p.management_port {
            Some(port) if keys.iter().any(|k| k == "webui.http.port") => {
                wanted.push(("webui.http.port", port.to_string()));
            }
            Some(_) => step.note(
                "management_port is not applied: the snap exposes no second port key \
                 (webui.http.port is not listed by get)",
            ),
            None => {}
        }
        let mut set_any = false;
        for (key, value) in &wanted {
            let current = step
                .run_ok(GuestCommand::new([snap, "get", key]).timeout(60))
                .await?;
            if current.stdout.trim() == value {
                continue;
            }
            step.run_ok(
                GuestCommand::new([snap.to_owned(), "set".to_owned(), format!("{key}={value}")])
                    .sudo()
                    .timeout(120),
            )
            .await?;
            set_any = true;
        }
        if set_any {
            sudo_ok(&mut step, &["snap", "restart", snap], 300).await?;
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
        // The proxy forwards paths unchanged and the endpoint is published
        // under /v1.
        let status = status_of(&mut step, snap).await?;
        if let Some(local) = status.openai_url.as_deref().and_then(parse_local_url)
            && local.base_path != "/v1"
        {
            return Err(step.err(
                FailureClass::Configuration,
                &format!(
                    "the snap serves its API under {:?}, not /v1; this recipe publishes /v1 and \
                     does not change http.base-path",
                    local.base_path
                ),
            ));
        }

        // (4) Model.
        Self::select_model(&mut step, &p, &commands).await?;

        // (5) Proxy, (6) firewall, (7) services. The proxy is always
        // rewritten and restarted, so the step always reports a change.
        self.apply_proxy(&mut step, ctx, &p, &secrets).await?;
        Self::apply_firewall(&mut step, ctx, &p).await?;
        Self::start_services(&mut step, snap).await?;
        step.note(&format!(
            "proxy listens on {}:{} and forwards to 127.0.0.1:{}",
            p.listen_address, p.public_port, p.backend_port
        ));
        Ok(step.finish(true))
    }

    async fn validate(&self, ctx: &InstallContext) -> Result<HealthReport, InstallError> {
        let p = parse_params("validate", &ctx.params)?;
        let key = api_key("validate", ctx)?;
        let mut step = Step::new(ctx, "validate");
        let p = Self::with_backend(&mut step, p).await?;
        let snap = p.snap.as_str();
        let checked_at = probe_time(&mut step).await?;
        let mut report: Vec<HealthCheck> = Vec::new();

        let status_out = step
            .run(GuestCommand::new([snap, "status"]).timeout(60))
            .await?;
        let status = if status_out.success() {
            parse_status(&status_out.stdout)
        } else {
            SnapStatus::default()
        };
        let engine = status.engine.clone();
        let engine_shown = engine.clone().unwrap_or_else(|| "none".to_owned());

        // gpu
        report.push(match p.gpu {
            Gpu::None => check(checks::GPU, true, "not required".to_owned()),
            Gpu::Nvidia => match probe_gpu(&mut step).await? {
                Err(reason) => check(checks::GPU, false, reason),
                Ok((name, driver)) => {
                    let accelerated = engine.as_deref().is_some_and(|e| !is_cpu_engine(e));
                    check(
                        checks::GPU,
                        accelerated,
                        format!(
                            "{name}, driver {driver}; active engine: {engine_shown}{}",
                            if accelerated {
                                ""
                            } else {
                                " (not a GPU engine: no hardware acceleration)"
                            }
                        ),
                    )
                }
            },
        });

        // engine
        report.push(check(
            checks::ENGINE,
            engine.is_some(),
            format!("engine: {engine_shown}"),
        ));

        // model_local
        let changes = step
            .run(GuestCommand::new(["snap", "changes"]).timeout(60))
            .await?;
        let busy = !changes.success() || change_in_progress(&changes.stdout);
        let model_shown = status.model.clone().unwrap_or_else(|| "none".to_owned());
        report.push(check(
            checks::MODEL_LOCAL,
            !busy && status.model.is_some(),
            format!(
                "model: {model_shown}; {}",
                if !changes.success() {
                    "snap changes could not be read"
                } else if busy {
                    "a snap change is still in progress"
                } else {
                    "no snap change in progress"
                }
            ),
        ));

        // weights_on_boot_volume
        let on_root = snapd_on_root(&mut step).await?;
        let listing = step
            .run(GuestCommand::new(["ls", "-1", SNAPS_DIR]).timeout(60))
            .await?;
        let files = if listing.success() {
            listing
                .stdout
                .lines()
                .take(2000)
                .filter(|name| is_snap_file(name.trim(), snap))
                .count()
        } else {
            0
        };
        report.push(match on_root {
            Ok(source) => check(
                checks::WEIGHTS_ON_BOOT_VOLUME,
                files > 0,
                format!(
                    "{files} file(s) of {snap} in {SNAPS_DIR}, on the root filesystem {source}"
                ),
            ),
            Err(reason) => check(checks::WEIGHTS_ON_BOOT_VOLUME, false, reason),
        });

        // service
        let nginx = step
            .run(GuestCommand::new(["systemctl", "is-active", "nginx"]).timeout(60))
            .await?;
        let nginx_state = printable(nginx.stdout.trim());
        let server = status
            .server
            .clone()
            .unwrap_or_else(|| "unknown".to_owned());
        report.push(check(
            checks::SERVICE,
            server == "active" && nginx_state == "active",
            format!("services.server: {server}; nginx: {nginx_state}"),
        ));

        // ports_local_only
        // After a boot the snap's server opens its port only once the
        // model is loaded, which takes minutes for a large one. Wait for
        // the backend port, within the startup timeout, before judging.
        let mut waited = 0;
        let ss = loop {
            let ss = step
                .run(GuestCommand::new(["ss", "-Hltn"]).timeout(60))
                .await?;
            let listening = ss.success()
                && parse_listeners(&ss.stdout)
                    .iter()
                    .any(|(_, port)| *port == p.backend_port);
            if listening || !ss.success() || waited >= p.poll_attempts() {
                break ss;
            }
            waited += 1;
            let _ = step
                .run(
                    GuestCommand::new(["sleep".to_owned(), POLL_INTERVAL_SECS.to_string()])
                        .timeout(POLL_INTERVAL_SECS + 30),
                )
                .await;
        };
        if waited > 0 {
            step.note(&format!(
                "waited {waited} time(s) for the backend port {}",
                p.backend_port
            ));
        }
        report.push(if ss.success() {
            let listeners = parse_listeners(&ss.stdout);
            let on = |port: u16| -> Vec<&str> {
                listeners
                    .iter()
                    .filter(|(_, p)| *p == port)
                    .map(|(a, _)| a.as_str())
                    .collect()
            };
            let backend = on(p.backend_port);
            let management = p.management_port.map(on).unwrap_or_default();
            let public = on(p.public_port);
            let mut problems = Vec::new();
            if backend.is_empty() {
                problems.push(format!(
                    "nothing listens on backend port {}",
                    p.backend_port
                ));
            }
            for (label, addresses) in [("backend", &backend), ("management", &management)] {
                if let Some(open) = addresses.iter().find(|a| !is_loopback_address(a)) {
                    problems.push(format!("the {label} port listens on {open}"));
                }
            }
            if public.is_empty() {
                problems.push(format!("nothing listens on public port {}", p.public_port));
            }
            let detail = if problems.is_empty() {
                format!(
                    "backend {} on loopback only; management {}; public {} listening",
                    p.backend_port,
                    match (p.management_port, management.is_empty()) {
                        (None, _) => "not configured".to_owned(),
                        (Some(m), true) => format!("{m} not listening"),
                        (Some(m), false) => format!("{m} on loopback only"),
                    },
                    p.public_port
                )
            } else {
                problems.join("; ")
            };
            check(checks::PORTS_LOCAL_ONLY, problems.is_empty(), detail)
        } else {
            check(
                checks::PORTS_LOCAL_ONLY,
                false,
                format!(
                    "listeners are unknown: ss failed with exit {}",
                    ss.exit_code
                ),
            )
        });

        // firewall
        report.push(if p.ufw {
            let out = step
                .run(GuestCommand::new(["ufw", "status"]).sudo().timeout(60))
                .await?;
            let ufw = parse_ufw_status(&out.stdout);
            let mut problems = Vec::new();
            if !out.success() {
                problems.push(format!("ufw status failed with exit {}", out.exit_code));
            } else if !ufw.active {
                problems.push("ufw is not active".to_owned());
            }
            if out.success() && !ufw.allows(p.public_port) {
                problems.push(format!("public port {} is not allowed", p.public_port));
            }
            for port in [Some(p.backend_port), p.management_port]
                .into_iter()
                .flatten()
            {
                if ufw.allows(port) {
                    problems.push(format!("local port {port} is allowed from outside"));
                }
            }
            let detail = if problems.is_empty() {
                format!(
                    "ufw active; {}/tcp allowed; backend and management ports not allowed",
                    p.public_port
                )
            } else {
                problems.join("; ")
            };
            check(checks::FIREWALL, problems.is_empty(), detail)
        } else {
            check(checks::FIREWALL, true, "not managed".to_owned())
        });

        // unauthorized_rejected
        let url = self.public_url(&p);
        let models_url = format!("{url}/models");
        let no_key = self.http_code(&mut step, &models_url, false).await?;
        let wrong_key = self.http_code(&mut step, &models_url, true).await?;
        report.push(check(
            checks::UNAUTHORIZED_REJECTED,
            no_key == "401" && wrong_key == "401",
            format!(
                "without a key: {no_key}; with a wrong key: {wrong_key}; expected 401 for both"
            ),
        ));

        // models
        let command = Self::with_key(self.curl(&[], 30), vec![models_url.clone()], key, 60);
        let wanted = p.model.clone();
        let (out, ids, attempts) =
            poll_models(
                &mut step,
                &command,
                p.poll_attempts(),
                &|ids| match &wanted {
                    Some(w) => ids.iter().any(|id| id == w),
                    None => !ids.is_empty(),
                },
            )
            .await?;
        let model_id = match &p.model {
            Some(w) => ids.iter().find(|id| *id == w).cloned(),
            None => ids.first().cloned(),
        };
        report.push(match &model_id {
            Some(id) => check(
                checks::MODELS,
                true,
                format!("model id: {id}; endpoint: {url}"),
            ),
            None => check(
                checks::MODELS,
                false,
                format!(
                    "GET {models_url} with the key did not list {} after {attempts} attempt(s) \
                     (curl exit {}); listed: {}",
                    p.model.as_deref().unwrap_or("any model"),
                    out.exit_code,
                    if ids.is_empty() {
                        "nothing".to_owned()
                    } else {
                        ids.join(", ")
                    }
                ),
            ),
        });

        // inference, streaming
        if let Some(id) = &model_id {
            let body = |stream: bool| {
                let mut body = serde_json::json!({
                    "model": id,
                    "messages": [{"role": "user", "content": "Hi there!"}],
                    "max_tokens": 8,
                });
                if stream && let Some(map) = body.as_object_mut() {
                    map.insert("stream".to_owned(), serde_json::Value::Bool(true));
                }
                vec![
                    format!("{url}/chat/completions"),
                    "-H".to_owned(),
                    "Content-Type: application/json".to_owned(),
                    "-d".to_owned(),
                    body.to_string(),
                ]
            };
            let chat = step
                .run(Self::with_key(self.curl(&[], 300), body(false), key, 330))
                .await?;
            let choices = if chat.success() {
                choices_count(&chat.stdout).unwrap_or(0)
            } else {
                0
            };
            report.push(check(
                checks::INFERENCE,
                choices > 0,
                format!(
                    "chat completion through the proxy returned {choices} choice(s) (curl exit \
                     {}); model id: {id}",
                    chat.exit_code
                ),
            ));
            let stream = step
                .run(Self::with_key(
                    self.curl(&["--no-buffer"], 300),
                    body(true),
                    key,
                    330,
                ))
                .await?;
            let (events, done) = stream_summary(&stream.stdout);
            report.push(check(
                checks::STREAMING,
                stream.success() && events >= 2 && done,
                format!(
                    "stream returned {events} data line(s), [DONE] {} (curl exit {})",
                    if done { "received" } else { "missing" },
                    stream.exit_code
                ),
            ));
        } else {
            for name in [checks::INFERENCE, checks::STREAMING] {
                report.push(check(
                    name,
                    false,
                    "not attempted: the models check gave no model id".to_owned(),
                ));
            }
        }

        // autostart_enabled
        let nginx_enabled = step
            .run(GuestCommand::new(["systemctl", "is-enabled", "nginx"]).timeout(60))
            .await?;
        let nginx_startup = printable(nginx_enabled.stdout.trim());
        let services = step
            .run(GuestCommand::new(["snap", "services", snap]).timeout(60))
            .await?;
        let rows = if services.success() {
            parse_snap_services(&services.stdout, snap)
        } else {
            Vec::new()
        };
        let snap_enabled = snap_autostart(&rows, snap);
        report.push(check(
            checks::AUTOSTART_ENABLED,
            nginx_startup == "enabled" && snap_enabled,
            format!(
                "nginx: {nginx_startup}; snap services: {}",
                if rows.is_empty() {
                    "none listed".to_owned()
                } else {
                    rows.iter()
                        .map(|(name, startup, _)| format!("{name} {startup}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ),
        ));

        let checks = report
            .into_iter()
            .map(|c| HealthCheck {
                detail: step.clean(&c.detail),
                ..c
            })
            .collect();
        Ok(HealthReport { checks, checked_at })
    }

    async fn prepare_capture(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let p = parse_params("prepare_capture", &ctx.params)?;
        let mut step = Step::new(ctx, "prepare_capture");
        let snap = p.snap.as_str();

        // Seal first: if a later command fails, the key is already gone.
        put(
            &mut step,
            ctx,
            AUTH_FILE,
            SEALED_AUTH.as_bytes().to_vec(),
            0o600,
        )
        .await?;
        sudo_ok(&mut step, &["rm", "-f", TLS_CERT_FILE, TLS_KEY_FILE], 30).await?;
        let read_back = sudo_ok(&mut step, &["cat", AUTH_FILE], 30).await?;
        if read_back.stdout.contains("Bearer") {
            return Err(step.err(
                FailureClass::Health,
                &format!(
                    "{AUTH_FILE} still holds a key after sealing; the guest must not be captured"
                ),
            ));
        }
        // Stopped, not disabled: both start by themselves on a restored
        // instance. Without a key the proxy answers 401 to everything.
        sudo_ok(&mut step, &["snap", "stop", snap], 300).await?;
        sudo_ok(&mut step, &["systemctl", "stop", "nginx"], 120).await?;
        sudo_ok(
            &mut step,
            &["cloud-init", "clean", "--logs", "--machine-id"],
            120,
        )
        .await?;
        step.run_ok(GuestCommand::new(["sync"]).timeout(300))
            .await?;
        step.note(
            "sealed: the snapshot contains no API key and no TLS files; the key is injected by \
             restore_finalize at deploy time",
        );
        step.note(
            "snap and nginx are stopped and stay enabled; machine-id and cloud-init state were \
             reset; snapd's own device identity is not changed",
        );
        Ok(step.finish(true))
    }

    async fn restore_finalize(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let p = parse_params("restore_finalize", &ctx.params)?;
        let secrets = secrets("restore_finalize", ctx, self.supplied_certificate())?;
        let mut step = Step::new(ctx, "restore_finalize");
        let p = Self::with_backend(&mut step, p).await?;
        let snap = p.snap.as_str();

        self.apply_proxy(&mut step, ctx, &p, &secrets).await?;
        Self::start_services(&mut step, snap).await?;
        Self::apply_firewall(&mut step, ctx, &p).await?;
        if p.reselect_engine {
            let help = step
                .run(GuestCommand::new([snap, "--help"]).timeout(60))
                .await?;
            let commands = if help.success() {
                help_commands(&help.stdout)
            } else {
                Vec::new()
            };
            require_assume_yes(&mut step, snap, &commands, "use-engine").await?;
            sudo_ok(
                &mut step,
                &[snap, "use-engine", "--auto", "--assume-yes"],
                SELECT_TIMEOUT_SECS,
            )
            .await?;
        } else {
            step.note("reselect_engine=false: the engine chosen at build time is kept");
        }
        Ok(step.finish(true))
    }

    async fn discover_endpoints(
        &self,
        ctx: &InstallContext,
    ) -> Result<Vec<EndpointDef>, InstallError> {
        let p = parse_params("discover_endpoints", &ctx.params)?;
        Ok(vec![EndpointDef {
            name: "openai".to_owned(),
            scheme: if self.tls {
                Scheme::Https
            } else {
                Scheme::Http
            },
            port: p.public_port,
            base_path: "/v1".to_owned(),
        }])
    }

    async fn facts(&self, ctx: &InstallContext) -> Result<BTreeMap<String, String>, InstallError> {
        let p = parse_params("facts", &ctx.params)?;
        let mut step = Step::new(ctx, "facts");
        let p = Self::with_backend(&mut step, p).await?;
        let snap = p.snap.as_str();
        let mut facts = BTreeMap::new();
        let mut put_fact = |key: &str, value: &str| {
            if let Some(value) = fact_value(value) {
                facts.insert(key.to_owned(), value);
            }
        };

        let os = probe_os(&mut step).await?;
        put_fact(fact::OS, &os.id);
        put_fact(fact::OS_VERSION, &os.version_id);
        let kernel = step
            .run_ok(GuestCommand::new(["uname", "-r"]).timeout(30))
            .await?;
        put_fact(fact::KERNEL, &kernel.stdout);
        put_fact(fact::ARCHITECTURE, &probe_arch(&mut step).await?);
        if p.gpu == Gpu::Nvidia {
            match probe_gpu(&mut step).await? {
                Ok((name, driver)) => {
                    put_fact(fact::GPU_NAME, &name);
                    put_fact(fact::NVIDIA_DRIVER, &driver);
                }
                Err(reason) => {
                    return Err(contract(&step, &format!("GPU facts are unknown: {reason}")));
                }
            }
        }
        let Some(row) = snap_installed(&mut step, snap).await? else {
            return Err(step.err(
                FailureClass::Health,
                &format!("snap {snap} is not installed; there are no facts to record"),
            ));
        };
        put_fact(fact::SNAP, snap);
        put_fact(fact::SNAP_VERSION, &row.version);
        put_fact(fact::SNAP_REVISION, &row.revision);
        put_fact(fact::SNAP_CHANNEL, &row.tracking);
        let status = status_of(&mut step, snap).await?;
        if let Some(engine) = &status.engine {
            put_fact(fact::ENGINE, engine);
        }
        if let Some(model) = &status.model {
            put_fact(fact::MODEL, model);
        }

        let probe = step
            .run_ok(
                GuestCommand::new(["python3", "-", snap])
                    .sudo()
                    .stdin_secret(SecretString::from(WEIGHTS_PROBE.to_owned()))
                    .timeout(3600),
            )
            .await?;
        let parsed: Option<serde_json::Value> = serde_json::from_str(probe.stdout.trim()).ok();
        let hex = |name: &str| {
            parsed
                .as_ref()
                .and_then(|v| v.get(name)?.as_str())
                .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_owned)
        };
        let count = parsed
            .as_ref()
            .and_then(|v| v.get("count")?.as_u64())
            .unwrap_or(0);
        let Some(fingerprint) = hex("fingerprint").filter(|_| count > 0) else {
            return Err(contract(
                &step,
                &format!(
                    "the weights of snap {snap} could not be fingerprinted: the probe found \
                     {count} file(s) in {SNAPS_DIR}"
                ),
            ));
        };
        put_fact(fact::WEIGHTS_FINGERPRINT, &fingerprint);
        if let Some(checksum) = hex("checksum") {
            put_fact(fact::MODEL_CHECKSUM, &checksum);
        }

        let boot = step
            .run_ok(GuestCommand::new(["cat", "/proc/sys/kernel/random/boot_id"]).timeout(30))
            .await?;
        put_fact(fact::BOOT_ID, &boot.stdout);
        put_fact(fact::BACKEND_PORT, &p.backend_port.to_string());

        if self.tls {
            // Absent on a sealed guest: the certificate is installed by
            // configure and restore_finalize.
            let shown = step
                .run(GuestCommand::new(["cat", TLS_CERT_FILE]).sudo().timeout(30))
                .await?;
            let pem = shown.stdout.trim();
            let well_formed = shown.success()
                && pem.len() <= 16 * 1024
                && pem.starts_with("-----BEGIN CERTIFICATE-----")
                && pem.ends_with("-----END CERTIFICATE-----")
                && pem.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | ' ' | '\n')
                });
            if well_formed {
                facts.insert(fact::TLS_CERTIFICATE_PEM.to_owned(), format!("{pem}\n"));
                let digest = step
                    .run(
                        GuestCommand::new([
                            "openssl",
                            "x509",
                            "-in",
                            TLS_CERT_FILE,
                            "-noout",
                            "-fingerprint",
                            "-sha256",
                        ])
                        .sudo()
                        .timeout(30),
                    )
                    .await?;
                let hex: String = digest
                    .stdout
                    .rsplit('=')
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .filter(char::is_ascii_hexdigit)
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                if digest.success() && hex.len() == 64 {
                    facts.insert(fact::TLS_CERTIFICATE_SHA256.to_owned(), hex);
                }
            }
        }
        Ok(facts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(extra: &[(&str, &str)]) -> Result<Params, InstallError> {
        let mut raw: BTreeMap<String, String> = [
            ("snap", "qwen3-6"),
            ("backend_port", "8330"),
            ("public_port", "8443"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
        for (k, v) in extra {
            raw.insert((*k).to_owned(), (*v).to_owned());
        }
        parse_params("preflight", &raw)
    }

    #[test]
    fn defaults_and_ranges() {
        let p = params(&[]).unwrap();
        assert_eq!(p.gpu, Gpu::Nvidia);
        assert!(p.nvidia_userspace && p.ufw && !p.reselect_engine);
        assert_eq!(p.engine, Engine::Auto);
        assert_eq!(p.listen_address, "0.0.0.0");
        assert_eq!(p.local_host(), "127.0.0.1");
        assert_eq!((p.ssh_port, p.min_free_disk_gb), (22, 40));
        assert_eq!(
            (p.startup_timeout_secs, p.request_timeout_secs),
            (1200, 3600)
        );
        assert_eq!(p.poll_attempts(), 120);
        assert!(
            params(&[("reselect_engine", "true")])
                .unwrap()
                .reselect_engine
        );
        assert!(
            !params(&[("reselect_engine", "false")])
                .unwrap()
                .reselect_engine
        );
        assert!(params(&[("reselect_engine", "yes")]).is_err());
        assert!(params(&[("startup_timeout_secs", "59")]).is_err());
        assert!(params(&[("startup_timeout_secs", "7201")]).is_err());
        assert!(params(&[("request_timeout_secs", "86400")]).is_ok());
        assert!(params(&[("listen_address", "::")]).is_err());
        assert!(params(&[("engine", "--auto")]).is_err());
        assert!(params(&[("model", "-x")]).is_err());
        assert!(params(&[("management_port", "8330")]).is_err());
        assert_eq!(
            params(&[("listen_address", "10.0.0.5")])
                .unwrap()
                .local_host(),
            "10.0.0.5"
        );
    }

    #[test]
    fn api_key_charset_and_length() {
        assert!(is_api_key("abcdefghijklmnop"));
        assert!(is_api_key("sk-ABC.def_ghi~jkl+mno/pqr="));
        assert!(!is_api_key("short"));
        assert!(!is_api_key("abcdefghijklmno\"p"));
        assert!(!is_api_key("abcdefghijklmnop;"));
        assert!(!is_api_key("abcdefghijklm nop"));
        assert!(!is_api_key(&"a".repeat(257)));
        assert!(!is_api_key(WRONG_KEY));
    }

    #[test]
    fn help_is_read_by_words() {
        let help = "Usage:\n  gemma3 [command]\n\nAvailable Commands:\n  chat        Chat\n  use-engine  Select an engine\n  use-model   Select a model\n\nFlags:\n  -h, --help   help\n";
        let commands = help_commands(help);
        assert!(commands.contains(&"use-engine".to_owned()));
        assert!(commands.contains(&"use-model".to_owned()));
        assert!(!commands.iter().any(|c| c.starts_with('-')));
        assert!(help_has_flag(
            "      --assume-yes   Assume yes",
            "--assume-yes"
        ));
        assert!(help_has_flag("  [--auto|--assume-yes]", "--assume-yes"));
        assert!(!help_has_flag("  --assume-yes-not", "--assume-yes"));
        assert!(!help_has_flag("  --auto", "--assume-yes"));
    }

    #[test]
    fn keys_and_engines_are_first_words() {
        let keys = config_keys(
            "Key              Value\nhttp.host        127.0.0.1\nhttp.port        8330\nwebui.http.port  8331\n",
        );
        assert_eq!(keys, ["http.host", "http.port", "webui.http.port"]);
        let engines = engine_names(
            "ENGINE      VENDOR  COMPAT\ncpu-avx2    intel   yes\nnvidia-gpu  nvidia  yes\n",
        );
        assert_eq!(engines, ["cpu-avx2", "nvidia-gpu"]);
        assert!(is_cpu_engine("cpu-avx2"));
        assert!(is_cpu_engine("cpu"));
        assert!(is_cpu_engine("intel-cpu"));
        assert!(!is_cpu_engine("nvidia-gpu"));
        assert!(!is_cpu_engine("cpuless-gpu"));
    }

    #[test]
    fn nvidia_smi_line() {
        assert_eq!(
            parse_nvidia_smi("NVIDIA L4, 580.95.05\n"),
            Some(("NVIDIA L4".to_owned(), "580.95.05".to_owned()))
        );
        assert!(parse_nvidia_smi("everything is fine\n").is_none());
        assert!(parse_nvidia_smi("L4, $(reboot)\n").is_none());
        assert_eq!(driver_major("580.95.05"), Some(580));
        assert_eq!(fact_value(" a;b\u{7}c "), Some("a_b_c".to_owned()));
        assert_eq!(fact_value("  "), None);
    }

    #[test]
    fn listeners_and_loopback() {
        let ss = "LISTEN 0 511 0.0.0.0:8443 0.0.0.0:*\nLISTEN 0 128 127.0.0.1:8330 0.0.0.0:*\nLISTEN 0 4096 127.0.0.53%lo:53 0.0.0.0:*\nLISTEN 0 128 [::1]:8331 [::]:*\nLISTEN 0 128 *:22 *:*\n";
        let l = parse_listeners(ss);
        assert_eq!(l.len(), 5);
        assert!(l.contains(&("0.0.0.0".to_owned(), 8443)));
        assert!(l.contains(&("127.0.0.53".to_owned(), 53)));
        assert!(is_loopback_address("127.0.0.1"));
        assert!(is_loopback_address("[::1]"));
        assert!(!is_loopback_address("0.0.0.0"));
        assert!(!is_loopback_address("*"));
        assert!(!is_loopback_address("[::]"));
    }

    #[test]
    fn ufw_rules() {
        let s = parse_ufw_status(
            "Status: active\n\nTo                         Action      From\n--                         ------      ----\n22/tcp                     ALLOW       Anywhere\n8443/tcp                   ALLOW       Anywhere\n9000:9010/tcp              ALLOW       Anywhere\n8330/tcp                   DENY        Anywhere\n22/tcp (v6)                ALLOW       Anywhere (v6)\n",
        );
        assert!(s.active && !s.allow_all);
        assert!(s.allows(22) && s.allows(8443) && s.allows(9005));
        assert!(!s.allows(8330));
        assert!(!parse_ufw_status("Status: inactive\n").active);
        assert!(parse_ufw_status("Anywhere ALLOW 203.0.113.9\n").allows(8330));
    }

    #[test]
    fn changes_services_files_and_streams() {
        assert!(change_in_progress(
            "ID  Status  Spawn  Ready  Summary\n7  Doing  today at 10:00 UTC  -  Install component\n"
        ));
        assert!(!change_in_progress(
            "ID  Status  Spawn  Ready  Summary\n7  Done  today  today  Install \"qwen3-6\" snap\n"
        ));
        let rows = parse_snap_services(
            "Service         Startup   Current  Notes\nqwen3-6.server  enabled   active   -\nother.server  disabled  inactive  -\n",
            "qwen3-6",
        );
        assert_eq!(rows.len(), 1);
        assert!(snap_autostart(&rows, "qwen3-6"));
        assert!(!snap_autostart(&[], "qwen3-6"));
        assert!(is_snap_file("qwen3-6_12.snap", "qwen3-6"));
        assert!(is_snap_file("qwen3-6+model-35b_3.comp", "qwen3-6"));
        assert!(!is_snap_file("qwen3-60_1.snap", "qwen3-6"));
        assert!(!is_snap_file("core24_100.snap", "qwen3-6"));
        assert_eq!(
            stream_summary("data: {\"a\":1}\n\ndata: {\"a\":2}\n\ndata: [DONE]\n"),
            (3, true)
        );
        assert_eq!(
            stream_summary("data: {\"a\":1}\ndata: {\"a\":2}\n"),
            (2, false)
        );
        assert_eq!(
            model_ids(r#"{"data":[{"id":"a"},{"id":"b c"},{"id":"d"}]}"#),
            ["a", "d"]
        );
    }

    #[test]
    fn nginx_configuration_text() {
        let p = params(&[("request_timeout_secs", "900")]).unwrap();
        let plain = render_nginx(&p, false);
        assert!(plain.contains("    listen 0.0.0.0:8443;\n"));
        assert!(plain.contains("if ($scwc_auth_ok = 0) { return 401; }"));
        assert!(plain.contains("proxy_pass http://127.0.0.1:8330;"));
        assert!(plain.contains("proxy_buffering off;"));
        assert!(plain.contains("proxy_read_timeout 900s;"));
        assert!(plain.contains("include /etc/scaleway-client/inference/auth.conf;"));
        assert!(!plain.contains("ssl"));
        let tls = render_nginx(&p, true);
        assert!(tls.contains("    listen 0.0.0.0:8443 ssl;\n"));
        assert!(tls.contains("ssl_certificate /etc/scaleway-client/inference/tls.crt;"));
        assert!(tls.contains("ssl_certificate_key /etc/scaleway-client/inference/tls.key;"));
        assert_eq!(
            auth_line(&SecretString::from("abcdefghijklmnop".to_owned())).expose_secret(),
            "\"Bearer abcdefghijklmnop\" 1;\n"
        );
    }
}
