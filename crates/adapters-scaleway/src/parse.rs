//! Versioned result adapters for upstream tool output (DISC-03).
//!
//! Shapes accepted here follow the scaleway-cli v2.68.0 source: a tool
//! returns the command result as indented JSON text, and may also carry it
//! as structured content. They are NOT verified against a running server;
//! the fixtures under `tests/fixtures` are synthetic and labelled as such.
//!
//! Anything that does not match an accepted shape is rejected with a
//! `Contract` error. Nothing is guessed, and no mutation follows an
//! unparsed result.

use crate::session::ToolReply;
use rust_decimal::Decimal;
use scwc_application::ports::*;
use scwc_application::redact::sanitize;
use scwc_domain::*;
use serde_json::Value;
use std::collections::BTreeMap;
use std::str::FromStr;

pub const PARSER_VERSION: &str = "v2.68-source-derived";
const NO_OUTPUT: &str = "Command executed successfully (no output)";

/// What a tool-level error (`isError`) means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolFailure {
    /// The addressed resource does not exist.
    NotFound,
    Class(FailureClass),
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Classify a tool-level error from its body (LIFE-04).
///
/// Classification is structural: it looks for the error identifiers the
/// Scaleway SDK puts in the message (`out of stock`, `not found`, …), never
/// for an HTTP status alone. A bare `412`, or anything unrecognized, is
/// ambiguous, and ambiguous never falls back to another candidate.
pub fn classify_tool_error(text: &str) -> ToolFailure {
    let t = text.to_ascii_lowercase();
    if contains_any(&t, &["out of stock", "out_of_stock"]) {
        return ToolFailure::Class(FailureClass::Capacity);
    }
    if contains_any(
        &t,
        &[
            "is not found",
            "not_found",
            "resource not found",
            "unknown resource",
        ],
    ) {
        return ToolFailure::NotFound;
    }
    if contains_any(
        &t,
        &[
            "client not initialized",
            "denied authentication",
            "invalid access key",
            "invalid secret key",
            "authentication",
            "unauthorized",
        ],
    ) {
        return ToolFailure::Class(FailureClass::Authentication);
    }
    if contains_any(
        &t,
        &[
            "insufficient permissions",
            "permission denied",
            "permissions_denied",
            "forbidden",
        ],
    ) {
        return ToolFailure::Class(FailureClass::Permission);
    }
    if contains_any(
        &t,
        &["quota exceeded", "quotas_exceeded", "quota(s) exceeded"],
    ) {
        // A quota on one server type (`cp_servers_type_L4_1_24G has reached
        // its quota`, seen live on 13 December 2026) means this project
        // cannot get one more server of that type. That is the same
        // situation as no stock of the type: the next candidate may still
        // work. Every other quota (volumes, IPs, total servers) would also
        // stop the next candidate, so it stops the deployment.
        if t.contains("cp_servers_type_") {
            return ToolFailure::Class(FailureClass::Capacity);
        }
        return ToolFailure::Class(FailureClass::Policy);
    }
    if contains_any(
        &t,
        &[
            "error parsing arguments",
            "invalid argument",
            "invalid_arguments",
            "unknown argument",
        ],
    ) {
        return ToolFailure::Class(FailureClass::Contract);
    }
    if contains_any(&t, &["deadline exceeded", "timeout", "timed out"]) {
        return ToolFailure::Class(FailureClass::Timeout);
    }
    if contains_any(
        &t,
        &[
            "connection refused",
            "connection reset",
            "no such host",
            "eof",
        ],
    ) {
        return ToolFailure::Class(FailureClass::Network);
    }
    ToolFailure::Class(FailureClass::Ambiguous)
}

fn bad(what: &str, why: &str) -> CloudError {
    CloudError::contract(format!("unexpected upstream result for {what}: {why}"))
}

