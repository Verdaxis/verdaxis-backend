//! Market tools over the shared public-order and trade-evidence relations.
//!
//! The relations apply every visibility rule, so these tools see only what the
//! public order book shows. Orders and trades carry no organization, owner or
//! order identifier in any result.
pub(super) mod liquidity;
mod supply;

use std::cmp::Ordering;

use chrono::{DateTime, Datelike, Duration, NaiveTime, SecondsFormat, SubsecRound, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{
    ToolContext, ToolError, ToolOutput,
    screen::{ScreenView, has_market},
};
use crate::desk::artifacts::{
    AnnualAvailability, AnnualScreen, DemoStatus, DeskArtifact, OfferRow, Provenance,
    SliceLevelSummary, TradeRow,
};
use crate::desk::{amounts, proactive::reactor::annual};
use crate::market::visibility::{
    PublicOrderFilters, TradeEvidenceFilters, VisibilityClock, bind_order_query, bind_trade_query,
    order_query_sql, trade_query_sql,
};
use crate::order_write::Price;
use crate::{ApiError, AppState, MarketPolicy};

/// Region names that the catalog does not know, and the delivery points that
/// each one searches. Amsterdam and Antwerp are not delivery points today, so
/// ARA (Amsterdam-Rotterdam-Antwerp) searches Rotterdam only.
pub const REGION_ALIASES: &[(&str, &[&str])] = &[("ARA", &["Rotterdam"])];

const DEFAULT_OFFER_LIMIT: u32 = 10;
const MAX_OFFER_LIMIT: u32 = 20;
const MAX_OFFER_POINTS: usize = 8;
/// The most trades in one trade digest.
const MAX_TRADES: i64 = 50;

pub const LIST_MARKETS: (&str, &str) = (
    "List the market products, the delivery points with their regions, and the region aliases.",
    r#"{"type":"object","properties":{},"additionalProperties":false}"#,
);

pub const GET_MARKET_SLICE: (&str, &str) = (
    "Read one market slice: best bid, best ask, best real (executable) bid and ask with top-of-\
     book quantities and total book volume, benchmark, and spread for one product, delivery point \
     and window. For the live bid–ask spread (实时买卖价差), quote only \
     real_bid_ask_spread_usd_per_mt from a fresh read. Null means a live side is missing. \
     A previously observed price is not a limit. To compare a user's own limit to the book \
     (离实盘买价或卖价差多少), pass limit_price_usd. \
     Quote market_distance only. Positive means above the live bid or below the live ask. \
     Null means no live price on that side. No proposal or quantity needed.",
    r#"{"type":"object","properties":{
        "market_product":{"type":"string","description":"Product code from list_markets."},
        "delivery_point":{"type":"string","description":"Delivery point name from list_markets."},
        "availability_window":{"type":"string","description":"SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL."},
        "limit_price_usd":{"type":"string","description":"Optional user limit in USD/mt, exact decimal above 0 through 100000, up to two decimal places."}
    },"required":["market_product","delivery_point","availability_window"],"additionalProperties":false}"#,
);

pub const FIND_OFFERS: (&str, &str) = (
    "Find open offers (asks) for one product and window, cheapest first. Give delivery_points or \
     region (a catalog region or the alias ARA), not both; give neither to search every point. \
     For total listed supply use summarize_supply. For a declared carbon intensity (CI) spread at one port use compare_ci_with. Both return aggregates instead of rows, omit limit. \
     For annual supply use YYYY-CAL. With annual_screen, report matching fresh asks as of the \
     check, each separately. offer_count counts returned rows only. An empty page means no \
     qualifying offers for that search. Neither continued availability nor lifting dates are assured.",
    r#"{"type":"object","properties":{
        "market_product":{"type":"string"},
        "availability_window":{"type":"string","description":"SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL."},
        "delivery_points":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":8},
        "region":{"type":"string","description":"Asia, Europe, Americas or ARA."},
        "summarize_supply":{"type":"boolean"},
        "compare_ci_with":{"type":"string","description":"Second market product code. Give one delivery point."},
        "certified_only":{"type":"boolean"},
        "limit":{"type":"integer","minimum":1,"maximum":20}
    },"required":["market_product","availability_window"],"additionalProperties":false}"#,
);

pub const FIND_BIDS: (&str, &str) = (
    "Find open bids (buyer demand) for one product and window, highest price first. Give \
     delivery_points or region (a catalog region or the alias ARA), not both; give neither to \
     search every point.",
    r#"{"type":"object","properties":{
        "market_product":{"type":"string"},
        "availability_window":{"type":"string","description":"SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL."},
        "delivery_points":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":8},
        "region":{"type":"string","description":"Asia, Europe, Americas or ARA."},
        "limit":{"type":"integer","minimum":1,"maximum":20}
    },"required":["market_product","availability_window"],"additionalProperties":false}"#,
);

pub const COMPARE_SLICES: (&str, &str) = (
    "Compare two slices of one product: the differences (b minus a) of best bid, best ask and \
     benchmark, computed exactly.",
    r#"{"type":"object","properties":{
        "market_product":{"type":"string"},
        "point_a":{"type":"string"},
        "window_a":{"type":"string"},
        "point_b":{"type":"string"},
        "window_b":{"type":"string","description":"Defaults to window_a."}
    },"required":["market_product","point_a","window_a","point_b"],"additionalProperties":false}"#,
);

pub const GET_MARKET_TRADES: (&str, &str) = (
    "Read matched market trades of one period without party names. market_product and \
     delivery_point are optional; omit both unless the user asked to filter by them. is_yours \
     marks your organization's trades. Period totals include every matched trade, even those \
     beyond the newest 50 shown. Check includes_demo_trades before describing totals as real.",
    r#"{"type":"object","properties":{
        "period":{"type":"string","enum":["this_week","last_7_days"]},
        "market_product":{"type":"string"},
        "delivery_point":{"type":"string"}
    },"required":["period"],"additionalProperties":false}"#,
);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListMarketsArguments {}

pub fn list_markets(_: ListMarketsArguments) -> Result<ToolOutput, ToolError> {
    let markets = crate::mcp::prices::list_markets()?;
    let aliases: serde_json::Map<String, Value> = REGION_ALIASES
        .iter()
        .map(|(alias, points)| ((*alias).to_owned(), json!(points)))
        .collect();
    Ok(ToolOutput::content(json!({
        "products": markets["products"],
        "compliant_cost_products": super::advisor::compliant_cost_products(),
        "delivery_points": markets["delivery_points"],
        "region_aliases": aliases,
    })))
}

// ---- one slice ----------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SliceArguments {
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub limit_price_usd: Option<String>,
}

/// A limit price in the desk bound and in the scale of order creation
/// (`Price`: two decimal places).
pub(super) fn checked_price(value: Decimal) -> Result<Decimal, ToolError> {
    if value <= Decimal::ZERO || value > amounts::MAX_PRICE_USD {
        return Err(ToolError::invalid(
            "Each limit price must be above 0 and at most 100000 USD.",
        ));
    }
    Price::checked(value.normalize())
        .map_err(|_| ToolError::invalid("Use at most two decimal places for each limit price."))?;
    Ok(value)
}

/// Read-only price checks use the same precision and bounds as proposals.
pub(super) fn parse_limit_price(text: &str) -> Result<Decimal, ToolError> {
    amounts::parse_exact(text)
        .ok_or_else(|| ToolError::invalid("Use exact decimal text for limit_price_usd."))
        .and_then(checked_price)
}

