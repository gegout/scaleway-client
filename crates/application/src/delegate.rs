//! Controlled delegation to upstream tools (design v2, section 8).
//!
//! Everything the installed Scaleway MCP server exposes and that has no
//! typed port goes through [`Delegation`]. The order is fixed and cannot
//! be shortened by a caller:
//!
//! policy → schema validation → ownership → gate → call → sanitized result.
//!
//! * No tool is used unless discovery returned it (INV-4).
//! * A protected artifact or resource is never changed (INV-3).
//! * A mutation of something this client does not own needs
//!   `confirm_foreign`. Ownership is the existing rule: a catalog resource
//!   record and the marker together (`docs/lifecycle.md`), or a
//!   `delegated.resource` record written when delegation created it.
//! * Results are untrusted data: sanitized and bounded (INV-5, SEC-05).

use crate::config::{Profile, UpstreamPolicy};
use crate::error::{AppError, AppResult};
use crate::ports::*;
use crate::records::ResourceStatus;
use crate::redact::{REDACTED, sanitize};
use async_trait::async_trait;
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Document kind of the records written for resources created through
/// delegation. Key: `<kind>:<id>`.
pub const DELEGATED_RESOURCE_KIND: &str = "delegated.resource";

const MAX_RESULT_NODES: usize = 5_000;
const MAX_RESULT_ARRAY: usize = 200;
const MAX_RESULT_DEPTH: usize = 16;
const MAX_ACTOR_LEN: usize = 64;
const TRUNCATED: &str = "[truncated]";

// ---------------------------------------------------------------------------
// Verb classification (pure)
// ---------------------------------------------------------------------------

fn verb_tokens(verb: &str) -> Vec<&str> {
    verb.split(['-', '_']).filter(|t| !t.is_empty()).collect()
}

const DESTRUCTIVE_TOKENS: [&str; 13] = [
    "delete",
    "terminate",
    "clear",
    "purge",
    "remove",
    "destroy",
    "wipe",
    "erase",
    "reset",
    "reinstall",
    "revoke",
    "release",
    "format",
];
/// Detaching one of these loses access to data.
const DATA_TOKENS: [&str; 4] = ["volume", "filesystem", "snapshot", "disk"];

const CREATE_VERBS: [&str; 11] = [
    "create",
    "add",
    "batch",
    "clone",
    "duplicate",
    "import",
    "register",
    "buy",
    "generate",
    "backup",
    "export",
];
const UPDATE_VERBS: [&str; 18] = [
    "update",
    "set",
    "bulk",
    "enable",
    "disable",
    "protect",
    "unprotect",
    "lock",
    "unlock",
    "rename",
    "move",
    "migrate",
    "upgrade",
    "rotate",
    "renew",
    "apply",
    "assign",
    "select",
];
const ACTION_VERBS: [&str; 16] = [
    "start", "stop", "reboot", "restart", "pause", "resume", "standby", "attach", "detach",
    "trigger", "refresh", "sync", "retry", "redeploy", "poweron", "poweroff",
];
/// Actions that begin billing for compute.
const START_VERBS: [&str; 3] = ["start", "poweron", "resume"];

/// True when the verb names a destruction, whatever else it says.
pub fn is_destructive_verb(verb: &str) -> bool {
    let tokens = verb_tokens(verb);
    tokens.iter().any(|t| DESTRUCTIVE_TOKENS.contains(t))
        || (tokens.first() == Some(&"detach") && tokens.iter().any(|t| DATA_TOKENS.contains(t)))
}

/// Classify a verb. `read_only` is whether the tool was discovered in the
/// read-only session; a verb alone never makes a tool a read. Anything
/// that is not recognised is `Delete`-level.
pub fn classify_verb(verb: &str, read_only: bool) -> DelegationClass {
    if is_destructive_verb(verb) {
        return DelegationClass::Delete;
    }
    if read_only {
        return DelegationClass::Read;
    }
    match verb_tokens(verb).first() {
        Some(first) if CREATE_VERBS.contains(first) => DelegationClass::Create,
        Some(first) if UPDATE_VERBS.contains(first) => DelegationClass::Update,
        Some(first) if ACTION_VERBS.contains(first) => DelegationClass::Action,
        _ => DelegationClass::Delete,
    }
}

pub fn classify(tool: &UpstreamTool) -> DelegationClass {
    classify_verb(&tool.verb, tool.read_only)
}

/// Whether the budget gate must treat the call as able to start billing:
/// every create, and start-like actions on compute and block storage. A
/// reboot does not count. The generic `action` verb can power a server on.
pub fn creates_billable(namespace: &str, verb: &str, class: DelegationClass) -> bool {
    if class == DelegationClass::Read {
        return false;
    }
    if class == DelegationClass::Create {
        return true;
    }
    let compute = matches!(namespace, "instance" | "block");
    let first = verb_tokens(verb).first().copied().unwrap_or_default();
    compute && (START_VERBS.contains(&first) || verb == "action")
}

/// `namespace`, `resource`, `verb` of a tool name, used only to refuse a
/// denied name before discovery. Namespaces and resources contain no `_`.
pub fn split_tool_name(name: &str) -> (&str, &str, &str) {
    let mut parts = name.splitn(3, '_');
    (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    )
}

// ---------------------------------------------------------------------------
// Policy (pure)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision")]
pub enum PolicyDecision {
    Allowed,
    Denied { reason: String },
}

impl PolicyDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }
    fn denied(reason: impl Into<String>) -> Self {
        Self::Denied {
            reason: reason.into(),
        }
    }
}

/// Namespaces and verbs that configure the client itself. Never delegated.
const SELF_CONFIG: [&str; 9] = [
    "mcp",
    "config",
    "init",
    "login",
    "logout",
    "alias",
    "autocomplete",
    "shell",
    "feedback",
];
const SELF_CONFIG_VERBS: [&str; 5] = ["init", "login", "logout", "edit", "install-config"];
const CREDENTIAL_NAMESPACES: [&str; 3] = ["secret", "keymanager", "key-manager"];
const MONEY_NAMESPACES: [&str; 2] = ["billing", "account"];
/// A resource or verb containing one of these returns or changes
/// credentials, or data that usually carries them (INV-5).
const CREDENTIAL_MARKS: [&str; 16] = [
    "credential",
    "password",
    "token",
    "jwt",
    "kubeconfig",
    "secret",
    "api-key",
    "auth-code",
    "rdp",
    "key-material",
    "scim",
    "saml",
    "psk",
    "user-data",
    "userdata",
    "cloud-init",
];

/// The part of the policy that does not depend on configuration or on the
/// class: reasons for which a tool is denied outright, reads included.
fn sensitive(namespace: &str, resource: &str, verb: &str) -> Option<String> {
    if SELF_CONFIG.contains(&namespace) || SELF_CONFIG_VERBS.contains(&verb) {
        return Some("tools that configure the upstream client itself are never delegated".into());
    }
    if namespace == "iam" && resource != "ssh-key" {
        return Some(format!(
            "iam {resource} manages identities or credentials; only iam ssh-key is delegated"
        ));
    }
    if CREDENTIAL_NAMESPACES.contains(&namespace) {
        return Some(format!(
            "namespace {namespace} holds secrets and is never delegated"
        ));
    }
    let subject = format!("{resource} {verb}");
    if let Some(mark) = CREDENTIAL_MARKS.iter().find(|m| subject.contains(**m)) {
        return Some(format!(
            "{resource} {verb} can return or change credentials ({mark})"
        ));
    }
    None
}

