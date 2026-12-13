//! Inference appliance builder: turn any Canonical inference snap into a
//! validated, reusable snapshot (an "appliance").
//!
//! Nothing here talks to Scaleway or to a guest directly. The manifest is
//! compiled into ordinary environments and every cloud mutation goes
//! through [`Lifecycle`] (deploy, build, capture, destroy), so ownership
//! markers, the journal, the hardware fallback, cleanup and reconciliation
//! apply unchanged. What is snap specific lives in the manifest and in the
//! `inference-snap-appliance` installer recipe.
//!
//! Layout:
//! * [`InferenceManifest`]: the deployment manifest and its validation;
//! * [`ApplianceRecord`]: the catalog record with the snapshot metadata and
//!   the validation state;
//! * `impl Lifecycle`: validation of a running appliance (guest checks,
//!   reboot, external checks through the public endpoint).
//!
//! The facade methods are in `app_inference.rs`.

use crate::config::{
    BaseDto, CandidateDto, ChatDto, EndpointDto, EnvironmentManifest, HealthDto, InstallerDto,
    RetentionDto, SshDto,
};
use crate::error::{AppError, AppResult};
use crate::factory::{install_error, is_resource_name};
use crate::inference_snaps::{self, SnapInfo};
use crate::lifecycle::Lifecycle;
use crate::ports::*;
use crate::records::DeploymentRecord;
use crate::redact::sanitize;
use scwc_domain::*;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use tokio_util::sync::CancellationToken;

/// The installer recipe that builds an appliance.
pub const RECIPE: &str = "inference-snap-appliance";
/// Plain HTTP on port 80.
pub const RECIPE_VERSION: &str = "1";
/// HTTPS on port 443, with a certificate supplied by reference and
/// injected at deploy time.
pub const RECIPE_VERSION_TLS: &str = "1-tls";
/// HTTPS on port 443, with a certificate generated on each instance.
pub const RECIPE_VERSION_TLS_SELF_SIGNED: &str = "1-tls-selfsigned";
/// The public port of the proxy: fixed by the scheme, never configured.
pub const HTTP_PORT: u16 = 80;
pub const HTTPS_PORT: u16 = 443;
/// Prefix of the name of a generated API key. The environment name follows.
pub const KEY_PREFIX: &str = "inference-snap.";

/// Name of the generated API key of one environment (the build
/// environment or the appliance environment).
pub fn api_key_name(environment: &str) -> String {
    format!("{KEY_PREFIX}{environment}")
}

/// Reference to the generated API key of one environment.
pub fn api_key_reference(environment: &str) -> String {
    format!("{GENERATED_SCHEME}{}", api_key_name(environment))
}

/// Defaults of a manifest made from a snap name alone. They are starting
/// points that a build verifies, not facts: the image label was booted
/// live on 12 December 2026; the hardware lists are ordered by price.
pub mod defaults {
    pub const VERSION: &str = "1.0";
    pub const GPU_IMAGE: &str = "ubuntu_noble_gpu_os_13_nvidia";
    pub const GPU_TYPES: [&str; 2] = ["L40S-1-48G", "H100-1-80G"];
    pub const GPU_DISK_GB: u32 = 200;
    pub const CPU_IMAGE: &str = "ubuntu_noble";
    pub const CPU_TYPES: [&str; 2] = ["POP2-4C-16G", "POP2-8C-32G"];
    pub const CPU_DISK_GB: u32 = 60;
    pub const SSH_USER: &str = "root";
}
/// Document kind of [`ApplianceRecord`]. The key is the appliance name.
pub const DOC_KIND: &str = "inference.appliance";
/// Suffix of the environment that builds from the base image.
pub const BUILD_SUFFIX: &str = "-build";
/// Name of the public endpoint in the appliance environment.
pub const ENDPOINT: &str = "openai";

/// Names of the secret references the recipe needs.
pub mod secret {
    pub const API_KEY: &str = "api_key";
    pub const TLS_CERTIFICATE: &str = "tls_certificate";
    pub const TLS_PRIVATE_KEY: &str = "tls_private_key";
}

/// Fact keys reported by the recipe (`Installer::facts`).
pub mod fact {
    pub const OS: &str = "os";
    pub const OS_VERSION: &str = "os_version";
    pub const KERNEL: &str = "kernel";
    pub const ARCHITECTURE: &str = "architecture";
    pub const GPU_NAME: &str = "gpu_name";
    pub const NVIDIA_DRIVER: &str = "nvidia_driver";
    pub const SNAP: &str = "snap";
    pub const SNAP_VERSION: &str = "snap_version";
    pub const SNAP_REVISION: &str = "snap_revision";
    pub const SNAP_CHANNEL: &str = "snap_channel";
    pub const ENGINE: &str = "engine";
    pub const MODEL: &str = "model";
    pub const MODEL_CHECKSUM: &str = "model_checksum";
    pub const WEIGHTS_FINGERPRINT: &str = "weights_fingerprint";
    pub const BOOT_ID: &str = "boot_id";
    pub const BACKEND_PORT: &str = "backend_port";
    pub const TLS_CERTIFICATE_SHA256: &str = "tls_certificate_sha256";
    pub const TLS_CERTIFICATE_PEM: &str = "tls_certificate_pem";
}

