//! The Gemini Live upstream: one `BidiGenerateContent` WebSocket per voice
//! session.
//!
//! The server key travels only in the `x-goog-api-key` header of the
//! handshake: never in the URL, a log line, an error or a client frame. The
//! key has no `Debug` output. A failure keeps only an [`UpstreamError`] code.
//!
//! The wire messages follow the Live API: one `setup` message, then
//! `realtimeInput` audio and `toolResponse` messages from the gateway, and
//! `setupComplete`, `serverContent` and `toolCall` messages from the model.
//! The model may send a JSON message in a text or a binary frame.
use std::{collections::VecDeque, fmt, time::Duration};

use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::{
    net::TcpStream,
    time::{Instant, timeout_at},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::HeaderValue,
        protocol::{WebSocketConfig, frame::coding::CloseCode},
    },
};

use super::{
    BoxFuture, LiveVoiceSession, ToolInvocation, UpstreamError, UpstreamEvent, UpstreamInput,
    VoiceMode, VoiceSessionFactory, VoiceSetup,
};
use crate::desk::llm::ToolSpec;

/// The Live API endpoint. The key is not part of it.
pub const ENDPOINT: &str = "wss://generativelanguage.googleapis.com/ws/\
google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
/// The deployed variable that holds the server key.
pub const CREDENTIAL_VARIABLE: &str = "GEMINI_API_KEY";
const KEY_HEADER: &str = "x-goog-api-key";
const MAX_CREDENTIAL_BYTES: usize = 512;
/// The longest wait for the connection and the model's `setupComplete`.
const CONNECT_DEADLINE: Duration = Duration::from_secs(10);
/// How long the session waits for late transcript text after the model's
/// `generationComplete`. The Live API does not promise an order between the
/// transcript and the other messages, and no speech may be released with
/// words that the transcript lacks.
const TRANSCRIPT_SETTLE: Duration = Duration::from_millis(250);
/// The longest wait to hand one message to the model connection.
const SEND_DEADLINE: Duration = Duration::from_secs(10);
/// The largest message that the model may send. Audio chunks are a few
/// kilobytes; this bound stops a runaway message.
const MAX_UPSTREAM_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
/// The microphone format that the gateway forwards.
const INPUT_AUDIO_MIME: &str = "audio/pcm;rate=16000";
/// The media type of the model's audio. The gateway relays only 24 kHz
/// 16-bit signed little-endian mono PCM, the format of the browser player.
const OUTPUT_AUDIO_TYPE: &str = "audio/pcm";
/// The sample rate of the model's audio, as its `rate` parameter writes it.
const OUTPUT_SAMPLE_RATE: &str = "24000";
/// One 16-bit sample has two bytes.
const BYTES_PER_SAMPLE: usize = 2;

/// Why the startup credential was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialError {
    Missing,
    Rejected,
}

impl CredentialError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "voice_credential_missing",
            Self::Rejected => "voice_credential_rejected",
        }
    }
}

/// The server key. It has no `Debug` or `Display` output.
struct ApiKey(String);

/// Opens Gemini Live sessions with the server key.
pub struct GeminiLiveFactory {
    key: ApiKey,
    model: String,
    voice: String,
    endpoint: String,
}

impl fmt::Debug for GeminiLiveFactory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GeminiLiveFactory")
            .field("model", &self.model)
            .field("voice", &self.voice)
            .finish_non_exhaustive()
    }
}

impl GeminiLiveFactory {
    /// The factory of the deployed key.
    pub fn from_environment(model: &str, voice: &str) -> Result<Self, CredentialError> {
        let key = std::env::var(CREDENTIAL_VARIABLE).unwrap_or_default();
        Self::new(key, model, voice, ENDPOINT)
    }

    /// A factory for `endpoint`. Tests give a loopback endpoint.
    pub fn new(
        key: String,
        model: &str,
        voice: &str,
        endpoint: &str,
    ) -> Result<Self, CredentialError> {
        if key.is_empty() {
            return Err(CredentialError::Missing);
        }
        // The key must be a valid header value of printable ASCII.
        let unsafe_key =
            key.len() > MAX_CREDENTIAL_BYTES || !key.bytes().all(|byte| byte.is_ascii_graphic());
        if unsafe_key {
            return Err(CredentialError::Rejected);
        }
        Ok(Self {
            key: ApiKey(key),
            model: model.to_owned(),
            voice: voice.to_owned(),
            endpoint: endpoint.to_owned(),
        })
    }

