//! `chat <environment>` terminal loop (spec section 8). It never asks a
//! configuration question (INV-6, CHAT-05).

use crate::progress::TerminalProgress;
use scwc_application::app::{App, ChatConnection};
use scwc_application::chat::{
    ChatBounds, ChatInput, ChatSession, HELP_TEXT, LocalCommand, parse_input,
};
use scwc_application::error::{AppError, AppResult};
use scwc_application::ports::{ChunkSink, InferenceErrorKind};
use scwc_domain::ExitPolicy;
use std::io::Write;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;

struct StdoutSink;

impl ChunkSink for StdoutSink {
    fn on_text(&mut self, text: &str) {
        // Flush progressively (CHAT-03).
        let mut out = std::io::stdout();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }
}

fn request_id(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4())
}

/// What `/exit`, `/quit`, end of input or an interrupt do, per the
/// environment's exit policy (CHAT-04, OD-9).
async fn leave(app: &App, c: &ChatConnection) -> AppResult<()> {
    match c.environment.exit_policy {
        ExitPolicy::KeepRunning => {
            eprintln!(
                "The runtime keeps running and keeps billing. Deployment {}.",
                c.deployment.id
            );
            eprintln!(
                "Delete it with: scaleway-client env destroy {} --deployment {}",
                c.environment.id, c.deployment.id
            );
            Ok(())
        }
        ExitPolicy::Destroy => kill(app, c).await,
    }
}

/// `/kill`: the explicit deletion authorization for the owned runtime.
/// Scoped, verified cleanup with no second prompt.
async fn kill(app: &App, c: &ChatConnection) -> AppResult<()> {
    eprintln!("Deleting runtime {} ...", c.deployment.id);
    let report = app
        .destroy(
            Some(c.environment.id.as_str()),
            Some(&c.deployment.id.to_string()),
            &request_id("chat-kill"),
        )
        .await?;
    eprintln!(
        "Runtime deleted; {} resources verified absent.",
        report.result.verified_absent.len()
    );
    Ok(())
}

pub async fn run(
    app: &App,
    environment: &str,
    progress: Arc<TerminalProgress>,
    shutdown: CancellationToken,
) -> AppResult<()> {
    // Provision or reuse. A failed provisioning always compensates,
    // whatever the exit policy.
    let connection = app.chat_connect(environment, &request_id("chat")).await?;
    progress.finish();
    for w in &connection.warnings {
        eprintln!("{w}");
    }
    let chat = connection
        .environment
        .chat
        .clone()
        .ok_or_else(|| AppError::usage("environment has no [chat] section"))?;
    eprintln!(
        "Connected to {} ({}). Model {}. Type /help for commands.",
        connection.endpoint.base_url,
        if connection.reused {
            "reused runtime"
        } else {
            "new runtime"
        },
        chat.model
    );
    let mut session = ChatSession::new(chat, ChatBounds::default());
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        eprint!("> ");
        let _ = std::io::stderr().flush();
        let line = tokio::select! {
            _ = shutdown.cancelled() => None,
            l = lines.next_line() => l.ok().flatten(),
        };
        let Some(line) = line else {
            eprintln!();
            return leave(app, &connection).await;
        };
        match parse_input(&line) {
            ChatInput::Empty => {}
            ChatInput::UnknownCommand(c) => {
                eprintln!("Unknown command /{c}. It was not sent to the model. Type /help.");
            }
            ChatInput::Command(LocalCommand::Help) => eprintln!("{HELP_TEXT}"),
            ChatInput::Command(LocalCommand::Clear) => {
                session.clear();
                eprintln!("Conversation cleared.");
            }
            ChatInput::Command(LocalCommand::Status) => {
                eprintln!(
                    "deployment {} | {} | {} | endpoint {} | {} messages in context",
                    connection.deployment.id,
                    connection.deployment.state,
                    connection
                        .deployment
                        .selected_hardware
                        .as_ref()
                        .map(|h| h.as_str())
                        .unwrap_or("-"),
                    connection.endpoint.base_url,
                    session.history().len()
                );
            }
            ChatInput::Command(LocalCommand::Kill) => return kill(app, &connection).await,
            ChatInput::Command(LocalCommand::Exit | LocalCommand::Quit) => {
                return leave(app, &connection).await;
            }
            ChatInput::Message(text) => {
                // An interrupt cancels this response. It does not delete a
                // healthy runtime.
                let cancel = shutdown.child_token();
                let result = session
                    .send(
                        app.ports.inference.as_ref(),
                        &connection.endpoint,
                        &text,
                        &mut StdoutSink,
                        &cancel,
                    )
                    .await;
                println!();
                match result {
                    Ok(done) => {
                        if let Some(u) = done.usage.and_then(|u| u.total_tokens) {
                            tracing::debug!("tokens used: {u}");
                        }
                    }
                    Err(e) if e.kind == InferenceErrorKind::Cancelled => {
                        eprintln!("Response cancelled. It was not added to the conversation.");
                    }
                    Err(e) => {
                        // Never retried automatically after partial output.
                        eprintln!("Response failed: {}", e.message);
                        if !e.partial.is_empty() {
                            eprintln!(
                                "The partial answer above was not added to the conversation."
                            );
                        }
                    }
                }
            }
        }
    }
}
