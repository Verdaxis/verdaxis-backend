//! Market tools: the market catalog, one market slice and voyage fuel planning.
use super::{ToolContext, ToolError, ToolProvenance};
use crate::MarketPolicy;
use chrono::{DateTime, Utc};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;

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
    /// Optional exact decimal text above zero and at most 100000: a price in USD/mt that the buyer gave, to compare with the market. Never a market price or a benchmark.
    pub reference_price_usd: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanVoyageFuelArguments {
    pub request: Value,
}

impl GetMarketSliceArguments {
    /// These arguments with the reference price as normalized decimal text.
    pub(super) fn with_normalized_decimals(&self) -> Self {
        Self {
            reference_price_usd: self
                .reference_price_usd
                .as_deref()
                .map(super::normalized_decimal_text),
            ..self.clone()
        }
    }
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
        if let Some(reference) = &self.reference_price_usd {
            reference_price(reference)?;
        }
        Ok(())
    }
}

const REFERENCE_PRICE: ToolError = ToolError::invalid(
    "Use exact decimal text greater than zero and at most 100000 for reference_price_usd.",
);
/// The same bound as a draft price: 100000 USD per metric tonne.
const MAX_REFERENCE_PRICE: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);

/// The reference price as an exact, normalized decimal: "1098.50" is 1098.5.
fn reference_price(text: &str) -> Result<Decimal, ToolError> {
    let price = Decimal::from_str_exact(text).map_err(|_| REFERENCE_PRICE)?;
    if price <= Decimal::ZERO || price > MAX_REFERENCE_PRICE {
        return Err(REFERENCE_PRICE);
    }
    Ok(price.normalize())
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

/// The supported products and delivery points, with the count of each list. A
/// reply can state a count only from a field of a cited result.
pub(super) fn list_markets() -> Result<(ToolProvenance, Value), ToolError> {
    let mut markets = crate::mcp::prices::list_markets()?;
    let product_count = list_len(&markets["products"]);
    let delivery_point_count = list_len(&markets["delivery_points"]);
    markets["product_count"] = json!(product_count);
    markets["delivery_point_count"] = json!(delivery_point_count);
    Ok((ToolProvenance::Calculated, markets))
}

fn list_len(list: &Value) -> usize {
    list.as_array().map_or(0, Vec::len)
}

pub(super) async fn get_market_slice(
    context: &ToolContext,
    args: GetMarketSliceArguments,
    now: DateTime<Utc>,
) -> Result<(ToolProvenance, Value), ToolError> {
    let reference = args
        .reference_price_usd
        .as_deref()
        .map(reference_price)
        .transpose()?;
    let crate::mcp::prices::SliceWithOrders { slice, orders, .. } =
        crate::mcp::prices::market_slice_with_orders(
            &context.state,
            &args.market_product,
            &args.delivery_point,
            &args.availability_window,
            now,
        )
        .await?;
    let mut value = slice;
    add_best_real_levels(&mut value, &orders)?;
    add_slice_differences(&mut value, reference)?;
    Ok((slice_provenance(&value), value))
}

/// The best bid and the best ask of the orders of real organizations, next to
/// the best levels of the slice, which can be demo orders in a MIXED slice. Each
/// is the price text of the order, or null when the side has no real order.
pub(super) fn add_best_real_levels(slice: &mut Value, orders: &[Value]) -> Result<(), ToolError> {
    let best_bid = best_real_price(orders, "BID", Ordering::Greater)?;
    let best_ask = best_real_price(orders, "ASK", Ordering::Less)?;
    slice["best_real_bid_usd_per_mt"] = json!(best_bid);
    slice["best_real_ask_usd_per_mt"] = json!(best_ask);
    Ok(())
}

/// The best price of the real orders of one side: the price that compares as
/// `better` with each other price of the side. A demo order is never executable.
fn best_real_price(
    orders: &[Value],
    side: &str,
    better: Ordering,
) -> Result<Option<String>, ToolError> {
    let real_orders = orders
        .iter()
        .filter(|order| order["side"] == side && order["provenance"] != "DEMO");
    let mut best: Option<&str> = None;
    for order in real_orders {
        let price = order["price"].as_str().ok_or_else(ToolError::unavailable)?;
        let is_better = match best {
            None => true,
            Some(current) => compare_prices(price, current)? == better,
        };
        if is_better {
            best = Some(price);
        }
    }
    Ok(best.map(str::to_owned))
}

fn compare_prices(left: &str, right: &str) -> Result<Ordering, ToolError> {
    crate::routes::orderbook_map::map_decimal::compare(left, right)
        .map_err(|_| ToolError::unavailable())
}

/// Each difference of the reference price: the result field, and the market field
/// that the reference price is compared with.
const REFERENCE_DIFFERENCES: [(&str, &str); 3] = [
    ("reference_vs_best_bid_usd_per_mt", "best_bid_usd_per_mt"),
    ("reference_vs_best_ask_usd_per_mt", "best_ask_usd_per_mt"),
    ("reference_vs_benchmark_usd_per_mt", "benchmark_usd_per_mt"),
];

/// The differences of one slice that the model must not calculate: the spread
/// (best ask minus best bid), and the reference price minus the best bid, the best
/// ask and the benchmark. Each is exact decimal text, or null when a price is absent.
pub(super) fn add_slice_differences(
    slice: &mut Value,
    reference: Option<Decimal>,
) -> Result<(), ToolError> {
    let spread = price_difference(
        slice["best_bid_usd_per_mt"].as_str(),
        slice["best_ask_usd_per_mt"].as_str(),
    )?;
    slice["bid_ask_spread_usd_per_mt"] = json!(spread);
    let reference = reference.map(|price| price.to_string());
    slice["reference_price_usd"] = json!(reference);
    for (field, market) in REFERENCE_DIFFERENCES {
        let difference = price_difference(slice[market].as_str(), reference.as_deref())?;
        slice[field] = json!(difference);
    }
    Ok(())
}

fn slice_provenance(slice: &Value) -> ToolProvenance {
    match slice["demo_status"].as_str() {
        Some("DEMO_ONLY" | "MIXED") => ToolProvenance::Demo,
        Some("REAL_ONLY") => ToolProvenance::Live,
        _ => ToolProvenance::Benchmark,
    }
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

pub(super) fn delivery_point_names() -> &'static str {
    &MARKET_CHOICES.points
}

pub(super) fn market_product_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let guidance = include_str!("../../../../../docs/agent-market-product-field.md").trim();
    schemars::json_schema!({"type":"string","description":format!("{guidance} Choices: {}", MARKET_CHOICES.products)})
}

