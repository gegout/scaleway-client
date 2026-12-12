//! A fake upstream Scaleway MCP server (QA-03).
//!
//! The tool list below is SYNTHETIC. It mirrors how scaleway-cli v2.68.0
//! derives tools from CLI commands (`namespace_resource_verb`, flat string
//! properties in kebab-case, `additionalProperties: false`), but it was
//! written by hand from the source and command reference. It is not a
//! recording of a real server and must never be presented as one.

pub use scwc_adapters_scaleway::SessionKind;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

/// One scripted answer of a fake tool.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// Success: the value as indented JSON text plus structured content.
    Json(Value),
    /// Success with arbitrary text (used for malformed results).
    Text(String),
    /// Tool-level error (`isError: true`).
    Error(String),
    /// Never answer.
    Hang,
    /// Close the connection without answering.
    Drop,
}

/// (namespace, resource, verb, properties, required, read-only)
type ToolRow = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    bool,
);

const SYNTHETIC_TOOLS: &[ToolRow] = &[
    ("account", "project", "get", &["project-id"], &[], true),
    (
        "account",
        "project",
        "list",
        &["name", "organization-id"],
        &[],
        true,
    ),
    (
        "instance",
        "server-type",
        "list",
        &["page-token", "page-size", "zone"],
        &[],
        true,
    ),
    ("instance", "server-type", "get", &["zone"], &[], true),
    (
        "instance",
        "server",
        "list",
        &["project-id", "name", "state", "organization-id", "zone"],
        &[],
        true,
    ),
    (
        "instance",
        "server",
        "get",
        &["server-id", "zone"],
        &["server-id"],
        true,
    ),
    (
        "instance",
        "server",
        "create",
        &[
            "image",
            "type",
            "name",
            "root-volume",
            "additional-volumes.{index}",
            "ip",
            "dynamic-ip-required",
            "tags.{index}",
            "ipv6",
            "stopped",
            "security-group-id",
            "placement-group-id",
            "cloud-init",
            "boot-type",
            "project-id",
            "zone",
            "organization-id",
        ],
        &["image", "type"],
        false,
    ),
    (
        "instance",
        "server",
        "start",
        &["server-id", "zone"],
        &["server-id"],
        false,
    ),
    (
        "instance",
        "server",
        "stop",
        &["server-id", "zone"],
        &["server-id"],
        false,
    ),
    (
        "instance",
        "server",
        "delete",
        &[
            "server-id",
            "with-volumes",
            "with-ip",
            "force-shutdown",
            "zone",
        ],
        &["server-id"],
        false,
    ),
    (
        "instance",
        "server",
        "terminate",
        &["server-id", "with-ip", "with-block", "zone"],
        &["server-id"],
        false,
    ),
    (
        "instance",
        "server",
        "attach-volume",
        &["server-id", "volume-id", "volume-type", "boot", "zone"],
        &["server-id"],
        false,
    ),
    (
        "instance",
        "server",
        "detach-volume",
        &["server-id", "volume-id", "zone"],
        &["server-id"],
        false,
    ),
    (
        "instance",
        "ip",
        "list",
        &["project-id", "tags", "name", "organization-id", "zone"],
        &[],
        true,
    ),
    ("instance", "ip", "get", &["ip", "zone"], &["ip"], true),
    (
        "instance",
        "ip",
        "create",
        &[
            "project-id",
            "tags.{index}",
            "server",
            "type",
            "organization-id",
            "zone",
        ],
        &[],
        false,
    ),
    (
        "instance",
        "ip",
        "attach",
        &["ip", "server-id", "zone"],
        &["ip", "server-id"],
        false,
    ),
    ("instance", "ip", "delete", &["ip", "zone"], &["ip"], false),
    (
        "instance",
        "volume",
        "get",
        &["volume-id", "zone"],
        &["volume-id"],
        true,
    ),
    (
        "instance",
        "volume",
        "list",
        &["project-id", "name", "zone"],
        &[],
        true,
    ),
    (
        "instance",
        "volume",
        "delete",
        &["volume-id", "zone"],
        &["volume-id"],
        false,
    ),
    (
        "block",
        "snapshot",
        "list",
        &[
            "order-by",
            "project-id",
            "volume-id",
            "name",
            "organization-id",
            "zone",
        ],
        &[],
        true,
    ),
    (
        "block",
        "snapshot",
        "get",
        &["snapshot-id", "zone"],
        &["snapshot-id"],
        true,
    ),
    (
        "block",
        "snapshot",
        "create",
        &["volume-id", "name", "project-id", "tags.{index}", "zone"],
        &["volume-id"],
        false,
    ),
    (
        "block",
        "snapshot",
        "delete",
        &["snapshot-id", "zone"],
        &["snapshot-id"],
        false,
    ),
    (
        "block",
        "volume",
        "list",
        &["order-by", "project-id", "name", "organization-id", "zone"],
        &[],
        true,
    ),
    (
        "block",
        "volume",
        "get",
        &["volume-id", "zone"],
        &["volume-id"],
        true,
    ),
    (
        "block",
        "volume",
        "create",
        &[
            "name",
            "perf-iops",
            "project-id",
            "from-empty.size",
            "from-snapshot.size",
            "from-snapshot.snapshot-id",
            "tags.{index}",
            "zone",
        ],
        &["name", "perf-iops"],
        false,
    ),
    (
        "block",
        "volume",
        "update",
        &[
            "volume-id",
            "name",
            "size",
            "tags.{index}",
            "perf-iops",
            "zone",
        ],
        &["volume-id"],
        false,
    ),
    (
        "block",
        "volume",
        "delete",
        &["volume-id", "zone"],
        &["volume-id"],
        false,
    ),
    (
        "billing",
        "consumption",
        "list",
        &[
            "order-by",
            "project-id",
            "category-name",
            "billing-period",
            "organization-id",
        ],
        &[],
        true,
    ),
    // Tools the adapter must never call.
    ("iam", "api-key", "list", &["organization-id"], &[], true),
    (
        "instance",
        "server",
        "ssh",
        &["server-id", "zone"],
        &["server-id"],
        false,
    ),
];

