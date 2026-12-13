//! On-demand ARM64 Android test environment on an Anbox Cloud Appliance.
//!
//! Pure types and rules: the device profile, the hardware requirement and
//! how a server type is chosen for it, the local pre-check of an APK, the
//! appliance record, and the two environments the appliance compiles to
//! (one that builds it from a clean image, one that runs it from its
//! snapshot). Every cloud mutation goes through [`crate::lifecycle`]; the
//! guest work is done by the `anbox-arm64` installer recipe and its fixed
//! guest helper. The facade is in `app_anbox.rs`.

use crate::config::{
    BaseDto, CandidateDto, EnvironmentManifest, HealthDto, InstallerDto, RetentionDto, SshDto,
};
use crate::error::{AppError, AppResult};
use crate::ports::ProductSpec;
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Name of the reusable artifact, of its record and of the environment
/// that runs it.
pub const ARTIFACT: &str = "anbox-arm64";
/// The environment that builds the appliance from a clean image.
pub const BUILD_ENVIRONMENT: &str = "anbox-arm64-build";
pub const DOC_KIND: &str = "anbox.appliance";
pub const RECIPE: &str = "anbox-arm64";
pub const RECIPE_VERSION: &str = "1";
pub const SECRET_PRO_TOKEN: &str = "ubuntu_pro_token";
/// Default reference to the Ubuntu Pro token.
pub const DEFAULT_PRO_TOKEN_REF: &str = "file:ubuntu_pro_token";
pub const BASE_IMAGE: &str = "ubuntu_noble";
/// Guest paths and names, as the recipe installs them.
pub const HELPER: &str = "/usr/local/bin/scwc-anbox";
pub const APK_DIR: &str = "/srv/scwc-anbox/apk";
pub const OUT_DIR: &str = "/srv/scwc-anbox/out";
pub const VIEW_PATH: &str = "/scwc/view/";
/// The Android instance `anbox run` manages.
pub const RUN_INSTANCE: &str = "scwc-run";
/// Disk left to the operating system, the snap and the APKs; the rest of
/// the root volume becomes Anbox's storage pool.
const SYSTEM_RESERVE_GB: u32 = 30;

// ---------------------------------------------------------------------------
// Device profile
// ---------------------------------------------------------------------------

/// An Android device to approximate. It configures what Anbox can
/// configure (image, screen, resources) and records what it cannot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProfile {
    pub name: String,
    pub reference_device: String,
    /// Android ABI of the reference device.
    pub architecture: String,
    pub reference_processor: String,
    /// Android release of the reference device, for example `16`.
    pub reference_android: String,
    /// Anbox image to run. The closest supported one when the reference
    /// release has no container image.
    pub image: String,
    pub native_width: u32,
    pub native_height: u32,
    /// Logical density at the native resolution.
    pub native_density: u32,
    /// Resolution of the Android display and of the stream.
    pub stream_width: u32,
    pub stream_height: u32,
    /// Logical density at the stream resolution.
    pub density: u32,
    pub fps: u32,
    pub cpus: u32,
    pub memory_gb: u32,
    pub disk_gb: u32,
    /// What the reference device has and this environment does not.
    #[serde(default)]
    pub unavailable: Vec<String>,
}

impl Default for DeviceProfile {
    /// `anbox-cloud-s22-ultra`: Samsung Galaxy S22 Ultra SM-S908B/DS.
    ///
    /// The S22 Ultra reports a logical density of 600 at its native WQHD+
    /// resolution and 450 at FHD+ (its factory setting): the same 384 dp
    /// wide layout. The default here is the native resolution, as the
    /// owner chose on 13 December 2026. The device has been updated to Android 16; the newest
    /// Android image that Anbox runs in a container on ARM64 is Android 15
    /// (seen live on 13 December 2026: the Android 16 and 17 images need
    /// hardware virtualisation).
    fn default() -> Self {
        Self {
            name: "anbox-cloud-s22-ultra".to_owned(),
            reference_device: "Samsung Galaxy S22 Ultra SM-S908B/DS".to_owned(),
            architecture: "arm64-v8a".to_owned(),
            reference_processor: "Samsung Exynos 2200".to_owned(),
            reference_android: "16".to_owned(),
            image: "jammy:android15:arm64".to_owned(),
            native_width: 1440,
            native_height: 3088,
            native_density: 600,
            stream_width: 1440,
            stream_height: 3088,
            density: 600,
            fps: 30,
            cpus: 4,
            memory_gb: 8,
            disk_gb: 16,
            unavailable: [
                "Samsung One UI and Samsung system apps (this is stock Android from AOSP)",
                "Exynos 2200 / Xclipse 920 GPU (rendering and video encoding are software)",
                "Google Play services and Play Store",
                "hardware attestation, Knox, StrongBox (never emulated or spoofed)",
                "camera, microphone, GPS, NFC, Bluetooth, UWB, fingerprint reader, S Pen",
                "motion sensors, telephony and SMS",
                "120 Hz display (the stream is 30 fps by default, 60 at most)",
            ]
            .map(str::to_owned)
            .to_vec(),
        }
    }
}

