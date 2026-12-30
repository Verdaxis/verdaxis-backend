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
use crate::{ApiError, ApiErrorKind, AppState, runtime::desk_config::DeskOptions};
use screen::AppScreen;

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
    /// The app beside the conversation, when it can open a page.
    pub screen: Option<AppScreen>,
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

impl ToolContext {
    pub(super) fn access(&self) -> ToolAccess<'_> {
        ToolAccess {
            desk: &self.app.config.phase2.desk,
            actor: self.actor,
            untrusted_input: self.untrusted_input,
            app_screen: self.screen.is_some(),
        }
    }

    /// True in a voice call. It may change how a result is worded, never
    /// which tools the user has.
    pub(super) fn in_call(&self) -> bool {
        self.mode == ActorMode::Call
    }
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

    /// True for a tool that prepares orders for the user to confirm.
    pub(super) fn prepares_order(self) -> bool {
        matches!(self, Self::CreateProposal | Self::CreateLadderProposal)
    }

    /// True for a tool that compares purchases before the buyer decides.
    pub(super) fn compares_purchases(self) -> bool {
        matches!(
            self,
            Self::EvaluateCompliantOptions | Self::ComparePortOffers
        )
    }

    /// True for a tool that shows terms for the user to review and save on
    /// screen. The tool itself saves nothing.
    pub(super) fn drafts_review(self) -> bool {
        matches!(
            self,
            Self::DraftAlert
                | Self::DraftOfferAlert
                | Self::DraftVoyage
                | Self::SpreadMonitor
                | Self::DraftMandate
                | Self::DraftAlertChange
                | Self::DraftMandatePause
        )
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

    /// The one rule for which tools a conversation has. It takes no typed or
    /// spoken flag, so a new tool works in both without a second list.
    pub(super) fn available(self, access: &ToolAccess<'_>) -> bool {
        let desk = access.desk;
        let needs_trusted_text = self.alert_tool()
            || self.mandate_tool()
            || matches!(
                self,
                Self::SaveMemory | Self::SpreadMonitor | Self::ComparePortOffers
            );
        self.allowed_for(access.actor.role)
            && !(needs_trusted_text && access.untrusted_input)
            && (!self.is_manual_voyage() || (desk.enabled && desk.watches_enabled))
            && (!(self.alert_tool() || self.mandate_tool())
                || (desk.enabled && desk.proactive_enabled))
            && match self {
                Self::OpenView => access.app_screen,
                Self::ComparePortOffers => port_comparison::eligible(desk, access.actor),
                Self::SpreadMonitor => spread::can_monitor(desk, access.actor),
                Self::DraftOfferAlert => physical_offer::eligible(desk, access.actor),
                _ => true,
            }
    }

    /// Use the same gate when offering and running a tool. Only a
    /// conversation with the user has tools, never a background job.
    pub(crate) fn available_for(self, context: &ToolContext) -> bool {
        matches!(
            context.mode,
            ActorMode::Type | ActorMode::Dictate | ActorMode::Call
        ) && self.available(&context.access())
    }
}

/// True for a card that waits for the user's review on screen.
pub(super) fn is_review_card(card: &DeskArtifact) -> bool {
    matches!(
        card,
        DeskArtifact::AlertDraft { .. }
            | DeskArtifact::PhysicalOfferDraft { .. }
            | DeskArtifact::VoyageDraft { .. }
            | DeskArtifact::SpreadMonitor { .. }
            | DeskArtifact::MandateProposal { .. }
            | DeskArtifact::AlertChange { .. }
            | DeskArtifact::MandatePause { .. }
    )
}

/// What decides which tools a conversation has.
pub(super) struct ToolAccess<'a> {
    pub desk: &'a DeskOptions,
    pub actor: DeskActor,
    /// See [`ToolContext::untrusted_input`].
    pub untrusted_input: bool,
    /// True when the app beside the conversation can open a page.
    pub app_screen: bool,
}

#[cfg(test)]
impl<'a> ToolAccess<'a> {
    pub(super) fn sample(desk: &'a DeskOptions, role: DeskRole) -> Self {
        Self {
            desk,
            actor: DeskActor {
                user_id: Uuid::from_u128(1),
                organization_id: Uuid::from_u128(2),
                role,
            },
            untrusted_input: false,
            app_screen: false,
        }
    }
}

/// The tools of a conversation, typed or spoken.
pub(super) fn tool_specs(access: &ToolAccess<'_>) -> Vec<ToolSpec> {
    let mut specs = with_physical_bookings(
        ToolName::ALL
            .into_iter()
            .filter(|tool| tool.available(access))
            .map(ToolName::spec)
            .collect(),
        access.desk.physical_voyages_enabled,
    );
    if !access.desk.accumulation_enabled {
        remove_paced_buying(&mut specs);
    }
    specs
}

