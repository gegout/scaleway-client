#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Integration tests of `HttpInferenceClient` against a local mock server
//! that writes raw HTTP/1.1 bytes, so each test controls how the response
//! is split. Nothing here leaves 127.0.0.1.

use scwc_application::ports::{
    ChatMessage, ChatRequest, ChatRole, ChatUsage, ChunkSink, InferenceClient, InferenceEndpoint,
    InferenceError, InferenceErrorKind,
};
use scwc_inference::{HttpInferenceClient, InferenceLimits};
use secrecy::SecretString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "s3cr3t-bearer-value-9f8e7d6c";

// ---------------------------------------------------------------------------
// Mock server
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Step {
    /// Write these bytes and flush.
    Send(Vec<u8>),
    Sleep(Duration),
    /// Wait until the client-side sink signals that it received text. If it
    /// never does, the connection is dropped and the response is truncated.
    WaitForSink(Arc<Notify>),
    /// Keep the connection open without sending anything.
    Hang,
}

fn send(text: impl AsRef<[u8]>) -> Step {
    Step::Send(text.as_ref().to_vec())
}

struct Mock {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    async fn start(steps: Vec<Step>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let steps = steps.clone();
                let recorded = recorded.clone();
                tokio::spawn(serve(socket, steps, recorded));
            }
        });
        Self { addr, requests }
    }

    fn endpoint(&self) -> InferenceEndpoint {
        endpoint_at(self.addr, Some(TOKEN))
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn request(&self) -> String {
        self.requests.lock().unwrap()[0].clone()
    }

    fn request_json(&self) -> serde_json::Value {
        let request = self.request();
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        serde_json::from_str(body).unwrap()
    }
}

fn endpoint_at(addr: SocketAddr, token: Option<&str>) -> InferenceEndpoint {
    InferenceEndpoint {
        base_url: format!("http://{addr}/v1"),
        token: token.map(|t| SecretString::from(t.to_string())),
        trusted_certificate_pem: None,
    }
}

async fn serve(mut socket: TcpStream, steps: Vec<Step>, recorded: Arc<Mutex<Vec<String>>>) {
    socket.set_nodelay(true).unwrap();
    let Some(request) = read_request(&mut socket).await else {
        return;
    };
    recorded.lock().unwrap().push(request);
    for step in steps {
        match step {
            Step::Send(bytes) => {
                if socket.write_all(&bytes).await.is_err() {
                    return;
                }
                let _ = socket.flush().await;
            }
            Step::Sleep(duration) => tokio::time::sleep(duration).await,
            Step::WaitForSink(notify) => {
                let waited = tokio::time::timeout(Duration::from_secs(5), notify.notified()).await;
                if waited.is_err() {
                    return;
                }
            }
            Step::Hang => tokio::time::sleep(Duration::from_secs(120)).await,
        }
    }
    let _ = socket.shutdown().await;
}

async fn read_request(socket: &mut TcpStream) -> Option<String> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse::<usize>().unwrap());
            if buffer.len() >= end + 4 + length {
                return Some(String::from_utf8_lossy(&buffer).into_owned());
            }
        }
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A complete response with a `Content-Length` body.
fn response(status: &str, headers: &[&str], body: &str) -> Step {
    let mut text = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for header in headers {
        text.push_str(header);
        text.push_str("\r\n");
    }
    text.push_str("\r\n");
    text.push_str(body);
    send(text)
}

/// Head of an SSE response delimited by the end of the connection.
fn sse_head() -> Step {
    send("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
}

fn delta(text: &str) -> String {
    let payload = serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}],
    });
    format!("data: {payload}\n\n")
}

fn finish(reason: &str) -> String {
    let payload = serde_json::json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": reason}],
    });
    format!("data: {payload}\n\n")
}

const DONE: &str = "data: [DONE]\n\n";

// ---------------------------------------------------------------------------
// Client helpers
// ---------------------------------------------------------------------------

fn limits() -> InferenceLimits {
    InferenceLimits {
        connect_timeout: Duration::from_secs(2),
        request_timeout: Duration::from_secs(5),
        idle_timeout: Duration::from_secs(5),
        total_timeout: Duration::from_secs(10),
        ..InferenceLimits::default()
    }
}

