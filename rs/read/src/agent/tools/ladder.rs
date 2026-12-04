//! Supply templates and draft ladders.
//!
//! A draft ladder is a series of drafts of one side, product, delivery point and
//! quantity: one draft for each window from the first window to the last, with a
//! price that changes by one step from each window to the next. The tool, not
//! the model, calculates the windows and the prices, with exact decimals. One
//! call saves all drafts in one transaction with one `ladder_id`, or none.
//!
//! A supply template is an ask order that the caller owns and that has the full
//! supplier data. An ASK ladder names one; confirm copies the supplier data from
//! it. An order without an owner (such as a generated demo order, which the demo
//! prune can delete) is never a template. A draft is never an order.
use super::drafts::{
    AmountRefusals, CreateDraftArguments, DraftSide, MAX_DRAFT_AMOUNT, QUANTITY_REFUSALS, amount,
    begin_draft_write,
};
use super::market::{delivery_point_schema, market_product_schema};
use super::{ToolContext, ToolError, exact_product, exact_sum};
use crate::MarketPolicy;
use crate::agent::audit::{self, AuditEvent, AuditKind};
use crate::market::windows::normalize_window;
use chrono::{DateTime, NaiveDate, Utc};
use rmcp::schemars::{self, JsonSchema};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Row, Transaction};
use uuid::Uuid;

/// The most drafts of one ladder.
const MAX_LADDER_STEPS: i64 = 24;
/// The most templates that one list returns.
const MAX_TEMPLATES: i64 = 20;

const LADDER_WINDOWS: ToolError = ToolError::invalid(
    "Use first_window and last_window of the same kind: both YYYY-MM or both YYYY-Qn, \
     and the last window not before the first.",
);
const LADDER_STEPS: ToolError = ToolError::invalid("Use at most 24 steps in one ladder.");
const FIRST_PRICE_REFUSALS: AmountRefusals = AmountRefusals {
    invalid: ToolError::invalid(
        "Use exact decimal text greater than zero and at most 100000 for first_price_usd.",
    ),
    above_limit: ToolError::invalid(
        "first_price_usd is above the limit: a draft price is at most 100000 USD per metric tonne. \
         Ask the user for a price of at most 100000 USD per metric tonne.",
    ),
};
const PRICE_STEP: ToolError =
    ToolError::invalid("Use exact decimal text for price_step_usd, such as 100, 0 or -25.");
const STEP_PRICE_OUT_OF_RANGE: ToolError = ToolError::invalid(
    "With this first_price_usd and price_step_usd, a step price is zero or less, or above 100000 USD. \
     Each step price must be greater than zero and at most 100000 USD per metric tonne; \
     ask the user for a first price and a step that keep each price in that range.",
);
const TEMPLATE_FIRST: ToolError =
    ToolError::invalid("Choose a supply template first: call list_my_supply_templates.");
pub(super) const UNKNOWN_TEMPLATE: ToolError = ToolError::invalid(
    "Use a template_order_id from list_my_supply_templates for this market_product.",
);
const BID_TEMPLATE: ToolError = ToolError::invalid("Use template_order_id only for an ASK ladder.");