/// Names of the checks this module adds to the recipe's own checks.
pub mod check {
    pub const REBOOT: &str = "reboot";
    pub const AUTOSTART_AFTER_REBOOT: &str = "autostart_after_reboot";
    pub const NO_DOWNLOAD_AFTER_REBOOT: &str = "no_download_after_reboot";
    pub const WEIGHTS_MATCH_BUILD: &str = "weights_match_build";
    pub const EXTERNAL_MODELS: &str = "external_models";
    pub const EXTERNAL_UNAUTHORIZED: &str = "external_unauthorized_rejected";
    pub const EXTERNAL_STREAMING: &str = "external_streaming";
    pub const EXTERNAL_BACKEND_CLOSED: &str = "external_backend_closed";
    pub const EXTERNAL_MANAGEMENT_CLOSED: &str = "external_management_closed";
    pub const EXTERNAL_TLS: &str = "external_tls";
}

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentSection {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Profile name. The default profile when absent.
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeSection {
    pub zone: String,
    #[serde(default = "d_architecture")]
    pub architecture: String,
    /// Image label as the provider knows it. It is used as given and never
    /// guessed: an unknown label fails at provisioning.
    pub image: String,
    /// Ordered fallback list. One attempt per type, in this zone only.
    pub instance_types: Vec<String>,
    /// Types believed to be compatible but not validated by this build.
    /// They are recorded as potential, never as validated.
    #[serde(default)]
    pub potential_instance_types: Vec<String>,
}

fn d_architecture() -> String {
    "amd64".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageSection {
    pub size_gb: u32,
    pub snapshot_name: String,
    #[serde(default = "d_true")]
    pub protect_snapshot: bool,
}

fn d_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceSection {
    pub snap: String,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    /// `auto` (default) or an engine name reported by the snap.
    #[serde(default)]
    pub engine: Option<String>,
    /// Model identifier that `/v1/models` must list. When absent the model
    /// the snap serves is recorded.
    #[serde(default)]
    pub model: Option<String>,
    /// `nvidia` (default) or `none` for a CPU-only appliance.
    #[serde(default)]
    pub gpu: Option<String>,
    /// Port of the snap's API on the guest's loopback. When absent it is
    /// the port the inference snaps documentation reserves for the snap.
    /// Needed only for a snap the documentation does not list.
    #[serde(default)]
    pub backend_port: Option<u16>,
    /// Second port of the snap, kept closed to the outside. When absent it
    /// is the documented second port of the snap, if any.
    #[serde(default)]
    pub management_port: Option<u16>,
    #[serde(default = "d_startup")]
    pub startup_timeout_seconds: u64,
    #[serde(default)]
    pub request_timeout_seconds: Option<u64>,
    #[serde(default)]
    pub min_free_disk_gb: Option<u32>,
    /// `auto` (default) or `skip`: whether the recipe may complete the
    /// NVIDIA userspace libraries that snaps need.
    #[serde(default)]
    pub nvidia_userspace: Option<String>,
}

fn d_startup() -> u64 {
    1200
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthenticationSection {
    /// Only `bearer` is implemented. The key itself is not configured: it
    /// is generated for each build and each deployment, and handed to
    /// whoever asked for the appliance.
    #[serde(rename = "type", default = "d_bearer")]
    pub kind: String,
}

fn d_bearer() -> String {
    "bearer".to_owned()
}

impl Default for AuthenticationSection {
    fn default() -> Self {
        Self { kind: d_bearer() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsSection {
    pub certificate_ref: String,
    pub private_key_ref: String,
    /// Name the certificate is valid for. External checks use it instead
    /// of the bare IP address. It must resolve to the instance.
    #[serde(default)]
    pub public_host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSection {
    /// IPv4 address nginx listens on. `0.0.0.0` when absent. Give a private
    /// network address to keep the API off the public interface.
    #[serde(default)]
    pub listen_address: Option<String>,
    /// `ufw` (default) or `none`.
    #[serde(default)]
    pub firewall: Option<String>,
    /// A certificate supplied by reference, for HTTPS on port 443. Without
    /// it, HTTPS uses a certificate generated on each instance.
    #[serde(default)]
    pub tls: Option<TlsSection>,
    /// `true`: the proxy serves plain HTTP on port 80, which sends the
    /// bearer token and the conversation unencrypted. `false` (default):
    /// HTTPS on port 443.
    #[serde(default)]
    pub allow_plain_http: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleSection {
    #[serde(default = "d_true")]
    pub cleanup_on_failure: bool,
    #[serde(default = "d_true")]
    pub cleanup_after_capture: bool,
    #[serde(default = "d_true")]
    pub validate_snapshot_restore: bool,
    /// Reboot the guest during validation to prove automatic startup.
    #[serde(default = "d_true")]
    pub reboot_validation: bool,
}

impl Default for LifecycleSection {
    fn default() -> Self {
        Self {
            cleanup_on_failure: true,
            cleanup_after_capture: true,
            validate_snapshot_restore: true,
            reboot_validation: true,
        }
    }
}

/// The deployment manifest of one inference appliance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceManifest {
    pub environment: EnvironmentSection,
    pub compute: ComputeSection,
    pub storage: StorageSection,
    pub inference: InferenceSection,
    #[serde(default)]
    pub authentication: AuthenticationSection,
    #[serde(default)]
    pub network: NetworkSection,
    pub ssh: SshDto,
    #[serde(default)]
    pub lifecycle: LifecycleSection,
}

/// A bare key name means a key of the protected secrets file.
pub fn secret_reference(raw: &str) -> String {
    if raw.starts_with("file:") || raw.starts_with("keyring:") {
        raw.to_owned()
    } else {
        format!("file:{raw}")
    }
}

/// How the public endpoint is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Plain HTTP on port 80.
    Http,
    /// HTTPS on port 443, certificate generated on the instance.
    HttpsSelfSigned,
    /// HTTPS on port 443, certificate supplied by reference.
    HttpsSupplied,
}

/// What a manifest made from a snap name alone still needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapRequest {
    /// Name of the inference snap in the Snap Store.
    pub snap: String,
    /// Appliance name. The snap name when absent.
    pub name: Option<String>,
    /// The zone of the profile when absent.
    pub zone: Option<String>,
    /// Path of the SSH private key this client uses to reach the guest.
    pub ssh_key: String,
    /// Ordered hardware list. The default list when empty.
    pub instance_types: Vec<String>,
    /// Snap channel, for example `beta`. The store default when absent.
    pub channel: Option<String>,
    /// A CPU-only appliance on a plain Ubuntu image.
    pub cpu: bool,
    /// Plain HTTP on port 80 instead of HTTPS on port 443.
    pub allow_plain_http: bool,
}

fn is_plain_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'/'))
}

fn is_host_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && !value.starts_with(['.', '-'])
}

impl InferenceManifest {
    pub fn name(&self) -> &str {
        &self.environment.name
    }

    pub fn build_environment_name(&self) -> String {
        format!("{}{BUILD_SUFFIX}", self.environment.name)
    }

    /// The manifest of an appliance described by the name of its snap
    /// alone. Everything snap-specific comes from the documented registry
    /// and, at build time, from the snap itself.
    pub fn for_snap(request: &SnapRequest, default_zone: &str) -> AppResult<Self> {
        let name = request.name.clone().unwrap_or_else(|| request.snap.clone());
        let (image, types, disk) = if request.cpu {
            (
                defaults::CPU_IMAGE,
                &defaults::CPU_TYPES,
                defaults::CPU_DISK_GB,
            )
        } else {
            (
                defaults::GPU_IMAGE,
                &defaults::GPU_TYPES,
                defaults::GPU_DISK_GB,
            )
        };
        let manifest = Self {
            environment: EnvironmentSection {
                name: name.clone(),
                version: defaults::VERSION.to_owned(),
                description: String::new(),
                profile: None,
            },
            compute: ComputeSection {
                zone: request
                    .zone
                    .clone()
                    .unwrap_or_else(|| default_zone.to_owned()),
                architecture: d_architecture(),
                image: image.to_owned(),
                instance_types: if request.instance_types.is_empty() {
                    types.iter().map(|t| (*t).to_owned()).collect()
                } else {
                    request.instance_types.clone()
                },
                potential_instance_types: Vec::new(),
            },
            storage: StorageSection {
                size_gb: disk,
                snapshot_name: format!("{name}-root-v1"),
                protect_snapshot: true,
            },
            inference: InferenceSection {
                snap: request.snap.clone(),
                channel: request.channel.clone(),
                revision: None,
                engine: None,
                model: None,
                gpu: request.cpu.then(|| "none".to_owned()),
                backend_port: None,
                management_port: None,
                startup_timeout_seconds: d_startup(),
                request_timeout_seconds: None,
                min_free_disk_gb: None,
                nvidia_userspace: None,
            },
            authentication: AuthenticationSection::default(),
            network: NetworkSection {
                allow_plain_http: request.allow_plain_http,
                ..NetworkSection::default()
            },
            ssh: SshDto {
                user: defaults::SSH_USER.to_owned(),
                port: 22,
                key_ref: request.ssh_key.clone(),
                pinned_host_key: None,
            },
            lifecycle: LifecycleSection::default(),
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn transport(&self) -> Transport {
        match (self.network.allow_plain_http, &self.network.tls) {
            (true, _) => Transport::Http,
            (false, Some(_)) => Transport::HttpsSupplied,
            (false, None) => Transport::HttpsSelfSigned,
        }
    }

    pub fn tls(&self) -> bool {
        self.transport() != Transport::Http
    }

    pub fn scheme(&self) -> Scheme {
        if self.tls() {
            Scheme::Https
        } else {
            Scheme::Http
        }
    }

    /// Port 80 for plain HTTP, port 443 for HTTPS. Not configurable.
    pub fn public_port(&self) -> u16 {
        if self.tls() { HTTPS_PORT } else { HTTP_PORT }
    }

    /// The documented entry of the snap, if the documentation lists it.
    pub fn snap_info(&self) -> Option<&'static SnapInfo> {
        inference_snaps::lookup(&self.inference.snap)
    }

    /// Port of the snap's API on the guest's loopback: the manifest's, or
    /// the documented one. `None` for a snap the documentation does not
    /// list: the recipe then reads the port from the installed snap and
    /// leaves it as it is.
    pub fn backend_port(&self) -> Option<u16> {
        self.inference
            .backend_port
            .or_else(|| self.snap_info().map(|s| s.api_port))
    }

    /// Second port of the snap, if one is known.
    pub fn management_port(&self) -> Option<u16> {
        self.inference
            .management_port
            .or_else(|| self.snap_info().map(|s| s.reserved_port))
    }

    /// Everything that can be checked without a cloud or a guest (CFG-02).
    pub fn validate(&self) -> AppResult<()> {
        let name = self.name();
        let bad = |what: &str| AppError::usage(format!("inference manifest {name}: {what}"));
        if self.environment.version.trim().is_empty() || self.environment.version.len() > 32 {
            return Err(bad("environment.version must be 1 to 32 characters"));
        }
        if !matches!(self.compute.architecture.as_str(), "amd64" | "arm64") {
            return Err(bad("compute.architecture must be amd64 or arm64"));
        }
        if self.compute.image.trim().is_empty() {
            return Err(bad("compute.image is required"));
        }
        if self.compute.instance_types.is_empty() {
            return Err(bad("compute.instance_types needs at least one type"));
        }
        if !(10..=10_000).contains(&self.storage.size_gb) {
            return Err(bad("storage.size_gb must be between 10 and 10000"));
        }
        if !is_resource_name(&self.storage.snapshot_name) {
            return Err(bad(
                "storage.snapshot_name must be 1 to 63 letters, digits, dots, dashes or underscores",
            ));
        }
        let i = &self.inference;
        if let Some(gpu) = &i.gpu
            && !matches!(gpu.as_str(), "nvidia" | "none")
        {
            return Err(bad("inference.gpu must be nvidia or none"));
        }
        if let Some(model) = &i.model
            && !is_plain_token(model)
        {
            return Err(bad(
                "inference.model must be a plain identifier (letters, digits, . - _ : /)",
            ));
        }
        if i.snap.trim().is_empty() {
            return Err(bad("inference.snap is required"));
        }
        if let Some(info) = self.snap_info()
            && !info.chat
        {
            return Err(bad(&format!(
                "snap {} ({}) does not serve chat completions; an appliance is validated with a \
                 chat completion, so this snap is not supported",
                info.name, info.title
            )));
        }
        let mut ports = vec![self.public_port()];
        ports.extend(self.backend_port());
        ports.extend(self.management_port());
        if ports.contains(&0) {
            return Err(bad("ports must be between 1 and 65535"));
        }
        ports.push(self.ssh.port);
        let mut unique = ports.clone();
        unique.sort_unstable();
        unique.dedup();
        if unique.len() != ports.len() {
            return Err(bad(
                "the snap ports, the public port (80 or 443) and the SSH port must all differ",
            ));
        }
        if !(60..=7200).contains(&i.startup_timeout_seconds) {
            return Err(bad(
                "inference.startup_timeout_seconds must be between 60 and 7200",
            ));
        }
        if self.authentication.kind != "bearer" {
            return Err(bad(
                "authentication.type must be bearer; no other scheme is implemented",
            ));
        }
        if let Some(fw) = &self.network.firewall
            && !matches!(fw.as_str(), "ufw" | "none")
        {
            return Err(bad("network.firewall must be ufw or none"));
        }
        if let Some(addr) = &self.network.listen_address
            && addr.parse::<Ipv4Addr>().is_err()
        {
            return Err(bad("network.listen_address must be an IPv4 address"));
        }
        if let Some(tls) = &self.network.tls {
            if tls.certificate_ref.trim().is_empty() || tls.private_key_ref.trim().is_empty() {
                return Err(bad("network.tls needs certificate_ref and private_key_ref"));
            }
            if let Some(host) = &tls.public_host
                && !is_host_name(host)
            {
                return Err(bad("network.tls.public_host must be a host name"));
            }
        }
        if self.network.allow_plain_http && self.network.tls.is_some() {
            return Err(bad(
                "network.allow_plain_http = true serves plain HTTP on port 80, and [network.tls] \
                 asks for HTTPS on port 443; keep one of them",
            ));
        }
        Ok(())
    }

    fn installer(&self) -> AppResult<InstallerDto> {
        let i = &self.inference;
        let mut params = BTreeMap::new();
        let mut put = |key: &str, value: Option<String>| {
            if let Some(v) = value {
                params.insert(key.to_owned(), v);
            }
        };
        put("snap", Some(i.snap.clone()));
        put("channel", i.channel.clone());
        put("revision", i.revision.clone());
        put("engine", i.engine.clone());
        put("model", i.model.clone());
        put("gpu", i.gpu.clone());
        put("nvidia_userspace", i.nvidia_userspace.clone());
        put(
            "backend_port",
            Some(
                self.backend_port()
                    .map_or_else(|| "auto".to_owned(), |p| p.to_string()),
            ),
        );
        put(
            "management_port",
            self.management_port().map(|p| p.to_string()),
        );
        put("public_port", Some(self.public_port().to_string()));
        put(
            "startup_timeout_secs",
            Some(i.startup_timeout_seconds.to_string()),
        );
        put(
            "request_timeout_secs",
            i.request_timeout_seconds.map(|s| s.to_string()),
        );
        put(
            "min_free_disk_gb",
            i.min_free_disk_gb.map(|g| g.to_string()),
        );
        put("listen_address", self.network.listen_address.clone());
        put("firewall", self.network.firewall.clone());
        put("ssh_port", Some(self.ssh.port.to_string()));
        Ok(InstallerDto {
            recipe: RECIPE.to_owned(),
            version: match self.transport() {
                Transport::Http => RECIPE_VERSION,
                Transport::HttpsSelfSigned => RECIPE_VERSION_TLS_SELF_SIGNED,
                Transport::HttpsSupplied => RECIPE_VERSION_TLS,
            }
            .to_owned(),
            params,
        })
    }

    /// Secret references of one environment. The API key is the generated
    /// key of that environment; it never comes from the manifest.
    fn secrets(&self, environment: &str) -> BTreeMap<String, String> {
        let mut secrets =
            BTreeMap::from([(secret::API_KEY.to_owned(), api_key_reference(environment))]);
        if let Some(tls) = &self.network.tls {
            secrets.insert(
                secret::TLS_CERTIFICATE.to_owned(),
                secret_reference(&tls.certificate_ref),
            );
            secrets.insert(
                secret::TLS_PRIVATE_KEY.to_owned(),
                secret_reference(&tls.private_key_ref),
            );
        }
        secrets
    }

    fn candidates(&self) -> Vec<CandidateDto> {
        self.compute
            .instance_types
            .iter()
            .map(|t| CandidateDto {
                commercial_type: t.clone(),
                note: None,
                requires_inference_check: false,
            })
            .collect()
    }

    fn profile_name(&self, default_profile: &str) -> String {
        self.environment
            .profile
            .clone()
            .unwrap_or_else(|| default_profile.to_owned())
    }

    /// The environment that builds the appliance from the base image.
    pub fn build_environment(&self, default_profile: &str) -> AppResult<EnvironmentManifest> {
        self.validate()?;
        Ok(EnvironmentManifest {
            name: self.build_environment_name(),
            description: format!(
                "build of inference appliance {} {} (snap {})",
                self.name(),
                self.environment.version,
                self.inference.snap
            ),
            profile: self.profile_name(default_profile),
            zone: self.compute.zone.clone(),
            base: BaseDto {
                snapshot: None,
                image: Some(self.compute.image.clone()),
                disk_gb: Some(self.storage.size_gb),
            },
            candidates: self.candidates(),
            // The recipe reports the endpoint. No probe runs before the
            // software is installed.
            endpoints: Vec::new(),
            health: HealthDto::default(),
            chat: None,
            installer: Some(self.installer()?),
            ssh: Some(self.ssh.clone()),
            secrets: self.secrets(&self.build_environment_name()),
            retained_volumes: Vec::new(),
            cost: None,
            retention: RetentionDto {
                keep_last: None,
                max_age_days: None,
                build_cleanup: if self.lifecycle.cleanup_on_failure {
                    BuildCleanupPolicy::DestroyRuntime
                } else {
                    BuildCleanupPolicy::RetainOnFailure
                },
            },
            exit_policy: ExitPolicy::default(),
        })
    }

    /// The environment that runs the appliance from its snapshot. `model`
    /// is the identifier the build recorded.
    pub fn appliance_environment(
        &self,
        default_profile: &str,
        snapshot: &str,
        model: &str,
    ) -> AppResult<EnvironmentManifest> {
        self.instance_environment(default_profile, snapshot, model, self.name())
    }

    /// Name of the environment of one more instance of the appliance.
    /// The label is 1 to 16 lowercase letters and digits.
    pub fn instance_environment_name(&self, label: &str) -> AppResult<String> {
        let plain = !label.is_empty()
            && label.len() <= 16
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if !plain || format!("-{label}") == BUILD_SUFFIX {
            return Err(AppError::usage(
                "an instance label is 1 to 16 lowercase letters and digits, and not \"build\"",
            ));
        }
        Ok(format!("{}-{label}", self.name()))
    }

    /// The environment of one instance of the appliance, under the given
    /// environment name. Each environment has its own generated API key.
    pub fn instance_environment(
        &self,
        default_profile: &str,
        snapshot: &str,
        model: &str,
        environment: &str,
    ) -> AppResult<EnvironmentManifest> {
        self.validate()?;
        Ok(EnvironmentManifest {
            name: environment.to_owned(),
            description: if self.environment.description.is_empty() {
                format!(
                    "inference appliance {} {} (snap {})",
                    self.name(),
                    self.environment.version,
                    self.inference.snap
                )
            } else {
                self.environment.description.clone()
            },
            profile: self.profile_name(default_profile),
            zone: self.compute.zone.clone(),
            base: BaseDto {
                snapshot: Some(snapshot.to_owned()),
                image: None,
                disk_gb: None,
            },
            candidates: self.candidates(),
            endpoints: vec![EndpointDto {
                name: ENDPOINT.to_owned(),
                scheme: self.scheme(),
                port: self.public_port(),
                base_path: "/v1".to_owned(),
            }],
            // The API key is injected after boot, so a probe during
            // provisioning would be rejected. Validation runs afterwards.
            health: HealthDto::default(),
            chat: Some(ChatDto {
                endpoint: ENDPOINT.to_owned(),
                model: model.to_owned(),
                temperature: 0.7,
                max_tokens: 4096,
                system_prompt: None,
                api_key_ref: Some(api_key_reference(environment)),
                allow_plain_http: self.network.allow_plain_http,
            }),
            installer: Some(self.installer()?),
            ssh: Some(self.ssh.clone()),
            secrets: self.secrets(environment),
            retained_volumes: Vec::new(),
            cost: None,
            retention: RetentionDto::default(),
            exit_policy: ExitPolicy::default(),
        })
    }

    pub fn external_spec(
        &self,
        token: SecretString,
        model: Option<String>,
    ) -> AppResult<ExternalSpec> {
        Ok(ExternalSpec {
            scheme: self.scheme(),
            self_signed: self.transport() == Transport::HttpsSelfSigned,
            trusted_certificate_pem: None,
            public_port: self.public_port(),
            backend_port: self.backend_port(),
            management_port: self.management_port(),
            public_host: self
                .network
                .tls
                .as_ref()
                .and_then(|t| t.public_host.clone()),
            model,
            token,
        })
    }
}

// ---------------------------------------------------------------------------
// Catalog record
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplianceState {
    /// The manifest is registered. Nothing was built.
    Defined,
    /// A build runtime passed validation and is still running.
    Built,
    /// A snapshot exists but inference was not proven from a restore.
    Captured,
    /// Inference works from an instance restored from the snapshot.
    Validated,
    /// The last build, capture or restore validation failed.
    Failed,
}

impl ApplianceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Defined => "defined",
            Self::Built => "built",
            Self::Captured => "captured",
            Self::Validated => "validated",
            Self::Failed => "failed",
        }
    }
}