pub(super) fn delivery_point_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","description":format!("Delivery point name from list_markets. Choices: {}", MARKET_CHOICES.points)})
}

// find_offers and compare_slices: questions across delivery points.

use super::exact_sum;
use crate::AppState;
use crate::market::visibility::{
    PublicOrderFilters, VisibilityClock, bind_order_query, order_query_sql,
};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// Region names that the market policy does not know, and the delivery points
/// that each one searches. Amsterdam and Antwerp are not delivery points today,
/// so ARA searches Rotterdam only.
pub const REGION_ALIASES: &[(&str, &[&str])] = &[("ARA", &["Rotterdam"])];

const MAX_OFFER_POINTS: usize = 8;
const DEFAULT_OFFER_LIMIT: u32 = 10;
const MAX_OFFER_LIMIT: u32 = 20;

const UNKNOWN_REGION: ToolError =
    ToolError::invalid("Use a region from the catalog: Asia, Europe, Americas, ARA.");
const POINTS_AND_REGION: ToolError = ToolError::invalid("Use delivery_points or region, not both.");
const OFFER_POINTS: ToolError =
    ToolError::invalid("Use 1 to 8 delivery_points names from list_markets.");
const OFFER_LIMIT: ToolError = ToolError::invalid("Use a limit from 1 to 20.");
const SAME_POINT: ToolError = ToolError::invalid(
    "Use two different delivery points for delivery_point_a and delivery_point_b.",
);

