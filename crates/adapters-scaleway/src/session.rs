//! One upstream MCP session (DISC-01, DISC-02, SEC-02).
//!
//! The session trait is deliberately tiny and private to this adapter: it
//! is not a port. Outside this crate, a tool is reached only through a
//! typed port or through `UpstreamGateway`, which picks the session itself.

use async_trait::async_trait;
use rmcp::model::{CallToolRequestParams, ProtocolVersion};
use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt, RoleClient};
use scwc_application::redact::{redact_values, sanitize};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite};

/// Largest single JSON-RPC line accepted from upstream.
const MAX_LINE: usize = 16 * 1024 * 1024;
const MAX_STDERR_LINES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only_hint: Option<bool>,
    /// `_meta.namespace`, `_meta.resource`, `_meta.verb`, when the server
    /// publishes them.
    pub meta: ToolMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolMeta {
    pub namespace: Option<String>,
    pub resource: Option<String>,
    pub verb: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolReply {
    /// Tool-level error flag, distinct from a transport error (DISC-03).
    pub is_error: bool,
    /// Concatenated text content.
    pub text: String,
    pub structured: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("cannot start the upstream server: {0}")]
    Spawn(String),
    #[error("upstream negotiation failed: {0}")]
    Negotiation(String),
    /// The request may or may not have been executed.
    #[error("upstream transport failed: {0}")]
    Transport(String),
    #[error("upstream did not answer within {0}s")]
    Timeout(u64),
    #[error("upstream protocol error: {0}")]
    Protocol(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionInfo {
    pub protocol_revision: Option<String>,
    pub server_name: Option<String>,
    pub server_version: Option<String>,
}

#[async_trait]
pub trait UpstreamSession: Send + Sync {
    fn info(&self) -> SessionInfo;
    /// All tools, following pagination to the end.
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>, SessionError>;
    async fn count_resources(&self) -> Result<usize, SessionError>;
    async fn count_resource_templates(&self) -> Result<usize, SessionError>;
    async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        timeout: Duration,
    ) -> Result<ToolReply, SessionError>;
    /// Last diagnostics the child wrote to stderr, sanitized.
    fn diagnostics(&self) -> Vec<String>;
    async fn close(&self);
}

#[derive(Clone, Default)]
struct Client;
impl ClientHandler for Client {}

pub struct RmcpSession {
    service: tokio::sync::Mutex<Option<RunningService<RoleClient, Client>>>,
    info: SessionInfo,
    stderr: Arc<Mutex<Vec<String>>>,
    secrets: Vec<SecretString>,
}

fn lifecycle() -> ClientLifecycleMode {
    // DISC-02: do not assume an `initialize` handshake. Probe with the
    // stateless `server/discover` (2026-07-28) and fall back to the legacy
    // handshake only when the server turns out to be legacy.
    ClientLifecycleMode::Auto {
        // Newest first. A server that answers `server/discover` but only
        // offers handshake-based revisions is still usable.
        preferred_versions: vec![
            ProtocolVersion::V_2026_07_28,
            ProtocolVersion::V_2025_11_25,
            ProtocolVersion::V_2025_06_18,
            ProtocolVersion::V_2025_03_26,
        ],
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    }
}

impl RmcpSession {
    fn scrub(&self, text: &str) -> String {
        let values: Vec<&str> = self.secrets.iter().map(|s| s.expose_secret()).collect();
        sanitize(&redact_values(text, &values))
    }

    fn from_service(
        service: RunningService<RoleClient, Client>,
        stderr: Arc<Mutex<Vec<String>>>,
        secrets: Vec<SecretString>,
    ) -> Self {
        let mut info = SessionInfo::default();
        if let Some(peer) = service.peer_info() {
            info.protocol_revision = Some(peer.protocol_version.to_string());
            if let Some(server) = &peer.server_info {
                info.server_name = Some(server.name.clone());
                info.server_version = Some(server.version.clone());
            }
        }
        Self {
            service: tokio::sync::Mutex::new(Some(service)),
            info,
            stderr,
            secrets,
        }
    }

    /// Connect over an already established byte stream (tests).
    pub async fn connect_io<R, W>(read: R, write: W) -> Result<Self, SessionError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let service = Client
            .serve_with_lifecycle((read, write), lifecycle())
            .await
            .map_err(|e| SessionError::Negotiation(sanitize(&e.to_string())))?;
        Ok(Self::from_service(
            service,
            Arc::new(Mutex::new(Vec::new())),
            Vec::new(),
        ))
    }

    /// Spawn the child with a cleared environment and connect over stdio.
    /// `secrets` are redacted by value from everything this session reports.
    pub async fn spawn(
        program: &str,
        args: &[String],
        env: &[(String, SecretString)],
        connect_timeout: Duration,
    ) -> Result<Self, SessionError> {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            // SEC-02: nothing is inherited. Only the allowlist below exists.
            .env_clear()
            .kill_on_drop(true);
        for (key, value) in env {
            command.env(key, value.expose_secret());
        }
        let secrets: Vec<SecretString> = env
            .iter()
            .filter(|(k, _)| k.contains("SECRET") || k.contains("ACCESS_KEY"))
            .map(|(_, v)| v.clone())
            .collect();
        let (transport, child_stderr) = TokioChildProcess::builder(command)
            .stderr(Stdio::piped())
            .max_line_length(MAX_LINE)
            .spawn()
            .map_err(|e| SessionError::Spawn(format!("{program}: {e}")))?;

        // Diagnostics go to stderr; protocol stdout carries MCP only.
        let stderr = Arc::new(Mutex::new(Vec::new()));
        if let Some(pipe) = child_stderr {
            let sink = stderr.clone();
            let values: Vec<String> = secrets
                .iter()
                .map(|s| s.expose_secret().to_owned())
                .collect();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(pipe).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let refs: Vec<&str> = values.iter().map(String::as_str).collect();
                    let clean = sanitize(&redact_values(&line, &refs));
                    tracing::debug!(target: "scw.stderr", "{clean}");
                    if let Ok(mut buf) = sink.lock() {
                        if buf.len() >= MAX_STDERR_LINES {
                            buf.remove(0);
                        }
                        buf.push(clean);
                    }
                }
            });
        }

        let connecting = Client.serve_with_lifecycle(transport, lifecycle());
        let service = match tokio::time::timeout(connect_timeout, connecting).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let tail = stderr
                    .lock()
                    .map(|b| {
                        b.iter()
                            .rev()
                            .take(3)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(" | ")
                    })
                    .unwrap_or_default();
                return Err(SessionError::Negotiation(sanitize(&format!("{e}; {tail}"))));
            }
            Err(_) => return Err(SessionError::Timeout(connect_timeout.as_secs())),
        };
        Ok(Self::from_service(service, stderr, secrets))
    }

    fn map_error(&self, e: rmcp::ServiceError) -> SessionError {
        match e {
            rmcp::ServiceError::McpError(err) => {
                SessionError::Protocol(self.scrub(&err.to_string()))
            }
            rmcp::ServiceError::Timeout { timeout } => SessionError::Timeout(timeout.as_secs()),
            other => SessionError::Transport(self.scrub(&other.to_string())),
        }
    }
}

