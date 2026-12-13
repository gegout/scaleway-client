//! Local inputs of the `anbox` commands, for the CLI and the MCP tools:
//! the optional configuration file, and a first look at an APK file.
//!
//! An APK is a ZIP archive. Only the names of its entries are read here
//! (the central directory), to refuse a file that cannot work before any
//! instance is rented. The full inspection is done on the appliance with
//! Android's own `aapt`.

use scwc_application::anbox::{AnboxSettings, ApkArchive, DeviceProfile, classify_apk};
use scwc_application::app_anbox::ApkInput;
use scwc_application::error::{AppError, AppResult};
use serde::Deserialize;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// `anbox.toml`: both tables are optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnboxFile {
    #[serde(default)]
    settings: Option<AnboxSettings>,
    #[serde(default)]
    profile: Option<DeviceProfile>,
}

/// What a caller may override on top of the file.
#[derive(Debug, Clone, Default)]
pub struct AnboxOverrides {
    pub config: Option<PathBuf>,
    pub zones: Vec<String>,
    pub instance_types: Vec<String>,
    pub ssh_key: Option<PathBuf>,
}

/// Where the configuration file is looked for when none is named.
pub fn default_config_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => PathBuf::from(std::env::var_os("HOME").filter(|v| !v.is_empty())?).join(".config"),
    };
    Some(base.join("scaleway-client").join("anbox.toml"))
}

pub fn parse_config(text: &str, origin: &str) -> AppResult<(DeviceProfile, AnboxSettings)> {
    let file: AnboxFile =
        toml::from_str(text).map_err(|e| AppError::usage(format!("{origin}: {}", e.message())))?;
    Ok((
        file.profile.unwrap_or_default(),
        file.settings
            .unwrap_or_else(|| AnboxSettings::with_ssh_key(String::new())),
    ))
}

/// The device profile and the settings: defaults, then the file, then the
/// overrides. The SSH key falls back to the client's default key.
pub fn load(overrides: &AnboxOverrides) -> AppResult<(DeviceProfile, AnboxSettings)> {
    let named = overrides.config.is_some();
    let path = overrides.config.clone().or_else(default_config_path);
    let (profile, mut settings) = match path {
        Some(p) if p.is_file() => {
            let text = std::fs::read_to_string(&p)
                .map_err(|e| AppError::usage(format!("{}: {e}", p.display())))?;
            parse_config(&text, &p.display().to_string())?
        }
        Some(p) if named => {
            return Err(AppError::usage(format!("{} does not exist", p.display())));
        }
        _ => (
            DeviceProfile::default(),
            AnboxSettings::with_ssh_key(String::new()),
        ),
    };
    if !overrides.zones.is_empty() {
        settings.zones.clone_from(&overrides.zones);
    }
    if !overrides.instance_types.is_empty() {
        settings
            .instance_types
            .clone_from(&overrides.instance_types);
    }
    if let Some(key) = &overrides.ssh_key {
        settings.ssh_key = std::path::absolute(key)
            .map_err(|e| AppError::usage(format!("{}: {e}", key.display())))?
            .to_string_lossy()
            .into_owned();
    }
    if settings.ssh_key.trim().is_empty() {
        settings.ssh_key = crate::shared::default_ssh_key()?;
    }
    profile.validate()?;
    settings.validate(&profile)?;
    Ok((profile, settings))
}

fn le16(b: &[u8]) -> usize {
    usize::from(u16::from_le_bytes([b[0], b[1]]))
}

