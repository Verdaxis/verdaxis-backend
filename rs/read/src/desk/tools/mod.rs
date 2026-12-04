//! Deterministic desk tools. Every number that a tool returns is computed in
//! Rust with exact decimals; the model only chooses tools and writes prose.
//!
//! A tool returns content for the model and typed artifacts for the user.
//! No tool places, amends or cancels an order: `create_proposal` and
//! `create_ladder_proposal` store proposals that only the user's confirm can
//! turn into orders. Counterparty identities never enter a tool result.
pub mod account;
pub mod advisor;
pub mod market;
pub mod proposals;

use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgConnection;
use tokio::time::Instant;
use uuid::Uuid;

use super::{DeskActor, DeskRole, artifacts::DeskArtifact, audit::ActorMode, llm::ToolSpec};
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
}

/// The longest run of one tool write transaction.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest wait for one lock in a tool write: the lock timeout of the
/// shared database pool policy.
const WRITE_LOCK_WAIT: Duration = Duration::from_secs(3);

/// The end of one tool write transaction.
///
/// The write runs in the `run_admitted` owner task, so a caller that stops
/// waiting cannot stop it. Instead the transaction bounds itself: every
/// statement gets `SET LOCAL statement_timeout` and `SET LOCAL lock_timeout`
/// from the time left, and the commit is refused after the deadline. So the
/// write commits before its deadline or rolls back, and the caller gets its
/// outcome only after the commit or the rollback.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteDeadline(Instant);

impl WriteDeadline {
    /// The deadline of a write that starts now for `context`: at most
    /// [`WRITE_TIMEOUT`] from now.
    pub(crate) fn for_tool(context: &ToolContext) -> Self {
        let longest = Instant::now() + WRITE_TIMEOUT;
        Self(
            context
                .write_deadline
                .map_or(longest, |end| end.min(longest)),
        )
    }

    /// The time left, or the retryable refusal when none is left.
    fn left(self) -> Result<Duration, ApiError> {
        let left = self.0.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(write_timeout());
        }
        Ok(left)
    }

    /// Limit the next statements of the caller's transaction to the time
    /// left. `set_config(.., true)` is `SET LOCAL`: the pooled session keeps
    /// its own limits after the transaction.
    pub(crate) async fn bound(self, conn: &mut PgConnection) -> Result<(), ApiError> {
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

    /// Commit `tx` only before the deadline; after it, roll back and refuse.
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
            proposal_ids: Vec::new(),
        }
    }

    fn error(error: &ToolError) -> Self {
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
pub const VOICE_SAFE_TOOLS: [ToolName; 11] = [
    ToolName::ListMarkets,
    ToolName::GetMarketSlice,
    ToolName::FindOffers,
    ToolName::CompareSlices,
    ToolName::GetMarketTrades,
    ToolName::GetMyOrders,
    ToolName::GetMyTrades,
    ToolName::EvaluateCompliantOptions,
    ToolName::CreateProposal,
    ToolName::SaveMemory,
    ToolName::ListSupplyProfiles,
];

/// Every desk tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolName {
    ListMarkets,
    GetMarketSlice,
    FindOffers,
    CompareSlices,
    GetMarketTrades,
    GetMyOrders,
    GetMyTrades,
    EvaluateCompliantOptions,
    CreateProposal,
    CreateLadderProposal,
    ListSupplyProfiles,
    SaveMemory,
}

