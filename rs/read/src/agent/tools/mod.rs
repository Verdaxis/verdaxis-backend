//! Typed, bounded agent operations. Drafts never enter the order write path.
//!
//! Each tool has one entry in each of these places in this file: the `AgentTool`
//! enum, `AgentTool::name`, `AgentTool::provenance`, `AgentTool::validate`, the
//! match in `execute_inner` and `catalog`. A new tool adds its entry at the end of
//! each list. The argument types and the operations are in the submodules:
//! `market`, `account`, `drafts`, `tape` and `ladder`.
use super::audit::{self, AuditActor, IntentKind};
use crate::{ApiError, AppState, MarketPolicy};
use chrono::{DateTime, Utc};
use rmcp::schemars::{self, JsonSchema};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use uuid::Uuid;

mod account;
mod drafts;
mod ladder;
mod market;
mod tape;

pub use account::{
    GetMyOrdersArguments, GetMyTradesArguments, OrderStatus, PeriodBounds, TradePeriod,
};
pub use drafts::{AskUserArguments, CreateDraftArguments, DraftSide};
pub use ladder::{CreateDraftLadderArguments, ListMySupplyTemplatesArguments};
pub use market::{CompareSlicesArguments, FindOffersArguments, REGION_ALIASES};
pub use market::{GetMarketSliceArguments, ListMarketsArguments, PlanVoyageFuelArguments};
pub use tape::{GetMarketTradesArguments, MarketTradePeriod};

pub const MAX_CONTENT_CHARS: usize = 12_000;

/// The tools that only the text assistant has. The voice call gets no supplier
/// tools: its instruction has no supplier rules, and a heard ladder can save up to
/// 24 drafts from one misheard number.
pub const TEXT_ONLY_TOOLS: [&str; 2] = ["list_my_supply_templates", "create_draft_ladder"];

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(
    tag = "tool",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AgentTool {
    ListMarkets(ListMarketsArguments),
    GetMarketSlice(GetMarketSliceArguments),
    PlanVoyageFuel(PlanVoyageFuelArguments),
    GetMyOrders(GetMyOrdersArguments),
    GetMyTrades(GetMyTradesArguments),
    CreateDraft(CreateDraftArguments),
    AskUser(AskUserArguments),
    FindOffers(FindOffersArguments),
    CompareSlices(CompareSlicesArguments),
    GetMarketTrades(GetMarketTradesArguments),
    ListMySupplyTemplates(ListMySupplyTemplatesArguments),
    CreateDraftLadder(CreateDraftLadderArguments),
}

impl AgentTool {
    pub fn name(&self) -> &'static str {
        match self {
            Self::ListMarkets(_) => "list_markets",
            Self::GetMarketSlice(_) => "get_market_slice",
            Self::PlanVoyageFuel(_) => "plan_voyage_fuel",
            Self::GetMyOrders(_) => "get_my_orders",
            Self::GetMyTrades(_) => "get_my_trades",
            Self::CreateDraft(_) => "create_draft",
            Self::AskUser(_) => "ask_user",
            Self::FindOffers(_) => "find_offers",
            Self::CompareSlices(_) => "compare_slices",
            Self::GetMarketTrades(_) => "get_market_trades",
            Self::ListMySupplyTemplates(_) => "list_my_supply_templates",
            Self::CreateDraftLadder(_) => "create_draft_ladder",
        }
    }
    /// The provenance of a refusal. A successful result can give a more exact one.
    fn provenance(&self) -> ToolProvenance {
        match self {
            Self::ListMarkets(_) => ToolProvenance::Calculated,
            Self::GetMarketSlice(_) => ToolProvenance::Benchmark,
            Self::PlanVoyageFuel(_) => ToolProvenance::Calculated,
            Self::GetMyOrders(_) => ToolProvenance::UserData,
            Self::GetMyTrades(_) => ToolProvenance::UserData,
            Self::CreateDraft(_) => ToolProvenance::UserData,
            Self::AskUser(_) => ToolProvenance::Calculated,
            Self::FindOffers(_) => ToolProvenance::Calculated,
            Self::CompareSlices(_) => ToolProvenance::Benchmark,
            Self::GetMarketTrades(_) => ToolProvenance::Live,
            Self::ListMySupplyTemplates(_) => ToolProvenance::UserData,
            Self::CreateDraftLadder(_) => ToolProvenance::UserData,
        }
    }
    /// The call with each omitted optional argument set to the default that its
    /// execution uses, each decimal argument as its normalized value, and the
    /// arguments of create_draft as its canonical terms, so that two calls that read
    /// or write the same data are equal: "938.00" is "938", "spot" is "SPOT".
    pub fn comparable(&self, now: DateTime<Utc>) -> Self {
        match self {
            Self::FindOffers(args) => Self::FindOffers(args.with_defaults()),
            Self::GetMyTrades(args) => Self::GetMyTrades(args.with_defaults()),
            Self::GetMarketSlice(args) => Self::GetMarketSlice(args.with_normalized_decimals()),
            Self::CreateDraft(args) => Self::CreateDraft(args.comparable(now.date_naive())),
            Self::CreateDraftLadder(args) => {
                Self::CreateDraftLadder(args.comparable(now.date_naive()))
            }
            other => other.clone(),
        }
    }
    pub fn validate(&self, policy: &MarketPolicy, now: DateTime<Utc>) -> Result<(), ToolError> {
        match self {
            Self::ListMarkets(_) => Ok(()),
            Self::GetMarketSlice(args) => args.validate(policy, now),
            Self::PlanVoyageFuel(args) => args.validate(),
            Self::GetMyOrders(_) => Ok(()),
            Self::GetMyTrades(args) => args.validate(),
            Self::CreateDraft(args) => args.validate(policy, now),
            Self::AskUser(args) => args.validate(),
            Self::FindOffers(args) => args.validate(policy, now),
            Self::CompareSlices(args) => args.validate(policy, now),
            Self::GetMarketTrades(args) => args.validate(policy),
            Self::ListMySupplyTemplates(args) => args.validate(policy),
            Self::CreateDraftLadder(args) => args.validate(policy, now),
        }
    }
}

