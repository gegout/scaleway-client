//! Guest execution (design-v2 section 6): file transfer, synchronous
//! commands, detached and persistent jobs, health probes and tunnels.
//!
//! Everything here works on a [`GuestTarget`] the caller built for a
//! deployment this client owns. Nothing here knows about deployments.
//!
//! Rules this module keeps:
//!
//! * Workloads are untrusted. Guest output is data (SEC-05): it is redacted,
//!   bounded and returned. Nothing a guest prints is executed or followed.
//! * User scripts, argument vectors, environment values and working
//!   directories are *data*. They travel as files or as separate arguments.
//!   They are never spliced into shell text.
//! * The only shell text the client sends is fixed: [`RUN_WRAPPER`],
//!   [`TCP_PROBE`] and the uploaded [`JOB_HELPER`]. They are parameterized
//!   only by positional arguments.
//! * Environment values (plain and secret) are written to a 0600 file on the
//!   guest and read from there. They never appear in an argument vector, in
//!   a result, in a log line or in the local state (INV-5).

use crate::error::{AppError, AppResult};
use crate::lifecycle::deploy::store_error;
use crate::ports::*;
use crate::redact::{redact_values, sanitize};
use scwc_domain::{DeploymentId, HealthCheck, HealthReport, OperationId, Timestamp};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

// --- guest layout -----------------------------------------------------------------

/// Directory on the guest that belongs to this client.
pub const GUEST_BASE_DIR: &str = "/var/lib/scaleway-client";
/// One sub-directory per job, named by the job UUID.
pub const JOBS_DIR: &str = "/var/lib/scaleway-client/jobs";
/// Where [`JOB_HELPER`] is installed on the guest.
pub const JOB_HELPER_PATH: &str = "/var/lib/scaleway-client/scwc-job-helper.sh";
/// The guest-side job helper. Fixed text, uploaded unchanged.
pub const JOB_HELPER: &str = include_str!("guest/job-helper.sh");
/// Kind of the local document that records one job (key: the job UUID).
pub const JOB_DOCUMENT_KIND: &str = "guest.job";

/// Fixed wrapper of a synchronous run, passed to `bash -c`. Arguments:
/// `$1` environment file or `-`, `$2` working directory or `-`, then the
/// command. The environment file holds `NAME=VALUE` lines; each value is
/// exported as it is, never evaluated, and the file is removed before the
/// command starts.
pub const RUN_WRAPPER: &str = r#"envfile="$1"; cwd="$2"; shift 2
if [ "$envfile" != - ]; then
  while IFS= read -r line || [ -n "$line" ]; do
    [ -n "$line" ] || continue
    export "$line"
  done < "$envfile" || exit 125
  rm -f -- "$envfile"
fi
if [ "$cwd" != - ]; then cd -- "$cwd" || exit 125; fi
exec "$@""#;

/// Fixed TCP probe, passed to `bash -c`. `$1` is the port.
pub const TCP_PROBE: &str = r#"exec 3<>"/dev/tcp/127.0.0.1/$1""#;

// --- limits -----------------------------------------------------------------------

/// Largest script text of a run or a job.
pub const MAX_SCRIPT_BYTES: usize = 1024 * 1024;
/// Largest argument vector (sum of the argument lengths).
pub const MAX_ARGV_BYTES: usize = 128 * 1024;
/// Largest environment file.
pub const MAX_ENV_BYTES: usize = 64 * 1024;
/// Largest upload or download unless the caller asks for less.
pub const DEFAULT_MAX_TRANSFER_BYTES: u64 = 1024 * 1024 * 1024;
/// Largest piece of a job log returned by one call.
pub const MAX_LOG_CHUNK_BYTES: u64 = 48 * 1024;
/// Most lines of a job log returned by one call.
pub const MAX_LOG_CHUNK_LINES: u64 = 300;
/// Longest synchronous run.
pub const MAX_RUN_TIMEOUT_SECS: u64 = 86_400;
/// Longest job timeout (30 days).
pub const MAX_JOB_TIMEOUT_SECS: u64 = 30 * 86_400;
/// Seconds between TERM and KILL when a job is cancelled.
pub const CANCEL_GRACE_SECS: u64 = 10;

const MAX_OUTPUT_LINES: usize = 400;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const HELPER_TIMEOUT_SECS: u64 = 60;

// --- requests and results ---------------------------------------------------------

/// What to execute: an argument vector, or script text for `bash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workload {
    Argv(Vec<String>),
    Script(String),
}

/// One synchronous command.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub workload: Workload,
    pub sudo: bool,
    /// Absolute directory on the guest.
    pub working_dir: Option<String>,
    /// Enforced on the guest with `timeout`. 1..=86400.
    pub timeout_secs: u64,
    pub env: BTreeMap<String, String>,
    pub secret_env: BTreeMap<String, SecretString>,
}

