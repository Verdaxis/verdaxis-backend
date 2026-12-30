//! Deterministic desk tools. Every number that a tool returns is computed in
//! Rust with exact decimals; the model only chooses tools and writes prose.
//!
//! A tool returns content for the model and typed artifacts for the user.
//! No tool places, amends or cancels an order: `create_proposal` and
//! `create_ladder_proposal` store proposals that only the user's confirm can
//! turn into orders. Counterparty identities never enter a tool result.
pub mod account;
pub mod advisor;
mod alert;
mod curve;
pub(super) mod delivered;
pub(super) mod hedge;
mod mandate;
pub mod market;
mod pause;
pub mod port_comparison;
pub mod proposals;
pub mod screen;
pub(in crate::desk) mod voyage;
use super::watches::{chat, spread};

use std::{future::Future, time::Duration};

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgConnection;
use tokio::{
    sync::watch,
    time::{Instant, timeout},
};
use uuid::Uuid;

use super::{
    DeskActor, DeskRole, artifacts::DeskArtifact, audit::ActorMode, llm::ToolSpec,
    triggers::physical_offer,
};
use crate::{ApiError, ApiErrorKind, AppState};

/// The largest tool result that the model receives, in characters.
pub const MAX_CONTENT_CHARS: usize = 16_000;

/// What one tool call may read and on whose behalf.
#[derive(Clone)]
pub struct ToolContext {
    pub app: AppState,
    pub actor: DeskActor,
    pub thread_id: Uuid,
    /// The stored user event that this turn answers.
    pub user_event_id: Uuid,
    /// The claimed attempt of this turn. A proposal belongs to its attempt and
    /// is stored only while the attempt holds a live lease.
    pub attempt_id: Uuid,
    /// The user's text of this turn: the source text of a new proposal.
    pub source_text: String,
    /// Recent buyer text only, for grounding a multi-turn booking deadline.
    pub recent_buyer_texts: Vec<String>,
    /// This turn or the preceding reply checked a saved position. A
    /// standalone comparison needs terms independent of that saved check.
    pub checked_voyage: bool,
    /// True for a voice session, which cannot use text-only tools.
    pub voice: bool,
    /// How the user gave this turn; the audit chain records it.
    pub mode: ActorMode,
    /// True when the turn, or an earlier event of its thread, is forwarded or
    /// carries attached text. Such a turn cannot write memory: forwarded text
    /// must never become a remembered fact.
    pub untrusted_input: bool,
    pub now: DateTime<Utc>,
    /// The latest end of a write of this call, for example a voice call's
    /// tool deadline. `None` keeps the default [`WRITE_TIMEOUT`].
    pub write_deadline: Option<Instant>,
    /// Turns true when the caller withdraws a write that has not committed,
    /// for example a voice call whose access was revoked. `None` for a write
    /// that only its deadline ends.
    pub write_cancel: Option<watch::Receiver<bool>>,
}

/// The longest run of one tool write transaction.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest wait for one lock in a tool write: the lock timeout of the
/// shared database pool policy.
const WRITE_LOCK_WAIT: Duration = Duration::from_secs(3);
/// The longest wait to cancel the statement of a withdrawn write from a
/// second connection. Without the cancel the write still stops at its next
/// step.
const CANCEL_STATEMENT_DEADLINE: Duration = Duration::from_secs(2);

/// The end of one tool write transaction.
///
/// The write runs in the `run_admitted` owner task, so a caller that stops
/// waiting cannot stop it. Instead the transaction bounds itself: every
/// statement gets `SET LOCAL statement_timeout` and `SET LOCAL lock_timeout`
/// from the time left, and the commit is refused after the deadline. So the
/// write commits before its deadline or rolls back, and the caller gets its
/// outcome only after the commit or the rollback.
///
/// The caller may also withdraw the write (see [`ToolContext::write_cancel`]).
/// Then every next step and the commit refuse, and
/// [`WriteDeadline::cancellable`] cancels the statement that runs at that
/// moment, so a write that waits for a lock rolls back at once. A write that
/// committed before the withdrawal keeps its result.
#[derive(Clone, Debug)]
pub(crate) struct WriteDeadline {
    end: Instant,
    cancel: Option<watch::Receiver<bool>>,
}

impl WriteDeadline {
    /// The deadline of a write that starts now for `context`: at most
    /// [`WRITE_TIMEOUT`] from now.
    pub(crate) fn for_tool(context: &ToolContext) -> Self {
        let longest = Instant::now() + WRITE_TIMEOUT;
        Self {
            end: context
                .write_deadline
                .map_or(longest, |end| end.min(longest)),
            cancel: context.write_cancel.clone(),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|cancel| *cancel.borrow())
    }

