//! Two user quotes are enough for a delivered premium. The economics of
//! the hedge (entry, covered size, fixings) belong to check_hedge instead.
use super::{ToolError, ToolOutput, hedge::MatchedQuotes};
use crate::desk::amounts::{parse_exact, plain_text};
use regex::Regex;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub const CHECK: (&str, &str) = (
    "One-off comparison of a delivered fuel price and a swap sale bid in USD/mt, including hypothetical or expired quotes. A target returns both the swap exit threshold at fixed delivered cost and the delivered ceiling at fixed swap bid. Use check_voyage for a fresh pair on a saved voyage. At the last checked costs send only exit_bid_usd_per_mt. For a waiver quote the buyer in cost_change_quote and set other_costs_usd_per_mt to 0. For new prices specify delivery once, plus any extra costs. No lookup, watch change or trade.",
    r#"{"type":"object","properties":{
        "delivered_usd_per_mt":{"type":"string","description":"Delivered fuel cost supplied by the buyer. Omit if supplying a fuel-only price."},
        "fuel_usd_per_mt":{"type":"string","description":"Fuel-only price. Requires separate delivery."},
        "delivery_usd_per_mt":{"type":"string","description":"Delivery excluded from the fuel-only quote."},
        "other_costs_usd_per_mt":{"type":"string","description":"Additional charges. For a quoted waiver supply 0 explicitly."},
        "exit_bid_usd_per_mt":{"type":"string","description":"External swap sale bid for comparison."},
        "cost_change_quote":{"type":"string","description":"To waive separate fees, set other_costs_usd_per_mt to zero and quote the buyer's exact words waiving them. Delivery stays included."},
        "target_usd_per_mt":{"type":"string","description":"Maximum signed spread requested by the buyer."},
        "target_comparator":{"type":"string","enum":["lt","lte"],"description":"lt for below, lte for at most. Defaults to lte."}
    },"required":["exit_bid_usd_per_mt"],"additionalProperties":false}"#,
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Quotes {
    delivered_usd_per_mt: Option<String>,
    fuel_usd_per_mt: Option<String>,
    delivery_usd_per_mt: Option<String>,
    other_costs_usd_per_mt: Option<String>,
    exit_bid_usd_per_mt: String,
    cost_change_quote: Option<String>,
    target_usd_per_mt: Option<String>,
    target_comparator: Option<String>,
}

impl Quotes {
    fn prices(&self) -> Result<MatchedQuotes, ToolError> {
        let (ask, delivery) = match (
            self.delivered_usd_per_mt.as_deref(),
            self.fuel_usd_per_mt.as_deref(),
            self.delivery_usd_per_mt.as_deref(),
        ) {
            (Some(price), None, None) => (price, "0"),
            (None, Some(fuel), Some(delivery)) => (fuel, delivery),
            _ => {
                return Err(ToolError::invalid(
                    "Use the delivered price alone, or the fuel price and the separate delivery cost.",
                ));
            }
        };
        MatchedQuotes::parse(
            ask,
            delivery,
            self.other_costs_usd_per_mt.as_deref().unwrap_or("0"),
            &self.exit_bid_usd_per_mt,
        )
    }
}

/// The last trusted result and all numeric mentions in the
/// current message. Applies only to this hypothetical comparison.
#[derive(Clone, Copy)]
pub(in crate::desk) struct FollowUp<'a> {
    pub previous: &'a Value,
    // Historical comparison only. This cannot supply a price or position.
    pub historical: Option<&'a Value>,
    pub bid: Option<&'a str>,
    pub quoted: &'a [Decimal],
    pub source: &'a str,
}

fn decimal(value: &Value) -> Option<Decimal> {
    value.as_str().and_then(parse_exact)
}

// Keep the buyer's quoted currency and unit. A price quoted as a total
// cannot be deducted from a per-tonne cost. A question about the total
// after comparing two rates is still fine.
fn incompatible_rate(source: &str) -> bool {
    static EXPLICIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?ix)[€£¥￥]|人民币|欧元|英镑|日元|新币|美分|总价|整船价|包干价|",
            r"\b(?:eur|gbp|cny|sgd|cad|aud|jpy|hkd|krw|idr|myr|chf|inr|rmb|cents?)\b|",
            r"\d\s*(?:usd|dollars?)?\s*(?:total|flat|lump[\s-]*sum)\b|",
            r"\b(?:total|flat|lump[\s-]*sum)\s+(?:of\s+)?(?:usd\s*|\$)?\d"
        ))
        .unwrap()
    });
    crate::desk::amounts::other_unit(source) || EXPLICIT.is_match(source)
}

/// Describe a single number used in a one-off comparison. Its role came
/// from that calculation. Only the buyer can say which price they meant.
pub(in crate::desk) fn single_price_update(
    quote: &Value,
    prior: &Value,
    text: &str,
) -> Option<Value> {
    if incompatible_rate(text) {
        return None;
    }
    let text = text.to_ascii_lowercase();
    let mut mentioned = crate::desk::amounts::quoted_numbers(&text);
    let amount = mentioned.next()?;
    let fuel = decimal(&quote["physical_ask_usd_per_mt"])?;
    let delivery = decimal(&quote["delivery_usd_per_mt"])?;
    let bid = decimal(&quote["exit_bid_usd_per_mt"])?;
    let costs = prior.get("earlier_costs").unwrap_or(prior);
    if mentioned.next().is_some()
        || amount == fuel
        || amount == bid
        || amount == fuel.checked_add(delivery)?
        || decimal(&costs["other_costs_usd_per_mt"])? != decimal(&quote["other_costs_usd_per_mt"])?
    {
        return None;
    }
    let delivered = decimal(&costs["delivered_usd_per_mt"])?;
    let used_bid = decimal(&prior["exit_bid_usd_per_mt"])?;
    let used_as = if used_bid == bid && delivered == amount.checked_add(delivery)? {
        "fuel_usd_per_mt"
    } else if used_bid == bid && delivered == amount {
        "delivered_usd_per_mt"
    } else if used_bid == amount && delivered == fuel.checked_add(delivery)? {
        "exit_bid_usd_per_mt"
    } else {
        return None;
    };
    Some(json!({
        "amount_usd_per_mt":plain_text(amount), "used_as":used_as,
        "before":{"fuel_usd_per_mt":plain_text(fuel),"delivery_usd_per_mt":plain_text(delivery),
            "exit_bid_usd_per_mt":plain_text(bid)}
    }))
}

