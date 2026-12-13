//! A stand-in for the `inference-snap-appliance` recipe, for tests of the
//! appliance builder that do not exercise the recipe itself.

use crate::cloud::FakeCloud;
use crate::fakes::FakeGuest;
use async_trait::async_trait;
use scwc_application::inference_build::{
    ENDPOINT, RECIPE, RECIPE_VERSION, RECIPE_VERSION_TLS_SELF_SIGNED, fact, secret,
};
use scwc_application::ports::*;
use scwc_domain::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

impl Default for FakeApplianceRecipe {
    fn default() -> Self {
        Self::new()
    }
}

/// A stand-in for the `inference-snap-appliance` recipe. It reports what the
/// builder needs: checks, facts and the order of the steps.
pub struct FakeApplianceRecipe {
    pub guest: OnceLock<Arc<FakeGuest>>,
    pub cloud: OnceLock<Arc<FakeCloud>>,
    /// Every hardware type runs out of stock once the image is sealed, so
    /// that only the restore validation fails to provision.
    pub stock_out_at_capture: AtomicBool,
    pub calls: Mutex<Vec<String>>,
    pub restored: AtomicBool,
    /// Guest checks fail on the build runtime.
    pub fail_build_checks: AtomicBool,
    /// Guest checks fail once the guest was restored from the snapshot.
    pub fail_restored_checks: AtomicBool,
    /// Guest checks fail after a reboot (no automatic startup).
    pub fail_after_reboot: AtomicBool,
    /// The restored guest reports other snap files than the build.
    pub weights_change_on_restore: AtomicBool,
    /// The boot ID never changes (the reboot did not happen).
    pub boot_id_frozen: AtomicBool,
    pub secrets_seen: Mutex<Vec<String>>,
    /// Every API key value a step was given, in order of first sight.
    pub keys_seen: Mutex<Vec<String>>,
    /// Stand in for version `1-tls-selfsigned`: HTTPS on port 443 with a
    /// certificate the guest generated.
    pub self_signed: bool,
}

/// The certificate the self-signed stand-in reports. Not a real one.
pub const FAKE_CERTIFICATE_PEM: &str =
    "-----BEGIN CERTIFICATE-----\nZmFrZQ==\n-----END CERTIFICATE-----\n";

