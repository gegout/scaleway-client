//! Inference chat session logic (spec section 8). Terminal handling lives
//! in the CLI; everything here is testable without a terminal.

use crate::ports::*;
use scwc_domain::ChatSpec;
use tokio_util::sync::CancellationToken;

/// Local commands never reach the model (CHAT-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCommand {
    Help,
    Clear,
    Status,
    Kill,
    Exit,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatInput {
    Empty,
    Command(LocalCommand),
    /// Starts with `/` but is not a known command. It is not sent to the
    /// model either: a typo must not leak into the conversation.
    UnknownCommand(String),
    Message(String),
}

pub fn parse_input(line: &str) -> ChatInput {
    let text = line.trim();
    if text.is_empty() {
        return ChatInput::Empty;
    }
    if let Some(rest) = text.strip_prefix('/') {
        let word = rest.split_whitespace().next().unwrap_or_default();
        return match word {
            "help" => ChatInput::Command(LocalCommand::Help),
            "clear" => ChatInput::Command(LocalCommand::Clear),
            "status" => ChatInput::Command(LocalCommand::Status),
            "kill" => ChatInput::Command(LocalCommand::Kill),
            "exit" => ChatInput::Command(LocalCommand::Exit),
            "quit" => ChatInput::Command(LocalCommand::Quit),
            other => ChatInput::UnknownCommand(other.to_owned()),
        };
    }
    ChatInput::Message(text.to_owned())
}

pub const HELP_TEXT: &str = "\
/help    show this help
/clear   forget the conversation so far
/status  show the runtime and endpoint
/kill    delete the owned runtime now (verified cleanup, no second prompt)
/exit    leave; a healthy runtime keeps running and keeps billing by default
/quit    same as /exit";

/// Bounds on conversation context (CHAT-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatBounds {
    pub max_messages: usize,
    pub max_chars: usize,
    pub max_input_chars: usize,
}

impl Default for ChatBounds {
    fn default() -> Self {
        Self {
            max_messages: 64,
            max_chars: 200_000,
            max_input_chars: 32_000,
        }
    }
}

pub struct ChatSession {
    spec: ChatSpec,
    bounds: ChatBounds,
    /// Completed exchanges only. A cancelled or failed response is never
    /// committed (CHAT-03).
    history: Vec<ChatMessage>,
}

impl ChatSession {
    pub fn new(spec: ChatSpec, bounds: ChatBounds) -> Self {
        Self {
            spec,
            bounds,
            history: Vec::new(),
        }
    }

    pub fn history(&self) -> &[ChatMessage] {
        &self.history
    }

    pub fn clear(&mut self) {
        self.history.clear();
    }

    fn trim(&mut self) {
        // Drop the oldest exchanges first, in pairs, to stay within bounds.
        let chars = |h: &[ChatMessage]| h.iter().map(|m| m.content.chars().count()).sum::<usize>();
        while self.history.len() > self.bounds.max_messages
            || (chars(&self.history) > self.bounds.max_chars && self.history.len() > 2)
        {
            let drop = 2.min(self.history.len());
            self.history.drain(..drop);
        }
    }

    /// The request for one user message: system prompt, bounded history,
    /// then the new message, with the configured model and sampling.
    pub fn request_for(&self, user: &str) -> ChatRequest {
        let mut messages = Vec::with_capacity(self.history.len() + 2);
        if let Some(system) = self.spec.system_prompt.as_ref().filter(|s| !s.is_empty()) {
            messages.push(ChatMessage {
                role: ChatRole::System,
                content: system.clone(),
            });
        }
        messages.extend(self.history.iter().cloned());
        messages.push(ChatMessage {
            role: ChatRole::User,
            content: user.to_owned(),
        });
        ChatRequest {
            model: self.spec.model.clone(),
            messages,
            temperature: self.spec.temperature,
            max_tokens: self.spec.max_tokens,
        }
    }