impl FollowUp<'_> {
    // A one-off with a target keeps the checked costs separately.
    // Its historical reference never supplies prices or a position.
    fn costs(&self) -> &Value {
        if self.previous["saved_as_voyage_check"] == false
            && self.previous["delivered_usd_per_mt"].is_string()
        {
            self.previous
        } else {
            &self.previous["earlier_costs"]
        }
    }

    // Quantities, targets, bids and brokerage can all appear in one
    // question. None gives the calculator a new price for the fuel.
    fn same_physical(self, bid: Decimal, fees: Option<Decimal>) -> bool {
        let known = [
            Some(bid),
            fees,
            decimal(&self.previous["quantity_mt"]),
            decimal(&self.previous["target_usd_per_mt"]),
            decimal(&self.costs()["other_costs_usd_per_mt"]),
        ];
        self.quoted
            .iter()
            .all(|value| known.contains(&Some(*value)))
    }

    // A second mention can be an equal delivered offer. A lone bid
    // cannot settle which role that second amount plays.
    fn bid_repeated(self, bid: Decimal) -> bool {
        self.quoted.iter().filter(|n| **n == bid).nth(1).is_some()
    }

    fn known_bid(self, bid: Decimal) -> bool {
        self.quoted.contains(&bid) || decimal(&self.previous["exit_bid_usd_per_mt"]) == Some(bid)
    }

    /// Do not lose delivery or fees if the model repeats only the fuel
    /// price for a bid change. Keep the buyer's exact condition at equality.
    fn apply(self, terms: &mut Quotes) -> Result<Option<&'static str>, ToolError> {
        let mut carried = None;
        let target = &self.previous["target_usd_per_mt"];
        let condition = &self.previous["target_comparator"];
        let costs = self.costs();
        let supplied_bid = parse_exact(&terms.exit_bid_usd_per_mt);
        let supplied_fees = terms
            .other_costs_usd_per_mt
            .as_deref()
            .and_then(parse_exact);
        let same_physical = supplied_bid.is_some_and(|bid| self.same_physical(bid, supplied_fees));
        if costs.is_object() && same_physical && incompatible_rate(self.source) {
            return Err(ToolError::invalid(
                "The earlier costs are in USD per metric tonne. Confirm a matching exit bid before comparing.",
            ));
        }
        // With only an exit bid the caller can use the checked basis
        // directly. Never fill a partially supplied fuel price or delivery.
        let bid_only = terms.delivered_usd_per_mt.is_none()
            && terms.fuel_usd_per_mt.is_none()
            && terms.delivery_usd_per_mt.is_none();
        if bid_only && costs.is_object() && supplied_bid.is_some_and(|bid| self.bid_repeated(bid)) {
            return Err(ToolError::invalid(
                "That price appears twice. Supply the delivered price, exit bid and charges separately if this is a new pair.",
            ));
        }
        if let (Some(bid), Some(delivered), Some(fees)) = (
            self.bid,
            costs["delivered_usd_per_mt"].as_str(),
            costs["other_costs_usd_per_mt"].as_str(),
        ) {
            carried = Some("delivered price and other costs");
            terms.exit_bid_usd_per_mt = bid.to_owned();
            terms.delivered_usd_per_mt = Some(delivered.to_owned());
            terms.fuel_usd_per_mt = None;
            terms.delivery_usd_per_mt = None;
            terms.other_costs_usd_per_mt = Some(fees.to_owned());
            if terms.target_usd_per_mt.is_some() || terms.target_comparator.is_some() {
                terms.target_usd_per_mt = target.as_str().map(str::to_owned);
                terms.target_comparator = condition.as_str().map(str::to_owned);
            }
        } else if bid_only
            && costs.is_object()
            && let Some(bid) = supplied_bid
            && same_physical
            && self.known_bid(bid)
        {
            carried = Some(if terms.other_costs_usd_per_mt.is_none() {
                "delivered price and other costs"
            } else {
                "delivered price"
            });
            terms.delivered_usd_per_mt = costs["delivered_usd_per_mt"].as_str().map(str::to_owned);
            if terms.other_costs_usd_per_mt.is_none() {
                terms.other_costs_usd_per_mt =
                    costs["other_costs_usd_per_mt"].as_str().map(str::to_owned);
            }
        }
        if bid_only && terms.delivered_usd_per_mt.is_some() && terms.target_usd_per_mt.is_none() {
            terms.target_usd_per_mt = target.as_str().map(str::to_owned);
            terms.target_comparator = condition.as_str().map(str::to_owned);
        } else if terms.target_comparator.is_none()
            && let Some(requested) = terms.target_usd_per_mt.as_deref().and_then(parse_exact)
        {
            // Match only a requested threshold. An edit cannot change the
            // earlier voyage's strict limit or supply a missing target.
            let basis = std::iter::once(self.previous)
                .chain(self.historical)
                .find(|v| decimal(&v["target_usd_per_mt"]) == Some(requested));
            terms.target_comparator = basis
                .and_then(|v| v["target_comparator"].as_str())
                .map(str::to_owned);
        }
        Ok(carried)
    }

    /// A buyer can waive a fee in words. Preserve their wording for the
    /// verifier and check the bid independently of the change in costs.
    fn cost_change<'a>(self, phrase: Option<&'a str>, facts: &Value) -> Option<&'a str> {
        let change = phrase?.trim();
        if self.bid.is_some() || change.is_empty() || !self.source.contains(change) {
            return None;
        }
        let costs = self.costs();
        let delivered = decimal(&costs["delivered_usd_per_mt"])?;
        let fees = decimal(&costs["other_costs_usd_per_mt"])?;
        // A quoted waiver of a separate charge cannot also discount
        // the physical leg, change the exit price or add a new fee.
        if decimal(&facts["delivered_usd_per_mt"]) != Some(delivered)
            || fees.is_zero()
            || decimal(&facts["other_costs_usd_per_mt"]) != Some(Decimal::ZERO)
        {
            return None;
        }
        let bid = decimal(&facts["exit_bid_usd_per_mt"])?;
        self.known_bid(bid).then_some(change)
    }

    // A clarification can put the buyer's number on the other leg.
    // Accept only that substitution, with all other terms explicit.
    fn reassigns_price(self, facts: &Value) -> bool {
        let update = &self.previous["single_price_update"];
        let original = &update["before"];
        let amount = &update["amount_usd_per_mt"];
        let (fuel, bid) = match update["used_as"].as_str() {
            Some("fuel_usd_per_mt" | "delivered_usd_per_mt") => {
                (&original["fuel_usd_per_mt"], amount)
            }
            Some("exit_bid_usd_per_mt") => (amount, &original["exit_bid_usd_per_mt"]),
            _ => return false,
        };
        decimal(&facts["fuel_usd_per_mt"]) == decimal(fuel)
            && decimal(&facts["delivery_usd_per_mt"]) == decimal(&original["delivery_usd_per_mt"])
            && decimal(&facts["exit_bid_usd_per_mt"]) == decimal(bid)
            && decimal(&facts["other_costs_usd_per_mt"])
                == decimal(&self.costs()["other_costs_usd_per_mt"])
            && (facts["target_usd_per_mt"].is_null()
                || (decimal(&facts["target_usd_per_mt"])
                    == decimal(&self.previous["target_usd_per_mt"])
                    && facts["target_comparator"] == self.previous["target_comparator"]))
            && !incompatible_rate(self.source)
    }

    /// Keep unsupported reconstructions out of verifier evidence. Free-form
    /// questions can include other changes, so never substitute terms there.
    fn contradicts(self, facts: &Value) -> bool {
        if !self.previous["spread_usd_per_mt"].is_string() {
            return false;
        }
        let costs = self.costs();
        let delivery_changed = costs.is_object()
            && decimal(&facts["delivered_usd_per_mt"]) != decimal(&costs["delivered_usd_per_mt"]);
        let fees = decimal(&facts["other_costs_usd_per_mt"]);
        let fees_changed = costs.is_object()
            && fees.unwrap_or_default()
                != decimal(&costs["other_costs_usd_per_mt"]).unwrap_or_default();
        if self.quoted.is_empty() {
            if self.reassigns_price(facts) {
                return false;
            }
            // A changed bid and a missing cost can cancel out in the spread.
            return delivery_changed
                || fees_changed
                || facts["spread_usd_per_mt"] != self.previous["spread_usd_per_mt"]
                || (facts["target_met"].is_boolean()
                    && facts["target_met"] != self.previous["target_met"]);
        }
        // A replacement fee can justify that fee alone. A waiver in
        // words needs the buyer's quote and is checked separately.
        costs.is_object()
            && decimal(&facts["exit_bid_usd_per_mt"]).is_some_and(|bid| {
                // Two distinct price mentions support the explicit equal
                // pair, never an arbitrary new cost or an implicit waiver.
                if self.bid_repeated(bid)
                    && decimal(&facts["delivered_usd_per_mt"]) == Some(bid)
                    && fees.is_some_and(|fee| {
                        !fees_changed || fee.is_zero() || self.quoted.contains(&fee)
                    })
                {
                    return false;
                }
                self.same_physical(bid, fees)
                    && (delivery_changed
                        || !self.known_bid(bid)
                        || (fees_changed && !fees.is_some_and(|fee| self.quoted.contains(&fee))))
            })
    }
}

fn direction(before: Decimal, after: Decimal) -> &'static str {
    match after.cmp(&before) {
        std::cmp::Ordering::Less => "better",
        std::cmp::Ordering::Greater => "worse",
        std::cmp::Ordering::Equal => "unchanged",
    }
}

/// Current minus previous at the same terms. Without a fully specified
/// pair on both sides there is no like-for-like per-tonne comparison.
pub(in crate::desk) fn compare_pair(prior: &Value, result: &Value, quote: &Value) -> Option<Value> {
    let costs = prior.get("earlier_costs").unwrap_or(prior);
    let delta = |value: &Value, old: &Value, key: &str| {
        decimal(&value[key])?
            .checked_sub(decimal(&old[key])?)
            .map(plain_text)
    };
    let before = decimal(&prior["spread_usd_per_mt"])?;
    let after = decimal(&result["spread_usd_per_mt"])?;
    let change = after.checked_sub(before)?;
    Some(json!({
        "earlier_exit_bid_usd_per_mt":prior["exit_bid_usd_per_mt"],
        "earlier_spread_usd_per_mt":plain_text(before),
        "current_spread_usd_per_mt":plain_text(after),
        "spread_change_usd_per_mt":plain_text(change),
        "for_buyer_at_same_terms":direction(before,after),
        "delivered_change_usd_per_mt":delta(result,costs,"delivered_usd_per_mt")?,
        "exit_bid_change_usd_per_mt":delta(quote,prior,"exit_bid_usd_per_mt")?,
        "other_costs_change_usd_per_mt":delta(quote,costs,"other_costs_usd_per_mt")?,
        "basis":"Against the immediately preceding calculation only. No matched volume implied."
    }))
}

// A one-off pair has no position. If it directly follows a checked
// voyage, the change in spread also changes that hedge's effective cost
// one for one. Leave the reference conditional and out of the saved pair.
fn same_hedge(prior: &Value, change: &Value) -> Option<Value> {
    let price = decimal(&prior["effective_usd_per_mt"])?;
    let quantity = decimal(&prior["quantity_mt"])?;
    let delta = decimal(&change["spread_change_usd_per_mt"])?;
    let net = price.checked_add(delta)?;
    Some(json!({
        "vessel":prior["vessel"],"port":prior["port"],"historical_size_mt":plain_text(quantity),
        "effective_usd_per_mt":plain_text(net),
        "effective_total_usd":plain_text(net.checked_mul(quantity)?),
        "cost_change_if_same_size_usd":plain_text(delta.checked_mul(quantity)?)
    }))
}

// The buyer can ask about the original receipt after an intermediate
// answer was corrected. Compare fully quoted figures only. Even equal
// prices need separate mentions. Neither the correction nor its figures
// enter this calculation.
fn compare_receipt(input: FollowUp<'_>, facts: &Value) -> Option<Value> {
    let earlier = input.historical?;
    if incompatible_rate(input.source) {
        return None;
    }
    let mut quoted = input.quoted.to_vec();
    let mut require = |amount: Decimal| {
        if !amount.is_zero() {
            let i = quoted.iter().position(|n| *n == amount)?;
            quoted.swap_remove(i);
        }
        Some(())
    };
    if let Some(fuel) = facts.get("fuel_usd_per_mt") {
        require(decimal(fuel)?)?;
        require(decimal(&facts["delivery_usd_per_mt"])?)?;
    } else {
        require(decimal(&facts["delivered_usd_per_mt"])?)?;
    }
    require(decimal(&facts["exit_bid_usd_per_mt"])?)?;
    require(decimal(&facts["other_costs_usd_per_mt"])?)?;
    let quantity = decimal(&earlier["quantity_mt"])?;
    let before = decimal(&earlier["spread_usd_per_mt"])?;
    let after = decimal(&facts["spread_usd_per_mt"])?;
    let difference = after.checked_sub(before)?;
    Some(json!({
        "current_spread_usd_per_mt":plain_text(after),
        "historical_size_mt":plain_text(quantity),
        "vs_earlier_voyage_check":{
            "from_spread_usd_per_mt":plain_text(before),
            "spread_change_usd_per_mt":plain_text(difference),
            "cost_change_if_same_size_usd":plain_text(difference.checked_mul(quantity)?),
            "for_buyer_at_same_terms":direction(before,after)
        }
    }))
}

/// One dated check followed by a fully priced what-if. A change against
/// one can run in the opposite direction from a change against the other.
/// Neither calculation confirms today's size or supplies a missing price.
fn reference_changes(prior: &Value, item: &Value) -> Option<Value> {
    let dated = prior.get("preceding_voyage_check")?;
    let quantity = decimal(&dated["quantity_mt"])?;
    let (result, quote) = if item["input_source"] == "scenario" {
        (item, item)
    } else {
        // A different saved voyage has its own comparison.
        let watch = &item["watch"];
        if watch["vessel"] != dated["vessel"]
            || watch["port"] != dated["port"]
            || decimal(&watch["quantity_mt"])? != quantity
            || item["previous_check"]["spread_usd_per_mt"] != dated["spread_usd_per_mt"]
        {
            return None;
        }
        (&item["result"], &item["quote"])
    };
    decimal(&quote["other_costs_usd_per_mt"])?;
    let spread = decimal(&result["spread_usd_per_mt"])?;
    let bid = decimal(&quote["exit_bid_usd_per_mt"])?;
    let since_scenario = bid.checked_sub(decimal(&prior["exit_bid_usd_per_mt"])?)?;
    let since_dated =
        since_scenario.checked_add(decimal(&dated["bid_change_to_scenario_usd_per_mt"])?)?;
    // Another conversation can check the same voyage at the same spread
    // with a different bid. Both movements must identify the same pair.
    if item["input_source"] != "scenario"
        && decimal(&item["comparison"]["exit_bid_change_usd_per_mt"])? != since_dated
    {
        return None;
    }
    let changes = |point: &Value, bid_delta: Decimal| {
        let earlier = decimal(&point["spread_usd_per_mt"])?;
        let difference = spread.checked_sub(earlier)?;
        Some(json!({
            "from_spread_usd_per_mt":plain_text(earlier),
            "spread_change_usd_per_mt":plain_text(difference),
            "exit_bid_change_usd_per_mt":plain_text(bid_delta),
            "delivered_plus_other_costs_change_usd_per_mt":plain_text(difference.checked_add(bid_delta)?),
            "cost_change_if_same_size_usd":plain_text(difference.checked_mul(quantity)?)
        }))
    };
    Some(json!({
        "current_spread_usd_per_mt":plain_text(spread),
        "historical_size_mt":plain_text(quantity),
        "vs_earlier_voyage_check":changes(dated, since_dated)?,
        "vs_intervening_scenario":changes(prior, since_scenario)?,
    }))
}

