//! HTTP adapter for an OpenAI-compatible inference server (CHAT-02, CHAT-03).
//!
//! Rules encoded here:
//! * TLS verification is never disabled, no environment proxy is used and
//!   no redirect is followed, so the bearer token only ever reaches the
//!   configured host (SEC-04);
//! * every wait is bounded (connect, idle, total) and every buffer is
//!   bounded (response bytes, SSE line, SSE event);
//! * the client never retries: after a failure the caller receives exactly
//!   the text that was already delivered to the sink in `partial`;
//! * the token never appears in an error message or a log line.

use crate::sse::{SseError, SseLimits, SseParser};
use async_trait::async_trait;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::{RequestBuilder, Response, StatusCode};
use scwc_application::ports::{
    ChatCompletion, ChatMessage, ChatRequest, ChatUsage, ChunkSink, InferenceClient,
    InferenceEndpoint, InferenceError, InferenceErrorKind,
};
use scwc_application::redact::{REDACTED, sanitize};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Longest server-provided or transport text copied into an error message.
const MAX_MESSAGE_CHARS: usize = 300;
/// How much of an error response body is read to build a message.
const MAX_ERROR_BODY_BYTES: usize = 4096;
/// How long an error response body may take to arrive.
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(2);

/// Time and memory bounds of the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InferenceLimits {
    /// Maximum time to establish a connection.
    pub connect_timeout: Duration,
    /// Maximum time of a whole `GET /models` exchange.
    pub request_timeout: Duration,
    /// Maximum gap without any byte while waiting for a chat response.
    pub idle_timeout: Duration,
    /// Maximum time of a whole chat response.
    pub total_timeout: Duration,
    /// Maximum size of a response body, in bytes.
    pub max_response_bytes: usize,
    /// Maximum length of one SSE line, in bytes.
    pub max_line_bytes: usize,
    /// Maximum size of one SSE event, in bytes.
    pub max_event_bytes: usize,
}

impl Default for InferenceLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(60),
            total_timeout: Duration::from_secs(600),
            max_response_bytes: 8 * 1024 * 1024,
            max_line_bytes: 256 * 1024,
            max_event_bytes: 1024 * 1024,
        }
    }
}

/// [`InferenceClient`] over HTTP.
#[derive(Debug, Clone)]
pub struct HttpInferenceClient {
    http: reqwest::Client,
    limits: InferenceLimits,
}

impl HttpInferenceClient {
    pub fn new(limits: InferenceLimits) -> Result<Self, InferenceError> {
        // Certificate verification is left at its default: on.
        let http = reqwest::Client::builder()
            .connect_timeout(limits.connect_timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| {
                failure(
                    InferenceErrorKind::Protocol,
                    format!("cannot build the HTTP client: {}", transport_text(e)),
                )
            })?;
        Ok(Self { http, limits })
    }