    /// Send one message and stream the answer. There is no automatic retry:
    /// a failure after partial output is reported as is.
    pub async fn send(
        &mut self,
        client: &dyn InferenceClient,
        endpoint: &InferenceEndpoint,
        user: &str,
        sink: &mut dyn ChunkSink,
        cancel: &CancellationToken,
    ) -> Result<ChatCompletion, InferenceError> {
        if user.chars().count() > self.bounds.max_input_chars {
            return Err(InferenceError {
                kind: InferenceErrorKind::LimitExceeded,
                message: format!(
                    "message is longer than {} characters",
                    self.bounds.max_input_chars
                ),
                partial: String::new(),
                retry_after_secs: None,
            });
        }
        let request = self.request_for(user);
        let completion = client.chat_stream(endpoint, &request, sink, cancel).await?;
        // Commit only a complete response.
        self.history.push(ChatMessage {
            role: ChatRole::User,
            content: user.to_owned(),
        });
        self.history.push(ChatMessage {
            role: ChatRole::Assistant,
            content: completion.content.clone(),
        });
        self.trim();
        Ok(completion)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ChatSpec {
        ChatSpec {
            endpoint: "chat".into(),
            model: "nemotron-3-nano-30b-a3b-q4-k-m".into(),
            temperature: 0.7,
            max_tokens: 4096,
            system_prompt: Some("Be brief.".into()),
            api_key_ref: None,
            allow_plain_http: true,
        }
    }

    #[test]
    fn chat_04_local_commands_are_recognized_and_never_messages() {
        use ChatInput as I;
        use LocalCommand as C;
        assert_eq!(parse_input("/help"), I::Command(C::Help));
        assert_eq!(parse_input("  /clear  "), I::Command(C::Clear));
        assert_eq!(parse_input("/status"), I::Command(C::Status));
        assert_eq!(parse_input("/kill"), I::Command(C::Kill));
        assert_eq!(parse_input("/exit"), I::Command(C::Exit));
        assert_eq!(parse_input("/quit now"), I::Command(C::Quit));
        assert_eq!(parse_input(""), I::Empty);
        assert_eq!(parse_input("   "), I::Empty);
        // A mistyped command is not forwarded to the model.
        assert_eq!(parse_input("/kil"), I::UnknownCommand("kil".into()));
        assert_eq!(parse_input("hello /kill"), I::Message("hello /kill".into()));
    }

    #[test]
    fn chat_03_request_carries_system_prompt_history_model_and_sampling() {
        let mut s = ChatSession::new(spec(), ChatBounds::default());
        s.history.push(ChatMessage {
            role: ChatRole::User,
            content: "hi".into(),
        });
        s.history.push(ChatMessage {
            role: ChatRole::Assistant,
            content: "hello".into(),
        });
        let r = s.request_for("again");
        assert_eq!(r.model, "nemotron-3-nano-30b-a3b-q4-k-m");
        assert_eq!(r.max_tokens, 4096);
        assert!((r.temperature - 0.7).abs() < 1e-9);
        let roles: Vec<&ChatRole> = r.messages.iter().map(|m| &m.role).collect();
        assert_eq!(
            roles,
            [
                &ChatRole::System,
                &ChatRole::User,
                &ChatRole::Assistant,
                &ChatRole::User
            ]
        );
        assert_eq!(r.messages[3].content, "again");
    }

    #[test]
    fn chat_05_history_is_bounded() {
        let mut s = ChatSession::new(
            spec(),
            ChatBounds {
                max_messages: 4,
                max_chars: 1_000,
                max_input_chars: 100,
            },
        );
        for i in 0..10 {
            s.history.push(ChatMessage {
                role: ChatRole::User,
                content: format!("q{i}"),
            });
            s.history.push(ChatMessage {
                role: ChatRole::Assistant,
                content: format!("a{i}"),
            });
            s.trim();
        }
        assert_eq!(s.history().len(), 4);
        assert_eq!(s.history()[0].content, "q8");
        s.clear();
        assert!(s.history().is_empty());
    }
}