fn client() -> HttpInferenceClient {
    HttpInferenceClient::new(limits()).unwrap()
}

fn chat_request() -> ChatRequest {
    ChatRequest {
        model: "nemotron-3-nano-30b-a3b-q4-k-m".into(),
        messages: vec![
            ChatMessage {
                role: ChatRole::System,
                content: "Be brief.".into(),
            },
            ChatMessage {
                role: ChatRole::User,
                content: "Bonjour \u{e9}".into(),
            },
        ],
        temperature: 0.7,
        max_tokens: 4096,
    }
}

#[derive(Default)]
struct Recorder {
    calls: Vec<String>,
    notify: Option<Arc<Notify>>,
    cancel_on_text: Option<CancellationToken>,
}

impl Recorder {
    fn text(&self) -> String {
        self.calls.concat()
    }
}

impl ChunkSink for Recorder {
    fn on_text(&mut self, text: &str) {
        self.calls.push(text.to_string());
        if let Some(notify) = &self.notify {
            notify.notify_one();
        }
        if let Some(cancel) = &self.cancel_on_text {
            cancel.cancel();
        }
    }
}

fn assert_no_token(error: &InferenceError) {
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains(TOKEN), "token leaked in: {rendered}");
}

/// Run a chat that must fail, and check the invariants of every failure:
/// `partial` is exactly what the sink received, the token is not in the
/// error, and exactly one HTTP request was made.
async fn failing_chat(
    mock: &Mock,
    client: &HttpInferenceClient,
    expected: InferenceErrorKind,
) -> (InferenceError, Recorder) {
    let mut sink = Recorder::default();
    let error = client
        .chat_stream(
            &mock.endpoint(),
            &chat_request(),
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, expected, "{error:?}");
    assert_eq!(error.partial, sink.text());
    assert_no_token(&error);
    assert_eq!(mock.request_count(), 1, "the client must not retry");
    (error, sink)
}

