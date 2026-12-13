//! The estimates file: `estimates.toml` next to the configuration.
//!
//! When the file does not exist the shipped defaults are used; the file
//! is created by the first update. It holds no secret.

use async_trait::async_trait;
use scwc_application::estimates::{EstimateBook, EstimateStore};
use std::path::PathBuf;

/// The defaults shipped with the client: figures measured on real runs.
pub const DEFAULT_ESTIMATES: &str = include_str!("../../../config/estimates.default.toml");

const HEADER: &str = "# scaleway-client: duration and cost estimates.\n\
# Read before a run, rewritten after a run with what was measured.\n\
# ESTIMATES from earlier runs on this machine, excluding tax; never\n\
# provider-reported billing. You may edit the values; comments are not kept.\n\
# compute_seconds: instance-seconds billed during the operation.\n\
# samples = 0: a starting value that was never measured.\n\n";

pub struct TomlEstimateStore {
    path: PathBuf,
}

impl TomlEstimateStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn defaults() -> Result<EstimateBook, String> {
        toml::from_str(DEFAULT_ESTIMATES).map_err(|e| format!("shipped estimates: {e}"))
    }
}

#[async_trait]
impl EstimateStore for TomlEstimateStore {
    async fn load(&self) -> Result<EstimateBook, String> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::defaults(),
            Err(e) => Err(format!("{}: {e}", path.display())),
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn save(&self, book: &EstimateBook) -> Result<(), String> {
        let path = self.path.clone();
        let body = toml::to_string_pretty(book).map_err(|e| e.to_string())?;
        tokio::task::spawn_blocking(move || {
            let fail = |e: std::io::Error| format!("{}: {e}", path.display());
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(fail)?;
            }
            // Written whole, then renamed: a reader never sees half a file.
            let tmp = path.with_extension("toml.tmp");
            std::fs::write(&tmp, format!("{HEADER}{body}")).map_err(fail)?;
            std::fs::rename(&tmp, &path).map_err(fail)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    fn location(&self) -> String {
        self.path.display().to_string()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_defaults_parse_and_cover_the_inference_snap_operations() {
        let book = TomlEstimateStore::defaults().unwrap();
        assert_eq!(book.schema, 1);
        for operation in ["build", "deploy", "validate", "capture", "destroy"] {
            let name = format!("inference-snap.{operation}");
            assert!(
                book.lookup(&name, "a-snap-never-seen", None).is_some(),
                "{name}"
            );
        }
        let e = book.estimate(
            "inference-snap.build",
            "qwen3-6",
            Some("L4-1-24G"),
            Some(200),
            false,
        );
        assert_eq!(e.duration_seconds, Some(1645));
        assert_eq!(e.samples, 1);
        assert!(e.compute_cost_eur.unwrap() > 0.3);
    }

    #[tokio::test]
    async fn a_missing_file_gives_the_defaults_and_an_update_creates_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = TomlEstimateStore::new(dir.path().join("cfg").join("estimates.toml"));
        let mut book = store.load().await.unwrap();
        assert_eq!(book, TomlEstimateStore::defaults().unwrap());
        book.observe(
            "inference-snap.deploy",
            "mine",
            Some("L4-1-24G"),
            77,
            77,
            "2026-12-14",
        );
        store.save(&book).await.unwrap();
        let again = store.load().await.unwrap();
        assert_eq!(again, book);
        let text = std::fs::read_to_string(dir.path().join("cfg/estimates.toml")).unwrap();
        assert!(text.starts_with("# scaleway-client: duration and cost estimates."));
        assert!(text.contains("subject = \"mine\""));
        // A broken file is an error, not silently replaced.
        std::fs::write(dir.path().join("cfg/estimates.toml"), "schema = [").unwrap();
        assert!(store.load().await.is_err());
    }
}