/// One slice as the desk shows it, with its canonical window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SliceRead {
    pub window: String,
    pub summary: SliceLevelSummary,
    pub total_bid_quantity_mt: String,
    pub total_ask_quantity_mt: String,
}

impl SliceRead {
    /// The distance of a limit price from the best real prices of its slice, as
    /// exact money text. The model quotes these values and does not subtract in
    /// prose. A side with no real order has no distance.
    pub(super) fn limit_distances(&self, limit_price: Decimal) -> Value {
        let best_real_bid = self.summary.best_real_bid_usd_per_mt.as_deref();
        let best_real_ask = self.summary.best_real_ask_usd_per_mt.as_deref();
        let limit = amounts::money_text(limit_price);
        let limit_minus_bid = difference(best_real_bid, Some(limit.as_str()))
            .ok()
            .flatten();
        let ask_minus_limit = difference(Some(limit.as_str()), best_real_ask)
            .ok()
            .flatten();
        json!({
            "best_real_bid_usd_per_mt": best_real_bid,
            "best_real_ask_usd_per_mt": best_real_ask,
            "limit_minus_best_real_bid_usd_per_mt": limit_minus_bid,
            "best_real_ask_minus_limit_usd_per_mt": ask_minus_limit,
        })
    }

    pub fn provenance(&self) -> Provenance {
        match self.summary.demo_status {
            DemoStatus::RealOnly => Provenance::Live,
            DemoStatus::Mixed | DemoStatus::DemoOnly => Provenance::Demo,
            DemoStatus::Empty => Provenance::Benchmark,
        }
    }
}

pub(in crate::desk) fn is_book(item: &Value) -> bool {
    item["market_product"].is_string()
        && (item["slice"].is_object()
            || item["a"]["slice"].is_object()
            || item["b"]["slice"].is_object()
            || item["offers"].is_array()
            || item["bids"].is_array())
}

/// A word-only answer can mistake a displayed demo or benchmark for an
/// executable price. Use only the source fields of a market read here.
pub(in crate::desk) fn has_indicative_price(item: &Value) -> bool {
    if !item["market_product"].is_string() {
        return false;
    }
    let indicative = |slice: &Value| {
        matches!(slice["demo_status"].as_str(), Some("MIXED" | "DEMO_ONLY"))
            || slice["benchmark_usd_per_mt"].is_string()
    };
    matches!(
        item["provenance"].as_str(),
        Some("MIXED" | "DEMO" | "BENCHMARK")
    ) || indicative(&item["slice"])
        || indicative(&item["a"]["slice"])
        || indicative(&item["b"]["slice"])
        || ["offers", "bids"].iter().any(|key| {
            item[*key].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|row| row["executable"] == false || row["provenance"] == "DEMO")
            })
        })
}

fn slice_source(status: DemoStatus, has_benchmark: bool) -> (&'static str, &'static str) {
    match status {
        DemoStatus::RealOnly => ("LIVE", "Live executable orders only."),
        DemoStatus::Mixed => (
            "MIXED",
            "Use best_real prices and real_bid_ask_spread_usd_per_mt for LIVE orders. \
             Headline bids, asks and spreads may include non-executable DEMO orders.",
        ),
        DemoStatus::DemoOnly => ("DEMO", "Demo orders and benchmark only; not executable."),
        DemoStatus::Empty if has_benchmark => {
            ("BENCHMARK", "Benchmark only; no open bids or offers.")
        }
        DemoStatus::Empty => (
            "EMPTY",
            "No open bids, offers, or benchmark price in this slice.",
        ),
    }
}

pub async fn get_market_slice(
    context: &ToolContext,
    args: SliceArguments,
) -> Result<ToolOutput, ToolError> {
    let limit = args
        .limit_price_usd
        .as_deref()
        .map(parse_limit_price)
        .transpose()?;
    let read = read_slice(
        &context.app,
        &args.market_product,
        &args.delivery_point,
        &args.availability_window,
        context.now,
    )
    .await?;
    let mut output = slice_output(&args, &read, limit);
    if read.summary.best_real_ask_usd_per_mt.is_none()
        || read.summary.best_real_bid_usd_per_mt.is_none()
    {
        liquidity::attach(
            context,
            &args.market_product,
            &args.delivery_point,
            &read.window,
            &mut output.content,
        )
        .await;
    }
    let view = has_market(
        &context.app.policy,
        &args.market_product,
        &args.delivery_point,
    )
    .then_some(ScreenView::Market {
        market_product: args.market_product,
        delivery_point: args.delivery_point,
        availability_window: read.window,
    });
    Ok(output.showing(view))
}

fn slice_output(args: &SliceArguments, read: &SliceRead, limit: Option<Decimal>) -> ToolOutput {
    let (provenance, note) = slice_source(
        read.summary.demo_status,
        read.summary.benchmark_usd_per_mt.is_some(),
    );
    let mut content = json!({
        "market_product": args.market_product,
        "delivery_point": args.delivery_point,
        "availability_window": read.window,
        "slice": read.summary,
        "total_bid_quantity_mt": read.total_bid_quantity_mt,
        "total_ask_quantity_mt": read.total_ask_quantity_mt,
        "provenance": provenance,
        "note": note,
    });
    // Saved snapshots can omit unavailable optional fields. For a new tool
    // read, make an unavailable live spread as explicit as a missing bid.
    if read.summary.real_bid_ask_spread_usd_per_mt.is_none() {
        content["slice"]["real_bid_ask_spread_usd_per_mt"] = Value::Null;
    }
    if let Some(limit) = limit {
        content["market_distance"] = read.limit_distances(limit);
    }
    ToolOutput::content(content)
}

/// The market that a search result shows: the point of the best order, or the
/// only searched point when the search found nothing.
fn search_view(
    product: &str,
    window: &str,
    best: Option<&str>,
    searched: &[String],
) -> Option<ScreenView> {
    let point = match (best, searched) {
        (Some(point), _) => point,
        (None, [only]) => only,
        (None, _) => return None,
    };
    Some(ScreenView::Market {
        market_product: product.to_owned(),
        delivery_point: point.to_owned(),
        availability_window: window.to_owned(),
    })
}