fn is_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'.' | b'_' | b'/' | b'(' | b')')
        })
}

impl DeviceProfile {
    pub fn validate(&self) -> AppResult<()> {
        let bad = |what: &str| AppError::usage(format!("device profile {}: {what}", self.name));
        if !is_label(&self.name) || self.name.contains(' ') {
            return Err(AppError::usage(
                "device profile: name must be letters, digits, dots, dashes or underscores",
            ));
        }
        if !is_label(&self.reference_device) {
            return Err(bad("reference_device has unsupported characters"));
        }
        if self.architecture != "arm64-v8a" {
            return Err(bad(
                "architecture must be arm64-v8a; the appliance runs on ARM64 instances only",
            ));
        }
        let image_ok = !self.image.is_empty()
            && self.image.len() <= 64
            && self.image.ends_with(":arm64")
            && self
                .image
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'.' | b'_'));
        if !image_ok {
            return Err(bad(
                "image must be an ARM64 Anbox image such as jammy:android15:arm64",
            ));
        }
        for (what, value, low, high) in [
            ("native_width", self.native_width, 240, 7680),
            ("native_height", self.native_height, 240, 7680),
            ("stream_width", self.stream_width, 240, 7680),
            ("stream_height", self.stream_height, 240, 7680),
            ("density", self.density, 80, 800),
            ("native_density", self.native_density, 80, 800),
            ("fps", self.fps, 5, 60),
            ("cpus", self.cpus, 1, 64),
            ("memory_gb", self.memory_gb, 1, 256),
            ("disk_gb", self.disk_gb, 4, 512),
        ] {
            if !(low..=high).contains(&value) {
                return Err(bad(&format!("{what} must be between {low} and {high}")));
            }
        }
        Ok(())
    }

    /// The Android release the image runs, from its name.
    pub fn image_android(&self) -> Option<String> {
        let rest = self.image.split("android").nth(1)?;
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        (!digits.is_empty()).then_some(digits)
    }

    fn recipe_params(&self, storage_gb: u32) -> BTreeMap<String, String> {
        [
            ("storage_gb", storage_gb.to_string()),
            ("profile_name", self.name.clone()),
            ("reference_device", self.reference_device.clone()),
            ("image", self.image.clone()),
            ("native_width", self.native_width.to_string()),
            ("native_height", self.native_height.to_string()),
            ("stream_width", self.stream_width.to_string()),
            ("stream_height", self.stream_height.to_string()),
            ("density", self.density.to_string()),
            ("fps", self.fps.to_string()),
            ("cpus", self.cpus.to_string()),
            ("memory_gb", self.memory_gb.to_string()),
            ("disk_gb", self.disk_gb.to_string()),
        ]
        .map(|(k, v)| (k.to_owned(), v))
        .into()
    }
}