/// One validation run, kept as evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplianceValidation {
    pub deployment: DeploymentId,
    pub hardware: Option<String>,
    /// The recipe's checks on the guest.
    pub guest: HealthReport,
    /// The same checks after a reboot, when one was requested.
    pub after_reboot: Option<HealthReport>,
    /// Reboot, comparison and external checks added by this module.
    pub extra: Vec<HealthCheck>,
    pub facts: BTreeMap<String, String>,
    pub rebooted: bool,
    pub passed: bool,
    pub checked_at: Timestamp,
}

impl ApplianceValidation {
    /// `name: detail` of every failed check.
    pub fn failures(&self) -> Vec<String> {
        self.guest
            .checks
            .iter()
            .chain(self.after_reboot.iter().flat_map(|r| r.checks.iter()))
            .chain(self.extra.iter())
            .filter(|c| !c.ok)
            .map(|c| format!("{}: {}", c.name, sanitize(&c.detail)))
            .collect()
    }

    pub fn check_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .guest
            .checks
            .iter()
            .chain(self.extra.iter())
            .map(|c| c.name.clone())
            .collect();
        names.dedup();
        names
    }
}

/// Metadata of the captured snapshot (the artifact catalog entry).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplianceArtifact {
    pub snapshot_id: String,
    pub snapshot_name: String,
    pub size_bytes: Option<u64>,
    pub project: String,
    pub zone: String,
    /// Image label the build booted from.
    pub image: String,
    /// Provider image ID. `None`: the provisioning port resolves the label
    /// and does not report the ID.
    pub image_id: Option<String>,
    pub os: Option<String>,
    pub os_version: Option<String>,
    pub architecture: Option<String>,
    pub kernel: Option<String>,
    pub nvidia_driver: Option<String>,
    pub gpu_name: Option<String>,
    pub snap: String,
    pub snap_channel: Option<String>,
    pub snap_revision: Option<String>,
    pub snap_version: Option<String>,
    pub engine: Option<String>,
    pub model: Option<String>,
    /// SHA-256 of the largest snap file (the model weights), when the
    /// guest could compute it.
    pub model_checksum: Option<String>,
    pub weights_fingerprint: Option<String>,
    /// Hardware on which inference was proven by a validation run.
    pub validated_hardware: Vec<String>,
    /// Hardware listed in the manifest that no validation run used.
    pub potential_hardware: Vec<String>,
    pub endpoints: Vec<EndpointDef>,
    pub health_checks: Vec<String>,
    pub built_at: Timestamp,
    pub protected: bool,
    pub retention: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplianceRecord {
    pub name: String,
    pub version: String,
    pub manifest: InferenceManifest,
    pub state: ApplianceState,
    pub build_environment: String,
    pub build_deployment: Option<DeploymentId>,
    pub build_validation: Option<ApplianceValidation>,
    pub artifact: Option<ApplianceArtifact>,
    pub restore_validation: Option<ApplianceValidation>,
    /// Validation of the runtime last deployed from the snapshot. It holds
    /// the certificate that runtime generated.
    #[serde(default)]
    pub runtime_validation: Option<ApplianceValidation>,
    /// Environments of additional instances deployed from the snapshot
    /// (`deploy --instance <label>`), each with its last validation.
    #[serde(default)]
    pub instances: BTreeMap<String, Option<ApplianceValidation>>,
    pub last_error: Option<String>,
    pub updated_at: Timestamp,
}