    /// The client for one endpoint. An endpoint that names a certificate
    /// to trust gets its own client with that certificate added to the
    /// roots; verification stays on.
    fn http_for(&self, endpoint: &InferenceEndpoint) -> Result<reqwest::Client, InferenceError> {
        let Some(pem) = &endpoint.trusted_certificate_pem else {
            return Ok(self.http.clone());
        };
        let certificate = reqwest::Certificate::from_pem(pem.as_bytes()).map_err(|_| {
            failure(
                InferenceErrorKind::Protocol,
                "the certificate to trust for this endpoint is not a PEM certificate".to_owned(),
            )
        })?;
        reqwest::Client::builder()
            .connect_timeout(self.limits.connect_timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .add_root_certificate(certificate)
            .build()
            .map_err(|e| {
                failure(
                    InferenceErrorKind::Protocol,
                    format!("cannot build the HTTP client: {}", transport_text(e)),
                )
            })
    }

    pub fn limits(&self) -> &InferenceLimits {
        &self.limits
    }

    async fn list_models_inner(
        &self,
        endpoint: &InferenceEndpoint,
    ) -> Result<Vec<String>, InferenceError> {
        let request = authorize(
            self.http_for(endpoint)?.get(url(endpoint, "models")),
            endpoint,
        )?;
        let mut response = request.send().await.map_err(send_error)?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = retry_after_secs(response.headers());
            let body = read_error_body(&mut response).await;
            return Err(status_error(status, retry_after, &body));
        }
        let mut body: Vec<u8> = Vec::new();
        loop {
            // A connection lost while reading is transient, like a refusal.
            let chunk = response.chunk().await.map_err(|e| {
                failure(
                    InferenceErrorKind::NotReady,
                    format!("model list interrupted: {}", transport_text(e)),
                )
            })?;
            let Some(chunk) = chunk else { break };
            if body.len() + chunk.len() > self.limits.max_response_bytes {
                return Err(failure(
                    InferenceErrorKind::LimitExceeded,
                    format!(
                        "model list is larger than the limit of {} bytes",
                        self.limits.max_response_bytes
                    ),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let list: ModelList = serde_json::from_slice(&body).map_err(|_| {
            failure(
                InferenceErrorKind::Protocol,
                "model list is not of the form {\"data\":[{\"id\":...}]}",
            )
        })?;
        Ok(list.data.into_iter().map(|m| m.id).collect())
    }

    async fn chat_inner(
        &self,
        endpoint: &InferenceEndpoint,
        request: &ChatRequest,
        sink: &mut dyn ChunkSink,
        cancel: &CancellationToken,
        state: &mut StreamState,
    ) -> Result<(), InferenceError> {
        let guard = Guard {
            idle: self.limits.idle_timeout,
            deadline: Instant::now() + self.limits.total_timeout,
            cancel,
        };
        let body = ChatBody {
            model: &request.model,
            messages: &request.messages,
            temperature: request.temperature,
            max_tokens: request.max_tokens,
            stream: true,
        };
        let http_request = authorize(
            self.http_for(endpoint)?
                .post(url(endpoint, "chat/completions"))
                .header(ACCEPT, "text/event-stream")
                .json(&body),
            endpoint,
        )?;
        let mut response = guard.run(http_request.send()).await?.map_err(send_error)?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = retry_after_secs(response.headers());
            let body = guard.run(read_error_body(&mut response)).await?;
            return Err(status_error(status, retry_after, &body));
        }

        // A server that ignores `stream` answers with one JSON document.
        let plain_json = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.trim_start()
                    .to_ascii_lowercase()
                    .starts_with("application/json")
            });
        let mut parser = SseParser::new(SseLimits {
            max_line_bytes: self.limits.max_line_bytes,
            max_event_bytes: self.limits.max_event_bytes,
        });
        let mut document: Vec<u8> = Vec::new();
        let mut received: usize = 0;

        loop {
            let chunk = guard.run(response.chunk()).await?.map_err(|e| {
                failure(
                    InferenceErrorKind::Protocol,
                    format!("stream interrupted: {}", transport_text(e)),
                )
            })?;
            let Some(chunk) = chunk else { break };
            received = received.saturating_add(chunk.len());
            if received > self.limits.max_response_bytes {
                return Err(failure(
                    InferenceErrorKind::LimitExceeded,
                    format!(
                        "response is larger than the limit of {} bytes",
                        self.limits.max_response_bytes
                    ),
                ));
            }
            if plain_json {
                document.extend_from_slice(&chunk);
                continue;
            }
            for event in parser.feed(&chunk).map_err(sse_error)? {
                state.on_payload(&event.data, sink)?;
                if state.done {
                    return Ok(());
                }
            }
        }

        if plain_json {
            let text = std::str::from_utf8(&document).map_err(|_| {
                failure(InferenceErrorKind::Protocol, "response is not valid UTF-8")
            })?;
            state.on_payload(text, sink)?;
            state.done = true;
            return Ok(());
        }
        for event in parser.finish().map_err(sse_error)? {
            state.on_payload(&event.data, sink)?;
            if state.done {
                return Ok(());
            }
        }
        if state.finish_reason.is_none() {
            // A truncated response is never reported as complete.
            return Err(failure(
                InferenceErrorKind::Protocol,
                "stream ended unexpectedly, before [DONE] or a finish reason",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl InferenceClient for HttpInferenceClient {
    async fn list_models(
        &self,
        endpoint: &InferenceEndpoint,
    ) -> Result<Vec<String>, InferenceError> {
        let result = match tokio::time::timeout(
            self.limits.request_timeout,
            self.list_models_inner(endpoint),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(failure(
                InferenceErrorKind::Timeout,
                format!(
                    "model list not received within {:?}",
                    self.limits.request_timeout
                ),
            )),
        };
        result.map_err(|e| {
            let e = finalize(e, endpoint, String::new());
            tracing::debug!(kind = ?e.kind, "list_models failed: {}", e.message);
            e
        })
    }

    async fn chat_stream(
        &self,
        endpoint: &InferenceEndpoint,
        request: &ChatRequest,
        sink: &mut dyn ChunkSink,
        cancel: &CancellationToken,
    ) -> Result<ChatCompletion, InferenceError> {
        let mut state = StreamState::default();
        match self
            .chat_inner(endpoint, request, sink, cancel, &mut state)
            .await
        {
            Ok(()) => Ok(ChatCompletion {
                content: state.content,
                finish_reason: state.finish_reason,
                usage: state.usage,
            }),
            Err(e) => {
                let e = finalize(e, endpoint, state.content);
                tracing::debug!(
                    kind = ?e.kind,
                    partial_bytes = e.partial.len(),
                    "chat_stream failed: {}",
                    e.message
                );
                Err(e)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ChatBody<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    temperature: f64,
    max_tokens: u32,
    stream: bool,
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

// ---------------------------------------------------------------------------
// Stream state
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StreamState {
    /// Exactly the text delivered to the sink so far.
    content: String,
    finish_reason: Option<String>,
    usage: Option<ChatUsage>,
    /// `[DONE]` was received.
    done: bool,
}

impl StreamState {
    /// Handle one `data:` payload.
    fn on_payload(&mut self, data: &str, sink: &mut dyn ChunkSink) -> Result<(), InferenceError> {
        let data = data.trim();
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let value: Value = serde_json::from_str(data).map_err(|e| {
            // Only the position: the payload itself is not echoed.
            failure(
                InferenceErrorKind::Protocol,
                format!(
                    "malformed JSON in stream (line {}, column {})",
                    e.line(),
                    e.column()
                ),
            )
        })?;
        if let Some(error) = value.get("error")
            && !error.is_null()
        {
            return Err(failure(
                InferenceErrorKind::Server,
                format!("server error: {}", bounded(&error_text(error))),
            ));
        }
        if let Some(usage) = value.get("usage")
            && usage.is_object()
            && let Ok(usage) = serde_json::from_value::<ChatUsage>(usage.clone())
        {
            self.usage = Some(usage);
        }
        let Some(choice) = value.get("choices").and_then(|c| c.get(0)) else {
            return Ok(());
        };
        let text = ["delta", "message"].iter().find_map(|key| {
            choice
                .get(key)
                .and_then(|part| part.get("content"))
                .and_then(Value::as_str)
        });
        if let Some(text) = text
            && !text.is_empty()
        {
            // Deliver first, then record: `content` is what the sink saw.
            sink.on_text(text);
            self.content.push_str(text);
        }
        // Reasoning models stream their thinking in a field of its own
        // before the answer. It is passed on, never added to the answer.
        let reasoning = ["reasoning_content", "reasoning"].iter().find_map(|field| {
            choice
                .get("delta")
                .and_then(|part| part.get(field))
                .and_then(Value::as_str)
        });
        if let Some(reasoning) = reasoning
            && !reasoning.is_empty()
        {
            sink.on_reasoning(reasoning);
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Bounded waiting
// ---------------------------------------------------------------------------

/// Bounds one await of a chat exchange: cancellation, total deadline and
/// idle time. Every non-completing branch abandons the exchange.
struct Guard<'a> {
    idle: Duration,
    deadline: Instant,
    cancel: &'a CancellationToken,
}

impl Guard<'_> {
    async fn run<F: Future>(&self, future: F) -> Result<F::Output, InferenceError> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => {
                Err(failure(InferenceErrorKind::Cancelled, "response cancelled"))
            }
            () = tokio::time::sleep_until(self.deadline) => {
                Err(failure(
                    InferenceErrorKind::Timeout,
                    "response not complete within the total time limit",
                ))
            }
            () = tokio::time::sleep(self.idle) => {
                Err(failure(
                    InferenceErrorKind::Timeout,
                    format!("no data received for {:?}", self.idle),
                ))
            }
            output = future => Ok(output),
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn url(endpoint: &InferenceEndpoint, path: &str) -> String {
    format!("{}/{path}", endpoint.base_url.trim_end_matches('/'))
}

fn authorize(
    request: RequestBuilder,
    endpoint: &InferenceEndpoint,
) -> Result<RequestBuilder, InferenceError> {
    let Some(token) = &endpoint.token else {
        return Ok(request);
    };
    let mut value =
        HeaderValue::from_str(&format!("Bearer {}", token.expose_secret())).map_err(|_| {
            failure(
                InferenceErrorKind::Unauthorized,
                "the inference token contains characters that are not valid in an HTTP header",
            )
        })?;
    value.set_sensitive(true);
    Ok(request.header(AUTHORIZATION, value))
}

fn failure(kind: InferenceErrorKind, message: impl Into<String>) -> InferenceError {
    InferenceError {
        kind,
        message: message.into(),
        partial: String::new(),
        retry_after_secs: None,
    }
}

/// Last step before an error leaves the client: attach the delivered text
/// and remove the token by value, whatever produced the message.
fn finalize(
    mut error: InferenceError,
    endpoint: &InferenceEndpoint,
    partial: String,
) -> InferenceError {
    error.message = strip_token(&error.message, endpoint.token.as_ref());
    error.partial = partial;
    error
}

fn strip_token(text: &str, token: Option<&SecretString>) -> String {
    match token.map(ExposeSecret::expose_secret) {
        Some(secret) if !secret.is_empty() && text.contains(secret) => {
            text.replace(secret, REDACTED)
        }
        _ => text.to_string(),
    }
}

/// Sanitize and bound untrusted text.
fn bounded(text: &str) -> String {
    let clean = sanitize(text);
    if clean.chars().count() <= MAX_MESSAGE_CHARS {
        return clean;
    }
    let mut out: String = clean.chars().take(MAX_MESSAGE_CHARS).collect();
    out.push_str("...");
    out
}

/// Description of a transport error: its cause chain, without the URL.
fn transport_text(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    bounded(&text)
}

/// Classify a failure to obtain a response.
fn send_error(error: reqwest::Error) -> InferenceError {
    let kind = if error.is_builder() {
        InferenceErrorKind::Protocol
    } else if error.is_timeout() {
        InferenceErrorKind::Timeout
    } else {
        // Refused, reset or closed before a response: the server is not up.
        InferenceErrorKind::NotReady
    };
    let what = match kind {
        InferenceErrorKind::Protocol => "invalid inference request",
        InferenceErrorKind::Timeout => "inference server did not answer in time",
        _ => "inference server not reachable",
    };
    failure(kind, format!("{what}: {}", transport_text(error)))
}

fn sse_error(error: SseError) -> InferenceError {
    let kind = match error {
        SseError::LimitExceeded { .. } => InferenceErrorKind::LimitExceeded,
        SseError::InvalidUtf8 => InferenceErrorKind::Protocol,
    };
    failure(kind, error.to_string())
}

fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

/// Read a bounded prefix of an error body. Failures only shorten the text.
async fn read_error_body(response: &mut Response) -> String {
    let mut body: Vec<u8> = Vec::new();
    let read = async {
        while body.len() < MAX_ERROR_BODY_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let room = MAX_ERROR_BODY_BYTES - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
                _ => break,
            }
        }
    };
    // On timeout, what was read so far is still used.
    let _ = tokio::time::timeout(ERROR_BODY_TIMEOUT, read).await;
    let text = String::from_utf8_lossy(&body);
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => match value.get("error") {
            Some(error) if !error.is_null() => error_text(error),
            _ => match value.get("message").and_then(Value::as_str) {
                Some(message) => message.to_string(),
                None => text.trim().to_string(),
            },
        },
        Err(_) => text.trim().to_string(),
    }
}

/// Text of an OpenAI-style `error` value: a string, or an object with a
/// `message`.
fn error_text(error: &Value) -> String {
    if let Some(text) = error.as_str() {
        return text.to_string();
    }
    match error.get("message").and_then(Value::as_str) {
        Some(message) => message.to_string(),
        None => error.to_string(),
    }
}

fn status_error(status: StatusCode, retry_after: Option<u64>, body: &str) -> InferenceError {
    let kind = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => InferenceErrorKind::Unauthorized,
        StatusCode::SERVICE_UNAVAILABLE => InferenceErrorKind::NotReady,
        _ => InferenceErrorKind::Server,
    };
    let what = match kind {
        InferenceErrorKind::Unauthorized => "inference server refused the credentials",
        InferenceErrorKind::NotReady => "inference server not ready",
        _ => "inference server returned an error",
    };
    let mut message = format!("{what} (HTTP {})", status.as_u16());
    let detail = bounded(body);
    if !detail.trim().is_empty() {
        message.push_str(": ");
        message.push_str(detail.trim());
    }
    InferenceError {
        kind,
        message,
        partial: String::new(),
        retry_after_secs: retry_after,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Collect(Vec<String>);
    impl ChunkSink for Collect {
        fn on_text(&mut self, text: &str) {
            self.0.push(text.to_string());
        }
    }

    #[test]
    fn chat_03_payload_delta_message_finish_and_usage() {
        let mut state = StreamState::default();
        let mut sink = Collect(Vec::new());
        state
            .on_payload(r#"{"choices":[{"delta":{"role":"assistant"}}]}"#, &mut sink)
            .unwrap();
        state
            .on_payload(
                r#"{"choices":[{"delta":{"content":"a"},"finish_reason":null}]}"#,
                &mut sink,
            )
            .unwrap();
        state
            .on_payload(
                r#"{"choices":[{"message":{"content":"b"},"finish_reason":"stop"}]}"#,
                &mut sink,
            )
            .unwrap();
        state
            .on_payload(
                r#"{"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#,
                &mut sink,
            )
            .unwrap();
        assert!(!state.done);
        state.on_payload(" [DONE] ", &mut sink).unwrap();
        assert!(state.done);
        assert_eq!(sink.0, vec!["a", "b"]);
        assert_eq!(state.content, "ab");
        assert_eq!(state.finish_reason.as_deref(), Some("stop"));
        assert_eq!(
            state.usage,
            Some(ChatUsage {
                prompt_tokens: Some(1),
                completion_tokens: Some(2),
                total_tokens: Some(3),
            })
        );
    }

    #[test]
    fn chat_03_payload_structured_errors() {
        for payload in [
            r#"{"error":{"message":"boom","type":"server_error"}}"#,
            r#"{"error":"boom"}"#,
        ] {
            let mut state = StreamState::default();
            let err = state
                .on_payload(payload, &mut Collect(Vec::new()))
                .unwrap_err();
            assert_eq!(err.kind, InferenceErrorKind::Server);
            assert!(err.message.contains("boom"), "{}", err.message);
        }
    }

    #[test]
    fn chat_03_payload_malformed_json_does_not_echo_payload() {
        let mut state = StreamState::default();
        let err = state
            .on_payload("{\"choices\": oops-private", &mut Collect(Vec::new()))
            .unwrap_err();
        assert_eq!(err.kind, InferenceErrorKind::Protocol);
        assert!(!err.message.contains("oops-private"));
    }

    #[test]
    fn sec_04_messages_are_bounded_and_token_is_stripped() {
        let long = "x ".repeat(2000);
        assert!(bounded(&long).chars().count() <= MAX_MESSAGE_CHARS + 3);
        let token = SecretString::from("tok-12345".to_string());
        let out = strip_token("saw tok-12345 here", Some(&token));
        assert!(!out.contains("tok-12345"));
    }

    #[test]
    fn chat_02_retry_after_only_numeric() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("7"));
        assert_eq!(retry_after_secs(&headers), Some(7));
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(retry_after_secs(&headers), None);
    }

    #[test]
    fn reasoning_deltas_reach_the_sink_and_stay_out_of_the_answer() {
        #[derive(Default)]
        struct Both {
            text: String,
            reasoning: String,
        }
        impl ChunkSink for Both {
            fn on_text(&mut self, text: &str) {
                self.text.push_str(text);
            }
            fn on_reasoning(&mut self, text: &str) {
                self.reasoning.push_str(text);
            }
        }
        let mut sink = Both::default();
        let mut state = StreamState::default();
        for payload in [
            r#"{"choices":[{"delta":{"reasoning_content":"think "}}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"more"}}]}"#,
            r#"{"choices":[{"delta":{"content":"ready"},"finish_reason":"stop"}]}"#,
        ] {
            state.on_payload(payload, &mut sink).unwrap();
        }
        assert_eq!(sink.reasoning, "think more");
        assert_eq!(sink.text, "ready");
        assert_eq!(state.content, "ready");
    }
}
