//! Account tools: the signed-in user's own orders and trades.
//!
//! Both tools read through the order and trade owner reads of the exchange,
//! scoped to the actor's organization and user, and project only the fields
//! of the user's own side. No counterparty identity leaves this module.
use chrono::{DateTime, Duration, SecondsFormat, SubsecRound, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ToolContext, ToolError, ToolOutput};
use crate::desk::amounts;
use crate::desk::artifacts::{DeskArtifact, Provenance, TradeRow};
use crate::{ApiError, MarketPolicy};

/// The most orders returned in a single call.
const MAX_ROWS: i64 = 50;

pub const GET_MY_ORDERS: (&str, &str) = (
    "Read your own orders, newest first. OPEN includes partly filled orders. The count covers \
     all matching orders. The open value sums only their open and partly filled balances, \
     including orders beyond the newest rows shown (up to 50).",
    r#"{"type":"object","properties":{
        "status":{"type":"string","enum":["OPEN","FILLED","CANCELLED","EXPIRED"]}
    },"additionalProperties":false}"#,
);

pub const GET_MY_TRADES: (&str, &str) = (
    "This user's Verdaxis trades by confirmation date (confirmed, delivered and paid), newest first. Totals cover all matches. The limit only changes rows shown. This record cannot establish current orders, physical deliveries, payments or purchases made elsewhere.",
    r#"{"type":"object","properties":{
        "period":{"type":"string","enum":["last_7_days","last_30_days"]},
        "limit":{"type":"integer","minimum":1,"maximum":50}
    },"additionalProperties":false}"#,
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderStatusFilter {
    Open,
    Filled,
    Cancelled,
    Expired,
}

impl OrderStatusFilter {
    /// The stored statuses that one requested status reads.
    fn statuses(self) -> Vec<String> {
        let statuses: &[&str] = match self {
            Self::Open => &["OPEN", "PARTIALLY_FILLED"],
            Self::Filled => &["FILLED"],
            Self::Cancelled => &["CANCELLED"],
            Self::Expired => &["EXPIRED"],
        };
        statuses.iter().map(|status| (*status).to_owned()).collect()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MyOrdersArguments {
    pub status: Option<OrderStatusFilter>,
}

pub async fn get_my_orders(
    context: &ToolContext,
    args: MyOrdersArguments,
) -> Result<ToolOutput, ToolError> {
    let policy = context.app.policy.clone();
    let actor = context.actor;
    let now = context.now;
    let statuses = args.status.map(OrderStatusFilter::statuses);
    let digest = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            crate::order_write::orders::owner_digest(
                conn,
                actor.organization_id,
                actor.user_id,
                statuses,
                MAX_ROWS,
                now,
                &policy,
            )
            .await
            .map_err(|_| ApiError::database())
        })
    })
    .await?;
    let orders = digest
        .orders
        .iter()
        .map(|item| own_order(&context.app.policy, item))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ToolOutput::content(json!({
        "applied_filters": {"status": args.status},
        "order_count": digest.count,
        "shown_orders": orders.len(),
        "total_open_value_usd": amounts::money_text(digest.open_value),
        "orders": orders,
    })))
}

/// One of the user's orders with its remaining value, without owner fields.
fn own_order(policy: &MarketPolicy, item: &Value) -> Result<Value, ToolError> {
    let remaining = decimal_field(item, "remaining_quantity_mt")?;
    let price = match item["price_per_mt_usd"].as_str() {
        Some(text) => Some(amounts::parse_exact(text).ok_or_else(ToolError::unavailable)?),
        None => None,
    };
    let value = match price {
        Some(price) => Some(amounts::product(remaining, price).ok_or_else(ToolError::unavailable)?),
        None => None,
    };
    Ok(json!({
        "id": item["id"],
        "side": item["side"],
        "market_product": product_code(policy, &item["product_id"]),
        "delivery_point": point_name(policy, &item["delivery_point_id"]),
        "availability_window": item["availability_window"],
        "quantity_mt": item["quantity_mt"],
        "remaining_quantity_mt": amounts::plain_text(remaining),
        "price_per_mt_usd": item["price_per_mt_usd"],
        "remaining_value_usd": value.map(amounts::money_text),
        "status": item["status"],
        "expires_at": item["expires_at"],
        "created_at": item["created_at"],
    }))
}

