//! Desk voice: a server-side gateway between the browser and a live model.
//!
//! The browser gets a single-use ticket from `POST /api/desk/voice/ticket`,
//! opens `GET /api/desk/voice/ws` with it and sends microphone audio. The
//! server holds the model connection and the model key; the browser never sees
//! either. The model's tool calls run in this process through the desk tools,
//! limited to [`VOICE_SAFE_TOOLS`], and every card that a tool makes goes to the
//! browser at once. A call stores each turn in the thread; a dictation only
//! returns the transcript for the user's composer.
//!
//! Parts:
//!
//! * this module: the browser wire protocol, the live model seam
//!   ([`VoiceSessionFactory`] and [`LiveVoiceSession`]) and the per-user
//!   session slots;
//! * [`gateway`]: admission, the session loop and turn persistence;
//! * [`ticket`]: the single-use admission tickets;
//! * [`gemini`]: the Gemini Live upstream;
//! * `scripted`: a deterministic upstream for tests.
//!
//! The browser protocol (`voiceProtocol.ts` of the frontend):
//!
//! * client to server, binary: 16-bit signed little-endian mono PCM at 16 kHz;
//! * client to server, JSON: `end_turn`, `hangup` and `set_mode`;
//! * server to client, binary: 16-bit signed little-endian mono PCM at 24 kHz,
//!   in a call only;
//! * server to client, JSON: [`ServerFrame`].
pub mod gateway;
pub mod gemini;
mod quotes;
pub(super) use quotes::{
    REPEAT as REPEAT_QUOTES, REPEAT_ZH as REPEAT_QUOTES_ZH, ambiguous as ambiguous_quotes,
};
#[cfg(any(test, feature = "contract-tests"))]
pub mod scripted;
pub mod ticket;

use std::{
    collections::HashSet,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
};

use axum::body::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use self::ticket::{ConsumedTickets, TicketRefusal, VoiceTicket};
use super::artifacts::DeskArtifact;
use super::llm::ToolSpec;

pub use super::tools::VOICE_SAFE_TOOLS;
use super::tools::screen::{ScreenView, Selection};

/// The most voice sessions that one process holds open. Each holds one live
/// model connection.
pub const MAX_VOICE_SESSIONS: usize = 32;

/// A boxed future, so that the voice seams can be trait objects.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How the user talks to the desk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceMode {
    /// A spoken conversation: the model answers aloud and may run tools.
    Call,
    /// Speech to text for the composer: the model's answers are not used.
    Dictate,
}

impl VoiceMode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "call" => Some(Self::Call),
            "dictate" => Some(Self::Dictate),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Dictate => "dictate",
        }
    }
}

/// The session states that the server reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceState {
    Connecting,
    Listening,
    Thinking,
    Speaking,
    Ended,
}

/// One JSON frame from the client.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientFrame {
    ScreenContext {
        selection: Option<Selection>,
    },
    /// The user finished speaking. A dictation then sends its last
    /// transcript and ends.
    EndTurn,
    /// The user ended the session.
    Hangup,
    /// Continue the session in another mode.
    SetMode {
        mode: VoiceMode,
    },
}

/// The longest JSON frame that a client may send.
pub const MAX_CLIENT_JSON_BYTES: usize = 1024;

impl ClientFrame {
    /// Parse one client text frame, or `None` when it is too long or unsupported.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_CLIENT_JSON_BYTES {
            return None;
        }
        // Serde also reads a tagged enum from an array such as
        // `["end_turn"]`; the protocol has only objects.
        let frame: Value = serde_json::from_str(text).ok()?;
        if !frame.is_object() {
            return None;
        }
        serde_json::from_value(frame).ok()
    }
}

/// One JSON frame to the client. A transcript frame carries the whole
/// utterance so far; `final` closes the utterance.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    ScreenReady,
    State {
        state: VoiceState,
    },
    TranscriptIn {
        text: String,
        #[serde(rename = "final")]
        is_final: bool,
    },
    TranscriptOut {
        text: String,
        #[serde(rename = "final")]
        is_final: bool,
    },
    Artifact {
        artifact: Box<DeskArtifact>,
    },
    /// A place in the app to show beside the call. `requested` is true when
    /// the user asked for it, and false when it follows a market lookup. The
    /// client decides whether to move the screen.
    ShowView {
        view: ScreenView,
        requested: bool,
    },
    /// The user spoke over the model: the client drops queued speech.
    BargeIn,
    /// The session ends after this frame.
    Error {
        code: String,
        message: String,
    },
}