pub(in crate::desk) fn add_reference_changes(prior: &Value, item: &mut Value) {
    if let Some(changes) = reference_changes(prior, item) {
        item["comparison_references"] = changes;
    }
}

pub(super) fn check(
    mut quotes: Quotes,
    follow_up: Option<FollowUp<'_>>,
) -> Result<ToolOutput, ToolError> {
    let carried = if let Some(prior) = follow_up {
        prior.apply(&mut quotes)?
    } else {
        None
    };
    // A quoted waiver cannot carry a nonzero fee into a chat or call.
    if quotes
        .cost_change_quote
        .as_deref()
        .is_some_and(|q| !q.trim().is_empty())
        && quotes
            .other_costs_usd_per_mt
            .as_deref()
            .and_then(parse_exact)
            != Some(Decimal::ZERO)
    {
        return Err(ToolError::invalid(
            "Set other_costs_usd_per_mt to '0' with the quoted waiver. For unchanged charges omit cost_change_quote.",
        ));
    }
    let prices = quotes.prices()?;
    let mut facts = json!({
        "input_source": "scenario",
        "provenance": "CALCULATED",
        "executable": false,
        "delivered_usd_per_mt": plain_text(prices.delivered()),
        "exit_bid_usd_per_mt": quotes.exit_bid_usd_per_mt,
        "other_costs_usd_per_mt": quotes.other_costs_usd_per_mt,
        "spread_before_other_costs_usd_per_mt": plain_text(prices.spread_before_other_costs()),
        "spread_usd_per_mt": plain_text(prices.spread()),
        "basis": if quotes.other_costs_usd_per_mt.is_some() {
            "Delivered price minus exit bid plus the specified other costs."
        } else {
            "Delivered price minus exit bid. Delivery is included. No other fees were included in this calculation."
        }
    });
    if let Some(basis) = carried {
        facts["assumed_unchanged_from_previous_pair"] = json!(basis);
    }
    if let Some(raw) = quotes.target_usd_per_mt.as_deref() {
        let strict = match quotes.target_comparator.as_deref() {
            Some("lt") => true,
            Some("lte") | None => false,
            _ => return Err(ToolError::invalid("Use lt or lte.")),
        };
        add_target(&mut facts, &prices, parse_target(raw)?, strict);
    } else if quotes.target_comparator.is_some() {
        return Err(ToolError::invalid("Specify a target spread in USD/mt."));
    }
    // Show the inputs separately from the delivered total. The model and
    // the verifier can see where a new number went, even if it matched no
    // price. Numeric equality alone cannot determine what the buyer meant.
    if let (Some(fuel), Some(delivery)) = (&quotes.fuel_usd_per_mt, &quotes.delivery_usd_per_mt) {
        facts["fuel_usd_per_mt"] = json!(fuel);
        facts["delivery_usd_per_mt"] = json!(delivery);
    }
    if let Some(prior) = follow_up
        && prior.contradicts(&facts)
    {
        let change = prior.cost_change(quotes.cost_change_quote.as_deref(),&facts)
            .ok_or_else(|| ToolError::invalid(
                "Keep the checked costs for a new bid. Supply just the exit bid to include the checked delivery and fees. To remove a separate fee, also set other costs to zero and quote the waiver in cost_change_quote.",
            ))?;
        facts["cost_change_quote"] = json!(change);
    }
    if let Some(FollowUp {
        quoted: [amount], ..
    }) = follow_up
    {
        let fields = [
            "fuel_usd_per_mt",
            "delivery_usd_per_mt",
            "delivered_usd_per_mt",
            "exit_bid_usd_per_mt",
            "other_costs_usd_per_mt",
            "target_usd_per_mt",
        ];
        let matches = fields
            .into_iter()
            .filter(|field| {
                *field != "delivered_usd_per_mt" || quotes.delivered_usd_per_mt.is_some()
            })
            .filter(|field| decimal(&facts[*field]) == Some(*amount))
            .collect::<Vec<_>>();
        facts["follow_up_amount"] = json!({"value":plain_text(*amount),"matching_inputs":matches});
    }
    if let Some(prior) = follow_up
        && let Some(change) = compare_pair(prior.previous, &facts, &facts)
    {
        if !incompatible_rate(prior.source)
            && let Some(totals) = same_hedge(prior.previous, &change)
        {
            facts["if_same_hedge_as_last_dated_check"] = totals;
        }
        facts["vs_previous_pair"] = change;
    } else if let Some(comparison) = follow_up.and_then(|input| compare_receipt(input, &facts)) {
        facts["comparison_references"] = comparison;
    }
    Ok(ToolOutput::content(facts))
}

// The short path handles only a self-contained USD/mt quote question or
// an explicit follow-up to that question. An extra instruction, named
// vessel, unit change or mixed request stays in the ordinary tool loop.
const RATE: &str = r"(?:[0-9]{1,3},[0-9]{3}|[0-9]{1,6})(?:\.[0-9]{1,6})?";
const UNIT: &str = r"\s*(?:usd\s*)?(?:/\s*|(?:per|a)\s+)(?:mt|tonne|ton)";
static DIRECT: LazyLock<Regex> = LazyLock::new(|| {
    let en = format!(
        r"(?x:
          (?:if\s+)?(?:(?:my|the)\s+)?delivered(?:\s+(?:fuel|physical|cost|price|ask)(?:\s+price)?)?
          \s+(?:(?:costs|is|at)\s+)?\$?\s*(?P<ask>{RATE}){UNIT}
          \s*(?:[.,]\s*(?:and\s+)?|and\s+)(?:(?:my|the)\s+)?swap\s+(?:exit\s+)?bid
          \s+(?:(?:is|at)\s+)?\$?\s*(?P<bid>{RATE})(?:{UNIT})?
          (?:[,.]?\s*what(?:['’]s|\s+is)\s+(?:(?:my|the|our)\s+)?spread)?)"
    );
    let zh = format!(
        r"(?:到船价\s*(?:为|是)?\s*(?P<ask_zh>{RATE})\s*美元/吨[，,]\s*掉期(?:平仓)?买价\s*(?:为|是)?\s*(?P<bid_zh>{RATE})\s*美元/吨(?:[，,]\s*价差(?:是|为)?多少)?)"
    );
    Regex::new(&format!(r"(?i)^(?:{en}|{zh})[?？。.]?$")).unwrap()
});

static EXTRA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?ix)^
        (?:
          (?:actually[,\s]+)?(?:the\s+)?(?:barge|barge\s+fee|barging|delivery)
          \s+(?:adds|is\s+(?:another|an?\s+extra))\s+\$?\s*(?P<fee>{RATE}){UNIT}(?:\s+on\s+top)?
          (?:[.,]?\s*(?:where\s+does\s+that\s+put\s+me|what(?:['’]s|\s+is)\s+(?:my\s+|the\s+)?spread(?:\s+now)?))?
          |(?:驳船费|驳运费|配送费)(?:另加|另收|还要加)\s*(?P<fee_zh>{RATE})\s*美元/吨(?:[，,]\s*现在价差是多少)?
        )[?？。.]?$")).unwrap()
});

// A changed bid leaves the buyer's last physical terms in place. A new
// all-in delivered offer replaces *all* physical components, including a
// previously excluded barge charge.
static CHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?ix)^
        (?:
          (?:(?:my|the)\s+)?(?:(?P<swap>swap\s+(?:exit\s+)?bid)|delivered(?:\s+(?:price|ask))?)
          \s+(?:is\s+now|just\s+moved\s+to|moved\s+to|is\s+up\s+to|is\s+down\s+to)\s+\$?\s*(?P<changed>{RATE}){UNIT}
          (?:[.,]?\s*(?:where\s+does\s+that\s+put\s+me|what(?:['’]s|\s+is)\s+(?:my\s+|the\s+)?spread(?:\s+now)?))?
          |(?:(?P<swap_zh>掉期(?:平仓)?买价)|到船价)(?:现在是|改为|涨到|降到)\s*(?P<changed_zh>{RATE})\s*美元/吨(?:[，,]\s*现在价差是多少)?
        )[?？。.]?$")).unwrap()
});

static TARGET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?ix)^
        (?:
          (?:my\s+)?target\s+(?:is\s+)?(?P<strict>below\s+|under\s+)?\$?\s*(?P<target>-?{RATE}){UNIT}
          (?P<inclusive>\s+or\s+less)?[.,]?\s*
          (?:what\s+(?:swap\s+)?(?:exit\s+)?bid\s+(?:would\s+get\s+me\s+there|do\s+i\s+need))?
          |(?:目标价差|价差目标)(?P<strict_zh>低于|小于)?\s*(?P<target_zh>-?{RATE})\s*美元/吨(?:[，,]\s*掉期买价要多少)?
        )[?？。.]?$")).unwrap()
});

#[derive(Debug)]
pub(in crate::desk) struct Answer {
    pub reply: String,
    pub facts: serde_json::Value,
}

impl Answer {
    /// A numeric answer must include the actual result, not just repeat a
    /// supplied price. Spoken number words still require the normal verifier.
    pub(in crate::desk) fn could_answer(&self, text: &str) -> bool {
        static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:[0-9]{1,3}(?:,[0-9]{3})+|[0-9]+)(?:\.[0-9]+)?").unwrap()
        });
        let required = self
            .facts
            .get("exit_bid_boundary_usd_per_mt")
            .filter(|_| {
                self.facts.get("previous_spread_usd_per_mt").is_none()
                    && self.facts["exit_bid_condition"] != "any_positive"
            })
            .unwrap_or(&self.facts["spread_usd_per_mt"]);
        let Some(expected) = required
            .as_str()
            .and_then(super::super::amounts::parse_exact)
        else {
            return false;
        };
        NUMBER.find_iter(text).any(|m| {
            super::super::amounts::parse_exact(&m.as_str().replace(',', "")) == Some(expected.abs())
        }) || super::super::orchestrator::mentions_spoken_amount(&text.to_lowercase())
    }
}

/// A calculation is scoped to one exchange. Keep the original quote
/// separate from the excluded charge so a correction is added just once.
struct Scenario {
    ask: String,
    bid: String,
    barge: Option<String>,
    target: Option<(Decimal, bool)>,
    chinese: bool,
    previous_spread: Option<Decimal>,
}

fn number(c: &regex::Captures<'_>, name: &str) -> Option<String> {
    c.name(name).map(|m| m.as_str().replace(',', ""))
}

