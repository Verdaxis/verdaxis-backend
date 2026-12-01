//! Market tools: the market catalog, one market slice and voyage fuel planning.
use super::{ToolContext, ToolError, ToolProvenance};
use crate::MarketPolicy;
use chrono::{DateTime, Utc};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListMarketsArguments {}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetMarketSliceArguments {
    #[schemars(schema_with = "market_product_schema")]
    pub market_product: String,
    #[schemars(schema_with = "delivery_point_schema")]
    pub delivery_point: String,
    /// Use exactly SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL (for example 2026-12 or 2027-Q1). “Prompt”, “spot” and “now” mean SPOT. Convert month names and “next month” using the current date.
    pub availability_window: String,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanVoyageFuelArguments {
    pub request: Value,
}

impl GetMarketSliceArguments {
    pub(super) fn validate(
        &self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<(), ToolError> {
        market_window(
            policy,
            &self.market_product,
            &self.delivery_point,
            &self.availability_window,
            now,
        )?;
        Ok(())
    }
}

impl PlanVoyageFuelArguments {
    pub(super) fn validate(&self) -> Result<(), ToolError> {
        crate::mcp::voyage::required_price_lookups(&self.request).map_err(|_| {
            ToolError::invalid("Use a valid voyage request with vessel, legs and start_date.")
        })?;
        Ok(())
    }
}

/// Check the product and the delivery point, and return the canonical window.
pub(super) fn market_window(
    policy: &MarketPolicy,
    product: &str,
    point: &str,
    window: &str,
    now: DateTime<Utc>,
) -> Result<String, ToolError> {
    let window = crate::market::windows::normalize_window(window, now.date_naive())
        .map_err(|_| ToolError::WINDOW)?;
    if !policy.products.iter().any(|item| item.code == product) {
        return Err(ToolError::PRODUCT);
    }
    if !policy.points.iter().any(|item| item.name == point) {
        return Err(ToolError::POINT);
    }
    Ok(window)
}

pub(super) fn list_markets() -> Result<(ToolProvenance, Value), ToolError> {
    Ok((
        ToolProvenance::Calculated,
        crate::mcp::prices::list_markets()?,
    ))
}

pub(super) async fn get_market_slice(
    context: &ToolContext,
    args: GetMarketSliceArguments,
    now: DateTime<Utc>,
) -> Result<(ToolProvenance, Value), ToolError> {
    let value = crate::mcp::prices::market_slice(
        &context.state,
        &args.market_product,
        &args.delivery_point,
        &args.availability_window,
        now,
    )
    .await?;
    let provenance = match value["demo_status"].as_str() {
        Some("DEMO_ONLY" | "MIXED") => ToolProvenance::Demo,
        Some("REAL_ONLY") => ToolProvenance::Live,
        _ => ToolProvenance::Benchmark,
    };
    Ok((provenance, value))
}

pub(super) async fn plan_voyage_fuel(
    context: &ToolContext,
    args: PlanVoyageFuelArguments,
    now: DateTime<Utc>,
) -> Result<(ToolProvenance, Value), ToolError> {
    Ok((
        ToolProvenance::Calculated,
        crate::mcp::prices::voyage(&context.state, args.request, now).await?,
    ))
}

// Both argument types advertise the same choices returned by list_markets.
struct MarketChoices {
    products: String,
    points: String,
}

static MARKET_CHOICES: std::sync::LazyLock<MarketChoices> = std::sync::LazyLock::new(|| {
    let markets = crate::mcp::prices::list_markets().expect("valid embedded market catalog");
    let products = markets["products"]
        .as_array()
        .expect("catalog products")
        .iter()
        .map(|product| {
            let code = product["code"].as_str().expect("product code");
            let name = product["name"].as_str().expect("product name");
            format!("{code} ({name})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let points = markets["delivery_points"]
        .as_array()
        .expect("catalog delivery points")
        .iter()
        .map(|point| point["name"].as_str().expect("delivery point name"))
        .collect::<Vec<_>>()
        .join(", ");
    MarketChoices { products, points }
});

pub(super) fn market_product_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let guidance = include_str!("../../../../../docs/agent-market-product-field.md").trim();
    schemars::json_schema!({"type":"string","description":format!("{guidance} Choices: {}", MARKET_CHOICES.products)})
}

pub(super) fn delivery_point_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","description":format!("Delivery point name from list_markets. Choices: {}", MARKET_CHOICES.points)})
}