fn decimal_field(item: &Value, key: &str) -> Result<Decimal, ToolError> {
    item[key]
        .as_str()
        .and_then(amounts::parse_exact)
        .ok_or_else(ToolError::unavailable)
}

fn product_code(policy: &MarketPolicy, id: &Value) -> Option<String> {
    let id: Uuid = id.as_str()?.parse().ok()?;
    policy
        .products
        .iter()
        .find(|product| product.id == id)
        .map(|product| product.code.clone())
}

fn point_name(policy: &MarketPolicy, id: &Value) -> Option<String> {
    let id: Uuid = id.as_str()?.parse().ok()?;
    policy
        .points
        .iter()
        .find(|point| point.id == id)
        .map(|point| point.name.clone())
}

// ---- trades -------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum MyTradePeriod {
    #[serde(rename = "last_7_days")]
    Last7Days,
    #[serde(rename = "last_30_days")]
    Last30Days,
}

impl MyTradePeriod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Last7Days => "last_7_days",
            Self::Last30Days => "last_30_days",
        }
    }

    fn days(self) -> i64 {
        match self {
            Self::Last7Days => 7,
            Self::Last30Days => 30,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MyTradesArguments {
    pub period: Option<MyTradePeriod>,
    pub limit: Option<u32>,
}

pub async fn get_my_trades(
    context: &ToolContext,
    args: MyTradesArguments,
) -> Result<ToolOutput, ToolError> {
    let limit = args.limit.unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return Err(ToolError::invalid("Use a limit from 1 to 50."));
    }
    let end = context.now.trunc_subsecs(0);
    let start = args
        .period
        .map(|period| end - Duration::days(period.days()));
    let actor = context.actor;
    let page = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            crate::order_write::trades::owner_digest(
                conn,
                actor.user_id,
                actor.organization_id,
                start,
                // All trades include one confirmed in the current second.
                // The query itself excludes a confirmation dated in the future.
                start.map(|_| end),
                i64::from(limit),
            )
            .await
            .map_err(|_| ApiError::database())
        })
    })
    .await?;
    trade_digest(
        &page,
        args.period.map_or("all", MyTradePeriod::as_str),
        start,
        end,
    )
}

fn trade_digest(
    page: &Value,
    period: &str,
    start: Option<DateTime<Utc>>,
    end: DateTime<Utc>,
) -> Result<ToolOutput, ToolError> {
    let items = page["items"]
        .as_array()
        .ok_or_else(ToolError::unavailable)?;
    let trades = items.iter().map(own_trade).collect::<Result<Vec<_>, _>>()?;
    let trade_count = page["total"]
        .as_u64()
        .and_then(|count| u32::try_from(count).ok())
        .ok_or_else(ToolError::unavailable)?;
    let total_quantity = amounts::plain_text(decimal_field(page, "total_quantity_mt")?);
    let total_value = amounts::money_text(decimal_field(page, "total_value_usd")?);
    let any_demo = page["includes_demo_trades"]
        .as_bool()
        .ok_or_else(ToolError::unavailable)?;
    let timestamp = |time: DateTime<Utc>| time.to_rfc3339_opts(SecondsFormat::Secs, true);
    let period_start = start.map(timestamp).unwrap_or_default();
    let content = json!({
        "period": period,
        "period_start": period_start,
        "period_end": timestamp(end),
        "trade_count": trade_count,
        "total_quantity_mt": total_quantity,
        "total_value_usd": total_value,
        "shown_trades": trades.len(),
        "includes_demo_trades": any_demo,
        "trades": trades,
    });
    let artifact = DeskArtifact::TradeDigest {
        artifact_id: Uuid::new_v4(),
        period: period.to_owned(),
        period_start,
        period_end: timestamp(end),
        trade_count,
        total_quantity_mt: total_quantity,
        total_value_usd: Some(total_value),
        includes_demo_trades: Some(any_demo),
        trades,
    };
    Ok(ToolOutput::with_artifact(content, artifact))
}