/// The open asks of one product and window, cheapest first. The shared
/// order book relation applies every visibility rule. Binds after the shared
/// ones: $14 delivery point ids, $15 certified only, $16 row limit. The tail
/// continues the WITH list that `order_query_sql` opens. `match_count` counts
/// every matching ask: a window function is computed before the LIMIT.
const OFFERS_TAIL: &str = ", offers AS NOT MATERIALIZED ( \
     SELECT delivery_point_name, price_per_mt_usd, remaining_quantity_mt, acceptance_ordinal, \
     certification_scheme, provenance, \
     (coalesce(certification_declared, false) \
      AND length(btrim(coalesce(certification_scheme, ''))) > 0) AS certified \
     FROM eligible_orders \
     WHERE delivery_point_id = ANY($14::uuid[])) \
     SELECT delivery_point_name, price_per_mt_usd::text AS price, \
     remaining_quantity_mt::text AS quantity, certification_scheme, certified, \
     provenance::text AS provenance, count(*) OVER () AS match_count \
     FROM offers \
     WHERE certified OR NOT $15::boolean \
     ORDER BY price_per_mt_usd, remaining_quantity_mt, acceptance_ordinal \
     LIMIT $16";

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindOffersArguments {
    #[schemars(schema_with = "market_product_schema")]
    pub market_product: String,
    #[schemars(schema_with = "window_schema")]
    pub availability_window: String,
    #[serde(default)]
    #[schemars(schema_with = "offer_points_schema")]
    pub delivery_points: Option<Vec<String>>,
    #[serde(default)]
    #[schemars(schema_with = "region_schema")]
    pub region: Option<String>,
    /// True returns only asks with a declared certification scheme.
    pub certified_only: Option<bool>,
    /// The number of offers to return, 1 to 20; default 10.
    #[schemars(range(min = 1, max = 20))]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareSlicesArguments {
    #[schemars(schema_with = "market_product_schema")]
    pub market_product: String,
    #[schemars(schema_with = "window_schema")]
    pub availability_window: String,
    #[schemars(schema_with = "delivery_point_schema")]
    pub delivery_point_a: String,
    #[schemars(schema_with = "delivery_point_schema")]
    pub delivery_point_b: String,
}

/// The checked search of one find_offers call.
#[derive(Clone)]
struct OfferSearch {
    product_id: Uuid,
    window: String,
    /// The searched delivery points in catalog order: only lanes of the product.
    points: Vec<(Uuid, String)>,
    region_alias: Option<&'static str>,
    certified_only: bool,
    limit: i64,
}

impl OfferSearch {
    fn point_ids(&self) -> Vec<Uuid> {
        self.points.iter().map(|(id, _)| *id).collect()
    }
    fn point_names(&self) -> Vec<&str> {
        self.points.iter().map(|(_, name)| name.as_str()).collect()
    }
}

impl FindOffersArguments {
    /// These arguments with the default limit and certified_only filled in.
    pub(super) fn with_defaults(&self) -> Self {
        Self {
            limit: Some(self.limit.unwrap_or(DEFAULT_OFFER_LIMIT)),
            certified_only: Some(self.certified_only.unwrap_or(false)),
            ..self.clone()
        }
    }