/// How to reach one running runtime of an appliance: what the agent or
/// person who asked for it needs in order to use it.
///
/// `api_key` is the one secret this client hands out. It is generated by
/// this client for this runtime, it is never written to the state
/// database, the journal, the audit trail or a log, and it is absent from
/// stored operation results: it is read from the key store when the
/// answer is produced.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplianceAccess {
    pub environment: String,
    pub deployment: DeploymentId,
    /// Base URL of the OpenAI-compatible API.
    pub endpoint: Option<String>,
    pub model: Option<String>,
    /// Bearer token: send `Authorization: Bearer <api_key>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Certificate generated on the instance, to add to the client's
    /// trust (for example `curl --cacert`). Absent for plain HTTP and for
    /// a supplied certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_certificate_pem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_certificate_sha256: Option<String>,
    pub note: String,
}

impl std::fmt::Debug for ApplianceAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApplianceAccess")
            .field("environment", &self.environment)
            .field("deployment", &self.deployment)
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("tls_certificate_sha256", &self.tls_certificate_sha256)
            .finish_non_exhaustive()
    }
}

impl ApplianceRecord {
    pub fn new(manifest: InferenceManifest, now: Timestamp) -> Self {
        Self {
            name: manifest.name().to_owned(),
            version: manifest.environment.version.clone(),
            build_environment: manifest.build_environment_name(),
            manifest,
            state: ApplianceState::Defined,
            build_deployment: None,
            build_validation: None,
            artifact: None,
            restore_validation: None,
            runtime_validation: None,
            instances: BTreeMap::new(),
            last_error: None,
            updated_at: now,
        }
    }

