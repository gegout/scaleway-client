//! Starts the pinned `scw` binary as an isolated child (DISC-01, SEC-02).
//!
//! * the binary path comes from configuration and must be absolute;
//! * arguments are a vector; no shell is involved;
//! * the environment is cleared, then an explicit allowlist is set;
//! * `HOME`, `XDG_*` and `SCW_CONFIG_PATH` point into a private directory,
//!   so the child cannot read the user's global `scw` configuration or
//!   active profile, and nothing ever writes it;
//! * the transport is always stdio. The upstream HTTP mode is never used
//!   (SEC-03).
//!
//! `SCW_CONFIG_PATH` and the `SCW_*` credential variables are honoured by
//! the scaleway-cli v2.68.0 source (`scw.GetConfigPath`, `scw.WithEnv`).
//! That reading has not been confirmed by running the binary.

use crate::adapter::{SessionFactory, SessionKind};
use crate::session::{RmcpSession, SessionError, UpstreamSession};
use async_trait::async_trait;
use scwc_application::config::Profile;
use scwc_application::ports::CredentialStore;
use scwc_application::redact::sanitize;
use scwc_domain::Zone;
use secrecy::SecretString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

/// Environment variable names the child may see. Nothing else exists.
pub const ENV_ALLOWLIST: [&str; 11] = [
    "PATH",
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "SCW_CONFIG_PATH",
    "SCW_ACCESS_KEY",
    "SCW_SECRET_KEY",
    "SCW_DEFAULT_ORGANIZATION_ID",
    "SCW_DEFAULT_PROJECT_ID",
    "SCW_DEFAULT_REGION",
    "SCW_DEFAULT_ZONE",
];

pub struct ScwLauncher {
    credentials: Arc<dyn CredentialStore>,
    /// Private directory that stands in for the child's home.
    isolation_dir: PathBuf,
    connect_timeout: Duration,
}

/// Arguments for `scw mcp server serve` (DISC-01).
pub fn serve_arguments(kind: SessionKind) -> Vec<String> {
    let mut args: Vec<String> = ["mcp", "server", "serve", "transport=stdio"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    args.extend(kind.serve_filters());
    args
}

#[cfg(unix)]
fn private(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn private(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

/// The pinned binary must be an absolute path to a regular file that only
/// its owner can modify.
pub fn check_binary(path: &str) -> Result<(), SessionError> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(SessionError::Spawn(
            "scw_path must be an absolute path".to_owned(),
        ));
    }
    let meta =
        std::fs::metadata(p).map_err(|e| SessionError::Spawn(format!("{path}: {}", e.kind())))?;
    if !meta.is_file() {
        return Err(SessionError::Spawn(format!("{path} is not a file")));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(SessionError::Spawn(format!(
                "{path} is writable by group or others; refusing to trust it"
            )));
        }
    }
    Ok(())
}

impl ScwLauncher {
    pub fn new(
        credentials: Arc<dyn CredentialStore>,
        isolation_dir: impl Into<PathBuf>,
        connect_timeout: Duration,
    ) -> Self {
        Self {
            credentials,
            isolation_dir: isolation_dir.into(),
            connect_timeout,
        }
    }

    fn prepare_isolation(&self) -> Result<PathBuf, SessionError> {
        let fail = |e: std::io::Error| SessionError::Spawn(format!("isolation directory: {e}"));
        std::fs::create_dir_all(&self.isolation_dir).map_err(fail)?;
        private(&self.isolation_dir, 0o700).map_err(fail)?;
        for sub in ["config", "cache"] {
            std::fs::create_dir_all(self.isolation_dir.join(sub)).map_err(fail)?;
        }
        // An empty config file: no profile, no active profile, no secrets.
        let config = self.isolation_dir.join("scw-empty-config.yaml");
        std::fs::write(&config, b"").map_err(fail)?;
        private(&config, 0o600).map_err(fail)?;
        Ok(config)
    }

    /// The non-secret part of the child environment.
    fn base_environment(&self) -> Result<Vec<(String, SecretString)>, SessionError> {
        let config = self.prepare_isolation()?;
        let dir = |sub: &str| self.isolation_dir.join(sub).to_string_lossy().into_owned();
        let plain = |k: &str, v: String| (k.to_owned(), SecretString::from(v));
        Ok(vec![
            plain("PATH", "/usr/bin:/bin".to_owned()),
            plain("HOME", self.isolation_dir.to_string_lossy().into_owned()),
            plain("XDG_CONFIG_HOME", dir("config")),
            plain("XDG_CACHE_HOME", dir("cache")),
            plain("SCW_CONFIG_PATH", config.to_string_lossy().into_owned()),
        ])
    }

    /// Full child environment for one profile. Secrets are resolved here,
    /// handed to this one child, and never logged.
    pub async fn environment(
        &self,
        profile: &Profile,
        zone: &Zone,
    ) -> Result<Vec<(String, SecretString)>, SessionError> {
        let mut env = self.base_environment()?;
        let resolve = |reference: String| async move {
            self.credentials
                .resolve(&reference)
                .await
                .map_err(|e| SessionError::Spawn(format!("credentials: {e}")))
        };
        env.push((
            "SCW_ACCESS_KEY".to_owned(),
            resolve(profile.access_key_ref.clone()).await?,
        ));
        env.push((
            "SCW_SECRET_KEY".to_owned(),
            resolve(profile.secret_key_ref.clone()).await?,
        ));
        let plain = |k: &str, v: &str| (k.to_owned(), SecretString::from(v.to_owned()));
        env.push(plain(
            "SCW_DEFAULT_ORGANIZATION_ID",
            profile.organization.as_str(),
        ));
        env.push(plain("SCW_DEFAULT_PROJECT_ID", profile.project.as_str()));
        if let Some(region) = Profile::region_of(zone) {
            env.push(plain("SCW_DEFAULT_REGION", &region));
        }
        env.push(plain("SCW_DEFAULT_ZONE", zone.as_str()));
        debug_assert!(env.iter().all(|(k, _)| ENV_ALLOWLIST.contains(&k.as_str())));
        Ok(env)
    }
}

