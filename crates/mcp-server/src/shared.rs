//! Request building shared by the two delivery layers: the CLI and the
//! local MCP server. It turns already-parsed input into facade requests.
//! It holds no policy: every decision (budget, ownership, validation of a
//! workload) is made by the application layer the request is handed to.

use scwc_application::app::App;
use scwc_application::config::{BaseDto, CandidateDto, EnvironmentManifest, InstallerDto, SshDto};
use scwc_application::error::{AppError, AppResult};
use scwc_application::guest::{JobRequest, RunRequest};
use scwc_application::inference_build::{InferenceManifest, SnapRequest};
use scwc_domain::EntityKind;
use scwc_domain::catalog::is_secret_reference;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The SSH private key used when a request names none: the key this
/// client's setup creates, then the usual default key.
const DEFAULT_SSH_KEYS: [&str; 2] = [".ssh/scaleway-client_ed25519", ".ssh/id_ed25519"];

pub fn default_ssh_key() -> AppResult<String> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| AppError::usage("HOME is not set; name the SSH private key"))?;
    DEFAULT_SSH_KEYS
        .iter()
        .map(|relative| home.join(relative))
        .find(|path| path.is_file())
        .map(|path| path.to_string_lossy().into_owned())
        .ok_or_else(|| {
            AppError::usage(format!(
                "no SSH private key was named and none of ~/{} exists; name the key that is \
                 registered in the Scaleway project",
                DEFAULT_SSH_KEYS.join(", ~/")
            ))
        })
}

/// An inference snap appliance described by its snap name, for the CLI
/// and for the MCP tools.
#[derive(Debug, Clone, Default)]
pub struct SnapSpec {
    pub snap: String,
    pub name: Option<String>,
    pub zone: Option<String>,
    pub ssh_key: Option<PathBuf>,
    pub instance_types: Vec<String>,
    pub channel: Option<String>,
    pub cpu: bool,
    pub allow_plain_http: bool,
}

/// The manifest for a snap name. Everything snap specific comes from the
/// documented registry and, at build time, from the snap itself.
pub fn snap_manifest(app: &App, spec: &SnapSpec) -> AppResult<InferenceManifest> {
    let ssh_key = match &spec.ssh_key {
        Some(key) => absolute(key)?,
        None => default_ssh_key()?,
    };
    app.inference_manifest_for_snap(&SnapRequest {
        snap: spec.snap.clone(),
        name: spec.name.clone(),
        zone: spec.zone.clone(),
        ssh_key,
        instance_types: spec.instance_types.clone(),
        channel: spec.channel.clone(),
        cpu: spec.cpu,
        allow_plain_http: spec.allow_plain_http,
    })
}

/// The agent a call is attributed to: the facade's actor. The plain CLI
/// actor is "no agent".
pub fn agent(app: &App) -> Option<&str> {
    Some(app.actor()).filter(|a| *a != "cli")
}

/// An agent name made from free text (an MCP client name): lowercase
/// `a-z 0-9 . _ -`, at most 63 characters. `None` when nothing is left.
pub fn agent_name(raw: &str) -> Option<String> {
    let name: String = raw
        .trim()
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(63)
        .collect();
    let name = name.trim_matches('-').to_owned();
    (!name.is_empty()).then_some(name)
}

pub fn entity_kind(raw: &str) -> AppResult<EntityKind> {
    EntityKind::parse(raw).map_err(|_| {
        AppError::usage("kind must be one of hardware, application, service, artifact, budget")
    })
}

/// `0644`, `644` or `0o644`: an octal file mode.
pub fn file_mode(raw: &str) -> AppResult<u32> {
    let digits = raw.strip_prefix("0o").unwrap_or(raw);
    u32::from_str_radix(digits, 8)
        .ok()
        .filter(|m| *m <= 0o7777 && !digits.is_empty())
        .ok_or_else(|| AppError::usage("mode must be an octal file mode such as 0644"))
}