/// Read one slice and compute its best real levels, depth and spreads.
pub async fn read_slice(
    app: &AppState,
    product: &str,
    point: &str,
    window: &str,
    now: DateTime<Utc>,
) -> Result<SliceRead, ToolError> {
    let read =
        crate::mcp::prices::market_slice_with_orders(app, product, point, window, now).await?;
    let slice = read.slice;
    let text = |key: &str| slice[key].as_str().map(str::to_owned);
    let demo_status = match slice["demo_status"].as_str() {
        Some("REAL_ONLY") => DemoStatus::RealOnly,
        Some("MIXED") => DemoStatus::Mixed,
        Some("DEMO_ONLY") => DemoStatus::DemoOnly,
        _ => DemoStatus::Empty,
    };
    let best_bid = text("best_bid_usd_per_mt");
    let best_ask = text("best_ask_usd_per_mt");
    let spread = difference(best_bid.as_deref(), best_ask.as_deref())?;
    let best_real_bid_level = best_real_level(&read.orders, "BID")?;
    let best_real_ask_level = best_real_level(&read.orders, "ASK")?;
    let best_real_bid = best_real_bid_level.as_ref().map(|(price, _)| price.clone());
    let best_real_ask = best_real_ask_level.as_ref().map(|(price, _)| price.clone());
    let best_real_bid_quantity_mt = best_real_bid_level.and_then(|(_, qty)| qty);
    let best_real_ask_quantity_mt = best_real_ask_level.and_then(|(_, qty)| qty);
    let real_bid_ask_spread_usd_per_mt =
        difference(best_real_bid.as_deref(), best_real_ask.as_deref())?;
    let total_real_bid_quantity_mt = Some(total_side_quantity(&read.orders, "BID", true)?);
    let total_real_ask_quantity_mt = Some(total_side_quantity(&read.orders, "ASK", true)?);
    let total_bid_quantity_mt = total_side_quantity(&read.orders, "BID", false)?;
    let total_ask_quantity_mt = total_side_quantity(&read.orders, "ASK", false)?;
    let summary = SliceLevelSummary {
        demo_status,
        best_bid_usd_per_mt: best_bid,
        best_ask_usd_per_mt: best_ask,
        best_real_bid_usd_per_mt: best_real_bid,
        best_real_ask_usd_per_mt: best_real_ask,
        benchmark_usd_per_mt: text("benchmark_usd_per_mt"),
        bid_ask_spread_usd_per_mt: spread,
        real_bid_ask_spread_usd_per_mt,
        best_real_bid_quantity_mt,
        best_real_ask_quantity_mt,
        total_real_bid_quantity_mt,
        total_real_ask_quantity_mt,
    };
    let window = text("availability_window").ok_or_else(ToolError::unavailable)?;
    Ok(SliceRead {
        window,
        summary,
        total_bid_quantity_mt,
        total_ask_quantity_mt,
    })
}

/// The best price and summed quantity at that price (if quantities are
/// present) for real orders of one side: highest bid or lowest ask.
pub fn best_real_level(
    orders: &[Value],
    side: &str,
) -> Result<Option<(String, Option<String>)>, ToolError> {
    let better = if side == "BID" {
        Ordering::Greater
    } else {
        Ordering::Less
    };
    let mut best: Option<(Decimal, String, Option<Decimal>)> = None;
    let real_orders = orders
        .iter()
        .filter(|order| order["side"] == side && order["provenance"] == "REAL");
    for order in real_orders {
        let price_text = order["price"].as_str().ok_or_else(ToolError::unavailable)?;
        let price = amounts::parse_exact(price_text).ok_or_else(ToolError::unavailable)?;
        let qty = match order["quantity"].as_str() {
            Some(text) => Some(amounts::parse_exact(text).ok_or_else(ToolError::unavailable)?),
            None => None,
        };
        match &mut best {
            None => best = Some((price, price_text.to_owned(), qty)),
            Some((current, current_text, current_qty)) => match price.cmp(current) {
                ord if ord == better => {
                    *current = price;
                    *current_text = price_text.to_owned();
                    *current_qty = qty;
                }
                Ordering::Equal => {
                    *current_qty = match (*current_qty, qty) {
                        (Some(acc), Some(add)) => {
                            Some(acc.checked_add(add).ok_or_else(ToolError::unavailable)?)
                        }
                        (existing, None) => existing,
                        (None, add) => add,
                    };
                }
                _ => {}
            },
        }
    }
    Ok(best.map(|(_, price_text, qty)| (price_text, qty.map(amounts::plain_text))))
}

/// The best price of the real orders of one side: the highest bid or the
/// lowest ask. A demo order is never executable, so it never counts here.
pub fn best_real_price(orders: &[Value], side: &str) -> Result<Option<String>, ToolError> {
    Ok(best_real_level(orders, side)?.map(|(price, _)| price))
}

/// Exact sum of remaining quantity on one side of the slice (`"0"` when empty).
pub fn total_side_quantity(
    orders: &[Value],
    side: &str,
    real_only: bool,
) -> Result<String, ToolError> {
    let mut total = Decimal::ZERO;
    for order in orders
        .iter()
        .filter(|order| order["side"] == side && (!real_only || order["provenance"] == "REAL"))
    {
        let qty_text = order["quantity"]
            .as_str()
            .ok_or_else(ToolError::unavailable)?;
        let qty = amounts::parse_exact(qty_text).ok_or_else(ToolError::unavailable)?;
        total = total.checked_add(qty).ok_or_else(ToolError::unavailable)?;
    }
    Ok(amounts::plain_text(total))
}

/// `later - earlier` as money text; `None` when a price is absent.
pub fn difference(earlier: Option<&str>, later: Option<&str>) -> Result<Option<String>, ToolError> {
    let (Some(earlier), Some(later)) = (earlier, later) else {
        return Ok(None);
    };
    let earlier = amounts::parse_exact(earlier).ok_or_else(ToolError::unavailable)?;
    let later = amounts::parse_exact(later).ok_or_else(ToolError::unavailable)?;
    let value = later
        .checked_sub(earlier)
        .ok_or_else(ToolError::unavailable)?;
    Ok(Some(amounts::money_text(value)))
}

// ---- offers -------------------------------------------------------------------

/// The open asks of one product and window, cheapest first. Binds after the
/// shared ones: $14 delivery point ids, $15 certified only, $16 row limit.
const OFFERS_TAIL: &str = ", offers AS NOT MATERIALIZED ( \
     SELECT delivery_point_name, price_per_mt_usd, remaining_quantity_mt, acceptance_ordinal, \
     certification_scheme, provenance, \
     (coalesce(certification_declared, false) \
      AND length(btrim(coalesce(certification_scheme, ''))) > 0) AS certified \
     FROM eligible_orders WHERE delivery_point_id = ANY($14::uuid[])) \
     SELECT delivery_point_name, price_per_mt_usd::text AS price, \
     remaining_quantity_mt::text AS quantity, certification_scheme, \
     provenance::text AS provenance \
     FROM offers WHERE certified OR NOT $15::boolean \
     ORDER BY price_per_mt_usd, remaining_quantity_mt, acceptance_ordinal LIMIT $16";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindOffersArguments {
    pub summarize_supply: Option<bool>,
    pub compare_ci_with: Option<String>,
    pub market_product: String,
    pub availability_window: String,
    pub delivery_points: Option<Vec<String>>,
    pub region: Option<String>,
    pub certified_only: Option<bool>,
    pub limit: Option<u32>,
}

/// The checked search of one find_offers call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferSearch {
    pub product_id: Uuid,
    pub window: String,
    /// The searched points in catalog order: only lanes of the product.
    pub points: Vec<(Uuid, String)>,
    pub region_alias: Option<String>,
    pub certified_only: bool,
    pub limit: i64,
}