    pub(super) fn validate(
        &self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<(), ToolError> {
        self.search(policy, now)?;
        Ok(())
    }

    fn search(&self, policy: &MarketPolicy, now: DateTime<Utc>) -> Result<OfferSearch, ToolError> {
        let product = policy
            .products
            .iter()
            .find(|item| item.code == self.market_product)
            .ok_or(ToolError::PRODUCT)?;
        let window =
            crate::market::windows::normalize_window(&self.availability_window, now.date_naive())
                .map_err(|_| ToolError::WINDOW)?;
        let limit = self.limit.unwrap_or(DEFAULT_OFFER_LIMIT);
        if !(1..=MAX_OFFER_LIMIT).contains(&limit) {
            return Err(OFFER_LIMIT);
        }
        let (requested, region_alias) = requested_points(
            policy,
            self.delivery_points.as_deref(),
            self.region.as_deref(),
        )?;
        let points = policy
            .points
            .iter()
            .filter(|point| requested.contains(&point.name.as_str()))
            .filter(|point| product.lanes.contains(&point.id))
            .map(|point| (point.id, point.name.clone()))
            .collect();
        Ok(OfferSearch {
            product_id: product.id,
            window,
            points,
            region_alias,
            certified_only: self.certified_only.unwrap_or(false),
            limit: i64::from(limit),
        })
    }
}

/// The delivery point names that one request names, and the alias it used.
/// With neither points nor a region, every delivery point is requested.
fn requested_points<'a>(
    policy: &'a MarketPolicy,
    names: Option<&'a [String]>,
    region: Option<&str>,
) -> Result<(Vec<&'a str>, Option<&'static str>), ToolError> {
    match (names, region) {
        (Some(_), Some(_)) => Err(POINTS_AND_REGION),
        (Some(names), None) => Ok((named_points(policy, names)?, None)),
        (None, Some(region)) => region_points(policy, region),
        (None, None) => Ok((
            policy
                .points
                .iter()
                .map(|point| point.name.as_str())
                .collect(),
            None,
        )),
    }
}

fn named_points<'a>(policy: &MarketPolicy, names: &'a [String]) -> Result<Vec<&'a str>, ToolError> {
    let count_in_range = (1..=MAX_OFFER_POINTS).contains(&names.len());
    let all_known = names
        .iter()
        .all(|name| policy.points.iter().any(|point| &point.name == name));
    if !count_in_range || !all_known {
        return Err(OFFER_POINTS);
    }
    Ok(names.iter().map(String::as_str).collect())
}

fn region_points<'a>(
    policy: &'a MarketPolicy,
    region: &str,
) -> Result<(Vec<&'a str>, Option<&'static str>), ToolError> {
    if let Some((alias, points)) = REGION_ALIASES.iter().find(|(alias, _)| *alias == region) {
        return Ok((points.to_vec(), Some(*alias)));
    }
    let points: Vec<&str> = policy
        .points
        .iter()
        .filter(|point| point.region == region)
        .map(|point| point.name.as_str())
        .collect();
    if points.is_empty() {
        return Err(UNKNOWN_REGION);
    }
    Ok((points, None))
}