impl ServerFrame {
    pub fn error(code: &str, message: &str) -> Self {
        Self::Error {
            code: code.to_owned(),
            message: message.to_owned(),
        }
    }

    /// The JSON text of the frame. Serialization of these types cannot fail;
    /// the fallback keeps the protocol valid if it ever did.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            r#"{"type":"error","code":"VOICE_ERROR","message":"The voice session failed."}"#
                .to_owned()
        })
    }
}

/// One tool call of the live model.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolInvocation {
    /// The model's call id; the result must carry it back.
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// The result of one tool call, for the live model.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolResult {
    pub id: String,
    pub name: String,
    /// A JSON object: the tool content, or `{"error": ...}`.
    pub response: Value,
}

/// What the gateway sends to the live model.
#[derive(Clone, Debug, PartialEq)]
pub enum UpstreamInput {
    /// 16 kHz 16-bit little-endian mono PCM from the microphone.
    Audio(Bytes),
    /// The user stopped speaking: the audio stream ends here.
    AudioEnd,
    /// The results of one batch of tool calls, in call order.
    ToolResults(Vec<ToolResult>),
}

/// What the live model reports.
#[derive(Clone, Debug, PartialEq)]
pub enum UpstreamEvent {
    /// More words of the user's speech. `finished` is true when the model
    /// marks the end of the phrase.
    InputTranscript { text: String, finished: bool },
    /// A full transcription-only phrase. A preview replaces the last preview
    /// and may be revised until the provider confirms the phrase.
    DictationPhrase { text: String, confirmed: bool },
    /// A transcription-only generation ended. A further phrase can follow.
    DictationBoundary,
    /// More words of the model's speech. `finished` is true when the model
    /// marks the end of the transcript of its answer, on the last words or
    /// on an empty final chunk. Without that mark the transcript may lack
    /// the end of the speech, so the speech cannot be checked.
    OutputTranscript { text: String, finished: bool },
    /// 24 kHz 16-bit little-endian mono PCM of the model's speech.
    Audio(Bytes),
    /// The model asks for tool results before it goes on.
    ToolCalls(Vec<ToolInvocation>),
    /// The user spoke over the model, and the model stopped its answer.
    Interrupted,
    /// The model generated the last words and speech of this step: an answer,
    /// or a request for tools. No more of its transcript follows, so this is
    /// also the end mark of the transcript.
    GenerationComplete,
    /// The model finished its turn. For an answer this comes only after the
    /// time that its speech takes to play, long after `GenerationComplete`.
    TurnComplete,
}

/// A failure of the live model connection. Only a bounded code is kept: no
/// key, address or provider text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpstreamError {
    /// The model could not be reached or did not answer in time.
    Unavailable,
    /// The model refused the setup or the credential.
    Rejected,
    /// The model sent a message that this gateway cannot read.
    Protocol,
}

impl UpstreamError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "VOICE_UPSTREAM_UNAVAILABLE",
            Self::Rejected => "VOICE_UPSTREAM_REJECTED",
            Self::Protocol => "VOICE_UPSTREAM_PROTOCOL",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "The voice model is unavailable. Try again.",
            Self::Rejected => "The voice model refused the session.",
            Self::Protocol => "The voice model sent an unexpected message.",
        }
    }
}

/// The setup of one live model session.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceSetup {
    pub mode: VoiceMode,
    /// The system instruction of a call. A dictation has none.
    pub instruction: Option<String>,
    /// The tools that the model may call. A dictation has none.
    pub tools: Vec<ToolSpec>,
}

impl VoiceSetup {
    /// The setup of a dictation: transcription only, no tools.
    pub fn dictation() -> Self {
        Self {
            mode: VoiceMode::Dictate,
            instruction: None,
            tools: Vec::new(),
        }
    }
}

/// One open live model session.
pub trait LiveVoiceSession: Send {
    /// Send one input to the model.
    fn send(&mut self, input: UpstreamInput) -> BoxFuture<'_, Result<(), UpstreamError>>;