pub type Pairs = BTreeMap<String, String>;

/// `KEY=VALUE` pairs of a command line.
pub fn key_values(pairs: &[String], what: &str) -> AppResult<Pairs> {
    let mut out = BTreeMap::new();
    for pair in pairs {
        let (key, value) = pair
            .split_once('=')
            .filter(|(k, _)| !k.is_empty())
            .ok_or_else(|| AppError::usage(format!("{what} takes KEY=VALUE")))?;
        if out.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err(AppError::usage(format!("{what}: {key} is given twice")));
        }
    }
    Ok(out)
}

/// A guest command as the delivery layers receive it. `secret_env` holds
/// secret *references* only.
#[derive(Debug, Clone, Default)]
pub struct GuestSpec {
    pub argv: Vec<String>,
    pub script: Option<String>,
    pub sudo: bool,
    pub timeout_secs: Option<u64>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub secret_env: BTreeMap<String, String>,
}

/// Refuse anything that is not a secret reference before a store is
/// asked. The refused value is never echoed (INV-5).
pub fn check_secret_refs(refs: &BTreeMap<String, String>) -> AppResult<()> {
    for (name, reference) in refs {
        if !is_secret_reference(reference) {
            return Err(AppError::usage(format!(
                "secret_env {name}: the value must be a secret reference (file:<key> or keyring:<service>/<account>), never a literal secret value"
            )));
        }
    }
    Ok(())
}

enum Work<'a> {
    Argv(&'a [String]),
    Script(&'a str),
}

fn work(spec: &GuestSpec) -> AppResult<Work<'_>> {
    match (spec.argv.is_empty(), spec.script.as_deref()) {
        (false, None) => Ok(Work::Argv(&spec.argv)),
        (true, Some(script)) => Ok(Work::Script(script)),
        _ => Err(AppError::usage(
            "give either a command (argument vector) or a script, not both and not neither",
        )),
    }
}

pub async fn run_request(app: &App, spec: &GuestSpec) -> AppResult<RunRequest> {
    check_secret_refs(&spec.secret_env)?;
    let mut request = match work(spec)? {
        Work::Argv(argv) => RunRequest::argv(argv.iter().cloned()),
        Work::Script(script) => RunRequest::script(script),
    }
    .sudo(spec.sudo);
    if let Some(secs) = spec.timeout_secs {
        request = request.timeout(secs);
    }
    if let Some(dir) = &spec.cwd {
        request = request.working_dir(dir);
    }
    for (name, value) in &spec.env {
        request = request.env(name, value);
    }
    for (name, reference) in &spec.secret_env {
        let secret = app.ports.credentials.resolve(reference).await;
        request = request.secret_env(name, secret.map_err(|e| unresolved(name, e))?);
    }
    Ok(request)
}

pub async fn job_request(
    app: &App,
    name: &str,
    persistent: bool,
    spec: &GuestSpec,
) -> AppResult<JobRequest> {
    check_secret_refs(&spec.secret_env)?;
    let mut request = match work(spec)? {
        Work::Argv(argv) => JobRequest::argv(name, argv.iter().cloned()),
        Work::Script(script) => JobRequest::script(name, script),
    }
    .sudo(spec.sudo)
    .persistent(persistent);
    if let Some(secs) = spec.timeout_secs {
        request = request.timeout(secs);
    }
    if let Some(dir) = &spec.cwd {
        request = request.working_dir(dir);
    }
    for (name, value) in &spec.env {
        request = request.env(name, value);
    }
    for (name, reference) in &spec.secret_env {
        let secret = app.ports.credentials.resolve(reference).await;
        request = request.secret_env(name, secret.map_err(|e| unresolved(name, e))?);
    }
    Ok(request)
}

fn unresolved(name: &str, error: impl std::fmt::Display) -> AppError {
    AppError::usage(format!("secret_env {name}: {error}"))
}