    /// Every environment a runtime of this appliance can belong to: the
    /// build environment, the appliance environment and the instances.
    pub fn runtime_environments(&self) -> Vec<String> {
        let mut all = vec![self.build_environment.clone(), self.name.clone()];
        all.extend(self.instances.keys().cloned());
        all
    }

    /// Every validation on record, newest kinds first.
    pub fn validations(&self) -> impl Iterator<Item = &ApplianceValidation> {
        self.instances
            .values()
            .flatten()
            .chain(self.runtime_validation.iter())
            .chain(self.restore_validation.iter())
            .chain(self.build_validation.iter())
    }

    /// True when `reference` names this appliance: its name, its snapshot
    /// name or its snapshot ID.
    pub fn matches(&self, reference: &str) -> bool {
        self.name == reference
            || self
                .artifact
                .as_ref()
                .is_some_and(|a| a.snapshot_name == reference || a.snapshot_id == reference)
    }
}

/// Build the artifact metadata from a capture and the build's validation.
pub fn appliance_artifact(
    manifest: &InferenceManifest,
    artifact: &Artifact,
    validation: &ApplianceValidation,
    endpoints: Vec<EndpointDef>,
    now: Timestamp,
) -> ApplianceArtifact {
    let facts = &validation.facts;
    let get = |key: &str| facts.get(key).cloned();
    let validated: Vec<String> = validation.hardware.clone().into_iter().collect();
    let mut potential: Vec<String> = manifest
        .compute
        .instance_types
        .iter()
        .chain(manifest.compute.potential_instance_types.iter())
        .filter(|t| !validated.contains(t))
        .cloned()
        .collect();
    potential.dedup();
    ApplianceArtifact {
        snapshot_id: artifact.provider_id.clone(),
        snapshot_name: manifest.storage.snapshot_name.clone(),
        size_bytes: artifact.size_bytes,
        project: artifact.project.as_str().to_owned(),
        zone: artifact.zone.as_str().to_owned(),
        image: manifest.compute.image.clone(),
        image_id: None,
        os: get(fact::OS),
        os_version: get(fact::OS_VERSION),
        architecture: get(fact::ARCHITECTURE),
        kernel: get(fact::KERNEL),
        nvidia_driver: get(fact::NVIDIA_DRIVER),
        gpu_name: get(fact::GPU_NAME),
        snap: manifest.inference.snap.clone(),
        snap_channel: get(fact::SNAP_CHANNEL).or_else(|| manifest.inference.channel.clone()),
        snap_revision: get(fact::SNAP_REVISION),
        snap_version: get(fact::SNAP_VERSION),
        engine: get(fact::ENGINE),
        model: get(fact::MODEL).or_else(|| manifest.inference.model.clone()),
        model_checksum: get(fact::MODEL_CHECKSUM),
        weights_fingerprint: get(fact::WEIGHTS_FINGERPRINT),
        validated_hardware: validated,
        potential_hardware: potential,
        endpoints,
        health_checks: validation.check_names(),
        built_at: now,
        protected: artifact.protected,
        retention: if artifact.protected {
            "protected: never deleted or modified by scaleway-client; deletion needs an explicit, \
             separately authorized artifact delete after unprotecting"
                .to_owned()
        } else {
            "unprotected: may be deleted with an explicit artifact delete once nothing references it"
                .to_owned()
        },
    }
}