/// Extract the JSON payload of a successful reply.
pub fn payload(reply: &ToolReply, what: &str) -> Result<Value, CloudError> {
    let text = reply.text.trim();
    if !text.is_empty() && text != NO_OUTPUT {
        return serde_json::from_str(text).map_err(|_| bad(what, "text content is not JSON"));
    }
    match &reply.structured {
        // The server wraps the raw value as {"result": ...}.
        Some(Value::Object(map)) if map.len() == 1 && map.contains_key("result") => {
            match &map["result"] {
                Value::String(s) if s == NO_OUTPUT => Ok(Value::Null),
                other => Ok(other.clone()),
            }
        }
        Some(other) => Ok(other.clone()),
        None => Ok(Value::Null),
    }
}

/// `{"<key>": {...}}` or the bare object.
fn unwrap_object<'a>(v: &'a Value, key: &str, what: &str) -> Result<&'a Value, CloudError> {
    let obj = v.as_object().ok_or_else(|| bad(what, "not an object"))?;
    match obj.get(key) {
        Some(inner) if inner.is_object() && !obj.contains_key("id") => Ok(inner),
        _ => Ok(v),
    }
}

/// A bare array, or `{"<key>": [...]}`.
fn unwrap_list<'a>(v: &'a Value, key: &str, what: &str) -> Result<&'a Vec<Value>, CloudError> {
    match v {
        Value::Array(items) => Ok(items),
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| bad(what, "no list found")),
        _ => Err(bad(what, "neither a list nor an object")),
    }
}

fn str_field<'a>(v: &'a Value, field: &str, what: &str) -> Result<&'a str, CloudError> {
    v.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad(what, &format!("missing string field {field:?}")))
}

fn opt_str(v: &Value, field: &str) -> Option<String> {
    v.get(field).and_then(Value::as_str).map(str::to_owned)
}

fn tags(v: &Value) -> Vec<String> {
    v.get("tags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn id<T>(
    raw: &str,
    make: impl Fn(String) -> Result<T, IdError>,
    what: &str,
) -> Result<T, CloudError> {
    make(raw.to_owned()).map_err(|e| bad(what, &e.to_string()))
}

fn u64_field(v: &Value, field: &str) -> Option<u64> {
    match v.get(field) {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    }
}

fn server_state(raw: &str) -> ServerState {
    match raw {
        "running" => ServerState::Running,
        "stopped" => ServerState::Stopped,
        "stopped in place" | "stopped_in_place" => ServerState::StoppedInPlace,
        "starting" => ServerState::Starting,
        "stopping" => ServerState::Stopping,
        "locked" => ServerState::Locked,
        other => ServerState::Unknown(sanitize(other)),
    }
}

pub fn server(v: &Value) -> Result<ServerObservation, CloudError> {
    let what = "server";
    let s = unwrap_object(v, "server", what)?;
    let mut volumes = Vec::new();
    match s.get("volumes") {
        None | Some(Value::Null) => {}
        // The Instance API returns a map keyed by slot index.
        Some(Value::Object(map)) => {
            let mut slots: Vec<(&String, &Value)> = map.iter().collect();
            slots.sort_by_key(|(k, _)| k.parse::<u32>().unwrap_or(u32::MAX));
            for (slot, vol) in slots {
                volumes.push(AttachedVolume {
                    id: id(str_field(vol, "id", what)?, VolumeId::new, what)?,
                    boot: vol
                        .get("boot")
                        .and_then(Value::as_bool)
                        .unwrap_or(slot == "0"),
                    volume_type: opt_str(vol, "volume_type"),
                });
            }
        }
        Some(Value::Array(items)) => {
            for (i, vol) in items.iter().enumerate() {
                volumes.push(AttachedVolume {
                    id: id(str_field(vol, "id", what)?, VolumeId::new, what)?,
                    boot: vol.get("boot").and_then(Value::as_bool).unwrap_or(i == 0),
                    volume_type: opt_str(vol, "volume_type"),
                });
            }
        }
        Some(_) => return Err(bad(what, "volumes has an unknown shape")),
    }
    let mut public_ips = Vec::new();
    let mut push_ip = |ip: &Value| -> Result<(), CloudError> {
        // Dynamic addresses have no flexible IP ID and are not resources.
        if ip.get("dynamic").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        if let Some(raw) = ip.get("id").and_then(Value::as_str) {
            let pid = id(raw, PublicIpId::new, what)?;
            if !public_ips.iter().any(|p: &AttachedIp| p.id == pid) {
                public_ips.push(AttachedIp {
                    id: pid,
                    address: opt_str(ip, "address"),
                });
            }
        }
        Ok(())
    };
    match s.get("public_ips") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for ip in items {
                push_ip(ip)?;
            }
        }
        Some(_) => return Err(bad(what, "public_ips has an unknown shape")),
    }
    if let Some(ip) = s.get("public_ip").filter(|v| v.is_object()) {
        push_ip(ip)?;
    }
    Ok(ServerObservation {
        id: id(str_field(s, "id", what)?, InstanceId::new, what)?,
        name: opt_str(s, "name").unwrap_or_default(),
        state: server_state(str_field(s, "state", what)?),
        commercial_type: str_field(s, "commercial_type", what)?.to_owned(),
        tags: tags(s),
        volumes,
        public_ips,
    })
}