/// What `instance create` takes, on the CLI and over MCP.
#[derive(Debug, Clone, Default)]
pub struct InstanceSpec {
    pub name: String,
    /// Commercial types, in fallback order.
    pub types: Vec<String>,
    pub image: Option<String>,
    pub snapshot: Option<String>,
    pub zone: Option<String>,
    pub ssh_user: String,
    pub ssh_key: Option<PathBuf>,
    /// Local script to run on the instance after boot.
    pub script: Option<PathBuf>,
    /// Local script whose exit code 0 means the instance is healthy.
    pub validate: Option<PathBuf>,
}

fn absolute(path: &Path) -> AppResult<String> {
    std::path::absolute(path)
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| AppError::usage(format!("{}: {e}", path.display())))
}

/// The environment manifest `instance create` registers.
pub fn instance_manifest(
    spec: &InstanceSpec,
    profile: &str,
    zone: &str,
) -> AppResult<EnvironmentManifest> {
    if spec.types.is_empty() {
        return Err(AppError::usage("at least one commercial type is required"));
    }
    if spec.image.is_some() && spec.snapshot.is_some() {
        return Err(AppError::usage(
            "give an image or a snapshot to boot from, not both",
        ));
    }
    // Neither: the default image (Ubuntu 26.04).
    let image = match (&spec.image, &spec.snapshot) {
        (None, None) => Some(scwc_domain::DEFAULT_BASE_IMAGE.to_owned()),
        _ => spec.image.clone(),
    };
    if spec.script.is_some() && spec.ssh_key.is_none() {
        return Err(AppError::usage("a script needs an SSH key"));
    }
    if spec.validate.is_some() && spec.script.is_none() {
        return Err(AppError::usage("a validation script needs a script"));
    }
    let ssh = match &spec.ssh_key {
        Some(key) => Some(SshDto {
            user: spec.ssh_user.clone(),
            port: 22,
            key_ref: absolute(key)?,
            pinned_host_key: None,
        }),
        None => None,
    };
    let installer = match &spec.script {
        Some(script) => {
            let mut params = BTreeMap::new();
            params.insert("script".to_owned(), absolute(script)?);
            if let Some(v) = &spec.validate {
                params.insert("validate".to_owned(), absolute(v)?);
            }
            Some(InstallerDto {
                recipe: "script".to_owned(),
                version: "1".to_owned(),
                params,
            })
        }
        None => None,
    };
    Ok(EnvironmentManifest {
        name: spec.name.clone(),
        description: "created with `instance create`".to_owned(),
        profile: profile.to_owned(),
        zone: spec.zone.clone().unwrap_or_else(|| zone.to_owned()),
        base: BaseDto {
            disk_gb: None,
            snapshot: spec.snapshot.clone(),
            image,
        },
        candidates: spec
            .types
            .iter()
            .map(|t| CandidateDto {
                commercial_type: t.clone(),
                note: None,
                requires_inference_check: false,
            })
            .collect(),
        endpoints: Vec::new(),
        health: Default::default(),
        chat: None,
        installer,
        ssh,
        secrets: Default::default(),
        retained_volumes: Vec::new(),
        cost: None,
        retention: Default::default(),
        exit_policy: Default::default(),
    })
}

/// BILLABLE. Register an environment called `spec.name` and deploy it;
/// with a script, build it (deploy, then run the script on the guest).
pub async fn instance_create(
    app: &App,
    profile: Option<&str>,
    spec: &InstanceSpec,
    request_id: &str,
) -> AppResult<Value> {
    let chosen = app.profile(profile)?;
    let manifest = instance_manifest(spec, chosen.name.as_str(), chosen.zone.as_str())?;
    app.register_environment(&manifest, &format!("{request_id}:register"))
        .await?;
    let value = if manifest.installer.is_some() {
        serde_json::to_value(app.build(&spec.name, profile, None, request_id).await?)
    } else {
        serde_json::to_value(app.deploy(&spec.name, profile, request_id).await?)
    };
    value.map_err(|e| AppError::failure(e.to_string()))
}

