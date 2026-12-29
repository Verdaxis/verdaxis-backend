//! The desk models through the Mistral chat completions API, with native tool
//! calls.
//!
//! A model that reasons can return its thinking as separate content parts. The
//! client drops those parts, so they never reach the user or the history.
//!
//! DeepSeek can write provider control text into the visible reply: DSML tool
//! markup or `<｜...｜>` thinking tokens. The client removes that text. When
//! the reply held control text and no native tool call, the model wrote its
//! tool call as text, so the client sends the same request one more time. A
//! transport failure, a timeout and HTTP 429 or 5xx also get one more attempt.
use std::time::Duration;

use reqwest::{Client, Response};
use serde_json::{Value, json};

use super::{ChatMessage, ChatReply, ChatRequest, DeskModel, ModelError, ModelFuture, ToolCall};
use super::{ToolSpec, Usage};

pub const CHAT_ENDPOINT: &str = "https://api.mistral.ai/v1/chat/completions";
pub const CREDENTIAL_VARIABLE: &str = "MISTRAL_API_KEY";
const RESPONSE_LIMIT: usize = 512 * 1024;
const TOTAL_TIMEOUT: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CREDENTIAL_BYTES: usize = 512;
/// A reply with more tool calls than this is not a valid desk reply. The
/// bound only limits memory: the orchestrator's turn limit is lower, and it
/// refuses each call past that limit without failing the turn.
const MAX_TOOL_CALLS_PER_REPLY: usize = 64;
const CONTROL_TOKEN_START: &str = "<｜";
const CONTROL_TOKEN_END: &str = "｜>";
const DSML_MARKER: &str = "DSML";

/// One shared client for the process. The key never enters an error or a log.
pub struct MistralDeskClient {
    http: Client,
    key: String,
    endpoint: String,
}

/// The result of one provider request that returned HTTP 200.
#[derive(Debug, PartialEq, Eq)]
enum Attempt {
    Clean(ChatReply),
    /// The reply held control text but no native tool call.
    LeakedToolText(ChatReply),
}

/// A failed provider request, and whether one more attempt may help.
struct Failure {
    code: ModelError,
    retryable: bool,
}

impl Failure {
    fn last(code: ModelError) -> Self {
        Self {
            code,
            retryable: false,
        }
    }
}

impl MistralDeskClient {
    pub fn from_environment() -> Result<Self, ModelError> {
        let key = std::env::var(CREDENTIAL_VARIABLE).unwrap_or_default();
        Self::new(key, CHAT_ENDPOINT)
    }

    /// A client for `endpoint`. Tests give a loopback endpoint.
    pub fn new(key: String, endpoint: &str) -> Result<Self, ModelError> {
        if key.is_empty() {
            return Err(ModelError::NoCredentials);
        }
        let unsafe_key = key.len() > MAX_CREDENTIAL_BYTES
            || !key.is_ascii()
            || key.chars().any(char::is_control);
        if unsafe_key {
            return Err(ModelError::CredentialRejected);
        }
        let http = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TOTAL_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("Verdaxis/1.0 Rust desk")
            .build()
            .map_err(|_| ModelError::ClientConfiguration)?;
        Ok(Self {
            http,
            key,
            endpoint: endpoint.to_owned(),
        })
    }

    async fn chat_with_retry(&self, request: &ChatRequest) -> Result<ChatReply, ModelError> {
        let body = request_body(request)?;
        if contains_bytes(&body, self.key.as_bytes()) {
            return Err(ModelError::CredentialRejected);
        }
        match self.send_once(&body).await {
            Ok(Attempt::Clean(reply)) => return Ok(reply),
            Ok(Attempt::LeakedToolText(_)) => {}
            Err(failure) if failure.retryable => {}
            Err(failure) => return Err(failure.code),
        }
        let second_attempt = 2;
        match self.send_once(&body).await {
            Ok(Attempt::Clean(reply)) => Ok(ChatReply {
                attempts: second_attempt,
                ..reply
            }),
            Ok(Attempt::LeakedToolText(reply)) => reply_after_second_leak(reply, second_attempt),
            Err(failure) => Err(failure.code),
        }
    }

