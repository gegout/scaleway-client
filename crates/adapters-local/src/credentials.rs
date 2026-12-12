//! Credential resolution (SEC-01). Secrets are resolved only here, from
//! references, and leave only as `SecretString`.
//!
//! Reference schemes:
//! * `keyring:<service>/<account>`: the OS keyring (default);
//! * `file:<key>`: an opt-in protected TOML file with mode 0600, for hosts
//!   without a Secret Service (headless Linux).
//!
//! The OS keyring is reached through the platform's own tool, started with
//! an argument vector: `secret-tool` (libsecret) on Linux, `security` on
//! macOS. That keeps a large native dependency tree out of the binary.

use async_trait::async_trait;
use scwc_application::ports::{CredentialError, CredentialStore};
use secrecy::SecretString;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

pub trait KeyringBackend: Send + Sync {
    /// `Ok(None)`: the keyring works and holds no such entry.
    fn lookup(&self, service: &str, account: &str) -> Result<Option<SecretString>, String>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemKeyring;

impl KeyringBackend for SystemKeyring {
    fn lookup(&self, service: &str, account: &str) -> Result<Option<SecretString>, String> {
        let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
            (
                "security",
                vec!["find-generic-password", "-s", service, "-a", account, "-w"],
            )
        } else {
            (
                "secret-tool",
                vec!["lookup", "service", service, "account", account],
            )
        };
        let output = Command::new(program)
            .args(&args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| {
                format!(
                    "{program} could not be started ({}); install it or enable the protected file fallback under [secrets]",
                    e.kind()
                )
            })?;
        if !output.status.success() {
            return Ok(None);
        }
        let mut value = String::from_utf8(output.stdout)
            .map_err(|_| "keyring returned a value that is not UTF-8".to_owned())?;
        while value.ends_with('\n') || value.ends_with('\r') {
            value.pop();
        }
        if value.is_empty() {
            Ok(None)
        } else {
            Ok(Some(SecretString::from(value)))
        }
    }
}

pub struct LocalCredentialStore {
    keyring: Arc<dyn KeyringBackend>,
    protected_file: Option<PathBuf>,
}

impl LocalCredentialStore {
    pub fn new(keyring: Arc<dyn KeyringBackend>, protected_file: Option<PathBuf>) -> Self {
        Self {
            keyring,
            protected_file,
        }
    }
}

