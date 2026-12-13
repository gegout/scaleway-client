//! Chat session tests (spec 10.1 "Chat" row) at the application level.
//! SSE parsing itself is tested in `crates/inference`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use scwc_application::app::App;
use scwc_application::chat::{ChatBounds, ChatSession};
use scwc_application::ports::*;
use scwc_domain::*;
use scwc_test_support::*;
use tokio_util::sync::CancellationToken;

struct Collect(Vec<String>);
impl ChunkSink for Collect {
    fn on_text(&mut self, text: &str) {
        self.0.push(text.to_owned());
    }
}

fn app(h: &Harness) -> App {
    App::new(
        h.ports.clone(),
        test_config(),
        "test:1:0".into(),
        CancellationToken::new(),
    )
}

fn endpoint() -> InferenceEndpoint {
    InferenceEndpoint {
        base_url: "http://203.0.113.9:8330/v1".into(),
        token: None,
        trusted_certificate_pem: None,
    }
}

fn session() -> ChatSession {
    ChatSession::new(nemotron().chat.unwrap(), ChatBounds::default())
}

#[tokio::test]
async fn chat_03_only_complete_responses_are_committed_to_history() {
    let fake = FakeInference::healthy(NEMOTRON_MODEL);
    fake.set_chats(vec![Ok(vec!["Hel".into(), "lo".into()])]);
    let mut s = session();
    let mut sink = Collect(Vec::new());
    let done = s
        .send(
            &fake,
            &endpoint(),
            "hi",
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(done.content, "Hello");
    assert_eq!(sink.0, ["Hel", "lo"], "flushed progressively, in order");
    assert_eq!(s.history().len(), 2);
    // The second request carries the history and the configured sampling.
    s.send(
        &fake,
        &endpoint(),
        "again",
        &mut sink,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests[1].messages.len(), 3);
    assert_eq!(requests[1].max_tokens, 4096);
    assert_eq!(requests[1].model, NEMOTRON_MODEL);
}

#[tokio::test]
async fn chat_03_partial_output_is_never_committed_and_never_retried() {
    let fake = FakeInference::healthy(NEMOTRON_MODEL);
    fake.set_chats(vec![Err(InferenceError {
        kind: InferenceErrorKind::Protocol,
        message: "stream ended unexpectedly".into(),
        partial: "half an ans".into(),
        retry_after_secs: None,
    })]);
    let mut s = session();
    let mut sink = Collect(Vec::new());
    let err = s
        .send(
            &fake,
            &endpoint(),
            "hi",
            &mut sink,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.partial, "half an ans");
    assert!(s.history().is_empty());
    assert_eq!(fake.requests.lock().unwrap().len(), 1, "no automatic retry");
}

#[tokio::test]
async fn chat_03_cancelling_a_response_keeps_history_clean_and_the_runtime_alive() {
    let h = Harness::new();
    h.register_nemotron().await;
    let a = app(&h);
    let c = a.chat_connect("nemotron", "chat-1").await.unwrap();
    let mut s = ChatSession::new(c.environment.chat.clone().unwrap(), ChatBounds::default());
    let cancel = CancellationToken::new();
    cancel.cancel();
    h.cloud.clear_calls();
    let err = s
        .send(
            h.inference.as_ref(),
            &c.endpoint,
            "hi",
            &mut Collect(Vec::new()),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, InferenceErrorKind::Cancelled);
    assert!(s.history().is_empty());
    // Cancelling a response does not delete a healthy runtime.
    assert!(h.cloud.mutations().is_empty());
    assert_eq!(h.cloud.server_ids().len(), 1);
}

#[tokio::test]
async fn chat_04_kill_destroys_the_owned_runtime_and_exit_keeps_it() {
    let h = Harness::new();
    let env = h.register_nemotron().await;
    let a = app(&h);
    let c = a.chat_connect("nemotron", "chat-1").await.unwrap();
    // `/exit` and `/quit` with the default policy: nothing is touched.
    assert_eq!(env.exit_policy, ExitPolicy::KeepRunning);
    assert_eq!(h.cloud.server_ids().len(), 1);
    // `/kill` is this call: scoped to the environment and the deployment,
    // verified cleanup, no second prompt.
    let report = a
        .destroy(
            Some("nemotron"),
            Some(&c.deployment.id.to_string()),
            "chat-kill-1",
        )
        .await
        .unwrap()
        .result;
    assert!(report.is_clean());
    assert_eq!(h.billable_left(), 0);
    assert!(h.cloud.snapshot_exists(NEMOTRON_SNAPSHOT));
}

#[tokio::test]
async fn chat_04_failed_provisioning_compensates_whatever_the_exit_policy() {
    let h = Harness::new();
    let mut env = nemotron();
    env.exit_policy = ExitPolicy::KeepRunning;
    h.ports.catalog.put_environment(&env).await.unwrap();
    h.inference.set_chats(vec![Err(inference_error(
        InferenceErrorKind::Server,
        "boom",
    ))]);
    let a = app(&h);
    assert!(a.chat_connect("nemotron", "chat-1").await.is_err());
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn chat_05_oversized_input_is_refused_locally() {
    let fake = FakeInference::healthy(NEMOTRON_MODEL);
    let mut s = ChatSession::new(
        nemotron().chat.unwrap(),
        ChatBounds {
            max_messages: 8,
            max_chars: 1000,
            max_input_chars: 10,
        },
    );
    let err = s
        .send(
            &fake,
            &endpoint(),
            &"x".repeat(11),
            &mut Collect(Vec::new()),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, InferenceErrorKind::LimitExceeded);
    assert!(fake.requests.lock().unwrap().is_empty());
}