// ---------------------------------------------------------------------------
// Validation of a running appliance
// ---------------------------------------------------------------------------

/// What the external checks need. The token is never logged.
#[derive(Clone)]
pub struct ExternalSpec {
    pub scheme: Scheme,
    /// The proxy serves a certificate generated on the instance.
    pub self_signed: bool,
    /// The certificate the guest reported. Filled in by the validation.
    pub trusted_certificate_pem: Option<String>,
    pub public_port: u16,
    /// `None` until the validation read it from the guest's facts.
    pub backend_port: Option<u16>,
    pub management_port: Option<u16>,
    pub public_host: Option<String>,
    pub model: Option<String>,
    pub token: SecretString,
}

#[derive(Clone, Default)]
pub struct ValidateOptions {
    /// Reboot the guest and repeat the guest checks.
    pub reboot: bool,
    /// Weights fingerprint recorded by the build. A restored guest must
    /// report the same one: nothing was downloaded again.
    pub expected_fingerprint: Option<String>,
    /// Checks from this machine through the public endpoint.
    pub external: Option<ExternalSpec>,
}

struct CountingSink {
    chunks: usize,
}

impl ChunkSink for CountingSink {
    fn on_text(&mut self, _text: &str) {
        self.chunks += 1;
    }
    // A reasoning model may spend the whole token budget of the check on
    // its thinking. Streamed thinking proves streaming just as well.
    fn on_reasoning(&mut self, _text: &str) {
        self.chunks += 1;
    }
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> HealthCheck {
    HealthCheck {
        name: name.to_owned(),
        ok,
        detail: detail.into(),
    }
}

fn report_failures(report: &HealthReport) -> Vec<String> {
    report
        .checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| c.name.clone())
        .collect()
}