    /// The next event, or `None` after the model closed the session
    /// normally. The future must be cancel-safe: the gateway drops it when a
    /// client frame arrives first, and no event may be lost then.
    fn next_event(&mut self) -> BoxFuture<'_, Option<Result<UpstreamEvent, UpstreamError>>>;
}

/// Opens live model sessions. The process holds one factory, and with it the
/// model credential.
pub trait VoiceSessionFactory: Send + Sync {
    /// Open a session and wait until the model accepted `setup`.
    fn connect(
        &self,
        setup: VoiceSetup,
    ) -> BoxFuture<'_, Result<Box<dyn LiveVoiceSession>, UpstreamError>>;

    /// The model name that stored call turns record.
    fn model(&self) -> &str;

    /// The model actually opened at admission, also used for the session audit.
    fn model_for(&self, _mode: VoiceMode) -> &str {
        self.model()
    }
}

/// The voice gateway of one process: the model factory and the session slots.
#[derive(Clone)]
pub struct VoiceRuntime {
    pub(crate) factory: Arc<dyn VoiceSessionFactory>,
    pub(crate) sessions: Arc<VoiceSessions>,
}

impl VoiceRuntime {
    pub fn new(factory: Arc<dyn VoiceSessionFactory>) -> Self {
        Self {
            factory,
            sessions: Arc::new(VoiceSessions::new(MAX_VOICE_SESSIONS)),
        }
    }
}

/// Why a session slot was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotRefusal {
    /// The user already has an open voice session, for example in another
    /// tab. One session per user keeps one user from paying twice.
    UserActive,
    /// The process holds its most sessions.
    Full,
}

/// The users with an open voice session in this process, and the tickets
/// that admitted a session here.
pub struct VoiceSessions {
    capacity: usize,
    users: Mutex<HashSet<Uuid>>,
    tickets: ConsumedTickets,
}