    async fn open(&self, setup: VoiceSetup) -> Result<Box<dyn LiveVoiceSession>, UpstreamError> {
        let mut request = self
            .endpoint
            .as_str()
            .into_client_request()
            .map_err(|_| UpstreamError::Unavailable)?;
        let mut key = HeaderValue::from_str(&self.key.0).map_err(|_| UpstreamError::Rejected)?;
        key.set_sensitive(true);
        request.headers_mut().insert(KEY_HEADER, key);
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_UPSTREAM_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_UPSTREAM_MESSAGE_BYTES));
        // Small audio messages must not wait for Nagle's algorithm.
        let disable_nagle = true;
        let (mut socket, _response) =
            connect_async_with_config(request, Some(config), disable_nagle)
                .await
                .map_err(|_| UpstreamError::Unavailable)?;
        let message = setup_message(&self.model, &self.voice, &setup).to_string();
        socket
            .send(Message::text(message))
            .await
            .map_err(|_| UpstreamError::Unavailable)?;
        // The model answers the setup before anything else.
        loop {
            let Some(received) = socket.next().await else {
                return Err(UpstreamError::Rejected);
            };
            let received = received.map_err(|_| UpstreamError::Unavailable)?;
            match message_text(&received) {
                MessageText::Json(text) => match parse_server_message(text)? {
                    ServerMessage::SetupComplete => break,
                    // A usage or session message carries no event.
                    ServerMessage::Events(events) if events.is_empty() => {}
                    ServerMessage::Events(_) => return Err(UpstreamError::Protocol),
                },
                MessageText::Closed(_) => return Err(UpstreamError::Rejected),
                MessageText::Control => {}
                MessageText::Invalid => return Err(UpstreamError::Protocol),
            }
        }
        let session = GeminiLiveSession {
            socket,
            pending: VecDeque::new(),
            settle_until: None,
        };
        Ok(Box::new(session) as Box<dyn LiveVoiceSession>)
    }
}

impl VoiceSessionFactory for GeminiLiveFactory {
    fn connect(
        &self,
        setup: VoiceSetup,
    ) -> BoxFuture<'_, Result<Box<dyn LiveVoiceSession>, UpstreamError>> {
        Box::pin(async move {
            tokio::time::timeout(CONNECT_DEADLINE, self.open(setup))
                .await
                .map_err(|_| UpstreamError::Unavailable)?
        })
    }

    fn model(&self) -> &str {
        &self.model
    }
}

/// The `setup` message of a session. A call answers in the prebuilt `voice`, transcribes
/// both sides and may call the tools. A dictation only transcribes the
/// user's speech; its answers are not used.
pub fn setup_message(model: &str, voice: &str, setup: &VoiceSetup) -> Value {
    let mut body = Map::new();
    body.insert("model".to_owned(), json!(format!("models/{model}")));
    body.insert("inputAudioTranscription".to_owned(), json!({}));
    if setup.mode == VoiceMode::Call {
        body.insert(
            "generationConfig".to_owned(),
            json!({
                "responseModalities": ["AUDIO"],
                "speechConfig": {"voiceConfig": {"prebuiltVoiceConfig": {"voiceName": voice}}},
            }),
        );
        body.insert("outputAudioTranscription".to_owned(), json!({}));
        if let Some(instruction) = &setup.instruction {
            body.insert(
                "systemInstruction".to_owned(),
                json!({"parts": [{"text": instruction}]}),
            );
        }
        if !setup.tools.is_empty() {
            let declarations: Vec<Value> = setup.tools.iter().map(function_declaration).collect();
            body.insert(
                "tools".to_owned(),
                json!([{"functionDeclarations": declarations}]),
            );
        }
    }
    json!({"setup": Value::Object(body)})
}

