//! Market trade tool: matched trades of the whole market for one period, without party names.
use super::account::{PeriodBounds, TradePeriod};
use super::market::{delivery_point_schema, market_product_schema};
use super::{MAX_CONTENT_CHARS, ToolContext, ToolError, ToolProvenance, exact_product};
use crate::market::visibility::{TradeEvidenceFilters, bind_trade_query, trade_query_sql};
use crate::{ApiError, MarketPolicy};
use chrono::{DateTime, SecondsFormat, Utc};
use rmcp::schemars::{self, JsonSchema};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// The most trades in one result. The period totals tell if more trades exist.
const MAX_TRADES: usize = 50;

/// The trade tape query, unchanged, with one added column: `yours` is true when the
/// caller's organization ($13) is the buyer or the seller. The party IDs stay in SQL.
const MARKET_TRADES_SQL: &str = concat!(
    "SELECT tape.*, EXISTS (SELECT 1 FROM trades AS party WHERE party.id = tape.id ",
    "AND $13::uuid IN (party.buyer_id, party.seller_id)) AS yours FROM (",
    include_str!("../../../sql/prices/tape.sql"),
    ") AS tape ORDER BY tape.confirmed_at DESC, tape.id DESC"
);

/// The totals of every matched trade in the period, one row per product, with no row
/// limit. $7 is the market product filter; the delivery point filter is in $5.
/// The "C" collation sorts the product codes by bytes, the same in every database.
const MARKET_TRADE_TOTALS_SQL: &str = concat!(
    "SELECT market_product, count(*) AS trade_count, ",
    "sum(quantity_mt)::text AS total_quantity, ",
    "sum(quantity_mt * price_per_mt_usd)::text AS total_value, ",
    "bool_or(buyer_provenance = 'DEMO') AS demo ",
    "FROM eligible_trades WHERE ($7::text IS NULL OR market_product = $7) ",
    "GROUP BY market_product ORDER BY market_product COLLATE \"C\""
);

/// The periods of the market trade tape. The tape shows only the last 7 days, so
/// a market period never starts earlier; `last_week` is for the user's own trades.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub enum MarketTradePeriod {
    /// From Monday 00:00 UTC of the current week until now.
    #[serde(rename = "this_week")]
    ThisWeek,
    /// The 7 days (168 hours) before now.
    #[serde(rename = "last_7_days")]
    Last7Days,
}

impl MarketTradePeriod {
    /// The range that ends now, computed by the same rules as `get_my_trades` periods.
    pub fn bounds(self, now: DateTime<Utc>) -> PeriodBounds {
        let shared = match self {
            Self::ThisWeek => TradePeriod::ThisWeek,
            Self::Last7Days => TradePeriod::Last7Days,
        };
        shared.bounds(now)
    }
}

// The two filters carry no doc comment: a doc comment would replace the catalog choices
// that their schema functions give.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetMarketTradesArguments {
    pub period: MarketTradePeriod,
    #[serde(default)]
    #[schemars(schema_with = "market_product_schema")]
    pub market_product: Option<String>,
    #[serde(default)]
    #[schemars(schema_with = "delivery_point_schema")]
    pub delivery_point: Option<String>,
}

impl GetMarketTradesArguments {
    pub(super) fn validate(&self, policy: &MarketPolicy) -> Result<(), ToolError> {
        if let Some(product) = &self.market_product
            && !policy.products.iter().any(|item| item.code == *product)
        {
            return Err(ToolError::PRODUCT);
        }
        if let Some(point) = &self.delivery_point {
            point_id(policy, point)?;
        }
        Ok(())
    }
}

fn point_id(policy: &MarketPolicy, name: &str) -> Result<Uuid, ToolError> {
    policy
        .points
        .iter()
        .find(|item| item.name == name)
        .map(|item| item.id)
        .ok_or(ToolError::POINT)
}