    async fn send_once(&self, body: &[u8]) -> Result<Attempt, Failure> {
        let response = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.key)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .body(body.to_vec())
            .send()
            .await
            .map_err(transport_failure)?;
        let status = response.status().as_u16();
        if matches!(status, 401 | 403) {
            return Err(Failure::last(ModelError::NoCredentials));
        }
        let bytes = bounded_body(response).await?;
        if contains_bytes(&bytes, self.key.as_bytes()) {
            return Err(Failure::last(ModelError::CredentialEcho));
        }
        if status != 200 {
            let retryable = status == 429 || (500..600).contains(&status);
            return Err(Failure {
                code: ModelError::HttpStatus,
                retryable,
            });
        }
        parse_reply(&bytes).map_err(Failure::last)
    }
}

impl DeskModel for MistralDeskClient {
    fn chat<'a>(&'a self, request: &'a ChatRequest) -> ModelFuture<'a> {
        Box::pin(self.chat_with_retry(request))
    }
}

/// After the second reply that held control text, keep its visible text when
/// some remains; otherwise the model gave no usable answer.
fn reply_after_second_leak(reply: ChatReply, attempts: u32) -> Result<ChatReply, ModelError> {
    if reply.content.is_empty() {
        return Err(ModelError::ControlText);
    }
    Ok(ChatReply { attempts, ..reply })
}

fn transport_failure(error: reqwest::Error) -> Failure {
    let code = if error.is_timeout() {
        ModelError::Timeout
    } else {
        ModelError::Transport
    };
    Failure {
        code,
        retryable: true,
    }
}

async fn bounded_body(mut response: Response) -> Result<Vec<u8>, Failure> {
    let declared_too_long = response
        .content_length()
        .is_some_and(|length| length > RESPONSE_LIMIT as u64);
    if declared_too_long {
        return Err(Failure::last(ModelError::ResponseLimit));
    }
    let mut bytes = Vec::new();
    loop {
        let chunk = response.chunk().await.map_err(transport_failure)?;
        let Some(chunk) = chunk else {
            break;
        };
        if chunk.len() > RESPONSE_LIMIT - bytes.len() {
            return Err(Failure::last(ModelError::ResponseLimit));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|part| part == needle)
}

/// The request body: the sampling that the model accepts and the tools in their
/// order.
fn request_body(request: &ChatRequest) -> Result<Vec<u8>, ModelError> {
    let valid = super::is_supported_model(&request.model)
        && !request.messages.is_empty()
        && request.max_tokens > 0;
    if !valid {
        return Err(ModelError::InvalidRequest);
    }
    let messages: Vec<Value> = request.messages.iter().map(ChatMessage::to_wire).collect();
    let mut payload = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": request.max_tokens,
        "stream": false,
    });
    if request.model == super::MISTRAL_5_FLASH {
        // The provider refuses a temperature of 0 for this model. Low is its
        // shortest reasoning, so the user waits less.
        payload["reasoning_effort"] = json!("low");
    } else {
        payload["temperature"] = json!(0);
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request.tools.iter().map(ToolSpec::to_wire).collect();
        payload["tools"] = json!(tools);
        payload["tool_choice"] = json!("auto");
    }
    serde_json::to_vec(&payload).map_err(|_| ModelError::InvalidRequest)
}

/// One provider response with HTTP 200, with its control text removed.
fn parse_reply(bytes: &[u8]) -> Result<Attempt, ModelError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ModelError::InvalidResponse)?;
    let choices = value["choices"]
        .as_array()
        .ok_or(ModelError::InvalidResponse)?;
    let [choice] = choices.as_slice() else {
        return Err(ModelError::InvalidResponse);
    };
    let message = &choice["message"];
    let raw_content = message_text(&message["content"])?;
    let tool_calls = parse_tool_calls(&message["tool_calls"])?;
    let usage = Usage {
        prompt_tokens: value["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
        completion_tokens: value["usage"]["completion_tokens"].as_u64().unwrap_or(0),
    };
    let (content, had_control_text) = strip_control_text(&raw_content);
    // DSML markup without a native call is a tool call written as text; a
    // reply with nothing visible left is no answer. A thinking token after a
    // normal answer is only removed.
    let wrote_tool_call_as_text = raw_content.contains(DSML_MARKER) || content.is_empty();
    let leaked_tool_text = had_control_text && tool_calls.is_empty() && wrote_tool_call_as_text;
    let reply = ChatReply {
        content,
        tool_calls,
        usage,
        attempts: 1,
    };
    if leaked_tool_text {
        return Ok(Attempt::LeakedToolText(reply));
    }
    Ok(Attempt::Clean(reply))
}

