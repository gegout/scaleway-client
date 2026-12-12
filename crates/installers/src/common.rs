//! Helpers shared by the recipes.
//!
//! Rules kept here:
//! * every guest command is an argument vector, there is no shell string;
//! * guest output is untrusted data (SEC-05): it is parsed for specific
//!   fields and never executed or followed;
//! * every text that leaves a recipe is redacted with the known secret
//!   values, sanitized and bounded (INV-5).

use scwc_application::ports::{
    GuestCommand, GuestOutput, InstallContext, InstallError, ProgressEvent, StepReport,
};
use scwc_application::redact::{redact_values, sanitize};
use scwc_domain::{FailureClass, Timestamp};
use secrecy::ExposeSecret;
use std::collections::BTreeMap;

/// Most log lines one step report keeps.
pub const MAX_LOG_LINES: usize = 40;
/// Longest single log line or error message, in characters.
pub const MAX_TEXT_CHARS: usize = 400;
/// Exit code used by shells and `env` when the command does not exist.
pub const EXIT_NOT_FOUND: i32 = 127;

const GIB: u64 = 1024 * 1024 * 1024;

/// A plain failure of one step.
pub fn fail(step: &str, class: FailureClass, message: impl Into<String>) -> InstallError {
    InstallError {
        step: step.to_owned(),
        class,
        message: bound(&sanitize(&message.into())),
        gated: false,
    }
}

/// A gated step: it is not verified by official documentation or against a
/// live guest, so it refuses to run (INV-9).
pub fn gated(step: &str, reason: &str) -> InstallError {
    InstallError {
        step: step.to_owned(),
        class: FailureClass::Contract,
        message: bound(&sanitize(reason)),
        gated: true,
    }
}

fn bound(text: &str) -> String {
    if text.chars().count() <= MAX_TEXT_CHARS {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(MAX_TEXT_CHARS).collect();
    out.push_str("… [truncated]");
    out
}

/// Runs guest commands for one step and keeps the step log.
pub struct Step<'a> {
    ctx: &'a InstallContext,
    name: &'static str,
    secrets: Vec<String>,
    log: Vec<String>,
    dropped: usize,
}

impl<'a> Step<'a> {
    pub fn new(ctx: &'a InstallContext, name: &'static str) -> Self {
        let secrets = ctx
            .secrets
            .values()
            .map(|s| s.expose_secret().to_owned())
            .collect();
        ctx.progress.emit(ProgressEvent {
            phase: name.to_owned(),
            message: "started".to_owned(),
            elapsed_secs: None,
        });
        Self {
            ctx,
            name,
            secrets,
            log: Vec::new(),
            dropped: 0,
        }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Redact known secret values, sanitize and bound one piece of text.
    pub fn clean(&self, text: &str) -> String {
        let refs: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
        let single_line = redact_values(text, &refs).replace(['\n', '\r', '\t'], " ");
        bound(&sanitize(&single_line))
    }

    /// Add one log line. The line is cleaned first.
    pub fn note(&mut self, text: &str) {
        if self.log.len() >= MAX_LOG_LINES {
            self.dropped += 1;
            return;
        }
        let line = self.clean(text);
        self.log.push(line);
    }

    pub fn err(&self, class: FailureClass, message: &str) -> InstallError {
        InstallError {
            step: self.name.to_owned(),
            class,
            message: self.clean(message),
            gated: false,
        }
    }

    /// Run one command. A transport failure becomes an error. The exit code
    /// is returned to the caller.
    pub async fn run(&mut self, command: GuestCommand) -> Result<GuestOutput, InstallError> {
        let shown = display_argv(&command.argv);
        match self.ctx.guest.run(&self.ctx.target, &command).await {
            Ok(out) => {
                self.note(&format!("ran: {shown} -> exit {}", out.exit_code));
                Ok(out)
            }
            Err(e) => Err(self.err(
                e.class,
                &format!("guest command could not run ({shown}): {}", e.message),
            )),
        }
    }

    /// Run one command and require exit code 0.
    pub async fn run_ok(&mut self, command: GuestCommand) -> Result<GuestOutput, InstallError> {
        let shown = display_argv(&command.argv);
        let out = self.run(command).await?;
        if out.success() {
            return Ok(out);
        }
        Err(self.command_failed(&shown, &out))
    }

    /// The error for a command that ran and returned a non-zero exit code.
    pub fn command_failed(&self, shown: &str, out: &GuestOutput) -> InstallError {
        let class = if out.exit_code == EXIT_NOT_FOUND {
            FailureClass::Contract
        } else {
            FailureClass::Configuration
        };
        let detail = if out.stderr.trim().is_empty() {
            out.stdout.trim()
        } else {
            out.stderr.trim()
        };
        self.err(
            class,
            &format!(
                "command failed with exit {} ({shown}): {}",
                out.exit_code,
                tail(detail, 300)
            ),
        )
    }

    pub fn finish(mut self, changed: bool) -> StepReport {
        if self.dropped > 0 {
            self.log
                .push(format!("[{} more log lines dropped]", self.dropped));
        }
        self.ctx.progress.emit(ProgressEvent {
            phase: self.name.to_owned(),
            message: "finished".to_owned(),
            elapsed_secs: None,
        });
        StepReport {
            step: self.name.to_owned(),
            changed,
            log: self.log,
        }
    }
}

fn display_argv(argv: &[String]) -> String {
    argv.join(" ")
}

/// Last `max` characters of a text. Error output puts the cause at the end.
fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    text.chars().skip(count - max).collect()
}