impl Scenario {
    fn initial(text: &str) -> Option<Self> {
        let c = DIRECT.captures(text.trim())?;
        let chinese = c.name("ask_zh").is_some();
        let ask = number(&c, if chinese { "ask_zh" } else { "ask" })?;
        let bid = number(&c, if chinese { "bid_zh" } else { "bid" })?;
        MatchedQuotes::parse(&ask, "0", "0", &bid).ok()?;
        Some(Self {
            ask,
            bid,
            barge: None,
            target: None,
            chinese,
            previous_spread: None,
        })
    }

    fn update(&mut self, text: &str) -> Option<()> {
        self.previous_spread = None;
        if let Some(c) = CHANGE.captures(text) {
            let prior = MatchedQuotes::parse(
                &self.ask,
                self.barge.as_deref().unwrap_or("0"),
                "0",
                &self.bid,
            )
            .ok()?;
            self.chinese = c.name("changed_zh").is_some();
            let price = number(
                &c,
                if self.chinese {
                    "changed_zh"
                } else {
                    "changed"
                },
            )?;
            if c.name("swap").is_some() || c.name("swap_zh").is_some() {
                self.bid = price;
            } else {
                self.ask = price;
                self.barge = None;
            }
            MatchedQuotes::parse(
                &self.ask,
                self.barge.as_deref().unwrap_or("0"),
                "0",
                &self.bid,
            )
            .ok()?;
            self.previous_spread = Some(prior.spread());
        } else if let Some(c) = EXTRA.captures(text) {
            // A second charge could be a new fee, or a correction of the first.
            if self.barge.is_some() {
                return None;
            }
            self.chinese = c.name("fee_zh").is_some();
            let fee = number(&c, if self.chinese { "fee_zh" } else { "fee" })?;
            MatchedQuotes::parse(&self.ask, &fee, "0", &self.bid).ok()?;
            self.barge = Some(fee);
        } else {
            let c = TARGET.captures(text)?;
            let strict = c.name("strict").is_some() || c.name("strict_zh").is_some();
            if strict && c.name("inclusive").is_some() {
                return None;
            }
            self.chinese = c.name("target_zh").is_some();
            let raw = number(&c, if self.chinese { "target_zh" } else { "target" })?;
            let value = parse_target(&raw).ok()?;
            self.target = Some((value, strict));
        }
        Some(())
    }

    fn answer(&self) -> Option<Answer> {
        let quotes = MatchedQuotes::parse(
            &self.ask,
            self.barge.as_deref().unwrap_or("0"),
            "0",
            &self.bid,
        )
        .ok()?;
        let delivered = plain_text(quotes.delivered());
        let spread = quotes.spread();
        let value = plain_text(spread);
        let mut facts = json!({
            "input_source":"scenario","provenance":"CALCULATED","executable":false,
            "quoted_usd_per_mt":self.ask,"additional_delivery_usd_per_mt":self.barge,
            "delivered_usd_per_mt":delivered,"exit_bid_usd_per_mt":self.bid,
            "spread_before_other_costs_usd_per_mt":value,"spread_usd_per_mt":value,
        });
        if let Some((target, strict)) = self.target {
            add_target(&mut facts, &quotes, target, strict);
        }
        let reply = if let Some(old) = self.previous_spread {
            let prior = plain_text(old);
            facts["previous_spread_usd_per_mt"] = json!(prior);
            facts["spread_change_usd_per_mt"] = json!(plain_text(spread - old));
            let mut result = if self.chinese {
                format!("按新报价，价差从 {prior} 变为 {value} 美元/吨。")
            } else if spread == old {
                format!("Your spread is unchanged at {value} USD/mt.")
            } else {
                let direction = if spread < old { "fell" } else { "rose" };
                format!("Your spread {direction} from {prior} to {value} USD/mt.")
            };
            if let Some((target, strict)) = self.target {
                let met = spread < target || (!strict && spread == target);
                let boundary = plain_text(quotes.bid_boundary(target));
                result.push_str(&match (self.chinese, met, strict) {
                    (true, true, _) => "已达到你的目标。".to_owned(),
                    (true, false, true) => format!("掉期买价要高于 {boundary} 美元/吨才能达标。"),
                    (true, false, false) => format!("掉期买价要达到 {boundary} 美元/吨才能达标。"),
                    (false, true, _) => " That meets your target.".to_owned(),
                    (false, false, true) => format!(" You need a swap bid above ${boundary}/mt."),
                    (false, false, false) => {
                        format!(" You need a swap bid of at least ${boundary}/mt.")
                    }
                });
            }
            result
        } else if let Some((target, strict)) = self.target {
            let boundary = quotes.bid_boundary(target);
            if boundary <= Decimal::ZERO {
                let reply = if self.chinese {
                    format!(
                        "按到船价 {delivered} 美元/吨，任何正的掉期买价都达标。当前价差为 {value} 美元/吨。"
                    )
                } else {
                    format!(
                        "Any positive swap bid meets that target at ${delivered}/mt delivered. Your spread is {value} USD/mt."
                    )
                };
                return Some(Answer { reply, facts });
            }
            let boundary = plain_text(boundary);
            let meets = spread < target || (!strict && spread == target);
            let gap = plain_text((spread - target).abs());
            if self.chinese {
                let condition = if strict { "高于" } else { "不低于" };
                format!(
                    "按到船价 {delivered} 美元/吨，掉期平仓买价要{condition} {boundary} 美元/吨。当前价差为 {value} 美元/吨。"
                )
            } else {
                let condition = if strict { "above" } else { "of at least" };
                let status = if meets {
                    "Your quoted bid already meets that target.".to_owned()
                } else if spread == target {
                    "Your quoted bid is right on the boundary.".to_owned()
                } else {
                    let qualifier = if strict { "more than " } else { "" };
                    format!("That's {qualifier}${gap}/mt above your quoted bid.")
                };
                format!(
                    "At ${delivered}/mt delivered, you need a swap bid {condition} ${boundary}/mt. {status}"
                )
            }
        } else if self.chinese {
            format!(
                "按到船价 {delivered} 减去掉期平仓买价 {}，价差是 {value} 美元/吨。",
                self.bid
            )
        } else if self.barge.is_some() {
            format!("That brings you to ${delivered}/mt delivered and a spread of {value} USD/mt.")
        } else if spread.is_zero() {
            "The quotes are equal. Your spread is $0/mt.".to_owned()
        } else {
            let relation = if spread > Decimal::ZERO {
                "above"
            } else {
                "below"
            };
            format!(
                "Your spread is {value} USD/mt. Delivered fuel is {relation} your swap exit bid."
            )
        };
        Some(Answer { reply, facts })
    }
}

pub(in crate::desk) fn followup(text: &str) -> bool {
    let text = text.trim();
    EXTRA.is_match(text) || TARGET.is_match(text) || CHANGE.is_match(text)
}

pub(in crate::desk) fn answer(earlier: &[String], text: &str) -> Option<Answer> {
    let text = text.trim();
    // A price pair can be the next detail of a broader request. Only
    // short-circuit a conversation we can reproduce from its beginning.
    let Some((first, changes)) = earlier.split_first() else {
        return Scenario::initial(text)?.answer();
    };
    if !followup(text) {
        return None;
    }
    let mut scenario = Scenario::initial(first)?;
    for follow in changes {
        scenario.update(follow.trim())?;
    }
    scenario.update(text)?;
    scenario.answer()
}

/// Conditional arithmetic for the private call reviewer. The buyer may
/// state a clear target and then ask an ambiguous question. Keep both
/// sides of the spread separate without deciding which one they meant.
pub(in crate::desk) fn target_reference(earlier: &[String], text: &str) -> Option<Value> {
    let text = text.trim();
    let target = if TARGET.is_match(text) {
        text
    } else {
        let (statement, question) = text.split_once(". ").or_else(|| text.split_once('。'))?;
        if question.contains(char::is_numeric)
            || !question.trim_end().ends_with(['?', '？'])
            || !TARGET.is_match(statement)
        {
            return None;
        }
        statement
    };
    let facts = answer(earlier, target)?.facts;
    // Present independent counterfactuals, not two simultaneous requirements.
    Some(json!({
        "input_source":"scenario", "executable":false,
        "scope":"Independent alternatives. Either one suffices. Neither identifies the intended market or a live quote. A conditional answer about one side alone is complete.",
        "target_usd_per_mt":facts["target_usd_per_mt"],
        "target_comparator":facts["target_comparator"],
        "if_swap_exit_bid_unchanged":{
            "fixed_swap_exit_bid_usd_per_mt":facts["exit_bid_usd_per_mt"],
            "delivered_cost_including_delivery_usd_per_mt":facts["delivered_cost_boundary_usd_per_mt"],
            "condition":facts["delivered_cost_condition"]
        },
        "if_delivered_cost_unchanged":{
            "fixed_delivered_including_delivery_usd_per_mt":facts["delivered_usd_per_mt"],
            "swap_exit_bid_usd_per_mt":facts["exit_bid_boundary_usd_per_mt"],
            "condition":facts["exit_bid_condition"]
        }
    }))
}

fn parse_target(raw: &str) -> Result<Decimal, ToolError> {
    super::super::amounts::parse_exact(raw)
        .map(|v| v.normalize())
        .filter(|v| v.abs() <= super::super::amounts::MAX_PRICE_USD && v.scale() <= 6)
        .ok_or_else(|| {
            ToolError::invalid("Use a signed target in USD/mt with up to six decimal places.")
        })
}

/// The spread falls as the exit bid rises. Only positive bids are valid.
pub(in crate::desk) fn exit_bid_condition(boundary: Decimal, strict: bool) -> &'static str {
    if boundary <= Decimal::ZERO {
        "any_positive"
    } else if strict {
        "above"
    } else {
        "at_least"
    }
}

fn add_target(
    facts: &mut serde_json::Value,
    prices: &MatchedQuotes,
    target: Decimal,
    strict: bool,
) {
    facts["target_usd_per_mt"] = json!(plain_text(target));
    facts["target_comparator"] = json!(if strict { "lt" } else { "lte" });
    let boundary = prices.bid_boundary(target);
    facts["delivered_plus_other_costs_usd_per_mt"] = json!(plain_text(boundary + target));
    prices.add_target_boundaries(facts, target, strict);
    facts["target_met"] = json!(prices.meets_target(target, strict));
    facts["spread_minus_target_usd_per_mt"] = json!(plain_text(prices.spread() - target));
}