/// Message content is a string, null, or a list of text and thinking parts.
/// Only the text is part of the answer.
fn message_text(content: &Value) -> Result<String, ModelError> {
    match content {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text.clone()),
        Value::Array(parts) => {
            let mut text = String::new();
            for part in parts.iter().filter(|part| part["type"] != "thinking") {
                let piece = part["text"].as_str().ok_or(ModelError::InvalidResponse)?;
                text.push_str(piece);
            }
            Ok(text)
        }
        _ => Err(ModelError::InvalidResponse),
    }
}

fn parse_tool_calls(calls: &Value) -> Result<Vec<ToolCall>, ModelError> {
    let calls = match calls {
        Value::Null => return Ok(Vec::new()),
        Value::Array(calls) => calls,
        _ => return Err(ModelError::InvalidResponse),
    };
    if calls.len() > MAX_TOOL_CALLS_PER_REPLY {
        return Err(ModelError::InvalidResponse);
    }
    let mut parsed = Vec::with_capacity(calls.len());
    for call in calls {
        let id = call["id"].as_str().ok_or(ModelError::InvalidResponse)?;
        let name = call["function"]["name"]
            .as_str()
            .ok_or(ModelError::InvalidResponse)?;
        let arguments = match &call["function"]["arguments"] {
            Value::String(text) => text.clone(),
            Value::Object(_) => call["function"]["arguments"].to_string(),
            _ => return Err(ModelError::InvalidResponse),
        };
        parsed.push(ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        });
    }
    Ok(parsed)
}

