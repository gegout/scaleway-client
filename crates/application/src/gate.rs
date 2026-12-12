//! The production gate of upstream delegation (design v2, sections 7 and 8).
//!
//! `Delegation::manage` calls [`BudgetGate::authorize`] before every
//! non-read upstream call and [`BudgetGate::record`] after every attempt.
//! A refusal here sends nothing upstream.
//!
//! What is priced, and how:
//!
//! * `instance server` create, start-like actions and updates that name a
//!   commercial type are **compute**. The hourly rate comes from provider
//!   product metadata, or else from `[policy.cost.rates]`. An unknown rate
//!   stays unknown: a monetary limit then refuses the call (fail closed).
//! * Volume, snapshot, image and IP creates and volume updates are
//!   **storage**. With a rate under `[policy.cost.storage]` and a size in
//!   the arguments they are priced; otherwise they carry a note saying that
//!   storage is not estimated and are allowed with a warning.
//! * Creates in `vpc`, `ipam`, `iam` and of instance security groups,
//!   placement groups and private NICs carry the note "not estimated".
//! * Any other billable call has an unknown price and fails closed under a
//!   monetary limit.

use crate::app::App;
use crate::budget::{BudgetEngine, BudgetSettings, StorageKind};
use crate::delegate::{DelegatedIntent, DelegatedOutcome, DelegatedStatus, MutationGate};
use crate::error::{AppError, AppResult};
use crate::lifecycle::Lifecycle;
use crate::lifecycle::reconcile::ReconcileMode;
use crate::ports::{AuditEntry, DelegationClass, Ports, Scope};
use crate::redact::sanitize;
use async_trait::async_trait;
use scwc_domain::*;

const MAX_DETAIL_CHARS: usize = 500;

/// Argument names that carry the commercial type of an instance server.
/// `type` is what the recorded v2.68.0 `instance_server_create` schema
/// uses; `commercial-type` is the API field name and is matched for the
/// update tool, whose schema is not recorded (matched conservatively: a
/// present argument makes the update billable, whatever its value).
pub const SERVER_TYPE_ARGUMENTS: [&str; 3] = ["type", "commercial-type", "commercial_type"];

/// Arguments of a volume update that can raise its price. Names are from
/// the recorded v2.68.0 `block_volume_update` schema. The current size is
/// not read: any size or IOPS change is treated as an increase.
pub const VOLUME_GROWTH_ARGUMENTS: [&str; 2] = ["size", "perf-iops"];

/// Size arguments of the recorded `block_volume_create` schema, plus the
/// plain `size` of the update tool.
const VOLUME_SIZE_ARGUMENTS: [&str; 3] = ["from-empty.size", "from-snapshot.size", "size"];

/// Whether an update can raise what a resource costs: an instance server
/// given a commercial type, or a volume given a size or an IOPS value.
/// `creates_billable` covers creates and start-like actions; this covers
/// the updates it leaves out.
pub fn raises_cost(
    namespace: &str,
    resource: &str,
    class: DelegationClass,
    arguments: &std::collections::BTreeMap<String, String>,
) -> bool {
    if class != DelegationClass::Update {
        return false;
    }
    let has = |names: &[&str]| names.iter().any(|n| arguments.contains_key(*n));
    match (namespace, resource) {
        ("instance", "server") => has(&SERVER_TYPE_ARGUMENTS),
        ("block" | "instance", "volume") => has(&VOLUME_GROWTH_ARGUMENTS),
        _ => false,
    }
}

/// A size argument in bytes: a plain number of bytes, or a number with a
/// decimal unit (`20GB`, `1TB`, `500MB`). Anything else is unknown.
pub fn parse_size_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    let number: u64 = digits.parse().ok()?;
    let unit = text[digits.len()..].trim().to_ascii_uppercase();
    let factor: u64 = match unit.as_str() {
        "" | "B" => 1,
        "KB" | "K" => 1_000,
        "MB" | "M" => 1_000_000,
        "GB" | "G" => 1_000_000_000,
        "TB" | "T" => 1_000_000_000_000,
        _ => return None,
    };
    number.checked_mul(factor)
}

/// What kind of spend a delegated call is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Priced {
    Compute,
    Storage(StorageKind),
    PublicIp,
    NotEstimated,
    Unknown,
}

fn kind_of(intent: &DelegatedIntent) -> Priced {
    match (intent.namespace.as_str(), intent.resource.as_str()) {
        ("instance", "server") => Priced::Compute,
        ("block" | "instance", "volume") => Priced::Storage(StorageKind::Volume),
        ("block" | "instance", "snapshot") | ("instance", "image") => {
            Priced::Storage(StorageKind::Snapshot)
        }
        ("instance", "ip") => Priced::PublicIp,
        ("vpc" | "ipam" | "iam", _)
        | ("instance", "security-group" | "placement-group" | "private-nic") => {
            Priced::NotEstimated
        }
        _ => Priced::Unknown,
    }
}