// ---------------------------------------------------------------------------
// Typed parameters
// ---------------------------------------------------------------------------

/// Reject parameter keys the recipe does not know.
pub fn reject_unknown_keys(
    step: &str,
    params: &BTreeMap<String, String>,
    allowed: &[&str],
) -> Result<(), InstallError> {
    for key in params.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(fail(
                step,
                FailureClass::Configuration,
                format!(
                    "unknown parameter key {:?}; allowed keys: {}",
                    printable(key),
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

/// A bounded, printable rendering of an operator value for error messages.
pub fn printable(value: &str) -> String {
    value
        .chars()
        .take(60)
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

pub fn bad_value(step: &str, key: &str, value: &str, expected: &str) -> InstallError {
    fail(
        step,
        FailureClass::Configuration,
        format!(
            "parameter {key} has a malformed value {:?}; expected {expected}",
            printable(value)
        ),
    )
}

/// Snap name: `^[a-z0-9][a-z0-9-]{0,39}$`.
pub fn is_snap_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    bytes.len() <= 40
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn is_channel_part(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    bytes.len() <= 32
        && first.is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'-' | b'_'))
}

fn is_risk(value: &str) -> bool {
    matches!(value, "stable" | "candidate" | "beta" | "edge")
}

/// Snap channel: `<risk>`, `<track>/<risk>` or `<track>/<risk>/<branch>`.
pub fn is_channel(value: &str) -> bool {
    let parts: Vec<&str> = value.split('/').collect();
    match parts.as_slice() {
        [risk] => is_risk(risk),
        [track, risk] => is_channel_part(track) && is_risk(risk),
        [track, risk, branch] => is_channel_part(track) && is_risk(risk) && is_channel_part(branch),
        _ => false,
    }
}

/// `stable` and `latest/stable` name the same channel.
pub fn normalize_channel(value: &str) -> String {
    if value.contains('/') {
        value.to_owned()
    } else {
        format!("latest/{value}")
    }
}

/// Snap revision: `^[1-9][0-9]{0,8}$`.
pub fn is_revision(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 9
        && bytes.first() != Some(&b'0')
        && bytes.iter().all(u8::is_ascii_digit)
}

/// TCP port: decimal `1..=65535`, no sign, no leading zero.
pub fn parse_port(value: &str) -> Option<u16> {
    if value.is_empty()
        || value.len() > 5
        || value.starts_with('0')
        || !value.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    value.parse::<u16>().ok().filter(|p| *p != 0)
}

/// A small positive decimal number, used for gigabyte thresholds.
pub fn parse_gb(value: &str) -> Option<u32> {
    if value.is_empty()
        || value.len() > 4
        || value.starts_with('0')
        || !value.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    value.parse::<u32>().ok()
}

// ---------------------------------------------------------------------------
// Probes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsRelease {
    pub id: String,
    pub version_id: String,
}

/// Parse the two fields the recipes need from `/etc/os-release`.
pub fn parse_os_release(text: &str) -> Option<OsRelease> {
    let mut id = None;
    let mut version_id = None;
    for line in text.lines().take(200) {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'');
        let simple = !value.is_empty()
            && value.len() <= 32
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        if !simple {
            continue;
        }
        match key.trim() {
            "ID" => id = Some(value.to_owned()),
            "VERSION_ID" => version_id = Some(value.to_owned()),
            _ => {}
        }
    }
    Some(OsRelease {
        id: id?,
        version_id: version_id?,
    })
}

/// `24.04` -> `(24, 4)`.
pub fn parse_version(version_id: &str) -> Option<(u32, u32)> {
    let (major, minor) = version_id.split_once('.')?;
    if major.is_empty() || minor.is_empty() || major.len() > 3 || minor.len() > 3 {
        return None;
    }
    Some((major.parse().ok()?, minor.parse().ok()?))
}

pub async fn probe_os(step: &mut Step<'_>) -> Result<OsRelease, InstallError> {
    let out = step
        .run_ok(GuestCommand::new(["cat", "/etc/os-release"]).timeout(30))
        .await?;
    parse_os_release(&out.stdout).ok_or_else(|| {
        step.err(
            FailureClass::Contract,
            "operating system is unknown: /etc/os-release has no usable ID and VERSION_ID",
        )
    })
}

/// Machine architecture from `uname -m`, e.g. `x86_64` or `aarch64`.
pub async fn probe_arch(step: &mut Step<'_>) -> Result<String, InstallError> {
    let out = step
        .run_ok(GuestCommand::new(["uname", "-m"]).timeout(30))
        .await?;
    let arch = out.stdout.trim();
    let simple = !arch.is_empty()
        && arch.len() <= 16
        && arch.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !simple {
        return Err(step.err(
            FailureClass::Contract,
            "architecture is unknown: unexpected output from uname -m",
        ));
    }
    Ok(arch.to_owned())
}

/// Free bytes on the filesystem that holds `path`.
pub async fn probe_free_bytes(step: &mut Step<'_>, path: &str) -> Result<u64, InstallError> {
    let out = step
        .run_ok(GuestCommand::new(["df", "--output=avail", "-B1", path]).timeout(30))
        .await?;
    out.stdout
        .lines()
        .map(str::trim)
        .find_map(|l| {
            if !l.is_empty() && l.len() <= 19 && l.bytes().all(|b| b.is_ascii_digit()) {
                l.parse::<u64>().ok()
            } else {
                None
            }
        })
        .ok_or_else(|| {
            step.err(
                FailureClass::Contract,
                "free disk space is unknown: unexpected output from df",
            )
        })
}

/// Fail unless at least `min_gb` GiB are free on `path`.
pub async fn require_free_disk(
    step: &mut Step<'_>,
    path: &str,
    min_gb: u32,
) -> Result<(), InstallError> {
    let free = probe_free_bytes(step, path).await?;
    let need = u64::from(min_gb).saturating_mul(GIB);
    if free < need {
        return Err(step.err(
            FailureClass::Configuration,
            &format!(
                "not enough free disk space on {path}: {} GiB free, {min_gb} GiB required",
                free / GIB
            ),
        ));
    }
    step.note(&format!(
        "disk: {} GiB free on {path} (minimum {min_gb})",
        free / GIB
    ));
    Ok(())
}

/// Guest clock, for the health report. The value is only a record.
pub async fn probe_time(step: &mut Step<'_>) -> Result<Timestamp, InstallError> {
    let out = step
        .run_ok(GuestCommand::new(["date", "+%s"]).timeout(30))
        .await?;
    let text = out.stdout.trim();
    if text.is_empty() || text.len() > 12 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(step.err(
            FailureClass::Contract,
            "guest time is unknown: unexpected output from date",
        ));
    }
    text.parse::<i64>()
        .map(Timestamp)
        .map_err(|_| step.err(FailureClass::Contract, "guest time is unknown"))
}