impl FakeApplianceRecipe {
    pub fn new() -> Self {
        Self {
            guest: OnceLock::new(),
            cloud: OnceLock::new(),
            stock_out_at_capture: AtomicBool::new(false),
            calls: Mutex::new(Vec::new()),
            restored: AtomicBool::new(false),
            fail_build_checks: AtomicBool::new(false),
            fail_restored_checks: AtomicBool::new(false),
            fail_after_reboot: AtomicBool::new(false),
            weights_change_on_restore: AtomicBool::new(false),
            boot_id_frozen: AtomicBool::new(false),
            secrets_seen: Mutex::new(Vec::new()),
            keys_seen: Mutex::new(Vec::new()),
            self_signed: false,
        }
    }
    pub fn self_signed() -> Self {
        Self {
            self_signed: true,
            ..Self::new()
        }
    }
    pub fn keys(&self) -> Vec<String> {
        self.keys_seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn reboots(&self) -> usize {
        self.guest
            .get()
            .map(|g| g.ran(&["systemctl", "reboot"]))
            .unwrap_or(0)
    }
    pub fn steps(&self) -> Vec<String> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn count(&self, step: &str) -> usize {
        self.steps().iter().filter(|s| *s == step).count()
    }
    fn step(&self, name: &str, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(name.to_owned());
        *self.secrets_seen.lock().unwrap_or_else(|e| e.into_inner()) =
            ctx.secrets.keys().cloned().collect();
        if let Some(key) = ctx.secrets.get(secret::API_KEY) {
            let key = secrecy::ExposeSecret::expose_secret(key).to_owned();
            let mut seen = self.keys_seen.lock().unwrap_or_else(|e| e.into_inner());
            if !seen.contains(&key) {
                seen.push(key);
            }
        }
        Ok(StepReport {
            step: name.to_owned(),
            changed: true,
            log: vec![format!("{name} ok")],
        })
    }
}

#[async_trait]
impl Installer for FakeApplianceRecipe {
    fn descriptor(&self) -> RecipeDescriptor {
        RecipeDescriptor {
            name: RECIPE.to_owned(),
            version: if self.self_signed {
                RECIPE_VERSION_TLS_SELF_SIGNED
            } else {
                RECIPE_VERSION
            }
            .to_owned(),
            supported_os: vec!["ubuntu-24.04".to_owned()],
            supported_architectures: vec!["x86_64".to_owned()],
            requires_root: true,
            secret_refs: vec![secret::API_KEY.to_owned()],
            network_needs: Vec::new(),
            min_disk_gb: 40,
            validation: "fake".to_owned(),
            recovery: "fake".to_owned(),
            capture_supported: true,
            gated_steps: Vec::new(),
        }
    }
    async fn preflight(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("preflight", ctx)
    }
    async fn install(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("install", ctx)
    }
    async fn configure(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("configure", ctx)
    }
    async fn validate(&self, ctx: &InstallContext) -> Result<HealthReport, InstallError> {
        self.step("validate", ctx)?;
        let restored = self.restored.load(Ordering::SeqCst);
        let broken = (!restored && self.fail_build_checks.load(Ordering::SeqCst))
            || (restored && self.fail_restored_checks.load(Ordering::SeqCst))
            || (self.reboots() > 0 && self.fail_after_reboot.load(Ordering::SeqCst));
        let names = [
            "gpu",
            "engine",
            "model_local",
            "weights_on_boot_volume",
            "service",
            "ports_local_only",
            "firewall",
            "unauthorized_rejected",
            "models",
            "inference",
            "streaming",
            "autostart_enabled",
        ];
        Ok(HealthReport {
            checks: names
                .iter()
                .map(|n| HealthCheck {
                    name: (*n).to_owned(),
                    ok: !(broken && *n == "inference"),
                    detail: "fake".to_owned(),
                })
                .collect(),
            checked_at: Timestamp(1),
        })
    }
    async fn prepare_capture(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        if self.stock_out_at_capture.load(Ordering::SeqCst)
            && let Some(cloud) = self.cloud.get()
        {
            for t in ["L40S-1-48G", "L40S-2-48G", "H100-1-80G"] {
                cloud.out_of_stock(t);
            }
        }
        self.step("prepare_capture", ctx)
    }
    async fn restore_finalize(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.restored.store(true, Ordering::SeqCst);
        self.step("restore_finalize", ctx)
    }
    async fn discover_endpoints(
        &self,
        ctx: &InstallContext,
    ) -> Result<Vec<EndpointDef>, InstallError> {
        self.step("discover_endpoints", ctx)?;
        Ok(vec![EndpointDef {
            name: ENDPOINT.to_owned(),
            scheme: if self.self_signed {
                Scheme::Https
            } else {
                Scheme::Http
            },
            port: if self.self_signed { 443 } else { 80 },
            base_path: "/v1".to_owned(),
        }])
    }
    async fn facts(&self, _ctx: &InstallContext) -> Result<BTreeMap<String, String>, InstallError> {
        let restored = self.restored.load(Ordering::SeqCst);
        let boot = if self.boot_id_frozen.load(Ordering::SeqCst) {
            "boot-frozen".to_owned()
        } else {
            format!("boot-{}-{}", restored, self.reboots())
        };
        let weights = if restored && self.weights_change_on_restore.load(Ordering::SeqCst) {
            "ffff"
        } else {
            "a1b2c3"
        };
        let mut facts = BTreeMap::from(
            [
                (fact::OS, "ubuntu"),
                (fact::OS_VERSION, "24.04"),
                (fact::KERNEL, "6.8.0-90-generic"),
                (fact::ARCHITECTURE, "x86_64"),
                (fact::GPU_NAME, "NVIDIA L40S"),
                (fact::NVIDIA_DRIVER, "580.196.07"),
                (fact::SNAP, "nemotron-3-nano"),
                (fact::SNAP_VERSION, "2.0.0+3726b50"),
                (fact::SNAP_REVISION, "41"),
                (fact::SNAP_CHANNEL, "latest/stable"),
                (fact::ENGINE, "nvidia-gpu"),
                (fact::MODEL, crate::harness::NEMOTRON_MODEL),
                (fact::MODEL_CHECKSUM, "9f86d081884c7d65"),
                (fact::WEIGHTS_FINGERPRINT, weights),
                (fact::BOOT_ID, boot.as_str()),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned())),
        );
        if self.self_signed {
            facts.insert(
                fact::TLS_CERTIFICATE_PEM.to_owned(),
                FAKE_CERTIFICATE_PEM.to_owned(),
            );
            facts.insert(fact::TLS_CERTIFICATE_SHA256.to_owned(), "ab".repeat(32));
        }
        Ok(facts)
    }
}