/// Budget and audit for delegated mutations.
#[derive(Clone)]
pub struct BudgetGate {
    ports: Ports,
    lifecycle: Lifecycle,
    /// `scope` is replaced by the scope of each call.
    settings: BudgetSettings,
    default_cost: CostPolicy,
}

impl BudgetGate {
    pub fn new(
        ports: Ports,
        lifecycle: Lifecycle,
        settings: BudgetSettings,
        default_cost: CostPolicy,
    ) -> Self {
        Self {
            ports,
            lifecycle,
            settings,
            default_cost,
        }
    }

    fn engine(&self, scope: &Scope) -> BudgetEngine {
        BudgetEngine::new(
            self.ports.clone(),
            BudgetSettings {
                scope: Some(scope.clone()),
                ..self.settings.clone()
            },
        )
    }

    /// The hourly rate and GPU count of a commercial type: provider
    /// metadata first, then the operator-configured rate. `None`: unknown.
    async fn rate(&self, scope: &Scope, hardware: &CommercialType) -> (Option<Money>, u32) {
        let products = self
            .ports
            .inventory
            .products(scope, std::slice::from_ref(hardware))
            .await
            .unwrap_or_default();
        let product = products.get(hardware);
        let rate = product.and_then(|p| p.hourly_rate.clone()).or_else(|| {
            self.default_cost
                .configured_hourly_rates
                .get(hardware)
                .cloned()
        });
        (rate, product.and_then(|p| p.gpu_count).unwrap_or(0))
    }

    /// The commercial type a compute call is about: named in the
    /// arguments, or read from the server a start-like action targets.
    async fn hardware_of(&self, intent: &DelegatedIntent) -> Option<CommercialType> {
        if let Some(named) = SERVER_TYPE_ARGUMENTS
            .iter()
            .find_map(|n| intent.arguments.get(*n))
        {
            return CommercialType::new(named.clone()).ok();
        }
        if intent.class == DelegationClass::Create {
            return None;
        }
        let id = InstanceId::new(intent.target_ids.first()?.clone()).ok()?;
        let seen = self
            .ports
            .inventory
            .get_server(&intent.scope, &id)
            .await
            .ok()??;
        CommercialType::new(seen.commercial_type).ok()
    }

    async fn request(&self, engine: &BudgetEngine, intent: &DelegatedIntent) -> SpendRequest {
        let subject = match intent.target_ids.first() {
            Some(id) => format!("{}:{id}", intent.tool),
            None => intent.tool.clone(),
        };
        let mut request = SpendRequest::new(&format!("upstream.{}", intent.tool), &subject);
        if let Ok(agent) = BudgetScope::agent(&intent.actor) {
            request = request.with_scope(agent);
        }
        match kind_of(intent) {
            Priced::Compute => {
                // A resize keeps the number of instances.
                if intent.class == DelegationClass::Update {
                    request.instances = 0;
                }
                match self.hardware_of(intent).await {
                    Some(hardware) => {
                        let (rate, gpus) = self.rate(&intent.scope, &hardware).await;
                        request.with_hardware(hardware, rate, gpus)
                    }
                    // Unknown type: unknown price. Fails closed under a
                    // monetary limit.
                    None => request,
                }
            }
            Priced::Storage(kind) => {
                let size = VOLUME_SIZE_ARGUMENTS
                    .iter()
                    .find_map(|n| intent.arguments.get(*n))
                    .and_then(|v| parse_size_bytes(v));
                engine.price_storage(request, kind, size)
            }
            Priced::PublicIp => {
                request.instances = 0;
                match engine
                    .settings()
                    .ip_hourly_rate
                    .clone()
                    .or_else(|| engine.settings().storage.ip_hour.clone())
                {
                    Some(rate) => {
                        request.hourly_rate = Some(rate);
                        request
                    }
                    None => request
                        .with_incomplete("public IP cost is not estimated: no IP rate configured"),
                }
            }
            Priced::NotEstimated => {
                request.instances = 0;
                request.with_incomplete(format!("the cost of {} is not estimated", intent.tool))
            }
            Priced::Unknown => {
                request.instances = 0;
                request
            }
        }
    }
}

fn verdict(decision: &SpendDecision) -> Vec<String> {
    match decision {
        SpendDecision::Warned { messages } | SpendDecision::Throttled { messages, .. } => {
            messages.clone()
        }
        _ => Vec::new(),
    }
}