pub fn servers(v: &Value) -> Result<Vec<ServerObservation>, CloudError> {
    unwrap_list(v, "servers", "server list")?
        .iter()
        .map(server)
        .collect()
}

/// A Block Storage volume.
pub fn block_volume(v: &Value) -> Result<VolumeObservation, CloudError> {
    let what = "volume";
    let s = unwrap_object(v, "volume", what)?;
    let mut attached = None;
    if let Some(refs) = s.get("references").and_then(Value::as_array) {
        for r in refs {
            if r.get("product_resource_type").and_then(Value::as_str) == Some("instance_server")
                && let Some(sid) = r.get("product_resource_id").and_then(Value::as_str)
            {
                attached = Some(id(sid, InstanceId::new, what)?);
            }
        }
    }
    let parent_snapshot = s
        .get("parent_snapshot_id")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(|p| id(p, SnapshotId::new, what))
        .transpose()?;
    Ok(VolumeObservation {
        id: id(str_field(s, "id", what)?, VolumeId::new, what)?,
        name: opt_str(s, "name").unwrap_or_default(),
        tags: tags(s),
        size_bytes: u64_field(s, "size"),
        volume_type: opt_str(s, "type"),
        status: str_field(s, "status", what)?.to_owned(),
        attached_server: attached,
        parent_snapshot,
    })
}

pub fn block_volumes(v: &Value) -> Result<Vec<VolumeObservation>, CloudError> {
    unwrap_list(v, "volumes", "volume list")?
        .iter()
        .map(block_volume)
        .collect()
}

/// A legacy Instance volume (local storage).
pub fn instance_volume(v: &Value) -> Result<VolumeObservation, CloudError> {
    let what = "instance volume";
    let s = unwrap_object(v, "volume", what)?;
    let attached = s
        .get("server")
        .filter(|x| x.is_object())
        .and_then(|x| x.get("id"))
        .and_then(Value::as_str)
        .map(|sid| id(sid, InstanceId::new, what))
        .transpose()?;
    Ok(VolumeObservation {
        id: id(str_field(s, "id", what)?, VolumeId::new, what)?,
        name: opt_str(s, "name").unwrap_or_default(),
        tags: tags(s),
        size_bytes: u64_field(s, "size"),
        volume_type: opt_str(s, "volume_type"),
        status: opt_str(s, "state").unwrap_or_else(|| "unknown".to_owned()),
        attached_server: attached,
        parent_snapshot: None,
    })
}

pub fn instance_volumes(v: &Value) -> Result<Vec<VolumeObservation>, CloudError> {
    unwrap_list(v, "volumes", "instance volume list")?
        .iter()
        .map(instance_volume)
        .collect()
}

pub fn snapshot(v: &Value) -> Result<SnapshotObservation, CloudError> {
    let what = "snapshot";
    let s = unwrap_object(v, "snapshot", what)?;
    let parent_volume = s
        .get("parent_volume")
        .filter(|p| p.is_object())
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
        .map(|p| id(p, VolumeId::new, what))
        .transpose()?;
    Ok(SnapshotObservation {
        id: id(str_field(s, "id", what)?, SnapshotId::new, what)?,
        name: opt_str(s, "name").unwrap_or_default(),
        tags: tags(s),
        size_bytes: u64_field(s, "size"),
        status: str_field(s, "status", what)?.to_owned(),
        parent_volume,
        storage_class: opt_str(s, "class"),
    })
}