/// One row of the trade tape, as the query gives it.
struct TapeRow {
    market_product: String,
    delivery_point: String,
    availability_window: String,
    quantity: Decimal,
    price: Decimal,
    confirmed_at: DateTime<Utc>,
    yours: bool,
}

pub(super) async fn get_market_trades(
    context: &ToolContext,
    args: GetMarketTradesArguments,
    now: DateTime<Utc>,
) -> Result<(ToolProvenance, Value), ToolError> {
    let bounds = args.period.bounds(now);
    let point = match &args.delivery_point {
        Some(name) => Some(point_id(&context.state.policy, name)?),
        None => None,
    };
    let filters = TradeEvidenceFilters {
        confirmed_since: Some(bounds.start),
        confirmed_before: Some(bounds.end),
        delivery_point_id: point,
        ..Default::default()
    };
    let policy = context.state.policy.clone();
    let organization_id = context.organization_id;
    let market_product = args.market_product;
    let (tape_rows, total_rows) = crate::run_admitted(&context.state, move |conn| {
        Box::pin(async move {
            let tape_rows = read_tape(
                conn,
                &policy,
                &filters,
                market_product.clone(),
                organization_id,
            )
            .await?;
            let total_rows = read_totals(conn, &policy, &filters, market_product).await?;
            Ok((tape_rows, total_rows))
        })
    })
    .await?;
    let rows = tape_rows.iter().map(tape_row).collect::<Result<_, _>>()?;
    let totals = period_totals(&total_rows)?;
    trades_content(rows, totals, bounds)
}

/// The newest trades of the period, at most `MAX_TRADES`.
async fn read_tape(
    conn: &mut PgConnection,
    policy: &MarketPolicy,
    filters: &TradeEvidenceFilters<'_>,
    market_product: Option<String>,
    organization_id: Option<Uuid>,
) -> Result<Vec<sqlx::postgres::PgRow>, ApiError> {
    let read_limit = i64::try_from(MAX_TRADES).map_err(|_| ApiError::internal())?;
    let sql = trade_query_sql(MARKET_TRADES_SQL);
    let no_fuel_type: Option<String> = None;
    let no_region: Option<String> = None;
    let demo_only = false;
    let first_row = 0_i64;
    bind_trade_query(&sql, policy, filters)
        .map_err(|_| ApiError::internal())?
        .bind(no_fuel_type)
        .bind(market_product)
        .bind(no_region)
        .bind(demo_only)
        .bind(read_limit)
        .bind(first_row)
        .bind(organization_id)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::internal())
}

/// The per-product totals of every trade of the period, shown or not.
async fn read_totals(
    conn: &mut PgConnection,
    policy: &MarketPolicy,
    filters: &TradeEvidenceFilters<'_>,
    market_product: Option<String>,
) -> Result<Vec<sqlx::postgres::PgRow>, ApiError> {
    let sql = trade_query_sql(MARKET_TRADE_TOTALS_SQL);
    bind_trade_query(&sql, policy, filters)
        .map_err(|_| ApiError::internal())?
        .bind(market_product)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::internal())
}

fn tape_row(row: &sqlx::postgres::PgRow) -> Result<TapeRow, ToolError> {
    let text = |key: &str| row.try_get::<String, _>(key).map_err(ToolError::from);
    Ok(TapeRow {
        market_product: text("market_product")?,
        delivery_point: text("delivery_point_name")?,
        availability_window: text("availability_window")?,
        quantity: exact_decimal(&text("quantity")?)?,
        price: exact_decimal(&text("price")?)?,
        confirmed_at: row.try_get("confirmed_at")?,
        yours: row.try_get("yours")?,
    })
}

fn exact_decimal(text: &str) -> Result<Decimal, ToolError> {
    Decimal::from_str_exact(text)
        .map(|value| value.normalize())
        .map_err(|_| ToolError::unavailable())
}

/// The totals of one product over every trade of the period.
struct ProductTotals {
    market_product: String,
    trade_count: i64,
    quantity: Decimal,
    value: Decimal,
}

