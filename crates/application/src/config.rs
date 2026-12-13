//! Configuration and environment manifest shapes (CFG-01..04, CAT-01).
//!
//! These are DTOs: they mirror the TOML files and reject unknown keys. They
//! convert into domain objects through validating functions, so a
//! contradiction is caught before any mutation (CFG-02).

use crate::error::{AppError, AppResult};
use crate::ports::Scope;
use rust_decimal::Decimal;
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoneyDto {
    /// Decimal string, e.g. `"1.40"`. Never a float.
    pub amount: String,
    pub currency: String,
    #[serde(default)]
    pub tax: Option<TaxTreatment>,
}

impl MoneyDto {
    pub fn to_money(&self, what: &str) -> AppResult<Money> {
        let amount = Decimal::from_str(&self.amount).map_err(|_| {
            AppError::usage(format!("{what}: {:?} is not a decimal amount", self.amount))
        })?;
        let currency =
            Currency::new(&self.currency).map_err(|e| AppError::usage(format!("{what}: {e}")))?;
        Money::new(amount, currency, self.tax.unwrap_or(TaxTreatment::Excluded))
            .map_err(|e| AppError::usage(format!("{what}: {e}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostPolicyDto {
    #[serde(default)]
    pub max_runtime_secs: Option<u64>,
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default)]
    pub hourly_ceiling: Option<MoneyDto>,
    #[serde(default)]
    pub daily_budget: Option<MoneyDto>,
    #[serde(default)]
    pub monthly_budget: Option<MoneyDto>,
    #[serde(default)]
    pub allowed_hardware: Vec<String>,
    /// Operator-configured hourly rates by commercial type.
    #[serde(default)]
    pub rates: BTreeMap<String, MoneyDto>,
    /// Operator-configured storage and IP prices. Only read from
    /// `[policy.cost.storage]` in config.toml; refused in an environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageRatesDto>,
}

/// `[policy.cost.storage]`. Every field is optional and has no default:
/// the operator checks current Scaleway prices and writes them here.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageRatesDto {
    /// Block volume price per GB and month.
    #[serde(default)]
    pub volume_gb_month: Option<MoneyDto>,
    /// Snapshot price per GB and month.
    #[serde(default)]
    pub snapshot_gb_month: Option<MoneyDto>,
    /// Public IP price per hour.
    #[serde(default)]
    pub ip_hour: Option<MoneyDto>,
}

impl StorageRatesDto {
    pub fn to_rates(&self, what: &str) -> AppResult<crate::budget::StorageRates> {
        let money = |m: &Option<MoneyDto>, field: &str| -> AppResult<Option<Money>> {
            let Some(m) = m else { return Ok(None) };
            let what = format!("{what}.{field}");
            let money = m.to_money(&what)?;
            if money.amount.is_sign_negative() {
                return Err(AppError::usage(format!("{what} must not be negative")));
            }
            Ok(Some(money))
        };
        let rates = crate::budget::StorageRates {
            volume_gb_month: money(&self.volume_gb_month, "volume_gb_month")?,
            snapshot_gb_month: money(&self.snapshot_gb_month, "snapshot_gb_month")?,
            ip_hour: money(&self.ip_hour, "ip_hour")?,
        };
        let mut seen: Option<&Money> = None;
        for rate in [
            &rates.volume_gb_month,
            &rates.snapshot_gb_month,
            &rates.ip_hour,
        ]
        .into_iter()
        .flatten()
        {
            if let Some(first) = seen
                && (first.currency != rate.currency || first.tax != rate.tax)
            {
                return Err(AppError::usage(format!(
                    "{what}: every rate must use the same currency and tax treatment"
                )));
            }
            seen = Some(rate);
        }
        Ok(rates)
    }
}

impl CostPolicyDto {
    pub fn to_policy(&self, what: &str) -> AppResult<CostPolicy> {
        let money = |m: &Option<MoneyDto>, field: &str| -> AppResult<Option<Money>> {
            m.as_ref()
                .map(|m| m.to_money(&format!("{what}.{field}")))
                .transpose()
        };
        let mut allowed_hardware = Vec::new();
        for h in &self.allowed_hardware {
            allowed_hardware.push(
                CommercialType::new(h.clone())
                    .map_err(|e| AppError::usage(format!("{what}.allowed_hardware: {e}")))?,
            );
        }
        let mut configured_hourly_rates = BTreeMap::new();
        for (k, v) in &self.rates {
            let ct = CommercialType::new(k.clone())
                .map_err(|e| AppError::usage(format!("{what}.rates: {e}")))?;
            configured_hourly_rates.insert(ct, v.to_money(&format!("{what}.rates.{k}"))?);
        }
        Ok(CostPolicy {
            max_runtime_secs: self.max_runtime_secs,
            idle_timeout_secs: self.idle_timeout_secs,
            hourly_ceiling: money(&self.hourly_ceiling, "hourly_ceiling")?,
            daily_budget: money(&self.daily_budget, "daily_budget")?,
            monthly_budget: money(&self.monthly_budget, "monthly_budget")?,
            allowed_hardware,
            configured_hourly_rates,
        })
    }
}

// --- config.toml -------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileDto {
    pub organization_id: String,
    pub project_id: String,
    pub zone: String,
    /// References, never values (SEC-01).
    pub access_key_ref: String,
    pub secret_key_ref: String,
    /// Trusted absolute path of the `scw` binary (DISC-01).
    pub scw_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeoutsDto {
    #[serde(default = "d_api")]
    pub api_call_secs: u64,
    #[serde(default = "d_startup")]
    pub startup_secs: u64,
    #[serde(default = "d_cleanup")]
    pub cleanup_secs: u64,
    #[serde(default = "d_poll")]
    pub poll_interval_secs: u64,
}

fn d_api() -> u64 {
    30
}
fn d_startup() -> u64 {
    1200
}
fn d_cleanup() -> u64 {
    600
}
fn d_poll() -> u64 {
    5
}

impl Default for TimeoutsDto {
    fn default() -> Self {
        Self {
            api_call_secs: d_api(),
            startup_secs: d_startup(),
            cleanup_secs: d_cleanup(),
            poll_interval_secs: d_poll(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggingDto {
    #[serde(default)]
    pub level: LogLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsDto {
    /// Opt-in protected TOML fallback (mode 0600). Absent means keyring only.
    #[serde(default)]
    pub protected_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupPolicyDto {
    /// Lease time-to-live for a running workflow.
    #[serde(default)]
    pub lease_ttl_secs: Option<u64>,
    /// Provider-reported or estimated data older than this is stale.
    #[serde(default)]
    pub stale_after_secs: Option<u64>,
}

/// `[policy.upstream]`: what delegation to upstream tools may do (design
/// v2, section 8). Absent means the defaults below.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamPolicyDto {
    /// Namespaces in which delegated mutations are allowed. `iam` covers
    /// the `ssh-key` resource only.
    #[serde(default = "d_upstream_namespaces")]
    pub allowed_namespaces: Vec<String>,
    /// `false` turns delegation into read-only access.
    #[serde(default = "d_true")]
    pub allow_mutations: bool,
    /// Exact upstream tool names that are never called.
    #[serde(default)]
    pub denied_tools: Vec<String>,
}

fn d_upstream_namespaces() -> Vec<String> {
    UpstreamPolicy::DEFAULT_NAMESPACES
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}
fn d_true() -> bool {
    true
}

impl Default for UpstreamPolicyDto {
    fn default() -> Self {
        Self {
            allowed_namespaces: d_upstream_namespaces(),
            allow_mutations: true,
            denied_tools: Vec::new(),
        }
    }
}

/// Validated `[policy.upstream]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamPolicy {
    pub allowed_namespaces: std::collections::BTreeSet<String>,
    pub allow_mutations: bool,
    pub denied_tools: std::collections::BTreeSet<String>,
}

impl UpstreamPolicy {
    pub const DEFAULT_NAMESPACES: [&'static str; 5] = ["instance", "block", "vpc", "ipam", "iam"];
    /// Namespaces that configuration cannot open to delegated mutations:
    /// credentials, identity, money and the client's own configuration.
    pub const NEVER_MUTABLE: [&'static str; 13] = [
        "secret",
        "keymanager",
        "key-manager",
        "billing",
        "account",
        "mcp",
        "config",
        "init",
        "login",
        "alias",
        "autocomplete",
        "shell",
        "feedback",
    ];
}

impl Default for UpstreamPolicy {
    fn default() -> Self {
        Self {
            allowed_namespaces: Self::DEFAULT_NAMESPACES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            allow_mutations: true,
            denied_tools: Default::default(),
        }
    }
}

impl UpstreamPolicyDto {
    pub fn to_policy(&self, what: &str) -> AppResult<UpstreamPolicy> {
        let name_ok = |v: &str, extra: &[char]| {
            !v.is_empty()
                && v.len() <= 64
                && v.chars().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || extra.contains(&c)
                })
        };
        let mut allowed_namespaces = std::collections::BTreeSet::new();
        for ns in &self.allowed_namespaces {
            if !name_ok(ns, &[]) {
                return Err(AppError::usage(format!(
                    "{what}.allowed_namespaces: {ns:?} is not an upstream namespace name"
                )));
            }
            if UpstreamPolicy::NEVER_MUTABLE.contains(&ns.as_str()) {
                return Err(AppError::usage(format!(
                    "{what}.allowed_namespaces: delegated mutations in {ns:?} cannot be allowed"
                )));
            }
            allowed_namespaces.insert(ns.clone());
        }
        let mut denied_tools = std::collections::BTreeSet::new();
        for tool in &self.denied_tools {
            if !name_ok(tool, &['_', '.']) {
                return Err(AppError::usage(format!(
                    "{what}.denied_tools: {tool:?} is not an upstream tool name"
                )));
            }
            denied_tools.insert(tool.clone());
        }
        Ok(UpstreamPolicy {
            allowed_namespaces,
            allow_mutations: self.allow_mutations,
            denied_tools,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyDto {
    #[serde(default)]
    pub cost: CostPolicyDto,
    #[serde(default)]
    pub cleanup: CleanupPolicyDto,
    #[serde(default)]
    pub upstream: UpstreamPolicyDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigDto {
    #[serde(default = "d_profile")]
    pub default_profile: String,
    #[serde(default)]
    pub timeouts: TimeoutsDto,
    #[serde(default)]
    pub logging: LoggingDto,
    #[serde(default)]
    pub secrets: SecretsDto,
    #[serde(default)]
    pub policy: PolicyDto,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileDto>,
}

fn d_profile() -> String {
    "default".to_owned()
}

/// A validated profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: ProfileName,
    pub organization: OrganizationId,
    pub project: ProjectId,
    pub zone: Zone,
    pub access_key_ref: String,
    pub secret_key_ref: String,
    pub scw_path: String,
}

impl Profile {
    pub fn scope(&self) -> Scope {
        Scope {
            profile: self.name.clone(),
            organization: Some(self.organization.clone()),
            project: self.project.clone(),
            zone: self.zone.clone(),
        }
    }

    /// Scope for an environment, which may pin its own zone.
    pub fn scope_in(&self, zone: &Zone) -> Scope {
        Scope {
            zone: zone.clone(),
            ..self.scope()
        }
    }

    /// Region derived from the zone (`fr-par-2` gives `fr-par`).
    pub fn region_of(zone: &Zone) -> Option<String> {
        let z = zone.as_str();
        let (region, suffix) = z.rsplit_once('-')?;
        if suffix.chars().all(|c| c.is_ascii_digit()) && !suffix.is_empty() {
            Some(region.to_owned())
        } else {
            None
        }
    }
}

/// Validated application configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub default_profile: ProfileName,
    pub profiles: BTreeMap<ProfileName, Profile>,
    pub timeouts: Timeouts,
    pub log_level: LogLevel,
    pub protected_secrets_file: Option<String>,
    pub default_cost: CostPolicy,
    pub lease_ttl_secs: u64,
    pub stale_after_secs: u64,
    /// `[policy.upstream]`, defaults when the section is absent.
    pub upstream: UpstreamPolicy,
    /// `[policy.cost.storage]`: storage and IP prices for estimates. Empty
    /// when the section is absent: storage is then not estimated.
    pub storage: crate::budget::StorageRates,
}

fn looks_like_placeholder(v: &str) -> bool {
    v.contains('<') || v.contains('>') || v.eq_ignore_ascii_case("changeme")
}

/// Heuristic guard: a reference must use a known scheme. This stops an
/// operator from pasting a secret value where a reference is expected.
pub fn check_secret_reference(what: &str, reference: &str) -> AppResult<()> {
    let ok = reference
        .strip_prefix("keyring:")
        .or_else(|| reference.strip_prefix("file:"))
        .or_else(|| reference.strip_prefix(crate::ports::GENERATED_SCHEME))
        .is_some_and(|rest| !rest.is_empty());
    if ok {
        Ok(())
    } else {
        Err(AppError::usage(format!(
            "{what} must be a secret reference (keyring:<service>/<account> or file:<key>), not a value"
        )))
    }
}

impl ConfigDto {
    pub fn validate(&self) -> AppResult<AppConfig> {
        let bad = |what: String, e: IdError| AppError::usage(format!("{what}: {e}"));
        let default_profile = ProfileName::new(self.default_profile.clone())
            .map_err(|e| bad("default_profile".into(), e))?;
        let mut profiles = BTreeMap::new();
        for (name, p) in &self.profiles {
            let what = format!("profiles.{name}");
            for (field, value) in [
                ("organization_id", &p.organization_id),
                ("project_id", &p.project_id),
                ("zone", &p.zone),
                ("scw_path", &p.scw_path),
            ] {
                if looks_like_placeholder(value) || value.trim().is_empty() {
                    return Err(AppError::usage(format!(
                        "{what}.{field} is missing or still a placeholder"
                    )));
                }
            }
            if !std::path::Path::new(&p.scw_path).is_absolute() {
                return Err(AppError::usage(format!(
                    "{what}.scw_path must be an absolute path to the trusted scw binary"
                )));
            }
            check_secret_reference(&format!("{what}.access_key_ref"), &p.access_key_ref)?;
            check_secret_reference(&format!("{what}.secret_key_ref"), &p.secret_key_ref)?;
            let zone = Zone::new(p.zone.clone()).map_err(|e| bad(format!("{what}.zone"), e))?;
            if Profile::region_of(&zone).is_none() {
                return Err(AppError::usage(format!(
                    "{what}.zone {:?} does not look like a zone such as fr-par-2",
                    p.zone
                )));
            }
            let pn = ProfileName::new(name.clone()).map_err(|e| bad(what.clone(), e))?;
            profiles.insert(
                pn.clone(),
                Profile {
                    name: pn,
                    organization: OrganizationId::new(p.organization_id.clone())
                        .map_err(|e| bad(format!("{what}.organization_id"), e))?,
                    project: ProjectId::new(p.project_id.clone())
                        .map_err(|e| bad(format!("{what}.project_id"), e))?,
                    zone,
                    access_key_ref: p.access_key_ref.clone(),
                    secret_key_ref: p.secret_key_ref.clone(),
                    scw_path: p.scw_path.clone(),
                },
            );
        }
        let t = &self.timeouts;
        if t.api_call_secs == 0 || t.startup_secs == 0 || t.cleanup_secs == 0 {
            return Err(AppError::usage("timeouts must be positive"));
        }
        if !(1..=60).contains(&t.poll_interval_secs) {
            return Err(AppError::usage(
                "timeouts.poll_interval_secs must be between 1 and 60",
            ));
        }
        Ok(AppConfig {
            default_profile,
            profiles,
            timeouts: Timeouts {
                api_call_secs: t.api_call_secs,
                startup_secs: t.startup_secs,
                cleanup_secs: t.cleanup_secs,
                poll_interval_secs: t.poll_interval_secs,
            },
            log_level: self.logging.level,
            protected_secrets_file: self.secrets.protected_file.clone(),
            default_cost: self.policy.cost.to_policy("policy.cost")?,
            lease_ttl_secs: self.policy.cleanup.lease_ttl_secs.unwrap_or(3600),
            stale_after_secs: self.policy.cleanup.stale_after_secs.unwrap_or(3600),
            upstream: self.policy.upstream.to_policy("policy.upstream")?,
            storage: match &self.policy.cost.storage {
                Some(s) => s.to_rates("policy.cost.storage")?,
                None => Default::default(),
            },
        })
    }
}

impl AppConfig {
    pub fn profile(&self, name: Option<&str>) -> AppResult<&Profile> {
        let wanted = match name {
            Some(n) => ProfileName::new(n).map_err(|e| AppError::usage(e.to_string()))?,
            None => self.default_profile.clone(),
        };
        self.profiles.get(&wanted).ok_or_else(|| {
            AppError::usage(format!(
                "profile {wanted:?} is not defined in the configuration",
                wanted = wanted.as_str()
            ))
        })
    }
}

// --- environment manifest ------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseDto {
    #[serde(default)]
    pub snapshot: Option<String>,
    #[serde(default)]
    pub image: Option<String>,
    /// Root volume size in GB for an image base.
    #[serde(default)]
    pub disk_gb: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateDto {
    #[serde(rename = "type")]
    pub commercial_type: String,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub requires_inference_check: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointDto {
    pub name: String,
    pub scheme: Scheme,
    pub port: u16,
    #[serde(default)]
    pub base_path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatDto {
    pub endpoint: String,
    pub model: String,
    pub temperature: f64,
    pub max_tokens: u32,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub api_key_ref: Option<String>,
    #[serde(default)]
    pub allow_plain_http: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmokeTestDto {
    pub prompt: String,
    pub max_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthDto {
    #[serde(default)]
    pub models_probe: bool,
    #[serde(default)]
    pub smoke_test: Option<SmokeTestDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallerDto {
    pub recipe: String,
    pub version: String,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshDto {
    pub user: String,
    #[serde(default = "d_ssh_port")]
    pub port: u16,
    pub key_ref: String,
    #[serde(default)]
    pub pinned_host_key: Option<String>,
}

fn d_ssh_port() -> u16 {
    22
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionDto {
    #[serde(default)]
    pub keep_last: Option<u32>,
    #[serde(default)]
    pub max_age_days: Option<u32>,
    #[serde(default)]
    pub build_cleanup: BuildCleanupPolicy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentManifest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub profile: String,
    pub zone: String,
    pub base: BaseDto,
    #[serde(default)]
    pub candidates: Vec<CandidateDto>,
    #[serde(default)]
    pub endpoints: Vec<EndpointDto>,
    #[serde(default)]
    pub health: HealthDto,
    #[serde(default)]
    pub chat: Option<ChatDto>,
    #[serde(default)]
    pub installer: Option<InstallerDto>,
    #[serde(default)]
    pub ssh: Option<SshDto>,
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    #[serde(default)]
    pub retained_volumes: Vec<String>,
    #[serde(default)]
    pub cost: Option<CostPolicyDto>,
    #[serde(default)]
    pub retention: RetentionDto,
    #[serde(default)]
    pub exit_policy: ExitPolicy,
}

impl EnvironmentManifest {
    /// Validate and convert. `default_cost` applies when the manifest has no
    /// `[cost]` section.
    pub fn to_revision(
        &self,
        revision: u32,
        default_cost: &CostPolicy,
    ) -> AppResult<EnvironmentRevision> {
        let env = &self.name;
        let bad =
            |what: &str, e: IdError| AppError::usage(format!("environment {env}: {what}: {e}"));
        let base = match (&self.base.snapshot, &self.base.image) {
            (Some(s), None) => BaseSource::Snapshot(
                SnapshotId::new(s.clone()).map_err(|e| bad("base.snapshot", e))?,
            ),
            (None, Some(i)) if !i.trim().is_empty() => BaseSource::Image(i.clone()),
            // No base named: the default image (Ubuntu 26.04).
            (None, None) => BaseSource::Image(scwc_domain::DEFAULT_BASE_IMAGE.to_owned()),
            _ => {
                return Err(AppError::usage(format!(
                    "environment {env}: base takes a snapshot or an image, not both, and an image label must not be empty"
                )));
            }
        };
        let mut candidates = Vec::new();
        for c in &self.candidates {
            candidates.push(HardwareCandidate {
                commercial_type: CommercialType::new(c.commercial_type.clone())
                    .map_err(|e| bad("candidates.type", e))?,
                note: c.note.clone(),
                requires_inference_check: c.requires_inference_check,
            });
        }
        let mut retained_volumes = Vec::new();
        for v in &self.retained_volumes {
            retained_volumes
                .push(VolumeId::new(v.clone()).map_err(|e| bad("retained_volumes", e))?);
        }
        for (name, reference) in &self.secrets {
            check_secret_reference(&format!("environment {env}: secrets.{name}"), reference)?;
        }
        if let Some(r) = self.chat.as_ref().and_then(|c| c.api_key_ref.as_ref()) {
            check_secret_reference(&format!("environment {env}: chat.api_key_ref"), r)?;
        }
        let cost = match &self.cost {
            Some(c) if c.storage.is_some() => {
                return Err(AppError::usage(format!(
                    "environment {env}: cost.storage is not an environment setting; storage rates are configured under [policy.cost.storage] in config.toml"
                )));
            }
            Some(c) => c.to_policy(&format!("environment {env}: cost"))?,
            None => default_cost.clone(),
        };
        let rev = EnvironmentRevision {
            id: EnvironmentId::new(self.name.clone()).map_err(|e| bad("name", e))?,
            revision,
            description: self.description.clone(),
            profile: ProfileName::new(self.profile.clone()).map_err(|e| bad("profile", e))?,
            zone: Zone::new(self.zone.clone()).map_err(|e| bad("zone", e))?,
            base,
            root_volume_gb: self.base.disk_gb,
            installer: self.installer.as_ref().map(|i| InstallerRef {
                recipe: i.recipe.clone(),
                version: i.version.clone(),
                params: i.params.clone(),
            }),
            candidates,
            endpoints: self
                .endpoints
                .iter()
                .map(|e| EndpointDef {
                    name: e.name.clone(),
                    scheme: e.scheme,
                    port: e.port,
                    base_path: e.base_path.clone(),
                })
                .collect(),
            health: HealthSpec {
                models_probe: self.health.models_probe,
                smoke_test: self.health.smoke_test.as_ref().map(|s| SmokeTest {
                    prompt: s.prompt.clone(),
                    max_tokens: s.max_tokens,
                }),
            },
            chat: self.chat.as_ref().map(|c| ChatSpec {
                endpoint: c.endpoint.clone(),
                model: c.model.clone(),
                temperature: c.temperature,
                max_tokens: c.max_tokens,
                system_prompt: c.system_prompt.clone(),
                api_key_ref: c.api_key_ref.clone(),
                allow_plain_http: c.allow_plain_http,
            }),
            ssh: self.ssh.as_ref().map(|s| SshSpec {
                user: s.user.clone(),
                port: s.port,
                key_ref: s.key_ref.clone(),
                pinned_host_key: s.pinned_host_key.clone(),
            }),
            secret_refs: self.secrets.clone(),
            retained_volumes,
            cost,
            retention: RetentionPolicy {
                keep_last: self.retention.keep_last,
                max_age_days: self.retention.max_age_days,
                build_cleanup: self.retention.build_cleanup,
            },
            exit_policy: self.exit_policy,
        };
        rev.validate().map_err(|e| AppError::usage(e.to_string()))?;
        Ok(rev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> ProfileDto {
        ProfileDto {
            organization_id: "11111111-1111-1111-1111-111111111111".into(),
            project_id: "22222222-2222-2222-2222-222222222222".into(),
            zone: "fr-par-2".into(),
            access_key_ref: "keyring:scaleway-client/default-access-key".into(),
            secret_key_ref: "keyring:scaleway-client/default-secret-key".into(),
            scw_path: "/usr/local/bin/scw".into(),
        }
    }

    fn config(p: ProfileDto) -> ConfigDto {
        ConfigDto {
            default_profile: "default".into(),
            timeouts: TimeoutsDto::default(),
            logging: LoggingDto::default(),
            secrets: SecretsDto::default(),
            policy: PolicyDto::default(),
            profiles: BTreeMap::from([("default".to_owned(), p)]),
        }
    }

    #[test]
    fn storage_rates_are_absent_by_default_and_validated() {
        let cfg = config(profile()).validate().unwrap();
        assert!(cfg.storage.is_empty());

        let money = |amount: &str, currency: &str| MoneyDto {
            amount: amount.into(),
            currency: currency.into(),
            tax: None,
        };
        let mut dto = config(profile());
        dto.policy.cost.storage = Some(StorageRatesDto {
            volume_gb_month: Some(money("0.08", "EUR")),
            snapshot_gb_month: Some(money("0.03", "EUR")),
            ip_hour: None,
        });
        let cfg = dto.validate().unwrap();
        assert_eq!(
            cfg.storage.snapshot_gb_month.as_ref().unwrap().amount,
            Decimal::from_str("0.03").unwrap()
        );
        assert!(cfg.storage.ip_hour.is_none());

        // One currency, no negative price, a real number.
        let mut mixed = config(profile());
        mixed.policy.cost.storage = Some(StorageRatesDto {
            volume_gb_month: Some(money("0.08", "EUR")),
            snapshot_gb_month: Some(money("0.03", "USD")),
            ip_hour: None,
        });
        assert!(
            mixed
                .validate()
                .unwrap_err()
                .message
                .contains("same currency")
        );
        for bad in ["-1", "cheap"] {
            let mut dto = config(profile());
            dto.policy.cost.storage = Some(StorageRatesDto {
                ip_hour: Some(money(bad, "EUR")),
                ..Default::default()
            });
            let err = dto.validate().unwrap_err();
            assert_eq!(err.kind, crate::error::ErrorKind::Usage);
            assert!(err.message.contains("policy.cost.storage.ip_hour"), "{err}");
        }
    }

    #[test]
    fn upstream_policy_defaults_and_validation() {
        let cfg = config(profile()).validate().unwrap();
        assert_eq!(cfg.upstream, UpstreamPolicy::default());
        assert!(cfg.upstream.allow_mutations);
        assert!(cfg.upstream.allowed_namespaces.contains("iam"));
        let mut dto = config(profile());
        dto.policy.upstream.allowed_namespaces = vec!["secret".into()];
        assert!(dto.validate().unwrap_err().message.contains("secret"));
        let mut dto = config(profile());
        dto.policy.upstream.allowed_namespaces = vec!["instance,block".into()];
        assert!(dto.validate().is_err());
        let mut dto = config(profile());
        dto.policy.upstream.denied_tools = vec!["instance server delete".into()];
        assert!(dto.validate().is_err());
        // A partial section keeps the other defaults; unknown keys fail.
        let partial: UpstreamPolicyDto =
            serde_json::from_str(r#"{"allow_mutations": false}"#).unwrap();
        assert_eq!(partial.allowed_namespaces.len(), 5);
        assert!(serde_json::from_str::<UpstreamPolicyDto>(r#"{"allow_all": true}"#).is_err());
    }

    #[test]
    fn valid_config_uses_spec_default_timeouts() {
        let cfg = config(profile()).validate().unwrap();
        assert_eq!(cfg.timeouts, Timeouts::spec_defaults());
        let p = cfg.profile(None).unwrap();
        assert_eq!(p.zone.as_str(), "fr-par-2");
        assert_eq!(Profile::region_of(&p.zone).as_deref(), Some("fr-par"));
        assert!(cfg.profile(Some("nope")).is_err());
    }

    #[test]
    fn placeholders_values_and_relative_paths_are_rejected() {
        let mut p = profile();
        p.project_id = "<project-uuid>".into();
        assert!(config(p).validate().is_err());

        let mut p = profile();
        p.secret_key_ref = "3f2b6c1e-aaaa-bbbb-cccc-000000000000".into();
        let err = config(p).validate().unwrap_err();
        assert!(err.message.contains("secret reference"));
        // The pasted value must not be echoed back (INV-5).
        assert!(!err.message.contains("3f2b6c1e"));

        let mut p = profile();
        p.scw_path = "scw".into();
        assert!(config(p).validate().is_err());

        let mut p = profile();
        p.zone = "paris".into();
        assert!(config(p).validate().is_err());
    }

    #[test]
    fn money_must_be_a_decimal_string() {
        let m = MoneyDto {
            amount: "1.40".into(),
            currency: "EUR".into(),
            tax: None,
        };
        assert_eq!(m.to_money("x").unwrap().amount, Decimal::new(140, 2));
        let bad = MoneyDto {
            amount: "abc".into(),
            currency: "EUR".into(),
            tax: None,
        };
        assert!(bad.to_money("x").is_err());
    }
}
