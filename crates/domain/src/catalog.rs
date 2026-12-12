//! Catalog entities (design v2, section 4): hardware profiles, declarative
//! applications and services, with pure validation.
//!
//! Every manifest type rejects unknown keys. Secrets appear only as
//! references (INV-5). Nothing here reads a file or a clock.

use crate::budget::BudgetPolicy;
use crate::environment::{EndpointDef, InstallerRef, Scheme, SshSpec};
use crate::ids::{CommercialType, ProfileName, SnapshotId, Zone};
use crate::money::{Currency, Money, TaxTreatment};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

/// The only manifest schema this build reads.
pub const MANIFEST_SCHEMA: &str = "scaleway-client/v1";
/// Upper bound for an inline script or an embedded file (1 MiB).
pub const MAX_EMBEDDED_BYTES: usize = 1024 * 1024;

const MAX_NAME_LEN: usize = 63;
const MAX_TEXT_LEN: usize = 2000;
const MAX_LIST_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("unsupported manifest schema {0:?}; expected \"scaleway-client/v1\"")]
    Schema(String),
    #[error("invalid name {0:?}: it must match [a-z0-9][a-z0-9-]{{0,62}}")]
    Name(String),
    #[error("invalid version {0:?}: dotted numbers such as 1.2.0 are expected")]
    Version(String),
    #[error("invalid reference {0:?}: use name or name@version")]
    Reference(String),
    #[error("unknown manifest kind {0:?}; expected hardware, application, service or budget")]
    Kind(String),
    #[error("{entity}: {field}: {message}")]
    Field {
        entity: String,
        field: String,
        message: String,
    },
}

/// Builds field errors for one entity.
pub(crate) struct Ctx(pub String);

impl Ctx {
    pub(crate) fn new(kind: EntityKind, name: &str) -> Self {
        Self(format!("{} {name}", kind.as_str()))
    }
    pub(crate) fn err(&self, field: impl Into<String>, message: impl Into<String>) -> CatalogError {
        CatalogError::Field {
            entity: self.0.clone(),
            field: field.into(),
            message: message.into(),
        }
    }
    pub(crate) fn fail<T>(
        &self,
        field: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<T, CatalogError> {
        Err(self.err(field, message))
    }
}

// ---------------------------------------------------------------------------
// Names, versions, references
// ---------------------------------------------------------------------------

/// `[a-z0-9][a-z0-9-]{0,62}`.
pub fn validate_name(name: &str) -> Result<(), CatalogError> {
    let bytes = name.as_bytes();
    let ok = !bytes.is_empty()
        && bytes.len() <= MAX_NAME_LEN
        && bytes[0] != b'-'
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
    if ok {
        Ok(())
    } else {
        Err(CatalogError::Name(name.to_owned()))
    }
}

/// Dotted numbers. Ordering is numeric per component: `1.10.0 > 1.9.3`.
/// A shorter version sorts before a longer one with the same prefix.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Version(Vec<u64>);

impl Version {
    pub fn parse(text: &str) -> Result<Self, CatalogError> {
        let bad = || CatalogError::Version(text.to_owned());
        let parts: Vec<&str> = text.split('.').collect();
        if parts.is_empty() || parts.len() > 6 {
            return Err(bad());
        }
        let mut numbers = Vec::with_capacity(parts.len());
        for part in parts {
            if part.is_empty() || part.len() > 9 || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad());
            }
            numbers.push(part.parse::<u64>().map_err(|_| bad())?);
        }
        Ok(Self(numbers))
    }

    /// Version `1`, the default of a budget policy.
    pub fn initial() -> Self {
        Self(vec![1])
    }

    pub fn components(&self) -> &[u64] {
        &self.0
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text: Vec<String> = self.0.iter().map(u64::to_string).collect();
        f.write_str(&text.join("."))
    }
}

impl FromStr for Version {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for Version {
    type Error = CatalogError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<Version> for String {
    fn from(value: Version) -> Self {
        value.to_string()
    }
}

/// `name` or `name@version`. Without a version it means the highest one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CatalogRef {
    pub name: String,
    pub version: Option<Version>,
}

impl CatalogRef {
    pub fn parse(text: &str) -> Result<Self, CatalogError> {
        let bad = || CatalogError::Reference(text.to_owned());
        let (name, version) = match text.split_once('@') {
            Some((name, version)) => (name, Some(Version::parse(version).map_err(|_| bad())?)),
            None => (text, None),
        };
        validate_name(name).map_err(|_| bad())?;
        Ok(Self {
            name: name.to_owned(),
            version,
        })
    }

    pub fn exact(name: &str, version: &Version) -> Self {
        Self {
            name: name.to_owned(),
            version: Some(version.clone()),
        }
    }

    /// Document key `name@version` when the reference is versioned.
    pub fn key(&self) -> Option<String> {
        self.version.as_ref().map(|v| entity_key(&self.name, v))
    }
}

impl fmt::Display for CatalogRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.version {
            Some(v) => write!(f, "{}@{v}", self.name),
            None => f.write_str(&self.name),
        }
    }
}

impl FromStr for CatalogRef {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for CatalogRef {
    type Error = CatalogError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<CatalogRef> for String {
    fn from(value: CatalogRef) -> Self {
        value.to_string()
    }
}

/// Storage key of a catalog entity: `<name>@<version>`.
pub fn entity_key(name: &str, version: &Version) -> String {
    format!("{name}@{version}")
}

/// The four catalog entity types, plus budgets, which share the manifest
/// reader but are stored as policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Hardware,
    Application,
    Service,
    Artifact,
    Budget,
}

impl EntityKind {
    pub const ALL: [EntityKind; 5] = [
        Self::Hardware,
        Self::Application,
        Self::Service,
        Self::Artifact,
        Self::Budget,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hardware => "hardware",
            Self::Application => "application",
            Self::Service => "service",
            Self::Artifact => "artifact",
            Self::Budget => "budget",
        }
    }

    pub fn parse(value: &str) -> Result<Self, CatalogError> {
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == value)
            .ok_or_else(|| CatalogError::Kind(value.to_owned()))
    }

    /// Kind of the JSON document that stores the entity (design section 3).
    /// Artifacts live in their own table and have none.
    pub fn document_kind(self) -> Option<&'static str> {
        match self {
            Self::Hardware => Some("catalog.hardware"),
            Self::Application => Some("catalog.application"),
            Self::Service => Some("catalog.service"),
            Self::Budget => Some("budget.policy"),
            Self::Artifact => None,
        }
    }
}