fn le32(b: &[u8]) -> u64 {
    u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// The entry names of a ZIP archive, from its central directory.
pub fn zip_entries(path: &Path) -> AppResult<Vec<String>> {
    const EOCD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const ENTRY: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const MAX_DIRECTORY: u64 = 64 * 1024 * 1024;
    let not_zip = || {
        AppError::usage(format!(
            "{} is not a ZIP archive, so it is not an APK",
            path.display()
        ))
    };
    let io = |e: std::io::Error| AppError::usage(format!("{}: {e}", path.display()));
    let mut file = std::fs::File::open(path).map_err(io)?;
    let size = file.metadata().map_err(io)?.len();
    // The end-of-central-directory record is at most 22 + 65535 bytes
    // from the end.
    let tail_len = size.min(22 + 65_535);
    if tail_len < 22 {
        return Err(not_zip());
    }
    file.seek(SeekFrom::Start(size - tail_len)).map_err(io)?;
    let mut tail = vec![0u8; usize::try_from(tail_len).map_err(|_| not_zip())?];
    file.read_exact(&mut tail).map_err(io)?;
    let at = (0..=tail.len() - 22)
        .rev()
        .find(|&i| tail[i..i + 4] == EOCD)
        .ok_or_else(not_zip)?;
    let count = le16(&tail[at + 10..]);
    let (dir_size, dir_offset) = (le32(&tail[at + 12..]), le32(&tail[at + 16..]));
    if dir_size > MAX_DIRECTORY
        || dir_offset
            .checked_add(dir_size)
            .is_none_or(|end| end > size)
    {
        return Err(not_zip());
    }
    file.seek(SeekFrom::Start(dir_offset)).map_err(io)?;
    let mut dir = vec![0u8; usize::try_from(dir_size).map_err(|_| not_zip())?];
    file.read_exact(&mut dir).map_err(io)?;
    let mut names = Vec::with_capacity(count.min(65_535));
    let mut pos = 0usize;
    while pos + 46 <= dir.len() && dir[pos..pos + 4] == ENTRY {
        let (name_len, extra, comment) = (
            le16(&dir[pos + 28..]),
            le16(&dir[pos + 30..]),
            le16(&dir[pos + 32..]),
        );
        let end = pos + 46 + name_len;
        if end > dir.len() {
            return Err(not_zip());
        }
        names.push(String::from_utf8_lossy(&dir[pos + 46..end]).into_owned());
        pos = end + extra + comment;
    }
    if names.is_empty() {
        return Err(not_zip());
    }
    Ok(names)
}

/// A first look at one local APK (or container of APKs).
pub fn apk_input(path: &Path) -> AppResult<ApkInput> {
    let path = std::path::absolute(path)
        .map_err(|e| AppError::usage(format!("{}: {e}", path.display())))?;
    if !path.is_file() {
        return Err(AppError::usage(format!(
            "{} does not exist or is not a file",
            path.display()
        )));
    }
    let archive: ApkArchive = classify_apk(&zip_entries(&path)?);
    Ok(ApkInput { path, archive })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A ZIP archive with stored, empty entries of the given names.
    fn zip(names: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for name in names {
            let offset = u32::try_from(out.len()).unwrap();
            let n = u16::try_from(name.len()).unwrap().to_le_bytes();
            out.extend([0x50, 0x4b, 0x03, 0x04, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend([0u8; 12]);
            out.extend(n);
            out.extend([0, 0]);
            out.extend(name.as_bytes());
            central.extend([0x50, 0x4b, 0x01, 0x02, 20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend([0u8; 12]);
            central.extend(n);
            central.extend([0u8; 12]);
            central.extend(offset.to_le_bytes());
            central.extend(name.as_bytes());
        }
        let (start, len) = (
            u32::try_from(out.len()).unwrap(),
            u32::try_from(central.len()).unwrap(),
        );
        let count = u16::try_from(names.len()).unwrap().to_le_bytes();
        out.extend(central);
        out.extend([0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0]);
        out.extend(count);
        out.extend(count);
        out.extend(len.to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend([0, 0]);
        out
    }

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        path
    }

    #[test]
    fn an_apk_is_read_by_its_central_directory() {
        let dir = tempfile::tempdir().unwrap();
        let arm = write(
            dir.path(),
            "arm.apk",
            &zip(&[
                "AndroidManifest.xml",
                "classes.dex",
                "lib/arm64-v8a/libx.so",
            ]),
        );
        let input = apk_input(&arm).unwrap();
        assert!(input.archive.is_apk());
        assert_eq!(input.archive.native_abis, ["arm64-v8a"]);
        assert!(input.path.is_absolute());

        let x86 = write(
            dir.path(),
            "x86.apk",
            &zip(&["AndroidManifest.xml", "lib/x86_64/libx.so"]),
        );
        let archive = apk_input(&x86).unwrap().archive;
        assert!(!archive.runs_on_arm());

        let container = write(
            dir.path(),
            "app.xapk",
            &zip(&["base.apk", "config.arm64_v8a.apk"]),
        );
        assert_eq!(apk_input(&container).unwrap().archive.inner_apks.len(), 2);

        for (name, bytes) in [
            ("text.apk", b"not a zip at all, just text".to_vec()),
            ("empty.apk", Vec::new()),
        ] {
            let e = apk_input(&write(dir.path(), name, &bytes)).unwrap_err();
            assert!(e.message.contains("not a ZIP archive"), "{}", e.message);
        }
        assert!(apk_input(&dir.path().join("missing.apk")).is_err());
        // A truncated central directory is refused, not read past its end.
        let mut broken = zip(&["AndroidManifest.xml"]);
        let n = broken.len();
        broken[n - 10] = 0xff;
        broken[n - 9] = 0xff;
        assert!(zip_entries(&write(dir.path(), "broken.apk", &broken)).is_err());
    }

    #[test]
    fn configuration_file_is_optional_and_strict() {
        let (profile, settings) = parse_config("", "t").unwrap();
        assert_eq!(profile.name, "anbox-cloud-s22-ultra");
        assert_eq!(
            (settings.min_vcpus, settings.min_ram_gb, settings.disk_gb),
            (8, 16, 100)
        );
        let (profile, settings) = parse_config(
            "[settings]\nzones = [\"fr-par-2\", \"fr-par-1\"]\nidle_shutdown_minutes = 30\nssh_key = \"/k\"\n",
            "t",
        )
        .unwrap();
        assert_eq!(settings.zones, ["fr-par-2", "fr-par-1"]);
        assert_eq!(settings.idle_shutdown_minutes, 30);
        assert_eq!(profile.fps, 30);
        assert!(parse_config("[settings]\nsurprise = 1\n", "t").is_err());
        assert!(parse_config("[other]\n", "t").is_err());
    }

    #[test]
    fn the_shipped_example_is_the_defaults() {
        let text = include_str!("../../../config/anbox.example.toml");
        let (profile, settings) = parse_config(text, "example").unwrap();
        assert_eq!(profile, DeviceProfile::default());
        let mut defaults = AnboxSettings::with_ssh_key(String::new());
        defaults.zones = vec!["fr-par-2".to_owned()];
        assert_eq!(settings, defaults);
    }
}