impl CompareSlicesArguments {
    pub(super) fn validate(
        &self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<(), ToolError> {
        for point in [&self.delivery_point_a, &self.delivery_point_b] {
            market_window(
                policy,
                &self.market_product,
                point,
                &self.availability_window,
                now,
            )?;
        }
        if self.delivery_point_a == self.delivery_point_b {
            return Err(SAME_POINT);
        }
        Ok(())
    }
}

pub(super) async fn find_offers(
    context: &ToolContext,
    args: FindOffersArguments,
    now: DateTime<Utc>,
) -> Result<(ToolProvenance, Value), ToolError> {
    let search = args.search(&context.state.policy, now)?;
    let state = context.state.clone();
    let query_search = search.clone();
    let page = crate::run_admitted(&context.state, move |conn| {
        Box::pin(async move { select_offers(conn, &state, &query_search, now).await })
    })
    .await?;
    let provenance = offers_provenance(&page.offers);
    let cheapest = page.offers.first().cloned().unwrap_or(Value::Null);
    let truncated = page.offers.len() < page.match_count;
    // The result repeats the requested product and window, so that a reply that
    // cites it can state them.
    let content = json!({
        "market_product": args.market_product,
        "availability_window": search.window,
        "searched_delivery_points": search.point_names(),
        "region_alias": search.region_alias,
        "offers": page.offers,
        "cheapest": cheapest,
        "offer_count": page.match_count,
        "truncated": truncated,
    });
    Ok((provenance, content))
}

/// The returned offers (at most the limit) and the number of every matching ask.
struct OfferPage {
    offers: Vec<Value>,
    match_count: usize,
}

async fn select_offers(
    conn: &mut PgConnection,
    state: &AppState,
    search: &OfferSearch,
    now: DateTime<Utc>,
) -> Result<OfferPage, crate::ApiError> {
    if search.points.is_empty() {
        let empty = OfferPage {
            offers: Vec::new(),
            match_count: 0,
        };
        return Ok(empty);
    }
    let query = order_query_sql(OFFERS_TAIL);
    let filters = PublicOrderFilters {
        side: Some("ASK"),
        product_id: Some(search.product_id),
        availability_window: Some(&search.window),
        ..Default::default()
    };
    let clock = VisibilityClock::at(now);
    let rows = bind_order_query(&query, &state.policy, &clock, &state.config, &filters)
        .map_err(|_| crate::ApiError::internal())?
        .bind(search.point_ids())
        .bind(search.certified_only)
        .bind(search.limit)
        .fetch_all(&mut *conn)
        .await
        .map_err(|_| crate::ApiError::database())?;
    let match_count = match rows.first() {
        Some(row) => match_count_of(row)?,
        None => 0,
    };
    let offers = rows.iter().map(offer_from_row).collect::<Result<_, _>>()?;
    Ok(OfferPage {
        offers,
        match_count,
    })
}

fn match_count_of(row: &sqlx::postgres::PgRow) -> Result<usize, crate::ApiError> {
    let count: i64 = row
        .try_get("match_count")
        .map_err(|_| crate::ApiError::internal())?;
    usize::try_from(count).map_err(|_| crate::ApiError::internal())
}

/// One offer as the model sees it: no organization, no owner and no order ID.
fn offer_from_row(row: &sqlx::postgres::PgRow) -> Result<Value, crate::ApiError> {
    let read_error = |_| crate::ApiError::internal();
    let price: String = row.try_get("price").map_err(read_error)?;
    let quantity: String = row.try_get("quantity").map_err(read_error)?;
    let provenance: String = row.try_get("provenance").map_err(read_error)?;
    let data = match provenance.as_str() {
        "REAL" => "LIVE",
        "DEMO" => "DEMO",
        _ => return Err(crate::ApiError::internal()),
    };
    Ok(json!({
        "delivery_point": row.try_get::<String, _>("delivery_point_name").map_err(read_error)?,
        "price_usd_per_mt": exact_text(&price).map_err(super::as_api)?,
        "quantity_mt": exact_text(&quantity).map_err(super::as_api)?,
        "certification_scheme": row.try_get::<Option<String>, _>("certification_scheme").map_err(read_error)?,
        "certified": row.try_get::<bool, _>("certified").map_err(read_error)?,
        "data": data,
    }))
}

fn offers_provenance(offers: &[Value]) -> ToolProvenance {
    if offers.is_empty() {
        ToolProvenance::Calculated
    } else if offers.iter().any(|offer| offer["data"] == "DEMO") {
        ToolProvenance::Demo
    } else {
        ToolProvenance::Live
    }
}

pub(super) async fn compare_slices(
    context: &ToolContext,
    args: CompareSlicesArguments,
    now: DateTime<Utc>,
) -> Result<(ToolProvenance, Value), ToolError> {
    let a = read_slice(context, &args, &args.delivery_point_a, now).await?;
    let b = read_slice(context, &args, &args.delivery_point_b, now).await?;
    let content = json!({
        "difference_b_minus_a_usd_per_mt": slice_differences(&a, &b)?,
        "missing": missing_slice_prices(&a, &b),
        "a": a,
        "b": b,
    });
    let provenance = combined_slice_provenance(&content["a"], &content["b"]);
    Ok((provenance, content))
}

async fn read_slice(
    context: &ToolContext,
    args: &CompareSlicesArguments,
    point: &str,
    now: DateTime<Utc>,
) -> Result<Value, ToolError> {
    let slice = crate::mcp::prices::market_slice(
        &context.state,
        &args.market_product,
        point,
        &args.availability_window,
        now,
    )
    .await?;
    Ok(slice)
}

/// The compared price fields: the name in the result, and the field of a slice.
const SLICE_PRICES: [(&str, &str); 3] = [
    ("best_bid", "best_bid_usd_per_mt"),
    ("best_ask", "best_ask_usd_per_mt"),
    ("benchmark", "benchmark_usd_per_mt"),
];

fn slice_differences(a: &Value, b: &Value) -> Result<Value, ToolError> {
    let mut differences = serde_json::Map::new();
    for (name, field) in SLICE_PRICES {
        let difference = price_difference(a[field].as_str(), b[field].as_str())?;
        differences.insert(name.to_owned(), json!(difference));
    }
    Ok(Value::Object(differences))
}

/// b minus a as exact decimal text; None when one of the prices is absent.
fn price_difference(a: Option<&str>, b: Option<&str>) -> Result<Option<String>, ToolError> {
    let (Some(a), Some(b)) = (a, b) else {
        return Ok(None);
    };
    let difference =
        exact_sum(exact_decimal(b)?, -exact_decimal(a)?).ok_or_else(ToolError::unavailable)?;
    Ok(Some(difference.normalize().to_string()))
}

fn missing_slice_prices(a: &Value, b: &Value) -> Vec<String> {
    let mut missing = Vec::new();
    for (side, slice) in [("a", a), ("b", b)] {
        for (name, field) in SLICE_PRICES {
            if slice[field].is_null() {
                missing.push(format!("{side}.{name}"));
            }
        }
    }
    missing
}

fn combined_slice_provenance(a: &Value, b: &Value) -> ToolProvenance {
    let provenances = [slice_provenance(a), slice_provenance(b)];
    if provenances.contains(&ToolProvenance::Demo) {
        ToolProvenance::Demo
    } else if provenances.contains(&ToolProvenance::Live) {
        ToolProvenance::Live
    } else {
        ToolProvenance::Benchmark
    }
}

fn exact_decimal(text: &str) -> Result<Decimal, ToolError> {
    Decimal::from_str_exact(text).map_err(|_| ToolError::unavailable())
}

/// Database decimal text as exact, normalized decimal text: "1098.00" is "1098".
fn exact_text(text: &str) -> Result<String, ToolError> {
    Ok(exact_decimal(text)?.normalize().to_string())
}

static REGION_CHOICES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
    let markets = crate::mcp::prices::list_markets().expect("valid embedded market catalog");
    let mut regions: Vec<String> = Vec::new();
    for point in markets["delivery_points"]
        .as_array()
        .expect("catalog delivery points")
    {
        let region = point["region"]
            .as_str()
            .expect("delivery point region")
            .to_owned();
        if !regions.contains(&region) {
            regions.push(region);
        }
    }
    regions.extend(REGION_ALIASES.iter().map(|(alias, _)| (*alias).to_owned()));
    regions
});