impl fmt::Display for EntityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Check the common manifest header.
pub fn validate_header(
    schema: &str,
    name: &str,
    description: &str,
    tags: &[String],
    kind: EntityKind,
) -> Result<(), CatalogError> {
    if schema != MANIFEST_SCHEMA {
        return Err(CatalogError::Schema(schema.to_owned()));
    }
    validate_name(name)?;
    let ctx = Ctx::new(kind, name);
    if description.len() > MAX_TEXT_LEN {
        return ctx.fail("description", "longer than 2000 bytes");
    }
    if tags.len() > MAX_LIST_LEN {
        return ctx.fail("tags", "more than 64 tags");
    }
    let mut seen = BTreeSet::new();
    for tag in tags {
        let ok = !tag.is_empty()
            && tag.len() <= MAX_NAME_LEN
            && tag
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !ok {
            return ctx.fail(
                "tags",
                format!("tag {tag:?} must be 1 to 63 letters, digits, '-', '_' or '.'"),
            );
        }
        if !seen.insert(tag.as_str()) {
            return ctx.fail("tags", format!("tag {tag:?} is listed twice"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Serde helpers for manifests
// ---------------------------------------------------------------------------

fn tax_excluded() -> TaxTreatment {
    TaxTreatment::Excluded
}

pub(crate) fn default_schema() -> String {
    MANIFEST_SCHEMA.to_owned()
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Accepts `"1.50"`, `1.5` and `2`: TOML authors write all three.
pub(crate) fn lenient_decimal<'de, D: Deserializer<'de>>(d: D) -> Result<Decimal, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Num {
        Text(String),
        Int(i64),
        Float(f64),
    }
    let text = match Num::deserialize(d)? {
        Num::Text(s) => s,
        Num::Int(i) => i.to_string(),
        Num::Float(f) => f.to_string(),
    };
    Decimal::from_str(text.trim())
        .map_err(|_| serde::de::Error::custom(format!("{text:?} is not a decimal number")))
}

pub(crate) fn lenient_decimal_opt<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Decimal>, D::Error> {
    #[derive(Deserialize)]
    struct Wrap(#[serde(deserialize_with = "lenient_decimal")] Decimal);
    Ok(Option::<Wrap>::deserialize(d)?.map(|w| w.0))
}

/// Money as written in manifests: `{ amount = "1.50", currency = "EUR" }`.
/// `tax` is optional and defaults to `excluded`.
pub mod manifest_money {
    use super::*;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        #[serde(deserialize_with = "lenient_decimal")]
        amount: Decimal,
        currency: Currency,
        #[serde(default = "tax_excluded")]
        tax: TaxTreatment,
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Money, D::Error> {
        let raw = Raw::deserialize(d)?;
        Money::new(raw.amount, raw.currency, raw.tax).map_err(serde::de::Error::custom)
    }

    pub mod option {
        use super::*;

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Money>, D::Error> {
            #[derive(Deserialize)]
            struct Wrap(#[serde(deserialize_with = "super::deserialize")] Money);
            Ok(Option::<Wrap>::deserialize(d)?.map(|w| w.0))
        }
    }
}

// ---------------------------------------------------------------------------
// Hardware profile (4.1)
// ---------------------------------------------------------------------------

/// Informational requirements, used by search and by pre-flight checks.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardwareRequirements {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_vcpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_memory_gb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_gpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_disk_gb: Option<u32>,
}

/// One entry of the ordered hardware fallback list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogCandidate {
    #[serde(rename = "type")]
    pub commercial_type: CommercialType,
    /// Default: the zone of the profile in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<Zone>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardwareProfile {
    pub schema: String,
    pub name: String,
    pub version: Version,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub requirements: HardwareRequirements,
    pub candidates: Vec<CatalogCandidate>,
    /// Hard ceiling for any candidate.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "manifest_money::option::deserialize"
    )]
    pub max_hourly_price: Option<Money>,
}

fn validate_candidates(ctx: &Ctx, candidates: &[CatalogCandidate]) -> Result<(), CatalogError> {
    if candidates.is_empty() {
        return ctx.fail("candidates", "at least one hardware candidate is required");
    }
    if candidates.len() > MAX_LIST_LEN {
        return ctx.fail("candidates", "more than 64 candidates");
    }
    for (i, c) in candidates.iter().enumerate() {
        if candidates[..i]
            .iter()
            .any(|p| p.commercial_type == c.commercial_type && p.zone == c.zone)
        {
            return ctx.fail(
                "candidates",
                format!("{} is listed twice for the same zone", c.commercial_type),
            );
        }
        if c.note.len() > MAX_TEXT_LEN {
            return ctx.fail("candidates.note", "longer than 2000 bytes");
        }
    }
    Ok(())
}

impl HardwareProfile {
    pub fn validate(&self) -> Result<(), CatalogError> {
        validate_header(
            &self.schema,
            &self.name,
            &self.description,
            &self.tags,
            EntityKind::Hardware,
        )?;
        let ctx = Ctx::new(EntityKind::Hardware, &self.name);
        validate_candidates(&ctx, &self.candidates)?;
        if let Some(model) = &self.requirements.gpu_model
            && (model.trim().is_empty() || model.len() > MAX_NAME_LEN)
        {
            return ctx.fail("requirements.gpu_model", "must be 1 to 63 characters");
        }
        Ok(())
    }

    pub fn key(&self) -> String {
        entity_key(&self.name, &self.version)
    }
}

// ---------------------------------------------------------------------------
// Application (4.2)
// ---------------------------------------------------------------------------

/// A built-in installer recipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeRef {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
}

impl RecipeRef {
    pub fn to_installer_ref(&self) -> InstallerRef {
        InstallerRef {
            recipe: self.name.clone(),
            version: self.version.clone(),
            params: self.params.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub classic: bool,
}

fn default_file_mode() -> String {
    "0644".to_owned()
}

/// A file placed on the guest. In a manifest `source` is a local path,
/// relative to the manifest. Registration reads it into `content`, so a
/// registered application does not depend on the manifest directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// UTF-8 text. Set at registration, or written inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    pub dest: String,
    #[serde(default = "default_file_mode")]
    pub mode: String,
}

fn default_restart() -> String {
    "unless-stopped".to_owned()
}

/// One OCI container, run with Docker on the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    /// `host:container` TCP port pairs.
    #[serde(default)]
    pub ports: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub gpus: bool,
    #[serde(default = "default_restart")]
    pub restart: String,
}

fn default_step_timeout() -> u64 {
    600
}

/// One install step. Exactly one of `run` (inline script) and `script`
/// (local path). Registration replaces `script` by its content in `run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub sudo: bool,
    #[serde(default = "default_step_timeout")]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<RecipeRef>,
    /// Installed with `apt-get install -y`.
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub snaps: Vec<SnapSpec>,
    #[serde(default)]
    pub files: Vec<FileSpec>,
    #[serde(default)]
    pub containers: Vec<ContainerSpec>,
    #[serde(default)]
    pub steps: Vec<StepSpec>,
}

fn default_true() -> bool {
    true
}

fn default_command_timeout() -> u64 {
    120
}

/// `start` and `stop`: one inline script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub run: String,
    #[serde(default = "default_true")]
    pub sudo: bool,
    #[serde(default = "default_command_timeout")]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthKind {
    Command,
    Http,
    Tcp,
}

fn default_retries() -> u32 {
    30
}

fn default_interval() -> u64 {
    5
}

/// One health check. `command` needs `run`; `http` needs `port` (and may
/// set `path`, default `/`, and `expect_status`, default 200); `tcp` needs
/// `port`. Checks run on the guest against `127.0.0.1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheckDef {
    pub name: String,
    pub kind: HealthKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_status: Option<u16>,
    #[serde(default = "default_retries")]
    pub retries: u32,
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
}

impl HealthCheckDef {
    pub fn http_path(&self) -> &str {
        self.path.as_deref().unwrap_or("/")
    }
    pub fn http_status(&self) -> u16 {
        self.expect_status.unwrap_or(200)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointProtocol {
    #[default]
    Http,
    /// An OpenAI-compatible, chat-capable endpoint.
    Openai,
}

fn default_base_path() -> String {
    "/".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppEndpoint {
    pub name: String,
    pub scheme: Scheme,
    pub port: u16,
    #[serde(default = "default_base_path")]
    pub base_path: String,
    #[serde(default)]
    pub protocol: EndpointProtocol,
}

impl AppEndpoint {
    pub fn to_endpoint_def(&self) -> EndpointDef {
        EndpointDef {
            name: self.name.clone(),
            scheme: self.scheme,
            port: self.port,
            base_path: self.base_path.clone(),
        }
    }
}

/// A guest command that exits 0 when the application is idle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdleSpec {
    pub probe: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureSpec {
    pub supported: bool,
    /// Script run on the guest before a snapshot is taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationDef {
    pub schema: String,
    pub name: String,
    pub version: Version,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub install: InstallSpec,
    /// Exported to every step and to `start`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Variable name to secret *reference*. Resolved at run time.
    #[serde(default)]
    pub secret_env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<CommandSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<CommandSpec>,
    #[serde(default)]
    pub health: Vec<HealthCheckDef>,
    #[serde(default)]
    pub endpoints: Vec<AppEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<IdleSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureSpec>,
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 128
}

fn is_item_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with(['-', '.'])
}

fn is_package_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '+' | '.' | ':' | '=' | '~'))
}