/// Pull a version such as `2.68.0` out of `scw version` output.
pub fn parse_version(output: &str) -> Option<String> {
    output
        .split(|c: char| c.is_whitespace() || c == '"' || c == ',')
        .map(|w| w.trim_start_matches('v'))
        .find(|w| {
            let mut parts = w.split('.');
            let numeric = |p: Option<&str>| {
                p.is_some_and(|x| {
                    !x.is_empty() && x.chars().next().is_some_and(|c| c.is_ascii_digit())
                })
            };
            numeric(parts.next()) && numeric(parts.next()) && numeric(parts.next())
        })
        .map(sanitize)
}

#[async_trait]
impl SessionFactory for ScwLauncher {
    async fn open(
        &self,
        profile: &Profile,
        zone: &Zone,
        kind: SessionKind,
    ) -> Result<Arc<dyn UpstreamSession>, SessionError> {
        check_binary(&profile.scw_path)?;
        let env = self.environment(profile, zone).await?;
        let session = RmcpSession::spawn(
            &profile.scw_path,
            &serve_arguments(kind),
            &env,
            self.connect_timeout,
        )
        .await?;
        Ok(Arc::new(session))
    }

    async fn version(&self, profile: &Profile) -> Option<String> {
        check_binary(&profile.scw_path).ok()?;
        // No credentials for a version check.
        let env = self.base_environment().ok()?;
        let mut command = tokio::process::Command::new(&profile.scw_path);
        command
            .arg("version")
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in &env {
            use secrecy::ExposeSecret;
            command.env(k, v.expose_secret());
        }
        let output = tokio::time::timeout(Duration::from_secs(10), command.output())
            .await
            .ok()?
            .ok()?;
        parse_version(&String::from_utf8_lossy(&output.stdout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_arguments_are_stdio_and_filtered() {
        let ro = serve_arguments(SessionKind::ReadOnly);
        assert_eq!(&ro[..4], ["mcp", "server", "serve", "transport=stdio"]);
        assert!(ro.contains(&"read-only=true".to_owned()));
        for kind in SessionKind::ALL {
            let args = serve_arguments(kind);
            // SEC-03: never the HTTP transport, never an address.
            assert!(!args.iter().any(|a| a.contains("streamable-http")));
            assert!(!args.iter().any(|a| a.starts_with("address")));
            assert!(args.iter().any(|a| a.starts_with("namespaces=")));
        }
        // Runtime cleanup's session cannot even see a snapshot tool.
        let rt = serve_arguments(SessionKind::Runtime);
        let resources = rt.iter().find(|a| a.starts_with("resources=")).unwrap();
        assert!(!resources.contains("snapshot"));
        assert!(rt.contains(&"read-only=false".to_owned()));
        // Only the dedicated session carries snapshot deletion.
        let del = serve_arguments(SessionKind::SnapshotDelete);
        assert!(del.iter().any(|a| a == "resources=snapshot"));
        let art = serve_arguments(SessionKind::Artifacts);
        let verbs = art.iter().find(|a| a.starts_with("verbs=")).unwrap();
        assert!(!verbs.contains("delete"));
    }

    #[test]
    fn delegation_sessions_are_read_only_or_one_namespace() {
        // Delegated reads: read-only over every namespace.
        let ro = serve_arguments(SessionKind::ReadOnlyAll);
        assert_eq!(&ro[..4], ["mcp", "server", "serve", "transport=stdio"]);
        assert!(ro.contains(&"read-only=true".to_owned()));
        assert!(!ro.iter().any(|a| a.starts_with("namespaces=")));
        // Delegated mutations: exactly the namespace of the tool.
        let vpc = serve_arguments(SessionKind::Delegation("vpc".to_owned()));
        assert!(vpc.contains(&"namespaces=vpc".to_owned()));
        assert!(vpc.contains(&"read-only=false".to_owned()));
        assert!(!vpc.iter().any(|a| a.contains("streamable-http")));
        assert!(crate::adapter::is_namespace_name("vpc-gw"));
        assert!(!crate::adapter::is_namespace_name("vpc,iam"));
        assert!(!crate::adapter::is_namespace_name(""));
    }

    #[test]
    fn version_is_extracted_from_various_outputs() {
        assert_eq!(
            parse_version("Version    2.68.0\nBuildDate x").as_deref(),
            Some("2.68.0")
        );
        assert_eq!(
            parse_version("{\"version\": \"v2.68.0\"}").as_deref(),
            Some("2.68.0")
        );
        assert_eq!(parse_version("no version here"), None);
    }

    #[test]
    fn untrusted_binary_paths_are_refused() {
        assert!(check_binary("scw").is_err());
        assert!(check_binary("/nonexistent/scw").is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(check_binary(&dir.path().to_string_lossy()).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin = dir.path().join("scw");
            std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(check_binary(&bin.to_string_lossy()).is_err());
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(check_binary(&bin.to_string_lossy()).is_ok());
        }
    }
}