/// One row of `snap list <name>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapRow {
    pub version: String,
    pub revision: String,
    pub tracking: String,
}

/// Find the row for `name` in `snap list` output
/// (`Name Version Rev Tracking Publisher Notes`).
pub fn parse_snap_list(stdout: &str, name: &str) -> Option<SnapRow> {
    stdout.lines().take(200).find_map(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 || cols.first() != Some(&name) {
            return None;
        }
        let revision = cols.get(2)?;
        // Locally installed snaps show revisions such as `x1`.
        let rev_ok = !revision.is_empty()
            && revision.len() <= 10
            && revision.bytes().all(|b| b.is_ascii_alphanumeric());
        if !rev_ok {
            return None;
        }
        Some(SnapRow {
            version: printable(cols.get(1)?),
            revision: (*revision).to_owned(),
            tracking: printable(cols.get(3)?),
        })
    })
}

/// `Ok(None)` when the snap is not installed.
pub async fn snap_installed(
    step: &mut Step<'_>,
    name: &str,
) -> Result<Option<SnapRow>, InstallError> {
    let out = step
        .run(GuestCommand::new(["snap", "list", name]).timeout(60))
        .await?;
    if out.exit_code == EXIT_NOT_FOUND {
        return Err(step.err(
            FailureClass::Contract,
            "the snap command is not available on the guest",
        ));
    }
    if !out.success() {
        // `snap list <name>` exits non-zero when the snap is not installed.
        return Ok(None);
    }
    match parse_snap_list(&out.stdout, name) {
        Some(row) => Ok(Some(row)),
        None => Err(step.err(
            FailureClass::Contract,
            "snap list succeeded but its output has no row for the snap",
        )),
    }
}