/// The tools of one turn.
pub fn tool_specs_for(context: &ToolContext) -> Vec<ToolSpec> {
    tool_specs(&context.access())
        .into_iter()
        .filter(|spec| ToolName::parse(spec.name).is_some_and(|tool| tool.available_for(context)))
        .collect()
}

/// In a call the server reads the figures of a port comparison from the final
/// transcript. Requiring model-written prices there encourages the model to
/// invent a zero.
pub(super) fn take_port_figures_from_speech(specs: &mut [ToolSpec]) {
    if let Some(tool) = specs
        .iter_mut()
        .find(|s| s.name == ToolName::ComparePortOffers.as_str())
    {
        tool.description = "Use for any question comparing a detour with the planned port, each cost follow-up, correction, savings goal or recheck. Pass no arguments. The server reads the buyer’s words. Speak only read_verbatim, exactly as returned, even if a cost is missing.";
        tool.parameters = json!({"type":"object","properties":{},"additionalProperties":false});
    }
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
/// schema on servers that cannot draft a physical reminder.
fn with_physical_bookings(mut specs: Vec<ToolSpec>, enabled: bool) -> Vec<ToolSpec> {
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
        ToolName::OpenView => screen::open_view(context, parse_arguments(arguments)?).await,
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

    fn offered(desk: &DeskOptions, role: DeskRole, untrusted_input: bool) -> Vec<&'static str> {
        let access = ToolAccess {
            untrusted_input,
            app_screen: true,
            ..ToolAccess::sample(desk, role)
        };
        tool_specs(&access).iter().map(|spec| spec.name).collect()
    }

    fn every_switch() -> DeskOptions {
        DeskOptions {
            enabled: true,
            proactive_enabled: true,
            watches_enabled: true,
            book_watches_enabled: true,
            procurement_enabled: true,
            physical_offer_alerts_enabled: true,
            physical_voyages_enabled: true,
            ..DeskOptions::default()
        }
    }

    #[test]
    fn the_role_the_switches_and_untrusted_text_decide_the_tools() {
        let all = every_switch();
        let buyer = offered(&all, DeskRole::Buyer, false);
        // A buyer has every tool except the supplier's profile list.
        assert_eq!(buyer.len(), ToolName::ALL.len() - 1);
        assert!(!buyer.contains(&"list_supply_profiles"));

        let supplier = offered(&all, DeskRole::Supplier, false);
        for name in [
            "list_supply_profiles",
            "create_ladder_proposal",
            "draft_mandate",
            "draft_alert",
        ] {
            assert!(supplier.contains(&name), "{name}");
        }
        for tool in ToolName::ALL.into_iter().filter(|tool| tool.is_scenario()) {
            assert!(!supplier.contains(&tool.as_str()), "{}", tool.as_str());
            assert!(!tool.verifies_prices(false) && !tool.writes());
        }
        assert!(!supplier.contains(&"compare_port_offers"));
        assert!(!supplier.contains(&"draft_offer_alert"));

        let forwarded = offered(&all, DeskRole::Buyer, true);
        assert!(forwarded.contains(&"find_offers"));
        for name in [
            "save_memory",
            "spread_monitor",
            "compare_port_offers",
            "list_alerts",
            "draft_alert",
            "draft_alert_change",
            "draft_offer_alert",
            "list_mandates",
            "draft_mandate",
            "draft_mandate_pause",
        ] {
            assert!(!forwarded.contains(&name), "{name}");
        }

        let plain = DeskOptions {
            enabled: true,
            ..DeskOptions::default()
        };
        let basic = offered(&plain, DeskRole::Buyer, false);
        for name in [
            "find_voyages",
            "draft_voyage",
            "check_voyage",
            "voyage_attention",
            "spread_monitor",
            "compare_port_offers",
            "draft_alert",
            "draft_mandate",
        ] {
            assert!(!basic.contains(&name), "{name}");
        }
        assert!(basic.contains(&"check_hedge") && basic.contains(&"create_ladder_proposal"));
    }

    #[test]
    fn a_call_takes_port_figures_from_speech_and_keeps_the_other_tools() {
        let desk = every_switch();
        let access = ToolAccess::sample(&desk, DeskRole::Buyer);
        let typed = tool_specs(&access);
        assert!(typed.iter().all(|spec| spec.name != "open_view"));
        let mut spoken = typed.clone();
        take_port_figures_from_speech(&mut spoken);
        for (typed, spoken) in typed.iter().zip(&spoken) {
            assert_eq!(typed.name, spoken.name);
            let ports = typed.name == ToolName::ComparePortOffers.as_str();
            assert_eq!(typed.parameters != spoken.parameters, ports);
            if ports {
                assert_eq!(spoken.parameters["properties"], json!({}));
            }
        }
        let voyage = typed.iter().find(|s| s.name == "draft_voyage").unwrap();
        assert!(voyage.parameters["properties"]["objective"].is_object());
        let legacy = with_physical_bookings(vec![ToolName::DraftVoyage.spec()], false);
        assert!(legacy[0].parameters["properties"]["objective"].is_null());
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