impl FindOffersArguments {
    pub fn search(
        &self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<OfferSearch, ToolError> {
        let product = policy
            .products
            .iter()
            .find(|product| product.code == self.market_product)
            .ok_or_else(|| ToolError::invalid("Use a market product code from list_markets."))?;
        let window = canonical_window(&self.availability_window, now)?;
        let limit = self.limit.unwrap_or(DEFAULT_OFFER_LIMIT);
        if !(1..=MAX_OFFER_LIMIT).contains(&limit) {
            return Err(ToolError::invalid("Use a limit from 1 to 20."));
        }
        let (requested, region_alias) = requested_points(policy, self)?;
        let points = policy
            .points
            .iter()
            .filter(|point| requested.contains(&point.name))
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

/// The point names that one request names, and the alias that it used. With
/// neither points nor a region, every delivery point is requested.
fn requested_points(
    policy: &MarketPolicy,
    args: &FindOffersArguments,
) -> Result<(Vec<String>, Option<String>), ToolError> {
    match (&args.delivery_points, &args.region) {
        (Some(_), Some(_)) => Err(ToolError::invalid(
            "Use delivery_points or region, not both.",
        )),
        (Some(names), None) => {
            let known = names
                .iter()
                .all(|name| policy.points.iter().any(|point| &point.name == name));
            if names.is_empty() || names.len() > MAX_OFFER_POINTS || !known {
                return Err(ToolError::invalid(
                    "Use 1 to 8 delivery point names from list_markets.",
                ));
            }
            Ok((names.clone(), None))
        }
        (None, Some(region)) => region_points(policy, region),
        (None, None) => {
            let all = policy
                .points
                .iter()
                .map(|point| point.name.clone())
                .collect();
            Ok((all, None))
        }
    }
}

/// The points of a catalog region or of a region alias such as ARA.
pub fn region_points(
    policy: &MarketPolicy,
    region: &str,
) -> Result<(Vec<String>, Option<String>), ToolError> {
    let alias = REGION_ALIASES
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(region.trim()));
    if let Some((alias, points)) = alias {
        let names = points.iter().map(|point| (*point).to_owned()).collect();
        return Ok((names, Some((*alias).to_owned())));
    }
    let names: Vec<String> = policy
        .points
        .iter()
        .filter(|point| point.region.eq_ignore_ascii_case(region.trim()))
        .map(|point| point.name.clone())
        .collect();
    if names.is_empty() {
        return Err(ToolError::invalid(
            "Use a region: Asia, Europe, Americas or ARA.",
        ));
    }
    Ok((names, None))
}

pub async fn find_offers(
    context: &ToolContext,
    args: FindOffersArguments,
) -> Result<ToolOutput, ToolError> {
    if args.summarize_supply == Some(true) || args.compare_ci_with.is_some() {
        return supply::read(context, args).await;
    }
    offer_page(context, args, None).await
}

/// Only a typed reply with a verified brief can influence the page by volume.
/// The ordinary find_offers tool remains a price search.
pub(in crate::desk) async fn annual_volume_offers(
    context: &ToolContext,
    scope: &AnnualAvailability,
    need: Decimal,
) -> Result<ToolOutput, ToolError> {
    let args = FindOffersArguments {
        summarize_supply: None,
        compare_ci_with: None,
        market_product: scope.market_product.clone(),
        availability_window: scope.availability_window.clone(),
        delivery_points: Some(vec![scope.delivery_point.clone()]),
        region: None,
        certified_only: Some(false),
        limit: Some(MAX_OFFER_LIMIT),
    };
    offer_page(context, args, Some(need)).await
}

async fn offer_page(
    context: &ToolContext,
    args: FindOffersArguments,
    need: Option<Decimal>,
) -> Result<ToolOutput, ToolError> {
    let search = args.search(&context.app.policy, context.now)?;
    let app = context.app.clone();
    let now = context.now;
    let actor = context.actor;
    // A buyer asking again about a calendar offer should get a fresh read
    // of the same kind of supply, even if the original ask disappeared.
    let query_search = search.clone();
    let (rows, annual_screen) = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            // Include updates committed while the brief reference was verified.
            let now = if need.is_some() { Utc::now() } else { now };
            if let Some((offers, max_age_minutes)) =
                annual::screened_offers(conn, &app, actor, now, &query_search, need).await?
            {
                let mut rows = Vec::with_capacity(offers.len());
                let mut expires_at = None;
                let as_of = Utc::now().max(now);
                for row in offers {
                    let until: DateTime<Utc> = row
                        .try_get("valid_until")
                        .map_err(|_| ApiError::internal())?;
                    if until <= as_of {
                        continue;
                    }
                    expires_at = Some(until.min(expires_at.unwrap_or(until)));
                    rows.push(offer_from_row(&row)?);
                }
                Ok((
                    rows,
                    Some(AnnualScreen {
                        as_of,
                        max_age_minutes,
                        expires_at,
                    }),
                ))
            } else if need.is_some() {
                // Never broaden a brief reply to an unscreened book.
                Err(ApiError::internal())
            } else {
                Ok((select_offers(conn, &app, &query_search, now).await?, None))
            }
        })
    })
    .await?;
    let artifact_rows: Vec<OfferRow> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| OfferRow {
            is_cheapest: index == 0,
            ..row.clone()
        })
        .collect();
    let searched_points: Vec<String> = search.points.iter().map(|(_, name)| name.clone()).collect();
    let mut content = json!({
        "market_product": args.market_product,
        "availability_window": search.window,
        "searched_points": searched_points,
        "region_alias_used": search.region_alias,
        "certified_only": search.certified_only,
        "offer_count": artifact_rows.len(),
        "offers": artifact_rows,
    });
    if let Some(screen) = &annual_screen {
        content["annual_screen"] = json!(screen);
    } else if let [port] = searched_points.as_slice()
        && !search.certified_only
        && !artifact_rows.iter().any(|r| r.executable)
    {
        liquidity::attach(
            context,
            &args.market_product,
            port,
            &search.window,
            &mut content,
        )
        .await;
    }
    let screen = search_view(
        &args.market_product,
        &search.window,
        artifact_rows.first().map(|row| row.delivery_point.as_str()),
        &searched_points,
    );
    let artifact = DeskArtifact::OfferTable {
        artifact_id: Uuid::new_v4(),
        market_product: args.market_product,
        availability_window: search.window,
        searched_points,
        region_alias_used: search.region_alias,
        certified_only: search.certified_only,
        rows: artifact_rows,
        annual_screen,
    };
    Ok(ToolOutput::with_artifact(content, artifact).showing(screen))
}