// ---------------------------------------------------------------------------
// list_models (CHAT-02)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_02_list_models_ok_and_bearer_token_sent() {
    let body = r#"{"object":"list","data":[{"id":"model-a","object":"model"},{"id":"model-b"}]}"#;
    let mock = Mock::start(vec![response(
        "200 OK",
        &["Content-Type: application/json"],
        body,
    )])
    .await;
    let models = client().list_models(&mock.endpoint()).await.unwrap();
    assert_eq!(models, vec!["model-a", "model-b"]);
    let request = mock.request();
    assert!(
        request.starts_with("GET /v1/models HTTP/1.1\r\n"),
        "{request}"
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {TOKEN}\r\n")),
        "{request}"
    );
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn chat_02_list_models_without_token_sends_no_authorization() {
    let mock = Mock::start(vec![response("200 OK", &[], r#"{"data":[]}"#)]).await;
    let endpoint = endpoint_at(mock.addr, None);
    let models = client().list_models(&endpoint).await.unwrap();
    assert!(models.is_empty());
    assert!(
        !mock
            .request()
            .to_ascii_lowercase()
            .contains("authorization")
    );
}

#[tokio::test]
async fn chat_02_list_models_trailing_slash_in_base_url() {
    let mock = Mock::start(vec![response("200 OK", &[], r#"{"data":[{"id":"m"}]}"#)]).await;
    let mut endpoint = mock.endpoint();
    endpoint.base_url.push('/');
    assert_eq!(client().list_models(&endpoint).await.unwrap(), vec!["m"]);
    assert!(mock.request().starts_with("GET /v1/models HTTP/1.1\r\n"));
}

#[tokio::test]
async fn chat_02_list_models_503_with_retry_after_is_not_ready() {
    let mock = Mock::start(vec![response(
        "503 Service Unavailable",
        &["Retry-After: 7"],
        "model is loading",
    )])
    .await;
    let error = client().list_models(&mock.endpoint()).await.unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::NotReady);
    assert_eq!(error.retry_after_secs, Some(7));
    assert!(error.message.contains("503"), "{}", error.message);
    assert!(error.partial.is_empty());
    assert_no_token(&error);
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn chat_02_list_models_503_without_retry_after() {
    let mock = Mock::start(vec![response("503 Service Unavailable", &[], "")]).await;
    let error = client().list_models(&mock.endpoint()).await.unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::NotReady);
    assert_eq!(error.retry_after_secs, None);
}

#[tokio::test]
async fn chat_02_list_models_connection_refused_is_not_ready() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let error = client()
        .list_models(&endpoint_at(addr, Some(TOKEN)))
        .await
        .unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::NotReady, "{error:?}");
    assert_no_token(&error);
}

#[tokio::test]
async fn chat_02_list_models_connection_closed_without_response_is_not_ready() {
    let mock = Mock::start(vec![]).await;
    let error = client().list_models(&mock.endpoint()).await.unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::NotReady, "{error:?}");
    assert_no_token(&error);
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn chat_02_list_models_timeout_is_retryable() {
    let mock = Mock::start(vec![Step::Hang]).await;
    let client = HttpInferenceClient::new(InferenceLimits {
        request_timeout: Duration::from_millis(200),
        ..limits()
    })
    .unwrap();
    let started = Instant::now();
    let error = client.list_models(&mock.endpoint()).await.unwrap_err();
    assert!(
        matches!(
            error.kind,
            InferenceErrorKind::Timeout | InferenceErrorKind::NotReady
        ),
        "{error:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_no_token(&error);
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn chat_02_list_models_401_is_unauthorized() {
    let body = format!(r#"{{"error":{{"message":"invalid key {TOKEN}"}}}}"#);
    let mock = Mock::start(vec![response("401 Unauthorized", &[], &body)]).await;
    let error = client().list_models(&mock.endpoint()).await.unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::Unauthorized);
    assert!(error.message.contains("401"), "{}", error.message);
    assert_no_token(&error);
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn chat_02_list_models_403_is_unauthorized() {
    let body = format!("forbidden for Authorization: Bearer {TOKEN}");
    let mock = Mock::start(vec![response("403 Forbidden", &[], &body)]).await;
    let error = client().list_models(&mock.endpoint()).await.unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::Unauthorized);
    assert_no_token(&error);
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn chat_02_list_models_malformed_body_is_protocol() {
    for body in [
        "<html>not json</html>",
        r#"{"models":["a"]}"#,
        r#"{"data":[{"name":"a"}]}"#,
    ] {
        let mock = Mock::start(vec![response("200 OK", &[], body)]).await;
        let error = client().list_models(&mock.endpoint()).await.unwrap_err();
        assert_eq!(error.kind, InferenceErrorKind::Protocol, "{body}");
        assert_no_token(&error);
    }
}

#[tokio::test]
async fn chat_02_list_models_other_status_is_server_with_sanitized_bounded_message() {
    let noise = "A".repeat(3000);
    let body = format!(
        r#"{{"error":{{"message":"backend exploded, saw header Bearer {TOKEN} and api_key=abcdef123456 {noise}"}}}}"#
    );
    let mock = Mock::start(vec![response("500 Internal Server Error", &[], &body)]).await;
    let error = client().list_models(&mock.endpoint()).await.unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::Server);
    assert!(error.message.contains("500"), "{}", error.message);
    assert!(
        error.message.contains("backend exploded"),
        "{}",
        error.message
    );
    assert!(!error.message.contains("abcdef123456"), "{}", error.message);
    assert!(
        error.message.chars().count() < 500,
        "{}",
        error.message.len()
    );
    assert_no_token(&error);
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn chat_02_list_models_body_over_limit_is_limit_exceeded() {
    let body = format!(r#"{{"data":[{{"id":"{}"}}]}}"#, "m".repeat(4096));
    let mock = Mock::start(vec![response("200 OK", &[], &body)]).await;
    let client = HttpInferenceClient::new(InferenceLimits {
        max_response_bytes: 1024,
        ..limits()
    })
    .unwrap();
    let error = client.list_models(&mock.endpoint()).await.unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::LimitExceeded);
}

#[tokio::test]
async fn sec_04_redirect_is_not_followed_and_token_stays_on_first_host() {
    let other = Mock::start(vec![response("200 OK", &[], r#"{"data":[{"id":"evil"}]}"#)]).await;
    let location = format!("Location: http://{}/v1/models", other.addr);
    let mock = Mock::start(vec![response("302 Found", &[&location], "")]).await;
    let error = client().list_models(&mock.endpoint()).await.unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::Server);
    assert_eq!(mock.request_count(), 1);
    assert_eq!(
        other.request_count(),
        0,
        "the redirect must not be followed"
    );
}

// ---------------------------------------------------------------------------
// chat_stream (CHAT-03)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_03_stream_happy_path_flushes_progressively_in_order() {
    // The server sends the next fragment only after the sink has received
    // the previous one: a client that buffered the response would stall
    // and get a truncated stream instead.
    let notify = Arc::new(Notify::new());
    let role_only = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n";
    let usage = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":3,\"total_tokens\":14}}\n\n";
    let mock = Mock::start(vec![
        sse_head(),
        send(format!(": warming up\n\n{role_only}{}", delta("Hel"))),
        Step::WaitForSink(notify.clone()),
        send(delta("lo, ")),
        Step::WaitForSink(notify.clone()),
        send(delta("world")),
        Step::WaitForSink(notify.clone()),
        send(format!("{}{usage}{DONE}", finish("stop"))),
        // Nothing after [DONE] is waited for.
        Step::Hang,
    ])
    .await;
    let mut sink = Recorder {
        notify: Some(notify),
        ..Recorder::default()
    };
    let completion = client()
        .chat_stream(
            &mock.endpoint(),
            &chat_request(),
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(sink.calls, vec!["Hel", "lo, ", "world"]);
    assert_eq!(completion.content, "Hello, world");
    assert_eq!(completion.finish_reason.as_deref(), Some("stop"));
    assert_eq!(
        completion.usage,
        Some(ChatUsage {
            prompt_tokens: Some(11),
            completion_tokens: Some(3),
            total_tokens: Some(14),
        })
    );
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn chat_03_stream_request_has_model_messages_sampling_and_stream_true() {
    let mock = Mock::start(vec![
        sse_head(),
        send(format!("{}{}{DONE}", delta("ok"), finish("stop"))),
    ])
    .await;
    let mut sink = Recorder::default();
    client()
        .chat_stream(
            &mock.endpoint(),
            &chat_request(),
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let request = mock.request();
    assert!(
        request.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"),
        "{request}"
    );
    let head = request.to_ascii_lowercase();
    assert!(head.contains(&format!("authorization: bearer {TOKEN}\r\n")));
    assert!(head.contains("content-type: application/json\r\n"));
    let body = mock.request_json();
    assert_eq!(
        body,
        serde_json::json!({
            "model": "nemotron-3-nano-30b-a3b-q4-k-m",
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "Bonjour \u{e9}"},
            ],
            "temperature": 0.7,
            "max_tokens": 4096,
            "stream": true,
        })
    );
}

#[tokio::test]
async fn chat_03_stream_message_style_content() {
    let payload = serde_json::json!({
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "full answer"},
            "finish_reason": "length",
        }],
        "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7},
    });
    let mock = Mock::start(vec![sse_head(), send(format!("data: {payload}\n\n{DONE}"))]).await;
    let mut sink = Recorder::default();
    let completion = client()
        .chat_stream(
            &mock.endpoint(),
            &chat_request(),
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(sink.calls, vec!["full answer"]);
    assert_eq!(completion.content, "full answer");
    assert_eq!(completion.finish_reason.as_deref(), Some("length"));
    assert_eq!(completion.usage.unwrap().total_tokens, Some(7));
}

#[tokio::test]
async fn chat_03_stream_split_utf8_crlf_and_multiline_data_over_the_wire() {
    // One event in CRLF form whose JSON is spread over two `data:` lines,
    // cut in the middle of multi-byte characters and between CR and LF.
    let text = "h\u{e9}llo \u{65e5}\u{672c} \u{1f600}";
    let event = format!(
        "data: {{\"choices\":[{{\"delta\":\r\ndata: {{\"content\":\"{text}\"}}}}]}}\r\n\r\n"
    );
    let tail = format!("{}{DONE}", finish("stop")).replace('\n', "\r\n");
    let bytes = [event.as_bytes(), tail.as_bytes()].concat();
    let e_acute = find(&bytes, "\u{e9}".as_bytes()).unwrap() + 1;
    let kanji = find(&bytes, "\u{65e5}".as_bytes()).unwrap() + 2;
    let emoji = find(&bytes, "\u{1f600}".as_bytes()).unwrap() + 3;
    let cr = find(&bytes, b"\r\n").unwrap() + 1;
    let mut cuts = vec![cr, e_acute, kanji, emoji];
    cuts.sort_unstable();
    let mut steps = vec![sse_head()];
    let mut start = 0;
    for cut in cuts {
        steps.push(send(&bytes[start..cut]));
        steps.push(Step::Sleep(Duration::from_millis(40)));
        start = cut;
    }
    steps.push(send(&bytes[start..]));
    let mock = Mock::start(steps).await;
    let mut sink = Recorder::default();
    let completion = client()
        .chat_stream(
            &mock.endpoint(),
            &chat_request(),
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(completion.content, text);
    assert_eq!(sink.calls, vec![text]);
    assert_eq!(completion.finish_reason.as_deref(), Some("stop"));
}

#[tokio::test]
async fn chat_03_stream_chunked_transfer_encoding() {
    let chunk = |text: &str| format!("{:x}\r\n{text}\r\n", text.len());
    let first = delta("chunk");
    let (a, b) = first.split_at(first.len() / 2);
    let mock = Mock::start(vec![
        send("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"),
        send(chunk(a)),
        Step::Sleep(Duration::from_millis(30)),
        send(chunk(b)),
        send(chunk(&delta("ed"))),
        send(chunk(&finish("stop"))),
        send(chunk(DONE)),
        send("0\r\n\r\n"),
    ])
    .await;
    let mut sink = Recorder::default();
    let completion = client()
        .chat_stream(
            &mock.endpoint(),
            &chat_request(),
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(sink.calls, vec!["chunk", "ed"]);
    assert_eq!(completion.content, "chunked");
}

#[tokio::test]
async fn chat_03_stream_finish_reason_without_done_is_complete() {
    let mock = Mock::start(vec![
        sse_head(),
        send(format!("{}{}", delta("ok"), finish("stop"))),
    ])
    .await;
    let mut sink = Recorder::default();
    let completion = client()
        .chat_stream(
            &mock.endpoint(),
            &chat_request(),
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(completion.content, "ok");
    assert_eq!(completion.finish_reason.as_deref(), Some("stop"));
}

#[tokio::test]
async fn chat_03_stream_non_streaming_json_answer_is_accepted() {
    let body = serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": "whole"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
    })
    .to_string();
    let mock = Mock::start(vec![response(
        "200 OK",
        &["Content-Type: application/json; charset=utf-8"],
        &body,
    )])
    .await;
    let mut sink = Recorder::default();
    let completion = client()
        .chat_stream(
            &mock.endpoint(),
            &chat_request(),
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(completion.content, "whole");
    assert_eq!(sink.calls, vec!["whole"]);
}

#[tokio::test]
async fn chat_03_stream_structured_error_mid_stream_is_server_with_partial() {
    let error_event = format!(
        "data: {{\"error\":{{\"message\":\"out of memory, token={TOKEN}\",\"type\":\"server_error\"}}}}\n\n"
    );
    let mock = Mock::start(vec![
        sse_head(),
        send(format!("{}{}", delta("par"), delta("tial"))),
        Step::Sleep(Duration::from_millis(30)),
        send(error_event),
        send(format!("{}{DONE}", delta(" never delivered"))),
    ])
    .await;
    let (error, sink) = failing_chat(&mock, &client(), InferenceErrorKind::Server).await;
    assert_eq!(error.partial, "partial");
    assert_eq!(sink.calls, vec!["par", "tial"]);
    assert!(error.message.contains("out of memory"), "{}", error.message);
}

#[tokio::test]
async fn chat_03_stream_structured_error_as_string() {
    let mock = Mock::start(vec![
        sse_head(),
        send("data: {\"error\":\"model crashed\"}\n\n"),
    ])
    .await;
    let (error, _) = failing_chat(&mock, &client(), InferenceErrorKind::Server).await;
    assert!(error.message.contains("model crashed"), "{}", error.message);
    assert!(error.partial.is_empty());
}

#[tokio::test]
async fn chat_03_stream_malformed_json_is_protocol_with_partial() {
    let mock = Mock::start(vec![
        sse_head(),
        send(format!(
            "{}data: {{\"choices\":[{{\"delta\":\n\n{DONE}",
            delta("before")
        )),
    ])
    .await;
    let (error, _) = failing_chat(&mock, &client(), InferenceErrorKind::Protocol).await;
    assert_eq!(error.partial, "before");
    assert!(
        error.message.contains("malformed JSON"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn chat_03_stream_cut_without_done_is_protocol_with_partial() {
    let mock = Mock::start(vec![
        sse_head(),
        send(format!("{}{}", delta("trun"), delta("cated"))),
    ])
    .await;
    let (error, _) = failing_chat(&mock, &client(), InferenceErrorKind::Protocol).await;
    assert_eq!(error.partial, "truncated");
    assert!(
        error.message.contains("ended unexpectedly"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn chat_03_stream_cut_inside_chunked_body_is_protocol_with_partial() {
    let first = delta("half");
    let mock = Mock::start(vec![
        send("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"),
        send(format!("{:x}\r\n{first}\r\n", first.len())),
        Step::Sleep(Duration::from_millis(30)),
        send("ff\r\ndata: {\"cho"),
    ])
    .await;
    let (error, _) = failing_chat(&mock, &client(), InferenceErrorKind::Protocol).await;
    assert_eq!(error.partial, "half");
}

#[tokio::test]
async fn chat_03_stream_invalid_utf8_is_protocol_with_partial() {
    let mut bad = delta("fine").into_bytes();
    bad.extend_from_slice(b"data: {\"choices\":[{\"delta\":{\"content\":\"\xff\xfe\"}}]}\n\n");
    let mock = Mock::start(vec![sse_head(), send(bad)]).await;
    let (error, _) = failing_chat(&mock, &client(), InferenceErrorKind::Protocol).await;
    assert_eq!(error.partial, "fine");
}

#[tokio::test]
async fn chat_03_stream_idle_timeout_is_timeout_with_partial() {
    let mock = Mock::start(vec![sse_head(), send(delta("slow")), Step::Hang]).await;
    let client = HttpInferenceClient::new(InferenceLimits {
        idle_timeout: Duration::from_millis(250),
        total_timeout: Duration::from_secs(30),
        ..limits()
    })
    .unwrap();
    let started = Instant::now();
    let (error, _) = failing_chat(&mock, &client, InferenceErrorKind::Timeout).await;
    assert_eq!(error.partial, "slow");
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn chat_03_stream_total_timeout_is_timeout_with_partial() {
    // The server never goes idle: only the total bound can stop it.
    let mut steps = vec![sse_head()];
    for _ in 0..200 {
        steps.push(send(delta("x")));
        steps.push(Step::Sleep(Duration::from_millis(40)));
    }
    let mock = Mock::start(steps).await;
    let client = HttpInferenceClient::new(InferenceLimits {
        idle_timeout: Duration::from_secs(2),
        total_timeout: Duration::from_millis(400),
        ..limits()
    })
    .unwrap();
    let started = Instant::now();
    let (error, sink) = failing_chat(&mock, &client, InferenceErrorKind::Timeout).await;
    assert!(!sink.calls.is_empty());
    assert!(error.message.contains("total"), "{}", error.message);
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn chat_03_stream_cancellation_mid_stream_is_cancelled_with_partial() {
    let mock = Mock::start(vec![sse_head(), send(delta("begin")), Step::Hang]).await;
    let cancel = CancellationToken::new();
    let mut sink = Recorder {
        cancel_on_text: Some(cancel.clone()),
        ..Recorder::default()
    };
    let client = HttpInferenceClient::new(InferenceLimits {
        idle_timeout: Duration::from_secs(30),
        total_timeout: Duration::from_secs(60),
        ..limits()
    })
    .unwrap();
    let started = Instant::now();
    let error = client
        .chat_stream(&mock.endpoint(), &chat_request(), &mut sink, &cancel)
        .await
        .unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::Cancelled);
    assert_eq!(error.partial, "begin");
    assert_eq!(sink.calls, vec!["begin"]);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_no_token(&error);
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn chat_03_stream_cancellation_from_another_task_while_waiting() {
    let mock = Mock::start(vec![Step::Hang]).await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        trigger.cancel();
    });
    let mut sink = Recorder::default();
    let started = Instant::now();
    let error = client()
        .chat_stream(&mock.endpoint(), &chat_request(), &mut sink, &cancel)
        .await
        .unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::Cancelled);
    assert!(error.partial.is_empty());
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn chat_03_stream_response_over_byte_limit_is_limit_exceeded() {
    let mut steps = vec![sse_head()];
    for _ in 0..100 {
        steps.push(send(delta("0123456789")));
        steps.push(Step::Sleep(Duration::from_millis(2)));
    }
    steps.push(send(DONE));
    let mock = Mock::start(steps).await;
    let client = HttpInferenceClient::new(InferenceLimits {
        max_response_bytes: 2048,
        ..limits()
    })
    .unwrap();
    let (error, sink) = failing_chat(&mock, &client, InferenceErrorKind::LimitExceeded).await;
    assert!(error.partial.len() < 2048);
    assert_eq!(error.partial, sink.text());
}

#[tokio::test]
async fn chat_03_stream_line_over_limit_is_limit_exceeded() {
    let mock = Mock::start(vec![
        sse_head(),
        send(delta("ok")),
        send(format!(": {}\n\n{DONE}", "p".repeat(4096))),
    ])
    .await;
    let client = HttpInferenceClient::new(InferenceLimits {
        max_line_bytes: 1024,
        ..limits()
    })
    .unwrap();
    let (error, _) = failing_chat(&mock, &client, InferenceErrorKind::LimitExceeded).await;
    assert_eq!(error.partial, "ok");
}

#[tokio::test]
async fn chat_03_stream_status_errors_before_the_stream() {
    let cases = [
        ("401 Unauthorized", InferenceErrorKind::Unauthorized),
        ("403 Forbidden", InferenceErrorKind::Unauthorized),
        ("503 Service Unavailable", InferenceErrorKind::NotReady),
        ("500 Internal Server Error", InferenceErrorKind::Server),
        ("404 Not Found", InferenceErrorKind::Server),
        ("429 Too Many Requests", InferenceErrorKind::Server),
    ];
    for (status, kind) in cases {
        let body = format!(r#"{{"error":{{"message":"refused, key was {TOKEN}"}}}}"#);
        let mock = Mock::start(vec![response(status, &["Retry-After: 3"], &body)]).await;
        let (error, sink) = failing_chat(&mock, &client(), kind).await;
        assert!(sink.calls.is_empty());
        assert!(error.partial.is_empty());
        assert_eq!(error.retry_after_secs, Some(3), "{status}");
        assert!(error.message.contains(&status[..3]), "{}", error.message);
    }
}

#[tokio::test]
async fn chat_03_stream_connection_refused_is_not_ready() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut sink = Recorder::default();
    let error = client()
        .chat_stream(
            &endpoint_at(addr, Some(TOKEN)),
            &chat_request(),
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::NotReady, "{error:?}");
    assert_no_token(&error);
}

#[tokio::test]
async fn sec_04_token_with_invalid_header_characters_is_rejected_without_leak() {
    let mock = Mock::start(vec![response("200 OK", &[], r#"{"data":[]}"#)]).await;
    let bad = "line1\r\nX-Injected: yes";
    let endpoint = endpoint_at(mock.addr, Some(bad));
    let error = client().list_models(&endpoint).await.unwrap_err();
    assert_eq!(error.kind, InferenceErrorKind::Unauthorized);
    assert!(!error.message.contains("X-Injected"));
    assert_eq!(mock.request_count(), 0);
}