/// The totals of every trade of the period, also those not shown.
struct PeriodTotals {
    by_product: Vec<ProductTotals>,
    /// True when any trade of the period is demo data.
    demo: bool,
}

impl PeriodTotals {
    fn trade_count(&self) -> i64 {
        self.by_product
            .iter()
            .map(|totals| totals.trade_count)
            .sum()
    }
}

fn period_totals(rows: &[sqlx::postgres::PgRow]) -> Result<PeriodTotals, ToolError> {
    let mut by_product = Vec::with_capacity(rows.len());
    let mut demo = false;
    for row in rows {
        let text = |key: &str| row.try_get::<String, _>(key).map_err(ToolError::from);
        by_product.push(ProductTotals {
            market_product: text("market_product")?,
            trade_count: row.try_get("trade_count")?,
            quantity: exact_decimal(&text("total_quantity")?)?,
            value: exact_decimal(&text("total_value")?)?,
        });
        let product_has_demo: bool = row.try_get("demo")?;
        demo = demo || product_has_demo;
    }
    Ok(PeriodTotals { by_product, demo })
}

fn trades_content(
    mut rows: Vec<TapeRow>,
    totals: PeriodTotals,
    bounds: PeriodBounds,
) -> Result<(ToolProvenance, Value), ToolError> {
    rows.truncate(MAX_TRADES);
    let mut trades = rows
        .iter()
        .map(trade_value)
        .collect::<Result<Vec<_>, _>>()?;
    let trade_count = totals.trade_count();
    let mut content = json!({
        "period_start": timestamp(bounds.start),
        "period_end": timestamp(bounds.end),
        "trades": trades,
        "by_product": totals.by_product.iter().map(product_value).collect::<Vec<_>>(),
        "trade_count": trade_count,
        "truncated": false,
    });
    // Long names and values can make 50 trades too long for the display limit, and the
    // limit would then replace the whole result with a summary. Drop the oldest trades
    // instead: the period, the count and the totals stay complete.
    while content.to_string().chars().count() > MAX_CONTENT_CHARS {
        if trades.pop().is_none() {
            break;
        }
        content["trades"] = json!(trades);
    }
    let shown_count = i64::try_from(trades.len()).map_err(|_| ToolError::unavailable())?;
    content["truncated"] = json!(shown_count < trade_count);
    Ok((provenance(&totals, trade_count), content))
}

fn trade_value(row: &TapeRow) -> Result<Value, ToolError> {
    let value = exact_product(row.quantity, row.price)
        .map(|value| value.normalize())
        .ok_or_else(ToolError::unavailable)?;
    Ok(json!({
        "market_product": row.market_product,
        "delivery_point": row.delivery_point,
        "availability_window": row.availability_window,
        "price_usd_per_mt": row.price.to_string(),
        "quantity_mt": row.quantity.to_string(),
        "value_usd": value.to_string(),
        "confirmed_at": timestamp(row.confirmed_at),
        "yours": row.yours,
    }))
}

fn product_value(totals: &ProductTotals) -> Value {
    json!({
        "market_product": totals.market_product,
        "trade_count": totals.trade_count,
        "total_quantity_mt": totals.quantity.to_string(),
        "total_value_usd": totals.value.to_string(),
    })
}