/// Remove provider control text. The result is the visible text and whether
/// any control text was found. A line with DSML markup is removed whole; a
/// `<｜...｜>` token is removed where it stands.
pub fn strip_control_text(text: &str) -> (String, bool) {
    let mut found = false;
    let mut kept_lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.contains(DSML_MARKER) {
            found = true;
        } else {
            kept_lines.push(line);
        }
    }
    let without_markup = kept_lines.join("\n");
    let mut visible = String::with_capacity(without_markup.len());
    let mut rest = without_markup.as_str();
    while let Some(start) = rest.find(CONTROL_TOKEN_START) {
        found = true;
        visible.push_str(&rest[..start]);
        let after_start = &rest[start + CONTROL_TOKEN_START.len()..];
        rest = match after_start.find(CONTROL_TOKEN_END) {
            Some(end) => &after_start[end + CONTROL_TOKEN_END.len()..],
            None => "",
        };
    }
    visible.push_str(rest);
    (visible.trim().to_owned(), found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(content: Value, tool_calls: Value) -> Vec<u8> {
        let body = json!({
            "choices": [{"message": {"content": content, "tool_calls": tool_calls}}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 5},
        });
        serde_json::to_vec(&body).unwrap()
    }

    #[test]
    fn control_tokens_and_dsml_lines_are_removed() {
        let (text, found) = strip_control_text("Best ask is 748.00.<｜end▁of▁thinking｜>");
        assert_eq!(text, "Best ask is 748.00.");
        assert!(found);
        let markup = "Checking.\n<｜DSML｜function_calls>\n</｜DSML｜function_calls>\nDone.";
        assert_eq!(
            strip_control_text(markup),
            ("Checking.\nDone.".to_owned(), true)
        );
        assert_eq!(
            strip_control_text("Plain text."),
            ("Plain text.".to_owned(), false)
        );
        assert_eq!(
            strip_control_text("Cut <｜unterminated"),
            ("Cut".to_owned(), true)
        );
    }

    #[test]
    fn native_tool_calls_are_parsed_with_usage() {
        let calls = json!([{
            "id": "call-1",
            "type": "function",
            "function": {"name": "find_offers", "arguments": "{\"market_product\":\"B100\"}"},
        }]);
        let parsed = parse_reply(&response(Value::Null, calls)).unwrap();
        let Attempt::Clean(reply) = parsed else {
            panic!("a native tool call is a clean reply");
        };
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].name, "find_offers");
        assert_eq!(reply.usage.prompt_tokens, 12);
        assert_eq!(reply.content, "");
    }

    #[test]
    fn leaked_tool_markup_without_native_calls_asks_for_a_retry() {
        let leaked = json!("<｜DSML｜invoke name=\"find_offers\">");
        let parsed = parse_reply(&response(leaked, Value::Null)).unwrap();
        assert!(matches!(parsed, Attempt::LeakedToolText(_)));
        let second = ChatReply {
            content: String::new(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            attempts: 1,
        };
        assert_eq!(
            reply_after_second_leak(second, 2),
            Err(ModelError::ControlText)
        );
    }

    #[test]
    fn a_thinking_token_after_an_answer_is_removed_without_a_retry() {
        let answer = json!("Best ask is 748.00.<｜end▁of▁thinking｜>");
        let parsed = parse_reply(&response(answer, Value::Null)).unwrap();
        let Attempt::Clean(reply) = parsed else {
            panic!("visible text with a thinking token is a clean reply");
        };
        assert_eq!(reply.content, "Best ask is 748.00.");
    }

    #[test]
    fn thinking_parts_are_dropped_and_other_unknown_parts_are_refused() {
        let thinking = json!({"type": "thinking",
            "thinking": [{"type": "text", "text": "Private reasoning."}]});
        let answer = json!([thinking, {"type": "text", "text": "Best ask is 748.00."}]);
        let Attempt::Clean(reply) = parse_reply(&response(answer, Value::Null)).unwrap() else {
            panic!("a reply with thinking is a clean reply");
        };
        assert_eq!(reply.content, "Best ask is 748.00.");
        let unknown = json!([thinking, {"type": "image_url", "image_url": "x"}]);
        assert_eq!(
            parse_reply(&response(unknown, Value::Null)),
            Err(ModelError::InvalidResponse)
        );
    }

    #[test]
    fn malformed_responses_are_refused() {
        assert_eq!(parse_reply(b"not json"), Err(ModelError::InvalidResponse));
        let two_choices = json!({"choices": [{"message": {}}, {"message": {}}]});
        let bytes = serde_json::to_vec(&two_choices).unwrap();
        assert_eq!(parse_reply(&bytes), Err(ModelError::InvalidResponse));
        let bad_call = json!([{"id": "x", "function": {"name": "a", "arguments": 3}}]);
        assert_eq!(
            parse_reply(&response(Value::Null, bad_call)),
            Err(ModelError::InvalidResponse)
        );
    }

    #[test]
    fn a_reply_with_many_tool_calls_is_parsed_up_to_the_memory_bound() {
        let calls = |count: usize| {
            let calls: Vec<Value> = (0..count)
                .map(|index| {
                    json!({
                        "id": format!("call-{index}"),
                        "function": {"name": "find_offers", "arguments": "{}"},
                    })
                })
                .collect();
            response(Value::Null, Value::Array(calls))
        };
        // More calls than the orchestrator's turn limit is a valid reply: the
        // orchestrator refuses the extra calls one by one.
        let Ok(Attempt::Clean(reply)) = parse_reply(&calls(17)) else {
            panic!("17 tool calls in one reply are a clean reply");
        };
        assert_eq!(reply.tool_calls.len(), 17);
        assert_eq!(
            parse_reply(&calls(MAX_TOOL_CALLS_PER_REPLY + 1)),
            Err(ModelError::InvalidResponse)
        );
    }

    #[test]
    fn request_body_has_tools_and_the_sampling_of_its_model() {
        let request = ChatRequest {
            model: super::super::MODELS[0].to_owned(),
            messages: vec![ChatMessage::User("Find B100 offers.".to_owned())],
            tools: vec![ToolSpec {
                name: "list_markets",
                description: "List markets.",
                parameters: json!({"type": "object", "properties": {}}),
            }],
            max_tokens: 800,
        };
        let body: Value = serde_json::from_slice(&request_body(&request).unwrap()).unwrap();
        assert_eq!(body["temperature"], 0);
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["tools"][0]["function"]["name"], "list_markets");
        let reasoning = ChatRequest {
            model: super::super::MISTRAL_5_FLASH.to_owned(),
            ..request
        };
        let body: Value = serde_json::from_slice(&request_body(&reasoning).unwrap()).unwrap();
        assert!(body.get("temperature").is_none());
        assert_eq!(body["reasoning_effort"], "low");
        assert_eq!(body["tool_choice"], "auto");
        let unknown = ChatRequest {
            model: "unknown".to_owned(),
            ..reasoning
        };
        assert_eq!(request_body(&unknown), Err(ModelError::InvalidRequest));
    }

    #[test]
    fn credentials_are_checked_before_any_request() {
        let missing = MistralDeskClient::new(String::new(), CHAT_ENDPOINT);
        assert_eq!(missing.err(), Some(ModelError::NoCredentials));
        let control = MistralDeskClient::new("key\n".to_owned(), CHAT_ENDPOINT);
        assert_eq!(control.err(), Some(ModelError::CredentialRejected));
    }
}