    /// The time left, or the refusal when the write was withdrawn or no
    /// time is left.
    fn left(&self) -> Result<Duration, ApiError> {
        if self.is_cancelled() {
            return Err(write_cancelled());
        }
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(write_timeout());
        }
        Ok(left)
    }

    /// The database process of `conn`, which [`Self::cancellable`] needs,
    /// or `None` for a write that cannot be withdrawn.
    pub(crate) async fn backend(&self, conn: &mut PgConnection) -> Result<Option<i32>, ApiError> {
        if self.cancel.is_none() {
            return Ok(None);
        }
        let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(conn)
            .await
            .map_err(|_| ApiError::database())?;
        Ok(Some(backend))
    }

    /// Run `write`, one transaction on the connection of process `backend`,
    /// to its end. When the write is withdrawn first, the statement that the
    /// process runs is cancelled from a second connection, and `write` is
    /// still awaited: its failed statement or its next step rolls it back.
    /// `write` holds its connection until it ends, so the cancel can reach no
    /// statement of another request. A process that runs no statement
    /// ignores the cancel. A commit that won the race keeps its result.
    pub(crate) async fn cancellable<T>(
        &self,
        app: &AppState,
        backend: Option<i32>,
        write: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        let (Some(mut cancel), Some(backend)) = (self.cancel.clone(), backend) else {
            return write.await;
        };
        let mut write = std::pin::pin!(write);
        tokio::select! {
            biased;
            outcome = &mut write => return outcome,
            () = crate::runtime::shutdown::stopped(&mut cancel) => {}
        }
        cancel_statement(app, backend).await;
        write.await
    }

    /// Limit the next statements of the caller's transaction to the time
    /// left. `set_config(.., true)` is `SET LOCAL`: the pooled session keeps
    /// its own limits after the transaction.
    pub(crate) async fn bound(&self, conn: &mut PgConnection) -> Result<(), ApiError> {
        let left = self.left()?;
        let lock_wait = left.min(WRITE_LOCK_WAIT);
        sqlx::query(
            "SELECT set_config('statement_timeout', $1, true), \
             set_config('lock_timeout', $2, true)",
        )
        .bind(postgres_milliseconds(left))
        .bind(postgres_milliseconds(lock_wait))
        .execute(conn)
        .await
        .map_err(|_| ApiError::database())?;
        Ok(())
    }

    /// Commit `tx` only before the deadline and while the write is not
    /// withdrawn; otherwise roll back and refuse.
    pub(crate) async fn commit(
        self,
        tx: sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<(), ApiError> {
        if let Err(late) = self.left() {
            tx.rollback().await.map_err(|_| ApiError::database())?;
            return Err(late);
        }
        tx.commit().await.map_err(|_| ApiError::database())
    }
}

/// A duration as a PostgreSQL time setting of at least one millisecond:
/// `0` would turn the limit off.
fn postgres_milliseconds(duration: Duration) -> String {
    format!("{}ms", duration.as_millis().max(1))
}

/// Cancel the statement that the database process `backend` runs now. A
/// process of the same role may cancel another one. A failed cancel is only
/// logged: the write still refuses at its next step or at its commit.
async fn cancel_statement(app: &AppState, backend: i32) {
    let cancelled = timeout(
        CANCEL_STATEMENT_DEADLINE,
        sqlx::query_scalar::<_, bool>("SELECT pg_cancel_backend($1)")
            .bind(backend)
            .fetch_one(&app.pools.read),
    )
    .await;
    if !matches!(cancelled, Ok(Ok(_))) {
        tracing::warn!(
            error_code = "desk_write_cancel_failed",
            "desk tool write statement was not cancelled"
        );
    }
}

/// The refusal of a write that its caller withdrew. Nothing is stored.
pub(crate) fn write_cancelled() -> ApiError {
    super::refusal(
        StatusCode::CONFLICT,
        "DESK_WRITE_CANCELLED",
        "The session ended, so nothing was stored.",
    )
}

/// The retryable refusal of a write that ran out of time. Nothing is stored.
pub(crate) fn write_timeout() -> ApiError {
    super::refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "DESK_WRITE_TIMEOUT",
        "The desk is busy, so nothing was stored. Try again.",
    )
}

/// The result of one tool call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolOutput {
    /// What the model reads.
    pub content: Value,
    /// What the user sees.
    pub artifacts: Vec<DeskArtifact>,
    /// The proposals that the call stored.
    pub proposal_ids: Vec<Uuid>,
    /// The app view that belongs to the result. Only a call or a typed chat
    /// beside the app shows it; the stored thread never holds it.
    pub screen: Option<screen::ScreenView>,
}

impl ToolOutput {
    pub fn content(content: Value) -> Self {
        Self {
            content,
            ..Self::default()
        }
    }

    pub fn with_artifact(content: Value, artifact: DeskArtifact) -> Self {
        Self {
            content,
            artifacts: vec![artifact],
            ..Self::default()
        }
    }

    pub fn showing(mut self, screen: Option<screen::ScreenView>) -> Self {
        self.screen = screen;
        self
    }

    pub(super) fn error(error: &ToolError) -> Self {
        Self::content(json!({"error": {"code": error.code, "message": error.message}}))
    }

    /// True when the call failed; the content then holds only the error.
    pub fn is_error(&self) -> bool {
        self.content.get("error").is_some()
    }
}

/// A refusal that the model can read and correct. No database text enters it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

impl ToolError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_arguments",
            message: message.into(),
        }
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self {
            code: "not_allowed",
            message: message.into(),
        }
    }

    pub fn unavailable() -> Self {
        Self {
            code: "unavailable",
            message: "The data is unavailable. Try again later.".to_owned(),
        }
    }

    /// The turn's attempt lost its lease, so the tool stored nothing.
    pub fn turn_expired() -> Self {
        Self {
            code: "turn_expired",
            message: "This turn ran past its time, so nothing was stored.".to_owned(),
        }
    }
}

impl From<ApiError> for ToolError {
    /// An expected refusal keeps its message; a fault becomes `unavailable`.
    /// An expected 503 is a retryable refusal, so it is `unavailable` too.
    fn from(error: ApiError) -> Self {
        if error.kind != ApiErrorKind::Expected {
            return Self::unavailable();
        }
        let message = error.detail["message"]
            .as_str()
            .or_else(|| error.detail.as_str())
            .unwrap_or("The request was refused.");
        if error.status == StatusCode::SERVICE_UNAVAILABLE {
            return Self {
                code: "unavailable",
                message: message.to_owned(),
            };
        }
        Self::invalid(message)
    }
}

impl From<sqlx::Error> for ToolError {
    fn from(_: sqlx::Error) -> Self {
        Self::unavailable()
    }
}