async fn select_offers(
    conn: &mut PgConnection,
    app: &AppState,
    search: &OfferSearch,
    now: DateTime<Utc>,
) -> Result<Vec<OfferRow>, ApiError> {
    if search.points.is_empty() {
        return Ok(Vec::new());
    }
    let query = order_query_sql(OFFERS_TAIL);
    let filters = PublicOrderFilters {
        side: Some("ASK"),
        product_id: Some(search.product_id),
        availability_window: Some(&search.window),
        ..Default::default()
    };
    let point_ids: Vec<Uuid> = search.points.iter().map(|(id, _)| *id).collect();
    let rows = bind_order_query(
        &query,
        &app.policy,
        &VisibilityClock::at(now),
        &app.config,
        &filters,
    )
    .map_err(|_| ApiError::internal())?
    .bind(point_ids)
    .bind(search.certified_only)
    .bind(search.limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    rows.iter().map(offer_from_row).collect()
}

/// One offer: no organization, owner or order identifier.
fn offer_from_row(row: &sqlx::postgres::PgRow) -> Result<OfferRow, ApiError> {
    let read_error = |_| ApiError::internal();
    let provenance: String = row.try_get("provenance").map_err(read_error)?;
    let (provenance, executable) = match provenance.as_str() {
        "REAL" => (Provenance::Live, true),
        "DEMO" => (Provenance::Demo, false),
        _ => return Err(ApiError::internal()),
    };
    Ok(OfferRow {
        delivery_point: row.try_get("delivery_point_name").map_err(read_error)?,
        price_usd_per_mt: row.try_get("price").map_err(read_error)?,
        quantity_mt: row.try_get("quantity").map_err(read_error)?,
        certification_scheme: row.try_get("certification_scheme").map_err(read_error)?,
        provenance,
        executable,
        is_cheapest: false,
    })
}

// ---- bids ---------------------------------------------------------------------

/// The open bids of one product and window, highest price first.
/// Binds after the shared ones: $14 delivery point ids, $15 row limit.
const BIDS_TAIL: &str = "SELECT delivery_point_name, price_per_mt_usd::text AS price, \
     remaining_quantity_mt::text AS quantity, provenance::text AS provenance \
     FROM eligible_orders WHERE delivery_point_id = ANY($14::uuid[]) \
     ORDER BY price_per_mt_usd DESC, remaining_quantity_mt DESC, acceptance_ordinal LIMIT $15";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindBidsArguments {
    pub market_product: String,
    pub availability_window: String,
    pub delivery_points: Option<Vec<String>>,
    pub region: Option<String>,
    pub limit: Option<u32>,
}

impl FindBidsArguments {
    pub fn search(
        &self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<OfferSearch, ToolError> {
        FindOffersArguments {
            summarize_supply: None,
            compare_ci_with: None,
            market_product: self.market_product.clone(),
            availability_window: self.availability_window.clone(),
            delivery_points: self.delivery_points.clone(),
            region: self.region.clone(),
            certified_only: None,
            limit: self.limit,
        }
        .search(policy, now)
    }
}

pub async fn find_bids(
    context: &ToolContext,
    args: FindBidsArguments,
) -> Result<ToolOutput, ToolError> {
    let search = args.search(&context.app.policy, context.now)?;
    let app = context.app.clone();
    let now = context.now;
    let query_search = search.clone();
    let rows = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move { select_bids(conn, &app, &query_search, now).await })
    })
    .await?;
    let bids: Vec<Value> = rows
        .into_iter()
        .enumerate()
        .map(|(index, mut row)| {
            row["is_best"] = json!(index == 0);
            row
        })
        .collect();
    let searched_points: Vec<String> = search.points.iter().map(|(_, name)| name.clone()).collect();
    let screen = search_view(
        &args.market_product,
        &search.window,
        bids.first().and_then(|bid| bid["delivery_point"].as_str()),
        &searched_points,
    );
    let mut content = json!({
        "market_product": args.market_product,
        "availability_window": search.window,
        "searched_points": searched_points,
        "region_alias_used": search.region_alias,
        "bid_count": bids.len(),
        "bids": bids,
    });
    if let [port] = searched_points.as_slice()
        && !bids.iter().any(|r| r["executable"] == true)
    {
        liquidity::attach(
            context,
            &args.market_product,
            port,
            &search.window,
            &mut content,
        )
        .await;
    }
    Ok(ToolOutput::content(content).showing(screen))
}

async fn select_bids(
    conn: &mut PgConnection,
    app: &AppState,
    search: &OfferSearch,
    now: DateTime<Utc>,
) -> Result<Vec<Value>, ApiError> {
    if search.points.is_empty() {
        return Ok(Vec::new());
    }
    let query = order_query_sql(BIDS_TAIL);
    let filters = PublicOrderFilters {
        side: Some("BID"),
        product_id: Some(search.product_id),
        availability_window: Some(&search.window),
        ..Default::default()
    };
    let point_ids: Vec<Uuid> = search.points.iter().map(|(id, _)| *id).collect();
    let rows = bind_order_query(
        &query,
        &app.policy,
        &VisibilityClock::at(now),
        &app.config,
        &filters,
    )
    .map_err(|_| ApiError::internal())?
    .bind(point_ids)
    .bind(search.limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    rows.iter().map(bid_from_row).collect()
}

fn bid_from_row(row: &sqlx::postgres::PgRow) -> Result<Value, ApiError> {
    let read_error = |_| ApiError::internal();
    let provenance_raw: String = row.try_get("provenance").map_err(read_error)?;
    let (provenance, executable) = match provenance_raw.as_str() {
        "REAL" => (Provenance::Live, true),
        "DEMO" => (Provenance::Demo, false),
        _ => return Err(ApiError::internal()),
    };
    Ok(json!({
        "delivery_point": row.try_get::<String, _>("delivery_point_name").map_err(read_error)?,
        "price_usd_per_mt": row.try_get::<String, _>("price").map_err(read_error)?,
        "quantity_mt": row.try_get::<String, _>("quantity").map_err(read_error)?,
        "provenance": provenance,
        "executable": executable,
        "is_best": false,
    }))
}

// ---- two slices ---------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompareSlicesArguments {
    pub market_product: String,
    pub point_a: String,
    pub window_a: String,
    pub point_b: String,
    pub window_b: Option<String>,
}

pub async fn compare_slices(
    context: &ToolContext,
    args: CompareSlicesArguments,
) -> Result<ToolOutput, ToolError> {
    let window_b = args
        .window_b
        .clone()
        .unwrap_or_else(|| args.window_a.clone());
    if args.point_a == args.point_b && args.window_a == window_b {
        return Err(ToolError::invalid("Compare two different slices."));
    }
    let a = read_slice(
        &context.app,
        &args.market_product,
        &args.point_a,
        &args.window_a,
        context.now,
    )
    .await?;
    let b = read_slice(
        &context.app,
        &args.market_product,
        &args.point_b,
        &window_b,
        context.now,
    )
    .await?;
    let best_bid_diff = difference(
        a.summary.best_bid_usd_per_mt.as_deref(),
        b.summary.best_bid_usd_per_mt.as_deref(),
    )?;
    let best_ask_diff = difference(
        a.summary.best_ask_usd_per_mt.as_deref(),
        b.summary.best_ask_usd_per_mt.as_deref(),
    )?;
    let benchmark_diff = difference(
        a.summary.benchmark_usd_per_mt.as_deref(),
        b.summary.benchmark_usd_per_mt.as_deref(),
    )?;
    let rev_best_bid_diff = difference(
        b.summary.best_bid_usd_per_mt.as_deref(),
        a.summary.best_bid_usd_per_mt.as_deref(),
    )?;
    let rev_best_ask_diff = difference(
        b.summary.best_ask_usd_per_mt.as_deref(),
        a.summary.best_ask_usd_per_mt.as_deref(),
    )?;
    let rev_benchmark_diff = difference(
        b.summary.benchmark_usd_per_mt.as_deref(),
        a.summary.benchmark_usd_per_mt.as_deref(),
    )?;
    let missing = missing_sides(&a.summary, &b.summary);
    let content = json!({
        "market_product": args.market_product,
        "a": {"delivery_point": args.point_a, "availability_window": a.window, "slice": a.summary},
        "b": {"delivery_point": args.point_b, "availability_window": b.window, "slice": b.summary},
        "difference_b_minus_a_usd_per_mt": {
            "best_bid": best_bid_diff,
            "best_ask": best_ask_diff,
            "benchmark": benchmark_diff,
        },
        "difference_a_minus_b_usd_per_mt": {
            "best_bid": rev_best_bid_diff,
            "best_ask": rev_best_ask_diff,
            "benchmark": rev_benchmark_diff,
        },
        "missing": missing,
    });
    let artifact = DeskArtifact::SpreadSnapshot {
        artifact_id: Uuid::new_v4(),
        market_product: args.market_product,
        point_a: args.point_a,
        window_a: a.window,
        point_b: args.point_b,
        window_b: b.window,
        slice_a: Box::new(a.summary),
        slice_b: Box::new(b.summary),
        best_bid_diff_usd: best_bid_diff,
        best_ask_diff_usd: best_ask_diff,
        benchmark_diff_usd: benchmark_diff,
        missing_side: missing,
    };
    Ok(ToolOutput::with_artifact(content, artifact))
}

