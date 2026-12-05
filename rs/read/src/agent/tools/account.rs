//! Account tools: the signed-in user's own orders and trades.
use super::{ToolContext, ToolError, exact_product, exact_sum};
use chrono::{DateTime, Datelike, Duration, NaiveTime, SecondsFormat, SubsecRound, Utc};
use rmcp::schemars::{self, JsonSchema};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderStatus {
    Open,
    PartiallyFilled,
    Filled,
    Cancelled,
    Expired,
}
impl OrderStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "OPEN",
            Self::PartiallyFilled => "PARTIALLY_FILLED",
            Self::Filled => "FILLED",
            Self::Cancelled => "CANCELLED",
            Self::Expired => "EXPIRED",
        }
    }
    /// The order statuses that one requested status reads.
    fn read_statuses(self) -> Vec<String> {
        match self {
            Self::Open => vec![
                self.as_str().to_owned(),
                Self::PartiallyFilled.as_str().to_owned(),
            ],
            exact => vec![exact.as_str().to_owned()],
        }
    }
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetMyOrdersArguments {
    /// Omit to read all orders. OPEN returns open and partly filled orders. Each order shows its own status and remaining quantity.
    pub status: Option<OrderStatus>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetMyTradesArguments {
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<u32>,
    /// Omit to read trades of any time. With a period, only trades confirmed in it.
    pub period: Option<TradePeriod>,
}

/// A period of trade confirmation times. Weeks start on Monday 00:00 UTC.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
pub enum TradePeriod {
    /// From Monday 00:00 UTC of this week to now.
    #[serde(rename = "this_week")]
    ThisWeek,
    /// The full week before this week, Monday 00:00 UTC to Monday 00:00 UTC.
    #[serde(rename = "last_week")]
    LastWeek,
    /// The 7 days before now.
    #[serde(rename = "last_7_days")]
    Last7Days,
    /// The 30 days before now.
    #[serde(rename = "last_30_days")]
    Last30Days,
}

/// A time range that includes `start` and excludes `end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeriodBounds {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl TradePeriod {
    /// The period that ends at `now`, or the week before this week for `LastWeek`.
    /// The end is in whole seconds so that the result shows the exact range searched.
    pub fn bounds(self, now: DateTime<Utc>) -> PeriodBounds {
        let now = now.trunc_subsecs(0);
        let this_week_start = start_of_week(now);
        match self {
            Self::ThisWeek => PeriodBounds {
                start: this_week_start,
                end: now,
            },
            Self::LastWeek => PeriodBounds {
                start: this_week_start - Duration::weeks(1),
                end: this_week_start,
            },
            Self::Last7Days => PeriodBounds {
                start: now - Duration::days(7),
                end: now,
            },
            Self::Last30Days => PeriodBounds {
                start: now - Duration::days(30),
                end: now,
            },
        }
    }
}

/// Monday 00:00 UTC of the week that contains `now`.
fn start_of_week(now: DateTime<Utc>) -> DateTime<Utc> {
    let days_since_monday = i64::from(now.weekday().num_days_from_monday());
    let monday = now.date_naive() - Duration::days(days_since_monday);
    monday.and_time(NaiveTime::MIN).and_utc()
}

/// The number of trades that get_my_trades reads when the call gives no limit.
const DEFAULT_TRADE_LIMIT: u32 = 20;

impl GetMyTradesArguments {
    /// These arguments with the default limit filled in.
    pub(super) fn with_defaults(&self) -> Self {
        Self {
            limit: Some(self.limit.unwrap_or(DEFAULT_TRADE_LIMIT)),
            ..self.clone()
        }
    }

    pub(super) fn validate(&self) -> Result<(), ToolError> {
        if !(1..=50).contains(&self.limit.unwrap_or(DEFAULT_TRADE_LIMIT)) {
            return Err(ToolError::invalid("Use a limit from 1 to 50."));
        }
        Ok(())
    }
}