/// One tool as a Live function declaration, with its JSON Schema under
/// `parametersJsonSchema`.
fn function_declaration(spec: &ToolSpec) -> Value {
    let mut schema = spec.parameters.clone();
    if let Some(fields) = schema.as_object_mut() {
        fields.remove("$schema");
    }
    json!({
        "name": spec.name,
        "description": spec.description,
        "parametersJsonSchema": schema,
    })
}

/// The Live message of one gateway input.
pub fn input_message(input: &UpstreamInput) -> Value {
    match input {
        UpstreamInput::Audio(audio) => json!({
            "realtimeInput": {"audio": {"data": STANDARD.encode(audio), "mimeType": INPUT_AUDIO_MIME}}
        }),
        UpstreamInput::AudioEnd => json!({"realtimeInput": {"audioStreamEnd": true}}),
        UpstreamInput::ToolResults(results) => {
            let responses: Vec<Value> = results
                .iter()
                .map(|result| {
                    json!({"id": result.id, "name": result.name, "response": result_object(&result.response)})
                })
                .collect();
            json!({"toolResponse": {"functionResponses": responses}})
        }
    }
}

/// A function response must be a JSON object.
fn result_object(response: &Value) -> Value {
    if response.is_object() {
        response.clone()
    } else {
        json!({"output": response})
    }
}

/// One message of the model, after parsing.
#[derive(Debug, PartialEq)]
pub enum ServerMessage {
    SetupComplete,
    /// The events of the message, in order. Usage, session and `goAway`
    /// messages have none.
    Events(Vec<UpstreamEvent>),
}

/// Parse one JSON message of the model. The events keep the order in which
/// the user hears them: the user's words, an interruption, the model's
/// audio and words, then the end of the turn.
pub fn parse_server_message(text: &str) -> Result<ServerMessage, UpstreamError> {
    let message: Value = serde_json::from_str(text).map_err(|_| UpstreamError::Protocol)?;
    if !message.is_object() {
        return Err(UpstreamError::Protocol);
    }
    if message.get("setupComplete").is_some() {
        return Ok(ServerMessage::SetupComplete);
    }
    let mut events = Vec::new();
    if let Some(content) = message.get("serverContent") {
        server_content(content, &mut events)?;
    }
    if let Some(calls) = message.pointer("/toolCall/functionCalls") {
        events.push(UpstreamEvent::ToolCalls(tool_calls(calls)?));
    }
    Ok(ServerMessage::Events(events))
}

fn is_true(value: Option<&Value>) -> bool {
    value.and_then(Value::as_bool) == Some(true)
}

fn server_content(content: &Value, events: &mut Vec<UpstreamEvent>) -> Result<(), UpstreamError> {
    if let Some(input) = content.get("inputTranscription") {
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let finished = is_true(input.get("finished"));
        if !text.is_empty() || finished {
            events.push(UpstreamEvent::InputTranscript {
                text: text.to_owned(),
                finished,
            });
        }
    }
    if is_true(content.get("interrupted")) {
        events.push(UpstreamEvent::Interrupted);
    }
    let parts = content
        .pointer("/modelTurn/parts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for part in parts {
        let Some(inline) = part.get("inlineData") else {
            continue;
        };
        let mime = inline
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_audio(mime) {
            // Not speech, for example an image: nothing to relay.
            continue;
        }
        // Audio in another format would play as noise: refuse it.
        if !is_output_pcm(mime) {
            return Err(UpstreamError::Protocol);
        }
        let data = inline
            .get("data")
            .and_then(Value::as_str)
            .ok_or(UpstreamError::Protocol)?;
        let audio = STANDARD.decode(data).map_err(|_| UpstreamError::Protocol)?;
        if !audio.len().is_multiple_of(BYTES_PER_SAMPLE) {
            return Err(UpstreamError::Protocol);
        }
        if !audio.is_empty() {
            events.push(UpstreamEvent::Audio(Bytes::from(audio)));
        }
    }
    if let Some(output) = content.get("outputTranscription") {
        let said = output
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // The end mark may come on the last words or alone, on an empty
        // chunk; both are kept.
        let finished = is_true(output.get("finished"));
        if !said.is_empty() || finished {
            events.push(UpstreamEvent::OutputTranscript {
                text: said.to_owned(),
                finished,
            });
        }
    }
    if is_true(content.get("generationComplete")) {
        events.push(UpstreamEvent::GenerationComplete);
    }
    if is_true(content.get("turnComplete")) {
        events.push(UpstreamEvent::TurnComplete);
    }
    Ok(())
}