#[cfg(test)]
fn direct_reply(text: &str) -> Option<String> {
    answer(&[], text).map(|a| a.reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(value: Value) -> Result<Value, ToolError> {
        check(serde_json::from_value(value).unwrap(), None).map(|output| output.content)
    }

    proptest::proptest! {
        #[test]
        fn revising_a_bid_keeps_the_checked_costs_and_condition(
            physical in 1..=90_000_000_000_i64, delivery in 0..=10_000_000_000_i64,
            fees in 0..=10_000_000_000_i64, bid in 1..=100_000_000_000_i64,
            strict in proptest::bool::ANY, offset in -1..=1_i64,
        ) {
            // Use integer millionths as an independent check at equality
            // and on either side of a strict or inclusive target.
            let spread = physical + delivery + fees - bid;
            let target = spread + offset;
            proptest::prop_assume!(target.abs() <= 100_000_000_000);
            let price = |n| plain_text(Decimal::new(n, 6));
            let expected_exit = price(bid - offset);
            let bid = price(bid);
            let previous = json!({"exit_bid_usd_per_mt":bid,"spread_usd_per_mt":price(spread),
                "target_usd_per_mt":price(target),
                "target_comparator":if strict {"lt"} else {"lte"},
                "earlier_costs":{"delivered_usd_per_mt":price(physical+delivery),
                    "other_costs_usd_per_mt":price(fees)}});
            let original = json!({"delivered_usd_per_mt":price(physical),
                "exit_bid_usd_per_mt":bid, "target_usd_per_mt":"0", "target_comparator":"lte"});
            let quoted = [parse_exact(&bid).unwrap()];
            let result = check(serde_json::from_value(original).unwrap(),
                Some(FollowUp{previous:&previous,historical:None, bid:Some(&bid), quoted:&quoted,source:""})).unwrap().content;
            proptest::prop_assert_eq!(&result["spread_usd_per_mt"], &json!(price(spread)));
            proptest::prop_assert_eq!(&result["target_met"], &json!(if strict {spread < target} else {spread <= target}));
            proptest::prop_assert_eq!(&result["exit_bid_boundary_usd_per_mt"], &json!(expected_exit));
            proptest::prop_assert_eq!(&result["delivered_cost_boundary_usd_per_mt"], &json!(price(physical + delivery + offset)));
            proptest::prop_assert_eq!(&result["executable"], &json!(false));

            if delivery > 0 && fees > 0 {
                let waiver = format!("waive the {} brokerage",price(fees));
                let question = format!("Exit bid {bid}. Please {waiver}.");
                let amounts = crate::desk::amounts::quoted_numbers(&question).collect::<Vec<_>>();
                let follow = FollowUp{previous:&previous,historical:None,bid:None,quoted:&amounts,source:&question};
                let mut terms = json!({"exit_bid_usd_per_mt":bid, "other_costs_usd_per_mt":"0",
                    "cost_change_quote":waiver});
                let waived = check(serde_json::from_value(terms.clone()).unwrap(),Some(follow)).unwrap().content;
                proptest::prop_assert_eq!(&waived["spread_usd_per_mt"], &json!(price(spread - fees)));
                terms["delivered_usd_per_mt"] = json!(price(physical));
                proptest::prop_assert!(check(serde_json::from_value(terms).unwrap(),Some(follow)).is_err());
            }
        }
    }

    #[test]
    fn a_single_correction_shows_which_inputs_matched_the_number() {
        let previous = json!({"saved_as_voyage_check":false,"delivered_usd_per_mt":"2125","other_costs_usd_per_mt":"0","exit_bid_usd_per_mt":"2110","spread_usd_per_mt":"15"});
        let run = |input: Value, text: &str| {
            let numbers = crate::desk::amounts::quoted_numbers(text).collect::<Vec<_>>();
            let prior = FollowUp {
                previous: &previous,
                historical: None,
                bid: None,
                quoted: &numbers,
                source: text,
            };
            check(serde_json::from_value(input).unwrap(), Some(prior))
                .unwrap()
                .content
        };
        // The same amount has opposite implications depending on its role.
        let broker = run(
            json!({"exit_bid_usd_per_mt":"2090.00"}),
            "They cut it to $2,090.",
        );
        assert_eq!(broker["spread_usd_per_mt"], "35");
        assert_eq!(
            broker["follow_up_amount"],
            json!({"value":"2090","matching_inputs":["exit_bid_usd_per_mt"]})
        );
        let fuel = run(
            json!({"fuel_usd_per_mt":"2090","delivery_usd_per_mt":"25","other_costs_usd_per_mt":"0","exit_bid_usd_per_mt":"2110"}),
            "They cut it to $2,090.",
        );
        assert_eq!(fuel["spread_usd_per_mt"], "5");
        assert_eq!(fuel["fuel_usd_per_mt"], "2090");
        assert_eq!(fuel["delivery_usd_per_mt"], "25");
        assert_eq!(
            fuel["follow_up_amount"]["matching_inputs"],
            json!(["fuel_usd_per_mt"])
        );
        let all = run(
            json!({"delivered_usd_per_mt":"2090","other_costs_usd_per_mt":"0","exit_bid_usd_per_mt":"2110"}),
            "They cut it to $2,090.",
        );
        assert_eq!(all["spread_usd_per_mt"], "-20");
        assert_eq!(
            all["follow_up_amount"]["matching_inputs"],
            json!(["delivered_usd_per_mt"])
        );
        let same = json!({"delivered_usd_per_mt":"2125","other_costs_usd_per_mt":"0","exit_bid_usd_per_mt":"2110"});
        let unused = run(same.clone(), "They cut it to $2,090.");
        assert_eq!(unused["follow_up_amount"]["matching_inputs"], json!([]));
        assert!(
            run(same.clone(), "Same costs.")
                .get("follow_up_amount")
                .is_none()
        );
        assert!(
            run(same.clone(), "2125 against 2110.")
                .get("follow_up_amount")
                .is_none()
        );
        let mut edge = same;
        edge["target_usd_per_mt"] = json!("15");
        let target = run(edge, "At most $15?");
        assert_eq!(
            target["follow_up_amount"]["matching_inputs"],
            json!(["target_usd_per_mt"])
        );
    }

    #[test]
    fn a_dated_check_and_an_intervening_example_can_move_in_opposite_directions() {
        let prior = json!({"saved_as_voyage_check":false,"spread_usd_per_mt":"28",
        "exit_bid_usd_per_mt":"2062.125","preceding_voyage_check":{
            "vessel":"Aurora","port":"Singapore","quantity_mt":"250.5",
            "spread_usd_per_mt":"29","bid_change_to_scenario_usd_per_mt":"9"
        }});
        let scenario = json!({"input_source":"scenario","spread_usd_per_mt":"28.5",
            "exit_bid_usd_per_mt":"2061.625","other_costs_usd_per_mt":"2"});
        let mut quote = json!({"quote":scenario,
            "comparison":{"exit_bid_change_usd_per_mt":"8.5"}, "result":{"spread_usd_per_mt":"28.5"},
            "previous_check":{"spread_usd_per_mt":"29"},
            "watch":{"vessel":"Aurora","port":"Singapore","quantity_mt":"250.5"}});
        let expected = json!({
            "current_spread_usd_per_mt":"28.5","historical_size_mt":"250.5",
            "vs_earlier_voyage_check":{"from_spread_usd_per_mt":"29","spread_change_usd_per_mt":"-0.5",
                "exit_bid_change_usd_per_mt":"8.5","delivered_plus_other_costs_change_usd_per_mt":"8",
                "cost_change_if_same_size_usd":"-125.25"},
            "vs_intervening_scenario":{"from_spread_usd_per_mt":"28","spread_change_usd_per_mt":"0.5",
                "exit_bid_change_usd_per_mt":"-0.5","delivered_plus_other_costs_change_usd_per_mt":"0",
                "cost_change_if_same_size_usd":"125.25"}
        });
        for current in [&scenario, &quote] {
            assert_eq!(reference_changes(&prior, current).unwrap(), expected);
        }
        for changed in [json!("-1.5"), Value::Null] {
            let mut different = quote.clone();
            different["comparison"]["exit_bid_change_usd_per_mt"] = changed;
            assert!(reference_changes(&prior, &different).is_none());
        }
        for (field, value) in [
            ("vessel", "Vega"),
            ("port", "Rotterdam"),
            ("quantity_mt", "500"),
        ] {
            let mut different = quote.clone();
            different["watch"][field] = json!(value);
            assert!(reference_changes(&prior, &different).is_none());
        }
        quote["previous_check"] = Value::Null;
        assert!(reference_changes(&prior, &quote).is_none());
        let mut unpriced = scenario;
        unpriced["other_costs_usd_per_mt"] = Value::Null;
        assert!(reference_changes(&prior, &unpriced).is_none());
    }

    #[test]
    fn the_exit_bid_is_not_the_cost_after_a_hedge() {
        let earlier = json!({
            "vessel":"Aurora","port":"Singapore","quantity_mt":"500",
            "effective_usd_per_mt":"2028","spread_usd_per_mt":"28",
            "earlier_costs":{"delivered_usd_per_mt":"2080","other_costs_usd_per_mt":"0"},
            "exit_bid_usd_per_mt":"2052"
        });
        let pair = json!({
            "fuel_usd_per_mt":"2100","delivery_usd_per_mt":"25",
            "other_costs_usd_per_mt":"0","exit_bid_usd_per_mt":"2110"
        });
        let text = "2100 plus 25 for delivery, no extras. I can close at 2110.";
        let numbers: Vec<_> = crate::desk::amounts::quoted_numbers(text).collect();
        let run = |previous: &Value, input: &Value| {
            let prior = FollowUp {
                previous,
                historical: None,
                bid: None,
                quoted: &numbers,
                source: text,
            };
            check(serde_json::from_value(input.clone()).unwrap(), Some(prior))
                .unwrap()
                .content
        };
        let r = run(&earlier, &pair);
        assert_eq!(r["spread_usd_per_mt"], "15");
        let key = "if_same_hedge_as_last_dated_check";
        assert_eq!(
            r[key],
            json!({
                "vessel":"Aurora","port":"Singapore","historical_size_mt":"500",
                "effective_usd_per_mt":"2015","effective_total_usd":"1007500",
                "cost_change_if_same_size_usd":"-6500"
            })
        );
        for field in ["effective_usd_per_mt", "quantity_mt"] {
            let mut prior = earlier.clone();
            prior.as_object_mut().unwrap().remove(field);
            let r = run(&prior, &pair);
            assert!(r.get(key).is_none());
            assert_eq!(r["vs_previous_pair"]["spread_change_usd_per_mt"], "-13");
        }
        let mut incomplete = pair;
        incomplete
            .as_object_mut()
            .unwrap()
            .remove("other_costs_usd_per_mt");
        assert!(run(&earlier, &incomplete).get(key).is_none());
    }

    #[test]
    fn after_an_edit_only_fresh_figures_can_be_compared_with_the_dated_receipt() {
        let receipt = json!({"quantity_mt":"500","spread_usd_per_mt":"29",
            "target_usd_per_mt":"35","target_comparator":"lt"});
        let input = |quoted| FollowUp {
            previous: &Value::Null,
            historical: Some(&receipt),
            bid: None,
            quoted,
            source: "USD/MT",
        };
        let prices = json!({"fuel_usd_per_mt":"2056.125","delivery_usd_per_mt":"32",
            "other_costs_usd_per_mt":"2","exit_bid_usd_per_mt":"2056.125"});
        let rate = parse_exact("2056.125").unwrap();
        let mentions = [rate, rate, Decimal::from(32), Decimal::from(2)];
        let run = |data: Value, prior| check(serde_json::from_value(data).unwrap(), Some(prior));
        let result = run(prices.clone(), input(&mentions)).unwrap().content;
        let refs = &result["comparison_references"];
        let change = &refs["vs_earlier_voyage_check"];
        assert_eq!(change["for_buyer_at_same_terms"], "worse");
        assert_eq!(change["cost_change_if_same_size_usd"], "2500");
        assert!(refs.get("vs_intervening_scenario").is_none());
        assert!(result.get("target_met").is_none());
        assert!(
            run(
                json!({"exit_bid_usd_per_mt":"2056.125"}),
                input(&mentions[..1])
            )
            .is_err()
        );
        for quoted in [&mentions[..1], &mentions[1..], &mentions[..3]] {
            let facts = run(prices.clone(), input(quoted)).unwrap().content;
            assert!(facts.get("comparison_references").is_none());
        }
        let mut boundary = prices.clone();
        boundary["other_costs_usd_per_mt"] = json!("3");
        boundary["target_usd_per_mt"] = json!("35");
        let updated = [rate, rate, Decimal::from(32), Decimal::from(3)];
        let strict = run(boundary.clone(), input(&updated)).unwrap().content;
        assert_eq!(strict["spread_usd_per_mt"], "35");
        assert_eq!(strict["target_met"], false);
        boundary["target_comparator"] = json!("lte");
        assert_eq!(
            run(boundary, input(&updated)).unwrap().content["target_met"],
            true
        );
        let wrong_unit = FollowUp {
            source: "EUR per MT",
            ..input(&mentions)
        };
        assert!(
            run(prices, wrong_unit)
                .unwrap()
                .content
                .get("comparison_references")
                .is_none()
        );
    }

    #[test]
    fn a_waiver_can_be_given_in_words_but_cannot_change_the_bid() {
        let previous = json!({
            "earlier_costs":{"delivered_usd_per_mt":"2080", "other_costs_usd_per_mt":"9"},
            "exit_bid_usd_per_mt":"2052","spread_usd_per_mt":"37","target_usd_per_mt":"35","target_comparator":"lt","target_met":false
        });
        let waiver = "the broker waives the fee";
        let run = |source: &str, bid: &str, change: &str| {
            let quoted = crate::desk::amounts::quoted_numbers(source)
                .take(2)
                .collect::<Vec<_>>();
            let terms = json!({"delivered_usd_per_mt":"2080","exit_bid_usd_per_mt":bid,
                "other_costs_usd_per_mt":"0","cost_change_quote":change, "target_usd_per_mt":"35"});
            check(
                serde_json::from_value(terms).unwrap(),
                Some(FollowUp {
                    previous: &previous,
                    historical: None,
                    bid: None,
                    quoted: &quoted,
                    source,
                }),
            )
            .map(|output| output.content)
        };
        let source = "What if the broker waives the fee?";
        let same = run(source, "2052", waiver).unwrap();
        assert_eq!(same["cost_change_quote"], waiver);
        assert_eq!(same["spread_usd_per_mt"], "28");
        assert!(run(source, "2054", waiver).is_err());
        assert!(run("Am I inside?", "2052", waiver).is_err());
        assert!(run(source, "2052", " ").is_err());
        let new = run(
            "Bid is $2,054 and the broker waives the fee",
            "2054",
            waiver,
        )
        .unwrap();
        assert_eq!(new["spread_usd_per_mt"], "26");
        assert_eq!(new["target_met"], true);

        for (source, quoted, bid, fees, phrase) in [
            (source, vec![], "2052", "0", waiver),
            (
                "Bid $2054. Same costs.",
                vec![Decimal::from(2054)],
                "2054",
                "9",
                "Same costs.",
            ),
            (source, vec![], "2052", "5", waiver),
        ] {
            // A genuine substring alone cannot justify dropping delivery.
            let terms = json!({"delivered_usd_per_mt":"2060","exit_bid_usd_per_mt":bid,
                "other_costs_usd_per_mt":fees,"cost_change_quote":phrase});
            assert!(
                check(
                    serde_json::from_value(terms).unwrap(),
                    Some(FollowUp {
                        previous: &previous,
                        historical: None,
                        bid: None,
                        quoted: &quoted,
                        source
                    })
                )
                .is_err()
            );
        }
        let quoted = [Decimal::from(2054)];
        let prior = FollowUp {
            previous: &previous,
            historical: None,
            bid: None,
            quoted: &quoted,
            source: "Bid $2054. Same costs.",
        };
        let terms = json!({"exit_bid_usd_per_mt":"2054"});
        let same = check(serde_json::from_value(terms.clone()).unwrap(), Some(prior))
            .unwrap()
            .content;
        assert_eq!(same["spread_usd_per_mt"], "35");
        assert_eq!(same["target_met"], false);
        assert!(check(serde_json::from_value(terms).unwrap(), None).is_err());
    }

    #[test]
    fn a_free_form_question_needs_evidence_for_changed_costs() {
        let previous = json!({
            "earlier_costs":{"delivered_usd_per_mt":"2080", "other_costs_usd_per_mt":"9"},
            "exit_bid_usd_per_mt":"2052","spread_usd_per_mt":"37","target_usd_per_mt":"35","target_comparator":"lt","target_met":false
        });
        let bid = Decimal::from(2054);
        let quoted = [bid];
        let run = |delivered: &str, fees: Option<&str>, quoted: &[Decimal]| {
            let terms = json!({"delivered_usd_per_mt":delivered, "other_costs_usd_per_mt":fees,
                "exit_bid_usd_per_mt":"2054.00","target_usd_per_mt":"35.00"});
            check(
                serde_json::from_value(terms).unwrap(),
                Some(FollowUp {
                    previous: &previous,
                    historical: None,
                    bid: None,
                    quoted,
                    source: "",
                }),
            )
            .map(|output| output.content)
        };
        // The old spread was 37. At an invented delivery cost of 2082
        // and a bid of 2054 it is also 37, but neither leg was supplied.
        assert!(run("2082", Some("9"), &[]).is_err());
        assert!(run("2060", Some("9"), &quoted).is_err());
        assert!(run("2080", None, &quoted).is_err());
        assert!(run("2080", Some("0"), &quoted).is_err());
        let same = run("2080.00", Some("9.00"), &quoted).unwrap();
        assert_eq!(same["spread_usd_per_mt"], "35");
        assert_eq!(same["target_met"], false);
        // A new delivered quote, or a separate change to fees, stands on its own.
        let changed = run("2060", None, &[Decimal::from(2060), bid]).unwrap();
        assert_eq!(changed["spread_usd_per_mt"], "6");
        let waived = run("2080", Some("0"), &[bid, Decimal::ZERO]).unwrap();
        assert_eq!(waived["spread_usd_per_mt"], "26");
        assert_eq!(waived["target_met"], true);
    }

    #[test]
    fn a_repeated_target_or_quantity_is_not_a_second_quote() {
        let previous = json!({"quantity_mt":"500","earlier_costs":{"fuel_usd_per_mt":"2060",
            "delivered_usd_per_mt":"2080","other_costs_usd_per_mt":"9"},"exit_bid_usd_per_mt":"2052",
            "spread_usd_per_mt":"37","target_usd_per_mt":"35","target_comparator":"lt","target_met":false});
        let run = |text: &str, bid: &str, price: Option<&str>| {
            let quoted = crate::desk::amounts::quoted_numbers(text).collect::<Vec<_>>();
            let terms = json!({"delivered_usd_per_mt":price,"other_costs_usd_per_mt":"9",
                "exit_bid_usd_per_mt":bid,"target_usd_per_mt":"35"});
            check(
                serde_json::from_value(terms).unwrap(),
                Some(FollowUp {
                    previous: &previous,
                    historical: None,
                    bid: None,
                    quoted: &quoted,
                    source: text,
                }),
            )
            .map(|out| out.content)
        };
        for request in [
            "At $2,054, same costs, am I below $35?",
            "For 500 MT, bid $2,054, same fees.",
            "Exit bid $2,054, same $9 brokerage. Am I inside?",
        ] {
            assert!(run(request, "2054", Some("2060")).is_err());
            let result = run(request, "2054", None).unwrap();
            assert_eq!(result["spread_usd_per_mt"], "35");
            assert_eq!(result["target_met"], false);
        }
        for (text, bid) in [
            ("Exit bid is $78/bbl", "78"),
            ("At $78/bbl, same $9 brokerage?", "78"),
            ("按每桶78美元呢？", "78"),
            ("Exit €2054/mt", "2054"),
            ("Exit bid $2,054 total", "2054"),
            ("Now $4.25 per gallon", "4.25"),
        ] {
            for price in [None, Some("2080")] {
                assert!(run(text, bid, price).is_err(), "{text}");
            }
        }
        for request in ["At $2054, what is the total?", "每公吨2054美元，其他不变。"] {
            assert_eq!(
                run(request, "2054", None).unwrap()["spread_usd_per_mt"],
                "35"
            );
        }
        let fresh = run(
            "500 MT, exit $2054 and only $2060 delivered now.",
            "2054",
            Some("2060"),
        )
        .unwrap();
        assert_eq!(fresh["spread_usd_per_mt"], "15");
    }

    #[test]
    fn changing_brokerage_keeps_the_delivered_price() {
        let previous = json!({"quantity_mt":"500","earlier_costs":{"delivered_usd_per_mt":"2080","other_costs_usd_per_mt":"9"},
            "exit_bid_usd_per_mt":"2052","spread_usd_per_mt":"37","target_usd_per_mt":"35","target_comparator":"lt","target_met":false});
        let waiver = "the broker waives the $9 fee";
        let run = |source: &str,
                   bid: &str,
                   delivered: Option<&str>,
                   fees: &str,
                   phrase: Option<&str>| {
            let quoted = crate::desk::amounts::quoted_numbers(source).collect::<Vec<_>>();
            let terms = json!({"delivered_usd_per_mt":delivered, "exit_bid_usd_per_mt":bid,
                "other_costs_usd_per_mt":fees, "cost_change_quote":phrase, "target_usd_per_mt":"35"});
            check(
                serde_json::from_value(terms).unwrap(),
                Some(FollowUp {
                    previous: &previous,
                    historical: None,
                    bid: None,
                    quoted: &quoted,
                    source,
                }),
            )
            .map(|output| output.content)
        };
        let request =
            "Use the same physical and $2,054 exit bid, but the broker waives the $9 fee.";
        for charges in [None, Some("9")] {
            let source = "The bid is $2054 and the broker waives the $9 fee.";
            let quoted = crate::desk::amounts::quoted_numbers(source).collect::<Vec<_>>();
            let follow = FollowUp {
                previous: &previous,
                historical: None,
                bid: None,
                quoted: &quoted,
                source,
            };
            for prior in [None, Some(follow)] {
                let terms = json!({
                    "exit_bid_usd_per_mt":"2054", "other_costs_usd_per_mt":charges,
                    "delivered_usd_per_mt":prior.is_none().then_some("2080"),
                    "cost_change_quote":waiver,
                });
                let error = check(serde_json::from_value(terms).unwrap(), prior)
                    .err()
                    .unwrap();
                assert!(error.message.contains("other_costs_usd_per_mt"));
            }
        }
        for (source, bid, fee, quote, expected) in [
            (request, "2054", "0", Some(waiver), "26"),
            (waiver, "2052", "0", Some(waiver), "28"),
            (
                "Same physical, exit $2,054 and $0 fees.",
                "2054",
                "0",
                None,
                "26",
            ),
            (
                "For 500 MT at $2,054, replace the $9 fee with $4.",
                "2054",
                "4",
                None,
                "30",
            ),
        ] {
            let bad = run(source, bid, Some("2060"), fee, quote);
            assert!(bad.is_err(), "{source}: {bad:?}");
            for price in [Some("2080"), None] {
                let good = run(source, bid, price, fee, quote).unwrap();
                assert_eq!(good["spread_usd_per_mt"], expected, "{source}");
                assert_eq!(good["target_met"], true);
            }
        }
        assert!(
            run(
                "Swap bid $2,054, same $9 fee.",
                "2054",
                Some("2080"),
                "0",
                None
            )
            .is_err()
        );
        assert!(run(waiver, "2054", Some("2080"), "0", Some(waiver)).is_err());
        assert!(
            run(
                "Swap bid $78/bbl, same $9 fee.",
                "78",
                Some("2080"),
                "0",
                None
            )
            .is_err()
        );
        let fresh = run(
            "New quote $2,060 delivered, $2,054 bid, $0 fees.",
            "2054",
            Some("2060"),
            "0",
            None,
        )
        .unwrap();
        assert_eq!(fresh["spread_usd_per_mt"], "6");
    }

    #[test]
    fn equal_delivered_and_exit_prices_do_not_justify_an_unquoted_price() {
        for previous in [
            json!({"saved_as_voyage_check":false, "exit_bid_usd_per_mt":"2052",
                "spread_usd_per_mt":"37", "delivered_usd_per_mt":"2080", "other_costs_usd_per_mt":"9"}),
            json!({"exit_bid_usd_per_mt":"2052", "spread_usd_per_mt":"37",
                "target_usd_per_mt":"35", "target_comparator":"lt", "target_met":false,
                "earlier_costs":{"delivered_usd_per_mt":"2080", "other_costs_usd_per_mt":"9"}}),
        ] {
            let run = |source: &str, terms: Value| {
                let quoted = crate::desk::amounts::quoted_numbers(&source.to_ascii_lowercase())
                    .collect::<Vec<_>>();
                check(
                    serde_json::from_value(terms).unwrap(),
                    Some(FollowUp {
                        previous: &previous,
                        historical: None,
                        bid: None,
                        quoted: &quoted,
                        source,
                    }),
                )
                .map(|out| out.content)
            };
            let bid_only = json!({"exit_bid_usd_per_mt":"2050"});
            let same = run("Exit $2,050, same costs.", bid_only.clone()).unwrap();
            assert_eq!(same["spread_usd_per_mt"], "39");
            assert_eq!(
                same["assumed_unchanged_from_previous_pair"],
                "delivered price and other costs"
            );
            let waiver = "the broker waived the fee";
            let waived = run(
                &format!("Exit $2,050 and {waiver}."),
                json!({"exit_bid_usd_per_mt":"2050", "other_costs_usd_per_mt":"0",
                    "cost_change_quote":waiver}),
            )
            .unwrap();
            assert_eq!(waived["spread_usd_per_mt"], "30");
            assert_eq!(
                waived["assumed_unchanged_from_previous_pair"],
                "delivered price"
            );

            // Two mentions of the bid cannot support an invented delivered price.
            let repeated = "Bid $2,050. Yes, $2050.00 to exit. Same costs.";
            let invented = json!({"delivered_usd_per_mt":"2060", "exit_bid_usd_per_mt":"2050",
                "other_costs_usd_per_mt":"9"});
            assert!(run(repeated, invented).is_err());

            let fresh = "Separate quote, $2,050 delivered, $2050.00 exit, no other fees.";
            let explicit = json!({"delivered_usd_per_mt":"2050", "exit_bid_usd_per_mt":"2050",
                "other_costs_usd_per_mt":"0"});
            let result = run(fresh, explicit).unwrap();
            assert_eq!(result["spread_usd_per_mt"], "0");
            // An incomplete retry must not silently reuse old costs and return $39.
            assert!(run(fresh, bid_only).is_err());
        }
    }

    #[test]
    fn a_single_price_can_change_sides_but_cannot_replace_two_terms() {
        let quote = json!({"physical_ask_usd_per_mt":"2100","delivery_usd_per_mt":"25",
            "other_costs_usd_per_mt":"9","exit_bid_usd_per_mt":"2110"});
        let mut prior = json!({"saved_as_voyage_check":false,"exit_bid_usd_per_mt":"2110",
            "other_costs_usd_per_mt":"9","delivered_usd_per_mt":"2119","spread_usd_per_mt":"18"});
        let amount = "They're at $2,094.";
        for text in [
            "Not sure",
            "2094 or 2093",
            "2094 EUR",
            "2094 USD/bbl",
            "2100",
        ] {
            assert!(
                single_price_update(&quote, &prior, text).is_none(),
                "{text}"
            );
        }
        for (key, wrong) in [
            ("delivered_usd_per_mt", "2095"),
            ("exit_bid_usd_per_mt", "2094"),
            ("other_costs_usd_per_mt", "0"),
        ] {
            let mut other = prior.clone();
            other[key] = json!(wrong);
            assert!(single_price_update(&quote, &other, amount).is_none());
        }
        let mut terms = json!({"fuel_usd_per_mt":"2100","delivery_usd_per_mt":"25",
            "exit_bid_usd_per_mt":"2094","other_costs_usd_per_mt":"9"});
        let checked = |prior: &Value, value: &Value, source: &str| {
            check(
                serde_json::from_value(value.clone()).unwrap(),
                Some(FollowUp {
                    previous: prior,
                    historical: None,
                    bid: None,
                    quoted: &[],
                    source,
                }),
            )
            .map(|out| out.content)
        };
        let clarification = "I meant the bid to close.";
        assert!(checked(&prior, &terms, clarification).is_err());
        prior["single_price_update"] = single_price_update(&quote, &prior, amount).unwrap();
        assert_eq!(prior["single_price_update"]["used_as"], "fuel_usd_per_mt");
        let corrected = checked(&prior, &terms, clarification).unwrap();
        assert_eq!(corrected["spread_usd_per_mt"], "40");
        assert_eq!(corrected["executable"], false);
        assert!(checked(&prior, &terms, "It was EUR").is_err());
        // Even when the earlier interpretation included delivery,
        // a corrected exit bid must restore the original split.
        let mut bundled = prior.clone();
        bundled["delivered_usd_per_mt"] = json!("2094");
        bundled["spread_usd_per_mt"] = json!("-7");
        bundled["single_price_update"] = single_price_update(&quote, &bundled, amount).unwrap();
        assert_eq!(
            bundled["single_price_update"]["used_as"],
            "delivered_usd_per_mt"
        );
        assert_eq!(
            checked(&bundled, &terms, clarification).unwrap()["spread_usd_per_mt"],
            "40"
        );
        for (key, wrong) in [
            ("fuel_usd_per_mt", "2101"),
            ("delivery_usd_per_mt", "24"),
            ("exit_bid_usd_per_mt", "2093"),
            ("other_costs_usd_per_mt", "0"),
            ("target_usd_per_mt", "41"),
        ] {
            let mut other = terms.clone();
            other[key] = json!(wrong);
            assert!(checked(&prior, &other, clarification).is_err(), "{key}");
        }
        terms["fuel_usd_per_mt"] = json!("2099");
        terms["delivery_usd_per_mt"] = json!("26");
        assert!(checked(&prior, &terms, clarification).is_err());
        let bid = json!({"exit_bid_usd_per_mt":"2094"});
        assert!(checked(&prior, &bid, clarification).is_err());
    }

    #[test]
    fn changing_a_bid_assumption_keeps_the_original_barge_fee_and_limit() {
        let quote = json!({"physical_ask_usd_per_mt":"2100","delivery_usd_per_mt":"25",
            "other_costs_usd_per_mt":"9","exit_bid_usd_per_mt":"2110"});
        let mut prior = json!({"saved_as_voyage_check":false,
            "earlier_costs":{"delivered_usd_per_mt":"2125","other_costs_usd_per_mt":"9"},
            "exit_bid_usd_per_mt":"2094","spread_usd_per_mt":"40",
            "target_usd_per_mt":"18","target_comparator":"lt","target_met":false});
        prior["single_price_update"] = single_price_update(&quote, &prior, "现在是2094").unwrap();
        assert_eq!(
            prior["single_price_update"]["used_as"],
            "exit_bid_usd_per_mt"
        );
        let checked = |condition: &str| {
            let terms = json!({"fuel_usd_per_mt":"2094.0","delivery_usd_per_mt":"25",
                "exit_bid_usd_per_mt":"2110","other_costs_usd_per_mt":"9",
                "target_usd_per_mt":"18","target_comparator":condition});
            check(
                serde_json::from_value(terms).unwrap(),
                Some(FollowUp {
                    previous: &prior,
                    historical: None,
                    bid: None,
                    quoted: &[],
                    source: "我说的是燃油。",
                }),
            )
            .map(|out| out.content)
        };
        let result = checked("lt").unwrap();
        assert_eq!(result["spread_usd_per_mt"], "18");
        assert_eq!(result["target_met"], false);
        assert!(checked("lte").is_err());
    }

    #[test]
    fn a_target_does_not_identify_which_price_the_caller_meant() {
        let history = [
            "My delivered price is $1,150 per ton. My swap exit bid is 1,120. What's my spread?"
                .to_owned(),
            "Actually, the barge is another $8 per ton on top. Where does that put me?".to_owned(),
        ];
        let heard = "My target is $35 a ton or less. What spot bid would get me there?";
        assert!(answer(&history, heard).is_none());
        let reference = target_reference(&history, heard).unwrap();
        assert_eq!(
            reference["if_delivered_cost_unchanged"]["fixed_delivered_including_delivery_usd_per_mt"],
            "1158"
        );
        assert_eq!(
            reference["if_delivered_cost_unchanged"]["swap_exit_bid_usd_per_mt"],
            "1123"
        );
        assert_eq!(
            reference["if_delivered_cost_unchanged"]["condition"],
            "at_least"
        );
        assert_eq!(
            reference["if_swap_exit_bid_unchanged"]["delivered_cost_including_delivery_usd_per_mt"],
            "1155"
        );
        assert_eq!(
            reference["if_swap_exit_bid_unchanged"]["condition"],
            "at_most"
        );
        assert_eq!(reference["executable"], false);
        assert!(target_reference(&history, "Target $35/mt. What if the bid is $1140?").is_none());
        assert_eq!(
            target_reference(&history, &heard.replace("spot", "swap")).unwrap(),
            reference
        );
        let strict =
            target_reference(&history, "Target below $35.25/mt. How close are we?").unwrap();
        assert_eq!(
            strict["if_delivered_cost_unchanged"]["swap_exit_bid_usd_per_mt"],
            "1122.75"
        );
        assert_eq!(
            strict["if_swap_exit_bid_unchanged"]["delivered_cost_including_delivery_usd_per_mt"],
            "1155.25"
        );
        assert_eq!(strict["if_delivered_cost_unchanged"]["condition"], "above");
        assert_eq!(strict["if_swap_exit_bid_unchanged"]["condition"], "below");
        assert!(target_reference(&history[1..], heard).is_none());
        assert!(target_reference(&history, "Which bid was that?").is_none());
        assert!(target_reference(&history, "Target $35/bbl. Are we there?").is_none());
    }

    #[test]
    fn two_quotes_are_enough_and_do_not_claim_a_hedge_or_a_trade() {
        let result =
            quote(json!({"delivered_usd_per_mt":"1150","exit_bid_usd_per_mt":"1120"})).unwrap();
        assert_eq!(result["spread_usd_per_mt"], "30");
        assert_eq!(result["spread_before_other_costs_usd_per_mt"], "30");
        assert!(result["other_costs_usd_per_mt"].is_null());
        assert_eq!(result["input_source"], "scenario");
        assert_eq!(result["executable"], false);
        assert!(result.get("effective_usd_per_mt").is_none());
        let result = quote(json!({"fuel_usd_per_mt":"1125.25","delivery_usd_per_mt":"24.75","exit_bid_usd_per_mt":"1120"})).unwrap();
        assert_eq!(result["spread_usd_per_mt"], "30");
    }

    #[test]
    fn delivery_is_never_omitted_or_counted_twice() {
        for input in [
            json!({"delivered_usd_per_mt":"1150","delivery_usd_per_mt":"5"}),
            json!({"fuel_usd_per_mt":"1150"}),
            json!({"delivered_usd_per_mt":"1150","fuel_usd_per_mt":"1100"}),
            json!({"delivered_usd_per_mt":"-2"}),
            json!({"delivered_usd_per_mt":"100.0000001"}),
            json!({"delivered_usd_per_mt":"1150","other_costs_usd_per_mt":"-30"}),
        ] {
            let mut args = input;
            args["exit_bid_usd_per_mt"] = json!("1000");
            assert!(quote(args).is_err());
        }
        let result = quote(json!({"delivered_usd_per_mt":"1120.01","exit_bid_usd_per_mt":"1150","other_costs_usd_per_mt":"0.02"})).unwrap();
        assert_eq!(result["spread_before_other_costs_usd_per_mt"], "-29.99");
        assert_eq!(result["spread_usd_per_mt"], "-29.97");

        let with_fee = quote(json!({
            "fuel_usd_per_mt":"1100","delivery_usd_per_mt":"20","exit_bid_usd_per_mt":"1121",
            "other_costs_usd_per_mt":"2","target_usd_per_mt":"0"
        }))
        .unwrap();
        assert_eq!(with_fee["spread_before_other_costs_usd_per_mt"], "-1");
        assert_eq!(with_fee["spread_usd_per_mt"], "1");
        assert_eq!(with_fee["target_met"], false);
    }

    #[test]
    fn call_prices_reprice_once_then_solve_for_the_requested_bid() {
        let start =
            "My delivered price is $1,150 per ton. My swap exit bid is 1,120. What's my spread?";
        let fee = "Actually, the barge is another $8 per ton on top. Where does that put me?";
        let target = "My target is $35 a ton or less. What swap bid would get me there?";
        assert_eq!(answer(&[], start).unwrap().facts["spread_usd_per_mt"], "30");
        let with_fee = answer(&[start.into()], fee).unwrap();
        assert_eq!(with_fee.facts["spread_usd_per_mt"], "38");
        assert_eq!(with_fee.facts["delivered_usd_per_mt"], "1158");
        let prior = [start.to_owned(), fee.to_owned()];
        let required = answer(&prior, target).unwrap();
        assert_eq!(required.facts["exit_bid_boundary_usd_per_mt"], "1123");
        assert_eq!(required.facts["target_met"], false);
        assert!(required.reply.contains("at least $1123/mt"));
        assert!(required.reply.contains("$3/mt above"));
        let strict = answer(&prior, "Target below $38/mt. What bid do I need?").unwrap();
        assert_eq!(strict.facts["target_met"], false);
        assert!(strict.reply.contains("above $1120/mt"));
        assert_eq!(
            answer(&prior, "My target is $38/mt.").unwrap().facts["target_met"],
            true
        );
        assert!(answer(&prior, fee).is_none());
        assert!(answer(&[start.into(), "What about B30?".into()], fee).is_none());
        let context = "Check Aurora with a separate $9/mt fee.";
        assert!(answer(&[context.into()], start).is_none());
        assert!(answer(&[context.into(), start.into()], fee).is_none());
        assert!(answer(&[start.into()], "The barge is already included.").is_none());
        assert!(answer(&[start.into()], "The barge is another $8 for the stem.").is_none());
        assert!(
            answer(
                &[start.into()],
                "My target is $35 a ton or less. Create a bid."
            )
            .is_none()
        );
        assert!(answer(&[], target).is_none());
        let easy = answer(&prior, "Target below $1200/mt.").unwrap();
        assert_eq!(easy.facts["exit_bid_condition"], "any_positive");
        assert_eq!(easy.facts["target_met"], true);
        assert!(easy.reply.contains("Any positive swap bid"));
        assert!(!easy.reply.contains("-42"));
    }

    #[test]
    fn actual_call_refusals_are_not_answers_even_if_they_repeat_the_fee_or_target() {
        let prior = ["Delivered is $1,150 per tonne and the swap exit bid is $1,120.".to_owned()];
        let answer1 = answer(&prior, "The barge is another $8 a ton on top.").unwrap();
        assert!(!answer1.could_answer("I don't have a verified base to add the $8 per tonne."));
        assert!(!answer1.could_answer("That's $0.38 per tonne."));
        assert!(answer1.could_answer("Your spread is $38."));
        assert!(answer1.could_answer("Thirty-eight per tonne."));
        let target = answer(&prior, "My target is $35/mt.").unwrap();
        assert!(!target.could_answer("I can't verify a $35 limit."));
        assert!(target.could_answer("The bid needs to be $1,115 per tonne."));
    }

    #[test]
    fn a_fresh_bid_preserves_charges_and_a_new_delivered_ask_replaces_them() {
        let mut prior = vec![
            "Delivered is $1,150 per tonne and the swap exit bid is $1,120.".to_owned(),
            "Barging adds $8/mt.".to_owned(),
            "Target below $35/mt.".to_owned(),
        ];
        let bid = "The swap exit bid is now $1,123/mt.";
        let updated = answer(&prior, bid).unwrap();
        assert_eq!(updated.facts["delivered_usd_per_mt"], "1158");
        assert_eq!(updated.facts["previous_spread_usd_per_mt"], "38");
        assert_eq!(updated.facts["spread_change_usd_per_mt"], "-3");
        assert_eq!(updated.facts["target_met"], false);
        assert!(updated.reply.contains("above $1123"));
        prior.push(bid.to_owned());
        let offer = answer(&prior, "Delivered is now $1,155/mt.").unwrap();
        assert_eq!(offer.facts["delivered_usd_per_mt"], "1155");
        assert_eq!(offer.facts["spread_usd_per_mt"], "32");
        assert_eq!(offer.facts["target_met"], true);
        assert!(offer.facts["additional_delivery_usd_per_mt"].is_null());
        let chinese = answer(&prior, "掉期平仓买价涨到1160美元/吨。").unwrap();
        assert_eq!(chinese.facts["spread_usd_per_mt"], "-2");
        assert!(chinese.reply.contains("已达到"));
        for wrong in [
            "The bid is now $1200/mt.",
            "My swap entry is now $1200/mt.",
            "Delivered is now $1155 per barrel.",
            "The swap bid is now $1125/mt. Buy it.",
        ] {
            assert!(answer(&prior, wrong).is_none(), "{wrong}");
        }
        assert!(answer(&[], bid).is_none());
    }

    #[test]
    fn signed_targets_and_extra_charges_are_exact_and_bilingual() {
        let prior = [
            "到船价1150美元/吨，掉期平仓买价1160美元/吨，价差是多少？".to_owned(),
            "驳船费另加8美元/吨。".to_owned(),
        ];
        let strict = answer(&prior, "目标价差低于-2美元/吨，掉期买价要多少？").unwrap();
        assert!(strict.reply.contains("高于 1160"));
        assert_eq!(strict.facts["spread_usd_per_mt"], "-2");
        assert_eq!(strict.facts["target_met"], false);
        let direct = quote(json!({"fuel_usd_per_mt":"1150","delivery_usd_per_mt":"8","exit_bid_usd_per_mt":"1160","target_usd_per_mt":"-2"})).unwrap();
        assert_eq!(direct["target_met"], true);
        for (target, comparator) in [("-35", "le"), ("35 USD", "lte"), ("1.0000001", "lt")] {
            assert!(quote(json!({"delivered_usd_per_mt":"1150","exit_bid_usd_per_mt":"1120","target_usd_per_mt":target,"target_comparator":comparator})).is_err());
        }
    }

    #[test]
    fn answers_only_a_complete_pair_and_question() {
        let original = "If my delivered fuel costs $1,150/mt and my swap exit bid is $1,120/mt, what is my spread?";
        assert_eq!(
            direct_reply(original).unwrap(),
            "Your spread is 30 USD/mt. Delivered fuel is above your swap exit bid."
        );
        assert!(
            direct_reply(
                "Delivered physical 900 USD/mt, swap bid 912.50 USD/mt. What’s the spread?"
            )
            .unwrap()
            .contains("-12.5 USD/mt")
        );
        assert!(
            direct_reply("到船价1150美元/吨，掉期平仓买价1150美元/吨，价差是多少？")
                .unwrap()
                .contains(" 0 美元/吨")
        );
        for changed in [
            original.replace("exit bid", "entry"),
            original.replace("exit bid", "mid"),
            original.replace("delivered", "ex-wharf"),
            original.replace("1,120", "11,20"),
            original.replace("1,120", "100000.1"),
            original.replace("/mt", "/bbl"),
            original.replace('$', "EUR"),
            format!("{original} Watch this."),
            format!("For Aurora {original}"),
        ] {
            assert_eq!(direct_reply(&changed), None, "{changed}");
        }
    }
}
