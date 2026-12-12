//! Verified capability registry (DISC-03, INV-4).
//!
//! The table below states what this adapter *expects*: one upstream tool
//! per logical operation and the input properties it would send. It was
//! derived from the scaleway-cli v2.68.0 source and command reference, and
//! it has NOT been verified against a running server.
//!
//! Nothing in the table is ever used on trust. At runtime every entry is
//! checked against the tool list and input schemas the installed server
//! actually returns. A tool that is absent, or whose schema drifted, makes
//! the operation `Missing`, and workflows that need it fail in preflight.

use crate::session::ToolDescriptor;
use scwc_application::ports::{CloudError, LogicalOp, MarkerSupport};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Separator used to pass a list through [`Registry::arguments`].
pub const LIST_SEPARATOR: char = '\u{1f}';

pub const CONTRACT_SOURCE: &str = "scaleway-cli v2.68.0 source and command reference (checked here against the discovered schemas; call results are not verified live)";

/// Auxiliary tools the adapter uses when present. They are not logical
/// operations of the product.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AuxOp {
    /// Legacy Instance volumes (local storage). Needed to rule out a local
    /// volume before a block volume is declared absent.
    InstanceVolumeGet,
    InstanceVolumeList,
    InstanceVolumeDelete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    Op(LogicalOp),
    Aux(AuxOp),
}

pub struct ToolContract {
    pub key: Key,
    pub tool: &'static str,
    /// Properties this adapter always sends. Each must exist in the schema.
    pub sends: &'static [&'static str],
    /// Properties this adapter sends when the schema has them.
    pub optional: &'static [&'static str],
}

const fn op(
    op: LogicalOp,
    tool: &'static str,
    sends: &'static [&'static str],
    optional: &'static [&'static str],
) -> ToolContract {
    ToolContract {
        key: Key::Op(op),
        tool,
        sends,
        optional,
    }
}