/// True when `mime` is any audio media type.
fn is_audio(mime: &str) -> bool {
    media_type(mime)
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("audio/"))
}

/// The media type of `mime`, without its parameters.
fn media_type(mime: &str) -> &str {
    mime.split(';').next().unwrap_or_default().trim()
}

/// True when `mime` names the relayed format: `audio/pcm` with no parameter,
/// or with only `rate=24000` and `channels=1`. Another media type, sample
/// rate, channel count or any other parameter is refused.
fn is_output_pcm(mime: &str) -> bool {
    if !media_type(mime).eq_ignore_ascii_case(OUTPUT_AUDIO_TYPE) {
        return false;
    }
    mime.split(';').skip(1).all(|parameter| {
        let Some((name, value)) = parameter.split_once('=') else {
            return false;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "rate" => value == OUTPUT_SAMPLE_RATE,
            "channels" => value == "1",
            _ => false,
        }
    })
}

fn tool_calls(calls: &Value) -> Result<Vec<ToolInvocation>, UpstreamError> {
    let calls = calls.as_array().ok_or(UpstreamError::Protocol)?;
    calls
        .iter()
        .map(|call| {
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .ok_or(UpstreamError::Protocol)?;
            let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
            let arguments = call.get("args").cloned().unwrap_or_else(|| json!({}));
            Ok(ToolInvocation {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments,
            })
        })
        .collect()
}

/// The JSON text of a received WebSocket message.
enum MessageText<'a> {
    Json(&'a str),
    /// A close frame: true for a normal close.
    Closed(bool),
    /// A ping, a pong or a raw frame.
    Control,
    /// A binary frame that is not UTF-8.
    Invalid,
}

fn message_text(message: &Message) -> MessageText<'_> {
    match message {
        Message::Text(text) => MessageText::Json(text.as_str()),
        Message::Binary(data) => match std::str::from_utf8(data) {
            Ok(text) => MessageText::Json(text),
            Err(_) => MessageText::Invalid,
        },
        Message::Close(frame) => {
            let normal = frame
                .as_ref()
                .is_none_or(|frame| frame.code == CloseCode::Normal);
            MessageText::Closed(normal)
        }
        Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => MessageText::Control,
    }
}

/// One open Gemini Live session.
struct GeminiLiveSession {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    /// Events of a received message that the gateway has not taken yet.
    pending: VecDeque<UpstreamEvent>,
    /// When a held `GenerationComplete` is due.
    settle_until: Option<Instant>,
}

impl GeminiLiveSession {
    /// Queue the events of one message. `GenerationComplete` is held until
    /// the transcript had time to settle; late words or speech start that
    /// time again. The end of the turn releases it at once, and an
    /// interruption drops it with the answer.
    fn queue(&mut self, events: Vec<UpstreamEvent>) {
        for event in events {
            match event {
                UpstreamEvent::GenerationComplete => {
                    self.settle_until = Some(Instant::now() + TRANSCRIPT_SETTLE);
                    continue;
                }
                UpstreamEvent::OutputTranscript { .. } | UpstreamEvent::Audio(_) => {
                    if self.settle_until.is_some() {
                        self.settle_until = Some(Instant::now() + TRANSCRIPT_SETTLE);
                    }
                }
                UpstreamEvent::TurnComplete | UpstreamEvent::ToolCalls(_) => {
                    if self.settle_until.take().is_some() {
                        self.pending.push_back(UpstreamEvent::GenerationComplete);
                    }
                }
                UpstreamEvent::Interrupted => self.settle_until = None,
                UpstreamEvent::InputTranscript { .. } => {}
            }
            self.pending.push_back(event);
        }
    }
}