/// Fail clearly when `snap` is not present.
pub async fn require_snapd(step: &mut Step<'_>) -> Result<(), InstallError> {
    let out = step
        .run(GuestCommand::new(["snap", "version"]).timeout(60))
        .await?;
    if out.exit_code == EXIT_NOT_FOUND {
        return Err(step.err(
            FailureClass::Contract,
            "prerequisite missing: the snap command is not available on the guest",
        ));
    }
    if !out.success() {
        return Err(step.command_failed("snap version", &out));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_names_follow_the_strict_pattern() {
        assert!(is_snap_name("gemma4"));
        assert!(is_snap_name("deepseek-r1"));
        assert!(!is_snap_name(""));
        assert!(!is_snap_name("-gemma"));
        assert!(!is_snap_name("Gemma"));
        assert!(!is_snap_name("foo; reboot"));
        assert!(!is_snap_name("a_b"));
        assert!(!is_snap_name(&"a".repeat(41)));
    }

    #[test]
    fn channels_revisions_and_ports() {
        assert!(is_channel("stable"));
        assert!(is_channel("latest/stable"));
        assert!(is_channel("2/beta/fix-1"));
        assert!(!is_channel("latest"));
        assert!(!is_channel("--edge"));
        assert!(!is_channel("latest/stable; reboot"));
        assert!(!is_channel("a/b/c/d"));
        assert_eq!(normalize_channel("stable"), "latest/stable");
        assert!(is_revision("42"));
        assert!(!is_revision("042"));
        assert!(!is_revision("x1"));
        assert!(!is_revision("-1"));
        assert_eq!(parse_port("8336"), Some(8336));
        assert_eq!(parse_port("0"), None);
        assert_eq!(parse_port("65536"), None);
        assert_eq!(parse_port("+80"), None);
        assert_eq!(parse_gb("30"), Some(30));
        assert_eq!(parse_gb("0"), None);
    }

    #[test]
    fn os_release_is_parsed_field_by_field() {
        let os = parse_os_release(
            "PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\n",
        )
        .unwrap();
        assert_eq!(os.id, "ubuntu");
        assert_eq!(os.version_id, "24.04");
        assert_eq!(parse_version(&os.version_id), Some((24, 4)));
        assert!(parse_os_release("ID=ubuntu\n").is_none());
        assert!(parse_os_release("ID=\"$(reboot)\"\nVERSION_ID=1.0\n").is_none());
    }

    #[test]
    fn snap_list_row_is_found_by_exact_name() {
        let out = "Name    Version  Rev  Tracking       Publisher   Notes\n\
                   gemma4  2.0.0    42   latest/stable  canonical✓  -\n";
        let row = parse_snap_list(out, "gemma4").unwrap();
        assert_eq!(row.revision, "42");
        assert_eq!(row.tracking, "latest/stable");
        assert!(parse_snap_list(out, "gemma").is_none());
    }

    #[test]
    fn gated_errors_are_marked() {
        let e = gated("configure.model", "not documented");
        assert!(e.gated);
        assert_eq!(e.class, FailureClass::Contract);
        assert!(!fail("x", FailureClass::Health, "y").gated);
    }
}