impl RunRequest {
    fn new(workload: Workload) -> Self {
        Self {
            workload,
            sudo: false,
            working_dir: None,
            timeout_secs: 120,
            env: BTreeMap::new(),
            secret_env: BTreeMap::new(),
        }
    }
    pub fn argv<I, S>(argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::new(Workload::Argv(argv.into_iter().map(Into::into).collect()))
    }
    /// Script text. It goes to `bash -s` on standard input.
    pub fn script(text: impl Into<String>) -> Self {
        Self::new(Workload::Script(text.into()))
    }
    pub fn sudo(mut self, sudo: bool) -> Self {
        self.sudo = sudo;
        self
    }
    pub fn working_dir(mut self, dir: impl Into<String>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }
    pub fn timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }
    pub fn secret_env(mut self, name: impl Into<String>, value: SecretString) -> Self {
        self.secret_env.insert(name.into(), value);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunResult {
    pub exit_code: i32,
    /// Redacted, bounded output. Untrusted data (SEC-05).
    pub stdout: String,
    pub stderr: String,
    /// The guest-side `timeout` ended the command.
    pub timed_out: bool,
    /// Output was cut to the bound.
    pub truncated: bool,
    /// Things the caller should know, such as an environment file that
    /// could not be removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// A job identifier: a lowercase, hyphenated UUID. This is the only value
/// that parameterizes guest paths and unit names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct JobId(String);

impl JobId {
    pub fn generate() -> Self {
        Self(OperationId::generate().to_string())
    }

    pub fn parse(value: &str) -> AppResult<Self> {
        let bytes = value.as_bytes();
        let shape_ok = bytes.len() == 36
            && bytes.iter().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => *b == b'-',
                _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
            });
        if shape_ok {
            Ok(Self(value.to_owned()))
        } else {
            Err(AppError::usage(
                "a job id is a lowercase UUID such as 123e4567-e89b-42d3-a456-426614174000",
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The job directory on the guest.
    pub fn guest_dir(&self) -> String {
        format!("{JOBS_DIR}/{}", self.0)
    }

    /// The systemd unit of a persistent job.
    pub fn unit_name(&self) -> String {
        format!("scwc-job-{}.service", self.0)
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for JobId {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value).map_err(|e| e.message)
    }
}

impl From<JobId> for String {
    fn from(id: JobId) -> Self {
        id.0
    }
}

/// One asynchronous job.
#[derive(Debug, Clone)]
pub struct JobRequest {
    /// Label for people: 1 to 64 of `A-Z a-z 0-9 . _ -`.
    pub name: String,
    pub workload: Workload,
    /// `true` runs the job as root. Otherwise it runs as the SSH user.
    pub sudo: bool,
    pub working_dir: Option<String>,
    /// Enforced on the guest with `timeout`. `None`: no limit.
    pub timeout_secs: Option<u64>,
    /// Install the job as a systemd unit that survives a reboot.
    pub persistent: bool,
    pub env: BTreeMap<String, String>,
    pub secret_env: BTreeMap<String, SecretString>,
}

impl JobRequest {
    fn new(name: impl Into<String>, workload: Workload) -> Self {
        Self {
            name: name.into(),
            workload,
            sudo: false,
            working_dir: None,
            timeout_secs: None,
            persistent: false,
            env: BTreeMap::new(),
            secret_env: BTreeMap::new(),
        }
    }
    pub fn argv<I, S>(name: impl Into<String>, argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::new(
            name,
            Workload::Argv(argv.into_iter().map(Into::into).collect()),
        )
    }
    pub fn script(name: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(name, Workload::Script(text.into()))
    }
    pub fn sudo(mut self, sudo: bool) -> Self {
        self.sudo = sudo;
        self
    }
    pub fn working_dir(mut self, dir: impl Into<String>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }
    pub fn timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = Some(secs);
        self
    }
    pub fn persistent(mut self, persistent: bool) -> Self {
        self.persistent = persistent;
        self
    }
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }
    pub fn secret_env(mut self, name: impl Into<String>, value: SecretString) -> Self {
        self.secret_env.insert(name.into(), value);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Unknown,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Unknown => "unknown",
        }
    }

    /// No further change is expected without a new action.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::TimedOut
        )
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The local record of a job. It holds no environment value, no script and
/// no argument: those exist only on the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestJob {
    pub id: JobId,
    pub deployment: DeploymentId,
    pub name: String,
    pub persistent: bool,
    pub created_at: Timestamp,
    pub last_known_state: JobState,
    pub timeout_secs: Option<u64>,
    /// The job runs as root (`sudo` in the request).
    #[serde(default)]
    pub run_as_root: bool,
    #[serde(default)]
    pub updated_at: Timestamp,
    /// The job directory (and unit) was removed from the guest.
    #[serde(default)]
    pub removed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStatus {
    pub job_id: JobId,
    pub state: JobState,
    pub exit_code: Option<i32>,
    pub started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
    pub persistent: bool,
    /// Why the state is what it is, when that is not obvious.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLogChunk {
    /// Redacted log text. Untrusted data (SEC-05).
    pub text: String,
    /// Byte offset of this chunk in the log.
    pub offset: u64,
    /// Pass this as the offset of the next call.
    pub next_offset: u64,
    /// Size of the whole log, in bytes, when the chunk was read.
    pub size: u64,
    /// The log holds more after `next_offset`.
    pub truncated: bool,
}

/// One health probe, executed on the guest against 127.0.0.1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Probe {
    /// Healthy when the script exits 0.
    Command { script: String, timeout_secs: u64 },
    /// Healthy when the port accepts a connection.
    Tcp { port: u16 },
    /// Healthy when `GET http://127.0.0.1:<port><path>` answers `expect_status`.
    Http {
        port: u16,
        path: String,
        expect_status: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthWait {
    /// The last round of checks.
    pub report: HealthReport,
    /// Rounds executed (1 + retries used).
    pub attempts: u32,
}

// --- validation -------------------------------------------------------------------

fn check_remote_path(what: &str, path: &str) -> AppResult<()> {
    if !path.starts_with('/') {
        return Err(AppError::usage(format!(
            "{what} must be an absolute path on the guest"
        )));
    }
    if path.len() > 4096 || path.contains(['\0', '\n', '\r']) {
        return Err(AppError::usage(format!(
            "{what} must not hold a NUL or a line break and is at most 4096 bytes"
        )));
    }
    Ok(())
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 128
}

/// Build the environment file: one `NAME=VALUE` line per variable. Returns
/// `None` when there is no variable. Error messages name the variable and
/// never show a value.
fn env_file(
    env: &BTreeMap<String, String>,
    secret_env: &BTreeMap<String, SecretString>,
) -> AppResult<Option<Vec<u8>>> {
    if env.is_empty() && secret_env.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::new();
    let mut add = |name: &str, value: &str| -> AppResult<()> {
        if !valid_env_name(name) {
            return Err(AppError::usage(
                "an environment variable name starts with a letter or `_` and holds only \
                 letters, digits and `_` (at most 128)",
            ));
        }
        if value.contains(['\n', '\r', '\0']) {
            return Err(AppError::usage(format!(
                "environment variable {name} holds a line break or NUL; that is not supported"
            )));
        }
        out.extend_from_slice(name.as_bytes());
        out.push(b'=');
        out.extend_from_slice(value.as_bytes());
        out.push(b'\n');
        Ok(())
    };
    for (name, value) in env {
        if secret_env.contains_key(name) {
            return Err(AppError::usage(format!(
                "environment variable {name} is given both as plain and as secret"
            )));
        }
        add(name, value)?;
    }
    for (name, value) in secret_env {
        add(name, value.expose_secret())?;
    }
    if out.len() > MAX_ENV_BYTES {
        return Err(AppError::usage(format!(
            "the environment is larger than {MAX_ENV_BYTES} bytes"
        )));
    }
    Ok(Some(out))
}

fn check_workload(workload: &Workload) -> AppResult<()> {
    match workload {
        Workload::Argv(argv) => {
            if argv.is_empty() || argv[0].is_empty() {
                return Err(AppError::usage("the command is empty"));
            }
            if argv.iter().any(|a| a.contains('\0')) {
                return Err(AppError::usage("an argument holds a NUL character"));
            }
            if argv.iter().map(String::len).sum::<usize>() > MAX_ARGV_BYTES {
                return Err(AppError::usage(format!(
                    "the command is larger than {MAX_ARGV_BYTES} bytes; upload a script instead"
                )));
            }
        }
        Workload::Script(text) => {
            if text.trim().is_empty() {
                return Err(AppError::usage("the script is empty"));
            }
            if text.len() > MAX_SCRIPT_BYTES {
                return Err(AppError::usage(format!(
                    "the script is larger than {MAX_SCRIPT_BYTES} bytes"
                )));
            }
            if text.contains('\0') {
                return Err(AppError::usage("the script holds a NUL character"));
            }
        }
    }
    Ok(())
}

fn check_job_name(name: &str) -> AppResult<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(AppError::usage(
            "a job name is 1 to 64 characters of A-Z a-z 0-9 . _ -",
        ))
    }
}

fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 32
        && !user.starts_with('-')
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn secret_values(secret_env: &BTreeMap<String, SecretString>) -> Vec<&str> {
    secret_env.values().map(|v| v.expose_secret()).collect()
}

/// Guest output is data: redact known secret values, then credential-like
/// patterns line by line, and bound lines and bytes. Returns the text and
/// whether something was cut.
fn clean_output(text: &str, secrets: &[&str]) -> (String, bool) {
    let redacted = redact_values(text, secrets);
    let mut out = String::new();
    let mut truncated = false;
    for (n, line) in redacted.lines().enumerate() {
        let line = sanitize(line);
        if n >= MAX_OUTPUT_LINES || out.len() + line.len() + 1 > MAX_OUTPUT_BYTES {
            truncated = true;
            break;
        }
        if n > 0 {
            out.push('\n');
        }
        out.push_str(&line);
    }
    (out, truncated)
}

/// The first non-empty line, short enough for a one-line detail.
fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty());
    let clean = sanitize(line.unwrap_or(""));
    clean.chars().take(200).collect()
}

fn guest_error(what: &str, e: &GuestError, secrets: &[&str]) -> AppError {
    AppError::from_class(e.class, redact_values(&format!("{what}: {e}"), secrets))
}

// --- helper output ------------------------------------------------------------------

/// Facts printed by `scwc-job-helper.sh status`. Unknown keys and values
/// that are not plain numbers are ignored: the guest is not trusted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct JobFacts {
    exists: bool,
    persistent: bool,
    cancelled: bool,
    alive: bool,
    started: Option<i64>,
    finished: Option<i64>,
    exit: Option<i32>,
    timeout: Option<i64>,
}

fn parse_facts(stdout: &str) -> JobFacts {
    let mut facts = JobFacts::default();
    for line in stdout.lines().take(32) {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        if value.is_empty() || value.len() > 12 || !value.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let number: Option<i64> = value.parse().ok();
        match key {
            "exists" => facts.exists = value == "1",
            "persistent" => facts.persistent = value == "1",
            "cancelled" => facts.cancelled = value == "1",
            "alive" => facts.alive = value == "1",
            "started" => facts.started = number,
            "finished" => facts.finished = number,
            "exit" => facts.exit = number.and_then(|n| i32::try_from(n).ok()),
            "timeout" => facts.timeout = number,
            _ => {}
        }
    }
    facts
}

fn derive_status(id: &JobId, facts: &JobFacts) -> JobStatus {
    let mut status = JobStatus {
        job_id: id.clone(),
        state: JobState::Unknown,
        exit_code: facts.exit,
        started_at: facts.started.map(Timestamp),
        finished_at: facts.finished.map(Timestamp),
        persistent: facts.persistent,
        detail: None,
    };
    if !facts.exists {
        status.exit_code = None;
        status.detail = Some("the guest has no such job".to_owned());
        return status;
    }
    let timeout = facts.timeout.unwrap_or(0);
    let ran_for = match (facts.started, facts.finished) {
        (Some(s), Some(f)) => f.saturating_sub(s),
        _ => 0,
    };
    status.state = match facts.exit {
        // A recorded exit code wins: the job ended by itself.
        Some(0) => JobState::Succeeded,
        Some(124) if timeout > 0 => JobState::TimedOut,
        // 137: `timeout` had to send KILL after TERM.
        Some(137) if timeout > 0 && ran_for >= timeout => JobState::TimedOut,
        Some(_) if facts.alive && facts.persistent => {
            status.detail = Some("the unit is restarting after a failure".to_owned());
            JobState::Running
        }
        Some(_) => JobState::Failed,
        None if facts.alive => JobState::Running,
        None if facts.cancelled => JobState::Cancelled,
        None if facts.started.is_some() => {
            status.detail = Some(
                "the job process ended without recording an exit code (killed, or the guest \
                 rebooted)"
                    .to_owned(),
            );
            JobState::Failed
        }
        None => {
            status.detail = Some("the job directory exists but the job was never started".into());
            JobState::Unknown
        }
    };
    status
}