/// The prices that one or both slices lack, for example `a.best_bid`.
fn missing_sides(a: &SliceLevelSummary, b: &SliceLevelSummary) -> Option<String> {
    let mut missing = Vec::new();
    for (label, slice) in [("a", a), ("b", b)] {
        let prices = [
            ("best_bid", &slice.best_bid_usd_per_mt),
            ("best_ask", &slice.best_ask_usd_per_mt),
            ("benchmark", &slice.benchmark_usd_per_mt),
        ];
        for (name, price) in prices {
            if price.is_none() {
                missing.push(format!("{label}.{name}"));
            }
        }
    }
    if missing.is_empty() {
        None
    } else {
        Some(missing.join(", "))
    }
}

// ---- market trades ------------------------------------------------------------

/// The newest trades of the period. After the shared binds: $7 the caller's
/// organization, $8 the product filter, $9 the row limit. The party
/// identifiers stay in SQL; only `yours` leaves it. Window aggregates see
/// the same filtered snapshot as the page, before its limit. The evidence
/// relation admits only REAL/REAL or DEMO/DEMO pairs.
const MARKET_TRADES_TAIL: &str = "SELECT t.market_product::text AS market_product, \
     t.delivery_point_name::text AS delivery_point, t.availability_window::text AS availability_window, \
     t.quantity_mt::text AS quantity, t.price_per_mt_usd::text AS price, t.confirmed_at, \
     t.buyer_provenance::text AS provenance, \
     $7::uuid IN (t.buyer_id, t.seller_id) AS yours, \
     count(*) OVER () AS trade_count, \
     (sum(t.quantity_mt) OVER ())::text AS total_quantity, \
     (sum(t.quantity_mt * t.price_per_mt_usd) OVER ())::text AS total_value, \
     bool_or(t.buyer_provenance='DEMO') OVER () AS any_demo \
     FROM eligible_trades AS t WHERE ($8::text IS NULL OR t.market_product = $8) \
     ORDER BY t.confirmed_at DESC, t.id DESC LIMIT $9";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketTradePeriod {
    ThisWeek,
    #[serde(rename = "last_7_days")]
    Last7Days,
}

impl MarketTradePeriod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ThisWeek => "this_week",
            Self::Last7Days => "last_7_days",
        }
    }

    /// The range that ends at `now`, in whole seconds. Weeks start on Monday
    /// 00:00 UTC.
    pub fn bounds(self, now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
        let end = now.trunc_subsecs(0);
        let start = match self {
            Self::ThisWeek => {
                let days_since_monday = i64::from(end.weekday().num_days_from_monday());
                let monday = end.date_naive() - Duration::days(days_since_monday);
                monday.and_time(NaiveTime::MIN).and_utc()
            }
            Self::Last7Days => end - Duration::days(7),
        };
        (start, end)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketTradesArguments {
    pub period: MarketTradePeriod,
    pub market_product: Option<String>,
    pub delivery_point: Option<String>,
}

/// The rows and totals of one trade read.
struct TradeRead {
    rows: Vec<TradeRow>,
    trade_count: i64,
    total_quantity: String,
    total_value: String,
    any_demo: bool,
}

pub async fn get_market_trades(
    context: &ToolContext,
    args: MarketTradesArguments,
) -> Result<ToolOutput, ToolError> {
    let policy = context.app.policy.clone();
    if let Some(product) = &args.market_product
        && !policy.products.iter().any(|item| &item.code == product)
    {
        return Err(ToolError::invalid(
            "Use a market product code from list_markets.",
        ));
    }
    let point_id = match &args.delivery_point {
        Some(name) => Some(
            policy
                .points
                .iter()
                .find(|point| &point.name == name)
                .map(|point| point.id)
                .ok_or_else(|| {
                    ToolError::invalid("Use a delivery point name from list_markets.")
                })?,
        ),
        None => None,
    };
    let (start, end) = args.period.bounds(context.now);
    let organization_id = context.actor.organization_id;
    let product = args.market_product.clone();
    let read = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            let filters = TradeEvidenceFilters {
                confirmed_since: Some(start),
                confirmed_before: Some(end),
                delivery_point_id: point_id,
                ..Default::default()
            };
            read_trades(conn, &policy, &filters, organization_id, product).await
        })
    })
    .await?;
    let timestamp = |time: DateTime<Utc>| time.to_rfc3339_opts(SecondsFormat::Secs, true);
    let trade_count = u32::try_from(read.trade_count).map_err(|_| ToolError::unavailable())?;
    let content = json!({
        "period": args.period.as_str(),
        "period_start": timestamp(start),
        "period_end": timestamp(end),
        "applied_filters": {
            "market_product": args.market_product,
            "delivery_point": args.delivery_point,
        },
        "trade_count": trade_count,
        "total_quantity_mt": read.total_quantity,
        "total_value_usd": read.total_value,
        "shown_trades": read.rows.len(),
        "includes_demo_trades": read.any_demo,
        "trades": read.rows,
    });
    let artifact = DeskArtifact::TradeDigest {
        artifact_id: Uuid::new_v4(),
        period: args.period.as_str().to_owned(),
        period_start: timestamp(start),
        period_end: timestamp(end),
        trade_count,
        total_quantity_mt: read.total_quantity,
        total_value_usd: Some(read.total_value),
        includes_demo_trades: Some(read.any_demo),
        trades: read.rows,
    };
    Ok(ToolOutput::with_artifact(content, artifact))
}