/// Store script text received over MCP as `<dir>/<name>.sh` (0600), for
/// the `script` recipe, which takes a local path.
pub async fn store_script(dir: &Path, name: &str, text: &str) -> AppResult<PathBuf> {
    use tokio::io::AsyncWriteExt;
    let safe = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if !safe {
        return Err(AppError::usage(
            "with a script, the name must be 1 to 64 characters of [A-Za-z0-9_-]",
        ));
    }
    let fail = |e: std::io::Error| AppError::failure(format!("{}: {e}", dir.display()));
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir).await.map_err(fail)?;
    let path = dir.join(format!("{name}.sh"));
    let partial = dir.join(format!(".{name}.sh.partial"));
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&partial).await.map_err(fail)?;
    file.write_all(text.as_bytes()).await.map_err(fail)?;
    file.flush().await.map_err(fail)?;
    drop(file);
    tokio::fs::rename(&partial, &path).await.map_err(fail)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_names_and_pairs_parse_strictly() {
        assert_eq!(file_mode("0644").unwrap(), 0o644);
        assert_eq!(file_mode("600").unwrap(), 0o600);
        assert_eq!(file_mode("0o755").unwrap(), 0o755);
        for bad in ["", "0o", "rw", "99", "77777"] {
            assert!(file_mode(bad).is_err(), "{bad}");
        }
        assert_eq!(agent_name("Claude Code").as_deref(), Some("claude-code"));
        assert_eq!(agent_name("codex_cli.1").as_deref(), Some("codex_cli.1"));
        assert_eq!(agent_name("  ??  "), None);
        let kv = key_values(&["A=1".into(), "B=x=y".into()], "--env").unwrap();
        assert_eq!(kv["B"], "x=y");
        assert!(key_values(&["A".into()], "--env").is_err());
        assert!(key_values(&["A=1".into(), "A=2".into()], "--env").is_err());
    }

    #[test]
    fn inv_5_a_literal_secret_is_refused_and_never_echoed() {
        let mut refs = BTreeMap::new();
        refs.insert("TOKEN".to_owned(), "tok-plain-SECRET".to_owned());
        let e = check_secret_refs(&refs).unwrap_err();
        assert!(e.message.contains("secret reference"));
        assert!(!e.message.contains("tok-plain-SECRET"));
        refs.insert("TOKEN".to_owned(), "file:app_token".to_owned());
        assert!(check_secret_refs(&refs).is_ok());
    }

    #[test]
    fn instance_manifest_keeps_the_cli_rules() {
        let mut spec = InstanceSpec {
            name: "web".into(),
            types: vec!["GP1-XS".into()],
            image: Some("ubuntu_noble".into()),
            ssh_user: "root".into(),
            ..Default::default()
        };
        let m = instance_manifest(&spec, "default", "fr-par-2").unwrap();
        assert_eq!(m.zone, "fr-par-2");
        assert!(m.installer.is_none() && m.ssh.is_none());
        spec.snapshot = Some("s".into());
        assert!(instance_manifest(&spec, "default", "fr-par-2").is_err());
        spec.snapshot = None;
        // No image and no snapshot: the default image, Ubuntu 26.04.
        spec.image = None;
        let m = instance_manifest(&spec, "default", "fr-par-2").unwrap();
        assert_eq!(m.base.image.as_deref(), Some("ubuntu_resolute"));
        assert!(m.base.snapshot.is_none());
        spec.script = Some("/tmp/x.sh".into());
        assert!(instance_manifest(&spec, "default", "fr-par-2").is_err());
        spec.ssh_key = Some("/tmp/key".into());
        let m = instance_manifest(&spec, "default", "fr-par-2").unwrap();
        assert_eq!(m.installer.unwrap().params["script"], "/tmp/x.sh");
    }
}