/// The same guidance as the availability_window field of get_market_slice.
const WINDOW_GUIDANCE: &str = concat!(
    "Use exactly SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL (for example 2026-12 or 2027-Q1). ",
    "“Prompt”, “spot” and “now” mean SPOT. ",
    "Convert month names and “next month” using the current date."
);

fn window_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "string", "description": WINDOW_GUIDANCE})
}

fn offer_points_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let description = format!(
        "1 to 8 delivery point names from list_markets. Give delivery_points or region, not both; \
         give neither to search every delivery point of the product. Choices: {}",
        MARKET_CHOICES.points
    );
    schemars::json_schema!({
        "anyOf": [
            {"type": "array", "minItems": 1, "maxItems": MAX_OFFER_POINTS, "items": {"type": "string"}},
            {"type": "null"}
        ],
        "description": description
    })
}

fn region_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let aliases: Vec<String> = REGION_ALIASES
        .iter()
        .map(|(alias, points)| format!("{alias} searches {}", points.join(", ")))
        .collect();
    let description = format!(
        "A region of the delivery points, or an alias ({}). Give delivery_points or region, not both.",
        aliases.join("; ")
    );
    let regions: &Vec<String> = &REGION_CHOICES;
    schemars::json_schema!({
        "anyOf": [{"type": "string", "enum": regions}, {"type": "null"}],
        "description": description
    })
}