fn is_channel(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
        && !value.starts_with('-')
}

fn is_image_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@'))
}

fn is_octal_mode(value: &str) -> bool {
    (3..=4).contains(&value.len()) && value.bytes().all(|b| (b'0'..=b'7').contains(&b))
}

fn is_absolute_guest_path(value: &str) -> bool {
    value.starts_with('/')
        && value.len() <= 1024
        && !value.chars().any(|c| c.is_control())
        && !value.split('/').any(|part| part == "..")
}

fn is_port_pair(value: &str) -> bool {
    let port = |p: &str| p.parse::<u16>().is_ok_and(|n| n > 0);
    match value.split_once(':') {
        Some((host, container)) => port(host) && port(container),
        None => false,
    }
}

/// `keyring:<service>/<account>` or `file:<key>`: the two reference forms
/// the credential store resolves. A value that is not a reference is
/// refused, so a secret typed into a manifest never reaches storage.
pub fn is_secret_reference(value: &str) -> bool {
    let rest = value
        .strip_prefix("keyring:")
        .or_else(|| value.strip_prefix("file:"));
    matches!(rest, Some(r) if !r.is_empty()
        && r.len() <= 256
        && r.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')))
}

fn check_script(ctx: &Ctx, field: &str, script: &str) -> Result<(), CatalogError> {
    if script.trim().is_empty() {
        return ctx.fail(field, "must not be empty");
    }
    if script.len() > MAX_EMBEDDED_BYTES {
        return ctx.fail(field, "larger than 1 MiB");
    }
    if script.contains('\0') {
        return ctx.fail(field, "contains a NUL byte");
    }
    Ok(())
}

fn check_env(ctx: &Ctx, field: &str, env: &BTreeMap<String, String>) -> Result<(), CatalogError> {
    if env.len() > 256 {
        return ctx.fail(field, "more than 256 variables");
    }
    for (name, value) in env {
        if !is_env_name(name) {
            return ctx.fail(
                field,
                format!("{name:?} is not a valid environment variable name"),
            );
        }
        if value.len() > 8192 || value.contains('\0') {
            return ctx.fail(
                field,
                format!("value of {name} is too long or has a NUL byte"),
            );
        }
    }
    Ok(())
}

fn check_unique<'a>(
    ctx: &Ctx,
    field: &str,
    names: impl Iterator<Item = &'a str>,
) -> Result<(), CatalogError> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !is_item_name(name) {
            return ctx.fail(
                field,
                format!("name {name:?} must be 1 to 63 letters, digits, '-', '_' or '.'"),
            );
        }
        if !seen.insert(name) {
            return ctx.fail(field, format!("name {name:?} is used twice"));
        }
    }
    Ok(())
}

