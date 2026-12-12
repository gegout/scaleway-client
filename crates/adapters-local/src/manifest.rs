//! Local files and TOML for catalog manifests (design v2, section 4).
//!
//! The application layer owns the rules; this adapter only reads bounded
//! files, writes new files without overwriting, and converts between TOML
//! and the JSON value the application parses.

use async_trait::async_trait;
use scwc_application::catalog::ManifestIo;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default)]
pub struct LocalManifestIo;

fn strip_nulls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(strip_nulls);
        }
        serde_json::Value::Array(items) => {
            items.retain(|v| !v.is_null());
            items.iter_mut().for_each(strip_nulls);
        }
        _ => {}
    }
}

#[async_trait]
impl ManifestIo for LocalManifestIo {
    fn toml_to_json(&self, text: &str) -> Result<serde_json::Value, String> {
        toml::from_str::<serde_json::Value>(text).map_err(|e| e.message().to_owned())
    }

    fn json_to_toml(&self, value: &serde_json::Value) -> Result<String, String> {
        // TOML has no null: an absent key says the same thing.
        let mut value = value.clone();
        strip_nulls(&mut value);
        let table = toml::Table::try_from(value).map_err(|e| e.to_string())?;
        toml::to_string_pretty(&table).map_err(|e| e.to_string())
    }

    fn absolute(&self, path: &Path) -> Result<PathBuf, String> {
        std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))
    }

    async fn is_dir(&self, path: &Path) -> bool {
        tokio::fs::metadata(path)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
    }

    async fn exists(&self, path: &Path) -> bool {
        tokio::fs::symlink_metadata(path).await.is_ok()
    }

    async fn read(&self, path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
        use tokio::io::AsyncReadExt;
        let err = |e: std::io::Error| format!("cannot read {}: {e}", path.display());
        let file = tokio::fs::File::open(path).await.map_err(err)?;
        let meta = file.metadata().await.map_err(err)?;
        if !meta.is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        // Read one byte past the bound: the size on disk may change, and
        // special files report no size.
        let limit = u64::try_from(max_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let mut bytes = Vec::new();
        file.take(limit)
            .read_to_end(&mut bytes)
            .await
            .map_err(err)?;
        if bytes.len() > max_bytes {
            return Err(format!(
                "{} is larger than {max_bytes} bytes",
                path.display()
            ));
        }
        Ok(bytes)
    }

    async fn list_files(&self, dir: &Path) -> Result<Vec<PathBuf>, String> {
        let err = |e: std::io::Error| format!("cannot list {}: {e}", dir.display());
        let mut entries = tokio::fs::read_dir(dir).await.map_err(err)?;
        let mut files = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(err)? {
            let path = entry.path();
            if tokio::fs::metadata(&path)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                files.push(path);
            }
        }
        files.sort();
        Ok(files)
    }

    async fn create_dir_all(&self, dir: &Path) -> Result<(), String> {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))
    }

    async fn write_new(&self, path: &Path, text: &str) -> Result<(), String> {
        use tokio::io::AsyncWriteExt;
        let err = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
        // `create_new` fails when the file exists: nothing is overwritten.
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .await
            .map_err(err)?;
        file.write_all(text.as_bytes()).await.map_err(err)?;
        file.flush().await.map_err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn toml_and_json_convert_both_ways() {
        let io = LocalManifestIo;
        let value = io
            .toml_to_json(
                "name = \"a\"\ntags = [\"x\"]\n[policy]\nreuse = true\n[[candidates]]\ntype = \"L4-1-24G\"\n",
            )
            .unwrap();
        assert_eq!(
            value,
            json!({"name": "a", "tags": ["x"], "policy": {"reuse": true}, "candidates": [{"type": "L4-1-24G"}]})
        );
        let text = io
            .json_to_toml(&json!({
                "policy": {"reuse": true, "lease_secs": null},
                "name": "a",
                "steps": [{"name": "one", "run": "set -e\necho hi\n", "script": null}]
            }))
            .unwrap();
        assert!(!text.contains("null"), "{text}");
        assert!(!text.contains("lease_secs"), "{text}");
        let back = io.toml_to_json(&text).unwrap();
        assert_eq!(back["steps"][0]["run"], "set -e\necho hi\n");
        assert_eq!(back["policy"], json!({"reuse": true}));
        assert!(io.toml_to_json("name = ").is_err());
        assert!(io.json_to_toml(&json!([1, 2])).is_err());
    }

    #[tokio::test]
    async fn reads_are_bounded_and_writes_never_overwrite() {
        let io = LocalManifestIo;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.toml");
        io.write_new(&file, "0123456789").await.unwrap();
        assert!(io.exists(&file).await);
        assert!(!io.is_dir(&file).await);
        assert!(io.is_dir(dir.path()).await);
        assert_eq!(io.read(&file, 10).await.unwrap(), b"0123456789");
        let err = io.read(&file, 9).await.unwrap_err();
        assert!(err.contains("larger than 9 bytes"), "{err}");
        let err = io.write_new(&file, "other").await.unwrap_err();
        assert!(err.contains("cannot write"), "{err}");
        assert_eq!(io.read(&file, 100).await.unwrap(), b"0123456789");
        assert!(io.read(dir.path(), 100).await.is_err());
        assert!(io.read(&dir.path().join("missing"), 100).await.is_err());

        io.create_dir_all(&dir.path().join("sub/deeper"))
            .await
            .unwrap();
        io.write_new(&dir.path().join("b.json"), "{}")
            .await
            .unwrap();
        let files = io.list_files(dir.path()).await.unwrap();
        assert_eq!(
            files,
            [dir.path().join("a.toml"), dir.path().join("b.json")]
        );
        assert!(io.absolute(Path::new("x.toml")).unwrap().is_absolute());
    }
}