/// The filter of the templates of `o`: an ASK order of the organization `$1`
/// that the user `$2` owns and that has the full supplier data. The owner rule
/// is the rule of the agent's order reads. An order without an owner, such as a
/// generated demo order that the demo prune can delete, never matches.
macro_rules! owned_template_filter {
    () => {
        "o.organization_id=$1 AND o.owner_user_id=$2 AND o.side::text='ASK' \
         AND o.certification_declared IS TRUE AND o.msds_available IS TRUE \
         AND btrim(coalesce(o.certification_scheme,''))<>'' \
         AND btrim(coalesce(o.specification_standard,''))<>'' \
         AND btrim(coalesce(o.feedstock,''))<>'' AND btrim(coalesce(o.origin,''))<>'' \
         AND o.carbon_intensity_gco2_mj IS NOT NULL"
    };
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListMySupplyTemplatesArguments {
    /// Optional market_product code from list_markets; omit it to list the templates of every product.
    pub market_product: Option<String>,
}

impl ListMySupplyTemplatesArguments {
    pub(super) fn validate(&self, policy: &MarketPolicy) -> Result<(), ToolError> {
        if let Some(code) = &self.market_product {
            product_id(policy, code)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateDraftLadderArguments {
    pub side: DraftSide,
    #[schemars(schema_with = "market_product_schema")]
    pub market_product: String,
    #[schemars(schema_with = "delivery_point_schema")]
    pub delivery_point: String,
    /// The window of the first draft: YYYY-MM or YYYY-Qn (for example 2028-Q1).
    pub first_window: String,
    /// The window of the last draft, of the same kind as first_window and not before it. At most 24 windows in all.
    pub last_window: String,
    /// Exact decimal text: the limit price of the first draft, greater than zero and at most 100000 USD.
    pub first_price_usd: String,
    /// Exact decimal text added to the price at each next window; it can be negative or zero.
    pub price_step_usd: String,
    /// Exact decimal text that the user gave for each draft: at least the minimum lot, at most 100000 metric tonnes.
    pub quantity_mt: String,
    /// For an ASK ladder: a template_order_id from list_my_supply_templates of this market_product; omit it for a BID.
    pub template_order_id: Option<String>,
    #[schemars(range(min = 1))]
    pub source_message_seq: i32,
}

/// One draft of a ladder, as the tool calculated it.
#[derive(Debug, PartialEq)]
pub(crate) struct LadderRow {
    pub window: String,
    pub price: Decimal,
    pub value: Decimal,
}

/// The drafts of a ladder and their totals, all exact.
#[derive(Debug)]
pub(crate) struct LadderPlan {
    pub rows: Vec<LadderRow>,
    pub quantity: Decimal,
    pub total_quantity: Decimal,
    pub total_value: Decimal,
    pub template: Option<Uuid>,
}

impl CreateDraftLadderArguments {
    /// These arguments for the comparison of two calls: the decimals by value, the
    /// canonical windows and the template id in its canonical form. The step of a
    /// ladder of one window is ignored. A value that does not parse stays as it is:
    /// the validation of the call refuses it.
    pub(super) fn comparable(&self, today: NaiveDate) -> Self {
        let window = |text: &String| normalize_window(text, today).unwrap_or_else(|_| text.clone());
        let template = |text: &String| {
            Uuid::parse_str(text)
                .map(|id| id.to_string())
                .unwrap_or_else(|_| text.clone())
        };
        let first_window = window(&self.first_window);
        let last_window = window(&self.last_window);
        let step_is_decimal = Decimal::from_str_exact(&self.price_step_usd).is_ok();
        // A ladder of one step has only the first price, so its step changes no draft.
        let one_step = first_window == last_window && step_is_decimal;
        let price_step_usd = if one_step {
            "0".to_owned()
        } else {
            super::normalized_decimal_text(&self.price_step_usd)
        };
        Self {
            first_window,
            last_window,
            first_price_usd: super::normalized_decimal_text(&self.first_price_usd),
            price_step_usd,
            quantity_mt: super::normalized_decimal_text(&self.quantity_mt),
            template_order_id: self.template_order_id.as_ref().map(template),
            ..self.clone()
        }
    }

    pub(super) fn validate(
        &self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<(), ToolError> {
        self.plan(policy, now)?;
        Ok(())
    }

    /// The drafts of this ladder with their windows, prices, values and totals.
    pub(crate) fn plan(
        &self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<LadderPlan, ToolError> {
        let windows = self.windows(policy, now)?;
        if self.source_message_seq <= 0 {
            return Err(ToolError::SOURCE);
        }
        let quantity = amount(&self.quantity_mt, &QUANTITY_REFUSALS)?;
        let first_price = amount(&self.first_price_usd, &FIRST_PRICE_REFUSALS)?;
        let step = Decimal::from_str_exact(&self.price_step_usd).map_err(|_| PRICE_STEP)?;
        let template = self.template()?;
        let mut rows = Vec::with_capacity(windows.len());
        for (index, window) in windows.into_iter().enumerate() {
            let price = step_price(first_price, step, index)?;
            let value = exact_product(price, quantity).ok_or_else(ToolError::validation)?;
            rows.push(LadderRow {
                window,
                price,
                value,
            });
        }
        let count = Decimal::from(rows.len());
        let total_quantity = exact_product(quantity, count).ok_or_else(ToolError::validation)?;
        let total_value = rows
            .iter()
            .try_fold(Decimal::ZERO, |total, row| exact_sum(total, row.value))
            .ok_or_else(ToolError::validation)?;
        Ok(LadderPlan {
            rows,
            quantity,
            total_quantity,
            total_value: total_value.normalize(),
            template,
        })
    }

    /// Each window from the first to the last, in sequence.
    fn windows(&self, policy: &MarketPolicy, now: DateTime<Utc>) -> Result<Vec<String>, ToolError> {
        product_id(policy, &self.market_product)?;
        if !policy
            .points
            .iter()
            .any(|point| point.name == self.delivery_point)
        {
            return Err(ToolError::POINT);
        }
        let first = LadderWindow::read(&self.first_window, now)?;
        let last = LadderWindow::read(&self.last_window, now)?;
        if first.kind != last.kind || last.ordinal < first.ordinal {
            return Err(LADDER_WINDOWS);
        }
        let steps = last.ordinal - first.ordinal + 1;
        if steps > MAX_LADDER_STEPS {
            return Err(LADDER_STEPS);
        }
        let windows = (first.ordinal..=last.ordinal)
            .map(|ordinal| {
                LadderWindow {
                    kind: first.kind,
                    ordinal,
                }
                .code()
            })
            .collect();
        Ok(windows)
    }

    /// The template of an ASK ladder. A BID ladder has none.
    fn template(&self) -> Result<Option<Uuid>, ToolError> {
        match (self.side, &self.template_order_id) {
            (DraftSide::Ask, None) => Err(TEMPLATE_FIRST),
            (DraftSide::Ask, Some(text)) => {
                let id = Uuid::parse_str(text).map_err(|_| UNKNOWN_TEMPLATE)?;
                Ok(Some(id))
            }
            (DraftSide::Bid, None) => Ok(None),
            (DraftSide::Bid, Some(_)) => Err(BID_TEMPLATE),
        }
    }

    /// The arguments of one draft of the ladder, for its canonical terms and digest.
    /// They are the terms that create_draft gives the same draft, so that confirm
    /// checks a ladder draft as any other draft.
    fn draft_arguments(&self, row: &LadderRow) -> CreateDraftArguments {
        CreateDraftArguments {
            side: self.side,
            market_product: self.market_product.clone(),
            delivery_point: self.delivery_point.clone(),
            availability_window: row.window.clone(),
            quantity_mt: self.quantity_mt.clone(),
            limit_price_usd: Some(row.price.to_string()),
            expires_at: None,
            source_message_seq: self.source_message_seq,
        }
    }
}

/// The price of the step `index` (from 0): the first price plus `index` steps.
fn step_price(first_price: Decimal, step: Decimal, index: usize) -> Result<Decimal, ToolError> {
    let steps = exact_product(step, Decimal::from(index)).ok_or(STEP_PRICE_OUT_OF_RANGE)?;
    let price = exact_sum(first_price, steps).ok_or(STEP_PRICE_OUT_OF_RANGE)?;
    if price <= Decimal::ZERO || price > MAX_DRAFT_AMOUNT {
        return Err(STEP_PRICE_OUT_OF_RANGE);
    }
    Ok(price.normalize())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowKind {
    Month,
    Quarter,
}

/// A month or a quarter window as one number that counts from year 0, so that
/// the next window is the next number.
#[derive(Clone, Copy, Debug)]
struct LadderWindow {
    kind: WindowKind,
    ordinal: i64,
}

impl LadderWindow {
    /// The window of a ladder argument: a month or a quarter, also written as an
    /// alias that the window grammar accepts.
    fn read(text: &str, now: DateTime<Utc>) -> Result<Self, ToolError> {
        let code = normalize_window(text, now.date_naive()).map_err(|_| LADDER_WINDOWS)?;
        Self::parse(&code).ok_or(LADDER_WINDOWS)
    }

    /// A canonical "YYYY-MM" or "YYYY-Qn" window of ASCII digits and a year after 0.
    fn parse(code: &str) -> Option<Self> {
        let (year_text, period) = code.split_once('-')?;
        let ascii_year =
            year_text.len() == 4 && year_text.bytes().all(|byte| byte.is_ascii_digit());
        if !ascii_year {
            return None;
        }
        let year: i64 = year_text.parse().ok()?;
        if year == 0 {
            return None;
        }
        match period.as_bytes() {
            [b'Q', quarter @ b'1'..=b'4'] => Some(Self {
                kind: WindowKind::Quarter,
                ordinal: year * 4 + i64::from(quarter - b'1'),
            }),
            [tens @ b'0'..=b'9', units @ b'0'..=b'9'] => {
                let month = i64::from(tens - b'0') * 10 + i64::from(units - b'0');
                let valid_month = (1..=12).contains(&month);
                valid_month.then_some(Self {
                    kind: WindowKind::Month,
                    ordinal: year * 12 + month - 1,
                })
            }
            _ => None,
        }
    }

    fn code(self) -> String {
        match self.kind {
            WindowKind::Month => format!("{:04}-{:02}", self.ordinal / 12, self.ordinal % 12 + 1),
            WindowKind::Quarter => format!("{:04}-Q{}", self.ordinal / 4, self.ordinal % 4 + 1),
        }
    }
}

fn product_id(policy: &MarketPolicy, code: &str) -> Result<Uuid, ToolError> {
    policy
        .products
        .iter()
        .find(|product| product.code == code)
        .map(|product| product.id)
        .ok_or(ToolError::PRODUCT)
}

fn product_code(policy: &MarketPolicy, id: Uuid) -> Option<&str> {
    policy
        .products
        .iter()
        .find(|product| product.id == id)
        .map(|product| product.code.as_str())
}

const TEMPLATE_ROWS: &str = concat!(
    "SELECT o.id,o.product_id,d.name AS delivery_point,o.certification_scheme,",
    "o.specification_standard,o.feedstock,o.origin,o.status::text AS status,o.created_at ",
    "FROM public.orderbook_orders o LEFT JOIN public.delivery_points d ON d.id=o.delivery_point_id ",
    "WHERE ",
    owned_template_filter!(),
    " AND ($3::uuid IS NULL OR o.product_id=$3) ",
    "ORDER BY o.created_at DESC,o.id DESC LIMIT $4"
);

/// The caller's own supply templates, newest first, at most 20.
pub(super) async fn list_my_supply_templates(
    conn: &mut PgConnection,
    context: &ToolContext,
    args: ListMySupplyTemplatesArguments,
) -> Result<Value, ToolError> {
    let policy = &context.state.policy;
    let product = args
        .market_product
        .as_deref()
        .map(|code| product_id(policy, code))
        .transpose()?;
    let rows = sqlx::query(TEMPLATE_ROWS)
        .bind(context.organization_id)
        .bind(context.user_id)
        .bind(product)
        .bind(MAX_TEMPLATES)
        .fetch_all(conn)
        .await?;
    let mut templates = Vec::with_capacity(rows.len());
    for row in rows {
        let product: Uuid = row.try_get("product_id")?;
        // An order of a product outside the catalog cannot be a ladder template.
        let Some(code) = product_code(policy, product) else {
            continue;
        };
        let created_at: DateTime<Utc> = row.try_get("created_at")?;
        templates.push(json!({
            "template_order_id": row.try_get::<Uuid, _>("id")?,
            "market_product": code,
            "delivery_point": row.try_get::<Option<String>, _>("delivery_point")?,
            "certification_scheme": row.try_get::<Option<String>, _>("certification_scheme")?,
            "specification_standard": row.try_get::<Option<String>, _>("specification_standard")?,
            "feedstock": row.try_get::<Option<String>, _>("feedstock")?,
            "origin": row.try_get::<Option<String>, _>("origin")?,
            "status": row.try_get::<String, _>("status")?,
            "created_at": created_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        }));
    }
    Ok(json!({"template_count": templates.len(), "templates": templates}))
}

const OWNED_TEMPLATE: &str = concat!(
    "SELECT EXISTS(SELECT 1 FROM public.orderbook_orders o WHERE o.id=$3 AND o.product_id=$4 AND ",
    owned_template_filter!(),
    ")"
);

/// Refuse a template that is not the caller's own template of the ladder's
/// product. An unknown order and an order of another organization or user get
/// the same refusal.
async fn check_template(
    tx: &mut Transaction<'_, Postgres>,
    context: &ToolContext,
    template: Uuid,
    market_product: &str,
) -> Result<(), ToolError> {
    let product = product_id(&context.state.policy, market_product)?;
    let owned: bool = sqlx::query_scalar(OWNED_TEMPLATE)
        .bind(context.organization_id)
        .bind(context.user_id)
        .bind(template)
        .bind(product)
        .fetch_one(&mut **tx)
        .await?;
    if !owned {
        return Err(UNKNOWN_TEMPLATE);
    }
    Ok(())
}

/// Save every draft of the ladder in one transaction, or none.
pub(super) async fn create_draft_ladder(
    conn: &mut PgConnection,
    context: &ToolContext,
    args: CreateDraftLadderArguments,
    now: DateTime<Utc>,
) -> Result<Value, ToolError> {
    let policy = &context.state.policy;
    let plan = args.plan(policy, now)?;
    let (mut tx, source_text) = begin_draft_write(conn, context, args.source_message_seq).await?;
    if let Some(template) = plan.template {
        check_template(&mut tx, context, template, &args.market_product).await?;
    }
    let ladder_id = Uuid::new_v4();
    let draft = LadderDraft {
        ladder_id,
        template: plan.template,
        quantity: plan.quantity,
        source_text: &source_text,
    };
    let mut rows = Vec::with_capacity(plan.rows.len());
    for row in &plan.rows {
        let draft_id = draft.insert(&mut tx, context, &args, row, now).await?;
        rows.push(json!({
            "draft_id": draft_id,
            "availability_window": row.window,
            "limit_price_usd": row.price.to_string(),
            "quantity_mt": plan.quantity.to_string(),
            "value_usd": row.value.normalize().to_string(),
            "status": "draft",
        }));
    }
    tx.commit().await?;
    Ok(json!({
        "ladder_id": ladder_id,
        "side": args.side,
        "market_product": args.market_product,
        "delivery_point": args.delivery_point,
        "template_order_id": plan.template,
        "price_step_usd": super::normalized_decimal_text(&args.price_step_usd),
        "source_message_seq": args.source_message_seq,
        "draft_count": rows.len(),
        "rows": rows,
        "total_quantity_mt": plan.total_quantity.normalize().to_string(),
        "total_value_usd": plan.total_value.to_string(),
    }))
}

/// The facts that every draft of one ladder shares.
struct LadderDraft<'a> {
    ladder_id: Uuid,
    template: Option<Uuid>,
    quantity: Decimal,
    source_text: &'a str,
}

impl LadderDraft<'_> {
    /// Insert the draft of one row with its audit event, as create_draft does.
    async fn insert(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: &ToolContext,
        args: &CreateDraftLadderArguments,
        row: &LadderRow,
        now: DateTime<Utc>,
    ) -> Result<Uuid, ToolError> {
        let terms = args
            .draft_arguments(row)
            .canonical_terms(&context.state.policy, now)?;
        let digest =
            crate::market::terms::digest_terms(&terms).map_err(|_| ToolError::validation())?;
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO public.order_drafts(id,conversation_id,user_id,side,market_product,\
             delivery_point,availability_window,quantity_mt,limit_price_usd,expires_at,terms_digest,\
             source_text,status,ladder_id,template_order_id) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,NULL,$10,$11,'draft',$12,$13)",
        )
        .bind(id)
        .bind(context.conversation_id)
        .bind(context.user_id)
        .bind(args.side.as_str())
        .bind(&args.market_product)
        .bind(&args.delivery_point)
        .bind(&row.window)
        .bind(self.quantity)
        .bind(row.price)
        .bind(&digest)
        .bind(self.source_text)
        .bind(self.ladder_id)
        .bind(self.template)
        .execute(&mut **tx)
        .await?;
        let payload = json!({
            "draft_id": id,
            "terms_digest": digest,
            "source_message_seq": args.source_message_seq,
            "ladder_id": self.ladder_id,
        });
        let event = AuditEvent {
            kind: AuditKind::DraftCreated,
            actor: context.actor(),
            payload,
        };
        audit::append_in(tx, event)
            .await
            .map_err(|_| ToolError::audit())?;
        Ok(id)
    }
}