#[async_trait]
impl UpstreamSession for RmcpSession {
    fn info(&self) -> SessionInfo {
        self.info.clone()
    }

    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>, SessionError> {
        let guard = self.service.lock().await;
        let service = guard
            .as_ref()
            .ok_or_else(|| SessionError::Transport("session is closed".into()))?;
        let tools = service
            .list_all_tools()
            .await
            .map_err(|e| self.map_error(e))?;
        tools
            .iter()
            .map(|tool| {
                let v = serde_json::to_value(tool)
                    .map_err(|e| SessionError::Protocol(e.to_string()))?;
                let name = v
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| SessionError::Protocol("tool without a name".into()))?;
                Ok(ToolDescriptor {
                    name: name.to_owned(),
                    description: v
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    input_schema: v.get("inputSchema").cloned().unwrap_or(Value::Null),
                    read_only_hint: v
                        .get("annotations")
                        .and_then(|a| a.get("readOnlyHint"))
                        .and_then(Value::as_bool),
                    meta: {
                        let field = |key: &str| {
                            v.get("_meta")
                                .and_then(|m| m.get(key))
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        };
                        ToolMeta {
                            namespace: field("namespace"),
                            resource: field("resource"),
                            verb: field("verb"),
                        }
                    },
                })
            })
            .collect()
    }

    async fn count_resources(&self) -> Result<usize, SessionError> {
        let guard = self.service.lock().await;
        let service = guard
            .as_ref()
            .ok_or_else(|| SessionError::Transport("session is closed".into()))?;
        service
            .list_all_resources()
            .await
            .map(|r| r.len())
            .map_err(|e| self.map_error(e))
    }

    async fn count_resource_templates(&self) -> Result<usize, SessionError> {
        let guard = self.service.lock().await;
        let service = guard
            .as_ref()
            .ok_or_else(|| SessionError::Transport("session is closed".into()))?;
        service
            .list_all_resource_templates()
            .await
            .map(|r| r.len())
            .map_err(|e| self.map_error(e))
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        timeout: Duration,
    ) -> Result<ToolReply, SessionError> {
        let guard = self.service.lock().await;
        let service = guard
            .as_ref()
            .ok_or_else(|| SessionError::Transport("session is closed".into()))?;
        let params = CallToolRequestParams::new(name.to_owned()).with_arguments(arguments);
        // Dropping the future on timeout sends a cancellation upstream.
        let result = match tokio::time::timeout(timeout, service.call_tool(params)).await {
            Ok(r) => r.map_err(|e| self.map_error(e))?,
            Err(_) => return Err(SessionError::Timeout(timeout.as_secs())),
        };
        let v = serde_json::to_value(&result).map_err(|e| SessionError::Protocol(e.to_string()))?;
        let text = v
            .get("content")
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        Ok(ToolReply {
            is_error: v.get("isError").and_then(Value::as_bool).unwrap_or(false),
            text,
            structured: v.get("structuredContent").cloned().filter(|s| !s.is_null()),
        })
    }

    fn diagnostics(&self) -> Vec<String> {
        self.stderr.lock().map(|b| b.clone()).unwrap_or_default()
    }

    async fn close(&self) {
        if let Some(service) = self.service.lock().await.take() {
            let _ = service.cancel().await;
        }
    }
}