fn tool_json(row: &ToolRow) -> Value {
    let (ns, res, verb, props, required, read_only) = *row;
    let mut properties = serde_json::Map::new();
    for p in props {
        let mut schema = json!({"type": "string", "description": format!("{p} (synthetic)")});
        if *p == "with-volumes" {
            schema["enum"] = json!(["none", "local", "block", "root", "all"]);
        }
        properties.insert((*p).to_owned(), schema);
    }
    json!({
        "name": format!("{ns}_{res}_{verb}"),
        "title": format!("{ns}_{res}_{verb}"),
        "description": format!("SYNTHETIC fixture for `scw {ns} {res} {verb}`"),
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        },
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": verb == "delete" || verb == "terminate",
            "openWorldHint": true
        },
        "_meta": {"namespace": ns, "resource": res, "verb": verb}
    })
}

/// The full synthetic tool set.
pub fn synthetic_tools() -> Vec<Value> {
    SYNTHETIC_TOOLS.iter().map(tool_json).collect()
}

/// One SYNTHETIC tool with an arbitrary flat schema, built the way the
/// upstream server builds its own (`namespace_resource_verb`, `_meta`).
pub fn synthetic_tool(
    namespace: &str,
    resource: &str,
    verb: &str,
    properties: &[&str],
    required: &[&str],
    read_only: bool,
) -> Value {
    let props: serde_json::Map<String, Value> = properties
        .iter()
        .map(|p| {
            (
                (*p).to_owned(),
                json!({"type": "string", "description": format!("{p} (synthetic)")}),
            )
        })
        .collect();
    json!({
        "name": format!("{namespace}_{resource}_{verb}"),
        "title": format!("{namespace}_{resource}_{verb}"),
        "description": format!("SYNTHETIC fixture for `scw {namespace} {resource} {verb}`\nSecond line."),
        "inputSchema": {
            "type": "object",
            "properties": props,
            "required": required,
            "additionalProperties": false
        },
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": verb.contains("delete"),
            "openWorldHint": true
        },
        "_meta": {"namespace": namespace, "resource": resource, "verb": verb}
    })
}