/// Copy trade terms, time and provenance without the parties' identities.
fn own_trade(item: &Value) -> Result<TradeRow, ToolError> {
    let quantity = decimal_field(item, "quantity_mt")?;
    let price = decimal_field(item, "price_per_mt_usd")?;
    let value = amounts::product(quantity, price).ok_or_else(ToolError::unavailable)?;
    let text = |key: &str| item[key].as_str().unwrap_or_default().to_owned();
    let traded_at = item["confirmed_at"]
        .as_str()
        .or_else(|| item["created_at"].as_str())
        .unwrap_or_default()
        .to_owned();
    Ok(TradeRow {
        market_product: text("market_product"),
        delivery_point: text("delivery_point_name"),
        availability_window: text("availability_window"),
        price_usd_per_mt: amounts::money_text(price),
        quantity_mt: amounts::plain_text(quantity),
        value_usd: amounts::money_text(value),
        traded_at,
        is_yours: true,
        provenance: match item["demo_status"].as_str() {
            Some("REAL_ONLY") => Some(Provenance::Live),
            Some("DEMO_ONLY") => Some(Provenance::Demo),
            _ => None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_trades_keep_only_safe_fields_and_exact_values() {
        let item = json!({
            "market_product": "B100",
            "delivery_point_name": "Singapore",
            "availability_window": "SPOT",
            "quantity_mt": "250.5",
            "price_per_mt_usd": "905.25",
            "confirmed_at": "2026-12-01T08:00:00+00:00",
            "buyer": {"name": "Counterparty"},
        });
        let trade = own_trade(&item).unwrap();
        assert_eq!(trade.value_usd, "226765.13");
        assert_eq!(trade.quantity_mt, "250.5");
        let text = serde_json::to_string(&trade).unwrap();
        assert!(!text.contains("Counterparty"));
        assert!(!text.contains("provenance"));
    }

    #[test]
    fn digest_keeps_full_period_totals_and_rounds_only_the_sum() {
        // Two trades at $0.125 each, only one on the page.
        let page = json!({
            "items": [{"quantity_mt":"0.5","price_per_mt_usd":"0.25","demo_status":"REAL_ONLY"}],
            "total": 2,
            "total_quantity_mt":"1.00",
            "total_value_usd":"0.2500",
            "includes_demo_trades":true,
        });
        let output = trade_digest(&page, "all", None, Utc::now()).unwrap();
        assert_eq!(output.content["shown_trades"], 1);
        let card = serde_json::to_value(&output.artifacts[0]).unwrap();
        for digest in [&output.content, &card] {
            assert_eq!(digest["trade_count"], 2);
            assert_eq!(digest["total_quantity_mt"], "1");
            assert_eq!(digest["total_value_usd"], "0.25");
            assert_eq!(digest["includes_demo_trades"], true);
            assert_eq!(digest["trades"][0]["value_usd"], "0.13");
            assert_eq!(digest["trades"][0]["provenance"], "LIVE");
        }

        // Stored cards predate the demo flag and row provenance.
        let mut legacy = card;
        legacy
            .as_object_mut()
            .unwrap()
            .remove("includes_demo_trades");
        legacy["trades"][0]
            .as_object_mut()
            .unwrap()
            .remove("provenance");
        let restored: DeskArtifact = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), legacy);
    }

    #[test]
    fn open_status_reads_partly_filled_orders_too() {
        assert_eq!(json!(OrderStatusFilter::Open), "OPEN");
        assert_eq!(
            OrderStatusFilter::Open.statuses(),
            ["OPEN".to_owned(), "PARTIALLY_FILLED".to_owned()]
        );
        assert_eq!(OrderStatusFilter::Filled.statuses(), ["FILLED".to_owned()]);
    }
}