impl Lifecycle {
    /// Reboot the guest and wait until it answers again.
    async fn reboot_guest(
        &self,
        target: &GuestTarget,
        cancel: &CancellationToken,
    ) -> AppResult<()> {
        let command = GuestCommand::new(["systemctl", "reboot"])
            .sudo()
            .timeout(60);
        match self.ports.guest.run(target, &command).await {
            Ok(out) if out.success() => {}
            // The connection usually drops while the command returns.
            Ok(out) if out.exit_code == 255 => {}
            Ok(out) => {
                return Err(AppError::failure(format!(
                    "the guest refused to reboot (exit {})",
                    out.exit_code
                )));
            }
            Err(e) if matches!(e.class, FailureClass::Network | FailureClass::Timeout) => {}
            Err(e) => return Err(AppError::from_class(e.class, e.message)),
        }
        // Let the guest go down before the first probe, so that a probe
        // answered by the old boot is not taken for the new one.
        self.ports.clock.sleep(20).await;
        self.wait_for_guest(target, cancel).await
    }

    /// Checks from this machine through the public endpoint.
    async fn external_checks(
        &self,
        address: Ipv4Addr,
        spec: &ExternalSpec,
        cancel: &CancellationToken,
    ) -> Vec<HealthCheck> {
        let inference = &self.ports.inference;
        let host = match (&spec.scheme, &spec.public_host) {
            // A generated certificate names the instance address, and the
            // guest reported it: it is trusted for this endpoint only.
            (Scheme::Https, None) if spec.self_signed => {
                if spec.trusted_certificate_pem.is_none() {
                    return vec![check(
                        check::EXTERNAL_TLS,
                        false,
                        "the guest did not report the certificate it generated, so the HTTPS \
                         endpoint cannot be verified from outside",
                    )];
                }
                address.to_string()
            }
            (Scheme::Https, None) => {
                return vec![check(
                    check::EXTERNAL_TLS,
                    true,
                    "skipped: no network.tls.public_host is configured, and the supplied \
                     certificate cannot be verified against a bare IP address. The guest-side \
                     checks cover the endpoint; external access was not proven",
                )];
            }
            (_, Some(host)) => host.clone(),
            (_, None) => address.to_string(),
        };
        let url = |scheme: Scheme, port: u16| format!("{}://{host}:{port}/v1", scheme.as_str());
        let public = InferenceEndpoint {
            base_url: url(spec.scheme, spec.public_port),
            token: Some(spec.token.clone()),
            trusted_certificate_pem: spec.trusted_certificate_pem.clone(),
        };
        let mut checks = Vec::new();

        // Authorized model list, with a short wait for the proxy.
        let mut listed = Err("not attempted".to_owned());
        for attempt in 0..6 {
            if cancel.is_cancelled() {
                break;
            }
            match inference.list_models(&public).await {
                Ok(models) => {
                    listed = Ok(models);
                    break;
                }
                Err(e)
                    if matches!(
                        e.kind,
                        InferenceErrorKind::NotReady | InferenceErrorKind::Timeout
                    ) && attempt < 5 =>
                {
                    listed = Err(sanitize(&e.message));
                    self.ports
                        .clock
                        .sleep(self.timeouts.poll_interval_secs.max(1))
                        .await;
                }
                Err(e) => {
                    listed = Err(sanitize(&e.message));
                    break;
                }
            }
        }
        let model = match &listed {
            Ok(models) => match &spec.model {
                Some(wanted) if models.iter().any(|m| m == wanted) => {
                    checks.push(check(
                        check::EXTERNAL_MODELS,
                        true,
                        format!("model {wanted} is listed through the public endpoint"),
                    ));
                    Some(wanted.clone())
                }
                Some(wanted) => {
                    checks.push(check(
                        check::EXTERNAL_MODELS,
                        false,
                        format!("model {wanted} is not listed through the public endpoint"),
                    ));
                    None
                }
                None => {
                    let first = models.first().cloned();
                    checks.push(check(
                        check::EXTERNAL_MODELS,
                        first.is_some(),
                        match &first {
                            Some(m) => format!("model {m} is listed through the public endpoint"),
                            None => "the public endpoint lists no model".to_owned(),
                        },
                    ));
                    first
                }
            },
            Err(message) => {
                checks.push(check(
                    check::EXTERNAL_MODELS,
                    false,
                    format!("the public endpoint did not answer: {message}"),
                ));
                None
            }
        };

        // No token: must be rejected.
        let anonymous = InferenceEndpoint {
            base_url: public.base_url.clone(),
            token: None,
            trusted_certificate_pem: public.trusted_certificate_pem.clone(),
        };
        checks.push(match inference.list_models(&anonymous).await {
            Err(e) if e.kind == InferenceErrorKind::Unauthorized => check(
                check::EXTERNAL_UNAUTHORIZED,
                true,
                "a request without a token is rejected",
            ),
            Ok(_) => check(
                check::EXTERNAL_UNAUTHORIZED,
                false,
                "a request without a token was accepted",
            ),
            Err(e) => check(
                check::EXTERNAL_UNAUTHORIZED,
                false,
                format!(
                    "a request without a token was not answered with 401 or 403: {}",
                    sanitize(&e.message)
                ),
            ),
        });

        // Streaming chat completion.
        checks.push(match &model {
            Some(model) => {
                let request = ChatRequest {
                    model: model.clone(),
                    messages: vec![ChatMessage {
                        role: ChatRole::User,
                        content: "Reply with the single word: ready".to_owned(),
                    }],
                    temperature: 0.0,
                    max_tokens: 64,
                };
                let mut sink = CountingSink { chunks: 0 };
                match inference
                    .chat_stream(&public, &request, &mut sink, cancel)
                    .await
                {
                    Ok(_) if sink.chunks > 0 => check(
                        check::EXTERNAL_STREAMING,
                        true,
                        format!("streamed completion arrived in {} chunk(s)", sink.chunks),
                    ),
                    Ok(_) => check(
                        check::EXTERNAL_STREAMING,
                        false,
                        "the completion ended without any streamed answer or reasoning text",
                    ),
                    Err(e) => check(
                        check::EXTERNAL_STREAMING,
                        false,
                        format!("streamed completion failed: {}", sanitize(&e.message)),
                    ),
                }
            }
            None => check(
                check::EXTERNAL_STREAMING,
                false,
                "not attempted: no model is known",
            ),
        });

        // Backend and management ports must not answer from outside.
        let mut closed = Vec::new();
        if let Some(port) = spec.backend_port {
            closed.push((check::EXTERNAL_BACKEND_CLOSED, port));
        }
        if let Some(port) = spec.management_port {
            closed.push((check::EXTERNAL_MANAGEMENT_CLOSED, port));
        }
        for (name, port) in closed {
            let direct = InferenceEndpoint::new(format!("http://{address}:{port}/v1"), None);
            checks.push(match inference.list_models(&direct).await {
                Err(e)
                    if matches!(
                        e.kind,
                        InferenceErrorKind::NotReady | InferenceErrorKind::Timeout
                    ) =>
                {
                    check(
                        name,
                        true,
                        format!("port {port} does not answer from outside"),
                    )
                }
                Ok(_) => check(
                    name,
                    false,
                    format!("port {port} serves the API to the outside without a token"),
                ),
                Err(e) => check(
                    name,
                    false,
                    format!("port {port} answers from outside: {}", sanitize(&e.message)),
                ),
            });
        }
        checks
    }