/// What `adb shell getprop`, `wm size` and `wm density` print on a real
/// device, turned into profile fields. Only what those commands state is
/// taken; everything else of `base` is kept.
pub fn profile_from_device(
    base: &DeviceProfile,
    getprop: &str,
    wm_size: &str,
    wm_density: &str,
) -> AppResult<DeviceProfile> {
    let prop = |key: &str| -> Option<String> {
        getprop.lines().find_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix(&format!("[{key}]: ["))?;
            Some(rest.strip_suffix(']')?.to_owned())
        })
    };
    // "Physical size: 1440x3088", optionally followed by "Override size: 1080x2316".
    let size = |label: &str| -> Option<(u32, u32)> {
        let value = wm_size
            .lines()
            .find_map(|l| l.trim().strip_prefix(label))?
            .trim();
        let (w, h) = value.split_once('x')?;
        Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
    };
    let density = |label: &str| -> Option<u32> {
        wm_density
            .lines()
            .find_map(|l| l.trim().strip_prefix(label))?
            .trim()
            .parse()
            .ok()
    };
    let (native_width, native_height) = size("Physical size:")
        .ok_or_else(|| AppError::usage("`wm size` gave no \"Physical size\" line"))?;
    let native_density = density("Physical density:")
        .ok_or_else(|| AppError::usage("`wm density` gave no \"Physical density\" line"))?;
    let abi = prop("ro.product.cpu.abi").unwrap_or_default();
    if abi != "arm64-v8a" {
        return Err(AppError::usage(format!(
            "the device reports the ABI {abi:?}; only arm64-v8a devices can be approximated"
        )));
    }
    let model = prop("ro.product.model").unwrap_or_else(|| "unknown model".to_owned());
    let brand = prop("ro.product.manufacturer").unwrap_or_default();
    let mut profile = base.clone();
    // The current setting of the device is what apps lay out for.
    let (stream_width, stream_height) =
        size("Override size:").unwrap_or((native_width, native_height));
    profile.native_width = native_width;
    profile.native_height = native_height;
    profile.native_density = native_density;
    profile.stream_width = stream_width;
    profile.stream_height = stream_height;
    profile.density = density("Override density:").unwrap_or(native_density);
    profile.reference_device = format!("{brand} {model}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || " -._/()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim()
        .to_owned();
    if let Some(release) = prop("ro.build.version.release") {
        profile.reference_android = release.chars().take_while(char::is_ascii_digit).collect();
    }
    if let Some(soc) = prop("ro.soc.model").or_else(|| prop("ro.board.platform")) {
        profile.reference_processor = soc
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || " -._".contains(*c))
            .collect();
    }
    profile.validate()?;
    Ok(profile)
}

// ---------------------------------------------------------------------------
// Settings and hardware selection
// ---------------------------------------------------------------------------

/// How the appliance is provisioned and for how long it may run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnboxSettings {
    /// Profile alias. The default profile when absent.
    #[serde(default)]
    pub profile: Option<String>,
    /// Zones in order of preference. The zone of the profile when empty.
    #[serde(default)]
    pub zones: Vec<String>,
    /// Instance types in order of preference. When empty, the cheapest
    /// ARM64 types that meet the requirement are discovered.
    #[serde(default)]
    pub instance_types: Vec<String>,
    #[serde(default = "d_vcpus")]
    pub min_vcpus: u32,
    #[serde(default = "d_ram")]
    pub min_ram_gb: u32,
    #[serde(default = "d_disk")]
    pub disk_gb: u32,
    #[serde(default = "d_user")]
    pub ssh_user: String,
    /// Path of the SSH private key registered in the Scaleway project.
    /// When empty, the client's default key is used.
    #[serde(default)]
    pub ssh_key: String,
    /// Reference to the Ubuntu Pro token.
    #[serde(default = "d_pro")]
    pub pro_token_ref: String,
    /// The runtime is destroyed after this long without any use.
    #[serde(default = "d_idle")]
    pub idle_shutdown_minutes: u32,
    /// The runtime is destroyed this long after it started, whatever its use.
    #[serde(default = "d_session")]
    pub max_session_minutes: u32,
    /// Validity of a browser link.
    #[serde(default = "d_link")]
    pub link_minutes: u32,
}

fn d_vcpus() -> u32 {
    8
}
fn d_ram() -> u32 {
    16
}
fn d_disk() -> u32 {
    100
}
fn d_user() -> String {
    "root".to_owned()
}
fn d_pro() -> String {
    DEFAULT_PRO_TOKEN_REF.to_owned()
}
fn d_idle() -> u32 {
    60
}
fn d_session() -> u32 {
    240
}
fn d_link() -> u32 {
    120
}

impl AnboxSettings {
    pub fn with_ssh_key(ssh_key: String) -> Self {
        Self {
            profile: None,
            zones: Vec::new(),
            instance_types: Vec::new(),
            min_vcpus: d_vcpus(),
            min_ram_gb: d_ram(),
            disk_gb: d_disk(),
            ssh_user: d_user(),
            ssh_key,
            pro_token_ref: d_pro(),
            idle_shutdown_minutes: d_idle(),
            max_session_minutes: d_session(),
            link_minutes: d_link(),
        }
    }