/// (namespace, resource, verb, properties, required, read-only)
const DELEGATION_TOOLS: &[ToolRow] = &[
    (
        "instance",
        "security-group",
        "list",
        &["name", "project-id", "organization-id", "zone"],
        &[],
        true,
    ),
    (
        "instance",
        "security-group",
        "get",
        &["security-group-id", "zone"],
        &["security-group-id"],
        true,
    ),
    (
        "instance",
        "security-group",
        "create",
        &[
            "name",
            "description",
            "stateful",
            "inbound-default-policy",
            "project-id",
            "zone",
        ],
        &[],
        false,
    ),
    (
        "instance",
        "security-group",
        "update",
        &["security-group-id", "name", "description", "zone"],
        &["security-group-id"],
        false,
    ),
    (
        "instance",
        "security-group",
        "delete",
        &["security-group-id", "zone"],
        &["security-group-id"],
        false,
    ),
    (
        "instance",
        "security-group",
        "clear",
        &["security-group-id", "zone"],
        &["security-group-id"],
        false,
    ),
    (
        "instance",
        "image",
        "list",
        &["name", "arch", "project-id", "zone"],
        &[],
        true,
    ),
    (
        "instance",
        "placement-group",
        "list",
        &["name", "project-id", "zone"],
        &[],
        true,
    ),
    (
        "instance",
        "server",
        "reboot",
        &["server-id", "zone"],
        &["server-id"],
        false,
    ),
    (
        "instance",
        "server",
        "get-rdp-password",
        &["server-id", "key", "zone"],
        &["server-id"],
        true,
    ),
    (
        "vpc",
        "private-network",
        "list",
        &["name", "project-id", "organization-id", "region"],
        &[],
        true,
    ),
    (
        "vpc",
        "private-network",
        "create",
        &["name", "project-id", "region"],
        &[],
        false,
    ),
    (
        "vpc",
        "private-network",
        "delete",
        &["private-network-id", "region"],
        &["private-network-id"],
        false,
    ),
    (
        "iam",
        "ssh-key",
        "list",
        &["name", "project-id", "organization-id"],
        &[],
        true,
    ),
    (
        "iam",
        "ssh-key",
        "create",
        &["name", "public-key", "project-id"],
        &["public-key"],
        false,
    ),
    (
        "iam",
        "ssh-key",
        "delete",
        &["ssh-key-id"],
        &["ssh-key-id"],
        false,
    ),
    ("iam", "api-key", "create", &["description"], &[], false),
    (
        "secret",
        "secret",
        "list",
        &["project-id", "region"],
        &[],
        true,
    ),
    (
        "rdb",
        "instance",
        "list",
        &["project-id", "region"],
        &[],
        true,
    ),
    (
        "rdb",
        "instance",
        "delete",
        &["instance-id", "region"],
        &["instance-id"],
        false,
    ),
    (
        "account",
        "project",
        "delete-with-resources",
        &["project-id"],
        &[],
        false,
    ),
];

/// More SYNTHETIC tools, for delegation tests: resources the adapter has
/// no typed operation for, and tools that policy must deny.
pub fn delegation_tools() -> Vec<Value> {
    DELEGATION_TOOLS
        .iter()
        .map(|(ns, res, verb, props, required, read_only)| {
            synthetic_tool(ns, res, verb, props, required, *read_only)
        })
        .collect()
}

/// Apply `scw mcp server serve` filters the way the upstream loader does:
/// `read-only`, `namespaces`, `resources`, `verbs`.
pub fn apply_filters(tools: &[Value], args: &[String]) -> Vec<Value> {
    let value_of = |key: &str| -> Option<Vec<String>> {
        args.iter()
            .find_map(|a| a.strip_prefix(&format!("{key}=")))
            .filter(|v| !v.is_empty())
            .map(|v| v.split(',').map(str::to_owned).collect())
    };
    let read_only = args
        .iter()
        .any(|a| a == "read-only=true" || a == "--read-only");
    let (namespaces, resources, verbs) = (
        value_of("namespaces"),
        value_of("resources"),
        value_of("verbs"),
    );
    tools
        .iter()
        .filter(|t| {
            let meta = |k: &str| t["_meta"][k].as_str().unwrap_or_default().to_owned();
            let allowed = |list: &Option<Vec<String>>, v: String| {
                list.as_ref().is_none_or(|l| l.contains(&v))
            };
            allowed(&namespaces, meta("namespace"))
                && allowed(&resources, meta("resource"))
                && allowed(&verbs, meta("verb"))
                && (!read_only || t["annotations"]["readOnlyHint"] == json!(true))
        })
        .cloned()
        .collect()
}

#[derive(Default)]
struct Inner {
    replies: BTreeMap<String, VecDeque<Reply>>,
    calls: Vec<(String, Value)>,
    tools: Vec<Value>,
    /// `serve` filter arguments of every connection, in opening order.
    served: Vec<Vec<String>>,
    /// Tool name and the filters of the connection that received the call.
    call_filters: Vec<(String, Vec<String>)>,
    page_size: usize,
    legacy_only: bool,
    list_requests: usize,
    connections: usize,
    finished: usize,
}