pub(super) async fn get_my_orders(
    conn: &mut PgConnection,
    context: &ToolContext,
    args: GetMyOrdersArguments,
    now: DateTime<Utc>,
) -> Result<Value, ToolError> {
    let organization_id = context.organization_id.ok_or_else(ToolError::context)?;
    let read = crate::order_write::orders::OwnerOrderRead {
        skip: 0,
        limit: 50,
        template: false,
        user_id: Some(context.user_id),
        statuses: args.status.map(OrderStatus::read_statuses),
    };
    let items = crate::order_write::orders::owner_read(
        conn,
        organization_id,
        &read,
        now,
        &context.state.policy,
        &context.state.config,
    )
    .await
    .map_err(|_| ToolError::unavailable())?;
    order_values(items)
}

pub(super) async fn get_my_trades(
    conn: &mut PgConnection,
    context: &ToolContext,
    args: GetMyTradesArguments,
    now: DateTime<Utc>,
) -> Result<Value, ToolError> {
    let scope = crate::order_write::trades::OwnerTradeScope {
        user_id: context.user_id,
        organization_id: context.organization_id,
        admin: false,
        supported: None,
        owner_only: true,
    };
    let bounds = args.period.map(|period| period.bounds(now));
    // The owner read filters the period in SQL before the limit, so trades
    // outside the period never use up the limit.
    let page = crate::order_write::trades::TradePage {
        limit: i64::from(args.limit.unwrap_or(DEFAULT_TRADE_LIMIT)),
        confirmed_from: bounds.map(|range| range.start),
        confirmed_before: bounds.map(|range| range.end),
        ..Default::default()
    };
    let rows = crate::order_write::trades::owner_read(
        conn,
        scope,
        &page,
        false,
        &context.state.config,
        now,
    )
    .await
    .map_err(|_| ToolError::unavailable())?;
    trade_period_values(rows, bounds)
}

/// Add the trade values and the period that the rows cover (null with no period).
pub(super) fn trade_period_values(
    page: Value,
    bounds: Option<PeriodBounds>,
) -> Result<Value, ToolError> {
    let mut page = trade_values(page)?;
    let text = |time: DateTime<Utc>| json!(time.to_rfc3339_opts(SecondsFormat::Secs, true));
    page["period_start"] = bounds.map_or(Value::Null, |range| text(range.start));
    page["period_end"] = bounds.map_or(Value::Null, |range| text(range.end));
    Ok(page)
}

fn row_value(row: &Value, quantity_key: &str) -> Result<Decimal, ToolError> {
    let decimal = |key: &str| {
        row[key]
            .as_str()
            .and_then(|text| Decimal::from_str_exact(text).ok())
            .ok_or_else(ToolError::unavailable)
    };
    exact_product(decimal(quantity_key)?, decimal("price_per_mt_usd")?)
        .map(|value| value.normalize())
        .ok_or_else(ToolError::unavailable)
}

pub(super) fn trade_values(mut page: Value) -> Result<Value, ToolError> {
    let items = page["items"]
        .as_array_mut()
        .ok_or_else(ToolError::unavailable)?;
    let count = items.len();
    let mut total = Decimal::ZERO;
    for row in items {
        let value = row_value(row, "quantity_mt")?;
        total = exact_sum(total, value)
            .ok_or_else(ToolError::unavailable)?
            .normalize();
        row["value_usd"] = json!(value.to_string());
    }
    page["total_value_usd"] = json!(total.to_string());
    page["total_trade_count"] = json!(count);
    Ok(page)
}

pub(super) fn order_values(mut items: Value) -> Result<Value, ToolError> {
    let mut total = Decimal::ZERO;
    let mut count = 0usize;
    for row in items.as_array_mut().ok_or_else(ToolError::unavailable)? {
        if row["price_per_mt_usd"].is_null() {
            row["remaining_value_usd"] = Value::Null;
            continue;
        }
        let value = row_value(row, "remaining_quantity_mt")?;
        if matches!(row["status"].as_str(), Some("OPEN" | "PARTIALLY_FILLED")) {
            total = exact_sum(total, value)
                .ok_or_else(ToolError::unavailable)?
                .normalize();
            count += 1;
        }
        row["remaining_value_usd"] = json!(value.to_string());
    }
    Ok(
        json!({"items":items,"total_remaining_value_usd":total.to_string(),"total_order_count":count}),
    )
}
