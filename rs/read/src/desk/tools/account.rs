//! Account tools: the signed-in user's own orders and trades.
//!
//! Both tools read through the order and trade owner reads of the exchange,
//! scoped to the actor's organization and user, and project only the fields
//! of the user's own side. No counterparty identity leaves this module.
use chrono::{DateTime, Duration, SecondsFormat, SubsecRound, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ToolContext, ToolError, ToolOutput};
use crate::desk::amounts;
use crate::desk::artifacts::{DeskArtifact, TradeRow};
use crate::{ApiError, MarketPolicy};

/// The most orders or trades that one call reads.
const MAX_ROWS: i64 = 50;

pub const GET_MY_ORDERS: (&str, &str) = (
    "Read your own orders, newest first. OPEN includes partly filled orders.",
    r#"{"type":"object","properties":{
        "status":{"type":"string","enum":["OPEN","FILLED","CANCELLED","EXPIRED"]}
    },"additionalProperties":false}"#,
);

pub const GET_MY_TRADES: (&str, &str) = (
    "Read your own trades, newest first, with exact values.",
    r#"{"type":"object","properties":{
        "period":{"type":"string","enum":["last_7_days","last_30_days"]},
        "limit":{"type":"integer","minimum":1,"maximum":50}
    },"additionalProperties":false}"#,
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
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
    let app = context.app.clone();
    let actor = context.actor;
    let now = context.now;
    let statuses = args.status.map(OrderStatusFilter::statuses);
    let items = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            let read = crate::order_write::orders::OwnerOrderRead {
                skip: 0,
                limit: MAX_ROWS,
                template: false,
                user_id: Some(actor.user_id),
                statuses,
            };
            crate::order_write::orders::owner_read(
                conn,
                actor.organization_id,
                &read,
                now,
                &app.policy,
                &app.config,
            )
            .await
            .map_err(|_| ApiError::database())
        })
    })
    .await?;
    let items = items.as_array().ok_or_else(ToolError::unavailable)?;
    let mut orders = Vec::with_capacity(items.len());
    let mut open_value = Decimal::ZERO;
    for item in items {
        let (order, value) = own_order(&context.app.policy, item)?;
        let is_open = matches!(item["status"].as_str(), Some("OPEN" | "PARTIALLY_FILLED"));
        if is_open && let Some(value) = value {
            open_value = open_value
                .checked_add(value)
                .ok_or_else(ToolError::unavailable)?;
        }
        orders.push(order);
    }
    Ok(ToolOutput::content(json!({
        "order_count": orders.len(),
        "total_open_value_usd": amounts::money_text(open_value),
        "orders": orders,
    })))
}

/// One of the user's orders with its remaining value, without owner fields.
fn own_order(policy: &MarketPolicy, item: &Value) -> Result<(Value, Option<Decimal>), ToolError> {
    let remaining = decimal_field(item, "remaining_quantity_mt")?;
    let price = match item["price_per_mt_usd"].as_str() {
        Some(text) => Some(amounts::parse_exact(text).ok_or_else(ToolError::unavailable)?),
        None => None,
    };
    let value = match price {
        Some(price) => Some(amounts::product(remaining, price).ok_or_else(ToolError::unavailable)?),
        None => None,
    };
    let order = json!({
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
    });
    Ok((order, value))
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
    let app = context.app.clone();
    let actor = context.actor;
    let now = context.now;
    let page = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            let scope = crate::order_write::trades::OwnerTradeScope {
                user_id: actor.user_id,
                organization_id: Some(actor.organization_id),
                admin: false,
                supported: None,
                owner_only: true,
            };
            let page = crate::order_write::trades::TradePage {
                limit: i64::from(limit),
                confirmed_from: start,
                confirmed_before: start.map(|_| end),
                ..Default::default()
            };
            crate::order_write::trades::owner_read(conn, scope, &page, false, &app.config, now)
                .await
                .map_err(|_| ApiError::database())
        })
    })
    .await?;
    let items = page["items"]
        .as_array()
        .ok_or_else(ToolError::unavailable)?;
    let rows = items.iter().map(own_trade).collect::<Result<Vec<_>, _>>()?;
    let total_quantity =
        amounts::sum(rows.iter().map(|row| row.quantity)).ok_or_else(ToolError::unavailable)?;
    let total_value =
        amounts::sum(rows.iter().map(|row| row.value)).ok_or_else(ToolError::unavailable)?;
    let total_value_text = amounts::money_text(total_value);
    let trades: Vec<TradeRow> = rows.into_iter().map(|row| row.trade).collect();
    let timestamp = |time: DateTime<Utc>| time.to_rfc3339_opts(SecondsFormat::Secs, true);
    let period = args.period.map_or("all", MyTradePeriod::as_str);
    let period_start = start.map(timestamp).unwrap_or_default();
    let trade_count = u32::try_from(trades.len()).map_err(|_| ToolError::unavailable())?;
    let content = json!({
        "period": period,
        "period_start": period_start,
        "period_end": timestamp(end),
        "trade_count": trade_count,
        "total_quantity_mt": amounts::plain_text(total_quantity),
        "total_value_usd": total_value_text,
        "trades": trades,
    });
    let artifact = DeskArtifact::TradeDigest {
        artifact_id: Uuid::new_v4(),
        period: period.to_owned(),
        period_start,
        period_end: timestamp(end),
        trade_count,
        total_quantity_mt: amounts::plain_text(total_quantity),
        total_value_usd: Some(total_value_text),
        trades,
    };
    Ok(ToolOutput::with_artifact(content, artifact))
}

struct OwnTrade {
    trade: TradeRow,
    quantity: Decimal,
    value: Decimal,
}

/// One of the user's trades: product, place, window, price, quantity and
/// time only. The parties of the trade are not copied.
fn own_trade(item: &Value) -> Result<OwnTrade, ToolError> {
    let quantity = decimal_field(item, "quantity_mt")?;
    let price = decimal_field(item, "price_per_mt_usd")?;
    let value = amounts::product(quantity, price).ok_or_else(ToolError::unavailable)?;
    let text = |key: &str| item[key].as_str().unwrap_or_default().to_owned();
    let traded_at = item["confirmed_at"]
        .as_str()
        .or_else(|| item["created_at"].as_str())
        .unwrap_or_default()
        .to_owned();
    let trade = TradeRow {
        market_product: text("market_product"),
        delivery_point: text("delivery_point_name"),
        availability_window: text("availability_window"),
        price_usd_per_mt: amounts::money_text(price),
        quantity_mt: amounts::plain_text(quantity),
        value_usd: amounts::money_text(value),
        traded_at,
        is_yours: true,
    };
    Ok(OwnTrade {
        trade,
        quantity,
        value,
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
        assert_eq!(trade.trade.value_usd, "226765.13");
        assert_eq!(amounts::money_text(trade.value), "226765.13");
        assert_eq!(trade.trade.quantity_mt, "250.5");
        let text = serde_json::to_string(&trade.trade).unwrap();
        assert!(!text.contains("Counterparty"));
    }

    #[test]
    fn open_status_reads_partly_filled_orders_too() {
        assert_eq!(
            OrderStatusFilter::Open.statuses(),
            ["OPEN".to_owned(), "PARTIALLY_FILLED".to_owned()]
        );
        assert_eq!(OrderStatusFilter::Filled.statuses(), ["FILLED".to_owned()]);
    }
}