/// Shared state of the fake server. Each connection gets a filtered view.
#[derive(Clone)]
pub struct FakeUpstream {
    inner: Arc<Mutex<Inner>>,
}

impl Default for FakeUpstream {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeUpstream {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                tools: synthetic_tools(),
                page_size: usize::MAX,
                ..Default::default()
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queue replies for a tool. The last reply repeats.
    pub fn on(&self, tool: &str, replies: Vec<Reply>) {
        self.lock().replies.insert(tool.to_owned(), replies.into());
    }

    pub fn set_page_size(&self, n: usize) {
        self.lock().page_size = n.max(1);
    }

    /// Only speak the handshake-based revisions (no `server/discover`).
    pub fn set_legacy_only(&self, v: bool) {
        self.lock().legacy_only = v;
    }

    pub fn set_tools(&self, tools: Vec<Value>) {
        self.lock().tools = tools;
    }

    /// Change one tool's JSON in place (schema drift).
    pub fn mutate_tool(&self, name: &str, f: impl FnOnce(&mut Value)) {
        if let Some(t) = self.lock().tools.iter_mut().find(|t| t["name"] == name) {
            f(t);
        }
    }

    /// Add tools to the set (after `new`, before the session opens).
    pub fn add_tools(&self, tools: Vec<Value>) {
        self.lock().tools.extend(tools);
    }

    /// The fake with the delegation tools added to the default set.
    pub fn with_delegation_tools() -> Self {
        let upstream = Self::new();
        upstream.add_tools(delegation_tools());
        upstream
    }

    /// `serve` filter arguments of every connection opened so far.
    pub fn served(&self) -> Vec<Vec<String>> {
        self.lock().served.clone()
    }

    /// Each call with the `serve` filters of the session that carried it.
    pub fn calls_with_filters(&self) -> Vec<(String, Vec<String>)> {
        self.lock().call_filters.clone()
    }

    pub fn remove_tool(&self, name: &str) {
        self.lock().tools.retain(|t| t["name"] != name);
    }

    pub fn calls(&self) -> Vec<(String, Value)> {
        self.lock().calls.clone()
    }

    pub fn calls_of(&self, tool: &str) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|(t, _)| t == tool)
            .map(|(_, a)| a)
            .collect()
    }

    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }

    pub fn list_requests(&self) -> usize {
        self.lock().list_requests
    }

    pub fn connections(&self) -> usize {
        self.lock().connections
    }

    /// True once every connection that was opened has ended.
    pub fn finished(&self) -> bool {
        let inner = self.lock();
        inner.connections > 0 && inner.finished >= inner.connections
    }

    /// Serve one connection over a byte stream, with `serve` filter args.
    pub fn serve_on<R, W>(&self, read: R, write: W, filter_args: &[String])
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let kill = CancellationToken::new();
        let tools = apply_filters(&self.lock().tools, filter_args);
        {
            let mut inner = self.lock();
            inner.connections += 1;
            inner.served.push(filter_args.to_vec());
        }
        let connection = Connection {
            upstream: self.clone(),
            filters: filter_args.to_vec(),
            tools,
            kill: kill.clone(),
        };
        let done = self.clone();
        tokio::spawn(async move {
            if let Ok(service) = connection.serve_with_ct((read, write), kill).await {
                let _ = service.waiting().await;
            }
            done.lock().finished += 1;
        });
    }
}

#[derive(Clone)]
struct Connection {
    upstream: FakeUpstream,
    filters: Vec<String>,
    tools: Vec<Value>,
    kill: CancellationToken,
}

fn from_json<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, McpError> {
    serde_json::from_value(v).map_err(|e| McpError::internal_error(e.to_string(), None))
}