#[async_trait]
impl MutationGate for BudgetGate {
    async fn authorize(&self, intent: &DelegatedIntent) -> AppResult<()> {
        // (c) Reads never come here; a mutation that cannot start billing
        // needs no budget decision.
        if intent.class == DelegationClass::Read || !intent.creates_billable {
            return Ok(());
        }
        // (a) INV-2: nothing new that bills while a cleanup is unresolved.
        let report = self
            .lifecycle
            .reconcile(&intent.scope, ReconcileMode::Observe)
            .await?;
        if report.blocks_provisioning() {
            let mut error = App::reconcile_error(&report).unwrap_or_else(|| {
                AppError::policy("a previous cleanup is unresolved")
                    .with_recovery("scaleway-client cleanup")
            });
            error.message = format!(
                "{} is refused: {} (INV-2: no new billable resource while a previous cleanup is unresolved)",
                intent.tool, error.message
            );
            return Err(error);
        }
        // (b) The spend gate.
        let engine = self.engine(&intent.scope);
        let request = self.request(&engine, intent).await;
        if intent.dry_run {
            return match engine.preview(&request).await? {
                SpendDecision::Rejected { reason } => {
                    Err(AppError::policy(reason).with_recovery("scaleway-client budget status"))
                }
                _ => Ok(()),
            };
        }
        let decision = engine.authorize(&request, &intent.actor).await?;
        for message in verdict(&decision) {
            self.ports.progress.emit(crate::ports::ProgressEvent {
                phase: "budget".to_owned(),
                message: sanitize(&message),
                elapsed_secs: None,
            });
        }
        Ok(())
    }

    async fn record(&self, intent: &DelegatedIntent, outcome: &DelegatedOutcome) {
        let decision = match outcome.status {
            DelegatedStatus::Succeeded => "done",
            DelegatedStatus::Failed => "failed",
            DelegatedStatus::Refused => "refused",
        };
        let subject = if intent.target_ids.is_empty() {
            intent.tool.clone()
        } else {
            format!("{} {}", intent.tool, intent.target_ids.join(","))
        };
        let message: Option<String> = outcome
            .message
            .as_deref()
            .map(|m| sanitize(m).chars().take(MAX_DETAIL_CHARS).collect());
        // Arguments were sanitized by the caller (`sanitize_arguments`).
        let detail = serde_json::json!({
            "scope": {
                "profile": intent.scope.profile,
                "project": intent.scope.project,
                "zone": intent.scope.zone,
            },
            "arguments": intent.arguments,
            "creates_billable": intent.creates_billable,
            "owned": intent.owned,
            "confirm_foreign": intent.confirm_foreign,
            "failure_class": outcome.failure_class,
            "message": message,
            "created": outcome.created,
        });
        let entry = AuditEntry::new(
            outcome.at,
            &intent.actor,
            &format!("upstream.{}", intent.class.as_str()),
            &sanitize(&subject),
            decision,
        )
        .with_detail(&detail);
        if let Err(e) = self.ports.catalog.append_audit(&entry).await {
            self.ports.progress.emit(crate::ports::ProgressEvent {
                phase: "audit".to_owned(),
                message: sanitize(&format!(
                    "audit entry for {} was not written: {e}",
                    intent.tool
                )),
                elapsed_secs: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn cost_raising_updates_are_billable() {
        use DelegationClass::*;
        // Names from docs/recorded/tool-schemas-2.68.0.json.
        assert!(raises_cost(
            "block",
            "volume",
            Update,
            &args(&[("volume-id", "v"), ("size", "40GB")])
        ));
        assert!(raises_cost(
            "block",
            "volume",
            Update,
            &args(&[("volume-id", "v"), ("perf-iops", "15000")])
        ));
        assert!(!raises_cost(
            "block",
            "volume",
            Update,
            &args(&[("volume-id", "v"), ("name", "data")])
        ));
        // `instance_server_update` is not recorded: both spellings match.
        assert!(raises_cost(
            "instance",
            "server",
            Update,
            &args(&[("server-id", "s"), ("commercial-type", "L4-1-24G")])
        ));
        assert!(raises_cost(
            "instance",
            "server",
            Update,
            &args(&[("server-id", "s"), ("type", "L4-1-24G")])
        ));
        assert!(!raises_cost(
            "instance",
            "server",
            Update,
            &args(&[("server-id", "s"), ("name", "web")])
        ));
        // `type` of an IP is not a commercial type.
        assert!(!raises_cost(
            "instance",
            "ip",
            Update,
            &args(&[("type", "routed_ipv4")])
        ));
        // Only updates: creates and actions are `creates_billable`'s.
        assert!(!raises_cost(
            "block",
            "volume",
            Create,
            &args(&[("from-empty.size", "20GB")])
        ));
        assert!(!raises_cost(
            "block",
            "volume",
            Delete,
            &args(&[("size", "1")])
        ));
    }

    #[test]
    fn sizes_parse_conservatively() {
        assert_eq!(parse_size_bytes("20GB"), Some(20_000_000_000));
        assert_eq!(parse_size_bytes("20 GB"), Some(20_000_000_000));
        assert_eq!(parse_size_bytes("1T"), Some(1_000_000_000_000));
        assert_eq!(parse_size_bytes("5000000000"), Some(5_000_000_000));
        assert_eq!(parse_size_bytes("20GiB"), None);
        assert_eq!(parse_size_bytes("big"), None);
        assert_eq!(parse_size_bytes(""), None);
    }
}