impl ApplicationDef {
    pub fn validate(&self) -> Result<(), CatalogError> {
        validate_header(
            &self.schema,
            &self.name,
            &self.description,
            &self.tags,
            EntityKind::Application,
        )?;
        let ctx = Ctx::new(EntityKind::Application, &self.name);
        let install = &self.install;

        if let Some(recipe) = &install.recipe {
            if !is_item_name(&recipe.name) {
                return ctx.fail("install.recipe.name", "is not a valid recipe name");
            }
            if !is_item_name(&recipe.version) {
                return ctx.fail("install.recipe.version", "is not a valid recipe version");
            }
            for (key, value) in &recipe.params {
                if !is_item_name(key) || value.len() > 1024 || value.contains('\0') {
                    return ctx.fail(
                        "install.recipe.params",
                        format!("parameter {key:?} has an invalid name or value"),
                    );
                }
            }
        }
        if install.packages.len() > 256 {
            return ctx.fail("install.packages", "more than 256 packages");
        }
        for p in &install.packages {
            if !is_package_name(p) {
                return ctx.fail(
                    "install.packages",
                    format!("{p:?} is not a valid package name"),
                );
            }
        }
        check_unique(
            &ctx,
            "install.snaps",
            install.snaps.iter().map(|s| s.name.as_str()),
        )?;
        for s in &install.snaps {
            if let Some(channel) = &s.channel
                && !is_channel(channel)
            {
                return ctx.fail(
                    "install.snaps.channel",
                    format!("{channel:?} is not a channel such as latest/stable"),
                );
            }
        }
        if install.files.len() > MAX_LIST_LEN {
            return ctx.fail("install.files", "more than 64 files");
        }
        let mut dests = BTreeSet::new();
        for f in &install.files {
            if !is_absolute_guest_path(&f.dest) {
                return ctx.fail(
                    "install.files.dest",
                    format!("{:?} must be an absolute path without '..'", f.dest),
                );
            }
            if !dests.insert(f.dest.as_str()) {
                return ctx.fail(
                    "install.files.dest",
                    format!("{:?} is written twice", f.dest),
                );
            }
            if !is_octal_mode(&f.mode) {
                return ctx.fail(
                    "install.files.mode",
                    format!("{:?} must be an octal mode such as 0644", f.mode),
                );
            }
            match (&f.source, &f.content) {
                (None, None) => {
                    return ctx.fail(
                        "install.files",
                        format!("{} needs source or content", f.dest),
                    );
                }
                (Some(source), _) if source.trim().is_empty() => {
                    return ctx.fail("install.files.source", "must not be empty");
                }
                _ => {}
            }
            if let Some(content) = &f.content
                && content.len() > MAX_EMBEDDED_BYTES
            {
                return ctx.fail(
                    "install.files.content",
                    format!("{} is larger than 1 MiB", f.dest),
                );
            }
        }
        check_unique(
            &ctx,
            "install.containers",
            install.containers.iter().map(|c| c.name.as_str()),
        )?;
        for c in &install.containers {
            if !is_image_ref(&c.image) {
                return ctx.fail(
                    "install.containers.image",
                    format!("{:?} is not a valid image reference", c.image),
                );
            }
            for p in &c.ports {
                if !is_port_pair(p) {
                    return ctx.fail(
                        "install.containers.ports",
                        format!("{p:?} must look like 8080:80"),
                    );
                }
            }
            check_env(&ctx, "install.containers.env", &c.env)?;
            if c.args.len() > MAX_LIST_LEN || c.args.iter().any(|a| a.contains('\0')) {
                return ctx.fail(
                    "install.containers.args",
                    "too many arguments or a NUL byte",
                );
            }
            if !matches!(
                c.restart.as_str(),
                "no" | "always" | "unless-stopped" | "on-failure"
            ) {
                return ctx.fail(
                    "install.containers.restart",
                    format!(
                        "{:?} must be no, always, unless-stopped or on-failure",
                        c.restart
                    ),
                );
            }
        }
        check_unique(
            &ctx,
            "install.steps",
            install.steps.iter().map(|s| s.name.as_str()),
        )?;
        for s in &install.steps {
            match (&s.run, &s.script) {
                (Some(run), None) => check_script(&ctx, "install.steps.run", run)?,
                (None, Some(script)) if !script.trim().is_empty() => {}
                (None, Some(_)) => return ctx.fail("install.steps.script", "must not be empty"),
                (Some(_), Some(_)) => {
                    return ctx.fail(
                        "install.steps",
                        format!("step {} sets both run and script", s.name),
                    );
                }
                (None, None) => {
                    return ctx.fail(
                        "install.steps",
                        format!("step {} needs run or script", s.name),
                    );
                }
            }
            if s.timeout_secs == 0 || s.timeout_secs > 86_400 {
                return ctx.fail("install.steps.timeout_secs", "must be between 1 and 86400");
            }
        }

        check_env(&ctx, "env", &self.env)?;
        for (name, reference) in &self.secret_env {
            if !is_env_name(name) {
                return ctx.fail(
                    "secret_env",
                    format!("{name:?} is not a valid environment variable name"),
                );
            }
            if !is_secret_reference(reference) {
                return ctx.fail(
                    "secret_env",
                    format!(
                        "{name} must be a reference (keyring:<service>/<account> or file:<key>), never a value"
                    ),
                );
            }
            if self.env.contains_key(name) {
                return ctx.fail("secret_env", format!("{name} is also set in env"));
            }
        }
        for (field, command) in [("start", &self.start), ("stop", &self.stop)] {
            if let Some(c) = command {
                check_script(&ctx, &format!("{field}.run"), &c.run)?;
                if c.timeout_secs == 0 || c.timeout_secs > 86_400 {
                    return ctx.fail(
                        format!("{field}.timeout_secs"),
                        "must be between 1 and 86400",
                    );
                }
            }
        }

        check_unique(&ctx, "health", self.health.iter().map(|h| h.name.as_str()))?;
        for h in &self.health {
            let field = format!("health.{}", h.name);
            match h.kind {
                HealthKind::Command => {
                    let Some(run) = &h.run else {
                        return ctx.fail(field, "a command check needs run");
                    };
                    check_script(&ctx, &field, run)?;
                    if h.port.is_some() || h.path.is_some() || h.expect_status.is_some() {
                        return ctx.fail(
                            field,
                            "a command check takes no port, path or expect_status",
                        );
                    }
                }
                HealthKind::Http => {
                    if h.port.is_none_or(|p| p == 0) {
                        return ctx.fail(field, "an http check needs a non-zero port");
                    }
                    if h.run.is_some() {
                        return ctx.fail(field, "an http check takes no run");
                    }
                    let path = h.http_path();
                    if !path.starts_with('/')
                        || path.len() > 1024
                        || path.chars().any(|c| c.is_control() || c.is_whitespace())
                    {
                        return ctx.fail(field, "path must start with '/' and have no spaces");
                    }
                    if !(100..=599).contains(&h.http_status()) {
                        return ctx.fail(field, "expect_status must be between 100 and 599");
                    }
                }
                HealthKind::Tcp => {
                    if h.port.is_none_or(|p| p == 0) {
                        return ctx.fail(field, "a tcp check needs a non-zero port");
                    }
                    if h.run.is_some() || h.path.is_some() || h.expect_status.is_some() {
                        return ctx.fail(field, "a tcp check takes only a port");
                    }
                }
            }
            if h.retries == 0 || h.retries > 1000 {
                return ctx.fail(field, "retries must be between 1 and 1000");
            }
            if h.interval_secs == 0 || h.interval_secs > 3600 {
                return ctx.fail(field, "interval_secs must be between 1 and 3600");
            }
        }

        check_unique(
            &ctx,
            "endpoints",
            self.endpoints.iter().map(|e| e.name.as_str()),
        )?;
        for e in &self.endpoints {
            if e.port == 0 {
                return ctx.fail(format!("endpoints.{}", e.name), "port must not be 0");
            }
            if e.base_path.len() > 1024
                || e.base_path
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
            {
                return ctx.fail(
                    format!("endpoints.{}", e.name),
                    "base_path has spaces or is too long",
                );
            }
        }
        if let Some(idle) = &self.idle {
            check_script(&ctx, "idle.probe", &idle.probe)?;
        }
        if let Some(capture) = &self.capture
            && let Some(prepare) = &capture.prepare
        {
            check_script(&ctx, "capture.prepare", prepare)?;
        }
        Ok(())
    }

    pub fn key(&self) -> String {
        entity_key(&self.name, &self.version)
    }

    /// True when registration still has local files to read.
    pub fn has_unresolved_files(&self) -> bool {
        self.install.steps.iter().any(|s| s.script.is_some())
            || self.install.files.iter().any(|f| f.content.is_none())
    }

    /// The first OpenAI-compatible endpoint, when there is one.
    pub fn chat_endpoint(&self) -> Option<&AppEndpoint> {
        self.endpoints
            .iter()
            .find(|e| e.protocol == EndpointProtocol::Openai)
    }
}

// ---------------------------------------------------------------------------
// Service (4.3)
// ---------------------------------------------------------------------------

/// Image booted when a manifest names no base: the latest Ubuntu LTS in
/// the Scaleway marketplace (Ubuntu 26.04, verified 12 December 2026).
pub const DEFAULT_BASE_IMAGE: &str = "ubuntu_resolute";

/// At most one of the three. With none, [`DEFAULT_BASE_IMAGE`] is used.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceBase {
    /// Image label, e.g. `ubuntu_noble`. The only base that allows zone
    /// fallback (design section 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotId>,
    /// Provider ID of a catalog artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// Root volume size in GB for an image base. `None` keeps the image
    /// default. Not allowed with a snapshot or artifact base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceBaseSource {
    Image(String),
    Snapshot(SnapshotId),
    Artifact(String),
}

impl ServiceBase {
    pub fn source(&self) -> Option<ServiceBaseSource> {
        match (&self.image, &self.snapshot, &self.artifact) {
            (Some(i), None, None) => Some(ServiceBaseSource::Image(i.clone())),
            (None, Some(s), None) => Some(ServiceBaseSource::Snapshot(s.clone())),
            (None, None, Some(a)) => Some(ServiceBaseSource::Artifact(a.clone())),
            (None, None, None) => Some(ServiceBaseSource::Image(DEFAULT_BASE_IMAGE.to_owned())),
            _ => None,
        }
    }
}

fn default_ssh_port() -> u16 {
    22
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSsh {
    pub user: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    /// Path of the private key, or a reference. Never the key itself.
    pub key_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_host_key: Option<String>,
}

impl ServiceSsh {
    pub fn to_ssh_spec(&self) -> SshSpec {
        SshSpec {
            user: self.user.clone(),
            port: self.port,
            key_ref: self.key_ref.clone(),
            pinned_host_key: self.pinned_host_key.clone(),
        }
    }
}

/// `stop` keeps server, volume and IP (volume and IP still bill).
/// `release` snapshots, then deletes the runtime (only the snapshot bills).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspendMode {
    #[default]
    Stop,
    Release,
}

impl SuspendMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Release => "release",
        }
    }
}

fn default_max_instances() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicePolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runtime_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// Default lease of an instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_secs: Option<u64>,
    #[serde(default)]
    pub suspend_mode: SuspendMode,
    /// Reuse a compatible Ready instance instead of deploying another.
    #[serde(default)]
    pub reuse: bool,
    #[serde(default = "default_max_instances")]
    pub max_instances: u32,
}