impl LiveVoiceSession for GeminiLiveSession {
    fn send(&mut self, input: UpstreamInput) -> BoxFuture<'_, Result<(), UpstreamError>> {
        Box::pin(async move {
            let message = Message::text(input_message(&input).to_string());
            match tokio::time::timeout(SEND_DEADLINE, self.socket.send(message)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) | Err(_) => Err(UpstreamError::Unavailable),
            }
        })
    }

    /// The only wait is for the next message of the socket, which loses
    /// nothing when it is dropped; parsing after it does not wait.
    fn next_event(&mut self) -> BoxFuture<'_, Option<Result<UpstreamEvent, UpstreamError>>> {
        Box::pin(async move {
            loop {
                if let Some(event) = self.pending.pop_front() {
                    return Some(Ok(event));
                }
                let received = match self.settle_until {
                    None => self.socket.next().await,
                    Some(end) => match timeout_at(end, self.socket.next()).await {
                        Ok(received) => received,
                        Err(_) => {
                            self.settle_until = None;
                            return Some(Ok(UpstreamEvent::GenerationComplete));
                        }
                    },
                };
                let received = match received {
                    None => return None,
                    Some(Err(_)) => return Some(Err(UpstreamError::Unavailable)),
                    Some(Ok(received)) => received,
                };
                match message_text(&received) {
                    MessageText::Json(text) => match parse_server_message(text) {
                        Ok(ServerMessage::Events(events)) => self.queue(events),
                        Ok(ServerMessage::SetupComplete) => {}
                        Err(error) => return Some(Err(error)),
                    },
                    MessageText::Closed(true) => return None,
                    MessageText::Closed(false) => return Some(Err(UpstreamError::Unavailable)),
                    MessageText::Control => {}
                    MessageText::Invalid => return Some(Err(UpstreamError::Protocol)),
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::{DeskRole, tools, voice::ToolResult};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    const FIXTURE_KEY: &str = "fixture-live-key-0123456789";

    fn call_setup() -> VoiceSetup {
        VoiceSetup {
            mode: VoiceMode::Call,
            instruction: Some("Speak briefly.".to_owned()),
            tools: tools::tool_specs(DeskRole::Buyer, true),
        }
    }

    #[test]
    fn a_call_setup_declares_only_voice_tools_and_a_dictation_only_transcribes() {
        let call = setup_message("gemini-4-live", "Kore", &call_setup());
        let body = &call["setup"];
        assert_eq!(body["model"], "models/gemini-4-live");
        assert_eq!(
            body["generationConfig"]["responseModalities"],
            json!(["AUDIO"])
        );
        // The Live API reads the voice inside `generationConfig` only.
        assert_eq!(
            body["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
            "Kore"
        );
        assert_eq!(body["inputAudioTranscription"], json!({}));
        assert_eq!(body["outputAudioTranscription"], json!({}));
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            "Speak briefly."
        );
        let declarations = body["tools"][0]["functionDeclarations"].as_array().unwrap();
        let names: Vec<&str> = declarations
            .iter()
            .map(|declaration| declaration["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"create_proposal"));
        assert!(!names.contains(&"create_ladder_proposal"));
        assert!(
            declarations
                .iter()
                .all(|declaration| declaration["parametersJsonSchema"]["type"] == "object")
        );
        let dictation = setup_message("gemini-4-live", "Kore", &VoiceSetup::dictation());
        assert_eq!(
            dictation,
            json!({"setup": {"model": "models/gemini-4-live", "inputAudioTranscription": {}}})
        );
        // The key is never part of a message.
        assert!(!call.to_string().contains(FIXTURE_KEY));
    }

    #[test]
    fn server_messages_become_ordered_events() {
        let audio = STANDARD.encode([1u8, 0, 2, 0]);
        let message = json!({"serverContent": {
            "inputTranscription": {"text": "find offers"},
            "modelTurn": {"parts": [
                {"text": "thinking"},
                {"inlineData": {"mimeType": "audio/pcm;rate=24000", "data": audio}}
            ]},
            "outputTranscription": {"text": "Here are"},
            "turnComplete": true
        }});
        let parsed = parse_server_message(&message.to_string()).unwrap();
        assert_eq!(
            parsed,
            ServerMessage::Events(vec![
                UpstreamEvent::InputTranscript {
                    text: "find offers".to_owned(),
                    finished: false
                },
                UpstreamEvent::Audio(Bytes::from_static(&[1, 0, 2, 0])),
                UpstreamEvent::OutputTranscript {
                    text: "Here are".to_owned(),
                    finished: false,
                },
                UpstreamEvent::TurnComplete,
            ])
        );
        // The end of the answer's transcript, on its last words or alone.
        for (output, text) in [
            (json!({"text": " offers.", "finished": true}), " offers."),
            (json!({"finished": true}), ""),
        ] {
            let message = json!({"serverContent": {"outputTranscription": output}});
            assert_eq!(
                parse_server_message(&message.to_string()).unwrap(),
                ServerMessage::Events(vec![UpstreamEvent::OutputTranscript {
                    text: text.to_owned(),
                    finished: true,
                }])
            );
        }
        let interrupted = json!({"serverContent": {"interrupted": true}});
        assert_eq!(
            parse_server_message(&interrupted.to_string()).unwrap(),
            ServerMessage::Events(vec![UpstreamEvent::Interrupted])
        );
        let call = json!({"toolCall": {"functionCalls": [
            {"id": "c1", "name": "find_offers", "args": {"market_product": "X"}},
            {"id": "c2", "name": "list_markets"}
        ]}});
        assert_eq!(
            parse_server_message(&call.to_string()).unwrap(),
            ServerMessage::Events(vec![UpstreamEvent::ToolCalls(vec![
                ToolInvocation {
                    id: "c1".to_owned(),
                    name: "find_offers".to_owned(),
                    arguments: json!({"market_product": "X"}),
                },
                ToolInvocation {
                    id: "c2".to_owned(),
                    name: "list_markets".to_owned(),
                    arguments: json!({}),
                },
            ])])
        );
        assert_eq!(
            parse_server_message(r#"{"setupComplete": {}}"#).unwrap(),
            ServerMessage::SetupComplete
        );
        assert_eq!(
            parse_server_message(r#"{"usageMetadata": {"totalTokenCount": 9}}"#).unwrap(),
            ServerMessage::Events(Vec::new())
        );
        for invalid in [
            "not json",
            "[]",
            r#"{"toolCall": {"functionCalls": [{"id": "c1"}]}}"#,
            r#"{"serverContent": {"modelTurn": {"parts": [{"inlineData": {"mimeType": "audio/pcm", "data": "%%"}}]}}}"#,
        ] {
            assert_eq!(
                parse_server_message(invalid),
                Err(UpstreamError::Protocol),
                "{invalid}"
            );
        }
    }

    #[test]
    fn only_24_khz_mono_pcm_is_relayed() {
        for accepted in [
            "audio/pcm",
            "audio/pcm;rate=24000",
            "Audio/PCM; rate=24000; channels=1",
        ] {
            assert!(is_output_pcm(accepted), "{accepted}");
        }
        for refused in [
            "audio/pcm;rate=16000",
            "audio/pcm;rate=48000",
            "audio/pcm;rate=24000;channels=2",
            "audio/pcm;rate",
            "audio/pcm;codec=opus",
            "audio/pcmx",
            "audio/ogg;rate=24000",
            "audio/wav",
            "",
        ] {
            assert!(!is_output_pcm(refused), "{refused}");
        }
        let speech = |mime: &str, bytes: &[u8]| {
            json!({"serverContent": {"modelTurn": {"parts": [
                {"inlineData": {"mimeType": mime, "data": STANDARD.encode(bytes)}}
            ]}}})
            .to_string()
        };
        assert_eq!(
            parse_server_message(&speech("audio/pcm;rate=24000", &[1, 0])).unwrap(),
            ServerMessage::Events(vec![UpstreamEvent::Audio(Bytes::from_static(&[1, 0]))])
        );
        for invalid in [
            speech("audio/pcm;rate=16000", &[1, 0]),
            speech("audio/opus", &[1, 0]),
            // An odd byte count is not 16-bit audio.
            speech("audio/pcm;rate=24000", &[1, 0, 2]),
        ] {
            assert_eq!(
                parse_server_message(&invalid),
                Err(UpstreamError::Protocol),
                "{invalid}"
            );
        }
        // Inline data that is not audio is skipped.
        assert_eq!(
            parse_server_message(&speech("image/png", &[1])).unwrap(),
            ServerMessage::Events(Vec::new())
        );
    }

    #[test]
    fn inputs_use_the_live_message_shapes() {
        let audio = input_message(&UpstreamInput::Audio(Bytes::from_static(&[1, 0])));
        assert_eq!(
            audio,
            json!({"realtimeInput": {"audio": {"data": "AQA=", "mimeType": "audio/pcm;rate=16000"}}})
        );
        assert_eq!(
            input_message(&UpstreamInput::AudioEnd),
            json!({"realtimeInput": {"audioStreamEnd": true}})
        );
        let results = input_message(&UpstreamInput::ToolResults(vec![
            ToolResult {
                id: "c1".to_owned(),
                name: "find_offers".to_owned(),
                response: json!({"offers": []}),
            },
            ToolResult {
                id: "c2".to_owned(),
                name: "list_markets".to_owned(),
                response: json!("plain"),
            },
        ]));
        assert_eq!(
            results,
            json!({"toolResponse": {"functionResponses": [
                {"id": "c1", "name": "find_offers", "response": {"offers": []}},
                {"id": "c2", "name": "list_markets", "response": {"output": "plain"}}
            ]}})
        );
    }

    #[test]
    fn credentials_are_checked_and_never_printed() {
        assert_eq!(
            GeminiLiveFactory::new(String::new(), "m", "v", ENDPOINT).err(),
            Some(CredentialError::Missing)
        );
        for rejected in ["key with space", "key\n", "k\u{e9}y"] {
            assert_eq!(
                GeminiLiveFactory::new(rejected.to_owned(), "m", "v", ENDPOINT).err(),
                Some(CredentialError::Rejected),
                "{rejected:?}"
            );
        }
        let factory = GeminiLiveFactory::new(FIXTURE_KEY.to_owned(), "m", "v", ENDPOINT).unwrap();
        assert!(!format!("{factory:?}").contains(FIXTURE_KEY));
        assert!(!ENDPOINT.contains("key="));
    }

    /// The message order of a real answer: the speech and the words, then
    /// `generationComplete`, and `turnComplete` only after the playing time.
    #[tokio::test]
    async fn an_answer_ends_when_its_transcript_settles_and_not_after_its_playing_time() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _setup = socket.next().await.unwrap().unwrap();
            for message in [
                json!({"setupComplete": {}}),
                json!({"serverContent": {"outputTranscription": {"text": "B30 is 761"}}}),
                json!({"serverContent": {"generationComplete": true}}),
                // Late words come before the end of the answer.
                json!({"serverContent": {"outputTranscription": {"text": ".50"}}}),
            ] {
                socket
                    .send(Message::text(message.to_string()))
                    .await
                    .unwrap();
            }
            // `turnComplete` comes only when the test has the whole answer.
            let _taken = socket.next().await.unwrap().unwrap();
            for message in [
                json!({"serverContent": {"turnComplete": true}}),
                json!({"serverContent": {"generationComplete": true}}),
                json!({"serverContent": {"turnComplete": true}}),
            ] {
                socket
                    .send(Message::text(message.to_string()))
                    .await
                    .unwrap();
            }
            socket.close(None).await.unwrap();
        });
        let endpoint = format!("ws://{address}/ws/live");
        let factory = GeminiLiveFactory::new(FIXTURE_KEY.to_owned(), "m", "v", &endpoint).unwrap();
        let mut session = factory.connect(call_setup()).await.unwrap();
        let words = |text: &str| UpstreamEvent::OutputTranscript {
            text: text.to_owned(),
            finished: false,
        };
        for expected in [
            words("B30 is 761"),
            words(".50"),
            UpstreamEvent::GenerationComplete,
        ] {
            assert_eq!(session.next_event().await, Some(Ok(expected)));
        }
        session.send(UpstreamInput::AudioEnd).await.unwrap();
        // The end of a turn does not wait for the transcript.
        for expected in [
            UpstreamEvent::TurnComplete,
            UpstreamEvent::GenerationComplete,
            UpstreamEvent::TurnComplete,
        ] {
            assert_eq!(session.next_event().await, Some(Ok(expected)));
        }
        assert_eq!(session.next_event().await, None);
        server.await.unwrap();
    }

    /// A loopback Live server: it checks the handshake and the setup, then
    /// answers one turn with audio and a tool call, and reads the result.
    #[tokio::test]
    async fn a_loopback_live_session_sends_the_key_in_a_header_and_relays_events() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut seen_key = None;
            let mut seen_query = None;
            // The handshake `Callback` trait fixes this error type; it
            // cannot be boxed.
            #[allow(clippy::result_large_err)]
            let callback = |request: &Request, response: Response| {
                seen_key = request
                    .headers()
                    .get(KEY_HEADER)
                    .map(|value| value.to_str().unwrap().to_owned());
                seen_query = request.uri().query().map(str::to_owned);
                Ok::<Response, ErrorResponse>(response)
            };
            let mut socket = tokio_tungstenite::accept_hdr_async(stream, callback)
                .await
                .unwrap();
            let setup = socket.next().await.unwrap().unwrap();
            let setup: Value = serde_json::from_str(setup.to_text().unwrap()).unwrap();
            socket
                .send(Message::text(json!({"setupComplete": {}}).to_string()))
                .await
                .unwrap();
            let audio = socket.next().await.unwrap().unwrap();
            let audio: Value = serde_json::from_str(audio.to_text().unwrap()).unwrap();
            let content = json!({"serverContent": {
                "inputTranscription": {"text": "Find offers"},
                "modelTurn": {"parts": [{"inlineData": {"mimeType": "audio/pcm;rate=24000", "data": "AQA="}}]}
            }});
            // A binary frame carries JSON too.
            socket
                .send(Message::binary(content.to_string().into_bytes()))
                .await
                .unwrap();
            let call = json!({"toolCall": {"functionCalls": [{"id": "c1", "name": "list_markets", "args": {}}]}});
            socket.send(Message::text(call.to_string())).await.unwrap();
            let result = socket.next().await.unwrap().unwrap();
            let result: Value = serde_json::from_str(result.to_text().unwrap()).unwrap();
            socket.close(None).await.unwrap();
            (seen_key, seen_query, setup, audio, result)
        });
        let endpoint = format!("ws://{address}/ws/live");
        let factory =
            GeminiLiveFactory::new(FIXTURE_KEY.to_owned(), "gemini-4-live", "Kore", &endpoint)
                .unwrap();
        let mut session = factory.connect(call_setup()).await.unwrap();
        session
            .send(UpstreamInput::Audio(Bytes::from_static(&[1, 0])))
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(event) = session.next_event().await {
            let event = event.unwrap();
            let is_call = matches!(event, UpstreamEvent::ToolCalls(_));
            events.push(event);
            if is_call {
                session
                    .send(UpstreamInput::ToolResults(vec![ToolResult {
                        id: "c1".to_owned(),
                        name: "list_markets".to_owned(),
                        response: json!({"markets": []}),
                    }]))
                    .await
                    .unwrap();
            }
        }
        let (seen_key, seen_query, setup, audio, result) = server.await.unwrap();
        assert_eq!(seen_key.as_deref(), Some(FIXTURE_KEY));
        assert_eq!(seen_query, None);
        assert_eq!(setup["setup"]["model"], "models/gemini-4-live");
        assert_eq!(audio["realtimeInput"]["audio"]["data"], "AQA=");
        assert_eq!(result["toolResponse"]["functionResponses"][0]["id"], "c1");
        assert_eq!(
            events,
            vec![
                UpstreamEvent::InputTranscript {
                    text: "Find offers".to_owned(),
                    finished: false
                },
                UpstreamEvent::Audio(Bytes::from_static(&[1, 0])),
                UpstreamEvent::ToolCalls(vec![ToolInvocation {
                    id: "c1".to_owned(),
                    name: "list_markets".to_owned(),
                    arguments: json!({}),
                }]),
            ]
        );
    }
}