pub fn snapshots(v: &Value) -> Result<Vec<SnapshotObservation>, CloudError> {
    unwrap_list(v, "snapshots", "snapshot list")?
        .iter()
        .map(snapshot)
        .collect()
}

pub fn ip(v: &Value) -> Result<IpObservation, CloudError> {
    let what = "ip";
    let s = unwrap_object(v, "ip", what)?;
    let address = match s.get("address").and_then(Value::as_str) {
        None | Some("") => None,
        Some(raw) => {
            // Routed IPv6 prefixes are not IPv4 addresses; they are ignored.
            raw.split('/').next().and_then(|a| a.parse().ok())
        }
    };
    let attached_server = s
        .get("server")
        .filter(|x| x.is_object())
        .and_then(|x| x.get("id"))
        .and_then(Value::as_str)
        .map(|sid| id(sid, InstanceId::new, what))
        .transpose()?;
    Ok(IpObservation {
        id: id(str_field(s, "id", what)?, PublicIpId::new, what)?,
        address,
        tags: tags(s),
        attached_server,
    })
}

pub fn ips(v: &Value) -> Result<Vec<IpObservation>, CloudError> {
    unwrap_list(v, "ips", "ip list")?.iter().map(ip).collect()
}

pub fn project(v: &Value) -> Result<(String, Option<String>), CloudError> {
    let what = "project";
    let s = unwrap_object(v, "project", what)?;
    Ok((
        str_field(s, "id", what)?.to_owned(),
        opt_str(s, "organization_id"),
    ))
}

fn availability(raw: &str) -> Availability {
    match raw {
        "available" => Availability::Available,
        // `low_stock` and `out_of_stock` are the values observed live
        // (scw 2.68.0); `scarce` and `shortage` are the Instance API names.
        "scarce" | "low_stock" => Availability::Scarce,
        "shortage" | "out_of_stock" => Availability::OutOfStock,
        _ => Availability::Unknown,
    }
}

fn decimal_from(v: &Value) -> Option<Decimal> {
    match v {
        // Go through the textual form so no binary float rounding sneaks in.
        Value::Number(n) => Decimal::from_str(&n.to_string()).ok(),
        Value::String(s) => Decimal::from_str(s).ok(),
        _ => None,
    }
}

/// Entries of a product listing: either a list of objects with a `name`,
/// or a map from name to object (possibly under `servers`).
fn named_entries(v: &Value, what: &str) -> Result<Vec<(String, Value)>, CloudError> {
    let inner = match v {
        Value::Object(map) => match map.get("servers") {
            Some(x) if x.is_object() || x.is_array() => x,
            _ => v,
        },
        _ => v,
    };
    match inner {
        Value::Array(items) => items
            .iter()
            .map(|i| Ok((str_field(i, "name", what)?.to_owned(), i.clone())))
            .collect(),
        Value::Object(map) => Ok(map
            .iter()
            .filter(|(_, x)| x.is_object())
            .map(|(k, x)| (k.clone(), x.clone()))
            .collect()),
        _ => Err(bad(what, "neither a list nor a map")),
    }
}

/// Every server type of the product list, with its size.
pub fn product_catalog(listing: &Value) -> Result<Vec<ProductSpec>, CloudError> {
    let mut out = Vec::new();
    for (name, entry) in named_entries(listing, "server types")? {
        let Ok(commercial_type) = CommercialType::new(name) else {
            continue;
        };
        let hourly_rate = match entry.get("hourly_price") {
            Some(price) if price.is_object() => money(price, "server type hourly price")
                .ok()
                .filter(|m| !m.amount.is_sign_negative()),
            other => other
                .and_then(decimal_from)
                .filter(|d| !d.is_sign_negative())
                .and_then(|d| {
                    Money::new(d, Currency::new("EUR").ok()?, TaxTreatment::Excluded).ok()
                }),
        };
        out.push(ProductSpec {
            commercial_type,
            architecture: opt_str(&entry, "arch"),
            // `cpu` is what scw 2.68.0 returns; `ncpus` is the Instance API name.
            vcpus: u64_field(&entry, "cpu")
                .or_else(|| u64_field(&entry, "ncpus"))
                .and_then(|n| u32::try_from(n).ok()),
            ram_bytes: u64_field(&entry, "ram"),
            gpu_count: u64_field(&entry, "gpu").and_then(|g| u32::try_from(g).ok()),
            availability: entry
                .get("availability")
                .and_then(Value::as_str)
                .map_or(Availability::Unknown, availability),
            hourly_rate,
        });
    }
    Ok(out)
}