impl Default for ServicePolicy {
    fn default() -> Self {
        Self {
            max_runtime_secs: None,
            idle_timeout_secs: None,
            lease_secs: None,
            suspend_mode: SuspendMode::Stop,
            reuse: false,
            max_instances: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceBudget {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "manifest_money::option::deserialize"
    )]
    pub max_hourly_price: Option<Money>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "manifest_money::option::deserialize"
    )]
    pub max_cost_per_deployment: Option<Money>,
}

/// Chat settings for an `openai` endpoint of the application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceChat {
    /// Endpoint name. Default: the application's first `openai` endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_ref: Option<String>,
    #[serde(default)]
    pub allow_plain_http: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceDef {
    pub schema: String,
    pub name: String,
    pub version: Version,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Reference to a hardware profile. Exclusive with `candidates`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<CatalogRef>,
    /// Inline hardware fallback list. Exclusive with `hardware`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<CatalogCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application: Option<CatalogRef>,
    /// Local profile alias. Default: the configured default profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileName>,
    /// Omitted: boots [`DEFAULT_BASE_IMAGE`].
    #[serde(default)]
    pub base: ServiceBase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<ServiceSsh>,
    #[serde(default)]
    pub policy: ServicePolicy,
    #[serde(default)]
    pub budget: ServiceBudget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ServiceChat>,
}

impl ServiceDef {
    pub fn validate(&self) -> Result<(), CatalogError> {
        validate_header(
            &self.schema,
            &self.name,
            &self.description,
            &self.tags,
            EntityKind::Service,
        )?;
        let ctx = Ctx::new(EntityKind::Service, &self.name);
        match (&self.hardware, self.candidates.is_empty()) {
            (Some(_), false) => {
                return ctx.fail(
                    "hardware",
                    "set either a hardware reference or inline candidates, not both",
                );
            }
            (None, true) => {
                return ctx.fail(
                    "hardware",
                    "a hardware reference or inline [[candidates]] is required",
                );
            }
            (None, false) => validate_candidates(&ctx, &self.candidates)?,
            (Some(_), true) => {}
        }
        let Some(base) = self.base.source() else {
            return ctx.fail(
                "base",
                "at most one of image, snapshot and artifact may be given",
            );
        };
        if let Some(gb) = self.base.disk_gb {
            if !matches!(base, ServiceBaseSource::Image(_)) {
                return ctx.fail(
                    "base.disk_gb",
                    "only an image base can be sized; a snapshot or artifact keeps its own size",
                );
            }
            if !(10..=10_000).contains(&gb) {
                return ctx.fail("base.disk_gb", "must be from 10 to 10000 GB");
            }
        }
        match &base {
            ServiceBaseSource::Image(label) => {
                let ok = !label.is_empty()
                    && label.len() <= 128
                    && label
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
                if !ok {
                    return ctx.fail("base.image", "is not a valid image label");
                }
            }
            ServiceBaseSource::Artifact(id) => {
                let ok = !id.is_empty()
                    && id.len() <= 128
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'));
                if !ok {
                    return ctx.fail("base.artifact", "is not a valid artifact id");
                }
            }
            ServiceBaseSource::Snapshot(_) => {}
        }
        // A snapshot or volume base is zonal and is never substituted
        // (INV-7 as amended by design section 2).
        if !matches!(base, ServiceBaseSource::Image(_))
            && self.candidates.iter().any(|c| c.zone.is_some())
        {
            return ctx.fail(
                "candidates.zone",
                "zones may be listed only when the service boots from an image label",
            );
        }
        if let Some(ssh) = &self.ssh {
            let user_ok = !ssh.user.is_empty()
                && ssh.user.len() <= 32
                && ssh
                    .user
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                && !ssh.user.starts_with('-');
            if !user_ok {
                return ctx.fail("ssh.user", "is not a valid user name");
            }
            if ssh.port == 0 {
                return ctx.fail("ssh.port", "must not be 0");
            }
            if ssh.key_ref.trim().is_empty() || ssh.key_ref.chars().any(|c| c.is_control()) {
                return ctx.fail("ssh.key_ref", "must be a path or a reference");
            }
            if ssh.key_ref.contains("PRIVATE KEY") {
                return ctx.fail(
                    "ssh.key_ref",
                    "must be a path or a reference, never key material",
                );
            }
        }
        let p = &self.policy;
        if p.max_instances == 0 || p.max_instances > 1000 {
            return ctx.fail("policy.max_instances", "must be between 1 and 1000");
        }
        for (field, value) in [
            ("policy.max_runtime_secs", p.max_runtime_secs),
            ("policy.idle_timeout_secs", p.idle_timeout_secs),
            ("policy.lease_secs", p.lease_secs),
        ] {
            if value == Some(0) {
                return ctx.fail(field, "must be positive when set");
            }
        }
        if let (Some(a), Some(b)) = (
            &self.budget.max_hourly_price,
            &self.budget.max_cost_per_deployment,
        ) && a.currency != b.currency
        {
            return ctx.fail("budget", "the two limits use different currencies");
        }
        if let Some(chat) = &self.chat {
            if chat.model.trim().is_empty() {
                return ctx.fail("chat.model", "must not be empty");
            }
            if let Some(reference) = &chat.api_key_ref
                && !is_secret_reference(reference)
            {
                return ctx.fail(
                    "chat.api_key_ref",
                    "must be a reference (keyring:<service>/<account> or file:<key>), never a value",
                );
            }
            if chat.max_tokens == Some(0) {
                return ctx.fail("chat.max_tokens", "must be positive when set");
            }
            if let Some(endpoint) = &chat.endpoint
                && !is_item_name(endpoint)
            {
                return ctx.fail("chat.endpoint", "is not a valid endpoint name");
            }
        }
        Ok(())
    }

    pub fn key(&self) -> String {
        entity_key(&self.name, &self.version)
    }

    /// Name of the environment a service compiles to (design section 4.3).
    pub fn environment_name(&self) -> String {
        format!("svc-{}", self.name)
    }
}

// ---------------------------------------------------------------------------
// One manifest of any kind
// ---------------------------------------------------------------------------

/// One manifest. `kind` selects the entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Manifest {
    Hardware(HardwareProfile),
    Application(ApplicationDef),
    Service(ServiceDef),
    Budget(BudgetPolicy),
}

impl Manifest {
    pub fn kind(&self) -> EntityKind {
        match self {
            Self::Hardware(_) => EntityKind::Hardware,
            Self::Application(_) => EntityKind::Application,
            Self::Service(_) => EntityKind::Service,
            Self::Budget(_) => EntityKind::Budget,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Hardware(e) => &e.name,
            Self::Application(e) => &e.name,
            Self::Service(e) => &e.name,
            Self::Budget(e) => &e.name,
        }
    }

    pub fn version(&self) -> &Version {
        match self {
            Self::Hardware(e) => &e.version,
            Self::Application(e) => &e.version,
            Self::Service(e) => &e.version,
            Self::Budget(e) => &e.version,
        }
    }

    pub fn description(&self) -> &str {
        match self {
            Self::Hardware(e) => &e.description,
            Self::Application(e) => &e.description,
            Self::Service(e) => &e.description,
            Self::Budget(e) => &e.description,
        }
    }

    pub fn tags(&self) -> &[String] {
        match self {
            Self::Hardware(e) => &e.tags,
            Self::Application(e) => &e.tags,
            Self::Service(e) => &e.tags,
            Self::Budget(e) => &e.tags,
        }
    }

    /// Storage key: `name@version`, or the scope string for a budget.
    pub fn key(&self) -> String {
        match self {
            Self::Hardware(e) => e.key(),
            Self::Application(e) => e.key(),
            Self::Service(e) => e.key(),
            Self::Budget(e) => e.scope.to_string(),
        }
    }