/// Constructed by the signed-in request boundary, never from model arguments.
/// Execution rechecks the user, organization and conversation in PostgreSQL.
pub struct ToolContext {
    pub state: AppState,
    pub user_id: Uuid,
    pub organization_id: Option<Uuid>,
    pub conversation_id: Uuid,
}
impl ToolContext {
    fn actor(&self) -> AuditActor {
        AuditActor {
            user_id: Some(self.user_id),
            organization_id: self.organization_id,
            conversation_id: Some(self.conversation_id),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ToolProvenance {
    Live,
    Benchmark,
    Demo,
    Calculated,
    UserData,
}
#[derive(Clone, Debug, Serialize)]
pub struct ToolResult {
    pub ok: bool,
    pub provenance: ToolProvenance,
    pub content: Value,
    pub truncated: bool,
}
impl ToolResult {
    fn success(provenance: ToolProvenance, content: Value) -> Self {
        let mut result = Self {
            ok: true,
            provenance,
            content,
            truncated: false,
        };
        let original_chars = result.content.to_string().chars().count();
        if original_chars > MAX_CONTENT_CHARS {
            result.content = summarize_content(&result.content, original_chars);
            result.truncated = true;
        }
        result
    }
    fn failure(error: ToolError, provenance: ToolProvenance) -> Self {
        Self {
            ok: false,
            provenance,
            content: json!({"error_code": error.code, "message": error.message}),
            truncated: false,
        }
    }
}
fn summarize_content(content: &Value, original_chars: usize) -> Value {
    let mut summary = json!({"summary": "Result exceeded the display limit; compact items are shown where available.", "original_chars": original_chars});
    let items = content
        .as_array()
        .or_else(|| content.get("items").and_then(Value::as_array));
    if let Some(items) = items {
        summary["item_count"] = json!(items.len());
        for key in [
            "total",
            "total_remaining_value_usd",
            "total_order_count",
            "total_value_usd",
            "total_trade_count",
            "period_start",
            "period_end",
        ] {
            if let Some(value) = content.get(key) {
                summary[key] = value.clone();
            }
        }
        let mut compact = Vec::new();
        for item in items {
            let mut fields = serde_json::Map::new();
            for name in [
                "id",
                "side",
                "status",
                "market_product",
                "delivery_point_name",
                "availability_window",
                "quantity_mt",
                "remaining_quantity_mt",
                "remaining_value_usd",
                "value_usd",
                "price_per_mt_usd",
                "created_at",
            ] {
                if let Some(value) = item.get(name) {
                    fields.insert(name.to_owned(), value.clone());
                }
            }
            compact.push(Value::Object(fields));
            summary["items"] = json!(compact);
            if summary.to_string().chars().count() > MAX_CONTENT_CHARS {
                compact.pop();
                summary["items"] = json!(compact);
                break;
            }
        }
        summary["shown_count"] = json!(compact.len());
        // Reserve a small envelope margin for the count added above.
        while summary.to_string().chars().count() > MAX_CONTENT_CHARS && !compact.is_empty() {
            compact.pop();
            summary["items"] = json!(compact);
            summary["shown_count"] = json!(compact.len());
        }
    }
    summary
}

#[derive(Clone, Debug)]
pub struct ToolError {
    pub code: &'static str,
    pub message: Cow<'static, str>,
}
impl ToolError {
    const WINDOW: Self =
        Self::invalid("Use SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL for availability_window.");
    const PRODUCT: Self = Self::invalid("Use a market_product code from list_markets.");
    const POINT: Self = Self::invalid("Use a delivery_point name from list_markets.");
    const QUANTITY: Self = Self::invalid(
        "Use exact decimal text greater than zero and at most 100000 for quantity_mt.",
    );
    const PRICE: Self = Self::invalid(
        "Use exact decimal text greater than zero and at most 100000 for limit_price_usd.",
    );
    const QUANTITY_ABOVE_LIMIT: Self = Self::invalid(
        "quantity_mt is above the limit: one draft holds at most 100000 metric tonnes. \
         Ask the buyer for a quantity of at most 100000 metric tonnes.",
    );
    const PRICE_ABOVE_LIMIT: Self = Self::invalid(
        "limit_price_usd is above the limit: a draft price is at most 100000 USD per metric tonne. \
         Ask the buyer for a price of at most 100000 USD per metric tonne.",
    );
    /// A voyage plan that failed for a reason other than its arguments.
    const VOYAGE_UNAVAILABLE: Self = Self {
        code: "UNAVAILABLE",
        message: Cow::Borrowed(
            "Voyage fuel planning could not be completed for this request. \
             Tell the buyer that it is not available now; do not tell the buyer to try again, \
             and do not offer voyage fuel planning as an ask_user option in this conversation.",
        ),
    };
    const EXPIRY: Self =
        Self::invalid("Use a future RFC3339 timestamp within 90 days for expires_at.");
    const SOURCE: Self =
        Self::invalid("Use the source_message_seq of a user message in this conversation.");
    const fn invalid(message: &'static str) -> Self {
        Self {
            code: "INVALID_ARGUMENTS",
            message: Cow::Borrowed(message),
        }
    }
    /// A draft quantity below the minimum lot of its product. The message states
    /// the minimum, so the model can ask the buyer for a valid quantity.
    fn below_minimum_lot(minimum: Decimal) -> Self {
        let minimum = minimum.normalize();
        let message = format!(
            "quantity_mt is below the minimum lot of this product: the minimum lot is {minimum} metric tonnes. \
             Ask the buyer for a quantity of at least {minimum} metric tonnes."
        );
        Self {
            code: "INVALID_ARGUMENTS",
            message: Cow::Owned(message),
        }
    }
    fn validation() -> Self {
        Self {
            code: "INVALID_ARGUMENTS",
            message: Cow::Borrowed("Tool arguments are outside the permitted range."),
        }
    }
    fn unavailable() -> Self {
        Self {
            code: "UNAVAILABLE",
            message: Cow::Borrowed("The requested data is temporarily unavailable."),
        }
    }
    fn context() -> Self {
        Self {
            code: "CONTEXT_UNAVAILABLE",
            message: Cow::Borrowed("The signed-in conversation is not available."),
        }
    }
    fn audit() -> Self {
        Self {
            code: "AUDIT_UNAVAILABLE",
            message: Cow::Borrowed(
                "Tool evidence could not be recorded. Do not assume the operation failed or retry a draft without checking it.",
            ),
        }
    }
}
impl From<ApiError> for ToolError {
    fn from(error: ApiError) -> Self {
        if error.status.as_u16() == 422 {
            // The refusals that a private operation returns keep their message.
            let detail = error.detail.as_str();
            [Self::SOURCE, ladder::UNKNOWN_TEMPLATE]
                .into_iter()
                .find(|refusal| Some(refusal.message.as_ref()) == detail)
                .unwrap_or_else(Self::validation)
        } else {
            Self::unavailable()
        }
    }
}
impl From<sqlx::Error> for ToolError {
    fn from(_: sqlx::Error) -> Self {
        Self::unavailable()
    }
}

/// A tool call that a voice model made in a call. The browser posts it; its
/// fields join the audit envelope. Checks, execution and result are the same
/// as for a call of the text model.
pub struct CallOrigin {
    pub model: &'static str,
    pub session_id: Uuid,
    pub call_id: String,
}

/// Every operation first commits its intent. Even validation and access refusals
/// get a receipt. A failed receipt never returns a successful operation result.
pub async fn execute(context: &ToolContext, tool: AgentTool) -> ToolResult {
    execute_audited(context, tool, None).await
}

/// [`execute`] for a call of a voice model: the audit envelope also names the
/// model, the call session and the call ID.
pub async fn execute_for(
    context: &ToolContext,
    tool: AgentTool,
    origin: &CallOrigin,
) -> ToolResult {
    execute_audited(context, tool, Some(origin)).await
}

async fn execute_audited(
    context: &ToolContext,
    tool: AgentTool,
    origin: Option<&CallOrigin>,
) -> ToolResult {
    let provenance = tool.provenance();
    let mut envelope = match serde_json::to_value(&tool) {
        Ok(value) => value,
        Err(_) => return ToolResult::failure(ToolError::validation(), provenance),
    };
    if let Some(origin) = origin {
        envelope["model"] = json!(origin.model);
        envelope["session_id"] = json!(origin.session_id);
        envelope["call_id"] = json!(origin.call_id);
    }
    let handle = match audit::record_intent(
        &context.state.pools.read,
        IntentKind::ToolCall,
        context.actor(),
        envelope,
    )
    .await
    {
        Ok(handle) => handle,
        Err(_) => return ToolResult::failure(ToolError::audit(), provenance),
    };
    let result = match execute_inner(context, tool).await {
        Ok((provenance, content)) => ToolResult::success(provenance, content),
        Err(error) => ToolResult::failure(error, provenance),
    };
    let serialized = result.content.to_string();
    let receipt = json!({"ok": result.ok, "error_code": result.content.get("error_code"), "result_digest": hex_digest(serialized.as_bytes()),
        "provenance": result.provenance, "chars": serialized.chars().count()});
    if audit::record_receipt(&handle, receipt).await.is_err() {
        return ToolResult::failure(ToolError::audit(), result.provenance);
    }
    result
}
fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
async fn authorize(conn: &mut PgConnection, context: &ToolContext) -> Result<(), ToolError> {
    let allowed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM public.agent_conversations c JOIN public.users u ON u.id=c.user_id WHERE c.id=$1 AND c.user_id=$2 AND c.organization_id IS NOT DISTINCT FROM $3 AND u.organization_id IS NOT DISTINCT FROM $3 AND c.status='open')")
        .bind(context.conversation_id).bind(context.user_id).bind(context.organization_id).fetch_one(conn).await?;
    if !allowed {
        return Err(ToolError::context());
    }
    Ok(())
}
async fn execute_inner(
    context: &ToolContext,
    tool: AgentTool,
) -> Result<(ToolProvenance, Value), ToolError> {
    let now = crate::routes::prices::captured_now(&context.state)?;
    tool.validate(&context.state.policy, now)?;
    let owned = ToolContext {
        state: context.state.clone(),
        user_id: context.user_id,
        organization_id: context.organization_id,
        conversation_id: context.conversation_id,
    };
    crate::run_admitted(&context.state, move |conn| {
        Box::pin(async move { authorize(conn, &owned).await.map_err(as_api) })
    })
    .await?;
    match tool {
        AgentTool::ListMarkets(_) => market::list_markets(),
        AgentTool::GetMarketSlice(args) => market::get_market_slice(context, args, now).await,
        AgentTool::PlanVoyageFuel(args) => market::plan_voyage_fuel(context, args, now)
            .await
            .map_err(voyage_refusal),
        AgentTool::GetMyOrders(args) => {
            run_private(context, move |conn, scope| {
                Box::pin(account::get_my_orders(conn, scope, args, now))
            })
            .await
        }
        AgentTool::GetMyTrades(args) => {
            run_private(context, move |conn, scope| {
                Box::pin(account::get_my_trades(conn, scope, args, now))
            })
            .await
        }
        AgentTool::CreateDraft(args) => {
            drafts::check_minimum_lot(context, &args.market_product, &args.quantity_mt).await?;
            run_private(context, move |conn, scope| {
                Box::pin(drafts::create_draft(conn, scope, args, now))
            })
            .await
        }
        AgentTool::AskUser(args) => drafts::ask_user(args),
        AgentTool::FindOffers(args) => market::find_offers(context, args, now).await,
        AgentTool::CompareSlices(args) => market::compare_slices(context, args, now).await,
        AgentTool::GetMarketTrades(args) => tape::get_market_trades(context, args, now).await,
        AgentTool::ListMySupplyTemplates(args) => {
            run_private(context, move |conn, scope| {
                Box::pin(ladder::list_my_supply_templates(conn, scope, args))
            })
            .await
        }
        AgentTool::CreateDraftLadder(args) => {
            drafts::check_minimum_lot(context, &args.market_product, &args.quantity_mt).await?;
            run_private(context, move |conn, scope| {
                Box::pin(ladder::create_draft_ladder(conn, scope, args, now))
            })
            .await
        }
    }
}

/// A voyage failure that is not about the arguments does not ask for a retry.
fn voyage_refusal(error: ToolError) -> ToolError {
    if error.code == ToolError::VOYAGE_UNAVAILABLE.code {
        ToolError::VOYAGE_UNAVAILABLE
    } else {
        error
    }
}

/// The future of one private operation. It borrows the connection and the scope.
type PrivateFuture<'c> = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send + 'c>>;

/// Run one operation on the signed-in user's own data. The scope is checked again
/// on the same admitted connection that the operation then uses.
async fn run_private(
    context: &ToolContext,
    operation: impl for<'c> FnOnce(&'c mut PgConnection, &'c ToolContext) -> PrivateFuture<'c>
    + Send
    + 'static,
) -> Result<(ToolProvenance, Value), ToolError> {
    let state = context.state.clone();
    let actor = context.actor();
    let value = crate::run_admitted(&context.state, move |conn| {
        Box::pin(async move {
            let scope = ToolContext {
                state,
                user_id: actor.user_id.ok_or_else(ApiError::internal)?,
                organization_id: actor.organization_id,
                conversation_id: actor.conversation_id.ok_or_else(ApiError::internal)?,
            };
            // Check scope on the same connection used for the private read.
            authorize(conn, &scope).await.map_err(as_api)?;
            operation(conn, &scope).await.map_err(as_api)
        })
    })
    .await?;
    Ok((ToolProvenance::UserData, value))
}

/// Decimal text as its normalized value, such as "938" for "938.00", for the
/// comparison of two calls. Text that is not a decimal stays as it is: the
/// validation of the call refuses it.
pub(crate) fn normalized_decimal_text(text: &str) -> String {
    match Decimal::from_str_exact(text) {
        Ok(value) => value.normalize().to_string(),
        Err(_) => text.to_owned(),
    }
}

// Decimal arithmetic can reduce the scale to fit the result. Construct from
// checked mantissas instead: an unrepresentable USD amount must not be rounded.
pub(crate) fn exact_product(left: Decimal, right: Decimal) -> Option<Decimal> {
    let (left, right) = (left.normalize(), right.normalize());
    let mantissa = left.mantissa().checked_mul(right.mantissa())?;
    Decimal::try_from_i128_with_scale(mantissa, left.scale() + right.scale()).ok()
}

pub(crate) fn exact_sum(left: Decimal, right: Decimal) -> Option<Decimal> {
    let scale = left.scale().max(right.scale());
    let align = |value: Decimal| {
        value
            .mantissa()
            .checked_mul(10_i128.pow(scale - value.scale()))
    };
    let mantissa = align(left)?.checked_add(align(right)?)?;
    Decimal::try_from_i128_with_scale(mantissa, scale).ok()
}

fn as_api(error: ToolError) -> ApiError {
    ApiError {
        status: if error.code == "INVALID_ARGUMENTS" {
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        } else {
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        },
        detail: json!(error.message),
        retry_after: None,
        kind: crate::ApiErrorKind::Expected,
    }
}

/// The delivery point names of the catalog, joined with ", ".
pub fn delivery_point_names() -> &'static str {
    market::delivery_point_names()
}

/// The catalog as Gemini Live function declarations, with the JSON Schema of
/// each tool under `parametersJsonSchema`, without the `TEXT_ONLY_TOOLS`.
/// `create_draft` has no `source_message_seq`: in a call the backend sets it to
/// the turn's user row.
pub fn live_function_declarations() -> Value {
    let catalog = catalog();
    let entries = catalog.as_array().map(Vec::as_slice).unwrap_or_default();
    let declarations: Vec<Value> = entries
        .iter()
        .filter(|entry| !is_text_only(entry["name"].as_str().unwrap_or_default()))
        .map(live_declaration)
        .collect();
    Value::Array(declarations)
}

/// A tool of the text assistant that the voice call does not get.
pub fn is_text_only(tool: &str) -> bool {
    TEXT_ONLY_TOOLS.contains(&tool)
}

fn live_declaration(entry: &Value) -> Value {
    let mut schema = entry["input_schema"].clone();
    if let Some(fields) = schema.as_object_mut() {
        fields.remove("$schema");
    }
    if entry["name"] == "create_draft" {
        remove_property(&mut schema, "source_message_seq");
    }
    json!({
        "name": entry["name"],
        "description": entry["description"],
        "parametersJsonSchema": schema,
    })
}

fn remove_property(schema: &mut Value, name: &str) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.remove(name);
    }
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|field| field != name);
    }
}