fn timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Demo when any trade of the period is demo data, live when all are real,
/// calculated with no trade.
fn provenance(totals: &PeriodTotals, trade_count: i64) -> ToolProvenance {
    if trade_count == 0 {
        ToolProvenance::Calculated
    } else if totals.demo {
        ToolProvenance::Demo
    } else {
        ToolProvenance::Live
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::MAX_CONTENT_CHARS;

    /// Product codes as long as real ones. Real codes may not appear in executable
    /// sources (see the policy test), so these are made up.
    const PRODUCTS: [&str; 8] = [
        "TEST_PRODUCT_CODE_1",
        "TEST_PRODUCT_CODE_2",
        "TEST_PRODUCT_CODE_3",
        "TEST_PRODUCT_CODE_4",
        "TEST_PRODUCT_CODE_5",
        "TEST_PRODUCT_CODE_6",
        "TEST_PRODUCT_CODE_7",
        "TEST_PRODUCT_CODE_8",
    ];

    fn decimal(text: &str) -> Decimal {
        exact_decimal(text).unwrap()
    }

    fn bounds() -> PeriodBounds {
        let now = "2026-12-03T10:00:00Z".parse().unwrap();
        MarketTradePeriod::ThisWeek.bounds(now)
    }

    /// A trade with values as long as real ones: the review measured 50 of these above the limit.
    fn long_row(index: usize) -> TapeRow {
        let confirmed_at = bounds().end - chrono::Duration::minutes(i64::try_from(index).unwrap());
        TapeRow {
            market_product: PRODUCTS[index % PRODUCTS.len()].to_owned(),
            delivery_point: "Singapore Eastern Anchorage".to_owned(),
            availability_window: "2027-Q1".to_owned(),
            quantity: decimal("5000.5"),
            price: decimal("1102.55"),
            confirmed_at,
            yours: false,
        }
    }

    fn totals_of(trade_count: i64) -> PeriodTotals {
        let by_product = PRODUCTS
            .iter()
            .map(|product| ProductTotals {
                market_product: (*product).to_owned(),
                trade_count,
                quantity: decimal("400040"),
                value: decimal("441064102"),
            })
            .collect();
        PeriodTotals {
            by_product,
            demo: false,
        }
    }

    #[test]
    fn fifty_long_market_trades_fit_the_display_limit_with_period_and_totals() {
        let rows: Vec<TapeRow> = (0..=MAX_TRADES).map(long_row).collect();
        let (_, content) = trades_content(rows, totals_of(10), bounds()).unwrap();

        assert!(content.to_string().chars().count() <= MAX_CONTENT_CHARS);
        let shown = content["trades"].as_array().unwrap().len();
        assert!(shown > 0 && shown <= MAX_TRADES, "{shown} trades shown");
        assert_eq!(content["trade_count"], 80);
        assert_eq!(content["truncated"], true);
        assert_eq!(
            content["by_product"].as_array().unwrap().len(),
            PRODUCTS.len()
        );
        assert_eq!(content["period_start"], "2026-11-30T00:00:00Z");
        assert_eq!(content["period_end"], "2026-12-03T10:00:00Z");
    }

    #[test]
    fn market_trade_totals_cover_every_trade_of_the_period() {
        let rows: Vec<TapeRow> = (0..3).map(long_row).collect();
        let (_, content) = trades_content(rows, totals_of(10), bounds()).unwrap();

        assert_eq!(content["trades"].as_array().unwrap().len(), 3);
        assert_eq!(
            content["trade_count"], 80,
            "every trade of the period, not the shown ones"
        );
        assert_eq!(content["truncated"], true);
        assert_eq!(content["by_product"][0]["trade_count"], 10);
        assert_eq!(content["by_product"][0]["total_quantity_mt"], "400040");
    }

    #[test]
    fn market_trades_are_not_truncated_when_every_trade_is_shown() {
        let rows: Vec<TapeRow> = (0..PRODUCTS.len()).map(long_row).collect();
        let (_, content) = trades_content(rows, totals_of(1), bounds()).unwrap();

        assert_eq!(content["trades"].as_array().unwrap().len(), PRODUCTS.len());
        assert_eq!(content["trade_count"], 8);
        assert_eq!(content["truncated"], false);
    }

    #[test]
    fn market_trades_are_demo_when_any_trade_of_the_period_is_demo() {
        let mut totals = totals_of(1);
        totals.demo = true;
        let rows: Vec<TapeRow> = (0..PRODUCTS.len()).map(long_row).collect();
        let (provenance, _) = trades_content(rows, totals, bounds()).unwrap();

        assert_eq!(provenance, ToolProvenance::Demo);
    }
}
