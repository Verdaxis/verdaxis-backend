//! Matched long swap math. The price to close is an external bid supplied
//! for this scenario, never a benchmark or an order on the physical book.
use super::{ToolContext, ToolError, ToolOutput, market, voyage::amount};
use crate::desk::{
    amounts::{self, MAX_PRICE_USD, MAX_QUANTITY_MT, plain_text},
    artifacts::{DeskArtifact, HedgeBookSnapshot, Provenance, TargetComparator},
};
use chrono::{SecondsFormat, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

pub const CHECK_HEDGE: (&str, &str) = (
    "Standalone hedge with a buyer-supplied size and entry price. Saved positions and follow-up quotes use find_voyages and check_voyage. Calculate the spread and effective cost for a matched long with the same size, underlying, period and currency. Use decimal strings. Supply the buyer’s ask or physical_book for an explicit Verdaxis lookup. Ask for missing charges and an actual exit bid, never substitute an index. Zero only for included or known zero costs. No execution or saved alert.",
    r#"{"type":"object","properties":{
        "matched_long":{"type":"boolean","description":"True only for an explicitly matched, unexpired linear long swap without partial fixings."},
        "quantity_mt":{"type":"string","description":"Matched physical and hedge size."},
        "entry_usd_per_mt":{"type":"string","description":"Price paid to enter the swap."},
        "exit_bid_usd_per_mt":{"type":"string","description":"Bid to sell the hedge for this size, paired with the physical ask."},
        "physical_ask_usd_per_mt":{"type":"string","description":"Ask from the buyer. Omit for a book lookup."},
        "physical_book":{"type":"object","description":"Only for an explicit request to check the Verdaxis physical book.","properties":{
            "market_product":{"type":"string"},"delivery_point":{"type":"string"},"availability_window":{"type":"string"}
        },"required":["market_product","delivery_point","availability_window"],"additionalProperties":false},
        "delivery_usd_per_mt":{"type":"string","description":"Barging and delivery excluded from the ask."},
        "other_costs_usd_per_mt":{"type":"string","description":"Any other incremental charges for the two legs."},
        "earlier_quotes":{"type":"object","description":"Only for an explicit comparison with an earlier pair of quotes on exactly the same matched stem and hedge. Supply all earlier inputs including charges.","properties":{
            "physical_ask_usd_per_mt":{"type":"string"},"delivery_usd_per_mt":{"type":"string"},
            "other_costs_usd_per_mt":{"type":"string"},"exit_bid_usd_per_mt":{"type":"string"}
        },"required":["physical_ask_usd_per_mt","delivery_usd_per_mt","other_costs_usd_per_mt","exit_bid_usd_per_mt"],"additionalProperties":false},
        "target_usd_per_mt":{"type":"string","description":"Optional signed net spread limit specified by the user."},
        "target_comparator":{"type":"string","enum":["lt","lte"],"description":"With a target, lt for below, lte for at most. Defaults to lte."}
    },"required":["matched_long","quantity_mt","entry_usd_per_mt","exit_bid_usd_per_mt","delivery_usd_per_mt","other_costs_usd_per_mt"],"additionalProperties":false}"#,
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BookRequest {
    market_product: String,
    delivery_point: String,
    availability_window: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EarlierQuotes {
    physical_ask_usd_per_mt: String,
    delivery_usd_per_mt: String,
    other_costs_usd_per_mt: String,
    exit_bid_usd_per_mt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hedge {
    matched_long: bool,
    quantity_mt: String,
    entry_usd_per_mt: String,
    exit_bid_usd_per_mt: String,
    physical_ask_usd_per_mt: Option<String>,
    physical_book: Option<BookRequest>,
    delivery_usd_per_mt: String,
    other_costs_usd_per_mt: String,
    target_usd_per_mt: Option<String>,
    target_comparator: Option<TargetComparator>,
    earlier_quotes: Option<EarlierQuotes>,
}

/// A saved quote supplies neither a standalone entry nor a standalone size.
/// When changing calculators, use independent amounts from this request.
/// Ordinary standalone questions still accept spoken and multi-turn terms.
fn independent_position(args: &Hedge, text: &str) -> bool {
    let Some(entry) = amounts::parse_exact(&args.entry_usd_per_mt) else {
        return false;
    };
    let Some(size) = amounts::parse_exact(&args.quantity_mt) else {
        return false;
    };
    // One mention of an exit bid cannot double as the entry.
    let same_bid = std::iter::once(args.exit_bid_usd_per_mt.as_str())
        .chain(
            args.earlier_quotes
                .as_ref()
                .map(|q| q.exit_bid_usd_per_mt.as_str()),
        )
        .any(|bid| amounts::parse_exact(bid) == Some(entry));
    let mut numbers: Vec<_> = amounts::quoted_numbers(&text.to_ascii_lowercase()).collect();
    for value in [entry, size].into_iter().chain(same_bid.then_some(entry)) {
        let Some(index) = numbers.iter().position(|n| *n == value) else {
            return false;
        };
        numbers.swap_remove(index);
    }
    true
}

pub(super) fn position_error() -> ToolError {
    ToolError::invalid(
        "For a saved position use find_voyages and check_voyage. A standalone hedge needs independent quantity_mt and entry_usd_per_mt from the buyer. A previous exit bid is not the entry.",
    )
}

pub async fn check_hedge(context: &ToolContext, mut args: Hedge) -> Result<ToolOutput, ToolError> {
    if context.checked_voyage && !independent_position(&args, &context.source_text) {
        return Err(position_error());
    }
    let Some(book) = args.physical_book.take() else {
        return calculate(args, None);
    };
    if args.physical_ask_usd_per_mt.is_some() {
        return Err(ToolError::invalid(
            "Choose either a supplied physical ask or the Verdaxis book.",
        ));
    }
    // Read at tool invocation. A long conversation may have started before an order expired.
    let now = Utc::now();
    let read = market::read_slice(
        &context.app,
        &book.market_product,
        &book.delivery_point,
        &book.availability_window,
        now,
    )
    .await?;
    let level = read
        .summary
        .best_real_ask_usd_per_mt
        .zip(read.summary.best_real_ask_quantity_mt);
    let (ask, size) = level.ok_or_else(|| {
        ToolError::invalid(
            "No real physical ask with known size for this market. Ask for a supplier quote.",
        )
    })?;
    args.physical_ask_usd_per_mt = Some(ask);
    let snapshot = HedgeBookSnapshot {
        market_product: book.market_product,
        delivery_point: book.delivery_point,
        availability_window: read.window,
        observed_at: now.to_rfc3339_opts(SecondsFormat::Millis, true),
        available_mt: plain_text(amounts::parse_exact(&size).ok_or_else(ToolError::unavailable)?),
    };
    calculate(args, Some(snapshot))
}

/// One matched quote set, shared between the chat calculator and manual
/// reviews. All components are required, including explicitly zero costs.
/// Validating scale and range before doing arithmetic keeps six-place
/// prices times six-place quantities exact within Decimal's precision.
pub(in crate::desk) struct MatchedQuotes {
    ask: Decimal,
    delivery: Decimal,
    other: Decimal,
    bid: Decimal,
}

impl MatchedQuotes {
    pub(in crate::desk) fn parse(
        physical_ask: &str,
        delivery: &str,
        other_costs: &str,
        exit_bid: &str,
    ) -> Result<Self, ToolError> {
        Ok(Self {
            ask: amount("physical ask", physical_ask, MAX_PRICE_USD, false)?,
            delivery: amount("delivery", delivery, MAX_PRICE_USD, true)?,
            other: amount("other costs", other_costs, MAX_PRICE_USD, true)?,
            bid: amount("exit bid", exit_bid, MAX_PRICE_USD, false)?,
        })
    }

    pub(in crate::desk) fn delivered(&self) -> Decimal {
        self.ask + self.delivery
    }

    pub(in crate::desk) fn spread_before_other_costs(&self) -> Decimal {
        self.delivered() - self.bid
    }

    pub(in crate::desk) fn spread(&self) -> Decimal {
        self.spread_before_other_costs() + self.other
    }

    pub(in crate::desk) fn effective(&self, entry: Decimal) -> Decimal {
        entry + self.spread()
    }

    pub(in crate::desk) fn meets_target(&self, target: Decimal, strict: bool) -> bool {
        let spread = self.spread();
        spread < target || (!strict && spread == target)
    }

    /// The bid at which spread equals target. A strict "below" watch
    /// requires a bid strictly above this value.
    pub(in crate::desk) fn bid_boundary(&self, target: Decimal) -> Decimal {
        self.delivered() + self.other - target
    }
}

/// A typed follow-up supplies every leg of a manually priced, matched stem.
/// Use the same calculator as check_hedge, including its limits and precision.
pub(in crate::desk) fn supplied(
    quantity: Decimal,
    entry: Decimal,
    quotes: MatchedQuotes,
    target: Option<(Decimal, bool)>,
) -> Option<ToolOutput> {
    calculate(
        Hedge {
            matched_long: true,
            quantity_mt: plain_text(quantity),
            entry_usd_per_mt: plain_text(entry),
            physical_ask_usd_per_mt: Some(plain_text(quotes.ask)),
            physical_book: None,
            exit_bid_usd_per_mt: plain_text(quotes.bid),
            delivery_usd_per_mt: plain_text(quotes.delivery),
            other_costs_usd_per_mt: plain_text(quotes.other),
            target_usd_per_mt: target.map(|(value, _)| plain_text(value)),
            target_comparator: target
                .and_then(|(_, strict)| strict.then_some(TargetComparator::Lt)),
            earlier_quotes: None,
        },
        None,
    )
    .ok()
}

/// A bid-only what-if keeps the buyer's two charges separate and compares
/// with the last calculation. A book price must always be fetched afresh.
pub(in crate::desk) fn reprice(card: &DeskArtifact, bid: &str) -> Option<ToolOutput> {
    let DeskArtifact::HedgeCheck {
        provenance: Provenance::Calculated,
        physical_book: None,
        quantity_mt,
        entry_usd_per_mt,
        physical_ask_usd_per_mt,
        exit_bid_usd_per_mt,
        delivery_usd_per_mt,
        other_costs_usd_per_mt,
        target_usd_per_mt,
        target_comparator,
        ..
    } = card
    else {
        return None;
    };
    let terms = Hedge {
        matched_long: true,
        quantity_mt: quantity_mt.clone(),
        entry_usd_per_mt: entry_usd_per_mt.clone(),
        physical_ask_usd_per_mt: Some(physical_ask_usd_per_mt.clone()),
        physical_book: None,
        exit_bid_usd_per_mt: bid.to_owned(),
        delivery_usd_per_mt: delivery_usd_per_mt.clone(),
        other_costs_usd_per_mt: other_costs_usd_per_mt.clone(),
        target_usd_per_mt: target_usd_per_mt.clone(),
        target_comparator: *target_comparator,
        earlier_quotes: Some(EarlierQuotes {
            physical_ask_usd_per_mt: physical_ask_usd_per_mt.clone(),
            delivery_usd_per_mt: delivery_usd_per_mt.clone(),
            other_costs_usd_per_mt: other_costs_usd_per_mt.clone(),
            exit_bid_usd_per_mt: exit_bid_usd_per_mt.clone(),
        }),
    };
    calculate(terms, None).ok()
}

/// The delivered subtotal excludes separate charges. Both models see
/// how those charges enter the spread and invoice exactly once. Only
/// private copies change, leaving saved cards replayable.
pub(in crate::desk) fn model_view(card: &mut serde_json::Value) {
    if card["artifact_type"] != "hedge_check" {
        return;
    }
    let rate = |name: &str| card[name].as_str().and_then(amounts::parse_exact);
    let (Some(subtotal), Some(fees), Some(bid), Some(gain), Some(spread), Some(net)) = (
        rate("delivered_usd_per_mt"),
        rate("other_costs_usd_per_mt"),
        rate("exit_bid_usd_per_mt"),
        rate("swap_gain_usd_per_mt"),
        rate("spread_usd_per_mt"),
        rate("effective_usd_per_mt"),
    ) else {
        return;
    };
    let Some(total) = subtotal.checked_add(fees) else {
        return;
    };
    if fees.is_zero()
        || total.checked_sub(bid) != Some(spread)
        || total.checked_sub(gain) != Some(net)
    {
        return;
    }
    let total = plain_text(total);
    let after_hedge = if gain.is_sign_negative() {
        format!("{total} + {} = {net}", gain.abs())
    } else {
        format!("{total} - {gain} = {net}")
    };
    if let Some(fields) = card.as_object_mut() {
        fields.shift_remove("delivered_usd_per_mt");
        fields.insert(
            "fuel_plus_delivery_before_other_costs_usd_per_mt".into(),
            json!(plain_text(subtotal)),
        );
        fields.insert(
            "total_cost_including_delivery_and_fees_usd_per_mt".into(),
            json!(total),
        );
        fields.insert(
            "calculation_usd_per_mt".into(),
            json!({
                "after_fees":format!("{subtotal} + {fees} = {total}"),
                "spread":format!("{total} - {bid} = {spread}"),
                "after_hedge":after_hedge
            }),
        );
    }
}

fn calculate(args: Hedge, book: Option<HedgeBookSnapshot>) -> Result<ToolOutput, ToolError> {
    if !args.matched_long {
        return Err(ToolError::invalid(
            "Confirm the matched long volume, index and pricing period first. Separate any residual exposure.",
        ));
    }
    let quantity = amount("quantity_mt", &args.quantity_mt, MAX_QUANTITY_MT, false)?;
    let entry = amount("entry", &args.entry_usd_per_mt, MAX_PRICE_USD, false)?;
    if let Some(snapshot) = &book
        && amounts::parse_exact(&snapshot.available_mt).is_none_or(|available| available < quantity)
    {
        return Err(ToolError::invalid(
            "The best real ask does not cover the full stem. Ask for a full-size quote.",
        ));
    }
    let quotes = MatchedQuotes::parse(
        args.physical_ask_usd_per_mt.as_deref().ok_or_else(|| {
            ToolError::invalid("Provide a physical ask or specify the Verdaxis market.")
        })?,
        &args.delivery_usd_per_mt,
        &args.other_costs_usd_per_mt,
        &args.exit_bid_usd_per_mt,
    )?;
    let target = args
        .target_usd_per_mt
        .as_deref()
        .map(|s| {
            amounts::parse_exact(s)
                .map(|v| v.normalize())
                .filter(|v| v.abs() <= MAX_PRICE_USD && v.scale() <= 6)
                .ok_or_else(|| {
                    ToolError::invalid(
                        "Use a signed spread up to 100000 USD/MT with up to six decimals.",
                    )
                })
        })
        .transpose()?;
    if target.is_none() && args.target_comparator.is_some() {
        return Err(ToolError::invalid("Specify a target spread in USD/mt."));
    }
    let strict = args.target_comparator == Some(TargetComparator::Lt);
    let delivered = quotes.delivered();
    let gain = quotes.bid - entry;
    let spread = quotes.spread();
    let effective = quotes.effective(entry);
    let artifact = DeskArtifact::HedgeCheck {
        artifact_id: Uuid::new_v4(),
        provenance: Provenance::Calculated,
        quantity_mt: plain_text(quantity),
        entry_usd_per_mt: plain_text(entry),
        exit_bid_usd_per_mt: plain_text(quotes.bid),
        physical_ask_usd_per_mt: plain_text(quotes.ask),
        physical_book: book.map(Box::new),
        delivery_usd_per_mt: plain_text(quotes.delivery),
        other_costs_usd_per_mt: plain_text(quotes.other),
        delivered_usd_per_mt: plain_text(delivered),
        spread_usd_per_mt: plain_text(spread),
        swap_gain_usd_per_mt: plain_text(gain),
        effective_usd_per_mt: plain_text(effective),
        target_usd_per_mt: target.map(plain_text),
        target_comparator: strict.then_some(TargetComparator::Lt),
        target_met: target.map(|t| quotes.meets_target(t, strict)),
    };
    let mut content = json!({
        "input_source":"scenario","executable":false,"provenance":"CALCULATED",
        "hedge":artifact,
        "minimum_exit_bid_usd_per_mt":null,
        "effective_total_usd":plain_text(quantity*effective),
        "distance_to_target_usd_per_mt":target.map(|t|plain_text((spread-t).abs()))
    });
    if let Some(target) = target {
        let boundary = quotes.bid_boundary(target);
        let condition = super::delivered::exit_bid_condition(boundary, strict);
        content["exit_bid_boundary_usd_per_mt"] = json!(plain_text(boundary));
        content["exit_bid_condition"] = json!(condition);
        if condition == "at_least" {
            content["minimum_exit_bid_usd_per_mt"] =
                content["exit_bid_boundary_usd_per_mt"].clone();
        }
    }
    if let Some(prev) = args.earlier_quotes {
        let old = MatchedQuotes::parse(
            &prev.physical_ask_usd_per_mt,
            &prev.delivery_usd_per_mt,
            &prev.other_costs_usd_per_mt,
            &prev.exit_bid_usd_per_mt,
        )?;
        let old_delivered = old.delivered();
        let old_spread = old.spread();
        // For an unchanged entry and size, a lower spread reduces the whole cost by this delta.
        content["comparison"] = json!({
            "earlier_delivered_usd_per_mt": plain_text(old_delivered),
            "earlier_bid_usd_per_mt": plain_text(old.bid),
            "earlier_other_costs_usd_per_mt": plain_text(old.other),
            "earlier_spread_usd_per_mt": plain_text(old_spread),
            "delivered_change_usd_per_mt": plain_text(delivered - old_delivered),
            "bid_change_usd_per_mt": plain_text(quotes.bid - old.bid),
            "spread_change_usd_per_mt": plain_text(spread - old_spread),
            "effective_total_change_usd": plain_text(quantity * (spread - old_spread)),
            "note": "Current minus earlier. Negative total change means lower hypothetical cost. No realized profit."
        });
    }
    Ok(ToolOutput::with_artifact(content, artifact))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    fn inputs() -> Value {
        json!({"matched_long":true,"quantity_mt":"500","entry_usd_per_mt":"2000",
            "exit_bid_usd_per_mt":"2050","physical_ask_usd_per_mt":"2060",
            "delivery_usd_per_mt":"20","other_costs_usd_per_mt":"0","target_usd_per_mt":"35"})
    }
    fn run(v: Value) -> Result<ToolOutput, ToolError> {
        calculate(super::super::parse_arguments(v)?, None)
    }
    #[test]
    fn standalone_terms_cannot_come_from_a_saved_size_and_a_previous_exit_bid() {
        let mut raw = inputs();
        raw["entry_usd_per_mt"] = json!("2052");
        let mut args: Hedge = serde_json::from_value(raw).unwrap();
        for new in [
            "Aurora fuel 2100, delivery 25, exit bid 2110.",
            "500 MT, same swap.",
            "500 MT at 2052.50",
        ] {
            assert!(!independent_position(&args, new));
        }
        assert!(independent_position(
            &args,
            "Separate $2,052 entry on a matched 500 MT."
        ));
        assert!(independent_position(&args, "500 吨，开仓价 2052。"));
        let pair = "Aurora, 500 MT, exit bid 2052, fuel 2060 plus 20 delivery.";
        args.exit_bid_usd_per_mt = "2052.00".into();
        assert!(!independent_position(&args, pair));
        assert!(independent_position(
            &args,
            "Matched 500 MT at 2052, exit also 2052."
        ));
        args.exit_bid_usd_per_mt = "2110".into();
        args.earlier_quotes = Some(EarlierQuotes {
            physical_ask_usd_per_mt: "2060".into(),
            delivery_usd_per_mt: "20".into(),
            other_costs_usd_per_mt: "0".into(),
            exit_bid_usd_per_mt: "2052".into(),
        });
        assert!(!independent_position(&args, pair));
    }

    #[test]
    fn delivered_premium_uses_exit_bid_and_cost_uses_entry() {
        let r = run(inputs()).unwrap();
        assert!(r.proposal_ids.is_empty());
        assert_eq!(r.artifacts.len(), 1);
        let c = &r.content["hedge"];
        assert_eq!(c["spread_usd_per_mt"], "30");
        assert_eq!(c["effective_usd_per_mt"], "2030");
        assert_eq!(c["swap_gain_usd_per_mt"], "50");
        assert_eq!(c["target_met"], true);
        assert_eq!(r.content["minimum_exit_bid_usd_per_mt"], "2045");
        assert_eq!(r.content["effective_total_usd"], "1015000");
        assert_eq!(r.content["distance_to_target_usd_per_mt"], "5");
        assert_eq!(
            serde_json::from_value::<DeskArtifact>(c.clone()).unwrap(),
            r.artifacts[0]
        );
    }
    #[test]
    fn a_higher_fuel_price_can_lower_the_total_and_delivery_can_reverse_it() {
        let mut v = inputs();
        v["earlier_quotes"] = json!({"physical_ask_usd_per_mt":"2040", "delivery_usd_per_mt":"20",
            "other_costs_usd_per_mt":"0", "exit_bid_usd_per_mt":"2000"});
        let r = run(v.clone()).unwrap();
        let change = &r.content["comparison"];
        assert_eq!(change["earlier_spread_usd_per_mt"], "60");
        assert_eq!(change["delivered_change_usd_per_mt"], "20");
        assert_eq!(change["bid_change_usd_per_mt"], "50");
        assert_eq!(change["spread_change_usd_per_mt"], "-30");
        assert_eq!(change["effective_total_change_usd"], "-15000");
        v["delivery_usd_per_mt"] = json!("50.01");
        assert_eq!(
            run(v.clone()).unwrap().content["comparison"]["effective_total_change_usd"],
            "5"
        );
        v["earlier_quotes"]
            .as_object_mut()
            .unwrap()
            .remove("delivery_usd_per_mt");
        assert!(run(v).is_err());
    }
    #[test]
    fn parallel_moves_leave_a_matched_stem_unchanged_even_at_a_loss() {
        for shift in -100..=100 {
            let mut v = inputs();
            v["physical_ask_usd_per_mt"] = json!((2060 + shift).to_string());
            v["exit_bid_usd_per_mt"] = json!((2050 + shift).to_string());
            let r = run(v).unwrap();
            assert_eq!(r.content["hedge"]["effective_usd_per_mt"], "2030");
            assert_eq!(
                r.content["hedge"]["swap_gain_usd_per_mt"],
                (50 + shift).to_string()
            );
        }
    }
    #[test]
    fn strict_and_inclusive_limits_differ_only_at_the_boundary() {
        let mut v = inputs();
        v["exit_bid_usd_per_mt"] = json!("2045");
        let legacy = run(v.clone()).unwrap();
        assert!(legacy.content["hedge"].get("target_comparator").is_none());
        assert_eq!(legacy.content["hedge"]["target_met"], true);
        for (mode, met, condition) in [("lt", false, "above"), ("lte", true, "at_least")] {
            v["target_comparator"] = json!(mode);
            let checked = run(v.clone()).unwrap();
            let facts = &checked.content;
            assert_eq!(facts["hedge"]["target_met"], met);
            assert_eq!(facts["exit_bid_condition"], condition);
            assert_eq!(facts["exit_bid_boundary_usd_per_mt"], "2045");
            assert_eq!(facts["minimum_exit_bid_usd_per_mt"].is_string(), met);
            let card: DeskArtifact = serde_json::from_value(facts["hedge"].clone()).unwrap();
            for (bid, inside) in [("2044.999999", false), ("2045", met), ("2045.000001", true)] {
                let revised = reprice(&card, bid).unwrap();
                assert_eq!(revised.content["hedge"]["target_met"], inside);
                assert_eq!(revised.content["exit_bid_condition"], condition);
            }
        }
        v["target_comparator"] = json!("gt");
        assert!(run(v.clone()).is_err());
        v["target_comparator"] = json!("lt");
        v["target_usd_per_mt"] = json!("2080");
        let any = run(v.clone()).unwrap();
        assert_eq!(any.content["exit_bid_condition"], "any_positive");
        assert!(any.content["minimum_exit_bid_usd_per_mt"].is_null());
        v.as_object_mut().unwrap().remove("target_usd_per_mt");
        assert!(run(v).is_err());
    }

    #[test]
    fn the_hedge_cost_includes_fees_before_the_bid_or_swap_gain_is_deducted() {
        for (ask, delivery, other, bid, entry, subtotal, all_in, spread, net) in [
            (
                "2100", "25", "2", "2147", "2000", "2125", "2127", "-20", "1980",
            ),
            ("865", "18", "3", "874", "910", "883", "886", "12", "922"),
            (
                "725.6", "14.3", "2.5", "730.25", "702.25", "739.9", "742.4", "12.15", "714.4",
            ),
            (
                "700",
                "2",
                "0.004001",
                "702",
                "650",
                "702",
                "702.004001",
                "0.004001",
                "650.004001",
            ),
            (
                "2060", "20", "0", "2052", "2000", "2080", "2080", "28", "2028",
            ),
        ] {
            let out = run(json!({
                "matched_long":true,"quantity_mt":"500","entry_usd_per_mt":entry,
                "physical_ask_usd_per_mt":ask,"delivery_usd_per_mt":delivery,
                "other_costs_usd_per_mt":other,"exit_bid_usd_per_mt":bid
            }))
            .unwrap();
            let h = &out.content["hedge"];
            assert_eq!(h["delivered_usd_per_mt"], subtotal);
            assert_eq!(h["spread_usd_per_mt"], spread);
            assert_eq!(h["effective_usd_per_mt"], net);
            let mut view = h.clone();
            model_view(&mut view);
            assert_eq!(h, &serde_json::to_value(&out.artifacts[0]).unwrap());
            if other == "0" {
                assert_eq!(&view, h);
                continue;
            }
            assert!(view.get("delivered_usd_per_mt").is_none());
            assert_eq!(
                view["fuel_plus_delivery_before_other_costs_usd_per_mt"],
                subtotal
            );
            assert_eq!(
                view["total_cost_including_delivery_and_fees_usd_per_mt"],
                all_in
            );
            let steps = &view["calculation_usd_per_mt"];
            assert_eq!(
                steps["after_fees"],
                format!("{subtotal} + {other} = {all_in}")
            );
            assert_eq!(steps["spread"], format!("{all_in} - {bid} = {spread}"));
            if entry == "702.25" {
                assert_eq!(steps["after_hedge"], "742.4 - 28 = 714.4");
            } else if entry == "910" {
                assert_eq!(steps["after_hedge"], "886 + 36 = 922");
            }
            let pristine = view.clone();
            model_view(&mut view);
            assert_eq!(view, pristine);
        }
    }

    #[test]
    fn signed_threshold_is_inclusive_and_optional() {
        let mut v = inputs();
        v["exit_bid_usd_per_mt"] = json!("2100");
        v["other_costs_usd_per_mt"] = json!("0.004001");
        v["target_usd_per_mt"] = json!("-19.995999");
        let r = run(v.clone()).unwrap();
        assert_eq!(r.content["hedge"]["target_met"], true);
        assert_eq!(r.content["hedge"]["effective_usd_per_mt"], "1980.004001");
        v["target_comparator"] = json!("lt");
        assert_eq!(
            run(v.clone()).unwrap().content["hedge"]["target_met"],
            false
        );
        v.as_object_mut().unwrap().remove("target_comparator");
        v["target_usd_per_mt"] = json!("-19.996");
        assert_eq!(
            run(v.clone()).unwrap().content["hedge"]["target_met"],
            false
        );
        v.as_object_mut().unwrap().remove("target_usd_per_mt");
        let unbounded = run(v).unwrap();
        assert!(unbounded.content["hedge"]["target_met"].is_null());
        assert!(
            unbounded.content["hedge"]
                .get("target_comparator")
                .is_none()
        );
        assert!(unbounded.content.get("exit_bid_condition").is_none());
    }
    #[test]
    fn refuse_unmatched_incomplete_or_unsafe_terms() {
        for (name, value) in [
            ("matched_long", json!(false)),
            ("physical_ask_usd_per_mt", Value::Null),
            ("other_costs_usd_per_mt", Value::Null),
            ("quantity_mt", json!("0")),
            ("exit_bid_usd_per_mt", json!("1e3")),
            ("target_usd_per_mt", json!("-100001")),
            ("delivery_usd_per_mt", json!("-1")),
            ("physical_ask_usd_per_mt", json!("1.0000001")),
            ("place_order", json!(true)),
        ] {
            let mut v = inputs();
            v[name] = value;
            assert!(run(v).is_err(), "{name}");
        }
    }
}