/// Schemas are generated from the same argument types used by deserialization.
pub fn catalog() -> Value {
    fn entry<T: JsonSchema>(name: &str, description: &str) -> Value {
        json!({"name": name, "description": description, "input_schema": schemars::schema_for!(T)})
    }
    json!([
        entry::<ListMarketsArguments>(
            "list_markets",
            "List the supported products and delivery points."
        ),
        entry::<GetMarketSliceArguments>(
            "get_market_slice",
            concat!(
                "Read anonymous market and benchmark evidence for one slice: best bid and best ask, ",
                "bid and ask order counts, ",
                "bid and ask quantity (volume): bid_quantity_mt and ask_quantity_mt, and the benchmark. ",
                "best_real_bid_usd_per_mt and best_real_ask_usd_per_mt are the best bid and best ask ",
                "of real orders, null when there is none; only a real level is executable, ",
                "and in a MIXED slice the best bid and best ask can be demo. ",
                "Use bid_ask_spread_usd_per_mt for the spread between bid and ask at this place. ",
                "To compare a price with the market, give reference_price_usd ",
                "and use reference_vs_best_bid_usd_per_mt, reference_vs_best_ask_usd_per_mt ",
                "and reference_vs_benchmark_usd_per_mt; do not calculate differences."
            )
        ),
        entry::<PlanVoyageFuelArguments>(
            "plan_voyage_fuel",
            "Calculate indicative voyage fuel and compliance strategies."
        ),
        entry::<GetMyOrdersArguments>(
            "get_my_orders",
            "Read up to 50 orders owned by the signed-in user. Use remaining_value_usd for each order and total_remaining_value_usd for the total of priced open and partly filled orders; do not calculate these values."
        ),
        entry::<GetMyTradesArguments>(
            "get_my_trades",
            concat!(
                "Read the signed-in user's own trades, default 20 and maximum 50. ",
                "Use it for \"what did I trade last week\" with period last_week. ",
                "With period, read only trades confirmed in it: this_week starts on Monday 00:00 UTC, ",
                "last_week is the full week before it; period_start and period_end give the covered range ",
                "(null with no period). Use value_usd for each trade and total_value_usd for the total ",
                "over the returned rows (total_trade_count); do not calculate these values."
            )
        ),
        entry::<CreateDraftArguments>(
            "create_draft",
            "Save a draft from a user message without creating an order."
        ),
        entry::<AskUserArguments>(
            "ask_user",
            "Ask one short question with up to six short answer options."
        ),
        entry::<FindOffersArguments>(
            "find_offers",
            concat!(
                "Use it for \"cheapest\" or a search for offers across places. ",
                "Find open offers (asks) of the public order book for one product and window ",
                "at delivery_points, in a region, or at every delivery point of the product, ",
                "sorted by price then quantity. offer_count is the number of every matching offer; ",
                "offers holds at most limit of them and truncated is true when more exist. ",
                "Tell the user the searched_delivery_points; use cheapest for the cheapest offer; ",
                "do not calculate values."
            )
        ),
        entry::<CompareSlicesArguments>(
            "compare_slices",
            concat!(
                "Use it for a spread or a difference between two delivery points. ",
                "It needs two different delivery points. ",
                "For the spread between bid and ask at one place, use get_market_slice. ",
                "Compare one product and window at two delivery points. ",
                "Use difference_b_minus_a_usd_per_mt for each difference and missing for the absent prices; ",
                "do not calculate differences."
            )
        ),
        entry::<GetMarketTradesArguments>(
            "get_market_trades",
            concat!(
                "Use it for \"what has matched this week\" in the whole market; ",
                "for the user's own trades use get_my_trades. ",
                "Read matched trades of the whole market for this_week or last_7_days, newest first, ",
                "at most 50, without party names. Omit market_product or delivery_point to read all. ",
                "yours is true for a trade of the user's organization. ",
                "Use value_usd for each trade; use trade_count and by_product for the count and totals ",
                "of every matched trade in the period, also those not shown; do not calculate these values. ",
                "truncated is true when more trades exist than are shown."
            )
        ),
        entry::<ListMySupplyTemplatesArguments>(
            "list_my_supply_templates",
            concat!(
                "Use it before a supply (ASK) ladder. ",
                "List the user's own ask orders that have the full supplier data, newest first, at most 20, ",
                "optionally for one market_product; an order of each status can be a template. ",
                "Each template gives template_order_id, market_product, delivery_point, certification_scheme, ",
                "specification_standard, feedstock, origin, status and created_at; ",
                "template_count is the number of templates returned. ",
                "When a template has the status CANCELLED, tell the user that this order was withdrawn ",
                "and ask with ask_user before you use that template."
            )
        ),
        entry::<CreateDraftLadderArguments>(
            "create_draft_ladder",
            concat!(
                "Use it for drafts of one side, product, delivery point and quantity in a series of windows. ",
                "Save one draft for each month or quarter from first_window to last_window, at most 24, ",
                "in one call and without creating an order: all drafts are saved or none. ",
                "The price of the first draft is first_price_usd, and each next draft adds price_step_usd. ",
                "An ASK ladder needs a template_order_id from list_my_supply_templates. ",
                "draft_count is the number of saved drafts and price_step_usd is the step of the ladder; ",
                "rows give each draft_id, availability_window, limit_price_usd, quantity_mt and value_usd; ",
                "use total_quantity_mt and total_value_usd for the totals; do not calculate these values."
            )
        )
    ])
}