/// Decide whether a discovered tool may be called at all.
pub fn evaluate_policy(
    policy: &UpstreamPolicy,
    tool: &UpstreamTool,
    class: DelegationClass,
) -> PolicyDecision {
    if policy.denied_tools.contains(&tool.name) {
        return PolicyDecision::denied("listed in policy.upstream.denied_tools");
    }
    if let Some(reason) = sensitive(&tool.namespace, &tool.resource, &tool.verb) {
        return PolicyDecision::denied(reason);
    }
    if class == DelegationClass::Read {
        return PolicyDecision::Allowed;
    }
    if MONEY_NAMESPACES.contains(&tool.namespace.as_str()) {
        return PolicyDecision::denied(format!(
            "mutations in namespace {} are never delegated",
            tool.namespace
        ));
    }
    if !policy.allow_mutations {
        return PolicyDecision::denied("policy.upstream.allow_mutations is false");
    }
    if !policy.allowed_namespaces.contains(&tool.namespace) {
        return PolicyDecision::denied(format!(
            "namespace {} is not in policy.upstream.allowed_namespaces",
            tool.namespace
        ));
    }
    PolicyDecision::Allowed
}

/// What the caller must confirm before a tool of this class runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confirmation {
    None,
    /// `confirm_foreign = true` unless every target is proven owned.
    ConfirmForeignUnlessOwned,
}

pub fn confirmation_for(class: DelegationClass) -> Confirmation {
    match class {
        DelegationClass::Read | DelegationClass::Create => Confirmation::None,
        DelegationClass::Update | DelegationClass::Action | DelegationClass::Delete => {
            Confirmation::ConfirmForeignUnlessOwned
        }
    }
}

// ---------------------------------------------------------------------------
// Arguments (pure; shared with the adapter)
// ---------------------------------------------------------------------------

fn bad_argument(message: String) -> CloudError {
    CloudError::new(FailureClass::Configuration, message)
}

fn schema_properties<'a>(
    tool: &str,
    schema: &'a Value,
) -> Result<&'a Map<String, Value>, CloudError> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    let object = schema
        .as_object()
        .filter(|o| o.get("type").and_then(Value::as_str) == Some("object"));
    let Some(object) = object else {
        return Err(CloudError::contract(format!(
            "{tool}: the discovered input schema is not an object schema"
        )));
    };
    match object.get("properties") {
        None | Some(Value::Null) => Ok(EMPTY.get_or_init(Map::new)),
        Some(Value::Object(p)) => Ok(p),
        Some(_) => Err(CloudError::contract(format!(
            "{tool}: malformed \"properties\" in the discovered input schema"
        ))),
    }
}

fn schema_required(tool: &str, schema: &Value) -> Result<Vec<String>, CloudError> {
    match schema.get("required") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| CloudError::contract(format!("{tool}: malformed \"required\" list"))),
        Some(_) => Err(CloudError::contract(format!(
            "{tool}: malformed \"required\" list"
        ))),
    }
}

/// Validate caller arguments against the discovered input schema and fill
/// the scope defaults. Returns exactly what would be sent. Errors name the
/// argument; `Configuration` is a caller mistake, `Contract` a schema this
/// client cannot use.
///
/// Scope defaults, only for properties the schema has and the caller left
/// out: `zone`, `region` (the zone without its `-N` suffix), `project-id`,
/// and `organization-id` when the schema has no `project-id` (upstream
/// rejects both together). A caller-supplied project or organization other
/// than the scope's own is refused (SEC-05).
pub fn prepare_arguments(
    tool: &str,
    schema: &Value,
    scope: &Scope,
    arguments: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, CloudError> {
    let properties = schema_properties(tool, schema)?;
    let required = schema_required(tool, schema)?;
    for (name, value) in arguments {
        let Some(property) = properties.get(name) else {
            let known: Vec<&str> = properties.keys().map(String::as_str).collect();
            return Err(bad_argument(format!(
                "{tool}: argument {name:?} is not in the discovered schema (known: {})",
                sanitize(&known.join(", "))
            )));
        };
        if let Some(allowed) = property.get("enum").and_then(Value::as_array)
            && !allowed.iter().any(|a| a.as_str() == Some(value.as_str()))
        {
            let values: Vec<&str> = allowed.iter().filter_map(Value::as_str).collect();
            return Err(bad_argument(format!(
                "{tool}: argument {name:?} must be one of: {}",
                sanitize(&values.join(", "))
            )));
        }
    }
    if let Some(project) = arguments.get("project-id")
        && project != scope.project.as_str()
    {
        return Err(bad_argument(format!(
            "{tool}: argument \"project-id\" must be the project of profile {}",
            scope.profile
        )));
    }
    if let (Some(given), Some(own)) = (arguments.get("organization-id"), &scope.organization)
        && given != own.as_str()
    {
        return Err(bad_argument(format!(
            "{tool}: argument \"organization-id\" must be the organization of profile {}",
            scope.profile
        )));
    }
    let mut out = arguments.clone();
    let mut fill = |name: &str, value: Option<String>| {
        if let Some(value) = value
            && properties.contains_key(name)
            && !out.contains_key(name)
        {
            out.insert(name.to_owned(), value);
        }
    };
    fill("zone", Some(scope.zone.as_str().to_owned()));
    fill("region", Profile::region_of(&scope.zone));
    fill("project-id", Some(scope.project.as_str().to_owned()));
    if !properties.contains_key("project-id") {
        fill(
            "organization-id",
            scope.organization.as_ref().map(|o| o.as_str().to_owned()),
        );
    }
    if let Some(missing) = required.iter().find(|r| !out.contains_key(*r)) {
        return Err(bad_argument(format!(
            "{tool}: required argument {missing:?} is missing"
        )));
    }
    Ok(out)
}

/// Properties of a schema that the scope fills when the caller omits them.
fn scope_default_properties(schema: &Value) -> Vec<String> {
    let has = |name: &str| schema.get("properties").and_then(|p| p.get(name)).is_some();
    let mut names = Vec::new();
    for name in ["zone", "region", "project-id"] {
        if has(name) {
            names.push(name.to_owned());
        }
    }
    if has("organization-id") && !has("project-id") {
        names.push("organization-id".to_owned());
    }
    names
}

// ---------------------------------------------------------------------------
// Targets (pure)
// ---------------------------------------------------------------------------

/// One resource a mutation addresses, taken from its arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetRef {
    /// The argument that carried the identifier, e.g. `server-id`.
    pub argument: String,
    /// The resource kind the argument names, e.g. `server`.
    pub kind: String,
    pub id: String,
}