/// Merge the product list and the availability map into product info for
/// the requested types. Rates are in EUR excluding tax, as the Instance
/// API reports `hourly_price`.
pub fn products(
    listing: Option<&Value>,
    availability_map: Option<&Value>,
    types: &[CommercialType],
) -> Result<BTreeMap<CommercialType, ProductInfo>, CloudError> {
    let mut out: BTreeMap<CommercialType, ProductInfo> = BTreeMap::new();
    if let Some(v) = listing {
        for (name, entry) in named_entries(v, "server types")? {
            let Some(ct) = types.iter().find(|t| t.as_str() == name) else {
                continue;
            };
            // Observed live (scw 2.68.0): `hourly_price` is a Money object
            // `{currency_code, units, nanos}`. A bare number is the older
            // Instance API shape and is read as EUR.
            let hourly_rate = match entry.get("hourly_price") {
                Some(price) if price.is_object() => money(price, "server type hourly price")
                    .ok()
                    .filter(|m| !m.amount.is_sign_negative()),
                other => other
                    .and_then(decimal_from)
                    .filter(|d| !d.is_sign_negative())
                    .and_then(|d| {
                        Money::new(d, Currency::new("EUR").ok()?, TaxTreatment::Excluded).ok()
                    }),
            };
            out.insert(
                ct.clone(),
                ProductInfo {
                    availability: entry
                        .get("availability")
                        .and_then(Value::as_str)
                        .map_or(Availability::Unknown, availability),
                    hourly_rate,
                    architecture: opt_str(&entry, "arch"),
                    gpu_count: u64_field(&entry, "gpu").and_then(|g| u32::try_from(g).ok()),
                },
            );
        }
    }
    if let Some(v) = availability_map {
        for (name, entry) in named_entries(v, "server type availability")? {
            let Some(ct) = types.iter().find(|t| t.as_str() == name) else {
                continue;
            };
            let a = entry
                .get("availability")
                .and_then(Value::as_str)
                .map_or(Availability::Unknown, availability);
            out.entry(ct.clone())
                .and_modify(|p| p.availability = a)
                .or_insert(ProductInfo {
                    availability: a,
                    hourly_rate: None,
                    architecture: None,
                    gpu_count: None,
                });
        }
    }
    Ok(out)
}

/// A Scaleway `Money` object: `{currency_code, units, nanos}`.
fn money(v: &Value, what: &str) -> Result<Money, CloudError> {
    let currency = Currency::new(str_field(v, "currency_code", what)?)
        .map_err(|e| bad(what, &e.to_string()))?;
    let units = match v.get("units") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.parse().ok(),
        None => Some(0),
        _ => None,
    }
    .ok_or_else(|| bad(what, "units is not an integer"))?;
    let nanos = match v.get("nanos") {
        Some(Value::Number(n)) => n.as_i64(),
        None | Some(Value::Null) => Some(0),
        _ => None,
    }
    .ok_or_else(|| bad(what, "nanos is not an integer"))?;
    let amount = Decimal::from(units) + Decimal::new(nanos, 9);
    // Provider-reported consumption is reported excluding tax.
    Money::new(amount, currency, TaxTreatment::Excluded).map_err(|e| bad(what, &e.to_string()))
}