    pub fn validate(&self, profile: &DeviceProfile) -> AppResult<()> {
        let bad = |what: &str| AppError::usage(format!("anbox settings: {what}"));
        if self.ssh_key.trim().is_empty() {
            return Err(bad("an SSH private key is required"));
        }
        if !(60..=2000).contains(&self.disk_gb) {
            return Err(bad("disk_gb must be between 60 and 2000"));
        }
        if self.disk_gb < SYSTEM_RESERVE_GB + profile.disk_gb + 14 {
            return Err(bad(&format!(
                "disk_gb {} is too small for a {} GB Android disk plus the Android images and the system",
                self.disk_gb, profile.disk_gb
            )));
        }
        if self.min_vcpus < profile.cpus || self.min_ram_gb < profile.memory_gb + 2 {
            return Err(bad(&format!(
                "the instance requirement ({} vCPUs, {} GB) is below what the device profile gives Android ({} CPUs, {} GB) plus the appliance itself",
                self.min_vcpus, self.min_ram_gb, profile.cpus, profile.memory_gb
            )));
        }
        if !(5..=1440).contains(&self.idle_shutdown_minutes)
            || !(10..=2880).contains(&self.max_session_minutes)
            || !(5..=1440).contains(&self.link_minutes)
        {
            return Err(bad(
                "idle_shutdown_minutes (5 to 1440), max_session_minutes (10 to 2880) and link_minutes (5 to 1440) are out of range",
            ));
        }
        crate::config::check_secret_reference("anbox settings: pro_token_ref", &self.pro_token_ref)
    }

    /// Size of Anbox's storage pool on the root volume.
    pub fn storage_gb(&self) -> u32 {
        self.disk_gb - SYSTEM_RESERVE_GB
    }
}

/// One server type that meets the requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareChoice {
    pub commercial_type: String,
    pub vcpus: Option<u32>,
    pub ram_gb: Option<u32>,
    /// EUR per hour, excluding tax, from the provider's product list.
    pub hourly_eur: Option<String>,
    pub availability: Availability,
}

fn is_arm64(spec: &ProductSpec) -> bool {
    matches!(
        spec.architecture
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("arm64" | "aarch64")
    )
}

/// ARM64 server types that meet the requirement, cheapest first, without
/// those the provider reports out of stock. A type with no known price
/// comes last. With an explicit list in the settings, that list in its
/// order, restricted to what the zone offers as ARM64.
pub fn select_hardware(catalog: &[ProductSpec], settings: &AnboxSettings) -> Vec<HardwareChoice> {
    let choice = |s: &ProductSpec| HardwareChoice {
        commercial_type: s.commercial_type.as_str().to_owned(),
        vcpus: s.vcpus,
        ram_gb: s
            .ram_bytes
            .and_then(|b| u32::try_from(b / (1024 * 1024 * 1024)).ok()),
        hourly_eur: s
            .hourly_rate
            .as_ref()
            .map(|m| m.amount.normalize().to_string()),
        availability: s.availability,
    };
    if !settings.instance_types.is_empty() {
        return settings
            .instance_types
            .iter()
            .filter_map(|wanted| {
                catalog
                    .iter()
                    .find(|s| s.commercial_type.as_str() == wanted && is_arm64(s))
            })
            .map(choice)
            .collect();
    }
    let min_ram = u64::from(settings.min_ram_gb) * 1024 * 1024 * 1024;
    let mut fits: Vec<&ProductSpec> = catalog
        .iter()
        .filter(|s| is_arm64(s))
        .filter(|s| s.gpu_count.unwrap_or(0) == 0)
        .filter(|s| s.vcpus.is_some_and(|c| c >= settings.min_vcpus))
        .filter(|s| s.ram_bytes.is_some_and(|r| r >= min_ram))
        .filter(|s| s.availability != Availability::OutOfStock)
        .collect();
    fits.sort_by(|a, b| {
        let price = |s: &ProductSpec| s.hourly_rate.as_ref().map(|m| m.amount);
        match (price(a), price(b)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| a.commercial_type.as_str().cmp(b.commercial_type.as_str()))
    });
    fits.into_iter().take(4).map(choice).collect()
}

// ---------------------------------------------------------------------------
// Local pre-check of an APK
// ---------------------------------------------------------------------------

/// What the names of the entries of an APK (a ZIP file) say about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApkArchive {
    /// ABIs that have native libraries (`lib/<abi>/...`).
    pub native_abis: Vec<String>,
    pub has_manifest: bool,
    /// APK files inside the archive: an `.apks` or `.xapk` container.
    pub inner_apks: Vec<String>,
    /// OBB expansion files inside a container. They are not installed.
    pub obb_files: Vec<String>,
}

pub fn classify_apk(entries: &[String]) -> ApkArchive {
    let mut native_abis: Vec<String> = entries
        .iter()
        .filter_map(|e| {
            let rest = e.strip_prefix("lib/")?;
            let (abi, file) = rest.split_once('/')?;
            (!abi.is_empty() && file.ends_with(".so")).then(|| abi.to_owned())
        })
        .collect();
    native_abis.sort();
    native_abis.dedup();
    let ends = |suffix: &str| -> Vec<String> {
        entries
            .iter()
            .filter(|e| e.to_ascii_lowercase().ends_with(suffix))
            .cloned()
            .collect()
    };
    ApkArchive {
        native_abis,
        has_manifest: entries.iter().any(|e| e == "AndroidManifest.xml"),
        inner_apks: ends(".apk"),
        obb_files: ends(".obb"),
    }
}