async fn read_trades(
    conn: &mut PgConnection,
    policy: &MarketPolicy,
    filters: &TradeEvidenceFilters<'_>,
    organization_id: Uuid,
    product: Option<String>,
) -> Result<TradeRead, ApiError> {
    let trades_sql = trade_query_sql(MARKET_TRADES_TAIL);
    let rows = bind_trade_query(&trades_sql, policy, filters)
        .map_err(|_| ApiError::internal())?
        .bind(organization_id)
        .bind(product)
        .bind(MAX_TRADES)
        .fetch_all(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
    let Some(totals) = rows.first() else {
        return Ok(TradeRead {
            rows: Vec::new(),
            trade_count: 0,
            total_quantity: amounts::plain_text(Decimal::ZERO),
            total_value: amounts::money_text(Decimal::ZERO),
            any_demo: false,
        });
    };
    let total_quantity: String = totals
        .try_get("total_quantity")
        .map_err(|_| ApiError::internal())?;
    let total_quantity = amounts::parse_exact(&total_quantity).ok_or_else(ApiError::internal)?;
    let total_value: String = totals
        .try_get("total_value")
        .map_err(|_| ApiError::internal())?;
    let total_value = amounts::parse_exact(&total_value).ok_or_else(ApiError::internal)?;
    Ok(TradeRead {
        rows: rows.iter().map(trade_from_row).collect::<Result<_, _>>()?,
        trade_count: totals
            .try_get("trade_count")
            .map_err(|_| ApiError::internal())?,
        total_quantity: amounts::plain_text(total_quantity),
        total_value: amounts::money_text(total_value),
        any_demo: totals
            .try_get("any_demo")
            .map_err(|_| ApiError::internal())?,
    })
}

fn trade_from_row(row: &sqlx::postgres::PgRow) -> Result<TradeRow, ApiError> {
    let read_error = |_| ApiError::internal();
    let quantity: String = row.try_get("quantity").map_err(read_error)?;
    let price: String = row.try_get("price").map_err(read_error)?;
    let quantity_value = amounts::parse_exact(&quantity).ok_or_else(ApiError::internal)?;
    let price_value = amounts::parse_exact(&price).ok_or_else(ApiError::internal)?;
    let value = amounts::product(quantity_value, price_value).ok_or_else(ApiError::internal)?;
    let traded_at: DateTime<Utc> = row.try_get("confirmed_at").map_err(read_error)?;
    let provenance = match row.try_get::<&str, _>("provenance").map_err(read_error)? {
        "REAL" => Provenance::Live,
        "DEMO" => Provenance::Demo,
        _ => return Err(ApiError::internal()),
    };
    Ok(TradeRow {
        market_product: row.try_get("market_product").map_err(read_error)?,
        delivery_point: row.try_get("delivery_point").map_err(read_error)?,
        availability_window: row.try_get("availability_window").map_err(read_error)?,
        price_usd_per_mt: price,
        quantity_mt: amounts::plain_text(quantity_value),
        value_usd: amounts::money_text(value),
        traded_at: traded_at.to_rfc3339_opts(SecondsFormat::Secs, true),
        is_yours: row.try_get("yours").map_err(read_error)?,
        provenance: Some(provenance),
    })
}

/// The canonical window of `text`, or a refusal the model can correct.
pub fn canonical_window(text: &str, now: DateTime<Utc>) -> Result<String, ToolError> {
    crate::market::windows::normalize_window(text, now.date_naive())
        .map_err(|_| ToolError::invalid("Use a window: SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::tools::screen::pair_without_market;
    use chrono::TimeZone;

    fn policy() -> MarketPolicy {
        serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap()
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 3, 10, 30, 15).unwrap()
    }

    #[test]
    fn distinguish_indicative_rows_from_live_or_unrelated_reads() {
        let indicative = |mut value: Value| {
            value["market_product"] = json!("bio-methanol");
            has_indicative_price(&value)
        };
        for fields in [
            json!({"provenance":"MIXED"}),
            json!({"slice":{"demo_status":"DEMO_ONLY"}}),
            json!({"a":{"slice":{"demo_status":"MIXED"}}}),
            json!({"b":{"slice":{"benchmark_usd_per_mt":"915.75"}}}),
            json!({"bids":[{"executable":true},{"executable":false}]}),
            json!({"offers":[{"provenance":"DEMO"},{"provenance":"LIVE"}]}),
        ] {
            assert!(indicative(fields));
        }
        assert!(!indicative(
            json!({"provenance":"LIVE","slice":{"demo_status":"REAL_ONLY"}})
        ));
        assert!(!indicative(
            json!({"offers":[{"provenance":"LIVE","executable":true}]})
        ));
        assert!(!has_indicative_price(
            &json!({"provenance":"DEMO","note":"check"})
        ));
    }

    #[test]
    fn a_search_shows_the_market_of_its_best_order_or_its_only_point() {
        let points = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        };
        let market = |point: &str| {
            Some(ScreenView::Market {
                market_product: "B100".to_owned(),
                delivery_point: point.to_owned(),
                availability_window: "SPOT".to_owned(),
            })
        };
        let both = points(&["Singapore", "Rotterdam"]);
        assert_eq!(
            search_view("B100", "SPOT", Some("Rotterdam"), &both),
            market("Rotterdam")
        );
        assert_eq!(
            search_view("B100", "SPOT", None, &points(&["Singapore"])),
            market("Singapore")
        );
        assert_eq!(search_view("B100", "SPOT", None, &both), None);
        assert_eq!(search_view("B100", "SPOT", None, &[]), None);
    }

    #[test]
    fn a_product_has_a_market_only_on_its_lanes() {
        let (closed, closed_at) = pair_without_market(&policy());
        for (product, point, expected) in [
            ("B100", "Singapore", true),
            (closed.as_str(), closed_at.as_str(), false),
            ("NOPE", "Singapore", false),
            ("B100", "Atlantis", false),
        ] {
            assert_eq!(
                has_market(&policy(), product, point),
                expected,
                "{product} {point}"
            );
        }
    }

    fn offer_args() -> FindOffersArguments {
        FindOffersArguments {
            summarize_supply: None,
            compare_ci_with: None,
            market_product: "B100".to_owned(),
            availability_window: "SPOT".to_owned(),
            delivery_points: None,
            region: None,
            certified_only: None,
            limit: None,
        }
    }

    #[test]
    fn tool_source_distinguishes_mixed_empty_and_benchmark() {
        assert_eq!(slice_source(DemoStatus::Mixed, true).0, "MIXED");
        assert_eq!(slice_source(DemoStatus::Empty, false).0, "EMPTY");
        assert_eq!(slice_source(DemoStatus::Empty, true).0, "BENCHMARK");
    }

    #[test]
    fn ara_searches_rotterdam_and_reports_the_alias() {
        let args = FindOffersArguments {
            region: Some("ara".to_owned()),
            ..offer_args()
        };
        let search = args.search(&policy(), now()).unwrap();
        let names: Vec<&str> = search
            .points
            .iter()
            .map(|(_, name)| name.as_str())
            .collect();
        assert_eq!(names, ["Rotterdam"]);
        assert_eq!(search.region_alias.as_deref(), Some("ARA"));
        assert_eq!(search.limit, i64::from(DEFAULT_OFFER_LIMIT));
    }

    #[test]
    fn offer_searches_refuse_ambiguous_or_unknown_points() {
        let both = FindOffersArguments {
            region: Some("Asia".to_owned()),
            delivery_points: Some(vec!["Singapore".to_owned()]),
            ..offer_args()
        };
        assert!(both.search(&policy(), now()).is_err());
        let unknown = FindOffersArguments {
            region: Some("Atlantis".to_owned()),
            ..offer_args()
        };
        assert!(unknown.search(&policy(), now()).is_err());
        let too_many = FindOffersArguments {
            limit: Some(21),
            ..offer_args()
        };
        assert!(too_many.search(&policy(), now()).is_err());
        let asia = FindOffersArguments {
            region: Some("Asia".to_owned()),
            ..offer_args()
        };
        assert_eq!(asia.search(&policy(), now()).unwrap().points.len(), 4);
    }

    #[test]
    fn best_real_prices_ignore_demo_orders_and_compare_exactly() {
        let orders = vec![
            json!({"side": "ASK", "price": "748.00", "provenance": "REAL"}),
            json!({"side": "ASK", "price": "700.00", "provenance": "DEMO"}),
            json!({"side": "ASK", "price": "747.99", "provenance": "REAL"}),
            json!({"side": "BID", "price": "720.10", "provenance": "REAL"}),
            json!({"side": "BID", "price": "720.9", "provenance": "REAL"}),
        ];
        assert_eq!(
            best_real_price(&orders, "ASK").unwrap().as_deref(),
            Some("747.99")
        );
        assert_eq!(
            best_real_price(&orders, "BID").unwrap().as_deref(),
            Some("720.9")
        );
        assert_eq!(best_real_price(&orders[1..2], "ASK").unwrap(), None);
    }

    #[test]
    fn price_checks_use_only_real_levels_and_never_create_a_card() {
        let args: SliceArguments = serde_json::from_value(json!({
            "market_product": crate::desk::test_support::product_code("Methanol", "Bio"), "delivery_point": "Singapore",
            "availability_window": "SPOT"
        }))
        .unwrap();
        assert!(args.limit_price_usd.is_none());
        let mut read = SliceRead {
            window: "SPOT".to_owned(),
            total_bid_quantity_mt: "100".to_owned(),
            total_ask_quantity_mt: "100".to_owned(),
            summary: serde_json::from_value(json!({
                "demo_status": "MIXED",
                "best_bid_usd_per_mt": "915.00", "best_ask_usd_per_mt": "925.00",
                "best_real_bid_usd_per_mt": "905.00", "best_real_ask_usd_per_mt": "944.00",
                "benchmark_usd_per_mt": "920.00",
                "bid_ask_spread_usd_per_mt": "10.00", "real_bid_ask_spread_usd_per_mt": "39.00"
            }))
            .unwrap(),
        };
        let plain = slice_output(&args, &read, None);
        assert!(plain.content.get("market_distance").is_none());
        assert_eq!(
            plain.content["slice"]["real_bid_ask_spread_usd_per_mt"],
            "39.00"
        );
        for (price, above_bid, below_ask) in [
            ("931.500", "26.50", "12.50"),
            ("950", "45.00", "-6.00"),
            ("900", "-5.00", "44.00"),
            ("905", "0.00", "39.00"),
        ] {
            let mut output = slice_output(&args, &read, Some(parse_limit_price(price).unwrap()));
            assert!(output.artifacts.is_empty() && output.proposal_ids.is_empty());
            let distance = output
                .content
                .as_object_mut()
                .unwrap()
                .remove("market_distance")
                .unwrap();
            assert_eq!(output.content, plain.content);
            assert_eq!(distance["limit_minus_best_real_bid_usd_per_mt"], above_bid);
            assert_eq!(distance["best_real_ask_minus_limit_usd_per_mt"], below_ask);
        }
        read.summary.best_real_bid_usd_per_mt = None;
        read.summary.real_bid_ask_spread_usd_per_mt = None;
        let mixed = slice_output(&args, &read, None);
        let levels = &mixed.content["slice"];
        assert_eq!(levels["bid_ask_spread_usd_per_mt"], "10.00");
        assert_eq!(
            levels.get("real_bid_ask_spread_usd_per_mt"),
            Some(&Value::Null)
        );
        read.summary.best_real_ask_usd_per_mt = None;
        read.summary.demo_status = DemoStatus::DemoOnly;
        let missing = read.limit_distances(parse_limit_price("950").unwrap());
        assert_eq!(missing["best_real_bid_usd_per_mt"], Value::Null);
        assert_eq!(missing["limit_minus_best_real_bid_usd_per_mt"], Value::Null);
        assert_eq!(missing["best_real_ask_minus_limit_usd_per_mt"], Value::Null);
        for invalid in ["0", "-1", "100000.01", "1e3", "950.005", ""] {
            assert!(parse_limit_price(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn differences_are_exact_money_text() {
        assert_eq!(
            difference(Some("720.10"), Some("748.00"))
                .unwrap()
                .as_deref(),
            Some("27.90")
        );
        assert_eq!(
            difference(Some("0.30"), Some("0.10")).unwrap().as_deref(),
            Some("-0.20")
        );
        assert_eq!(difference(None, Some("748.00")).unwrap(), None);
    }

    #[test]
    fn missing_sides_name_each_absent_price() {
        let full = SliceLevelSummary {
            demo_status: DemoStatus::RealOnly,
            best_bid_usd_per_mt: Some("1".to_owned()),
            best_ask_usd_per_mt: Some("2".to_owned()),
            best_real_bid_usd_per_mt: None,
            best_real_ask_usd_per_mt: None,
            benchmark_usd_per_mt: Some("3".to_owned()),
            bid_ask_spread_usd_per_mt: None,
            real_bid_ask_spread_usd_per_mt: None,
            best_real_bid_quantity_mt: None,
            best_real_ask_quantity_mt: None,
            total_real_bid_quantity_mt: None,
            total_real_ask_quantity_mt: None,
        };
        let empty = SliceLevelSummary {
            best_bid_usd_per_mt: None,
            benchmark_usd_per_mt: None,
            ..full.clone()
        };
        assert_eq!(missing_sides(&full, &full), None);
        assert_eq!(
            missing_sides(&full, &empty).as_deref(),
            Some("b.best_bid, b.benchmark")
        );
    }

    #[test]
    fn trade_periods_end_now_and_weeks_start_on_monday() {
        let (start, end) = MarketTradePeriod::ThisWeek.bounds(now());
        assert_eq!(start, Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap());
        assert_eq!(end, now());
        let (start, _) = MarketTradePeriod::Last7Days.bounds(now());
        assert_eq!(
            start,
            Utc.with_ymd_and_hms(2026, 11, 26, 10, 30, 15).unwrap()
        );
    }

    #[test]
    fn best_real_level_and_totals_compute_depth_and_real_spread() {
        let orders = vec![
            json!({"side": "BID", "price": "920.00", "quantity": "400", "provenance": "DEMO"}),
            json!({"side": "BID", "price": "905.00", "quantity": "200", "provenance": "REAL"}),
            json!({"side": "BID", "price": "905.00", "quantity": "150", "provenance": "REAL"}),
            json!({"side": "BID", "price": "890.00", "quantity": "300", "provenance": "REAL"}),
            json!({"side": "ASK", "price": "944.00", "quantity": "250", "provenance": "REAL"}),
        ];
        let bid = best_real_level(&orders, "BID").unwrap();
        let ask = best_real_level(&orders, "ASK").unwrap();
        assert_eq!(bid, Some(("905.00".to_owned(), Some("350".to_owned()))));
        assert_eq!(ask, Some(("944.00".to_owned(), Some("250".to_owned()))));
        assert_eq!(
            difference(
                bid.as_ref().map(|(p, _)| p.as_str()),
                ask.as_ref().map(|(p, _)| p.as_str()),
            )
            .unwrap()
            .as_deref(),
            Some("39.00")
        );
        assert_eq!(total_side_quantity(&orders, "BID", true).unwrap(), "650");
        assert_eq!(total_side_quantity(&orders, "BID", false).unwrap(), "1050");
        assert_eq!(total_side_quantity(&orders, "ASK", true).unwrap(), "250");
    }

    #[test]
    fn list_markets_reports_compliant_cost_products() {
        let out = list_markets(ListMarketsArguments {}).unwrap();
        let supported = out.content["compliant_cost_products"].as_array().unwrap();
        let bio_methanol = crate::desk::test_support::product_code("Methanol", "Bio");
        let ucome = crate::desk::test_support::product_code("FAME", "UCOME");
        assert!(supported.contains(&json!(bio_methanol)));
        assert!(supported.contains(&json!(ucome)));
        assert!(!supported.contains(&json!("VLSFO")));
    }

    #[test]
    fn find_bids_arguments_validate_points_and_region_aliases() {
        let ara = FindBidsArguments {
            market_product: "B100".to_owned(),
            availability_window: "SPOT".to_owned(),
            delivery_points: None,
            region: Some("ARA".to_owned()),
            limit: None,
        };
        let search = ara.search(&policy(), now()).unwrap();
        assert_eq!(search.region_alias.as_deref(), Some("ARA"));
        let conflict = FindBidsArguments {
            delivery_points: Some(vec!["Rotterdam".to_owned()]),
            ..ara
        };
        assert!(conflict.search(&policy(), now()).is_err());
    }
}