pub const CONTRACTS: &[ToolContract] = &[
    op(
        LogicalOp::ScopeProjectGet,
        "account_project_get",
        &["project-id"],
        &[],
    ),
    op(
        LogicalOp::ProductsList,
        "instance_server-type_list",
        &["zone"],
        &[],
    ),
    op(
        LogicalOp::ProductsAvailability,
        "instance_server-type_get",
        &["zone"],
        &[],
    ),
    op(
        LogicalOp::ServerList,
        "instance_server_list",
        &["zone", "project-id"],
        &[],
    ),
    op(
        LogicalOp::ServerGet,
        "instance_server_get",
        &["server-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::ServerCreate,
        "instance_server_create",
        &[
            "image",
            "type",
            "name",
            "ip",
            "dynamic-ip-required",
            "stopped",
            "zone",
            "project-id",
        ],
        // `root-volume` is sent for snapshot boots. `tags` is used only when
        // the schema exposes a plain `tags` property (see marker support).
        &["root-volume", "tags"],
    ),
    op(
        LogicalOp::ServerStart,
        "instance_server_start",
        &["server-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::ServerStop,
        "instance_server_stop",
        &["server-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::ServerDelete,
        "instance_server_delete",
        // No cascade: volumes and IPs are deleted by their own verified steps.
        &["server-id", "with-volumes", "with-ip", "zone"],
        &[],
    ),
    op(
        LogicalOp::ServerAttachVolume,
        "instance_server_attach-volume",
        &["server-id", "volume-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::ServerDetachVolume,
        "instance_server_detach-volume",
        &["server-id", "volume-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::IpList,
        "instance_ip_list",
        &["zone", "project-id"],
        &[],
    ),
    op(LogicalOp::IpGet, "instance_ip_get", &["ip", "zone"], &[]),
    op(
        LogicalOp::IpAllocate,
        "instance_ip_create",
        &["zone", "project-id"],
        &["server", "type", "tags"],
    ),
    op(
        LogicalOp::IpAttach,
        "instance_ip_attach",
        &["ip", "server-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::IpDelete,
        "instance_ip_delete",
        &["ip", "zone"],
        &[],
    ),
    op(
        LogicalOp::SnapshotList,
        "block_snapshot_list",
        &["zone", "project-id"],
        &[],
    ),
    op(
        LogicalOp::SnapshotGet,
        "block_snapshot_get",
        &["snapshot-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::SnapshotCreate,
        "block_snapshot_create",
        &["volume-id", "name", "project-id", "zone"],
        &["tags"],
    ),
    op(
        LogicalOp::SnapshotDelete,
        "block_snapshot_delete",
        &["snapshot-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::VolumeList,
        "block_volume_list",
        &["zone", "project-id"],
        &[],
    ),
    op(
        LogicalOp::VolumeGet,
        "block_volume_get",
        &["volume-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::VolumeRestore,
        "block_volume_create",
        &[
            "name",
            "perf-iops",
            "project-id",
            "from-snapshot.snapshot-id",
            "zone",
        ],
        &["tags"],
    ),
    op(
        LogicalOp::VolumeDelete,
        "block_volume_delete",
        &["volume-id", "zone"],
        &[],
    ),
    op(
        LogicalOp::VolumeLabel,
        "block_volume_update",
        &["volume-id", "name", "zone"],
        &[],
    ),
    op(
        LogicalOp::BillingConsumption,
        "billing_consumption_list",
        &["billing-period", "organization-id"],
        &["project-id"],
    ),
    ToolContract {
        key: Key::Aux(AuxOp::InstanceVolumeGet),
        tool: "instance_volume_get",
        sends: &["volume-id", "zone"],
        optional: &[],
    },
    ToolContract {
        key: Key::Aux(AuxOp::InstanceVolumeList),
        tool: "instance_volume_list",
        sends: &["zone", "project-id"],
        optional: &[],
    },
    ToolContract {
        key: Key::Aux(AuxOp::InstanceVolumeDelete),
        tool: "instance_volume_delete",
        sends: &["volume-id", "zone"],
        optional: &[],
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTool {
    pub name: String,
    pub properties: BTreeMap<String, Value>,
    pub required: BTreeSet<String>,
    pub closed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registry {
    pub tools: BTreeMap<Key, ResolvedTool>,
    pub missing: BTreeMap<Key, String>,
    pub discovered: usize,
    /// SHA-256 over the discovered tool names and input schemas.
    pub schema_hash: String,
}

fn resolve(contract: &ToolContract, discovered: &[ToolDescriptor]) -> Result<ResolvedTool, String> {
    let tool = discovered
        .iter()
        .find(|t| t.name == contract.tool)
        .ok_or_else(|| format!("tool {} was not discovered", contract.tool))?;
    let schema = tool
        .input_schema
        .as_object()
        .ok_or_else(|| format!("{}: input schema is not an object", contract.tool))?;
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err(format!(
            "{}: input schema type is not \"object\"",
            contract.tool
        ));
    }
    let properties: BTreeMap<String, Value> = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| p.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    for p in contract.sends {
        if !properties.contains_key(*p) {
            return Err(format!(
                "{}: schema drift, property {p:?} is not in the discovered schema",
                contract.tool
            ));
        }
    }
    let required: BTreeSet<String> = match schema.get("required") {
        None | Some(Value::Null) => BTreeSet::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| format!("{}: malformed \"required\" list", contract.tool))?,
        Some(_) => return Err(format!("{}: malformed \"required\" list", contract.tool)),
    };
    for r in &required {
        let known = contract.sends.contains(&r.as_str()) || contract.optional.contains(&r.as_str());
        if !known {
            return Err(format!(
                "{}: schema drift, new required property {r:?} is unknown to this adapter",
                contract.tool
            ));
        }
    }
    Ok(ResolvedTool {
        name: tool.name.clone(),
        properties,
        required,
        closed: schema.get("additionalProperties") == Some(&Value::Bool(false)),
    })
}

pub fn schema_hash(discovered: &[ToolDescriptor]) -> String {
    let mut sorted: Vec<&ToolDescriptor> = discovered.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut hasher = Sha256::new();
    for t in sorted {
        hasher.update(t.name.as_bytes());
        hasher.update([0]);
        // serde_json maps are ordered by key, so this is canonical.
        hasher.update(t.input_schema.to_string().as_bytes());
        hasher.update([0]);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Registry {
    pub fn build(discovered: &[ToolDescriptor]) -> Self {
        let mut registry = Registry {
            discovered: discovered.len(),
            schema_hash: schema_hash(discovered),
            ..Default::default()
        };
        for contract in CONTRACTS {
            match resolve(contract, discovered) {
                Ok(tool) => {
                    registry.tools.insert(contract.key, tool);
                }
                Err(reason) => {
                    registry.missing.insert(contract.key, reason);
                }
            }
        }
        registry
    }

    /// Merge another session's registry (sessions expose different tools).
    pub fn merge(&mut self, other: &Registry) {
        for (k, v) in &other.tools {
            self.tools.insert(*k, v.clone());
            self.missing.remove(k);
        }
        for (k, v) in &other.missing {
            if self.tools.contains_key(k) {
                continue;
            }
            // A session that saw the tool and found drift knows more than a
            // session whose filters hid the tool.
            match self.missing.get(k) {
                Some(existing) if !existing.contains("was not discovered") => {}
                _ => {
                    self.missing.insert(*k, v.clone());
                }
            }
        }
    }

    pub fn has(&self, key: Key) -> bool {
        self.tools.contains_key(&key)
    }

    pub fn has_property(&self, key: Key, property: &str) -> bool {
        self.tools
            .get(&key)
            .is_some_and(|t| t.properties.contains_key(property))
    }

    /// Whether a plain `tags` property can carry the marker (CAT-05). An
    /// indexed `tags.{index}` property cannot be addressed through a closed
    /// schema, so it does not count.
    pub fn marker_support(&self) -> MarkerSupport {
        let plain_tags = |op: LogicalOp| {
            self.tools
                .get(&Key::Op(op))
                .and_then(|t| t.properties.get("tags"))
                .is_some_and(|p| p.get("type").and_then(Value::as_str) == Some("array"))
        };
        MarkerSupport {
            server_tags: plain_tags(LogicalOp::ServerCreate),
            ip_tags: plain_tags(LogicalOp::IpAllocate),
            volume_tags: plain_tags(LogicalOp::VolumeRestore),
            snapshot_tags: plain_tags(LogicalOp::SnapshotCreate),
        }
    }

    /// Build validated arguments for one call (DISC-03: validate before
    /// sending). Every key must be in the discovered schema, every required
    /// property must be present, and enum values must match.
    pub fn arguments(
        &self,
        key: Key,
        pairs: &[(&str, String)],
    ) -> Result<(String, Map<String, Value>), CloudError> {
        let Some(tool) = self.tools.get(&key) else {
            let reason = self
                .missing
                .get(&key)
                .cloned()
                .unwrap_or_else(|| "operation is not available in this session".to_owned());
            return Err(CloudError::contract(format!(
                "upstream operation is unsupported: {reason}"
            )));
        };
        let mut args = Map::new();
        for (name, value) in pairs {
            let Some(schema) = tool.properties.get(*name) else {
                return Err(CloudError::contract(format!(
                    "{}: argument {name:?} is not in the discovered schema",
                    tool.name
                )));
            };
            if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
                && !allowed.iter().any(|a| a.as_str() == Some(value.as_str()))
            {
                return Err(CloudError::contract(format!(
                    "{}: value of {name:?} is not one of the values the schema allows",
                    tool.name
                )));
            }
            let json = match schema.get("type").and_then(Value::as_str) {
                Some("boolean") => match value.as_str() {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    _ => {
                        return Err(CloudError::contract(format!(
                            "{}: {name:?} must be a boolean",
                            tool.name
                        )));
                    }
                },
                Some("string") | None => Value::String(value.clone()),
                // Lists travel as one string joined with the unit separator.
                Some("array") => Value::Array(
                    value
                        .split(LIST_SEPARATOR)
                        .filter(|v| !v.is_empty())
                        .map(|v| Value::String(v.to_owned()))
                        .collect(),
                ),
                Some(other) => {
                    return Err(CloudError::contract(format!(
                        "{}: property {name:?} has unsupported schema type {other:?}",
                        tool.name
                    )));
                }
            };
            args.insert((*name).to_owned(), json);
        }
        for r in &tool.required {
            if !args.contains_key(r) {
                return Err(CloudError::contract(format!(
                    "{}: required argument {r:?} is not provided",
                    tool.name
                )));
            }
        }
        Ok((tool.name.clone(), args))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, props: &[&str], required: &[&str]) -> ToolDescriptor {
        let properties: Map<String, Value> = props
            .iter()
            .map(|p| ((*p).to_owned(), json!({"type": "string"})))
            .collect();
        ToolDescriptor {
            name: name.to_owned(),
            description: String::new(),
            input_schema: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }),
            read_only_hint: None,
            meta: Default::default(),
        }
    }

    #[test]
    fn discovered_tool_with_matching_schema_is_supported() {
        let r = Registry::build(&[tool(
            "instance_server_get",
            &["server-id", "zone"],
            &["server-id"],
        )]);
        assert!(r.has(Key::Op(LogicalOp::ServerGet)));
        assert!(!r.has(Key::Op(LogicalOp::ServerCreate)));
        assert!(r.missing[&Key::Op(LogicalOp::ServerCreate)].contains("not discovered"));
        let (name, args) = r
            .arguments(
                Key::Op(LogicalOp::ServerGet),
                &[("server-id", "abc".into()), ("zone", "fr-par-2".into())],
            )
            .unwrap();
        assert_eq!(name, "instance_server_get");
        assert_eq!(args["server-id"], "abc");
    }

    #[test]
    fn schema_drift_makes_the_operation_missing() {
        // A property this adapter sends has disappeared.
        let r = Registry::build(&[tool("instance_server_get", &["id", "zone"], &[])]);
        assert!(r.missing[&Key::Op(LogicalOp::ServerGet)].contains("schema drift"));
        // A new required property appeared.
        let r = Registry::build(&[tool(
            "instance_server_get",
            &["server-id", "zone", "tenant"],
            &["tenant"],
        )]);
        assert!(r.missing[&Key::Op(LogicalOp::ServerGet)].contains("new required property"));
        // The schema is not an object at all.
        let mut t = tool("instance_server_get", &["server-id", "zone"], &[]);
        t.input_schema = json!("nope");
        let r = Registry::build(&[t]);
        assert!(r.missing.contains_key(&Key::Op(LogicalOp::ServerGet)));
    }

    #[test]
    fn arguments_are_validated_before_sending() {
        let mut t = tool(
            "instance_server_delete",
            &["server-id", "with-volumes", "with-ip", "zone"],
            &["server-id"],
        );
        t.input_schema["properties"]["with-volumes"] =
            json!({"type": "string", "enum": ["none", "local", "block", "root", "all"]});
        let r = Registry::build(&[t]);
        let key = Key::Op(LogicalOp::ServerDelete);
        // Unknown property.
        assert!(
            r.arguments(key, &[("server-id", "a".into()), ("force", "true".into())])
                .is_err()
        );
        // Missing required property.
        assert!(r.arguments(key, &[("zone", "fr-par-2".into())]).is_err());
        // Value outside the enum.
        assert!(
            r.arguments(
                key,
                &[
                    ("server-id", "a".into()),
                    ("with-volumes", "everything".into())
                ]
            )
            .is_err()
        );
        assert!(
            r.arguments(
                key,
                &[("server-id", "a".into()), ("with-volumes", "none".into())]
            )
            .is_ok()
        );
        // Unsupported operation.
        let e = r
            .arguments(Key::Op(LogicalOp::ServerCreate), &[])
            .unwrap_err();
        assert!(e.message.contains("unsupported"));
    }

    #[test]
    fn only_a_plain_tags_property_counts_as_marker_support() {
        let base = [
            "image",
            "type",
            "name",
            "ip",
            "dynamic-ip-required",
            "stopped",
            "zone",
            "project-id",
        ];
        let mut indexed = base.to_vec();
        indexed.push("tags.{index}");
        let r = Registry::build(&[tool("instance_server_create", &indexed, &[])]);
        assert!(!r.marker_support().server_tags);
        let mut plain = base.to_vec();
        plain.push("tags");
        let mut t = tool("instance_server_create", &plain, &[]);
        // A plain string property still cannot carry a list.
        assert!(!Registry::build(&[t.clone()]).marker_support().server_tags);
        t.input_schema["properties"]["tags"] =
            json!({"type": "array", "items": {"type": "string"}});
        let r = Registry::build(&[t]);
        assert!(r.marker_support().server_tags);
        let (_, args) = r
            .arguments(
                Key::Op(LogicalOp::ServerCreate),
                &[("tags", format!("a{LIST_SEPARATOR}b"))],
            )
            .unwrap();
        assert_eq!(args["tags"], json!(["a", "b"]));
    }

    #[test]
    fn schema_hash_changes_with_any_schema_change() {
        let a = [tool("instance_server_get", &["server-id", "zone"], &[])];
        let b = [tool(
            "instance_server_get",
            &["server-id", "zone", "x"],
            &[],
        )];
        assert_ne!(schema_hash(&a), schema_hash(&b));
        // Order of discovery does not matter.
        let two = [a[0].clone(), tool("instance_ip_get", &["ip", "zone"], &[])];
        let rev = [two[1].clone(), two[0].clone()];
        assert_eq!(schema_hash(&two), schema_hash(&rev));
    }
}