/// The tools that a voice call may run. A voice call cannot create a ladder:
/// one misheard number would change every row, and a ladder needs the user to
/// read its rows. No desk tool creates a mandate or places, amends or cancels
/// an order, so none of those can run in a call either.
pub const VOICE_SAFE_TOOLS: [ToolName; 22] = [
    ToolName::ListMarkets,
    ToolName::GetMarketSlice,
    ToolName::FindOffers,
    ToolName::FindBids,
    ToolName::CompareSlices,
    ToolName::GetMarketTrades,
    ToolName::GetMyOrders,
    ToolName::GetMyTrades,
    ToolName::EvaluateCompliantOptions,
    ToolName::CheckDeliveredSpread,
    ToolName::CheckHedge,
    ToolName::DraftVoyage,
    ToolName::FindVoyages,
    ToolName::CheckVoyage,
    ToolName::VoyageAttention,
    ToolName::ComparePortCosts,
    ToolName::ComparePortOffers,
    ToolName::CheckAnnualVolume,
    ToolName::CreateProposal,
    ToolName::SaveMemory,
    ToolName::ListSupplyProfiles,
    ToolName::OpenView,
];

/// Every desk tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolName {
    ListMarkets,
    GetMarketSlice,
    FindOffers,
    FindBids,
    CompareSlices,
    GetMarketTrades,
    GetMyOrders,
    GetMyTrades,
    EvaluateCompliantOptions,
    CheckDeliveredSpread,
    CheckHedge,
    ComparePortCosts,
    ComparePortOffers,
    CheckAnnualVolume,
    CreateProposal,
    CreateLadderProposal,
    DraftMandate,
    ListAlerts,
    DraftAlertChange,
    ListMandates,
    DraftMandatePause,
    VoyageAttention,
    DraftAlert,
    DraftOfferAlert,
    DraftVoyage,
    FindVoyages,
    CheckVoyage,
    SpreadMonitor,
    ListSupplyProfiles,
    SaveMemory,
    OpenView,
}

