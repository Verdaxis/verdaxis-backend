//! The desk model boundary: native tool calling over the Mistral chat API.
//!
//! The orchestrator depends on the [`DeskModel`] trait only, so tests use a
//! scripted model and never call a provider. No provider body, credential or
//! message content enters a [`ModelError`].
pub mod mistral;

use std::{future::Future, pin::Pin};

use serde::Serialize;
use serde_json::{Value, json};

/// The models that the desk may call. `DESK_MODEL` must name one of them.
pub const MODELS: [&str; 2] = ["deepseek-v4-1-flash-1017", MISTRAL_5_FLASH];

/// A model that always reasons. It refuses a fixed temperature.
pub const MISTRAL_5_FLASH: &str = "mistral-5-flash";

pub fn is_supported_model(model: &str) -> bool {
    MODELS.contains(&model)
}

/// One function call that the model asked for. `arguments` is the JSON text
/// that the model wrote; the tool layer parses and checks it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// One message of a chat request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatMessage {
    System(String),
    User(String),
    Assistant {
        content: String,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        tool_call_id: String,
        name: String,
        content: String,
    },
}

impl ChatMessage {
    /// The message in the provider's wire format.
    pub fn to_wire(&self) -> Value {
        match self {
            Self::System(content) => json!({"role": "system", "content": content}),
            Self::User(content) => json!({"role": "user", "content": content}),
            Self::Assistant {
                content,
                tool_calls,
            } => {
                let mut message = json!({"role": "assistant", "content": content});
                if !tool_calls.is_empty() {
                    let calls: Vec<Value> = tool_calls.iter().map(tool_call_wire).collect();
                    message["tool_calls"] = json!(calls);
                }
                message
            }
            Self::Tool {
                tool_call_id,
                name,
                content,
            } => json!({
                "role": "tool",
                "tool_call_id": tool_call_id,
                "name": name,
                "content": content,
            }),
        }
    }
}

fn tool_call_wire(call: &ToolCall) -> Value {
    json!({
        "id": call.id,
        "type": "function",
        "function": {"name": call.name, "arguments": call.arguments},
    })
}

/// One function that the model may call, with its JSON Schema parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

impl ToolSpec {
    pub fn to_wire(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.parameters,
            },
        })
    }
}

pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
}

/// Token counts that the provider reported; zero when it reported none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// The model's answer: visible text, tool calls, or both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatReply {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    /// The number of provider requests that this reply used (1 or 2).
    pub attempts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelError {
    NoCredentials,
    CredentialRejected,
    ClientConfiguration,
    InvalidRequest,
    Transport,
    Timeout,
    HttpStatus,
    ResponseLimit,
    InvalidResponse,
    CredentialEcho,
    /// The reply held only provider control text, also after one retry.
    ControlText,
}

impl ModelError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoCredentials => "no_credentials",
            Self::CredentialRejected => "credential_rejected",
            Self::ClientConfiguration => "client_configuration",
            Self::InvalidRequest => "invalid_request",
            Self::Transport => "transport",
            Self::Timeout => "timeout",
            Self::HttpStatus => "http_status",
            Self::ResponseLimit => "response_limit",
            Self::InvalidResponse => "invalid_response",
            Self::CredentialEcho => "credential_echo",
            Self::ControlText => "control_text",
        }
    }
}

pub type ModelFuture<'a> = Pin<Box<dyn Future<Output = Result<ChatReply, ModelError>> + Send + 'a>>;

/// The process-lifetime model transport of the desk.
pub trait DeskModel: Send + Sync {
    fn chat<'a>(&'a self, request: &'a ChatRequest) -> ModelFuture<'a>;
}
