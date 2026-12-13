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
    generated_dir: Option<PathBuf>,
}

impl LocalCredentialStore {
    pub fn new(keyring: Arc<dyn KeyringBackend>, protected_file: Option<PathBuf>) -> Self {
        Self {
            keyring,
            protected_file,
            generated_dir: None,
        }
    }

    /// Directory of the keys this client generates: one file of mode 0600
    /// per key, in a directory of mode 0700. Without it, generating fails.
    #[must_use]
    pub fn with_generated_dir(mut self, dir: PathBuf) -> Self {
        self.generated_dir = Some(dir);
        self
    }

    fn generated_path(&self, name: &str) -> Result<PathBuf, CredentialError> {
        let dir = self.generated_dir.as_ref().ok_or_else(|| {
            CredentialError::Unavailable("no directory for generated keys is configured".to_owned())
        })?;
        let plain = !name.is_empty()
            && name.len() <= 120
            && !name.starts_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        if !plain {
            return Err(CredentialError::UnsupportedReference(
                "<generated key names use letters, digits, dots, dashes and underscores>"
                    .to_owned(),
            ));
        }
        Ok(dir.join(format!("{name}.key")))
    }
}

/// 32 random bytes from the operating system, as a key of 64 hex digits
/// behind a recognizable prefix.
fn random_key() -> Result<String, CredentialError> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| CredentialError::Unavailable(format!("no random source: {e}")))?;
    let mut key = String::from("scwc-");
    for b in bytes {
        key.push_str(&format!("{b:02x}"));
    }
    Ok(key)
}

fn write_generated(path: &std::path::Path, value: &str) -> Result<(), CredentialError> {
    use std::io::Write;
    let unavailable =
        |e: std::io::Error| CredentialError::Unavailable(format!("{}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(unavailable)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(unavailable)?;
        }
    }
    // A new file with the final mode, then an atomic rename: the key is
    // never readable by others, and never half written.
    let tmp = path.with_extension("key.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(unavailable)?;
    file.write_all(value.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(unavailable)?;
    std::fs::rename(&tmp, path).map_err(unavailable)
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
        if let Some(name) = reference.strip_prefix(scwc_application::ports::GENERATED_SCHEME) {
            let path = self.generated_path(name)?;
            let reference = reference.to_owned();
            return tokio::task::spawn_blocking(move || {
                if !path.exists() {
                    return Err(CredentialError::NotFound(reference));
                }
                check_protected(&path)?;
                let text = std::fs::read_to_string(&path).map_err(|e| {
                    CredentialError::Unavailable(format!("{}: {e}", path.display()))
                })?;
                let value = text.trim();
                if value.is_empty() {
                    return Err(CredentialError::NotFound(reference));
                }
                Ok(SecretString::from(value.to_owned()))
            })
            .await
            .map_err(|e| CredentialError::Unavailable(e.to_string()))?;
        }
        // Do not echo the input: it may be a pasted secret value.
        Err(CredentialError::UnsupportedReference(
            "<not a keyring:, file: or generated: reference>".to_owned(),
        ))
    }

    async fn generate(&self, name: &str) -> Result<SecretString, CredentialError> {
        let path = self.generated_path(name)?;
        tokio::task::spawn_blocking(move || {
            let key = random_key()?;
            write_generated(&path, &key)?;
            Ok(SecretString::from(key))
        })
        .await
        .map_err(|e| CredentialError::Unavailable(e.to_string()))?
    }

    async fn forget(&self, name: &str) -> Result<(), CredentialError> {
        let path = self.generated_path(name)?;
        tokio::task::spawn_blocking(move || match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(CredentialError::Unavailable(format!(
                "{}: {e}",
                path.display()
            ))),
        })
        .await
        .map_err(|e| CredentialError::Unavailable(e.to_string()))?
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

    #[tokio::test]
    async fn generated_keys_are_random_private_files_and_can_be_forgotten() {
        use scwc_application::ports::GENERATED_SCHEME;
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("generated-keys");
        let store = LocalCredentialStore::new(Arc::new(FakeKeyring(Ok(None))), None)
            .with_generated_dir(keys.clone());
        let name = "inference-snap.nemotron";
        let reference = format!("{GENERATED_SCHEME}{name}");

        assert!(matches!(
            store.resolve(&reference).await,
            Err(CredentialError::NotFound(_))
        ));
        let first = store.generate(name).await.unwrap();
        let first = first.expose_secret().to_owned();
        assert!(
            first.starts_with("scwc-") && first.len() == 69,
            "{}",
            first.len()
        );
        assert!(first[5..].bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            store.resolve(&reference).await.unwrap().expose_secret(),
            first
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let file = keys.join(format!("{name}.key"));
            assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(&keys).unwrap().mode() & 0o777, 0o700);
        }
        // Generating again replaces the key.
        let second = store.generate(name).await.unwrap();
        assert_ne!(second.expose_secret(), first);
        assert_eq!(
            store.resolve(&reference).await.unwrap().expose_secret(),
            second.expose_secret()
        );
        store.forget(name).await.unwrap();
        store.forget(name).await.unwrap();
        assert!(store.resolve(&reference).await.is_err());

        // A name cannot leave the directory.
        for bad in ["../x", "a/b", "", ".hidden"] {
            assert!(store.generate(bad).await.is_err(), "{bad}");
        }
        // Without a directory nothing is generated.
        let none = LocalCredentialStore::new(Arc::new(FakeKeyring(Ok(None))), None);
        assert!(none.generate(name).await.is_err());
    }
}