impl ToolName {
    pub const ALL: [Self; 31] = [
        Self::ListMarkets,
        Self::GetMarketSlice,
        Self::FindOffers,
        Self::FindBids,
        Self::CompareSlices,
        Self::GetMarketTrades,
        Self::GetMyOrders,
        Self::GetMyTrades,
        Self::EvaluateCompliantOptions,
        Self::CheckDeliveredSpread,
        Self::CheckHedge,
        Self::ComparePortCosts,
        Self::ComparePortOffers,
        Self::CheckAnnualVolume,
        Self::CreateProposal,
        Self::CreateLadderProposal,
        Self::DraftMandate,
        Self::ListAlerts,
        Self::DraftAlertChange,
        Self::ListMandates,
        Self::DraftMandatePause,
        Self::VoyageAttention,
        Self::DraftAlert,
        Self::DraftOfferAlert,
        Self::DraftVoyage,
        Self::FindVoyages,
        Self::CheckVoyage,
        Self::SpreadMonitor,
        Self::ListSupplyProfiles,
        Self::SaveMemory,
        Self::OpenView,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ListMarkets => "list_markets",
            Self::GetMarketSlice => "get_market_slice",
            Self::FindOffers => "find_offers",
            Self::FindBids => "find_bids",
            Self::CompareSlices => "compare_slices",
            Self::GetMarketTrades => "get_market_trades",
            Self::GetMyOrders => "get_my_orders",
            Self::GetMyTrades => "get_my_trades",
            Self::CheckDeliveredSpread => "check_delivered_spread",
            Self::CheckHedge => "check_hedge",
            Self::ComparePortCosts => "compare_port_costs",
            Self::ComparePortOffers => "compare_port_offers",
            Self::CheckAnnualVolume => "check_annual_volume",
            Self::EvaluateCompliantOptions => "evaluate_compliant_options",
            Self::CreateProposal => "create_proposal",
            Self::CreateLadderProposal => "create_ladder_proposal",
            Self::DraftMandate => "draft_mandate",
            Self::ListAlerts => "list_alerts",
            Self::DraftAlertChange => "draft_alert_change",
            Self::ListMandates => "list_mandates",
            Self::DraftMandatePause => "draft_mandate_pause",
            Self::VoyageAttention => "voyage_attention",
            Self::DraftAlert => "draft_alert",
            Self::DraftOfferAlert => "draft_offer_alert",
            Self::DraftVoyage => "draft_voyage",
            Self::FindVoyages => "find_voyages",
            Self::CheckVoyage => "check_voyage",
            Self::SpreadMonitor => "spread_monitor",
            Self::ListSupplyProfiles => "list_supply_profiles",
            Self::SaveMemory => "save_memory",
            Self::OpenView => "open_view",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.as_str() == name)
    }

    /// True for a tool that stores something: its write must never be cut
    /// off from outside, see [`WriteDeadline`].
    pub fn writes(self) -> bool {
        matches!(
            self,
            Self::CreateProposal | Self::CreateLadderProposal | Self::SaveMemory
        )
    }

    /// True when the output of this tool may verify a price in the turn's
    /// reply. A proposal tool returns figures that the model chose. When the
    /// turn or its thread carries untrusted text, the model may have copied
    /// them from a third party's words, so they never verify a price. Market,
    /// account and compliance tools read their figures from the database.
    pub fn verifies_prices(self, untrusted_input: bool) -> bool {
        let proposes = matches!(self, Self::CreateProposal | Self::CreateLadderProposal);
        // A mandate sets the user's bounds. It cannot verify a market price.
        // The paired tool independently reads both asks. Only those fields
        // establish book prices. Its cost assumptions still belong to the buyer.
        !self.is_scenario()
            && !self.alert_tool()
            && !self.mandate_tool()
            && !(untrusted_input && (proposes || self == Self::ComparePortOffers))
    }

    /// Keep current account lookups separate from price evidence and chat
    /// history. The verifier needs the terms and outcomes, never internal
    /// handles used to act on a record. An unsuccessful refresh supersedes
    /// the previous lookup too.
    pub(super) fn record_settings(
        self,
        content: &Value,
        settings: &mut serde_json::Map<String, Value>,
    ) {
        let key = match self {
            Self::ListAlerts => "alerts",
            Self::ListMandates => "mandates",
            Self::FindVoyages => "watches",
            _ => return,
        };
        settings.remove(key);
        if let Some(mut rows) = content[key].as_array().cloned() {
            for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                row.remove("id");
                if self == Self::FindVoyages {
                    row.remove("watch_id");
                    row.remove("revision");
                }
            }
            settings.insert(key.into(), Value::Array(rows));
        }
    }

    /// True for a tool in [`VOICE_SAFE_TOOLS`].
    pub fn is_voice_safe(self) -> bool {
        VOICE_SAFE_TOOLS.contains(&self)
    }

    /// True for a tool that a typed turn does not have by itself: it needs an
    /// app beside the chat, which the turn's request must report.
    pub fn is_voice_only(self) -> bool {
        self == Self::OpenView
    }

    fn alert_tool(self) -> bool {
        matches!(
            self,
            Self::DraftAlert | Self::DraftOfferAlert | Self::ListAlerts | Self::DraftAlertChange
        )
    }
    fn mandate_tool(self) -> bool {
        matches!(
            self,
            Self::DraftMandate | Self::ListMandates | Self::DraftMandatePause
        )
    }

    fn is_manual_voyage(self) -> bool {
        matches!(
            self,
            Self::DraftVoyage
                | Self::FindVoyages
                | Self::CheckVoyage
                | Self::VoyageAttention
                | Self::SpreadMonitor
        )
    }

    /// Scenario inputs can be suggested by the model. Their arithmetic is
    /// verifiable but cannot establish a market price or authorize a trade.
    fn is_scenario(self) -> bool {
        self.is_manual_voyage()
            || matches!(
                self,
                Self::CheckDeliveredSpread
                    | Self::CheckHedge
                    | Self::ComparePortCosts
                    | Self::CheckAnnualVolume
            )
    }

    /// Supply profiles belong to suppliers. Procurement scenarios belong to buyers.
    pub fn allowed_for(self, role: DeskRole) -> bool {
        match role {
            DeskRole::Supplier => {
                !self.is_scenario()
                    && !matches!(self, Self::ComparePortOffers | Self::DraftOfferAlert)
            }
            DeskRole::Buyer => self != Self::ListSupplyProfiles,
        }
    }

    pub fn spec(self) -> ToolSpec {
        let (description, parameters) = match self {
            Self::ListMarkets => market::LIST_MARKETS,
            Self::GetMarketSlice => market::GET_MARKET_SLICE,
            Self::FindOffers => market::FIND_OFFERS,
            Self::FindBids => market::FIND_BIDS,
            Self::CompareSlices => market::COMPARE_SLICES,
            Self::GetMarketTrades => market::GET_MARKET_TRADES,
            Self::GetMyOrders => account::GET_MY_ORDERS,
            Self::GetMyTrades => account::GET_MY_TRADES,
            Self::CheckDeliveredSpread => delivered::CHECK,
            Self::CheckHedge => hedge::CHECK_HEDGE,
            Self::ListAlerts => alert::LIST_ALERTS,
            Self::DraftAlertChange => alert::DRAFT_ALERT_CHANGE,
            Self::ListMandates => pause::LIST_MANDATES,
            Self::DraftMandatePause => pause::DRAFT_MANDATE_PAUSE,
            Self::VoyageAttention => chat::VOYAGE_ATTENTION,
            Self::DraftAlert => alert::DRAFT_ALERT,
            Self::DraftOfferAlert => alert::DRAFT_OFFER_ALERT,
            Self::DraftVoyage => chat::DRAFT_VOYAGE,
            Self::FindVoyages => chat::FIND_VOYAGES,
            Self::CheckVoyage => chat::CHECK_VOYAGE,
            Self::SpreadMonitor => spread::chat::REVIEW,
            Self::ComparePortCosts => voyage::COMPARE_PORT_COSTS,
            Self::ComparePortOffers => port_comparison::COMPARE_PORT_OFFERS,
            Self::CheckAnnualVolume => voyage::CHECK_ANNUAL_VOLUME,
            Self::EvaluateCompliantOptions => advisor::EVALUATE_COMPLIANT_OPTIONS,
            Self::CreateProposal => proposals::CREATE_PROPOSAL,
            Self::CreateLadderProposal => proposals::CREATE_LADDER_PROPOSAL,
            Self::DraftMandate => mandate::DRAFT_MANDATE,
            Self::ListSupplyProfiles => proposals::LIST_SUPPLY_PROFILES,
            Self::SaveMemory => proposals::SAVE_MEMORY,
            Self::OpenView => screen::OPEN_VIEW,
        };
        ToolSpec {
            name: self.as_str(),
            description,
            parameters: serde_json::from_str(parameters).expect("reviewed tool schema"),
        }
    }

    fn available(self, role: DeskRole, voice: bool, untrusted_input: bool) -> bool {
        let blocked = untrusted_input
            && (matches!(
                self,
                Self::SaveMemory | Self::SpreadMonitor | Self::ComparePortOffers
            ) || self.mandate_tool()
                || self.alert_tool());
        let in_mode = if voice {
            self.is_voice_safe()
        } else {
            !self.is_voice_only()
        };
        self.allowed_for(role) && in_mode && !blocked
    }

    /// Use the same gate when offering and running a tool. A dictated
    /// message is a text request with voice=false, but its mode is Dictate.
    pub(crate) fn available_for(self, context: &ToolContext) -> bool {
        let desk = &context.app.config.phase2.desk;
        self.available(context.actor.role, context.voice, context.untrusted_input)
            && (self != Self::ComparePortOffers
                || (matches!(
                    context.mode,
                    ActorMode::Type | ActorMode::Dictate | ActorMode::Call
                ) && port_comparison::eligible(desk, context.actor)))
            && (!self.is_manual_voyage() || (desk.enabled && desk.watches_enabled))
            && (self != Self::SpreadMonitor
                || (matches!(context.mode, ActorMode::Type | ActorMode::Dictate)
                    && spread::can_monitor(desk, context.actor)))
            && (!self.alert_tool()
                || (matches!(context.mode, ActorMode::Type | ActorMode::Dictate)
                    && desk.enabled
                    && desk.proactive_enabled))
            && (self != Self::DraftOfferAlert || physical_offer::eligible(desk, context.actor))
            && (!self.mandate_tool()
                || (context.mode == ActorMode::Type && desk.enabled && desk.proactive_enabled))
    }
}