impl VoiceSessions {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            users: Mutex::new(HashSet::new()),
            tickets: ConsumedTickets::default(),
        }
    }

    /// Consume an admission ticket: a ticket admits one socket.
    pub fn consume_ticket(
        &self,
        ticket: &VoiceTicket,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), TicketRefusal> {
        self.tickets.consume(ticket, now)
    }

    /// Release a consumed ticket that admitted no socket.
    pub fn release_ticket(&self, jti: Uuid) {
        self.tickets.release(jti);
    }

    /// Take the user's one session slot. The slot is released when the
    /// returned guard is dropped.
    pub fn claim(self: &Arc<Self>, user_id: Uuid) -> Result<SessionSlot, SlotRefusal> {
        let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        if users.contains(&user_id) {
            return Err(SlotRefusal::UserActive);
        }
        if users.len() >= self.capacity {
            return Err(SlotRefusal::Full);
        }
        users.insert(user_id);
        Ok(SessionSlot {
            sessions: Arc::clone(self),
            user_id,
        })
    }

    /// The number of open sessions.
    pub fn open(&self) -> usize {
        self.users
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// One user's session slot. Dropping it frees the slot.
pub struct SessionSlot {
    sessions: Arc<VoiceSessions>,
    user_id: Uuid,
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.sessions
            .users
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.user_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::tools::{ToolName, screen::ScreenPage};
    use serde_json::json;

    #[test]
    fn client_frames_match_the_frontend_protocol() {
        assert_eq!(
            ClientFrame::parse(r#"{"type":"end_turn"}"#),
            Some(ClientFrame::EndTurn)
        );
        assert_eq!(
            ClientFrame::parse(r#"{"type":"hangup"}"#),
            Some(ClientFrame::Hangup)
        );
        assert_eq!(
            ClientFrame::parse(r#"{"type":"set_mode","mode":"dictate"}"#),
            Some(ClientFrame::SetMode {
                mode: VoiceMode::Dictate
            })
        );
        for refused in [
            r#"{"type":"set_mode","mode":"shout"}"#,
            r#"{"type":"set_mode"}"#,
            r#"{"type":"place_order"}"#,
            r#"["end_turn"]"#,
            "end_turn",
        ] {
            assert_eq!(ClientFrame::parse(refused), None, "{refused}");
        }
        let long = format!(
            r#"{{"type":"hangup","padding":"{}"}}"#,
            "x".repeat(MAX_CLIENT_JSON_BYTES)
        );
        assert_eq!(ClientFrame::parse(&long), None);
        assert_eq!(VoiceMode::parse("call"), Some(VoiceMode::Call));
        assert_eq!(VoiceMode::parse("Call"), None);
    }

    #[test]
    fn server_frames_match_the_frontend_protocol() {
        let frames = [
            (
                ServerFrame::State {
                    state: VoiceState::Listening,
                },
                json!({"type": "state", "state": "listening"}),
            ),
            (
                ServerFrame::TranscriptIn {
                    text: "Find offers".to_owned(),
                    is_final: false,
                },
                json!({"type": "transcript_in", "text": "Find offers", "final": false}),
            ),
            (
                ServerFrame::TranscriptOut {
                    text: "Here they are.".to_owned(),
                    is_final: true,
                },
                json!({"type": "transcript_out", "text": "Here they are.", "final": true}),
            ),
            (ServerFrame::BargeIn, json!({"type": "barge_in"})),
            (
                ServerFrame::error("VOICE_TIME_LIMIT", "The call reached its limit."),
                json!({"type": "error", "code": "VOICE_TIME_LIMIT", "message": "The call reached its limit."}),
            ),
        ];
        for (frame, expected) in frames {
            let encoded: Value = serde_json::from_str(&frame.encode()).unwrap();
            assert_eq!(encoded, expected);
        }
        let card = DeskArtifact::Clarification {
            artifact_id: Uuid::nil(),
            question: "Which hub?".to_owned(),
            options: vec!["Singapore".to_owned()],
        };
        let frame = ServerFrame::Artifact {
            artifact: Box::new(card),
        };
        let encoded: Value = serde_json::from_str(&frame.encode()).unwrap();
        assert_eq!(encoded["type"], "artifact");
        assert_eq!(encoded["artifact"]["artifact_type"], "clarification");
        assert_eq!(encoded["artifact"]["artifact_id"], Uuid::nil().to_string());
    }

    #[test]
    fn a_view_frame_names_a_page_or_a_market_and_who_asked() {
        let page = ServerFrame::ShowView {
            view: ScreenView::Page {
                page: ScreenPage::ForwardCurve,
            },
            requested: true,
        };
        let market = ServerFrame::ShowView {
            view: ScreenView::Market {
                market_product: "B100".to_owned(),
                delivery_point: "Singapore".to_owned(),
                availability_window: "SPOT".to_owned(),
            },
            requested: false,
        };
        let read = |frame: ServerFrame| serde_json::from_str::<Value>(&frame.encode()).unwrap();
        assert_eq!(
            read(page),
            json!({"type": "show_view", "requested": true,
                "view": {"kind": "page", "page": "forward_curve"}})
        );
        assert_eq!(
            read(market),
            json!({"type": "show_view", "requested": false,
                "view": {"kind": "market", "market_product": "B100",
                    "delivery_point": "Singapore", "availability_window": "SPOT"}})
        );
    }

    #[test]
    fn voice_safe_tools_exclude_ladders_and_every_order_action() {
        let names: Vec<&str> = VOICE_SAFE_TOOLS.iter().map(|tool| tool.as_str()).collect();
        assert!(!names.contains(&"create_ladder_proposal"));
        for name in [
            "list_markets",
            "get_market_slice",
            "find_offers",
            "compare_slices",
            "get_market_trades",
            "get_my_orders",
            "get_my_trades",
            "evaluate_compliant_options",
            "create_proposal",
            "save_memory",
            "list_supply_profiles",
            "open_view",
        ] {
            assert!(names.contains(&name), "{name}");
        }
        assert!(!ToolName::CreateLadderProposal.is_voice_safe());
        for name in names {
            for action in ["mandate", "place", "confirm", "amend", "cancel", "ladder"] {
                assert!(!name.contains(action), "{name}");
            }
        }
    }

    #[test]
    fn one_session_slot_per_user_and_a_process_cap() {
        let sessions = Arc::new(VoiceSessions::new(2));
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let held = sessions.claim(first).unwrap();
        assert_eq!(sessions.claim(first).err(), Some(SlotRefusal::UserActive));
        let other = sessions.claim(second).unwrap();
        assert_eq!(
            sessions.claim(Uuid::from_u128(3)).err(),
            Some(SlotRefusal::Full)
        );
        drop(held);
        assert_eq!(sessions.open(), 1);
        let again = sessions.claim(first).unwrap();
        drop(other);
        drop(again);
        assert_eq!(sessions.open(), 0);
    }
}