#[cfg(unix)]
fn check_protected(path: &std::path::Path) -> Result<(), CredentialError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)
        .map_err(|e| CredentialError::Unavailable(format!("{}: {e}", path.display())))?;
    if meta.mode() & 0o077 != 0 {
        return Err(CredentialError::Unprotected(format!(
            "{} must have mode 0600 (found {:o})",
            path.display(),
            meta.mode() & 0o777
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_protected(_path: &std::path::Path) -> Result<(), CredentialError> {
    Ok(())
}

fn read_protected(path: &std::path::Path, key: &str) -> Result<SecretString, CredentialError> {
    check_protected(path)?;
    let text = std::fs::read_to_string(path)
        .map_err(|e| CredentialError::Unavailable(format!("{}: {e}", path.display())))?;
    // Parse errors must not echo file content.
    let table: toml::Table = toml::from_str(&text).map_err(|_| {
        CredentialError::Unavailable(format!("{} is not valid TOML", path.display()))
    })?;
    match table.get(key) {
        Some(toml::Value::String(v)) if !v.is_empty() => Ok(SecretString::from(v.clone())),
        Some(_) => Err(CredentialError::Unavailable(format!(
            "entry {key:?} in the protected file must be a non-empty string"
        ))),
        None => Err(CredentialError::NotFound(format!("file:{key}"))),
    }
}

#[async_trait]
impl CredentialStore for LocalCredentialStore {
    async fn resolve(&self, reference: &str) -> Result<SecretString, CredentialError> {
        if let Some(rest) = reference.strip_prefix("keyring:") {
            let Some((service, account)) = rest.split_once('/') else {
                return Err(CredentialError::UnsupportedReference(reference.to_owned()));
            };
            if service.is_empty() || account.is_empty() {
                return Err(CredentialError::UnsupportedReference(reference.to_owned()));
            }
            let (keyring, service, account, reference) = (
                self.keyring.clone(),
                service.to_owned(),
                account.to_owned(),
                reference.to_owned(),
            );
            return tokio::task::spawn_blocking(move || match keyring.lookup(&service, &account) {
                Ok(Some(secret)) => Ok(secret),
                Ok(None) => Err(CredentialError::NotFound(reference)),
                Err(e) => Err(CredentialError::Unavailable(e)),
            })
            .await
            .map_err(|e| CredentialError::Unavailable(e.to_string()))?;
        }
        if let Some(key) = reference.strip_prefix("file:") {
            let Some(path) = self.protected_file.clone() else {
                return Err(CredentialError::Unavailable(
                    "the protected file fallback is not enabled; set [secrets].protected_file"
                        .to_owned(),
                ));
            };
            let key = key.to_owned();
            return tokio::task::spawn_blocking(move || read_protected(&path, &key))
                .await
                .map_err(|e| CredentialError::Unavailable(e.to_string()))?;
        }
        // Do not echo the input: it may be a pasted secret value.
        Err(CredentialError::UnsupportedReference(
            "<not a keyring: or file: reference>".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::ExposeSecret;
    use std::io::Write;

    struct FakeKeyring(Result<Option<&'static str>, &'static str>);
    impl KeyringBackend for FakeKeyring {
        fn lookup(&self, service: &str, account: &str) -> Result<Option<SecretString>, String> {
            assert_eq!(
                (service, account),
                ("scaleway-client", "default-secret-key")
            );
            self.0
                .map(|o| o.map(SecretString::from))
                .map_err(str::to_owned)
        }
    }

    fn store(k: FakeKeyring, file: Option<PathBuf>) -> LocalCredentialStore {
        LocalCredentialStore::new(Arc::new(k), file)
    }

    #[tokio::test]
    async fn keyring_reference_resolves() {
        let s = store(FakeKeyring(Ok(Some("s3cr3t"))), None);
        let v = s
            .resolve("keyring:scaleway-client/default-secret-key")
            .await
            .unwrap();
        assert_eq!(v.expose_secret(), "s3cr3t");
        // Debug output of a secret never shows the value.
        assert!(!format!("{v:?}").contains("s3cr3t"));
    }

    #[tokio::test]
    async fn missing_entry_and_missing_keyring_are_distinct() {
        let s = store(FakeKeyring(Ok(None)), None);
        assert!(matches!(
            s.resolve("keyring:scaleway-client/default-secret-key")
                .await,
            Err(CredentialError::NotFound(_))
        ));
        let s = store(FakeKeyring(Err("no secret service")), None);
        assert!(matches!(
            s.resolve("keyring:scaleway-client/default-secret-key")
                .await,
            Err(CredentialError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn protected_file_is_opt_in_and_must_be_0600() {
        let s = store(FakeKeyring(Ok(None)), None);
        assert!(matches!(
            s.resolve("file:nemotron_api_key").await,
            Err(CredentialError::Unavailable(_))
        ));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.toml");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "nemotron_api_key = \"tok-123\"").unwrap();
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let s = store(FakeKeyring(Ok(None)), Some(path.clone()));
            assert!(matches!(
                s.resolve("file:nemotron_api_key").await,
                Err(CredentialError::Unprotected(_))
            ));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let s = store(FakeKeyring(Ok(None)), Some(path));
        assert_eq!(
            s.resolve("file:nemotron_api_key")
                .await
                .unwrap()
                .expose_secret(),
            "tok-123"
        );
        assert!(matches!(
            s.resolve("file:absent").await,
            Err(CredentialError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn a_pasted_value_is_rejected_without_being_echoed() {
        let s = store(FakeKeyring(Ok(None)), None);
        let err = s.resolve("3f2b6c1e-raw-secret-value").await.unwrap_err();
        assert!(!err.to_string().contains("3f2b6c1e"));
    }
}