/// The tools of one role. A voice session gets only the voice-safe tools.
pub fn tool_specs(role: DeskRole, voice: bool) -> Vec<ToolSpec> {
    // A role alone cannot authorize a mandate draft.
    tools_for(|tool| {
        !tool.is_manual_voyage()
            && *tool != ToolName::ComparePortOffers
            && !tool.alert_tool()
            && !tool.mandate_tool()
            && tool.available(role, voice, false)
    })
}

/// Only an enabled buyer call can read voyages or prepare a reminder
/// for review. No screen action or spoken instruction can save one.
pub(in crate::desk) fn call_tool_specs(
    role: DeskRole,
    watches: bool,
    untrusted: bool,
    screen: bool,
    port_comparisons: bool,
) -> Vec<ToolSpec> {
    let mut specs = tools_for(|tool| {
        tool.available(role, true, untrusted)
            && (!tool.is_manual_voyage() || watches)
            && (*tool != ToolName::ComparePortOffers || port_comparisons)
            && (*tool != ToolName::OpenView || screen)
    });
    if let Some(tool) = specs
        .iter_mut()
        .find(|s| s.name == ToolName::ComparePortOffers.as_str())
    {
        // In a call the server resolves the final transcript. Requiring
        // model-written prices here encourages the model to invent a zero.
        tool.description = "Use for any question comparing a detour with the planned port, each cost follow-up, correction, savings goal or recheck. Pass no arguments. The server reads the buyer’s words. Speak only read_verbatim, exactly as returned, even if a cost is missing.";
        tool.parameters = json!({"type":"object","properties":{},"additionalProperties":false});
    }
    specs
}

/// The tools of one turn: also without `save_memory` when the turn carries
/// forwarded text.
pub fn tool_specs_for(context: &ToolContext) -> Vec<ToolSpec> {
    let desk = &context.app.config.phase2.desk;
    let mut specs = with_physical_bookings(
        tools_for(|tool| tool.available_for(context)),
        desk.physical_voyages_enabled,
    );
    if !desk.accumulation_enabled {
        remove_paced_buying(&mut specs);
    }
    specs
}

/// The reviewed schema includes a paced plan. Do not offer it on a server
/// that would refuse the draft.
fn remove_paced_buying(specs: &mut [ToolSpec]) {
    if let Some(draft) = specs
        .iter_mut()
        .find(|s| s.name == ToolName::DraftMandate.as_str())
        && let Some(properties) = draft.parameters["properties"].as_object_mut()
    {
        properties.remove("accumulation");
    }
}

/// The legacy tool requires all four hedge fields. Do not relax its
/// schema on calls, turns or servers that cannot draft a physical reminder.
pub(in crate::desk) fn with_physical_bookings(
    mut specs: Vec<ToolSpec>,
    enabled: bool,
) -> Vec<ToolSpec> {
    if enabled
        && let Some(draft) = specs
            .iter_mut()
            .find(|s| s.name == ToolName::DraftVoyage.as_str())
    {
        let (description, parameters) = chat::DRAFT_VOYAGE_PHYSICAL;
        draft.description = description;
        draft.parameters =
            serde_json::from_str(parameters).expect("reviewed physical booking schema");
    }
    specs
}

fn tools_for(available: impl Fn(&ToolName) -> bool) -> Vec<ToolSpec> {
    ToolName::ALL
        .into_iter()
        .filter(available)
        .map(ToolName::spec)
        .collect()
}

/// The names of the tools that a voice session may call.
pub fn voice_safe_tools() -> Vec<&'static str> {
    ToolName::ALL
        .into_iter()
        .filter(|tool| tool.is_voice_safe())
        .map(ToolName::as_str)
        .collect()
}

/// Parse one call's JSON arguments into the tool's argument type.
fn parse_arguments<T: DeserializeOwned>(arguments: Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments)
        .map_err(|_| ToolError::invalid("The arguments do not match the tool schema."))
}

/// Give the model the fields it can keep after a schema error. A
/// quote can contain assumptions we must not silently drop. Only use
/// names from the published schema, never caller-supplied keys or values.
fn quote_arguments<T: DeserializeOwned>(tool: ToolName, arguments: Value) -> Result<T, ToolError> {
    T::deserialize(&arguments).map_err(|_| {
        const INVALID: &str = "The arguments do not match the tool schema.";
        let Some(keys) = arguments.as_object() else {
            return ToolError::invalid(INVALID);
        };
        let spec = tool.spec();
        let fields = &spec.parameters["properties"];
        let names: Vec<_> = keys.keys()
            .filter(|key| fields.get(key.as_str()).is_some())
            .map(String::as_str)
            .collect();
        if names.len() == keys.len() || names.is_empty() {
            return ToolError::invalid(INVALID);
        }
        let names = names.join(", ");
        let name = spec.name;
        ToolError::invalid(format!(
            "Unsupported fields. Of the supplied keys, only [{names}] belong to {name}. Preserve quoted charges using supported fields or clarify."
        ))
    })
}