#[cfg(test)]
mod tests {
    use super::account::{order_values, trade_period_values, trade_values};
    use super::market::{add_best_real_levels, add_slice_differences};
    use super::*;
    /// A reply can state "8 products" only from a field: the length of a list is
    /// not evidence for the number check of a reply.
    #[test]
    fn list_markets_states_its_counts() {
        let (_, markets) = super::market::list_markets().expect("market list");
        let products = markets["products"].as_array().expect("products");
        let points = markets["delivery_points"]
            .as_array()
            .expect("delivery points");
        assert_eq!(markets["product_count"], json!(products.len()));
        assert_eq!(markets["delivery_point_count"], json!(points.len()));
    }
    #[test]
    fn trade_values_cover_only_returned_rows_and_survive_compaction() {
        let page = json!({"items":[
            {"quantity_mt":"200","price_per_mt_usd":"905"},
            {"quantity_mt":"0.03","price_per_mt_usd":"0.07"}
        ],"total":3,"limit":2,"skip":0});
        let page = trade_values(page).unwrap();
        for result in [&page, &summarize_content(&page, MAX_CONTENT_CHARS + 1)] {
            assert_eq!(result["items"][0]["value_usd"], "181000");
            assert_eq!(result["items"][1]["value_usd"], "0.0021");
            assert_eq!(result["total_value_usd"], "181000.0021");
            assert_eq!(result["total_trade_count"], 2);
            assert_eq!(result["total"], 3);
        }
    }
    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("RFC3339 test time")
            .with_timezone(&Utc)
    }
    fn assert_bounds(period: TradePeriod, now: &str, start: &str, end: &str) {
        let bounds = period.bounds(utc(now));
        assert_eq!(bounds.start, utc(start), "{period:?} start at {now}");
        assert_eq!(bounds.end, utc(end), "{period:?} end at {now}");
    }
    #[test]
    fn trade_periods_start_on_monday_utc_and_end_on_whole_seconds() {
        // 2026-12-02 is a Wednesday; its week starts on Monday 2026-11-30.
        let wednesday = "2026-12-02T15:30:45.750Z";
        let now = "2026-12-02T15:30:45Z";
        assert_bounds(
            TradePeriod::ThisWeek,
            wednesday,
            "2026-11-30T00:00:00Z",
            now,
        );
        let this_monday = "2026-11-30T00:00:00Z";
        assert_bounds(
            TradePeriod::LastWeek,
            wednesday,
            "2026-11-23T00:00:00Z",
            this_monday,
        );
        assert_bounds(
            TradePeriod::Last7Days,
            wednesday,
            "2026-11-25T15:30:45Z",
            now,
        );
        assert_bounds(
            TradePeriod::Last30Days,
            wednesday,
            "2026-11-02T15:30:45Z",
            now,
        );
        // A Sunday still belongs to the week that started on the Monday before it.
        let sunday = "2026-12-06T23:59:59Z";
        assert_bounds(TradePeriod::ThisWeek, sunday, this_monday, sunday);
        // At Monday 00:00 the new week starts and last week is the full week before it.
        let monday = "2026-12-07T00:00:00Z";
        assert_bounds(TradePeriod::ThisWeek, monday, monday, monday);
        assert_bounds(TradePeriod::LastWeek, monday, this_monday, monday);
    }
    #[test]
    fn trade_of_twelve_days_ago_is_not_in_last_week_when_before_last_monday() {
        let now = utc("2026-12-02T15:30:45Z");
        let twelve_days_ago = now - chrono::Duration::days(12);
        let last_week = TradePeriod::LastWeek.bounds(now);
        assert_eq!(last_week.start, utc("2026-11-23T00:00:00Z"));
        assert!(twelve_days_ago < last_week.start);
        let page = json!({"items":[], "total":0, "skip":0, "limit":20});
        let content = trade_period_values(page, Some(last_week)).unwrap();
        assert_eq!(content["period_start"], "2026-11-23T00:00:00Z");
        assert_eq!(content["period_end"], "2026-11-30T00:00:00Z");
        let compacted = summarize_content(&content, MAX_CONTENT_CHARS + 1);
        assert_eq!(compacted["period_start"], "2026-11-23T00:00:00Z");
        assert_eq!(compacted["period_end"], "2026-11-30T00:00:00Z");
        let page = json!({"items":[], "total":0, "skip":0, "limit":20});
        let content = trade_period_values(page, None).unwrap();
        assert!(content["period_start"].is_null());
        assert!(content["period_end"].is_null());
    }
    #[test]
    fn remaining_values_use_exact_decimal_text_and_skip_unpriced_rows() {
        let row = |quantity, price: Value| json!({"status":"OPEN","remaining_quantity_mt":quantity,"price_per_mt_usd":price});
        let orders =
            order_values(json!([row("0.03", json!("0.07")), row("1", Value::Null)])).unwrap();
        assert_eq!(orders["items"][0]["remaining_value_usd"], "0.0021");
        assert!(orders["items"][1]["remaining_value_usd"].is_null());
        assert_eq!(orders["total_remaining_value_usd"], "0.0021");
        assert_eq!(orders["total_order_count"], 1);
        assert!(
            order_values(json!([row(
                "0.00000000000000000001",
                json!("0.00000000000000000001")
            )]))
            .is_err()
        );
    }
    /// The voice model gets the text catalog without the text-only tools and
    /// nothing else: no confirm tool, and no `source_message_seq`, which the
    /// backend sets for a call.
    #[test]
    fn live_declarations_are_the_catalog_without_the_source_message() {
        let declarations = live_function_declarations();
        let declarations = declarations.as_array().expect("declaration array");
        let catalog = catalog();
        let catalog = catalog.as_array().expect("catalog array");
        let voice_entries: Vec<&Value> = catalog
            .iter()
            .filter(|entry| !TEXT_ONLY_TOOLS.contains(&entry["name"].as_str().unwrap_or_default()))
            .collect();
        assert_eq!(voice_entries.len(), catalog.len() - TEXT_ONLY_TOOLS.len());
        assert_eq!(declarations.len(), voice_entries.len());
        for name in TEXT_ONLY_TOOLS {
            assert!(
                declarations
                    .iter()
                    .all(|declaration| declaration["name"] != name)
            );
        }
        for (declaration, entry) in declarations.iter().zip(voice_entries) {
            assert_eq!(declaration["name"], entry["name"]);
            assert_eq!(declaration["description"], entry["description"]);
            let schema = &declaration["parametersJsonSchema"];
            assert!(schema.is_object(), "{declaration}");
            assert!(schema.get("$schema").is_none(), "{declaration}");
        }
        let draft = declarations
            .iter()
            .find(|declaration| declaration["name"] == "create_draft")
            .expect("create_draft declaration");
        let schema = &draft["parametersJsonSchema"];
        assert!(schema["properties"].get("source_message_seq").is_none());
        let required = schema["required"].as_array().expect("required fields");
        assert!(!required.contains(&json!("source_message_seq")));
        assert!(required.contains(&json!("quantity_mt")));
        let ask = declarations
            .iter()
            .find(|declaration| declaration["name"] == "ask_user")
            .expect("ask_user declaration");
        let ask_entry = catalog
            .iter()
            .find(|entry| entry["name"] == "ask_user")
            .expect("ask_user entry");
        assert_eq!(
            ask["parametersJsonSchema"]["properties"],
            ask_entry["input_schema"]["properties"]
        );
    }

    /// The steps of a ladder: each window in sequence and each price from the first
    /// price and the step, with exact values and totals. 2028-Q1 to 2031-Q3 is 15
    /// quarters from 1000 to 2400 USD.
    #[test]
    fn ladder_steps_are_exact_decimals() {
        let policy: MarketPolicy = serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .expect("market policy");
        let now = DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z")
            .expect("test time")
            .with_timezone(&Utc);
        let arguments = |first: &str, last: &str, price: &str, step: &str, quantity: &str| {
            let value = json!({"side":"BID","market_product":policy.products[0].code,
                "delivery_point":policy.points[0].name,"first_window":first,"last_window":last,
                "first_price_usd":price,"price_step_usd":step,"quantity_mt":quantity,
                "source_message_seq":1});
            serde_json::from_value::<CreateDraftLadderArguments>(value).expect("ladder arguments")
        };
        let quarters = arguments("2028-Q1", "2031-Q3", "1000", "100", "500");
        let plan = quarters.plan(&policy, now).expect("ladder plan");
        assert_eq!(plan.rows.len(), 15);
        let first = &plan.rows[0];
        assert_eq!(
            (first.window.as_str(), first.price.to_string()),
            ("2028-Q1", "1000".to_owned())
        );
        let last = &plan.rows[14];
        assert_eq!(
            (last.window.as_str(), last.price.to_string()),
            ("2031-Q3", "2400".to_owned())
        );
        assert_eq!(plan.rows[4].window, "2029-Q1");
        assert_eq!(last.value.to_string(), "1200000");
        assert_eq!(plan.total_quantity.normalize().to_string(), "7500");
        assert_eq!(plan.total_value.to_string(), "12750000");
        assert_eq!(plan.template, None);
        let months = arguments("2027-11", "2028-02", "0.1", "0.2", "0.3");
        let plan = months.plan(&policy, now).expect("ladder plan");
        let windows: Vec<&str> = plan.rows.iter().map(|row| row.window.as_str()).collect();
        assert_eq!(windows, ["2027-11", "2027-12", "2028-01", "2028-02"]);
        let prices: Vec<String> = plan.rows.iter().map(|row| row.price.to_string()).collect();
        assert_eq!(prices, ["0.1", "0.3", "0.5", "0.7"]);
        assert_eq!(plan.rows[3].value.normalize().to_string(), "0.21");
        assert_eq!(plan.total_quantity.normalize().to_string(), "1.2");
        assert_eq!(plan.total_value.to_string(), "0.48");
        let falling = arguments("2028-Q1", "2028-Q3", "1000", "-0.5", "10");
        let plan = falling.plan(&policy, now).expect("ladder plan");
        let prices: Vec<String> = plan.rows.iter().map(|row| row.price.to_string()).collect();
        assert_eq!(prices, ["1000", "999.5", "999"]);
    }

    #[test]
    fn content_cap_retains_complete_json_and_counts_serialized_characters() {
        for content in [
            json!({"text": "é".repeat(12_000)}),
            json!({"text": "\\".repeat(6_000)}),
        ] {
            let original_chars = content.to_string().chars().count();
            let result = ToolResult::success(ToolProvenance::UserData, content);
            assert!(result.truncated);
            assert!(result.content.to_string().chars().count() <= MAX_CONTENT_CHARS);
            assert_eq!(result.content["original_chars"], original_chars);
            assert!(result.content["summary"].is_string());
        }
        let result = ToolResult::success(
            ToolProvenance::Calculated,
            json!("x".repeat(MAX_CONTENT_CHARS - 2)),
        );
        assert!(!result.truncated);
        let items: Vec<_> = (0..50).map(|index| json!({"id":index,"quantity_mt":"10.123456789","private_terms":"x".repeat(1000)})).collect();
        let summarized = ToolResult::success(ToolProvenance::UserData, json!(items));
        assert!(summarized.truncated);
        assert_eq!(summarized.content["shown_count"], 50);
        assert_eq!(
            summarized.content["items"][0]["quantity_mt"],
            "10.123456789"
        );
        assert!(
            summarized.content["items"][0]
                .get("private_terms")
                .is_none()
        );
        assert!(summarized.content.to_string().chars().count() <= MAX_CONTENT_CHARS);
        assert_eq!(
            result.content.to_string().chars().count(),
            MAX_CONTENT_CHARS
        );
    }

    /// Persona round nine (N1): the slice of Haiku email, turn 4, and the broker's
    /// price of 1098. The model stated 4, 3.50 and 13; the ask difference is -4.5.
    #[test]
    fn slice_differences_are_exact_and_null_when_a_price_is_absent() {
        let mut slice = json!({
            "best_bid_usd_per_mt": "1085.00",
            "best_ask_usd_per_mt": "1102.50",
            "benchmark_usd_per_mt": "1094.00"
        });
        add_slice_differences(&mut slice, Some(Decimal::new(1098, 0))).unwrap();
        assert_eq!(slice["bid_ask_spread_usd_per_mt"], "17.5");
        assert_eq!(slice["reference_price_usd"], "1098");
        assert_eq!(slice["reference_vs_best_bid_usd_per_mt"], "13");
        assert_eq!(slice["reference_vs_best_ask_usd_per_mt"], "-4.5");
        assert_eq!(slice["reference_vs_benchmark_usd_per_mt"], "4");
        let mut one_side = json!({
            "best_bid_usd_per_mt": null,
            "best_ask_usd_per_mt": "750",
            "benchmark_usd_per_mt": null
        });
        add_slice_differences(&mut one_side, Some(Decimal::new(7605, 1))).unwrap();
        assert!(one_side["bid_ask_spread_usd_per_mt"].is_null());
        assert_eq!(one_side["reference_price_usd"], "760.5");
        assert!(one_side["reference_vs_best_bid_usd_per_mt"].is_null());
        assert_eq!(one_side["reference_vs_best_ask_usd_per_mt"], "10.5");
        assert!(one_side["reference_vs_benchmark_usd_per_mt"].is_null());
        let mut no_reference = one_side.clone();
        add_slice_differences(&mut no_reference, None).unwrap();
        assert!(no_reference["reference_price_usd"].is_null());
        assert!(no_reference["reference_vs_best_ask_usd_per_mt"].is_null());
    }

    /// Decimal text compares by value. Text that is not an exact decimal stays as it
    /// is, with no panic: the validation of the call refuses it.
    #[test]
    fn normalized_decimal_text_keeps_text_that_is_not_an_exact_decimal() {
        let normalized = [
            ("938.00", "938"),
            ("0938.50", "938.5"),
            ("-5.0", "-5"),
            ("0.000", "0"),
        ];
        for (text, expected) in normalized {
            assert_eq!(normalized_decimal_text(text), expected, "{text}");
        }
        let too_many_digits = "1".repeat(40);
        let unchanged = [
            "1e3",
            "938,00",
            "not a price",
            "",
            " 938",
            too_many_digits.as_str(),
        ];
        for text in unchanged {
            assert_eq!(normalized_decimal_text(text), text, "{text}");
        }
    }

    /// In a MIXED slice the best ask 938.00 is a demo order. The best real ask is 944.00.
    #[test]
    fn best_real_levels_leave_out_demo_orders() {
        let order = |side: &str, price: &str, provenance: &str| {
            let mut order = json!({"side": side, "price": price, "quantity": "200"});
            order["provenance"] = json!(provenance);
            order
        };
        let orders = [
            order("ASK", "938.00", "DEMO"),
            order("ASK", "950.00", "REAL"),
            order("ASK", "944.00", "REAL"),
            order("BID", "910.00", "DEMO"),
            order("BID", "890.00", "REAL"),
            order("BID", "905.00", "REAL"),
        ];
        let mut mixed = json!({
            "best_bid_usd_per_mt": "910.00",
            "best_ask_usd_per_mt": "938.00",
            "demo_status": "MIXED"
        });
        add_best_real_levels(&mut mixed, &orders).unwrap();
        assert_eq!(mixed["best_real_ask_usd_per_mt"], "944.00");
        assert_eq!(mixed["best_real_bid_usd_per_mt"], "905.00");
        let mut demo_only = json!({"demo_status": "DEMO_ONLY"});
        let demo_orders = [orders[0].clone(), orders[3].clone()];
        add_best_real_levels(&mut demo_only, &demo_orders).unwrap();
        for field in ["best_real_bid_usd_per_mt", "best_real_ask_usd_per_mt"] {
            assert!(demo_only.get(field).is_some_and(Value::is_null), "{field}");
        }
    }

    /// Persona round nine (N9): after "temporarily unavailable" the model told the
    /// buyer to try again.
    #[test]
    fn voyage_failures_do_not_ask_for_a_retry() {
        let refusal = voyage_refusal(ToolError::unavailable());
        assert_eq!(refusal.code, "UNAVAILABLE");
        assert!(
            refusal
                .message
                .contains("do not tell the buyer to try again")
        );
        // Persona round ten: a later question card offered to try voyage planning again.
        assert!(
            refusal
                .message
                .contains("do not offer voyage fuel planning as an ask_user option")
        );
        assert!(!refusal.message.contains("temporarily"));
        let invalid = voyage_refusal(ToolError::validation());
        assert_eq!(invalid.code, "INVALID_ARGUMENTS");
        assert_eq!(invalid.message, ToolError::validation().message);
    }
}