impl ServerHandler for Connection {
    fn get_info(&self) -> ServerConfig {
        let info = json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": true}, "resources": {"listChanged": true}},
            "serverInfo": {"name": "scaleway-mcp", "title": "Scaleway MCP Server (FAKE)", "version": "2.68.0-fake"}
        });
        serde_json::from_value(info).unwrap_or_default()
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        if self.upstream.lock().legacy_only {
            Cow::Owned(vec![ProtocolVersion::V_2025_11_25])
        } else {
            Cow::Owned(vec![
                ProtocolVersion::V_2026_07_28,
                ProtocolVersion::V_2025_11_25,
            ])
        }
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let page_size = {
            let mut inner = self.upstream.lock();
            inner.list_requests += 1;
            inner.page_size
        };
        let start = match request.and_then(|r| r.cursor) {
            None => 0,
            Some(c) => c
                .strip_prefix("page-")
                .and_then(|n| n.parse::<usize>().ok())
                .ok_or_else(|| McpError::invalid_params("unknown cursor", None))?,
        };
        let end = start.saturating_add(page_size).min(self.tools.len());
        let mut result = json!({"tools": self.tools[start.min(end)..end]});
        if end < self.tools.len() {
            result["nextCursor"] = json!(format!("page-{end}"));
        }
        from_json(result)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        // Upstream exposes list commands as read-only resources.
        let resources: Vec<Value> = self
            .tools
            .iter()
            .filter(|t| t["_meta"]["verb"] == "list")
            .map(|t| {
                json!({
                    "uri": format!("scw://{}/{}", t["_meta"]["namespace"].as_str().unwrap_or(""), t["_meta"]["resource"].as_str().unwrap_or("")),
                    "name": t["name"],
                })
            })
            .collect();
        from_json(json!({"resources": resources}))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        from_json(json!({"resourceTemplates": []}))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.to_string();
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        // Like the real server: unknown tools and schema violations are
        // rejected before anything runs.
        let Some(tool) = self.tools.iter().find(|t| t["name"] == name.as_str()) else {
            return Err(McpError::invalid_params(
                format!("unknown tool {name}"),
                None,
            ));
        };
        if let Some(props) = tool["inputSchema"]["properties"].as_object()
            && let Some(args) = arguments.as_object()
            && let Some(extra) = args.keys().find(|k| !props.contains_key(*k))
        {
            return Err(McpError::invalid_params(
                format!("unexpected additional property {extra:?}"),
                None,
            ));
        }
        let reply = {
            let mut inner = self.upstream.lock();
            inner.calls.push((name.clone(), arguments));
            inner
                .call_filters
                .push((name.clone(), self.filters.clone()));
            match inner.replies.get_mut(&name) {
                Some(q) if q.len() > 1 => q.pop_front(),
                Some(q) => q.front().cloned(),
                None => None,
            }
        };
        let result = match reply
            .unwrap_or_else(|| Reply::Error(format!("Error: no reply scripted for {name}")))
        {
            Reply::Json(v) => json!({
                "content": [{"type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default()}],
                "structuredContent": {"result": v}
            }),
            Reply::Text(t) => json!({"content": [{"type": "text", "text": t}]}),
            Reply::Error(t) => json!({"content": [{"type": "text", "text": t}], "isError": true}),
            Reply::Hang => {
                std::future::pending::<()>().await;
                json!({})
            }
            Reply::Drop => {
                self.kill.cancel();
                std::future::pending::<()>().await;
                json!({})
            }
        };
        Ok(CallToolResponse::Complete(from_json::<CallToolResult>(
            result,
        )?))
    }
}

/// Opens in-process sessions against a [`FakeUpstream`], honouring the
/// same `serve` filters the real child would receive.
pub struct FakeFactory {
    pub upstream: FakeUpstream,
    pub opened: Mutex<Vec<scwc_adapters_scaleway::SessionKind>>,
}

impl FakeFactory {
    pub fn new(upstream: FakeUpstream) -> Self {
        Self {
            upstream,
            opened: Mutex::new(Vec::new()),
        }
    }

    pub fn opened(&self) -> Vec<scwc_adapters_scaleway::SessionKind> {
        self.opened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait::async_trait]
impl scwc_adapters_scaleway::SessionFactory for FakeFactory {
    async fn open(
        &self,
        _profile: &scwc_application::config::Profile,
        _zone: &scwc_domain::Zone,
        kind: scwc_adapters_scaleway::SessionKind,
    ) -> Result<
        Arc<dyn scwc_adapters_scaleway::session::UpstreamSession>,
        scwc_adapters_scaleway::session::SessionError,
    > {
        self.opened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(kind.clone());
        let (client, server) = tokio::io::duplex(1 << 20);
        let (server_read, server_write) = tokio::io::split(server);
        let (client_read, client_write) = tokio::io::split(client);
        self.upstream
            .serve_on(server_read, server_write, &kind.serve_filters());
        let session =
            scwc_adapters_scaleway::session::RmcpSession::connect_io(client_read, client_write)
                .await?;
        Ok(Arc::new(session))
    }

    async fn version(&self, _profile: &scwc_application::config::Profile) -> Option<String> {
        Some("2.68.0-fake".to_owned())
    }
}