/// Run one tool call. Every failure becomes content that the model can read.
pub async fn dispatch(context: &ToolContext, name: &str, arguments: &str) -> ToolOutput {
    dispatch_with_comparison(context, name, arguments, None).await
}

pub(super) async fn dispatch_with_comparison(
    context: &ToolContext,
    name: &str,
    arguments: &str,
    follow_up: Option<delivered::FollowUp<'_>>,
) -> ToolOutput {
    let tool = ToolName::parse(name).filter(|tool| tool.available_for(context));
    let Some(tool) = tool else {
        return ToolOutput::error(&ToolError::forbidden("This tool is not available."));
    };
    let arguments = if arguments.trim().is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str::<Value>(arguments)
            .map_err(|_| ToolError::invalid("The arguments are not JSON."))
    };
    let result = match arguments {
        Ok(arguments) => run(context, tool, arguments, follow_up).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(output) => bounded(output),
        Err(error) => ToolOutput::error(&error),
    }
}

async fn run(
    context: &ToolContext,
    tool: ToolName,
    arguments: Value,
    follow_up: Option<delivered::FollowUp<'_>>,
) -> Result<ToolOutput, ToolError> {
    match tool {
        ToolName::ListMarkets => market::list_markets(parse_arguments(arguments)?),
        ToolName::GetMarketSlice => {
            market::get_market_slice(context, parse_arguments(arguments)?).await
        }
        ToolName::FindOffers => market::find_offers(context, parse_arguments(arguments)?).await,
        ToolName::FindBids => market::find_bids(context, parse_arguments(arguments)?).await,
        ToolName::CompareSlices => {
            market::compare_slices(context, parse_arguments(arguments)?).await
        }
        ToolName::GetMarketTrades => {
            market::get_market_trades(context, parse_arguments(arguments)?).await
        }
        ToolName::GetMyOrders => account::get_my_orders(context, parse_arguments(arguments)?).await,
        ToolName::GetMyTrades => account::get_my_trades(context, parse_arguments(arguments)?).await,
        ToolName::ListAlerts => alert::list_alerts(context, parse_arguments(arguments)?).await,
        ToolName::DraftAlertChange => {
            alert::draft_alert_change(context, parse_arguments(arguments)?).await
        }
        ToolName::ListMandates => pause::list(context, parse_arguments(arguments)?).await,
        ToolName::DraftMandatePause => pause::draft(context, parse_arguments(arguments)?).await,
        ToolName::VoyageAttention => {
            chat::voyage_attention(context, parse_arguments(arguments)?).await
        }
        ToolName::DraftAlert => alert::draft_alert(context, parse_arguments(arguments)?).await,
        ToolName::DraftOfferAlert => {
            alert::draft_offer_alert(context, parse_arguments(arguments)?).await
        }
        ToolName::DraftVoyage => chat::draft_voyage(context, parse_arguments(arguments)?).await,
        ToolName::FindVoyages => chat::find_voyages(context, parse_arguments(arguments)?).await,
        ToolName::CheckVoyage => {
            chat::check_voyage(context, quote_arguments(tool, arguments)?).await
        }
        ToolName::SpreadMonitor => spread::chat::review(context, parse_arguments(arguments)?).await,
        ToolName::CheckDeliveredSpread => {
            delivered::check(quote_arguments(tool, arguments)?, follow_up)
        }
        ToolName::CheckHedge => {
            // A saved quote has no standalone entry or size. A bare schema
            // error here led to the same failed call on every model round.
            let args = match parse_arguments(arguments) {
                Err(_) if context.checked_voyage => return Err(hedge::position_error()),
                result => result?,
            };
            let mut output = hedge::check_hedge(context, args).await?;
            hedge::model_view(&mut output.content["hedge"]);
            Ok(output)
        }
        ToolName::ComparePortCosts => voyage::compare_port_costs(parse_arguments(arguments)?),
        ToolName::ComparePortOffers => {
            port_comparison::compare(context, parse_arguments(arguments)?).await
        }
        ToolName::CheckAnnualVolume => voyage::check_annual_volume(parse_arguments(arguments)?),
        ToolName::EvaluateCompliantOptions => {
            advisor::evaluate_compliant_options(context, parse_arguments(arguments)?).await
        }
        ToolName::CreateProposal => {
            proposals::create_proposal(context, parse_arguments(arguments)?).await
        }
        ToolName::CreateLadderProposal => {
            proposals::create_ladder_proposal(context, parse_arguments(arguments)?).await
        }
        ToolName::DraftMandate
            if arguments.get("accumulation").is_some()
                && !context.app.config.phase2.desk.accumulation_enabled =>
        {
            Err(ToolError::invalid(
                "Paced buying is unavailable. Do not substitute a recurring rule without a total cap.",
            ))
        }
        ToolName::DraftMandate => mandate::draft_mandate(
            context.actor.role,
            &context.app.policy,
            context.now,
            parse_arguments(arguments)?,
        ),
        ToolName::ListSupplyProfiles => {
            proposals::list_supply_profiles(context, parse_arguments(arguments)?).await
        }
        ToolName::SaveMemory => proposals::save_memory(context, parse_arguments(arguments)?).await,
        ToolName::OpenView => screen::open_view(context, parse_arguments(arguments)?, None).await,
    }
}