    pub fn validate(&self) -> Result<(), CatalogError> {
        match self {
            Self::Hardware(e) => e.validate(),
            Self::Application(e) => e.validate(),
            Self::Service(e) => e.validate(),
            Self::Budget(e) => e.validate(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    fn hardware() -> serde_json::Value {
        json!({
            "schema": "scaleway-client/v1",
            "kind": "hardware",
            "name": "gpu-l4",
            "version": "1.0.0",
            "description": "One L4",
            "tags": ["gpu", "inference"],
            "requirements": {"min_vcpus": 8, "min_memory_gb": 48, "min_gpus": 1, "gpu_model": "L4", "min_disk_gb": 50},
            "candidates": [
                {"type": "L4-1-24G", "zone": "fr-par-2", "note": ""},
                {"type": "L40S-1-48G"}
            ],
            "max_hourly_price": {"amount": "1.50", "currency": "EUR"}
        })
    }

    fn application() -> serde_json::Value {
        json!({
            "schema": "scaleway-client/v1",
            "kind": "application",
            "name": "demo",
            "version": "1.0.0",
            "install": {
                "recipe": {"name": "inference-snap", "version": "1", "params": {"snap": "gemma3"}},
                "packages": ["nginx"],
                "snaps": [{"name": "hello", "channel": "latest/stable", "classic": false}],
                "files": [{"source": "./app.conf", "dest": "/etc/app/app.conf", "mode": "0644"}],
                "containers": [{
                    "name": "web", "image": "docker.io/library/nginx:1.27", "ports": ["8080:80"],
                    "env": {"KEY": "value"}, "args": [], "gpus": false, "restart": "unless-stopped"
                }],
                "steps": [{"name": "configure", "run": "set -e\necho configured > /opt/marker", "sudo": true, "timeout_secs": 600}]
            },
            "env": {"MODE": "production"},
            "secret_env": {"API_TOKEN": "file:app_token"},
            "start": {"run": "systemctl start app"},
            "stop": {"run": "systemctl stop app"},
            "health": [{"name": "http", "kind": "http", "port": 8080, "path": "/healthz", "expect_status": 200, "retries": 30, "interval_secs": 5}],
            "endpoints": [{"name": "api", "scheme": "http", "port": 8080, "base_path": "/", "protocol": "http"}],
            "idle": {"probe": "test 1 -lt 5"},
            "capture": {"supported": true, "prepare": "sync"}
        })
    }

    fn service() -> serde_json::Value {
        json!({
            "schema": "scaleway-client/v1",
            "kind": "service",
            "name": "nemotron-chat",
            "version": "1.0.0",
            "hardware": "gpu-l4",
            "application": "nemotron",
            "profile": "default",
            "base": {"image": "ubuntu_noble"},
            "ssh": {"user": "root", "key_ref": "/home/me/.ssh/id_ed25519"},
            "policy": {
                "max_runtime_secs": 28800, "idle_timeout_secs": 1800, "lease_secs": 14400,
                "suspend_mode": "stop", "reuse": true, "max_instances": 1
            },
            "budget": {
                "max_hourly_price": {"amount": "1.50", "currency": "EUR"},
                "max_cost_per_deployment": {"amount": "10.00", "currency": "EUR"}
            },
            "chat": {"model": "nemotron-3-nano", "api_key_ref": "file:nemotron_api_key", "allow_plain_http": true}
        })
    }

    fn app(value: serde_json::Value) -> ApplicationDef {
        match serde_json::from_value::<Manifest>(value).unwrap() {
            Manifest::Application(a) => a,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn svc(value: serde_json::Value) -> ServiceDef {
        match serde_json::from_value::<Manifest>(value).unwrap() {
            Manifest::Service(s) => s,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn names_follow_the_contract_pattern() {
        for ok in ["a", "gpu-l4", "0day", &"a".repeat(63)] {
            validate_name(ok).unwrap();
        }
        for bad in ["", "-a", "A", "a_b", "a.b", "a b", &"a".repeat(64)] {
            assert_eq!(validate_name(bad), Err(CatalogError::Name(bad.to_owned())));
        }
    }

    #[test]
    fn versions_parse_and_order_numerically() {
        assert_eq!(v("1.2.0").to_string(), "1.2.0");
        assert!(v("1.10.0") > v("1.9.3"));
        assert!(v("2") > v("1.99.99"));
        assert!(v("1.2") < v("1.2.0"));
        assert!(v("10.0.0") > v("9.0.0"));
        let mut all = [v("1.0.10"), v("1.0.2"), v("0.9"), v("1.0.9")];
        all.sort();
        assert_eq!(
            all.iter().map(Version::to_string).collect::<Vec<_>>(),
            ["0.9", "1.0.2", "1.0.9", "1.0.10"]
        );
        for bad in [
            "",
            "1.",
            ".1",
            "1..2",
            "v1",
            "1.0-rc1",
            "1.2.3.4.5.6.7",
            "-1",
            "1234567890",
        ] {
            assert!(Version::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn references_parse_with_and_without_a_version() {
        let plain = CatalogRef::parse("gpu-l4").unwrap();
        assert_eq!(plain.name, "gpu-l4");
        assert_eq!(plain.version, None);
        assert_eq!(plain.key(), None);
        let exact = CatalogRef::parse("gpu-l4@1.2.0").unwrap();
        assert_eq!(exact.version, Some(v("1.2.0")));
        assert_eq!(exact.key().unwrap(), "gpu-l4@1.2.0");
        assert_eq!(exact.to_string(), "gpu-l4@1.2.0");
        for bad in ["", "@1", "a@", "a@x", "A@1", "a@1@2", "a b"] {
            assert!(CatalogRef::parse(bad).is_err(), "{bad}");
        }
        let json = serde_json::to_string(&exact).unwrap();
        assert_eq!(json, "\"gpu-l4@1.2.0\"");
        assert_eq!(serde_json::from_str::<CatalogRef>(&json).unwrap(), exact);
        assert!(serde_json::from_str::<CatalogRef>("\"Bad\"").is_err());
    }

    #[test]
    fn entity_kinds_round_trip() {
        for kind in EntityKind::ALL {
            assert_eq!(EntityKind::parse(kind.as_str()).unwrap(), kind);
        }
        assert!(matches!(
            EntityKind::parse("server"),
            Err(CatalogError::Kind(_))
        ));
        assert_eq!(EntityKind::Service.document_kind(), Some("catalog.service"));
        assert_eq!(EntityKind::Artifact.document_kind(), None);
    }

    #[test]
    fn hardware_manifest_parses_and_validates() {
        let m: Manifest = serde_json::from_value(hardware()).unwrap();
        m.validate().unwrap();
        assert_eq!(m.kind(), EntityKind::Hardware);
        assert_eq!(m.key(), "gpu-l4@1.0.0");
        let Manifest::Hardware(h) = m else {
            panic!("hardware expected")
        };
        assert_eq!(h.candidates[0].commercial_type.as_str(), "L4-1-24G");
        assert_eq!(h.candidates[0].zone.as_ref().unwrap().as_str(), "fr-par-2");
        assert_eq!(h.candidates[1].zone, None);
        let price = h.max_hourly_price.clone().unwrap();
        assert_eq!(price.amount, Decimal::new(150, 2));
        assert_eq!(price.tax, TaxTreatment::Excluded);
        // The stored form reads back unchanged.
        let stored = serde_json::to_string(&h).unwrap();
        assert_eq!(serde_json::from_str::<HardwareProfile>(&stored).unwrap(), h);
    }

    #[test]
    fn hardware_validation_reports_precise_errors() {
        let mut bad = hardware();
        bad["candidates"] = json!([]);
        let m: Manifest = serde_json::from_value(bad).unwrap();
        let err = m.validate().unwrap_err().to_string();
        assert!(
            err.contains("hardware gpu-l4: candidates: at least one"),
            "{err}"
        );

        let mut bad = hardware();
        bad["candidates"] = json!([{"type": "L4-1-24G"}, {"type": "L4-1-24G"}]);
        let m: Manifest = serde_json::from_value(bad).unwrap();
        assert!(
            m.validate()
                .unwrap_err()
                .to_string()
                .contains("listed twice")
        );

        // The same type in two zones is a legitimate zone fallback.
        let mut ok = hardware();
        ok["candidates"] = json!([{"type": "L4-1-24G", "zone": "fr-par-1"}, {"type": "L4-1-24G", "zone": "fr-par-2"}]);
        serde_json::from_value::<Manifest>(ok)
            .unwrap()
            .validate()
            .unwrap();

        let mut bad = hardware();
        bad["schema"] = json!("scaleway-client/v2");
        let m: Manifest = serde_json::from_value(bad).unwrap();
        assert!(matches!(m.validate(), Err(CatalogError::Schema(_))));

        let mut bad = hardware();
        bad["name"] = json!("GPU");
        let m: Manifest = serde_json::from_value(bad).unwrap();
        assert!(matches!(m.validate(), Err(CatalogError::Name(_))));

        let mut bad = hardware();
        bad["tags"] = json!(["gpu", "gpu"]);
        let m: Manifest = serde_json::from_value(bad).unwrap();
        assert!(
            m.validate()
                .unwrap_err()
                .to_string()
                .contains("listed twice")
        );
    }

    #[test]
    fn unknown_keys_and_bad_values_are_rejected_at_parse_time() {
        let mut bad = hardware();
        bad["surprise"] = json!(1);
        assert!(serde_json::from_value::<Manifest>(bad).is_err());
        let mut bad = hardware();
        bad["candidates"][0]["price"] = json!(1);
        assert!(serde_json::from_value::<Manifest>(bad).is_err());
        let mut bad = hardware();
        bad["version"] = json!("one");
        assert!(serde_json::from_value::<Manifest>(bad).is_err());
        let mut bad = hardware();
        bad["max_hourly_price"] = json!({"amount": "-1", "currency": "EUR"});
        assert!(serde_json::from_value::<Manifest>(bad).is_err());
        let mut bad = hardware();
        bad["max_hourly_price"] = json!({"amount": "1", "currency": "euro"});
        assert!(serde_json::from_value::<Manifest>(bad).is_err());
        let mut bad = hardware();
        bad["kind"] = json!("server");
        assert!(serde_json::from_value::<Manifest>(bad).is_err());
        let mut bad = application();
        bad["install"]["steps"][0]["shell"] = json!("zsh");
        assert!(serde_json::from_value::<Manifest>(bad).is_err());
        let mut bad = service();
        bad["policy"]["suspend_mode"] = json!("hibernate");
        assert!(serde_json::from_value::<Manifest>(bad).is_err());
    }

    #[test]
    fn money_accepts_numbers_and_an_explicit_tax() {
        let mut m = hardware();
        m["max_hourly_price"] = json!({"amount": 1.5, "currency": "EUR", "tax": "included"});
        let Manifest::Hardware(h) = serde_json::from_value(m).unwrap() else {
            panic!("hardware expected")
        };
        let price = h.max_hourly_price.unwrap();
        assert_eq!(price.amount, Decimal::new(15, 1));
        assert_eq!(price.tax, TaxTreatment::Included);
    }

    #[test]
    fn application_manifest_of_the_contract_parses_and_validates() {
        let a = app(application());
        a.validate().unwrap();
        assert_eq!(a.key(), "demo@1.0.0");
        assert!(a.has_unresolved_files());
        let recipe = a.install.recipe.as_ref().unwrap().to_installer_ref();
        assert_eq!(recipe.recipe, "inference-snap");
        assert_eq!(recipe.params["snap"], "gemma3");
        assert_eq!(a.health[0].kind, HealthKind::Http);
        assert_eq!(a.endpoints[0].to_endpoint_def().port, 8080);
        assert_eq!(a.chat_endpoint(), None);
        assert!(a.start.as_ref().unwrap().sudo);
        let stored = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<ApplicationDef>(&stored).unwrap(), a);
    }

    #[test]
    fn application_defaults_are_filled() {
        let a = app(json!({
            "schema": "scaleway-client/v1", "kind": "application", "name": "tiny", "version": "1",
            "install": {"steps": [{"name": "one", "run": "true"}]},
            "health": [{"name": "up", "kind": "tcp", "port": 22}],
            "endpoints": [{"name": "chat", "scheme": "https", "port": 443, "protocol": "openai"}]
        }));
        a.validate().unwrap();
        assert!(!a.has_unresolved_files());
        assert_eq!(a.install.steps[0].timeout_secs, 600);
        assert!(!a.install.steps[0].sudo);
        assert_eq!(a.health[0].retries, 30);
        assert_eq!(a.health[0].interval_secs, 5);
        assert_eq!(a.endpoints[0].base_path, "/");
        assert_eq!(a.chat_endpoint().unwrap().name, "chat");
    }

    fn app_error(edit: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut value = application();
        edit(&mut value);
        app(value).validate().unwrap_err().to_string()
    }

    #[test]
    fn application_validation_covers_every_section() {
        let e = app_error(|a| a["install"]["packages"] = json!(["nginx; rm -rf /"]));
        assert!(e.contains("install.packages"), "{e}");
        let e = app_error(|a| a["install"]["snaps"][0]["channel"] = json!("--edge"));
        assert!(e.contains("install.snaps.channel"), "{e}");
        let e = app_error(|a| a["install"]["files"][0]["dest"] = json!("etc/app.conf"));
        assert!(e.contains("install.files.dest"), "{e}");
        let e = app_error(|a| a["install"]["files"][0]["dest"] = json!("/etc/../root/x"));
        assert!(e.contains("install.files.dest"), "{e}");
        let e = app_error(|a| a["install"]["files"][0]["mode"] = json!("rw-r--r--"));
        assert!(e.contains("install.files.mode"), "{e}");
        let e = app_error(|a| {
            a["install"]["files"][0]
                .as_object_mut()
                .unwrap()
                .remove("source");
        });
        assert!(e.contains("needs source or content"), "{e}");
        let e = app_error(|a| a["install"]["containers"][0]["image"] = json!("--privileged"));
        assert!(e.contains("install.containers.image"), "{e}");
        let e = app_error(|a| a["install"]["containers"][0]["ports"] = json!(["80"]));
        assert!(e.contains("install.containers.ports"), "{e}");
        let e = app_error(|a| a["install"]["containers"][0]["restart"] = json!("sometimes"));
        assert!(e.contains("install.containers.restart"), "{e}");
        let e = app_error(|a| a["install"]["steps"][0]["script"] = json!("./x.sh"));
        assert!(e.contains("both run and script"), "{e}");
        let e = app_error(|a| {
            a["install"]["steps"][0]
                .as_object_mut()
                .unwrap()
                .remove("run");
        });
        assert!(e.contains("needs run or script"), "{e}");
        let e = app_error(|a| a["install"]["steps"][0]["timeout_secs"] = json!(0));
        assert!(e.contains("timeout_secs"), "{e}");
        let e = app_error(|a| {
            let step = a["install"]["steps"][0].clone();
            a["install"]["steps"].as_array_mut().unwrap().push(step);
        });
        assert!(e.contains("used twice"), "{e}");
        let e = app_error(|a| a["env"] = json!({"1BAD": "x"}));
        assert!(e.contains("env"), "{e}");
        let e = app_error(|a| a["start"]["run"] = json!("  "));
        assert!(e.contains("start.run"), "{e}");
        let e = app_error(|a| a["health"][0]["port"] = json!(0));
        assert!(e.contains("health.http"), "{e}");
        let e = app_error(|a| a["health"][0]["path"] = json!("healthz"));
        assert!(e.contains("path must start"), "{e}");
        let e = app_error(|a| a["health"][0]["retries"] = json!(0));
        assert!(e.contains("retries"), "{e}");
        let e = app_error(|a| a["health"] = json!([{"name": "c", "kind": "command"}]));
        assert!(e.contains("needs run"), "{e}");
        let e = app_error(|a| {
            a["health"] = json!([{"name": "t", "kind": "tcp", "port": 22, "path": "/"}])
        });
        assert!(e.contains("only a port"), "{e}");
        let e = app_error(|a| a["endpoints"][0]["port"] = json!(0));
        assert!(e.contains("endpoints.api"), "{e}");
        let e = app_error(|a| a["idle"]["probe"] = json!(""));
        assert!(e.contains("idle.probe"), "{e}");
        let e = app_error(|a| a["install"]["recipe"]["name"] = json!("../x"));
        assert!(e.contains("install.recipe.name"), "{e}");
    }

    #[test]
    fn inv_5_secret_env_takes_references_only() {
        let e = app_error(|a| a["secret_env"] = json!({"API_TOKEN": "tok-plain-value"}));
        assert!(e.contains("never a value"), "{e}");
        // The refused value is not echoed.
        assert!(!e.contains("tok-plain-value"), "{e}");
        let e = app_error(|a| a["secret_env"] = json!({"MODE": "file:x"}));
        assert!(e.contains("also set in env"), "{e}");
        assert!(is_secret_reference("keyring:scaleway-client/pro-token"));
        assert!(is_secret_reference("file:app_token"));
        assert!(!is_secret_reference("file:"));
        assert!(!is_secret_reference("env:TOKEN"));
    }

    #[test]
    fn oversized_scripts_are_refused() {
        let e = app_error(|a| {
            a["install"]["steps"][0]["run"] = json!("x".repeat(MAX_EMBEDDED_BYTES + 1));
        });
        assert!(e.contains("larger than 1 MiB"), "{e}");
    }

    #[test]
    fn service_manifest_of_the_contract_parses_and_validates() {
        let s = svc(service());
        s.validate().unwrap();
        assert_eq!(s.key(), "nemotron-chat@1.0.0");
        assert_eq!(s.environment_name(), "svc-nemotron-chat");
        assert_eq!(s.hardware.as_ref().unwrap().name, "gpu-l4");
        assert_eq!(
            s.base.source(),
            Some(ServiceBaseSource::Image("ubuntu_noble".into()))
        );
        assert_eq!(s.ssh.as_ref().unwrap().to_ssh_spec().port, 22);
        assert_eq!(s.policy.suspend_mode, SuspendMode::Stop);
        assert!(s.policy.reuse);
        assert_eq!(s.policy.lease_secs, Some(14_400));
        assert_eq!(
            s.budget.max_cost_per_deployment.as_ref().unwrap().amount,
            Decimal::new(1000, 2)
        );
        let stored = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<ServiceDef>(&stored).unwrap(), s);
    }

    #[test]
    fn service_policy_defaults() {
        let mut value = service();
        value.as_object_mut().unwrap().remove("policy");
        let s = svc(value);
        assert_eq!(s.policy, ServicePolicy::default());
        assert_eq!(s.policy.max_instances, 1);
        assert!(!s.policy.reuse);
    }

    fn svc_error(edit: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut value = service();
        edit(&mut value);
        svc(value).validate().unwrap_err().to_string()
    }

    #[test]
    fn service_validation_reports_precise_errors() {
        let e = svc_error(|s| s["candidates"] = json!([{"type": "L4-1-24G"}]));
        assert!(e.contains("not both"), "{e}");
        let e = svc_error(|s| {
            s.as_object_mut().unwrap().remove("hardware");
        });
        assert!(e.contains("is required"), "{e}");
        // No base at all is the default image, not an error.
        let mut defaulted = service();
        defaulted["base"] = json!({});
        let parsed = svc(defaulted);
        parsed.validate().unwrap();
        let mut omitted = service();
        omitted.as_object_mut().unwrap().remove("base");
        assert_eq!(svc(omitted).base, parsed.base);
        assert_eq!(
            parsed.base.source(),
            Some(ServiceBaseSource::Image(DEFAULT_BASE_IMAGE.into()))
        );
        let e = svc_error(|s| s["base"] = json!({"image": "a", "artifact": "b"}));
        assert!(
            e.contains("at most one of image, snapshot and artifact"),
            "{e}"
        );
        let e = svc_error(|s| s["base"] = json!({"image": "ubuntu_noble", "snapshot": "snap-1"}));
        assert!(e.contains("at most one"), "{e}");
        let e = svc_error(|s| s["base"] = json!({"image": "ubuntu noble"}));
        assert!(e.contains("base.image"), "{e}");
        let e = svc_error(|s| s["ssh"]["user"] = json!("-oProxyCommand=x"));
        assert!(e.contains("ssh.user"), "{e}");
        let e = svc_error(|s| {
            s["ssh"]["key_ref"] = json!("-----BEGIN OPENSSH PRIVATE KEY-----");
        });
        assert!(e.contains("never key material"), "{e}");
        let e = svc_error(|s| s["policy"]["max_instances"] = json!(0));
        assert!(e.contains("policy.max_instances"), "{e}");
        let e = svc_error(|s| s["policy"]["lease_secs"] = json!(0));
        assert!(e.contains("policy.lease_secs"), "{e}");
        let e = svc_error(|s| {
            s["budget"]["max_cost_per_deployment"] = json!({"amount": "10", "currency": "USD"});
        });
        assert!(e.contains("different currencies"), "{e}");
        let e = svc_error(|s| s["chat"]["model"] = json!(" "));
        assert!(e.contains("chat.model"), "{e}");
        let e = svc_error(|s| s["chat"]["api_key_ref"] = json!("sk-plain"));
        assert!(e.contains("never a value"), "{e}");
        assert!(!e.contains("sk-plain"), "{e}");
    }

    #[test]
    fn inv_7_zones_are_listed_only_with_an_image_base() {
        let inline = |base: serde_json::Value| {
            let mut value = service();
            value.as_object_mut().unwrap().remove("hardware");
            value["candidates"] = json!([
                {"type": "L4-1-24G", "zone": "fr-par-1"},
                {"type": "L4-1-24G", "zone": "fr-par-2"}
            ]);
            value["base"] = base;
            svc(value).validate()
        };
        inline(json!({"image": "ubuntu_noble"})).unwrap();
        let err = inline(json!({"snapshot": "snap-1"}))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("only when the service boots from an image"),
            "{err}"
        );
        let err = inline(json!({"artifact": "snap-1"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("candidates.zone"), "{err}");
    }

    #[test]
    fn manifest_serializes_with_its_kind() {
        let m: Manifest = serde_json::from_value(service()).unwrap();
        let value = serde_json::to_value(&m).unwrap();
        assert_eq!(value["kind"], "service");
        assert_eq!(serde_json::from_value::<Manifest>(value).unwrap(), m);
        assert_eq!(m.name(), "nemotron-chat");
        assert_eq!(m.version(), &v("1.0.0"));
    }
}