impl ToolName {
    pub const ALL: [Self; 12] = [
        Self::ListMarkets,
        Self::GetMarketSlice,
        Self::FindOffers,
        Self::CompareSlices,
        Self::GetMarketTrades,
        Self::GetMyOrders,
        Self::GetMyTrades,
        Self::EvaluateCompliantOptions,
        Self::CreateProposal,
        Self::CreateLadderProposal,
        Self::ListSupplyProfiles,
        Self::SaveMemory,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ListMarkets => "list_markets",
            Self::GetMarketSlice => "get_market_slice",
            Self::FindOffers => "find_offers",
            Self::CompareSlices => "compare_slices",
            Self::GetMarketTrades => "get_market_trades",
            Self::GetMyOrders => "get_my_orders",
            Self::GetMyTrades => "get_my_trades",
            Self::EvaluateCompliantOptions => "evaluate_compliant_options",
            Self::CreateProposal => "create_proposal",
            Self::CreateLadderProposal => "create_ladder_proposal",
            Self::ListSupplyProfiles => "list_supply_profiles",
            Self::SaveMemory => "save_memory",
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

    /// True for a tool in [`VOICE_SAFE_TOOLS`].
    pub fn is_voice_safe(self) -> bool {
        VOICE_SAFE_TOOLS.contains(&self)
    }

    /// Supply profiles belong to suppliers only.
    pub fn allowed_for(self, role: DeskRole) -> bool {
        self != Self::ListSupplyProfiles || role == DeskRole::Supplier
    }

    pub fn spec(self) -> ToolSpec {
        let (description, parameters) = match self {
            Self::ListMarkets => market::LIST_MARKETS,
            Self::GetMarketSlice => market::GET_MARKET_SLICE,
            Self::FindOffers => market::FIND_OFFERS,
            Self::CompareSlices => market::COMPARE_SLICES,
            Self::GetMarketTrades => market::GET_MARKET_TRADES,
            Self::GetMyOrders => account::GET_MY_ORDERS,
            Self::GetMyTrades => account::GET_MY_TRADES,
            Self::EvaluateCompliantOptions => advisor::EVALUATE_COMPLIANT_OPTIONS,
            Self::CreateProposal => proposals::CREATE_PROPOSAL,
            Self::CreateLadderProposal => proposals::CREATE_LADDER_PROPOSAL,
            Self::ListSupplyProfiles => proposals::LIST_SUPPLY_PROFILES,
            Self::SaveMemory => proposals::SAVE_MEMORY,
        };
        ToolSpec {
            name: self.as_str(),
            description,
            parameters: serde_json::from_str(parameters).expect("reviewed tool schema"),
        }
    }

    fn available(self, role: DeskRole, voice: bool, untrusted_input: bool) -> bool {
        let memory_blocked = untrusted_input && self == Self::SaveMemory;
        self.allowed_for(role) && (!voice || self.is_voice_safe()) && !memory_blocked
    }
}

/// The tools of one role. A voice session gets only the voice-safe tools.
pub fn tool_specs(role: DeskRole, voice: bool) -> Vec<ToolSpec> {
    tools_for(role, voice, false)
}

/// The tools of one turn: also without `save_memory` when the turn carries
/// forwarded text.
pub fn tool_specs_for(context: &ToolContext) -> Vec<ToolSpec> {
    tools_for(context.actor.role, context.voice, context.untrusted_input)
}

fn tools_for(role: DeskRole, voice: bool, untrusted_input: bool) -> Vec<ToolSpec> {
    ToolName::ALL
        .into_iter()
        .filter(|tool| tool.available(role, voice, untrusted_input))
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

/// Run one tool call. Every failure becomes content that the model can read.
pub async fn dispatch(context: &ToolContext, name: &str, arguments: &str) -> ToolOutput {
    let tool = ToolName::parse(name)
        .filter(|tool| tool.available(context.actor.role, context.voice, context.untrusted_input));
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
        Ok(arguments) => run(context, tool, arguments).await,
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
) -> Result<ToolOutput, ToolError> {
    match tool {
        ToolName::ListMarkets => market::list_markets(parse_arguments(arguments)?),
        ToolName::GetMarketSlice => {
            market::get_market_slice(context, parse_arguments(arguments)?).await
        }
        ToolName::FindOffers => market::find_offers(context, parse_arguments(arguments)?).await,
        ToolName::CompareSlices => {
            market::compare_slices(context, parse_arguments(arguments)?).await
        }
        ToolName::GetMarketTrades => {
            market::get_market_trades(context, parse_arguments(arguments)?).await
        }
        ToolName::GetMyOrders => account::get_my_orders(context, parse_arguments(arguments)?).await,
        ToolName::GetMyTrades => account::get_my_trades(context, parse_arguments(arguments)?).await,
        ToolName::EvaluateCompliantOptions => {
            advisor::evaluate_compliant_options(context, parse_arguments(arguments)?).await
        }
        ToolName::CreateProposal => {
            proposals::create_proposal(context, parse_arguments(arguments)?).await
        }
        ToolName::CreateLadderProposal => {
            proposals::create_ladder_proposal(context, parse_arguments(arguments)?).await
        }
        ToolName::ListSupplyProfiles => {
            proposals::list_supply_profiles(context, parse_arguments(arguments)?).await
        }
        ToolName::SaveMemory => proposals::save_memory(context, parse_arguments(arguments)?).await,
    }
}

/// Keep the model's content within the size limit. Artifacts are unchanged:
/// the user sees the full result.
fn bounded(mut output: ToolOutput) -> ToolOutput {
    if output.content.to_string().chars().count() > MAX_CONTENT_CHARS {
        output.content = json!({
            "truncated": true,
            "note": "The result is too long to show here; the cards show it in full.",
            "artifact_count": output.artifacts.len(),
        });
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let supplier_voice: Vec<&str> = tool_specs(DeskRole::Supplier, true)
            .iter()
            .map(|spec| spec.name)
            .collect();
        assert!(supplier_voice.contains(&"list_supply_profiles"));
        assert!(!supplier_voice.contains(&"create_ladder_proposal"));
        // The voice list is every tool except the ladder tool.
        assert_eq!(voice.len(), ToolName::ALL.len() - 1);
        let forwarded: Vec<&str> = tools_for(DeskRole::Buyer, false, true)
            .iter()
            .map(|spec| spec.name)
            .collect();
        assert!(!forwarded.contains(&"save_memory"));
        assert!(forwarded.contains(&"find_offers"));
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