    /// Validate the appliance running on a `Ready` deployment: the
    /// recipe's guest checks, optionally a reboot and the same checks
    /// again, and optionally the external checks.
    ///
    /// A failed check is not an error: the result has `passed == false`
    /// and keeps the evidence. An error means the validation could not run.
    pub async fn validate_appliance(
        &self,
        deployment: &DeploymentRecord,
        env: &EnvironmentRevision,
        options: &ValidateOptions,
        cancel: &CancellationToken,
    ) -> AppResult<ApplianceValidation> {
        if deployment.state != DeploymentState::Ready {
            return Err(AppError::usage(format!(
                "deployment {} is {}, not ready",
                deployment.id, deployment.state
            )));
        }
        let installer = self.installer_for(env)?;
        let target = Self::guest_target(env, deployment)?;
        self.wait_for_guest(&target, cancel).await?;
        let ctx = self
            .install_context(env, &installer, target.clone())
            .await?;

        self.progress("validate", "guest checks");
        let guest = installer.validate(&ctx).await.map_err(install_error)?;
        let mut facts = installer.facts(&ctx).await.map_err(install_error)?;
        let mut extra = Vec::new();
        let mut after_reboot = None;
        let mut rebooted = false;

        if let Some(expected) = &options.expected_fingerprint {
            let seen = facts.get(fact::WEIGHTS_FINGERPRINT);
            extra.push(check(
                check::WEIGHTS_MATCH_BUILD,
                seen == Some(expected),
                match seen {
                    Some(s) if s == expected => {
                        "the snap and model files are the ones recorded by the build".to_owned()
                    }
                    Some(_) => "the snap and model files differ from the ones recorded by the \
                                build: something was downloaded or changed after the restore"
                        .to_owned(),
                    None => "the guest reported no weights fingerprint".to_owned(),
                },
            ));
        }

        if options.reboot && guest.is_healthy() {
            self.progress("validate", "rebooting the guest");
            let before_boot = facts.get(fact::BOOT_ID).cloned();
            let before_weights = facts.get(fact::WEIGHTS_FINGERPRINT).cloned();
            self.reboot_guest(&target, cancel).await?;
            self.progress("validate", "guest checks after reboot");
            // Nothing is started by hand: the checks pass only if the
            // services came back on their own.
            let again = installer.validate(&ctx).await.map_err(install_error)?;
            let facts_after = installer.facts(&ctx).await.map_err(install_error)?;
            let after_boot = facts_after.get(fact::BOOT_ID).cloned();
            let did_reboot = match (&before_boot, &after_boot) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            };
            rebooted = did_reboot;
            extra.push(check(
                check::REBOOT,
                did_reboot,
                if did_reboot {
                    "the guest came back with a new boot ID"
                } else {
                    "the boot ID did not change: the reboot could not be confirmed"
                },
            ));
            let failed = report_failures(&again);
            extra.push(check(
                check::AUTOSTART_AFTER_REBOOT,
                did_reboot && again.is_healthy(),
                if again.is_healthy() {
                    "every guest check passed after the reboot without any manual start".to_owned()
                } else {
                    format!("checks failed after the reboot: {}", failed.join(", "))
                },
            ));
            let after_weights = facts_after.get(fact::WEIGHTS_FINGERPRINT).cloned();
            let same = before_weights.is_some() && before_weights == after_weights;
            extra.push(check(
                check::NO_DOWNLOAD_AFTER_REBOOT,
                same,
                if same {
                    "the snap and model files are unchanged after the reboot"
                } else {
                    "the snap and model files changed after the reboot, or no fingerprint was \
                     reported"
                },
            ));
            facts = facts_after;
            after_reboot = Some(again);
        }

        if let Some(spec) = &options.external
            && guest.is_healthy()
        {
            self.progress("validate", "external checks through the public endpoint");
            let address = deployment
                .public_ipv4
                .as_deref()
                .and_then(|a| a.parse::<Ipv4Addr>().ok())
                .ok_or_else(|| AppError::failure("deployment has no public IPv4 address"))?;
            let mut spec = spec.clone();
            if spec.self_signed {
                spec.trusted_certificate_pem = facts.get(fact::TLS_CERTIFICATE_PEM).cloned();
            }
            if spec.backend_port.is_none() {
                spec.backend_port = facts
                    .get(fact::BACKEND_PORT)
                    .and_then(|p| p.parse::<u16>().ok());
            }
            extra.extend(self.external_checks(address, &spec, cancel).await);
        }

        let passed = guest.is_healthy()
            && after_reboot.as_ref().is_none_or(HealthReport::is_healthy)
            && extra.iter().all(|c| c.ok);
        Ok(ApplianceValidation {
            deployment: deployment.id,
            hardware: deployment
                .selected_hardware
                .as_ref()
                .map(|h| h.as_str().to_owned()),
            guest,
            after_reboot,
            extra,
            facts,
            rebooted,
            passed,
            checked_at: self.ports.clock.now(),
        })
    }
}