/// Keep aggregate figures and a prefix of complete rows in the model's
/// budget. Cards keep the original page. Count JSON characters, including
/// escapes and separators, without repeatedly encoding the remaining rows.
pub(super) fn fit_digest(content: &mut Value, limit: usize) -> bool {
    let (key, shown) = if content.get("shown_orders").is_some() {
        ("orders", "shown_orders")
    } else if content.get("shown_trades").is_some() {
        ("trades", "shown_trades")
    } else {
        return false;
    };
    content["truncated"] = json!(true);
    let mut chars = content.to_string().chars().count();
    let Some(rows) = content[key].as_array_mut() else {
        return false;
    };
    let original_digits = rows.len().to_string().len();
    while chars > limit {
        let Some(tail) = rows.pop() else {
            return false;
        };
        chars -= tail.to_string().chars().count() + usize::from(!rows.is_empty());
        if chars <= limit + original_digits - rows.len().to_string().len() {
            break;
        }
    }
    let count = rows.len();
    content[shown] = json!(count);
    true
}

fn bounded(mut output: ToolOutput) -> ToolOutput {
    if output.content.to_string().chars().count() <= MAX_CONTENT_CHARS
        || fit_digest(&mut output.content, MAX_CONTENT_CHARS)
    {
        return output;
    }
    output.content = json!({
        "truncated": true,
        "note": if output.artifacts.is_empty() {
            "The result is too long. Try a narrower request."
        } else {
            "The result is too long. Review the attached cards."
        },
        "artifact_count": output.artifacts.len(),
    });
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_feedback_identifies_supported_fields_without_accepting_an_extra_assumption() {
        let tool = ToolName::CheckDeliveredSpread;
        let parse = |args| quote_arguments::<delivered::Quotes>(tool, args);
        let invalid = json!({"exit_bid_usd_per_mt":"2054","other_costs_usd_per_mt":"0","invented_setting":"unknown value"});
        let error = parse(invalid).err().unwrap();
        assert_eq!(error.code, "invalid_arguments");
        for field in ["exit_bid_usd_per_mt", "other_costs_usd_per_mt"] {
            assert!(error.message.contains(field));
        }
        for unsupported in [
            "invented_setting",
            "unknown value",
            "2054",
            "delivered_usd_per_mt",
        ] {
            assert!(!error.message.contains(unsupported));
        }
        assert!(parse(json!({"exit_bid_usd_per_mt":"2054"})).is_ok());
        assert!(parse(json!({"exit_bid_usd_per_mt":2054})).is_err());
        assert!(parse(json!({"only_unknown":true})).is_err());
    }

    #[test]
    fn oversized_digests_keep_exact_totals_and_whole_recent_rows() {
        for (key, shown) in [("orders", "shown_orders"), ("trades", "shown_trades")] {
            let rows: Vec<_> = (0..50)
                .map(|i| json!({"n":i, "label":"价\n".repeat(220)}))
                .collect();
            let content = json!({(key):rows, (shown):50, "total":"12345.67"});
            let out = bounded(ToolOutput::content(content.clone())).content;
            let kept = out[key].as_array().unwrap().len();
            assert!((1..50).contains(&kept));
            assert_eq!(out[key], json!(rows[..kept]));
            assert_eq!(out[shown], kept);
            assert_eq!(out["total"], "12345.67");
            assert_eq!(out["truncated"], true);
            assert!(out.to_string().chars().count() <= MAX_CONTENT_CHARS);
            let mut next = out;
            next[key].as_array_mut().unwrap().push(rows[kept].clone());
            next[shown] = json!(kept + 1);
            assert!(next.to_string().chars().count() > MAX_CONTENT_CHARS);
            // Dropping the tenth row also frees one digit in shown_*.
            let mut small = json!({(key):[0,1,2,3,4,5,6,7,8,9], (shown):10});
            let expected = json!({(key):[0,1,2,3,4,5,6,7,8], (shown):9, "truncated":true});
            assert!(fit_digest(&mut small, expected.to_string().len()));
            assert_eq!(small, expected);
            assert!(!fit_digest(&mut small, 1));
        }
    }

    #[test]
    fn every_tool_has_a_valid_object_schema_and_a_unique_name() {
        let mut names = Vec::new();
        for tool in ToolName::ALL {
            let spec = tool.spec();
            assert_eq!(spec.parameters["type"], "object", "{}", spec.name);
            assert!(!spec.description.is_empty());
            assert_eq!(ToolName::parse(spec.name), Some(tool));
            names.push(spec.name);
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ToolName::ALL.len());
    }

    #[test]
    fn voice_and_role_scoping_remove_text_only_and_supplier_tools() {
        let voice = voice_safe_tools();
        assert!(!voice.contains(&"create_ladder_proposal"));
        assert!(voice.contains(&"create_proposal"));
        let buyer: Vec<&str> = tool_specs(DeskRole::Buyer, false)
            .iter()
            .map(|spec| spec.name)
            .collect();
        assert!(!buyer.contains(&"list_supply_profiles"));
        assert!(buyer.contains(&"create_ladder_proposal"));
        // A typed turn gets it only with an app beside the chat.
        assert!(!buyer.contains(&"open_view"));
        let supplier_voice: Vec<&str> = tool_specs(DeskRole::Supplier, true)
            .iter()
            .map(|spec| spec.name)
            .collect();
        assert!(supplier_voice.contains(&"list_supply_profiles"));
        assert!(supplier_voice.contains(&"open_view"));
        assert!(!supplier_voice.contains(&"create_ladder_proposal"));
        assert!(!voice.contains(&"draft_mandate"));
        for tool in [
            ToolName::DraftVoyage,
            ToolName::FindVoyages,
            ToolName::CheckVoyage,
            ToolName::SpreadMonitor,
            ToolName::VoyageAttention,
        ] {
            assert!(!buyer.contains(&tool.as_str()));
            assert_eq!(
                voice.contains(&tool.as_str()),
                tool != ToolName::SpreadMonitor
            );
            for (role, enabled, offered) in [
                (DeskRole::Buyer, true, tool != ToolName::SpreadMonitor),
                (DeskRole::Buyer, false, false),
                (DeskRole::Supplier, true, false),
            ] {
                assert_eq!(
                    call_tool_specs(role, enabled, false, false, false)
                        .iter()
                        .any(|spec| spec.name == tool.as_str()),
                    offered
                );
            }
            assert!(!tool.allowed_for(DeskRole::Supplier));
            assert!(!tool.verifies_prices(false) && !tool.verifies_prices(true));
            assert!(!tool.writes());
        }
        assert!(!voice.contains(&"draft_alert") && !supplier_voice.contains(&"draft_alert"));
        assert!(!voice.contains(&"draft_offer_alert") && !buyer.contains(&"draft_offer_alert"));
        assert!(!ToolName::DraftOfferAlert.allowed_for(DeskRole::Supplier));
        assert_eq!(voice.len(), ToolName::ALL.len() - 9);
        let forwarded: Vec<&str> = tools_for(|tool| tool.available(DeskRole::Buyer, false, true))
            .iter()
            .map(|spec| spec.name)
            .collect();
        assert!(!forwarded.contains(&"save_memory"));
        assert!(!forwarded.contains(&"draft_mandate"));
        assert!(!forwarded.contains(&"draft_alert"));
        assert!(!forwarded.contains(&"draft_offer_alert"));
        assert!(!forwarded.contains(&"spread_monitor"));
        let ports = ToolName::ComparePortOffers;
        assert!(!buyer.contains(&ports.as_str()) && !forwarded.contains(&ports.as_str()));
        assert!(voice.contains(&ports.as_str()) && !ports.writes());
        assert!(ports.verifies_prices(false) && !ports.verifies_prices(true));
        let spoken = call_tool_specs(DeskRole::Buyer, false, false, false, true)
            .into_iter()
            .find(|s| s.name == ports.as_str())
            .unwrap();
        assert_eq!(spoken.parameters["properties"], json!({}));
        assert!(
            !ports.spec().parameters["required"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        for enabled in [false, true] {
            let specs = with_physical_bookings(
                call_tool_specs(DeskRole::Buyer, true, false, false, false),
                enabled,
            );
            let voyage = specs.iter().find(|s| s.name == "draft_voyage").unwrap();
            assert_eq!(
                voyage.parameters["properties"]["objective"].is_object(),
                enabled
            );
            assert_eq!(
                voyage.parameters["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("entry_usd_per_mt")),
                !enabled
            );
        }
        for (role, enabled, untrusted, offered) in [
            (DeskRole::Buyer, true, false, true),
            (DeskRole::Buyer, false, false, false),
            (DeskRole::Buyer, true, true, false),
            (DeskRole::Supplier, true, false, false),
        ] {
            assert_eq!(
                call_tool_specs(role, false, untrusted, false, enabled)
                    .iter()
                    .any(|spec| spec.name == ports.as_str()),
                offered
            );
        }
        assert!(forwarded.contains(&"find_offers"));
        for tool in [
            ToolName::CheckDeliveredSpread,
            ToolName::CheckHedge,
            ToolName::ComparePortCosts,
            ToolName::CheckAnnualVolume,
        ] {
            assert!(buyer.contains(&tool.as_str()));
            assert!(voice.contains(&tool.as_str()));
            assert!(!supplier_voice.contains(&tool.as_str()));
            assert!(!tool.verifies_prices(false) && !tool.verifies_prices(true));
            assert!(!tool.writes());
        }
    }

    #[test]
    fn paced_buying_leaves_only_its_own_field_out_of_the_draft_tool() {
        let full = ToolName::DraftMandate.spec();
        let mut specs = vec![ToolName::FindOffers.spec(), full.clone()];
        remove_paced_buying(&mut specs);
        assert_eq!(specs[0].parameters, ToolName::FindOffers.spec().parameters);
        let mut expected = full.parameters["properties"].clone();
        let removed = expected.as_object_mut().unwrap().remove("accumulation");
        assert!(removed.is_some());
        assert_eq!(specs[1].parameters["properties"], expected);
        assert_eq!(specs[1].parameters["required"], full.parameters["required"]);
    }

    #[test]
    fn no_tool_places_an_order() {
        for tool in ToolName::ALL {
            let name = tool.as_str();
            assert!(
                !name.contains("place") && !name.contains("confirm") && !name.contains("cancel")
            );
        }
    }

    #[test]
    fn expected_refusals_keep_their_message_and_faults_do_not() {
        let refused = crate::desk::invalid_request("Use a known product.");
        assert_eq!(ToolError::from(refused).message, "Use a known product.");
        let fault = ToolError::from(ApiError::database());
        assert_eq!(fault, ToolError::unavailable());
        let late = ToolError::from(write_timeout());
        assert_eq!(late.code, "unavailable");
        assert!(late.message.contains("Try again"), "{late:?}");
    }

    #[test]
    fn only_storing_tools_are_writes() {
        let writes: Vec<&str> = ToolName::ALL
            .into_iter()
            .filter(|tool| tool.writes())
            .map(ToolName::as_str)
            .collect();
        assert_eq!(
            writes,
            ["create_proposal", "create_ladder_proposal", "save_memory"]
        );
        assert_eq!(postgres_milliseconds(Duration::ZERO), "1ms");
        assert_eq!(postgres_milliseconds(Duration::from_secs(3)), "3000ms");
    }
}