impl ApkArchive {
    /// A plain APK, as opposed to a container of APKs.
    pub fn is_apk(&self) -> bool {
        self.has_manifest
    }

    /// Whether the native code can run on an ARM64 Android. An APK with
    /// no native code runs anywhere.
    pub fn runs_on_arm(&self) -> bool {
        self.native_abis.is_empty()
            || self
                .native_abis
                .iter()
                .any(|a| matches!(a.as_str(), "arm64-v8a" | "armeabi-v7a" | "armeabi"))
    }
}

/// Refuse, before anything is rented, a file that cannot work.
pub fn check_apk(name: &str, archive: &ApkArchive) -> AppResult<()> {
    if !archive.is_apk() && archive.inner_apks.is_empty() {
        return Err(AppError::usage(format!(
            "{name} is neither an APK (no AndroidManifest.xml) nor a container of APKs (.apks, .xapk)"
        )));
    }
    if archive.is_apk() && !archive.runs_on_arm() {
        return Err(AppError::usage(format!(
            "{name} has native code for {} only; this environment runs arm64-v8a and armeabi-v7a. \
             Build or download the ARM variant of the app",
            archive.native_abis.join(", ")
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Record
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnboxState {
    /// Nothing was built.
    Defined,
    /// A snapshot exists, but it was not proven by a restore.
    Captured,
    /// A snapshot restored on another instance passed validation.
    Reusable,
    Failed,
}

impl AnboxState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Defined => "defined",
            Self::Captured => "captured",
            Self::Reusable => "reusable",
            Self::Failed => "failed",
        }
    }
}

/// Metadata of the reusable snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnboxArtifact {
    pub snapshot_id: String,
    pub snapshot_name: String,
    pub zone: String,
    pub size_bytes: Option<u64>,
    /// Architecture, kernel, appliance version, snap revision, Android
    /// image and version, streaming SDK, as the guest reported them.
    pub facts: BTreeMap<String, String>,
    pub built_on: Option<String>,
    pub build_validation: Vec<HealthCheck>,
    /// Checks on an instance restored from the snapshot. Empty until the
    /// restore was validated.
    pub restore_validation: Vec<HealthCheck>,
    pub restored_on: Option<String>,
    /// Seconds from asking for the restored instance to its validation.
    pub restore_seconds: Option<i64>,
    pub prepare_seconds: Option<i64>,
    pub built_at: Timestamp,
}

/// The running appliance, when there is one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnboxRuntime {
    pub deployment: DeploymentId,
    pub hardware: Option<String>,
    /// EUR per hour excluding tax, as attributed to the deployment.
    pub hourly_eur: Option<String>,
    pub public_address: Option<String>,
    pub started_at: Timestamp,
    /// Last use through this client: a run, a link, a screenshot, logs, ADB.
    pub last_activity_at: Timestamp,
    /// SHA-256 fingerprint of the endpoint's self-signed certificate.
    pub certificate_sha256: Option<String>,
    /// Package of the last `anbox run`.
    pub package: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnboxRecord {
    pub name: String,
    pub state: AnboxState,
    pub profile: DeviceProfile,
    pub settings: AnboxSettings,
    pub zone: Option<String>,
    pub candidates: Vec<HardwareChoice>,
    pub artifact: Option<AnboxArtifact>,
    pub runtime: Option<AnboxRuntime>,
    pub last_error: Option<String>,
    pub updated_at: Timestamp,
}

impl AnboxRecord {
    pub fn new(profile: DeviceProfile, settings: AnboxSettings, now: Timestamp) -> Self {
        Self {
            name: ARTIFACT.to_owned(),
            state: AnboxState::Defined,
            profile,
            settings,
            zone: None,
            candidates: Vec::new(),
            artifact: None,
            runtime: None,
            last_error: None,
            updated_at: now,
        }
    }

    /// When the runtime must be destroyed: the earlier of the idle limit
    /// and the session limit. With the reason.
    pub fn deadline(&self) -> Option<(Timestamp, &'static str)> {
        let runtime = self.runtime.as_ref()?;
        let idle = runtime
            .last_activity_at
            .plus_secs(u64::from(self.settings.idle_shutdown_minutes) * 60);
        let session = runtime
            .started_at
            .plus_secs(u64::from(self.settings.max_session_minutes) * 60);
        Some(if idle <= session {
            (idle, "idle limit")
        } else {
            (session, "maximum session duration")
        })
    }
}

// ---------------------------------------------------------------------------
// Environments
// ---------------------------------------------------------------------------

fn environment(
    name: &str,
    description: String,
    record: &AnboxRecord,
    default_profile: &str,
    base: BaseDto,
    build: bool,
) -> AppResult<EnvironmentManifest> {
    record.profile.validate()?;
    record.settings.validate(&record.profile)?;
    let zone = record
        .zone
        .clone()
        .ok_or_else(|| AppError::failure("the appliance has no zone yet"))?;
    if record.candidates.is_empty() {
        return Err(AppError::failure("the appliance has no hardware candidate"));
    }
    Ok(EnvironmentManifest {
        name: name.to_owned(),
        description,
        profile: record
            .settings
            .profile
            .clone()
            .unwrap_or_else(|| default_profile.to_owned()),
        zone,
        base,
        candidates: record
            .candidates
            .iter()
            .map(|c| CandidateDto {
                commercial_type: c.commercial_type.clone(),
                note: None,
                requires_inference_check: false,
            })
            .collect(),
        endpoints: Vec::new(),
        health: HealthDto::default(),
        chat: None,
        installer: Some(InstallerDto {
            recipe: RECIPE.to_owned(),
            version: RECIPE_VERSION.to_owned(),
            params: record.profile.recipe_params(record.settings.storage_gb()),
        }),
        ssh: Some(SshDto {
            user: record.settings.ssh_user.clone(),
            port: 22,
            key_ref: record.settings.ssh_key.clone(),
            pinned_host_key: None,
        }),
        secrets: BTreeMap::from([(
            SECRET_PRO_TOKEN.to_owned(),
            record.settings.pro_token_ref.clone(),
        )]),
        retained_volumes: Vec::new(),
        cost: None,
        retention: RetentionDto {
            keep_last: None,
            max_age_days: None,
            build_cleanup: if build {
                BuildCleanupPolicy::DestroyRuntime
            } else {
                BuildCleanupPolicy::default()
            },
        },
        exit_policy: ExitPolicy::default(),
    })
}

/// The environment that builds the appliance on Ubuntu 24.04.
pub fn build_environment(
    record: &AnboxRecord,
    default_profile: &str,
) -> AppResult<EnvironmentManifest> {
    environment(
        BUILD_ENVIRONMENT,
        format!(
            "build of the Anbox Cloud appliance {ARTIFACT} (profile {})",
            record.profile.name
        ),
        record,
        default_profile,
        BaseDto {
            snapshot: None,
            image: Some(BASE_IMAGE.to_owned()),
            disk_gb: Some(record.settings.disk_gb),
        },
        true,
    )
}

/// The environment that runs the appliance from its snapshot.
pub fn runtime_environment(
    record: &AnboxRecord,
    default_profile: &str,
    snapshot: &str,
) -> AppResult<EnvironmentManifest> {
    environment(
        ARTIFACT,
        format!(
            "Anbox Cloud appliance for testing ARM64 Android apps (profile {})",
            record.profile.name
        ),
        record,
        default_profile,
        BaseDto {
            snapshot: Some(snapshot.to_owned()),
            image: None,
            disk_gb: None,
        },
        false,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    fn spec(
        name: &str,
        arch: &str,
        vcpus: u32,
        ram_gb: u64,
        cents: Option<i64>,
        a: Availability,
    ) -> ProductSpec {
        ProductSpec {
            commercial_type: CommercialType::new(name.to_owned()).unwrap(),
            architecture: Some(arch.to_owned()),
            vcpus: Some(vcpus),
            ram_bytes: Some(ram_gb * 1024 * 1024 * 1024),
            gpu_count: Some(0),
            availability: a,
            hourly_rate: cents.map(|c| {
                Money::new(
                    Decimal::new(c, 3),
                    Currency::new("EUR").unwrap(),
                    TaxTreatment::Excluded,
                )
                .unwrap()
            }),
        }
    }

    fn settings() -> AnboxSettings {
        AnboxSettings::with_ssh_key("/keys/id".to_owned())
    }

    #[test]
    fn the_cheapest_arm64_type_that_meets_the_requirement_comes_first() {
        use Availability::{Available, OutOfStock, Scarce as LowStock};
        let catalog = [
            spec("STANDARD2-A8C-32G", "arm64", 8, 32, Some(234), Available),
            spec("BASIC2-A8C-16G", "arm64", 8, 16, Some(103), Available),
            spec("BASIC2-A4C-16G", "arm64", 4, 16, Some(68), Available),
            spec("BASIC2-A8C-32G", "arm64", 8, 32, Some(137), LowStock),
            spec("BASIC2-A12C-24G", "arm64", 12, 24, Some(157), OutOfStock),
            spec("POP2-8C-32G", "x64", 8, 32, Some(90), Available),
            spec("BASIC2-A16C-64G", "arm64", 16, 64, None, Available),
        ];
        let chosen: Vec<String> = select_hardware(&catalog, &settings())
            .into_iter()
            .map(|c| c.commercial_type)
            .collect();
        // Too small, out of stock and x86 are left out; unknown price last.
        assert_eq!(
            chosen,
            [
                "BASIC2-A8C-16G",
                "BASIC2-A8C-32G",
                "STANDARD2-A8C-32G",
                "BASIC2-A16C-64G"
            ]
        );
        let first = &select_hardware(&catalog, &settings())[0];
        assert_eq!((first.vcpus, first.ram_gb), (Some(8), Some(16)));
        assert_eq!(first.hourly_eur.as_deref(), Some("0.103"));

        // An explicit list is kept in its order, and only as far as offered.
        let mut explicit = settings();
        explicit.instance_types = vec![
            "STANDARD2-A8C-32G".into(),
            "POP2-8C-32G".into(),
            "NOPE".into(),
        ];
        let chosen: Vec<String> = select_hardware(&catalog, &explicit)
            .into_iter()
            .map(|c| c.commercial_type)
            .collect();
        assert_eq!(chosen, ["STANDARD2-A8C-32G"]);
        assert!(select_hardware(&[], &settings()).is_empty());
    }

    #[test]
    fn the_default_profile_is_the_s22_ultra_and_validates() {
        let p = DeviceProfile::default();
        p.validate().unwrap();
        assert_eq!(p.name, "anbox-cloud-s22-ultra");
        assert_eq!((p.native_width, p.native_height), (1440, 3088));
        assert_eq!(
            (p.stream_width, p.stream_height, p.density, p.fps),
            (1440, 3088, 600, 30)
        );
        // The same layout width in dp at both resolutions.
        assert_eq!(
            p.native_width * 160 / p.native_density,
            p.stream_width * 160 / p.density
        );
        assert_eq!(p.image_android().as_deref(), Some("15"));
        assert!(p.unavailable.iter().any(|u| u.contains("One UI")));
        assert!(p.unavailable.iter().any(|u| u.contains("attestation")));
        settings().validate(&p).unwrap();

        for change in [
            (|p: &mut DeviceProfile| p.architecture = "x86_64".into()) as fn(&mut DeviceProfile),
            |p| p.image = "jammy:android15:amd64".into(),
            |p| p.image = "x; reboot".into(),
            |p| p.fps = 120,
            |p| p.name = "has space".into(),
        ] {
            let mut bad = DeviceProfile::default();
            change(&mut bad);
            assert!(bad.validate().is_err());
        }
        let mut small = settings();
        small.disk_gb = 60;
        assert!(small.validate(&p).is_ok());
        small.min_ram_gb = 8;
        assert!(small.validate(&p).is_err());
    }

    #[test]
    fn a_profile_can_be_read_from_a_real_device() {
        let getprop = "[ro.product.model]: [SM-S908B]\n[ro.product.manufacturer]: [samsung]\n\
                       [ro.product.cpu.abi]: [arm64-v8a]\n[ro.build.version.release]: [16]\n\
                       [ro.soc.model]: [s5e9925]\n[ro.serialno]: [R5CT000000X]\n";
        let p = profile_from_device(
            &DeviceProfile::default(),
            getprop,
            "Physical size: 1440x3088\nOverride size: 1080x2316\n",
            "Physical density: 600\nOverride density: 450\n",
        )
        .unwrap();
        assert_eq!(p.reference_device, "samsung SM-S908B");
        assert_eq!(
            (p.native_width, p.native_height, p.native_density),
            (1440, 3088, 600)
        );
        assert_eq!(
            (p.stream_width, p.stream_height, p.density),
            (1080, 2316, 450)
        );
        assert_eq!(p.reference_android, "16");
        assert_eq!(p.reference_processor, "s5e9925");
        // Nothing but the stated fields is taken: no serial number.
        assert!(!serde_json::to_string(&p).unwrap().contains("R5CT"));
        // Without an override the native values are used.
        let p = profile_from_device(
            &DeviceProfile::default(),
            getprop,
            "Physical size: 1440x3088\n",
            "Physical density: 600\n",
        )
        .unwrap();
        assert_eq!((p.stream_width, p.density), (1440, 600));
        // An x86 device cannot be approximated.
        let x86 = getprop.replace("arm64-v8a", "x86_64");
        assert!(
            profile_from_device(
                &DeviceProfile::default(),
                &x86,
                "Physical size: 1x1",
                "Physical density: 160"
            )
            .is_err()
        );
        assert!(
            profile_from_device(
                &DeviceProfile::default(),
                getprop,
                "",
                "Physical density: 600"
            )
            .is_err()
        );
    }

    #[test]
    fn an_apk_is_classified_by_its_entry_names() {
        let names =
            |list: &[&str]| -> Vec<String> { list.iter().map(|s| (*s).to_owned()).collect() };
        let arm = classify_apk(&names(&[
            "AndroidManifest.xml",
            "classes.dex",
            "lib/arm64-v8a/libapp.so",
            "lib/armeabi-v7a/libapp.so",
        ]));
        assert!(arm.is_apk() && arm.runs_on_arm());
        assert_eq!(arm.native_abis, ["arm64-v8a", "armeabi-v7a"]);
        check_apk("a.apk", &arm).unwrap();

        let java_only = classify_apk(&names(&["AndroidManifest.xml", "classes.dex"]));
        assert!(java_only.runs_on_arm());
        check_apk("j.apk", &java_only).unwrap();

        let x86 = classify_apk(&names(&[
            "AndroidManifest.xml",
            "lib/x86_64/libapp.so",
            "lib/x86/libapp.so",
        ]));
        let e = check_apk("x.apk", &x86).unwrap_err();
        assert!(
            e.message.contains("x86, x86_64") && e.message.contains("arm64-v8a"),
            "{}",
            e.message
        );

        let container = classify_apk(&names(&[
            "base.apk",
            "split_config.arm64_v8a.apk",
            "manifest.json",
            "Android/obb/x/main.1.x.obb",
        ]));
        assert!(!container.is_apk());
        assert_eq!(container.inner_apks.len(), 2);
        assert_eq!(container.obb_files.len(), 1);
        check_apk("app.xapk", &container).unwrap();

        let e = check_apk("notes.zip", &classify_apk(&names(&["readme.txt"]))).unwrap_err();
        assert!(e.message.contains("neither an APK"));
    }

    #[test]
    fn the_runtime_ends_at_the_earlier_of_the_two_limits() {
        let mut record = AnboxRecord::new(DeviceProfile::default(), settings(), Timestamp(0));
        assert!(record.deadline().is_none());
        record.runtime = Some(AnboxRuntime {
            deployment: DeploymentId::generate(),
            hardware: None,
            hourly_eur: None,
            public_address: None,
            started_at: Timestamp(1000),
            last_activity_at: Timestamp(1000),
            certificate_sha256: None,
            package: None,
        });
        // Idle limit 60 min, session limit 240 min.
        assert_eq!(
            record.deadline(),
            Some((Timestamp(1000 + 3600), "idle limit"))
        );
        record.runtime.as_mut().unwrap().last_activity_at = Timestamp(1000 + 239 * 60);
        assert_eq!(
            record.deadline(),
            Some((Timestamp(1000 + 240 * 60), "maximum session duration"))
        );
    }

    #[test]
    fn environments_carry_the_profile_and_the_pro_reference_only() {
        let mut record = AnboxRecord::new(DeviceProfile::default(), settings(), Timestamp(0));
        assert!(build_environment(&record, "default").is_err());
        record.zone = Some("fr-par-2".into());
        record.candidates = vec![HardwareChoice {
            commercial_type: "BASIC2-A8C-16G".into(),
            vcpus: Some(8),
            ram_gb: Some(16),
            hourly_eur: Some("0.103".into()),
            availability: Availability::Available,
        }];
        let build = build_environment(&record, "default").unwrap();
        assert_eq!(build.name, BUILD_ENVIRONMENT);
        assert_eq!(build.base.image.as_deref(), Some("ubuntu_noble"));
        assert_eq!(build.base.disk_gb, Some(100));
        let installer = build.installer.unwrap();
        assert_eq!(
            (installer.recipe.as_str(), installer.version.as_str()),
            (RECIPE, RECIPE_VERSION)
        );
        assert_eq!(installer.params["storage_gb"], "70");
        assert_eq!(installer.params["image"], "jammy:android15:arm64");
        assert_eq!(build.secrets[SECRET_PRO_TOKEN], "file:ubuntu_pro_token");
        let runtime =
            runtime_environment(&record, "default", "11111111-2222-3333-4444-555555555555")
                .unwrap();
        assert_eq!(runtime.name, ARTIFACT);
        assert!(runtime.base.image.is_none());
        assert_eq!(runtime.candidates[0].commercial_type, "BASIC2-A8C-16G");
    }
}