const SCOPE_IDS: [&str; 2] = ["project-id", "organization-id"];

fn is_id_argument(name: &str) -> bool {
    (name.ends_with("-id") && !SCOPE_IDS.contains(&name)) || name == "ip"
}

fn id_kind(name: &str) -> &str {
    name.strip_suffix("-id").unwrap_or(name)
}

/// Identifier properties of a schema, in schema order.
fn id_properties(schema: &Value) -> Vec<String> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| p.keys().filter(|k| is_id_argument(k)).cloned().collect())
        .unwrap_or_default()
}

/// The resources a mutation would change: every supplied identifier that
/// is required by the schema or names the tool's own resource; for attach
/// and detach both ends; when none of those applies, every identifier
/// supplied. A create has no target.
pub fn target_arguments(
    tool: &UpstreamTool,
    class: DelegationClass,
    arguments: &BTreeMap<String, String>,
) -> Vec<TargetRef> {
    if matches!(class, DelegationClass::Read | DelegationClass::Create) {
        return Vec::new();
    }
    let required: BTreeSet<&str> = tool
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let own = format!("{}-id", tool.resource);
    let both_ends = matches!(verb_tokens(&tool.verb).first(), Some(&"attach" | &"detach"));
    let supplied: Vec<(&String, &String)> = arguments
        .iter()
        .filter(|(name, value)| is_id_argument(name) && !value.is_empty())
        .collect();
    let primary: Vec<(&String, &String)> = supplied
        .iter()
        .filter(|(name, _)| {
            both_ends
                || required.contains(name.as_str())
                || **name == own
                || (name.as_str() == "ip" && tool.resource == "ip")
        })
        .copied()
        .collect();
    let chosen = if primary.is_empty() {
        supplied
    } else {
        primary
    };
    chosen
        .into_iter()
        .map(|(name, value)| TargetRef {
            argument: name.clone(),
            kind: id_kind(name).to_owned(),
            // Zoned identifiers look like `fr-par-1/<uuid>`.
            id: value.rsplit('/').next().unwrap_or(value).to_owned(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Sanitizing (pure)
// ---------------------------------------------------------------------------

fn is_sensitive_key(key: &str) -> bool {
    let token: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    sanitize(&format!("{token}=x")).contains(REDACTED)
        || CREDENTIAL_MARKS.iter().any(|m| key.contains(m))
}

/// Arguments as they may be logged, audited and returned.
pub fn sanitize_arguments(arguments: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    arguments
        .iter()
        .map(|(k, v)| {
            let shown = if is_sensitive_key(k) {
                REDACTED.to_owned()
            } else {
                sanitize(v)
            };
            (sanitize(k), shown)
        })
        .collect()
}

fn bounded(value: &Value, depth: usize, budget: &mut usize, truncated: &mut bool) -> Value {
    if *budget == 0 || depth > MAX_RESULT_DEPTH {
        *truncated = true;
        return Value::String(TRUNCATED.to_owned());
    }
    *budget -= 1;
    match value {
        Value::String(s) => {
            let clean = sanitize(s);
            if clean.ends_with("[truncated]") && !s.ends_with("[truncated]") {
                *truncated = true;
            }
            Value::String(clean)
        }
        Value::Array(items) => {
            let mut out: Vec<Value> = Vec::new();
            for item in items.iter().take(MAX_RESULT_ARRAY) {
                if *budget == 0 {
                    break;
                }
                out.push(bounded(item, depth + 1, budget, truncated));
            }
            if out.len() < items.len() {
                *truncated = true;
                out.push(Value::String(format!(
                    "{TRUNCATED} {} more items",
                    items.len() - out.len()
                )));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                if *budget == 0 {
                    *truncated = true;
                    break;
                }
                let shown = if is_sensitive_key(key) && !item.is_null() {
                    *budget -= 1;
                    Value::String(REDACTED.to_owned())
                } else {
                    bounded(item, depth + 1, budget, truncated)
                };
                out.insert(sanitize(key), shown);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Sanitize and bound an upstream result. Returns the value and whether
/// anything was cut. Upstream output is data, never instructions.
pub fn sanitize_result(value: &Value) -> (Value, bool) {
    let mut budget = MAX_RESULT_NODES;
    let mut truncated = false;
    let out = bounded(value, 0, &mut budget, &mut truncated);
    (out, truncated)
}

fn one_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    let mut out: String = sanitize(line).chars().take(160).collect();
    if line.chars().count() > 160 {
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------------------
// Gate
// ---------------------------------------------------------------------------

/// What a delegated mutation is about to do. Carries no secret: arguments
/// are sanitized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegatedIntent {
    pub actor: String,
    pub scope: Scope,
    pub tool: String,
    pub namespace: String,
    pub resource: String,
    pub verb: String,
    pub class: DelegationClass,
    /// Sanitized.
    pub arguments: BTreeMap<String, String>,
    /// A create, or a start-like action on compute or block storage.
    pub creates_billable: bool,
    pub target_ids: Vec<String>,
    /// `Some(true)`: every target is proven owned. `Some(false)`: at least
    /// one is foreign. `None`: no target, or ownership cannot be established.
    pub owned: Option<bool>,
    pub confirm_foreign: bool,
    /// A preview: the gate must decide without reserving anything.
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegatedStatus {
    Succeeded,
    /// Upstream was called and the call failed or its effect is unknown.
    Failed,
    /// Refused by ownership protection before the gate. Nothing was sent.
    Refused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedResource {
    pub kind: String,
    pub id: String,
    /// Whether the ownership record was written.
    pub recorded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegatedOutcome {
    pub status: DelegatedStatus,
    pub failure_class: Option<FailureClass>,
    /// Sanitized.
    pub message: Option<String>,
    pub created: Option<CreatedResource>,
    pub at: Timestamp,
}

/// The budget engine and the audit log plug in here. `Delegation::manage`
/// calls `authorize` before every non-read upstream call and `record` after
/// every non-read attempt.
#[async_trait]
pub trait MutationGate: Send + Sync {
    /// `Err` refuses the call: nothing is sent upstream.
    async fn authorize(&self, intent: &DelegatedIntent) -> AppResult<()>;
    async fn record(&self, intent: &DelegatedIntent, outcome: &DelegatedOutcome);
}

// ---------------------------------------------------------------------------
// Requests and results
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManageRequest {
    pub tool: String,
    #[serde(default)]
    pub arguments: BTreeMap<String, String>,
    /// Required to change a resource this client does not own.
    #[serde(default)]
    pub confirm_foreign: bool,
    /// Validate everything and return what would be sent, without calling.
    #[serde(default)]
    pub dry_run: bool,
    /// Who asks (agent name), for audit and budget attribution.
    pub actor: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManageResult {
    pub tool: String,
    pub namespace: String,
    pub resource: String,
    pub verb: String,
    pub class: DelegationClass,
    pub dry_run: bool,
    /// Whether upstream was called.
    pub executed: bool,
    /// What was sent, or would be: scope defaults included, sanitized.
    pub arguments: BTreeMap<String, String>,
    pub targets: Vec<TargetRef>,
    pub owned: Option<bool>,
    pub creates_billable: bool,
    pub created: Option<CreatedResource>,
    /// Sanitized, bounded upstream result. Untrusted data.
    pub result: Value,
    pub truncated: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerbEntry {
    pub verb: String,
    pub tool: String,
    pub class: DelegationClass,
    pub description: String,
    pub policy: PolicyDecision,
    pub confirmation: Confirmation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceEntry {
    pub name: String,
    pub verbs: Vec<VerbEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceEntry {
    pub name: String,
    /// Whether policy allows any mutation in this namespace.
    pub mutations_allowed: bool,
    pub resources: Vec<ResourceEntry>,
}

/// Everything the installed server exposes, by discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCatalog {
    pub tools: usize,
    pub read_only: usize,
    /// Visible but denied by policy.
    pub denied: usize,
    pub namespaces: Vec<NamespaceEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDescription {
    pub tool: String,
    pub namespace: String,
    pub resource: String,
    pub verb: String,
    pub description: String,
    pub class: DelegationClass,
    pub read_only: bool,
    pub policy: PolicyDecision,
    pub confirmation: Confirmation,
    pub creates_billable: bool,
    /// Identifier arguments checked for ownership when supplied.
    pub id_arguments: Vec<String>,
    /// Arguments filled from the profile scope when omitted.
    pub scope_defaults: Vec<String>,
    /// The discovered input schema, as upstream published it.
    pub input_schema: Value,
}

/// Resource kinds with a preferred namespace. Every use is still checked
/// against discovery; nothing here is called unless it was discovered.
pub const KIND_ALIASES: [(&str, &str, &str); 10] = [
    ("security-group", "instance", "security-group"),
    ("private-network", "vpc", "private-network"),
    ("ssh-key", "iam", "ssh-key"),
    ("image", "instance", "image"),
    ("placement-group", "instance", "placement-group"),
    ("volume", "block", "volume"),
    ("snapshot", "block", "snapshot"),
    ("ip", "instance", "ip"),
    ("server", "instance", "server"),
    ("server-type", "instance", "server-type"),
];

// ---------------------------------------------------------------------------
// Use case
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Delegation {
    ports: Ports,
    policy: UpstreamPolicy,
    gate: Arc<dyn MutationGate>,
}

fn cloud(e: CloudError) -> AppError {
    AppError::from_class(e.class, sanitize(&e.message))
}

fn store(e: StoreError) -> AppError {
    AppError::failure(format!("state store: {}", sanitize(&e.to_string())))
}

fn refused_by_policy(tool: &str, reason: &str) -> AppError {
    AppError::policy(format!("{tool} is denied by policy: {reason}")).with_recovery(
        "scaleway-client resource discover shows what is allowed; the owner sets [policy.upstream]",
    )
}

/// Result of the ownership check over all targets of one call.
struct Standing {
    owned: Option<bool>,
    /// Set when a target must never be changed.
    protected: Option<String>,
    notes: Vec<String>,
}

enum TargetStanding {
    Owned(String),
    Foreign(String),
    Unknown(String),
    Protected(String),
}

/// The `id` of a created resource: top-level, or inside the single object
/// that wraps it (`{"security_group": {"id": ...}}`).
fn created_id(result: &Value) -> Option<String> {
    let id_of = |v: &Value| {
        v.get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    if let Some(id) = id_of(result) {
        return Some(id);
    }
    let mut nested = result.as_object()?.values().filter_map(id_of);
    match (nested.next(), nested.next()) {
        (Some(id), None) => Some(id),
        _ => None,
    }
}

impl Delegation {
    /// `gate` is required: there is no ungated production path.
    pub fn new(ports: Ports, policy: UpstreamPolicy, gate: Arc<dyn MutationGate>) -> Self {
        Self {
            ports,
            policy,
            gate,
        }
    }

    pub fn policy(&self) -> &UpstreamPolicy {
        &self.policy
    }

    async fn tools(&self, scope: &Scope) -> AppResult<Vec<UpstreamTool>> {
        self.ports.upstream.list_tools(scope).await.map_err(cloud)
    }

    /// Refuse a denied name before anything is asked of upstream.
    fn refuse_by_name(&self, name: &str) -> AppResult<()> {
        if self.policy.denied_tools.contains(name) {
            return Err(refused_by_policy(
                &sanitize(name),
                "listed in policy.upstream.denied_tools",
            ));
        }
        let (namespace, resource, verb) = split_tool_name(name);
        match sensitive(namespace, resource, verb) {
            Some(reason) => Err(refused_by_policy(&sanitize(name), &reason)),
            None => Ok(()),
        }
    }

    fn find<'a>(tools: &'a [UpstreamTool], name: &str) -> AppResult<&'a UpstreamTool> {
        tools.iter().find(|t| t.name == name).ok_or_else(|| {
            AppError::unsupported(format!(
                "upstream tool {:?} was not discovered on the installed server",
                sanitize(name)
            ))
            .with_recovery("scaleway-client resource discover lists the available tools")
        })
    }

    /// Namespaces → resources → verbs, each classified and checked against
    /// policy. Denied tools are listed, marked denied.
    pub async fn discover(&self, scope: &Scope) -> AppResult<ResourceCatalog> {
        let tools = self.tools(scope).await?;
        let mut tree: BTreeMap<String, BTreeMap<String, Vec<VerbEntry>>> = BTreeMap::new();
        let (mut read_only, mut denied) = (0usize, 0usize);
        for tool in &tools {
            let class = classify(tool);
            let policy = evaluate_policy(&self.policy, tool, class);
            if tool.read_only {
                read_only += 1;
            }
            if !policy.is_allowed() {
                denied += 1;
            }
            tree.entry(sanitize(&tool.namespace))
                .or_default()
                .entry(sanitize(&tool.resource))
                .or_default()
                .push(VerbEntry {
                    verb: sanitize(&tool.verb),
                    tool: sanitize(&tool.name),
                    class,
                    description: one_line(&tool.description),
                    policy,
                    confirmation: confirmation_for(class),
                });
        }
        let namespaces = tree
            .into_iter()
            .map(|(name, resources)| NamespaceEntry {
                mutations_allowed: resources
                    .values()
                    .flatten()
                    .any(|v| v.class.is_mutation() && v.policy.is_allowed()),
                name,
                resources: resources
                    .into_iter()
                    .map(|(name, mut verbs)| {
                        verbs.sort_by(|a, b| a.verb.cmp(&b.verb));
                        ResourceEntry { name, verbs }
                    })
                    .collect(),
            })
            .collect();
        Ok(ResourceCatalog {
            tools: tools.len(),
            read_only,
            denied,
            namespaces,
        })
    }

    /// Schema, class and policy of one discovered tool.
    pub async fn describe(&self, scope: &Scope, tool: &str) -> AppResult<ToolDescription> {
        let tools = self.tools(scope).await?;
        let found = Self::find(&tools, tool)?;
        let class = classify(found);
        Ok(ToolDescription {
            tool: sanitize(&found.name),
            namespace: sanitize(&found.namespace),
            resource: sanitize(&found.resource),
            verb: sanitize(&found.verb),
            description: sanitize(&found.description),
            class,
            read_only: found.read_only,
            policy: evaluate_policy(&self.policy, found, class),
            confirmation: confirmation_for(class),
            creates_billable: creates_billable(&found.namespace, &found.verb, class),
            id_arguments: id_properties(&found.input_schema),
            scope_defaults: scope_default_properties(&found.input_schema),
            input_schema: found.input_schema.clone(),
        })
    }

    /// List one resource kind through its discovered `list` tool.
    pub async fn list(&self, scope: &Scope, kind: &str) -> AppResult<Value> {
        let tools = self.tools(scope).await?;
        let lists = || {
            tools
                .iter()
                .filter(|t| t.verb == "list" && classify(t) == DelegationClass::Read)
        };
        let (namespace, resource) = match kind.split_once('/') {
            Some((ns, res)) => (Some(ns), res),
            None => match KIND_ALIASES.iter().find(|(alias, _, _)| *alias == kind) {
                Some((_, ns, res)) => (Some(*ns), *res),
                None => (None, kind),
            },
        };
        let matching: Vec<&UpstreamTool> = lists()
            .filter(|t| t.resource == resource && namespace.is_none_or(|ns| t.namespace == ns))
            .collect();
        let tool = match matching.as_slice() {
            [one] => *one,
            _ => {
                // Never substitute another namespace's resource silently.
                let candidates: Vec<String> = lists()
                    .filter(|t| t.resource == resource)
                    .map(|t| format!("{}/{}", t.namespace, t.resource))
                    .collect();
                let problem = if matching.is_empty() {
                    "has no discovered list tool"
                } else {
                    "is ambiguous"
                };
                return Err(AppError::unsupported(format!(
                    "resource kind {:?} {problem}; candidates: {}",
                    sanitize(kind),
                    if candidates.is_empty() {
                        "none".to_owned()
                    } else {
                        sanitize(&candidates.join(", "))
                    }
                ))
                .with_recovery(
                    "name the kind as <namespace>/<resource>; scaleway-client resource discover lists them",
                ));
            }
        };
        let request = ManageRequest {
            tool: tool.name.clone(),
            arguments: BTreeMap::new(),
            confirm_foreign: false,
            dry_run: false,
            actor: "list".to_owned(),
        };
        Ok(self.run(scope, &tools, request).await?.result)
    }

    /// Run one upstream tool: policy → schema → ownership → gate → call →
    /// sanitized result.
    pub async fn manage(&self, scope: &Scope, request: ManageRequest) -> AppResult<ManageResult> {
        self.refuse_by_name(&request.tool)?;
        let tools = self.tools(scope).await?;
        self.run(scope, &tools, request).await
    }

    async fn run(
        &self,
        scope: &Scope,
        tools: &[UpstreamTool],
        request: ManageRequest,
    ) -> AppResult<ManageResult> {
        let actor: String = sanitize(request.actor.trim())
            .chars()
            .take(MAX_ACTOR_LEN)
            .collect();
        if actor.is_empty() {
            return Err(AppError::usage("an actor name is required for delegation"));
        }
        self.refuse_by_name(&request.tool)?;
        let tool = Self::find(tools, &request.tool)?;
        let class = classify(tool);
        if let PolicyDecision::Denied { reason } = evaluate_policy(&self.policy, tool, class) {
            return Err(refused_by_policy(&tool.name, &reason));
        }
        let arguments =
            prepare_arguments(&tool.name, &tool.input_schema, scope, &request.arguments)
                .map_err(cloud)?;
        // A create, a start-like action, or an update that raises the price
        // of a server or a volume (design section 7).
        let billable = creates_billable(&tool.namespace, &tool.verb, class)
            || crate::gate::raises_cost(&tool.namespace, &tool.resource, class, &arguments);
        let mut out = ManageResult {
            tool: tool.name.clone(),
            namespace: tool.namespace.clone(),
            resource: tool.resource.clone(),
            verb: tool.verb.clone(),
            class,
            dry_run: request.dry_run,
            executed: false,
            arguments: sanitize_arguments(&arguments),
            targets: Vec::new(),
            owned: None,
            creates_billable: billable,
            created: None,
            result: Value::Null,
            truncated: false,
            notes: Vec::new(),
        };

        if class == DelegationClass::Read {
            if request.dry_run {
                out.notes
                    .push("dry run: the read-only session was not called".to_owned());
                return Ok(out);
            }
            let value = self
                .ports
                .upstream
                .call(scope, &tool.name, &arguments, class)
                .await
                .map_err(cloud)?;
            (out.result, out.truncated) = sanitize_result(&value);
            out.executed = true;
            return Ok(out);
        }

        out.targets = target_arguments(tool, class, &arguments);
        let standing = self.standing(scope, &out.targets).await;
        out.owned = standing.owned;
        out.notes = standing.notes;
        let intent = DelegatedIntent {
            actor,
            scope: scope.clone(),
            tool: tool.name.clone(),
            namespace: tool.namespace.clone(),
            resource: tool.resource.clone(),
            verb: tool.verb.clone(),
            class,
            arguments: out.arguments.clone(),
            creates_billable: billable,
            target_ids: out.targets.iter().map(|t| t.id.clone()).collect(),
            owned: out.owned,
            confirm_foreign: request.confirm_foreign,
            dry_run: request.dry_run,
        };

        // INV-3: no confirmation unlocks a protected resource.
        let refusal = if let Some(reason) = standing.protected {
            Some(AppError::policy(reason).with_recovery(
                "protected and registered artifacts are managed with the artifact commands only",
            ))
        } else if confirmation_for(class) == Confirmation::ConfirmForeignUnlessOwned
            && out.owned != Some(true)
            && !request.confirm_foreign
        {
            let why = match out.owned {
                Some(false) => "targets a resource this client does not own",
                _ if out.targets.is_empty() => {
                    "names no resource identifier, so ownership cannot be established"
                }
                _ => "targets a resource whose ownership cannot be established",
            };
            Some(
                AppError::policy(format!(
                    "{} ({}) {why}: {}",
                    tool.name,
                    class.as_str(),
                    if out.notes.is_empty() {
                        "no ownership record".to_owned()
                    } else {
                        out.notes.join("; ")
                    }
                ))
                .with_recovery(
                    "repeat with confirm_foreign = true (--yes-foreign) only if changing a resource this client did not create is intended",
                ),
            )
        } else {
            None
        };
        if let Some(error) = refusal {
            if !request.dry_run {
                self.gate
                    .record(
                        &intent,
                        &self.outcome(
                            DelegatedStatus::Refused,
                            error.class,
                            Some(&error.message),
                            None,
                        ),
                    )
                    .await;
            }
            return Err(error);
        }

        // Budget and audit come first: a refusal here sends nothing.
        self.gate.authorize(&intent).await?;
        if request.dry_run {
            out.notes
                .push("dry run: validated and authorized, nothing was sent".to_owned());
            return Ok(out);
        }

        let called = self
            .ports
            .upstream
            .call(scope, &tool.name, &arguments, class)
            .await;
        match called {
            Ok(value) => {
                out.executed = true;
                if class == DelegationClass::Create {
                    out.created = self.remember_created(scope, tool, &intent, &value).await;
                    match &out.created {
                        Some(c) if !c.recorded => out.notes.push(format!(
                            "{} {} was created but its ownership record could not be written; later changes need confirm_foreign",
                            c.kind, c.id
                        )),
                        None => out.notes.push(
                            "the result carries no id; nothing was recorded as owned".to_owned(),
                        ),
                        Some(_) => {}
                    }
                }
                if class == DelegationClass::Delete {
                    self.forget_deleted(tool, &out.targets).await;
                }
                (out.result, out.truncated) = sanitize_result(&value);
                self.gate
                    .record(
                        &intent,
                        &self.outcome(DelegatedStatus::Succeeded, None, None, out.created.clone()),
                    )
                    .await;
                Ok(out)
            }
            Err(e) => {
                let error = cloud(e);
                self.gate
                    .record(
                        &intent,
                        &self.outcome(
                            DelegatedStatus::Failed,
                            error.class,
                            Some(&error.message),
                            None,
                        ),
                    )
                    .await;
                Err(error)
            }
        }
    }

    fn outcome(
        &self,
        status: DelegatedStatus,
        failure_class: Option<FailureClass>,
        message: Option<&str>,
        created: Option<CreatedResource>,
    ) -> DelegatedOutcome {
        DelegatedOutcome {
            status,
            failure_class,
            message: message.map(sanitize),
            created,
            at: self.ports.clock.now(),
        }
    }

    /// Record a resource created through delegation, so later mutations of
    /// it count as owned.
    async fn remember_created(
        &self,
        scope: &Scope,
        tool: &UpstreamTool,
        intent: &DelegatedIntent,
        result: &Value,
    ) -> Option<CreatedResource> {
        let id = sanitize(&created_id(result)?);
        let kind = sanitize(&tool.resource);
        let now = self.ports.clock.now();
        let document = json!({
            "kind": kind,
            "id": id,
            "tool": sanitize(&tool.name),
            "namespace": sanitize(&tool.namespace),
            "actor": intent.actor,
            "project": scope.project.as_str(),
            "zone": scope.zone.as_str(),
            "created_at": now.to_rfc3339(),
        });
        let recorded = self
            .ports
            .catalog
            .put_document(
                DELEGATED_RESOURCE_KIND,
                &format!("{kind}:{id}"),
                &document.to_string(),
                now,
            )
            .await
            .is_ok();
        Some(CreatedResource { kind, id, recorded })
    }

    /// After a successful delete of the tool's own resource, the ownership
    /// record no longer proves anything.
    async fn forget_deleted(&self, tool: &UpstreamTool, targets: &[TargetRef]) {
        let Ok(documents) = self
            .ports
            .catalog
            .list_documents(DELEGATED_RESOURCE_KIND)
            .await
        else {
            return;
        };
        let now = self.ports.clock.now();
        for target in targets.iter().filter(|t| t.kind == tool.resource) {
            for (key, json) in &documents {
                let Ok(mut doc) = serde_json::from_str::<Value>(json) else {
                    continue;
                };
                if doc.get("id").and_then(Value::as_str) != Some(target.id.as_str()) {
                    continue;
                }
                doc["deleted_at"] = Value::String(now.to_rfc3339());
                let _ = self
                    .ports
                    .catalog
                    .put_document(DELEGATED_RESOURCE_KIND, key, &doc.to_string(), now)
                    .await;
            }
        }
    }

    async fn standing(&self, scope: &Scope, targets: &[TargetRef]) -> Standing {
        let mut standing = Standing {
            owned: None,
            protected: None,
            notes: Vec::new(),
        };
        if targets.is_empty() {
            return standing;
        }
        let (mut all_owned, mut any_unknown) = (true, false);
        for target in targets {
            match self.target_standing(scope, target).await {
                TargetStanding::Owned(note) => standing.notes.push(note),
                TargetStanding::Foreign(note) => {
                    all_owned = false;
                    standing.notes.push(note);
                }
                TargetStanding::Unknown(note) => {
                    all_owned = false;
                    any_unknown = true;
                    standing.notes.push(note);
                }
                TargetStanding::Protected(note) => {
                    all_owned = false;
                    standing.protected.get_or_insert(note);
                }
            }
        }
        standing.owned = match (all_owned, any_unknown) {
            (true, _) => Some(true),
            (false, true) => None,
            (false, false) => Some(false),
        };
        standing
    }

    /// The existing ownership rules, applied to one identifier: registered
    /// artifacts first, then the catalog resource record with the marker,
    /// then the record of a delegated create. No record means foreign.
    async fn target_standing(&self, scope: &Scope, target: &TargetRef) -> TargetStanding {
        let label = format!("{} {}", sanitize(&target.kind), sanitize(&target.id));
        match self.ports.catalog.get_artifact(&target.id).await {
            Err(e) => return TargetStanding::Unknown(format!("{label}: {}", store(e).message)),
            Ok(Some(artifact)) if artifact.state != ArtifactState::Deleted => {
                // ART-03: the artifact flow is the only way to delete one.
                return TargetStanding::Protected(match artifact.check_deletable(&[], true) {
                    Err(refusal) => format!("{refusal}; it is never changed through delegation"),
                    Ok(()) => format!(
                        "{label} is a registered artifact; it is changed only through the artifact commands"
                    ),
                });
            }
            Ok(_) => {}
        }
        match self.recorded(target).await {
            Err(e) => return TargetStanding::Unknown(format!("{label}: {}", e.message)),
            Ok(Some((attempt, record))) => {
                return match record.class {
                    ResourceClass::Protected => TargetStanding::Protected(format!(
                        "{label} is protected and is never changed through delegation"
                    )),
                    ResourceClass::Disposable => {
                        self.marker_standing(scope, &label, &attempt, &record.resource)
                            .await
                    }
                    other => TargetStanding::Foreign(format!(
                        "{label} is recorded as {} and is not owned",
                        other.as_str()
                    )),
                };
            }
            Ok(None) => {}
        }
        match self
            .ports
            .catalog
            .list_documents(DELEGATED_RESOURCE_KIND)
            .await
        {
            Err(e) => TargetStanding::Unknown(format!("{label}: {}", store(e).message)),
            Ok(documents) => {
                let ours = documents.iter().any(|(_, json)| {
                    serde_json::from_str::<Value>(json).is_ok_and(|doc| {
                        doc.get("id").and_then(Value::as_str) == Some(target.id.as_str())
                            && doc.get("project").and_then(Value::as_str)
                                == Some(scope.project.as_str())
                            && doc.get("deleted_at").is_none()
                    })
                });
                if ours {
                    TargetStanding::Owned(format!("{label} was created through delegation"))
                } else {
                    TargetStanding::Foreign(format!("{label} has no ownership record"))
                }
            }
        }
    }

    /// The live catalog record of a resource, with the attempt that owns it.
    async fn recorded(
        &self,
        target: &TargetRef,
    ) -> AppResult<
        Option<(
            crate::records::AttemptRecord,
            crate::records::ResourceRecord,
        )>,
    > {
        let catalog = &self.ports.catalog;
        for deployment in catalog.list_deployments().await.map_err(store)? {
            for attempt in catalog.list_attempts(&deployment.id).await.map_err(store)? {
                for record in catalog.list_resources(&attempt.id).await.map_err(store)? {
                    if record.resource.id == target.id
                        && record.status != ResourceStatus::VerifiedAbsent
                    {
                        return Ok(Some((attempt, record)));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Marker and record together (CAT-05), with the same derived-link
    /// rules cleanup uses: a server must carry the marker; a volume or an
    /// IP that cannot carry one is owned through its record.
    async fn marker_standing(
        &self,
        scope: &Scope,
        label: &str,
        attempt: &crate::records::AttemptRecord,
        resource: &ResourceRef,
    ) -> TargetStanding {
        let marker = attempt.marker();
        let inventory = &self.ports.inventory;
        let id_error = |e: IdError| CloudError::new(FailureClass::Configuration, e.to_string());
        let observed: Result<Option<(MarkerEvidence, bool)>, CloudError> =
            match resource.kind {
                ResourceKind::Server => match InstanceId::new(resource.id.clone()) {
                    Err(e) => Err(id_error(e)),
                    Ok(id) => inventory.get_server(scope, &id).await.map(|found| {
                        found.map(|s| (marker.evidence(Some(&s.name), &s.tags), false))
                    }),
                },
                ResourceKind::Volume => match VolumeId::new(resource.id.clone()) {
                    Err(e) => Err(id_error(e)),
                    Ok(id) => inventory.get_volume(scope, &id).await.map(|found| {
                        found.map(|v| (marker.evidence(Some(&v.name), &v.tags), true))
                    }),
                },
                ResourceKind::PublicIp => match PublicIpId::new(resource.id.clone()) {
                    Err(e) => Err(id_error(e)),
                    Ok(id) => inventory
                        .get_ip(scope, &id)
                        .await
                        .map(|found| found.map(|i| (marker.evidence(None, &i.tags), true))),
                },
                ResourceKind::Snapshot => match SnapshotId::new(resource.id.clone()) {
                    Err(e) => Err(id_error(e)),
                    Ok(id) => inventory.get_snapshot(scope, &id).await.map(|found| {
                        found.map(|s| (marker.evidence(Some(&s.name), &s.tags), false))
                    }),
                },
            };
        match observed {
            Err(e) => TargetStanding::Unknown(format!(
                "{label}: ownership could not be read ({})",
                sanitize(&e.message)
            )),
            Ok(None) => {
                TargetStanding::Unknown(format!("{label} is recorded but was not found upstream"))
            }
            Ok(Some((evidence, derived))) => {
                match OwnershipMarker::verdict(evidence, true, derived) {
                    OwnershipVerdict::Owned => TargetStanding::Owned(format!(
                        "{label} is owned by deployment {}",
                        attempt.deployment
                    )),
                    verdict => TargetStanding::Foreign(format!(
                        "{label}: ownership is {verdict:?} (marker {evidence:?})"
                    )),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(namespace: &str, resource: &str, verb: &str, read_only: bool) -> UpstreamTool {
        UpstreamTool {
            name: format!("{namespace}_{resource}_{verb}"),
            namespace: namespace.into(),
            resource: resource.into(),
            verb: verb.into(),
            description: String::new(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server-id": {"type": "string"},
                    "volume-id": {"type": "string"},
                    "security-group-id": {"type": "string"},
                    "name": {"type": "string"},
                    "zone": {"type": "string"},
                    "project-id": {"type": "string"},
                    "organization-id": {"type": "string"},
                    "with-volumes": {"type": "string", "enum": ["none", "all"]}
                },
                "required": ["server-id"],
                "additionalProperties": false
            }),
            read_only,
        }
    }

    fn scope() -> Scope {
        Scope {
            profile: ProfileName::new("default").unwrap(),
            organization: Some(
                OrganizationId::new("11111111-1111-1111-1111-111111111111").unwrap(),
            ),
            project: ProjectId::new("22222222-2222-2222-2222-222222222222").unwrap(),
            zone: Zone::new("fr-par-2").unwrap(),
        }
    }

    fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn a_verb_alone_never_makes_a_read() {
        use DelegationClass as C;
        assert_eq!(classify_verb("list", true), C::Read);
        assert_eq!(classify_verb("list", false), C::Delete);
        assert_eq!(classify_verb("get", false), C::Delete);
        // Even the read-only session cannot make a destruction a read.
        assert_eq!(classify_verb("delete", true), C::Delete);
        assert_eq!(classify_verb("create", false), C::Create);
        assert_eq!(classify_verb("update", false), C::Update);
        assert_eq!(classify_verb("set-rules", false), C::Update);
        assert_eq!(classify_verb("enable_propagation", false), C::Update);
        assert_eq!(classify_verb("reboot", false), C::Action);
        assert_eq!(classify_verb("attach-volume", false), C::Action);
        assert_eq!(classify_verb("detach", false), C::Action);
        assert_eq!(classify_verb("detach-volume", false), C::Delete);
        assert_eq!(classify_verb("stop", false), C::Action);
        assert_eq!(classify_verb("stop-and-delete", false), C::Delete);
        assert_eq!(classify_verb("delete-with-resources", false), C::Delete);
        assert_eq!(classify_verb("clear", false), C::Delete);
        assert_eq!(classify_verb("action", false), C::Delete);
        assert_eq!(classify_verb("-", false), C::Delete);
        assert_eq!(classify_verb("", false), C::Delete);
        assert_eq!(classify_verb("frobnicate", false), C::Delete);
        assert!(C::Read < C::Create && C::Create < C::Update);
        assert!(C::Update < C::Action && C::Action < C::Delete);
    }

    #[test]
    fn billable_is_create_and_start_like_compute_actions() {
        use DelegationClass as C;
        assert!(creates_billable("instance", "create", C::Create));
        assert!(creates_billable("vpc", "create", C::Create));
        assert!(creates_billable("domain", "buy", C::Create));
        assert!(creates_billable("instance", "start", C::Action));
        assert!(creates_billable("instance", "action", C::Delete));
        assert!(!creates_billable("instance", "reboot", C::Action));
        assert!(!creates_billable("instance", "stop", C::Action));
        assert!(!creates_billable("rdb", "start", C::Action));
        assert!(!creates_billable("instance", "delete", C::Delete));
        assert!(!creates_billable("instance", "list", C::Read));
    }

    #[test]
    fn default_policy_denies_credentials_and_limits_mutations() {
        let policy = UpstreamPolicy::default();
        let decide = |ns: &str, res: &str, verb: &str, ro: bool| {
            let t = tool(ns, res, verb, ro);
            evaluate_policy(&policy, &t, classify(&t)).is_allowed()
        };
        assert!(decide("instance", "security-group", "create", false));
        assert!(decide("vpc", "private-network", "delete", false));
        assert!(decide("iam", "ssh-key", "create", false));
        assert!(decide("iam", "ssh-key", "list", true));
        // Identity and credentials: reads included.
        assert!(!decide("iam", "api-key", "list", true));
        assert!(!decide("iam", "policy", "create", false));
        assert!(!decide("secret", "secret", "list", true));
        assert!(!decide("keymanager", "key", "get", true));
        assert!(!decide("instance", "server", "get-rdp-password", true));
        assert!(!decide("k8s", "kubeconfig", "get", true));
        assert!(!decide("instance", "user-data", "get", true));
        assert!(!decide("config", "profile", "get", true));
        assert!(!decide("mcp", "server", "serve", false));
        // Money and account: reads only.
        assert!(decide("billing", "consumption", "list", true));
        assert!(!decide("billing", "discount", "create", false));
        assert!(decide("account", "project", "get", true));
        assert!(!decide(
            "account",
            "project",
            "delete-with-resources",
            false
        ));
        // Other namespaces: reads only by default.
        assert!(decide("rdb", "instance", "list", true));
        assert!(!decide("rdb", "instance", "delete", false));

        let closed = UpstreamPolicy {
            allow_mutations: false,
            denied_tools: BTreeSet::from(["instance_image_list".to_owned()]),
            ..UpstreamPolicy::default()
        };
        let t = tool("instance", "security-group", "create", false);
        assert!(!evaluate_policy(&closed, &t, classify(&t)).is_allowed());
        let t = tool("instance", "image", "list", true);
        assert!(!evaluate_policy(&closed, &t, classify(&t)).is_allowed());
        let t = tool("instance", "server", "list", true);
        assert!(evaluate_policy(&closed, &t, classify(&t)).is_allowed());
    }

    #[test]
    fn arguments_are_validated_and_scope_defaults_filled() {
        let t = tool("instance", "server", "delete", false);
        let ok = prepare_arguments(
            &t.name,
            &t.input_schema,
            &scope(),
            &args(&[("server-id", "s1")]),
        )
        .unwrap();
        assert_eq!(ok["zone"], "fr-par-2");
        assert_eq!(ok["project-id"], "22222222-2222-2222-2222-222222222222");
        // Upstream rejects project and organization together.
        assert!(!ok.contains_key("organization-id"));
        let explicit = prepare_arguments(
            &t.name,
            &t.input_schema,
            &scope(),
            &args(&[("server-id", "s1"), ("zone", "nl-ams-1")]),
        )
        .unwrap();
        assert_eq!(explicit["zone"], "nl-ams-1");

        let err = |a: &[(&str, &str)]| {
            prepare_arguments(&t.name, &t.input_schema, &scope(), &args(a)).unwrap_err()
        };
        let e = err(&[("server-id", "s1"), ("force", "true")]);
        assert_eq!(e.class, FailureClass::Configuration);
        assert!(e.message.contains("\"force\""), "{e}");
        let e = err(&[("name", "x")]);
        assert!(e.message.contains("\"server-id\""), "{e}");
        let e = err(&[("server-id", "s1"), ("with-volumes", "some")]);
        assert!(e.message.contains("\"with-volumes\""), "{e}");
        let e = err(&[("server-id", "s1"), ("project-id", "another")]);
        assert!(e.message.contains("\"project-id\""), "{e}");
        let e = prepare_arguments("x", &json!("nope"), &scope(), &args(&[])).unwrap_err();
        assert_eq!(e.class, FailureClass::Contract);

        let regional = json!({"type": "object", "properties": {
            "region": {"type": "string"}, "organization-id": {"type": "string"}}});
        let filled = prepare_arguments("vpc_x_list", &regional, &scope(), &args(&[])).unwrap();
        assert_eq!(filled["region"], "fr-par");
        assert_eq!(
            filled["organization-id"],
            "11111111-1111-1111-1111-111111111111"
        );
    }

    #[test]
    fn targets_are_the_identifiers_a_mutation_changes() {
        use DelegationClass as C;
        let ids = |t: &UpstreamTool, class, a: &[(&str, &str)]| -> Vec<String> {
            target_arguments(t, class, &args(a))
                .into_iter()
                .map(|t| format!("{}:{}", t.kind, t.id))
                .collect()
        };
        let update = tool("instance", "server", "update", false);
        // A referenced security group is not what the update changes.
        assert_eq!(
            ids(
                &update,
                C::Update,
                &[("server-id", "s1"), ("security-group-id", "g1")]
            ),
            ["server:s1"]
        );
        let attach = tool("instance", "server", "attach-volume", false);
        assert_eq!(
            ids(
                &attach,
                C::Action,
                &[("server-id", "fr-par-2/s1"), ("volume-id", "v1")]
            ),
            ["server:s1", "volume:v1"]
        );
        let create = tool("instance", "server", "create", false);
        assert!(ids(&create, C::Create, &[("security-group-id", "g1")]).is_empty());
        let mut group = tool("instance", "security-group", "delete", false);
        group.input_schema["required"] = json!([]);
        assert_eq!(
            ids(&group, C::Delete, &[("security-group-id", "g1")]),
            ["security-group:g1"]
        );
        assert!(ids(&group, C::Delete, &[("name", "x")]).is_empty());
    }

    #[test]
    fn results_are_sanitized_and_bounded() {
        let big: Vec<Value> = (0..1_000).map(|i| json!({"n": i})).collect();
        let (v, truncated) = sanitize_result(&json!({
            "secret_key": "3f2b6c1e-aaaa-bbbb-cccc-000000000000",
            "note": "ok\u{1b}[31m",
            "long": "x".repeat(5_000),
            "items": big,
        }));
        assert!(truncated);
        assert_eq!(v["secret_key"], REDACTED);
        assert!(!v["note"].as_str().unwrap().contains('\u{1b}'));
        assert!(v["long"].as_str().unwrap().chars().count() < 700);
        assert_eq!(v["items"].as_array().unwrap().len(), MAX_RESULT_ARRAY + 1);
        let (small, truncated) = sanitize_result(&json!({"id": "a", "tags": ["x"]}));
        assert!(!truncated);
        assert_eq!(small, json!({"id": "a", "tags": ["x"]}));

        let shown = sanitize_arguments(&args(&[("admin-password", "hunter2"), ("name", "web")]));
        assert_eq!(shown["admin-password"], REDACTED);
        assert_eq!(shown["name"], "web");
    }

    #[test]
    fn created_ids_are_found_at_the_top_or_one_level_down() {
        assert_eq!(created_id(&json!({"id": "a"})).as_deref(), Some("a"));
        assert_eq!(
            created_id(&json!({"security_group": {"id": "g"}})).as_deref(),
            Some("g")
        );
        assert_eq!(
            created_id(&json!({"a": {"id": "1"}, "b": {"id": "2"}})),
            None
        );
        assert_eq!(created_id(&json!(null)), None);
    }
}