/// Parse `size=N offset=N count=N`.
fn parse_log_header(line: &str) -> Option<(u64, u64, u64)> {
    let mut size = None;
    let mut offset = None;
    let mut count = None;
    for part in line.split_whitespace() {
        let (key, value) = part.split_once('=')?;
        if value.len() > 15 || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: u64 = value.parse().ok()?;
        match key {
            "size" => size = Some(n),
            "offset" => offset = Some(n),
            "count" => count = Some(n),
            _ => return None,
        }
    }
    Some((size?, offset?, count?))
}

// --- the service ------------------------------------------------------------------

/// Guest use cases. Cheap to build and to clone.
#[derive(Clone)]
pub struct GuestService {
    guest: Arc<dyn GuestExecutor>,
    catalog: Arc<dyn CatalogRepository>,
    clock: Arc<dyn Clock>,
}

impl GuestService {
    pub fn new(
        guest: Arc<dyn GuestExecutor>,
        catalog: Arc<dyn CatalogRepository>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            guest,
            catalog,
            clock,
        }
    }

    pub fn from_ports(ports: &Ports) -> Self {
        Self::new(
            ports.guest.clone(),
            ports.catalog.clone(),
            ports.clock.clone(),
        )
    }

    // --- file transfer ------------------------------------------------------------

    /// Copy a local file or bytes to an absolute path on the guest. Returns
    /// the size sent. `max_bytes` bounds the size.
    pub async fn upload(
        &self,
        target: &GuestTarget,
        content: GuestContent,
        remote_path: &str,
        mode: u32,
        sudo: bool,
        max_bytes: u64,
    ) -> AppResult<u64> {
        check_remote_path("the remote path", remote_path)?;
        if mode > 0o7777 {
            return Err(AppError::usage(
                "the file mode must be at most 7777 (octal)",
            ));
        }
        let size = match &content {
            GuestContent::Bytes(bytes) => bytes.len() as u64,
            GuestContent::LocalFile(path) => {
                let meta = tokio::fs::metadata(path).await.map_err(|e| {
                    AppError::usage(format!(
                        "local file {} cannot be read: {e}",
                        sanitize(&path.display().to_string())
                    ))
                })?;
                if !meta.is_file() {
                    return Err(AppError::usage(format!(
                        "{} is not a regular file",
                        sanitize(&path.display().to_string())
                    )));
                }
                meta.len()
            }
        };
        if size > max_bytes {
            return Err(AppError::usage(format!(
                "the upload has {size} bytes; the limit is {max_bytes}"
            )));
        }
        self.guest
            .upload(target, content, remote_path, mode, sudo)
            .await
            .map_err(|e| guest_error("upload failed", &e, &[]))?;
        Ok(size)
    }

    /// Copy an absolute guest path to a new local file. Returns the size.
    /// An existing local file is never overwritten; a remote file larger
    /// than `max_bytes` fails and leaves no local file.
    pub async fn download(
        &self,
        target: &GuestTarget,
        remote_path: &str,
        local_path: &Path,
        max_bytes: u64,
        sudo: bool,
    ) -> AppResult<u64> {
        check_remote_path("the remote path", remote_path)?;
        if max_bytes == 0 {
            return Err(AppError::usage(
                "the download limit must be at least 1 byte",
            ));
        }
        // `symlink_metadata` also sees a dangling link. The adapter creates
        // the file exclusively, so this check is only the friendly message.
        if tokio::fs::symlink_metadata(local_path).await.is_ok() {
            return Err(AppError::usage(format!(
                "{} already exists; a download never overwrites a local file",
                sanitize(&local_path.display().to_string())
            )));
        }
        self.guest
            .download(target, remote_path, local_path, max_bytes, sudo)
            .await
            .map_err(|e| guest_error("download failed", &e, &[]))
    }

    // --- synchronous run ----------------------------------------------------------

    /// Run one command and wait for it.
    pub async fn run(&self, target: &GuestTarget, request: &RunRequest) -> AppResult<RunResult> {
        check_workload(&request.workload)?;
        if !(1..=MAX_RUN_TIMEOUT_SECS).contains(&request.timeout_secs) {
            return Err(AppError::usage(format!(
                "the timeout must be 1 to {MAX_RUN_TIMEOUT_SECS} seconds; use a job for longer work"
            )));
        }
        if let Some(dir) = &request.working_dir {
            check_remote_path("the working directory", dir)?;
        }
        let env = env_file(&request.env, &request.secret_env)?;
        let secrets = secret_values(&request.secret_env);

        // The environment file: 0600, owned by whoever runs the command.
        let env_path = match env {
            None => None,
            Some(bytes) => {
                let path = format!("/tmp/scwc-run-{}.env", JobId::generate());
                self.guest
                    .upload(
                        target,
                        GuestContent::Bytes(bytes),
                        &path,
                        0o600,
                        request.sudo,
                    )
                    .await
                    .map_err(|e| {
                        guest_error("writing the environment file failed", &e, &secrets)
                    })?;
                Some(path)
            }
        };

        let mut argv: Vec<String> = vec![
            "timeout".to_owned(),
            "--signal=TERM".to_owned(),
            "--kill-after=5".to_owned(),
            request.timeout_secs.to_string(),
            "bash".to_owned(),
            "-c".to_owned(),
            RUN_WRAPPER.to_owned(),
            "scwc-run".to_owned(),
            env_path.clone().unwrap_or_else(|| "-".to_owned()),
            request
                .working_dir
                .clone()
                .unwrap_or_else(|| "-".to_owned()),
        ];
        let mut command = match &request.workload {
            Workload::Argv(user) => {
                argv.extend(user.iter().cloned());
                GuestCommand::new(argv)
            }
            Workload::Script(text) => {
                argv.extend(["bash".to_owned(), "-s".to_owned()]);
                GuestCommand::new(argv).stdin_secret(SecretString::from(text.clone()))
            }
        }
        // The guest-side `timeout` ends the command; the local limit is a
        // backstop for a connection that hangs.
        .timeout(request.timeout_secs.saturating_add(20));
        command.sudo = request.sudo;

        let started = self.clock.now();
        let outcome = self.guest.run(target, &command).await;

        // Remove the environment file whatever happened. The wrapper has
        // normally removed it already.
        let mut warnings = Vec::new();
        if let Some(path) = &env_path {
            let mut rm = GuestCommand::new(["rm", "-f", "--", path.as_str()]).timeout(30);
            rm.sudo = request.sudo;
            let removed = matches!(self.guest.run(target, &rm).await, Ok(o) if o.success());
            if !removed {
                warnings.push(format!(
                    "the environment file {path} could not be removed from the guest; it holds \
                     the environment of this run"
                ));
            }
        }

        let output = match outcome {
            Ok(output) => output,
            Err(e) => {
                let mut error = guest_error("guest command failed", &e, &secrets);
                if let Some(w) = warnings.first() {
                    error.message = format!("{}; {w}", error.message);
                }
                return Err(error);
            }
        };
        let elapsed = self.clock.now().seconds().saturating_sub(started.seconds());
        let timed_out = output.exit_code == 124
            || (output.exit_code == 137
                && u64::try_from(elapsed).unwrap_or(0) >= request.timeout_secs);
        let (stdout, cut_out) = clean_output(&output.stdout, &secrets);
        let (stderr, cut_err) = clean_output(&output.stderr, &secrets);
        Ok(RunResult {
            exit_code: output.exit_code,
            stdout,
            stderr,
            timed_out,
            truncated: cut_out || cut_err,
            warnings,
        })
    }

    // --- jobs -----------------------------------------------------------------------

    async fn helper(
        &self,
        target: &GuestTarget,
        verb: &str,
        id: &JobId,
        numbers: &[String],
        timeout_secs: u64,
    ) -> AppResult<GuestOutput> {
        let mut argv = vec![
            "bash".to_owned(),
            JOB_HELPER_PATH.to_owned(),
            verb.to_owned(),
            id.to_string(),
        ];
        argv.extend(numbers.iter().cloned());
        let command = GuestCommand::new(argv).sudo().timeout(timeout_secs);
        self.guest
            .run(target, &command)
            .await
            .map_err(|e| guest_error("guest job helper failed", &e, &[]))
    }

    async fn put_job(&self, job: &GuestJob) -> AppResult<()> {
        let json = serde_json::to_string(job)
            .map_err(|e| AppError::failure(format!("job record cannot be encoded: {e}")))?;
        self.catalog
            .put_document(JOB_DOCUMENT_KIND, job.id.as_str(), &json, self.clock.now())
            .await
            .map_err(store_error)
    }

    /// The local record of one job.
    pub async fn get_job(&self, id: &JobId) -> AppResult<Option<GuestJob>> {
        let json = self
            .catalog
            .get_document(JOB_DOCUMENT_KIND, id.as_str())
            .await
            .map_err(store_error)?;
        match json {
            None => Ok(None),
            Some(json) => serde_json::from_str(&json)
                .map(Some)
                .map_err(|e| AppError::failure(format!("job record {id} cannot be read: {e}"))),
        }
    }

    /// Local job records, oldest first, without the removed ones. With a
    /// deployment, only its jobs. This reads the local state only.
    pub async fn list_jobs(&self, deployment: Option<&DeploymentId>) -> AppResult<Vec<GuestJob>> {
        let documents = self
            .catalog
            .list_documents(JOB_DOCUMENT_KIND)
            .await
            .map_err(store_error)?;
        let mut jobs = Vec::new();
        for (key, json) in documents {
            let job: GuestJob = serde_json::from_str(&json).map_err(|e| {
                AppError::failure(format!("job record {} cannot be read: {e}", sanitize(&key)))
            })?;
            if job.removed || deployment.is_some_and(|d| *d != job.deployment) {
                continue;
            }
            jobs.push(job);
        }
        jobs.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        Ok(jobs)
    }

    /// Start a detached job (or a systemd unit when `persistent`). The
    /// record is stored before anything reaches the guest.
    pub async fn start_job(
        &self,
        target: &GuestTarget,
        deployment: &DeploymentId,
        request: &JobRequest,
    ) -> AppResult<GuestJob> {
        check_job_name(&request.name)?;
        check_workload(&request.workload)?;
        if let Some(t) = request.timeout_secs
            && !(1..=MAX_JOB_TIMEOUT_SECS).contains(&t)
        {
            return Err(AppError::usage(format!(
                "a job timeout is 1 to {MAX_JOB_TIMEOUT_SECS} seconds"
            )));
        }
        if let Some(dir) = &request.working_dir {
            check_remote_path("the working directory", dir)?;
        }
        if !request.sudo && !valid_user(&target.user) {
            return Err(AppError::usage("invalid SSH user name"));
        }
        let env = env_file(&request.env, &request.secret_env)?;
        let secrets = secret_values(&request.secret_env);

        let id = JobId::generate();
        let now = self.clock.now();
        let mut job = GuestJob {
            id: id.clone(),
            deployment: *deployment,
            name: request.name.clone(),
            persistent: request.persistent,
            created_at: now,
            last_known_state: JobState::Unknown,
            timeout_secs: request.timeout_secs,
            run_as_root: request.sudo,
            updated_at: now,
            removed: false,
        };
        self.put_job(&job).await?;

        let started = self
            .install_and_start(target, &id, request, env, &secrets)
            .await;
        match started {
            Ok(()) => {
                job.last_known_state = JobState::Running;
                job.updated_at = self.clock.now();
                self.put_job(&job).await?;
                Ok(job)
            }
            Err(error) => {
                // Leave nothing behind: the directory may hold the
                // environment file.
                let removed = matches!(
                    self.helper(target, "remove", &id, &[], HELPER_TIMEOUT_SECS).await,
                    Ok(o) if o.success()
                );
                job.last_known_state = JobState::Failed;
                job.removed = removed;
                job.updated_at = self.clock.now();
                let recorded = self.put_job(&job).await;
                let mut error = error;
                if !removed {
                    error.message = format!(
                        "{}; the job directory {} may remain on the guest (job {id})",
                        error.message,
                        id.guest_dir()
                    );
                }
                recorded?;
                Err(error)
            }
        }
    }

    async fn install_and_start(
        &self,
        target: &GuestTarget,
        id: &JobId,
        request: &JobRequest,
        env: Option<Vec<u8>>,
        secrets: &[&str],
    ) -> AppResult<()> {
        let dir = id.guest_dir();
        let put = |path: String, bytes: Vec<u8>, mode: u32| async move {
            self.guest
                .upload(target, GuestContent::Bytes(bytes), &path, mode, true)
                .await
                .map_err(|e| guest_error("preparing the job on the guest failed", &e, secrets))
        };
        put(
            JOB_HELPER_PATH.to_owned(),
            JOB_HELPER.as_bytes().to_vec(),
            0o755,
        )
        .await?;
        match &request.workload {
            // The user script is a file. It is never part of a command line.
            Workload::Script(text) => {
                put(format!("{dir}/script"), text.clone().into_bytes(), 0o600).await?;
            }
            // NUL-separated: the runner executes it as an argument vector.
            Workload::Argv(argv) => {
                let mut bytes = Vec::new();
                for arg in argv {
                    bytes.extend_from_slice(arg.as_bytes());
                    bytes.push(0);
                }
                put(format!("{dir}/argv"), bytes, 0o600).await?;
            }
        }
        if let Some(bytes) = env {
            put(format!("{dir}/env"), bytes, 0o600).await?;
        }
        if let Some(cwd) = &request.working_dir {
            put(format!("{dir}/cwd"), format!("{cwd}\n").into_bytes(), 0o644).await?;
        }
        let run_as = if request.sudo {
            "root".to_owned()
        } else {
            target.user.clone()
        };
        let numbers = [
            request.timeout_secs.unwrap_or(0).to_string(),
            run_as,
            if request.persistent { "1" } else { "0" }.to_owned(),
        ];
        let out = self
            .helper(target, "start", id, &numbers, HELPER_TIMEOUT_SECS)
            .await?;
        if !out.success() {
            return Err(AppError::failure(format!(
                "the guest could not start the job (exit code {}): {}",
                out.exit_code,
                redact_values(&first_line(&out.stderr), secrets)
            )));
        }
        Ok(())
    }

    /// Read the state of a job from the guest and refresh the local record.
    pub async fn job_status(&self, target: &GuestTarget, id: &JobId) -> AppResult<JobStatus> {
        let out = self
            .helper(target, "status", id, &[], HELPER_TIMEOUT_SECS)
            .await?;
        let status = if out.exit_code == 0 || out.exit_code == 3 {
            derive_status(id, &parse_facts(&out.stdout))
        } else {
            JobStatus {
                job_id: id.clone(),
                state: JobState::Unknown,
                exit_code: None,
                started_at: None,
                finished_at: None,
                persistent: false,
                detail: Some(format!(
                    "the guest job helper answered exit code {}: {}",
                    out.exit_code,
                    first_line(&out.stderr)
                )),
            }
        };
        if let Some(mut job) = self.get_job(id).await?
            && job.last_known_state != status.state
            && status.state != JobState::Unknown
        {
            job.last_known_state = status.state;
            job.updated_at = self.clock.now();
            self.put_job(&job).await?;
        }
        Ok(status)
    }

    /// One bounded piece of the job log. `offset_bytes = None` returns the
    /// end of the log. Pass `next_offset` to read on.
    pub async fn job_logs(
        &self,
        target: &GuestTarget,
        id: &JobId,
        offset_bytes: Option<u64>,
        max_bytes: u64,
    ) -> AppResult<JobLogChunk> {
        if max_bytes == 0 {
            return Err(AppError::usage(
                "the log size limit must be at least 1 byte",
            ));
        }
        if offset_bytes.is_some_and(|o| o > 999_999_999_999) {
            return Err(AppError::usage("the log offset is too large"));
        }
        let numbers = [
            offset_bytes.map_or_else(|| "tail".to_owned(), |o| o.to_string()),
            max_bytes.min(MAX_LOG_CHUNK_BYTES).to_string(),
            MAX_LOG_CHUNK_LINES.to_string(),
        ];
        let out = self
            .helper(target, "logs", id, &numbers, HELPER_TIMEOUT_SECS)
            .await?;
        if out.exit_code == 3 {
            return Err(AppError::usage(format!("the guest has no job {id}")));
        }
        if !out.success() {
            return Err(AppError::failure(format!(
                "the guest could not read the job log (exit code {}): {}",
                out.exit_code,
                first_line(&out.stderr)
            )));
        }
        let (header, body) = out.stdout.split_once('\n').unwrap_or((&out.stdout, ""));
        let (size, offset, count) = parse_log_header(header).ok_or_else(|| {
            AppError::failure("the guest job helper returned an unexpected log header")
        })?;
        // Counts come from the guest: keep them consistent whatever it says.
        let next_offset = offset.saturating_add(count.min(MAX_LOG_CHUNK_BYTES));
        let (text, _) = clean_output(body, &[]);
        Ok(JobLogChunk {
            text,
            offset,
            next_offset,
            size,
            truncated: next_offset < size,
        })
    }

    /// Stop a job: TERM to its process group, KILL after a grace period
    /// (`systemctl disable --now` for a persistent job). Returns the state
    /// read afterwards. Cancelling a finished job changes nothing.
    pub async fn cancel_job(&self, target: &GuestTarget, id: &JobId) -> AppResult<JobStatus> {
        let out = self
            .helper(
                target,
                "cancel",
                id,
                &[CANCEL_GRACE_SECS.to_string()],
                CANCEL_GRACE_SECS + HELPER_TIMEOUT_SECS,
            )
            .await?;
        if out.exit_code == 3 {
            return Err(AppError::usage(format!("the guest has no job {id}")));
        }
        if !out.success() {
            return Err(AppError::failure(format!(
                "the guest could not cancel the job (exit code {}): {}",
                out.exit_code,
                first_line(&out.stderr)
            )));
        }
        self.job_status(target, id).await
    }

    /// Delete the job directory (and the unit of a persistent job) from the
    /// guest and mark the local record removed. A running job is refused:
    /// cancel it first.
    pub async fn remove_job(&self, target: &GuestTarget, id: &JobId) -> AppResult<()> {
        let out = self
            .helper(target, "remove", id, &[], HELPER_TIMEOUT_SECS)
            .await?;
        if out.exit_code == 65 {
            return Err(AppError::usage(format!(
                "job {id} is still running; cancel it before removing it"
            )));
        }
        if !out.success() {
            return Err(AppError::failure(format!(
                "the guest could not remove the job (exit code {}): {}",
                out.exit_code,
                first_line(&out.stderr)
            )));
        }
        if let Some(mut job) = self.get_job(id).await? {
            job.removed = true;
            job.updated_at = self.clock.now();
            self.put_job(&job).await?;
        }
        Ok(())
    }

    // --- health -----------------------------------------------------------------------

    /// Healthy when the script exits 0 on the guest. A failure to reach the
    /// guest is an unhealthy check, not an error, so that callers can retry.
    pub async fn probe_command(
        &self,
        target: &GuestTarget,
        script: &str,
        timeout_secs: u64,
    ) -> HealthCheck {
        let name = "command".to_owned();
        let request = RunRequest::script(script).timeout(timeout_secs);
        match self.run(target, &request).await {
            Ok(r) if r.exit_code == 0 => HealthCheck {
                name,
                ok: true,
                detail: "exit code 0".to_owned(),
            },
            Ok(r) => {
                let said = first_line(if r.stderr.trim().is_empty() {
                    &r.stdout
                } else {
                    &r.stderr
                });
                let what = if r.timed_out {
                    format!("timed out after {timeout_secs}s")
                } else {
                    format!("exit code {}", r.exit_code)
                };
                HealthCheck {
                    name,
                    ok: false,
                    detail: if said.is_empty() {
                        what
                    } else {
                        format!("{what}: {said}")
                    },
                }
            }
            Err(e) => HealthCheck {
                name,
                ok: false,
                detail: e.message,
            },
        }
    }

    /// Healthy when 127.0.0.1:`port` accepts a TCP connection on the guest.
    pub async fn probe_tcp(&self, target: &GuestTarget, port: u16) -> HealthCheck {
        let name = format!("tcp:{port}");
        if port == 0 {
            return HealthCheck {
                name,
                ok: false,
                detail: "port 0 is not a valid port".to_owned(),
            };
        }
        let command = GuestCommand::new([
            "timeout".to_owned(),
            "5".to_owned(),
            "bash".to_owned(),
            "-c".to_owned(),
            TCP_PROBE.to_owned(),
            "scwc-probe".to_owned(),
            port.to_string(),
        ])
        .timeout(30);
        match self.guest.run(target, &command).await {
            Ok(o) if o.success() => HealthCheck {
                name,
                ok: true,
                detail: "connection accepted".to_owned(),
            },
            Ok(o) => HealthCheck {
                name,
                ok: false,
                detail: format!("no connection (exit code {})", o.exit_code),
            },
            Err(e) => HealthCheck {
                name,
                ok: false,
                detail: sanitize(&e.to_string()),
            },
        }
    }

    /// Healthy when `GET http://127.0.0.1:<port><path>` on the guest answers
    /// `expect_status`. Uses `curl` on the guest.
    pub async fn probe_http(
        &self,
        target: &GuestTarget,
        port: u16,
        path: &str,
        expect_status: u16,
    ) -> HealthCheck {
        let name = format!("http:{port}{}", sanitize(path));
        let path_ok = path.starts_with('/')
            && path.len() <= 1024
            && path.chars().all(|c| c.is_ascii_graphic());
        if port == 0 || !path_ok {
            return HealthCheck {
                name,
                ok: false,
                detail: "the probe needs a port and a path that starts with / and holds only \
                         printable ASCII without spaces"
                    .to_owned(),
            };
        }
        let command = GuestCommand::new([
            "curl".to_owned(),
            "--silent".to_owned(),
            "--globoff".to_owned(),
            "--output".to_owned(),
            "/dev/null".to_owned(),
            "--write-out".to_owned(),
            "%{http_code}".to_owned(),
            "--max-time".to_owned(),
            "10".to_owned(),
            "--".to_owned(),
            format!("http://127.0.0.1:{port}{path}"),
        ])
        .timeout(30);
        match self.guest.run(target, &command).await {
            Ok(o) if o.exit_code == 127 => HealthCheck {
                name,
                ok: false,
                detail: "curl is not installed on the guest".to_owned(),
            },
            Ok(o) => {
                // The answer is data: only a three-digit status is read.
                let got = o.stdout.trim();
                let status: Option<u16> = (got.len() == 3
                    && got.bytes().all(|b| b.is_ascii_digit()))
                .then(|| got.parse().ok())
                .flatten();
                match status {
                    Some(s) if o.success() && s == expect_status => HealthCheck {
                        name,
                        ok: true,
                        detail: format!("HTTP {s}"),
                    },
                    Some(s) if s != 0 => HealthCheck {
                        name,
                        ok: false,
                        detail: format!("HTTP {s}, expected {expect_status}"),
                    },
                    _ => HealthCheck {
                        name,
                        ok: false,
                        detail: format!("no HTTP answer (curl exit code {})", o.exit_code),
                    },
                }
            }
            Err(e) => HealthCheck {
                name,
                ok: false,
                detail: sanitize(&e.to_string()),
            },
        }
    }

    /// Run one probe.
    pub async fn probe(&self, target: &GuestTarget, probe: &Probe) -> HealthCheck {
        match probe {
            Probe::Command {
                script,
                timeout_secs,
            } => self.probe_command(target, script, *timeout_secs).await,
            Probe::Tcp { port } => self.probe_tcp(target, *port).await,
            Probe::Http {
                port,
                path,
                expect_status,
            } => self.probe_http(target, *port, path, *expect_status).await,
        }
    }

    /// Run all probes; while one fails, sleep `interval_secs` on the clock
    /// and try again, at most `retries` more times. An empty probe list is
    /// never healthy and is not retried.
    pub async fn wait_healthy(
        &self,
        target: &GuestTarget,
        probes: &[Probe],
        retries: u32,
        interval_secs: u64,
    ) -> HealthWait {
        let mut attempts: u32 = 0;
        loop {
            attempts += 1;
            let mut checks = Vec::with_capacity(probes.len());
            for probe in probes {
                checks.push(self.probe(target, probe).await);
            }
            let report = HealthReport {
                checks,
                checked_at: self.clock.now(),
            };
            if report.is_healthy() || probes.is_empty() || attempts > retries {
                return HealthWait { report, attempts };
            }
            self.clock.sleep(interval_secs).await;
        }
    }

    // --- tunnel -----------------------------------------------------------------------

    /// Forward a local loopback port to a port reachable from the guest.
    /// The tunnel lives until it is closed or dropped.
    pub async fn open_tunnel(
        &self,
        target: &GuestTarget,
        spec: &TunnelSpec,
    ) -> AppResult<Box<dyn Tunnel>> {
        let host_ok = !spec.remote_host.is_empty()
            && spec.remote_host.len() <= 253
            && !spec.remote_host.starts_with('-')
            && spec
                .remote_host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
        if !host_ok {
            return Err(AppError::usage(
                "the tunnel remote host is a host name or an IPv4 address",
            ));
        }
        if spec.remote_port == 0 {
            return Err(AppError::usage("the tunnel remote port must not be 0"));
        }
        self.guest
            .open_tunnel(target, spec)
            .await
            .map_err(|e| guest_error("tunnel failed", &e, &[]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_ids_are_strict_lowercase_uuids() {
        let id = JobId::generate();
        assert_eq!(JobId::parse(id.as_str()).unwrap(), id);
        for bad in [
            "",
            "123E4567-e89b-42d3-a456-426614174000",
            "123e4567e89b42d3a456426614174000",
            "123e4567-e89b-42d3-a456-42661417400;",
            "../../../../etc/passwd-aaaaaaaaaaaaaa",
            "123e4567-e89b-42d3-a456-426614174000 ",
        ] {
            assert!(JobId::parse(bad).is_err(), "{bad:?}");
        }
        assert!(serde_json::from_str::<JobId>("\"$(reboot)\"").is_err());
    }

    #[test]
    fn env_file_is_lines_and_errors_never_show_values() {
        let mut env = BTreeMap::new();
        env.insert("A".to_owned(), "it's $(x) \"q\"".to_owned());
        let mut secret = BTreeMap::new();
        secret.insert("B".to_owned(), SecretString::from("s3cr3t".to_owned()));
        assert_eq!(
            env_file(&env, &secret).unwrap().unwrap(),
            b"A=it's $(x) \"q\"\nB=s3cr3t\n"
        );
        secret.insert(
            "C".to_owned(),
            SecretString::from("line1\nline2-SECRET".to_owned()),
        );
        let e = env_file(&env, &secret).unwrap_err();
        assert!(e.message.contains('C') && !e.message.contains("SECRET"));
        let mut bad = BTreeMap::new();
        bad.insert("A=B".to_owned(), "v".to_owned());
        assert!(env_file(&bad, &BTreeMap::new()).is_err());
        assert_eq!(env_file(&BTreeMap::new(), &BTreeMap::new()).unwrap(), None);
    }

    #[test]
    fn status_is_derived_from_validated_facts_only() {
        let id = JobId::generate();
        let s = |text: &str| derive_status(&id, &parse_facts(text)).state;
        assert_eq!(s("exists=1\nalive=1\nstarted=5\n"), JobState::Running);
        assert_eq!(
            s("exists=1\nalive=0\nstarted=5\nexit=0\n"),
            JobState::Succeeded
        );
        assert_eq!(
            s("exists=1\nalive=0\nstarted=5\nexit=2\n"),
            JobState::Failed
        );
        assert_eq!(
            s("exists=1\nalive=0\nstarted=5\nexit=124\ntimeout=60\n"),
            JobState::TimedOut
        );
        // 124 without a timeout is the job's own exit code.
        assert_eq!(
            s("exists=1\nalive=0\nexit=124\ntimeout=0\n"),
            JobState::Failed
        );
        assert_eq!(
            s("exists=1\nalive=0\nstarted=5\nfinished=70\nexit=137\ntimeout=60\n"),
            JobState::TimedOut
        );
        assert_eq!(
            s("exists=1\ncancelled=1\nalive=0\nstarted=5\n"),
            JobState::Cancelled
        );
        assert_eq!(s("exists=1\nalive=0\nstarted=5\n"), JobState::Failed);
        assert_eq!(s("exists=0\n"), JobState::Unknown);
        // Garbage from the guest is ignored, not trusted.
        assert_eq!(
            s("exists=1\nalive=yes\nexit=$(id)\nstate=succeeded\n"),
            JobState::Unknown
        );
    }

    #[test]
    fn output_is_redacted_and_bounded() {
        let (text, cut) = clean_output(
            "token is hunter2-value\nSCW_SECRET_KEY=abc",
            &["hunter2-value"],
        );
        assert!(!text.contains("hunter2-value") && !text.contains("abc"));
        assert!(!cut);
        let many = "x\n".repeat(1000);
        let (text, cut) = clean_output(&many, &[]);
        assert!(cut);
        assert_eq!(text.lines().count(), MAX_OUTPUT_LINES);
    }

    #[test]
    fn helper_and_wrappers_are_fixed_text() {
        // The helper checks the id itself and never evaluates job files.
        assert!(JOB_HELPER.starts_with("#!/bin/bash\n"));
        assert!(JOB_HELPER.contains("base=/var/lib/scaleway-client/jobs\n"));
        assert!(JOB_HELPER.contains("setsid nohup"));
        assert!(JOB_HELPER.contains("Restart=on-failure"));
        assert!(!JOB_HELPER.contains("eval "));
        assert!(!JOB_HELPER.contains("source "));
        assert!(!RUN_WRAPPER.contains("eval "));
    }
}
