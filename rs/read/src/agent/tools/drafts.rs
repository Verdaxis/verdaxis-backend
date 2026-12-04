//! Draft tools: save a draft from a user message, and ask the user a question.
//! A draft is never an order; nothing here enters the order write path.
use super::market::{delivery_point_schema, market_product_schema, market_window};
use super::{ToolContext, ToolError, ToolProvenance};
use crate::MarketPolicy;
use crate::agent::audit::{self, AuditEvent, AuditKind};
use crate::market::windows::normalize_window;
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use rmcp::schemars::{self, JsonSchema};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, Postgres, Transaction};
use uuid::Uuid;

pub(super) const MAX_DRAFT_AMOUNT: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum DraftSide {
    Bid,
    Ask,
}
impl DraftSide {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Bid => "BID",
            Self::Ask => "ASK",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateDraftArguments {
    pub side: DraftSide,
    #[schemars(schema_with = "market_product_schema")]
    pub market_product: String,
    #[schemars(schema_with = "delivery_point_schema")]
    pub delivery_point: String,
    /// Use exactly SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL (for example 2026-12 or 2027-Q1). “Prompt”, “spot” and “now” mean SPOT. Convert month names and “next month” using the current date.
    pub availability_window: String,
    /// Exact decimal text that the buyer gave: at least the product minimum lot, at most 100000 metric tonnes.
    pub quantity_mt: String,
    /// Optional exact decimal text, greater than zero and at most 100000 USD.
    pub limit_price_usd: Option<String>,
    /// RFC3339 timestamp, in the future and at most 90 days from execution.
    pub expires_at: Option<String>,
    #[schemars(range(min = 1))]
    pub source_message_seq: i32,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AskUserArguments {
    #[schemars(length(min = 1, max = 500))]
    pub question: String,
    #[schemars(schema_with = "options_schema")]
    pub options: Option<Vec<String>>,
}

impl AskUserArguments {
    pub(super) fn validate(&self) -> Result<(), ToolError> {
        let question_out_of_range = !(1..=500).contains(&self.question.chars().count());
        let options_out_of_range = self.options.as_ref().is_some_and(|options| {
            options.len() > 6
                || options
                    .iter()
                    .any(|option| !(1..=80).contains(&option.chars().count()))
        });
        if question_out_of_range || options_out_of_range {
            return Err(ToolError::invalid(
                "Use a question of 1 to 500 characters and at most six options of 1 to 80 characters each.",
            ));
        }
        Ok(())
    }
}

pub(super) fn ask_user(args: AskUserArguments) -> Result<(ToolProvenance, Value), ToolError> {
    Ok((
        ToolProvenance::Calculated,
        json!({"question": args.question, "options": args.options}),
    ))
}

/// The refusals of one draft amount: invalid text, and a value above the limit.
/// The second states the limit, so the model can tell it to the buyer.
pub(super) struct AmountRefusals {
    pub(super) invalid: ToolError,
    pub(super) above_limit: ToolError,
}
pub(super) const QUANTITY_REFUSALS: AmountRefusals = AmountRefusals {
    invalid: ToolError::QUANTITY,
    above_limit: ToolError::QUANTITY_ABOVE_LIMIT,
};
pub(super) const PRICE_REFUSALS: AmountRefusals = AmountRefusals {
    invalid: ToolError::PRICE,
    above_limit: ToolError::PRICE_ABOVE_LIMIT,
};

pub(super) fn amount(text: &str, refusals: &AmountRefusals) -> Result<Decimal, ToolError> {
    // from_str_exact refuses values that would lose precision in NUMERIC binding.
    let value = Decimal::from_str_exact(text).map_err(|_| refusals.invalid.clone())?;
    if value <= Decimal::ZERO {
        return Err(refusals.invalid.clone());
    }
    if value > MAX_DRAFT_AMOUNT {
        return Err(refusals.above_limit.clone());
    }
    Ok(value.normalize())
}
impl CreateDraftArguments {
    /// These arguments in the form of their canonical draft terms, for the
    /// comparison of two calls: the decimals by value, the canonical window and the
    /// expiry in UTC. A value that does not parse stays as it is: the validation of
    /// the call refuses it.
    pub(super) fn comparable(&self, today: NaiveDate) -> Self {
        let window = &self.availability_window;
        Self {
            availability_window: normalize_window(window, today).unwrap_or_else(|_| window.clone()),
            quantity_mt: super::normalized_decimal_text(&self.quantity_mt),
            limit_price_usd: self
                .limit_price_usd
                .as_deref()
                .map(super::normalized_decimal_text),
            expires_at: self.expires_at.as_deref().map(comparable_expiry),
            ..self.clone()
        }
    }
    pub(super) fn validate(
        &self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<(), ToolError> {
        self.canonical_terms(policy, now)?;
        Ok(())
    }
    /// Stable digest input: all eight draft argument fields, decimal strings
    /// normalized exactly, canonical window and optional UTC microsecond expiry.
    pub fn canonical_terms(
        &self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<Value, ToolError> {
        let window = market_window(
            policy,
            &self.market_product,
            &self.delivery_point,
            &self.availability_window,
            now,
        )?;
        if self.source_message_seq <= 0 {
            return Err(ToolError::SOURCE);
        }
        let quantity = amount(&self.quantity_mt, &QUANTITY_REFUSALS)?;
        let price = self
            .limit_price_usd
            .as_deref()
            .map(|text| amount(text, &PRICE_REFUSALS))
            .transpose()?;
        let expires = self
            .expires_at
            .as_deref()
            .map(|text| {
                let parsed = DateTime::parse_from_rfc3339(text)
                    .map_err(|_| ToolError::EXPIRY)?
                    .with_timezone(&Utc);
                let at = DateTime::from_timestamp_micros(parsed.timestamp_micros())
                    .ok_or(ToolError::EXPIRY)?;
                if parsed > now + Duration::days(90) || at <= now {
                    return Err(ToolError::EXPIRY);
                }
                Ok(at.to_rfc3339_opts(SecondsFormat::Micros, true))
            })
            .transpose()?;
        Ok(
            json!({"side": self.side, "market_product": self.market_product, "delivery_point": self.delivery_point,
            "availability_window": window, "quantity_mt": quantity.to_string(), "limit_price_usd": price.map(|value| value.to_string()),
            "expires_at": expires, "source_message_seq": self.source_message_seq}),
        )
    }
}

/// An RFC 3339 expiry as UTC text to the microsecond, as the draft terms store it.
fn comparable_expiry(text: &str) -> String {
    DateTime::parse_from_rfc3339(text)
        .map(|at| {
            at.with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Micros, true)
        })
        .unwrap_or_else(|_| text.to_owned())
}

/// Refuse a quantity below the minimum lot of the product. The minimum is read
/// where the order command reads it, so a draft can later become an order.
pub(super) async fn check_minimum_lot(
    context: &ToolContext,
    market_product: &str,
    quantity_mt: &str,
) -> Result<(), ToolError> {
    let product = context
        .state
        .policy
        .products
        .iter()
        .find(|product| product.code == market_product)
        .ok_or(ToolError::PRODUCT)?;
    let product_id = product.id;
    let minimum = crate::run_admitted(&context.state, move |conn| {
        Box::pin(async move {
            crate::market_create::product_minimum_lot(conn, product_id)
                .await
                .map_err(|_| crate::ApiError::database())
        })
    })
    .await?;
    let minimum = minimum.ok_or_else(ToolError::unavailable)?;
    let quantity = amount(quantity_mt, &QUANTITY_REFUSALS)?;
    if quantity < minimum {
        return Err(ToolError::below_minimum_lot(minimum));
    }
    Ok(())
}

/// Open the write transaction of a draft and check its context: the account is
/// locked before the conversation, then both current facts are checked. A
/// concurrent departure or close must finish before the draft is admitted, or
/// wait until this transaction (including the audit append) commits. Returns the
/// transaction and the text of the source message.
pub(super) async fn begin_draft_write<'c>(
    conn: &'c mut PgConnection,
    context: &ToolContext,
    source_message_seq: i32,
) -> Result<(Transaction<'c, Postgres>, String), ToolError> {
    let mut tx = conn
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
        .await?;
    let user_organization: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT organization_id FROM public.users WHERE id=$1 FOR SHARE")
            .bind(context.user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if user_organization != Some(context.organization_id) {
        return Err(ToolError::context());
    }
    let conversation: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM public.agent_conversations WHERE id=$1 AND user_id=$2 AND organization_id IS NOT DISTINCT FROM $3 AND status='open' FOR SHARE",
    ).bind(context.conversation_id).bind(context.user_id).bind(context.organization_id)
        .fetch_optional(&mut *tx).await?;
    if conversation.is_none() {
        return Err(ToolError::context());
    }
    let source: Option<Value> = sqlx::query_scalar("SELECT content FROM public.agent_messages WHERE conversation_id=$1 AND seq=$2 AND role='user'")
        .bind(context.conversation_id).bind(source_message_seq).fetch_optional(&mut *tx).await?;
    let source = source.ok_or(ToolError::SOURCE)?;
    // Messages may contain a JSON string or a structured user content value.
    // Store the exact text for strings, and compact JSON for structured content.
    let source_text = match source {
        Value::String(text) => text,
        other => other.to_string(),
    };
    Ok((tx, source_text))
}

pub(super) async fn create_draft(
    conn: &mut PgConnection,
    context: &ToolContext,
    args: CreateDraftArguments,
    now: DateTime<Utc>,
) -> Result<Value, ToolError> {
    let terms = args.canonical_terms(&context.state.policy, now)?;
    let digest = crate::market::terms::digest_terms(&terms).map_err(|_| ToolError::validation())?;
    let (mut tx, source_text) = begin_draft_write(conn, context, args.source_message_seq).await?;
    let id = Uuid::new_v4();
    let quantity = amount(&args.quantity_mt, &QUANTITY_REFUSALS)?;
    let price = args
        .limit_price_usd
        .as_deref()
        .map(|text| amount(text, &PRICE_REFUSALS))
        .transpose()?;
    let expiry = terms["expires_at"]
        .as_str()
        .map(|text| DateTime::parse_from_rfc3339(text).map(|at| at.with_timezone(&Utc)))
        .transpose()
        .map_err(|_| ToolError::validation())?;
    sqlx::query("INSERT INTO public.order_drafts(id,conversation_id,user_id,side,market_product,delivery_point,availability_window,quantity_mt,limit_price_usd,expires_at,terms_digest,source_text,status) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,'draft')")
        .bind(id).bind(context.conversation_id).bind(context.user_id).bind(args.side.as_str()).bind(&args.market_product).bind(&args.delivery_point).bind(terms["availability_window"].as_str().ok_or_else(ToolError::validation)?).bind(quantity).bind(price).bind(expiry).bind(&digest).bind(source_text).execute(&mut *tx).await?;
    audit::append_in(&mut tx, AuditEvent { kind: AuditKind::DraftCreated, actor: context.actor(), payload: json!({"draft_id": id, "terms_digest": digest, "source_message_seq": args.source_message_seq}) }).await.map_err(|_| ToolError::audit())?;
    tx.commit().await?;
    Ok(json!({"id": id, "status": "draft", "terms": terms, "terms_digest": digest}))
}

fn options_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"anyOf": [
        {"type": "array", "maxItems": 6, "items": {"type": "string", "minLength": 1, "maxLength": 80}},
        {"type": "null"}
    ]})
}