pub fn consumption(v: &Value, period: &str) -> Result<ConsumptionReport, CloudError> {
    let what = "consumption";
    let items = unwrap_list(v, "consumptions", what)?;
    let mut lines = Vec::new();
    for item in items {
        let value = item
            .get("value")
            .filter(|x| x.is_object())
            .ok_or_else(|| bad(what, "line without a value"))?;
        lines.push(ConsumptionLine {
            category: opt_str(item, "category_name").unwrap_or_else(|| "uncategorized".to_owned()),
            product: opt_str(item, "product_name"),
            project: opt_str(item, "project_id").filter(|p| !p.is_empty()),
            money: money(value, what)?,
            quantity: opt_str(item, "billed_quantity"),
            unit: opt_str(item, "unit"),
        });
    }
    Ok(ConsumptionReport {
        period: period.to_owned(),
        lines,
        updated_at: v
            .as_object()
            .and_then(|o| o.get("updated_at"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_quota_on_one_server_type_falls_back_and_any_other_quota_stops() {
        assert_eq!(
            classify_tool_error(
                "cannot create the server: scaleway-sdk-go: quota exceeded(s): \
                 cp_servers_type_L4_1_24G has reached its quota (2/2)"
            ),
            ToolFailure::Class(FailureClass::Capacity)
        );
        assert_eq!(
            classify_tool_error(
                "scaleway-sdk-go: quota exceeded(s): cp_volumes has reached its quota (10/10)"
            ),
            ToolFailure::Class(FailureClass::Policy)
        );
    }

    #[test]
    fn capacity_is_recognized_by_its_identifier_not_by_status() {
        assert_eq!(
            classify_tool_error("Error: scaleway-sdk-go: resource L40S-1-48G is out of stock"),
            ToolFailure::Class(FailureClass::Capacity)
        );
        assert_eq!(
            classify_tool_error(
                "Error: http error 412 Precondition Failed: {\"type\":\"out_of_stock\"}"
            ),
            ToolFailure::Class(FailureClass::Capacity)
        );
        // Not every 412 is a stock failure: without the identifier it is
        // ambiguous, and ambiguous never tries another candidate.
        assert_eq!(
            classify_tool_error("Error: http error 412 Precondition Failed: resource_not_usable"),
            ToolFailure::Class(FailureClass::Ambiguous)
        );
        assert_eq!(
            classify_tool_error("Error: something nobody has seen before"),
            ToolFailure::Class(FailureClass::Ambiguous)
        );
    }

    #[test]
    fn other_classes() {
        assert_eq!(
            classify_tool_error("Error: scaleway-sdk-go: resource server with ID x is not found"),
            ToolFailure::NotFound
        );
        assert_eq!(
            classify_tool_error("Error: scaleway-sdk-go: insufficient permissions: write instance"),
            ToolFailure::Class(FailureClass::Permission)
        );
        assert_eq!(
            classify_tool_error("Error: client not initialized - check SCW credentials"),
            ToolFailure::Class(FailureClass::Authentication)
        );
        assert_eq!(
            classify_tool_error("Error parsing arguments: unknown argument 'x'"),
            ToolFailure::Class(FailureClass::Contract)
        );
    }

    #[test]
    fn payload_prefers_text_and_unwraps_structured() {
        let reply = ToolReply {
            is_error: false,
            text: "{\"id\": \"a\"}".into(),
            structured: Some(json!({"result": {"id": "b"}})),
        };
        assert_eq!(payload(&reply, "x").unwrap()["id"], "a");
        let reply = ToolReply {
            is_error: false,
            text: String::new(),
            structured: Some(json!({"result": {"id": "b"}})),
        };
        assert_eq!(payload(&reply, "x").unwrap()["id"], "b");
        let reply = ToolReply {
            is_error: false,
            text: NO_OUTPUT.into(),
            structured: None,
        };
        assert_eq!(payload(&reply, "x").unwrap(), Value::Null);
        let reply = ToolReply {
            is_error: false,
            text: "<html>".into(),
            structured: None,
        };
        assert!(payload(&reply, "x").is_err());
    }

    #[test]
    fn malformed_and_unknown_shapes_are_rejected() {
        assert!(server(&json!({"name": "no id"})).is_err());
        assert!(server(&json!("text")).is_err());
        assert!(
            server(&json!({"id": "a", "state": "running", "commercial_type": "X", "volumes": 7}))
                .is_err()
        );
        assert!(servers(&json!({"unexpected": []})).is_err());
        assert!(block_volume(&json!({"id": "v"})).is_err());
        assert!(ip(&json!({"address": "1.2.3.4"})).is_err());
        // An ID with a control character is refused, not passed on.
        assert!(
            server(&json!({"id": "a\nb", "state": "running", "commercial_type": "X"})).is_err()
        );
    }

    #[test]
    fn money_uses_units_and_nanos_exactly() {
        let report = consumption(
            &json!({"consumptions": [
                {"value": {"currency_code": "EUR", "units": 12, "nanos": 340000000},
                 "category_name": "Compute", "product_name": "L40S-1-48G", "project_id": "p"}
            ], "updated_at": "2026-12-12T08:00:00Z"}),
            "2026-12",
        )
        .unwrap();
        assert_eq!(report.lines[0].money.amount, Decimal::new(1234, 2));
        assert_eq!(report.lines[0].money.currency.as_str(), "EUR");
        assert_eq!(report.updated_at.as_deref(), Some("2026-12-12T08:00:00Z"));
        assert!(consumption(&json!({"consumptions": [{"category_name": "x"}]}), "p").is_err());
    }

    /// Shape recorded from a live `instance_server-type_list` call
    /// (scw 2.68.0, fr-par-2, 12 December 2026).
    #[test]
    fn fin_04_hourly_price_is_read_from_the_live_money_object() {
        let listing = json!([
            {"arch": "x64", "availability": "low_stock", "gpu": 1, "name": "L40S-1-48G",
             "hourly_price": {"currency_code": "EUR", "nanos": 469880000, "units": 1}},
            {"arch": "x64", "availability": "available", "gpu": 0, "name": "PLAY2-PICO",
             "hourly_price": {"currency_code": "EUR", "nanos": 14280000, "units": 0}}
        ]);
        let types = [
            CommercialType::new("L40S-1-48G").unwrap(),
            CommercialType::new("PLAY2-PICO").unwrap(),
        ];
        let out = products(Some(&listing), None, &types).unwrap();
        let rate = |i: usize| out[&types[i]].hourly_rate.clone().unwrap();
        assert_eq!(rate(0).amount.normalize().to_string(), "1.46988");
        assert_eq!(rate(1).amount.normalize().to_string(), "0.01428");
        assert_eq!(rate(0).currency.as_str(), "EUR");
        assert_eq!(out[&types[0]].gpu_count, Some(1));
        assert_eq!(out[&types[0]].availability, Availability::Scarce);
        assert_eq!(availability("out_of_stock"), Availability::OutOfStock);
    }

    #[test]
    fn product_catalog_reads_size_architecture_price_and_stock() {
        // Shape observed live (scw 2.68.0, fr-par-2, 13 December 2026).
        let listing = json!([
            {"name": "BASIC2-A8C-16G", "arch": "arm64", "cpu": 8, "ram": 17179869184u64, "gpu": 0,
             "availability": "available",
             "hourly_price": {"currency_code": "EUR", "units": 0, "nanos": 103000000}},
            {"name": "L4-1-24G", "arch": "x64", "ncpus": 8, "ram": 51539607552u64, "gpu": 1,
             "availability": "out_of_stock",
             "hourly_price": {"currency_code": "EUR", "units": 0, "nanos": 787500000}},
        ]);
        let specs = product_catalog(&listing).unwrap();
        assert_eq!(specs.len(), 2);
        let arm = &specs[0];
        assert_eq!(arm.commercial_type.as_str(), "BASIC2-A8C-16G");
        assert_eq!(arm.architecture.as_deref(), Some("arm64"));
        assert_eq!((arm.vcpus, arm.ram_bytes), (Some(8), Some(17_179_869_184)));
        assert_eq!(arm.availability, Availability::Available);
        assert_eq!(
            arm.hourly_rate
                .as_ref()
                .unwrap()
                .amount
                .normalize()
                .to_string(),
            "0.103"
        );
        assert_eq!(specs[1].gpu_count, Some(1));
    }
}
