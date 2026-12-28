//! Adapter contract (flat JSON, no optional or additional fields).
//!
//! Both legs use status, quote_id (1–120 trimmed characters) and observed_at.
//! A withdrawal has status "withdrawn" and ends there. A "firm" observation
//! adds valid_until, unit "USD/MT", quantity_mt and these leg-specific fields:
//!
//! * swap: side "bid", hedge_period, open_long true, prior_fixings false,
//!   entry_usd_per_mt, exit_bid_usd_per_mt, broker_fees_included and
//!   broker_fees_usd_per_mt.
//! * supply: side "ask", vessel, port, product, delivery_window, slot_confirmed
//!   true, physical_ask_usd_per_mt, delivery_included, delivery_usd_per_mt,
//!   other_costs_included and other_costs_usd_per_mt.
//!
//! Amounts are exact unsigned decimal strings, at most six places. Each
//! included flag is a boolean. Included costs require an explicit zero,
//! excluded costs their complete incremental amount (including barging in
//! delivery). The broker never needs vessel details or the supplier hedge
//! details. The adapter authenticates the subscription outside this module.
//!
//! Timestamps are RFC3339 instants with a zone, through microseconds. A pair
//! expires at the first firm deadline, 60-second age limit or booking cutoff.
//! Even two unexpired quotes cannot be paired more than 15 seconds apart.
use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::super::{Watch, review::ReviewRequest, reviewed, valid_decimal_shape};
use crate::desk::{
    amounts::{MAX_PRICE_USD, parse_exact, plain_text},
    is_bounded_text,
};

type Checked<T> = Result<T, &'static str>;
pub(super) const AGE: Duration = Duration::seconds(60);
const SKEW: Duration = Duration::seconds(15);

struct Firm {
    at: DateTime<Utc>,
    until: DateTime<Utc>,
    price: Decimal,
    delivery: Decimal,
    fees: Decimal,
}

pub(super) fn instant(value: &Value) -> Checked<DateTime<Utc>> {
    let raw = value.as_str().ok_or("invalid")?;
    // Reject rounding (including silently truncated fractional digits) at
    // freshness boundaries, and leap seconds unsupported by the store.
    let at = DateTime::parse_from_rfc3339(raw).map_err(|_| "invalid")?;
    if raw
        .split_once('.')
        .is_some_and(|(_, fraction)| fraction.bytes().take_while(u8::is_ascii_digit).count() > 6)
        || at.timestamp_subsec_nanos() >= 1_000_000_000
    {
        return Err("invalid");
    }
    Ok(at.to_utc())
}

fn amount(value: &Value, zero_allowed: bool) -> Checked<Decimal> {
    value
        .as_str()
        .filter(|s| valid_decimal_shape(s))
        .and_then(parse_exact)
        .filter(|n| *n <= MAX_PRICE_USD && (zero_allowed || *n > Decimal::ZERO))
        .ok_or("invalid")
}

fn cost(value: &Value, included: &Value) -> Checked<Decimal> {
    let charge = amount(value, true)?;
    if included.as_bool().ok_or("invalid")? && !charge.is_zero() {
        return Err("invalid");
    }
    Ok(charge)
}

fn active(watch: &Watch, now: DateTime<Utc>) -> Checked<()> {
    if watch.status != "active" || watch.terms.cutoff_at <= now {
        return Err("inactive");
    }
    watch.terms.hedge().map_err(|_| "invalid")?;
    watch.terms.validate(now).map_err(|_| "invalid")
}

/// None represents a valid withdrawal. Never fall back to an older firm
/// quote after a withdrawal or a rejected replacement.
fn read(leg: &str, q: &Value, watch: &Watch, now: DateTime<Utc>) -> Checked<Option<Firm>> {
    let fields = q.as_object().ok_or("invalid")?;
    if q["invalid"] == "stale" {
        return Err("stale");
    }
    let id = q["quote_id"].as_str().ok_or("invalid")?;
    if !matches!(leg, "swap" | "supply") || id.trim() != id || !is_bounded_text(id, 120) {
        return Err("invalid");
    }
    let at = instant(&q["observed_at"])?;
    if watch
        .coverage_confirmed_at
        .is_some_and(|cutoff| at <= cutoff)
    {
        return Err("stale");
    }
    if at > now {
        return Err("invalid");
    }
    if now - at >= AGE {
        return Err("stale");
    }
    if q["status"] == "withdrawn" && fields.len() == 3 {
        return Ok(None);
    }
    if q["status"] != "firm" || q["unit"] != "USD/MT" {
        return Err("invalid");
    }
    let until = instant(&q["valid_until"])?;
    if until <= now {
        return Err("expired");
    }
    let terms = &watch.terms;
    if Some(amount(&q["quantity_mt"], false)?) != parse_exact(&terms.quantity_mt) {
        return Err("mismatch");
    }
    // Every field is required and checked by name. With six common keys,
    // exact object sizes also reject any unsupported or cross-leg terms.
    let (price, delivery, fees) = match leg {
        "swap" => {
            let hedge = terms.hedge().map_err(|_| "invalid")?;
            if fields.len() != 14
                || q["side"] != "bid"
                || q["open_long"] != true
                || q["prior_fixings"] != false
                || q["hedge_period"] != hedge.hedge_period
                || Some(amount(&q["entry_usd_per_mt"], false)?)
                    != parse_exact(&hedge.entry_usd_per_mt)
            {
                return Err("mismatch");
            }
            (
                amount(&q["exit_bid_usd_per_mt"], false)?,
                Decimal::ZERO,
                cost(&q["broker_fees_usd_per_mt"], &q["broker_fees_included"])?,
            )
        }
        "supply" => {
            if fields.len() != 17
                || q["side"] != "ask"
                || q["slot_confirmed"] != true
                || q["vessel"] != terms.vessel
                || q["port"] != terms.port
                || q["product"] != terms.product
                || q["delivery_window"] != terms.delivery_window
            {
                return Err("mismatch");
            }
            (
                amount(&q["physical_ask_usd_per_mt"], false)?,
                cost(&q["delivery_usd_per_mt"], &q["delivery_included"])?,
                cost(&q["other_costs_usd_per_mt"], &q["other_costs_included"])?,
            )
        }
        _ => return Err("invalid"),
    };
    Ok(Some(Firm {
        at,
        until: until.min(at + AGE),
        price,
        delivery,
        fees,
    }))
}

pub(super) fn validate(leg: &str, quote: &Value, watch: &Watch, now: DateTime<Utc>) -> Checked<()> {
    active(watch, now)?;
    read(leg, quote, watch, now).map(|_| ())
}

pub(super) fn evaluate(
    swap: Option<&Value>,
    supply: Option<&Value>,
    watch: &Watch,
    now: DateTime<Utc>,
) -> Value {
    pair(swap, supply, watch, now)
        .unwrap_or_else(|reason| json!({"state":"waiting","reason":reason}))
}

fn pair(
    swap: Option<&Value>,
    supply: Option<&Value>,
    watch: &Watch,
    now: DateTime<Utc>,
) -> Checked<Value> {
    active(watch, now)?;
    let (swap, supply) = match (swap, supply) {
        (None, None) => return Err("missing_both"),
        (None, _) => return Err("missing_swap"),
        (_, None) => return Err("missing_supply"),
        (Some(bid), Some(ask)) => (
            read("swap", bid, watch, now)?.ok_or("withdrawn")?,
            read("supply", ask, watch, now)?.ok_or("withdrawn")?,
        ),
    };
    if (swap.at - supply.at).abs() > SKEW {
        return Err("skew");
    }
    // `other_costs` is the total incremental charge across both legs as
    // in manual reviews. The separate broker number is a breakdown only.
    let other = plain_text(swap.fees + supply.fees);
    let ask = plain_text(supply.price);
    let delivery = plain_text(supply.delivery);
    let bid = plain_text(swap.price);
    let request: ReviewRequest = serde_json::from_value(json!({
        "expected_revision":watch.revision, "physical_ask_usd_per_mt":ask,
        "delivery_usd_per_mt":delivery,"other_costs_usd_per_mt":other,"exit_bid_usd_per_mt":bid
    }))
    .map_err(|_| "invalid")?;
    let review = serde_json::to_value(reviewed(watch, &request, now).map_err(|_| "invalid")?)
        .map_err(|_| "invalid")?;
    Ok(json!({
        "state":if review["target_met"]==true {"inside"} else {"outside"},
        "observed_at":swap.at.max(supply.at),
        "valid_until":swap.until.min(supply.until).min(watch.terms.cutoff_at),
        "swap_at":swap.at, "supply_at":supply.at,
        "physical_ask_usd_per_mt":ask, "exit_bid_usd_per_mt":bid,
        "delivery_usd_per_mt":delivery, "other_costs_usd_per_mt":other,
        "broker_fees_usd_per_mt":plain_text(swap.fees),
        "spread_usd_per_mt":review["spread_usd_per_mt"],
        "effective_usd_per_mt":review["effective_usd_per_mt"],
        "effective_total_usd":review["effective_total_usd"]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::watches::{Comparator, tests::watch};

    fn setup() -> (Watch, DateTime<Utc>, Value, Value) {
        let w = watch();
        let now = w.terms.cutoff_at - Duration::hours(1);
        let swap = json!({
            "status":"firm","quote_id":"broker-private-19","unit":"USD/MT",
            "observed_at":now,"valid_until":now+Duration::seconds(90),
            "quantity_mt":"500.00","side":"bid","open_long":true,"prior_fixings":false,
            "entry_usd_per_mt":"2000.00","hedge_period":w.terms.hedge().unwrap().hedge_period,
            "exit_bid_usd_per_mt":"2052.00","broker_fees_included":false,"broker_fees_usd_per_mt":"1.50"
        });
        let supply = json!({
            "status":"firm","quote_id":"supplier-private-52","unit":"USD/MT",
            "observed_at":now,"valid_until":now+Duration::seconds(90),
            "vessel":w.terms.vessel,"product":w.terms.product,"port":w.terms.port,
            "delivery_window":w.terms.delivery_window,"quantity_mt":"500","slot_confirmed":true,
            "side":"ask","physical_ask_usd_per_mt":"2060.00",
            "delivery_included":false,"delivery_usd_per_mt":"20",
            "other_costs_included":false,"other_costs_usd_per_mt":"0.50"
        });
        (w, now, swap, supply)
    }

    #[test]
    fn even_two_fresh_quotes_cannot_trigger_a_physical_booking() {
        let (_, now, bid, ask) = setup();
        let watch = crate::desk::watches::tests::physical_watch();
        assert_eq!(validate("swap", &bid, &watch, now), Err("invalid"));
        assert_eq!(validate("supply", &ask, &watch, now), Err("invalid"));
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &watch, now),
            json!({"state":"waiting","reason":"invalid"})
        );
    }

    #[test]
    fn healthy_output_is_private_and_counts_fees_once() {
        let (w, now, bid, ask) = setup();
        assert_eq!(validate("supply", &ask, &w, now), Ok(()));
        assert_eq!(validate("swap", &bid, &w, now), Ok(()));
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now),
            json!({
                "state":"inside","swap_at":now,"supply_at":now,"observed_at":now,
                "valid_until":now+AGE,"physical_ask_usd_per_mt":"2060","exit_bid_usd_per_mt":"2052",
                "delivery_usd_per_mt":"20","other_costs_usd_per_mt":"2","broker_fees_usd_per_mt":"1.5",
                "spread_usd_per_mt":"30","effective_usd_per_mt":"2030","effective_total_usd":"1015000"
            })
        );
    }

    #[test]
    fn every_field_is_required_and_unknown_terms_are_never_ignored() {
        let (w, now, bid, ask) = setup();
        for (leg, q) in [("swap", &bid), ("supply", &ask)] {
            for key in q.as_object().unwrap().keys() {
                let mut altered = q.clone();
                altered.as_object_mut().unwrap().remove(key);
                assert!(validate(leg, &altered, &w, now).is_err(), "{leg}.{key}");
                altered["unrecognized"] = json!(true);
                assert!(validate(leg, &altered, &w, now).is_err(), "{leg}.{key}");
            }
            for (key, value) in [
                ("subscription_id", json!("other")),
                ("status", json!("indicative")),
                ("unit", json!("EUR/MT")),
                ("quote_id", json!(" bad ")),
                ("quote_id", json!("x".repeat(121))),
                ("quote_id", json!("")),
                ("quote_id", json!("x\ny")),
                ("quantity_mt", json!("499.99")),
                ("quantity_mt", json!("500.01")),
            ] {
                let mut altered = q.clone();
                altered[key] = value;
                assert!(validate(leg, &altered, &w, now).is_err(), "{leg}.{key}");
            }
        }
        assert!(validate("swap", &ask, &w, now).is_err());
        assert!(validate("supply", &bid, &w, now).is_err());
        assert!(validate("index", &bid, &w, now).is_err());
    }

    #[test]
    fn keep_the_confirmed_slot_and_open_hedge_exactly_matched() {
        let (w, now, bid, ask) = setup();
        for (key, value) in [
            ("side", json!("ask")),
            ("open_long", json!(false)),
            ("prior_fixings", json!(true)),
            ("entry_usd_per_mt", json!("2000.000001")),
            ("hedge_period", json!("February")),
        ] {
            let mut changed = bid.clone();
            changed[key] = value;
            assert_eq!(validate("swap", &changed, &w, now), Err("mismatch"));
            assert_eq!(
                evaluate(Some(&changed), Some(&ask), &w, now),
                json!({"state":"waiting","reason":"mismatch"})
            );
        }
        for (key, value) in [
            ("side", json!("bid")),
            ("slot_confirmed", json!(false)),
            ("port", json!("ARA")),
            ("product", json!("Methanol")),
            ("vessel", json!("Aurora II")),
            ("delivery_window", json!("Friday")),
        ] {
            let mut changed = ask.clone();
            changed[key] = value;
            assert_eq!(validate("supply", &changed, &w, now), Err("mismatch"));
        }
    }

    #[test]
    fn included_costs_require_explicit_zero_and_never_double_count() {
        let (w, now, mut bid, mut ask) = setup();
        for (leg, q, flag, charge) in [
            (
                "swap",
                &bid,
                "broker_fees_included",
                "broker_fees_usd_per_mt",
            ),
            ("supply", &ask, "delivery_included", "delivery_usd_per_mt"),
            (
                "supply",
                &ask,
                "other_costs_included",
                "other_costs_usd_per_mt",
            ),
        ] {
            let mut changed = q.clone();
            changed[flag] = json!(true);
            assert_eq!(validate(leg, &changed, &w, now), Err("invalid"));
            changed[charge] = json!("0");
            assert_eq!(validate(leg, &changed, &w, now), Ok(()));
            changed[flag] = Value::Null;
            assert!(validate(leg, &changed, &w, now).is_err());
        }
        ask["delivery_usd_per_mt"] = json!("25");
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now)["state"],
            "outside"
        );
        bid["broker_fees_usd_per_mt"] = json!("0");
        bid["broker_fees_included"] = json!(true);
        assert_eq!(evaluate(Some(&bid), Some(&ask), &w, now)["state"], "inside");
    }

    #[test]
    fn reject_unsafe_decimal_forms_and_combined_costs_outside_manual_limits() {
        let (w, now, bid, mut ask) = setup();
        for bad in [
            json!(0.1),
            json!("-.1"),
            json!("-1"),
            json!("1e3"),
            json!("1.0000001"),
            json!("100000.000001"),
            json!(" 1"),
            json!("1."),
            json!("NaN"),
            Value::Null,
        ] {
            for key in [
                "physical_ask_usd_per_mt",
                "delivery_usd_per_mt",
                "other_costs_usd_per_mt",
            ] {
                let mut changed = ask.clone();
                changed[key] = bad.clone();
                assert!(
                    validate("supply", &changed, &w, now).is_err(),
                    "{key}={bad}"
                );
            }
        }
        ask["other_costs_usd_per_mt"] = json!("100000");
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now),
            json!({"state":"waiting","reason":"invalid"})
        );
        ask["physical_ask_usd_per_mt"] = json!("0");
        assert!(validate("supply", &ask, &w, now).is_err());
    }

    #[test]
    fn signed_boundary_keeps_twelve_places_in_totals() {
        let (mut w, now, mut bid, mut ask) = setup();
        w.terms.quantity_mt = "500.000001".into();
        bid["quantity_mt"] = json!(w.terms.quantity_mt);
        ask["quantity_mt"] = json!(w.terms.quantity_mt);
        bid["exit_bid_usd_per_mt"] = json!("2082.000001");
        w.terms.hedge_mut().target_usd_per_mt = "-0.000001".into();
        let result = evaluate(Some(&bid), Some(&ask), &w, now);
        assert_eq!(result["spread_usd_per_mt"], "-0.000001");
        assert_eq!(result["effective_usd_per_mt"], "1999.999999");
        assert_eq!(result["effective_total_usd"], "1000000.001499999999");
        assert_eq!(result["state"], "outside");
        w.terms.hedge_mut().comparator = Comparator::Lte;
        assert_eq!(evaluate(Some(&bid), Some(&ask), &w, now)["state"], "inside");
    }

    #[test]
    fn pair_deadline_is_exclusive_and_never_outlives_a_leg_or_booking() {
        let (mut w, now, mut bid, mut ask) = setup();
        let tick = Duration::microseconds(1);
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now + AGE - tick)["state"],
            "inside"
        );
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now + AGE)["reason"],
            "stale"
        );
        bid["valid_until"] = json!(now + Duration::seconds(42));
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now)["valid_until"],
            bid["valid_until"]
        );
        ask["valid_until"] = json!(now + Duration::seconds(13));
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now)["valid_until"],
            ask["valid_until"]
        );
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now + Duration::seconds(13))["reason"],
            "expired"
        );
        w.terms.cutoff_at = now + tick;
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now)["valid_until"],
            json!(w.terms.cutoff_at)
        );
        assert_eq!(
            evaluate(Some(&bid), Some(&ask), &w, now + tick)["reason"],
            "inactive"
        );
    }

    #[test]
    fn skew_and_age_use_instants_in_both_directions() {
        let (w, now, bid, ask) = setup();
        for earlier_swap in [true, false] {
            let mut b = bid.clone();
            let mut a = ask.clone();
            let earlier = now - SKEW;
            let offset = earlier.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
            if earlier_swap {
                b["observed_at"] = json!(offset);
            } else {
                a["observed_at"] = json!(offset);
            }
            let result = evaluate(Some(&b), Some(&a), &w, now);
            assert_eq!(result["observed_at"], json!(now));
            assert_eq!(result["valid_until"], json!(earlier + AGE));
            let old = earlier - Duration::microseconds(1);
            if earlier_swap {
                b["observed_at"] = json!(old);
            } else {
                a["observed_at"] = json!(old);
            }
            assert_eq!(
                evaluate(Some(&b), Some(&a), &w, now),
                json!({"state":"waiting","reason":"skew"})
            );
        }
    }

    #[test]
    fn invalid_or_future_clocks_cannot_supply_evidence() {
        let (w, now, mut bid, _) = setup();
        for value in [
            json!(now + Duration::microseconds(1)),
            json!("2030-01-01T00:00:00"),
            json!("2030-01-01T00:00:00.1234567Z"),
            json!("2030-01-01T00:00:60Z"),
            json!(1234),
        ] {
            bid["observed_at"] = value;
            assert_eq!(validate("swap", &bid, &w, now), Err("invalid"));
        }
    }

    #[test]
    fn withdrawals_and_missing_or_inactive_legs_never_echo_a_previous_price() {
        let (mut w, now, bid, ask) = setup();
        let mut withdrawal = json!({"status":"withdrawn","quote_id":"private","observed_at":now});
        for leg in ["swap", "supply"] {
            assert_eq!(validate(leg, &withdrawal, &w, now), Ok(()));
        }
        for (b, a, reason) in [
            (None, None, "missing_both"),
            (None, Some(&ask), "missing_swap"),
            (Some(&bid), None, "missing_supply"),
            (Some(&withdrawal), Some(&ask), "withdrawn"),
            (Some(&bid), Some(&withdrawal), "withdrawn"),
        ] {
            assert_eq!(
                evaluate(b, a, &w, now),
                json!({"state":"waiting","reason":reason})
            );
        }
        assert_eq!(validate("swap", &withdrawal, &w, now + AGE), Err("stale"));
        withdrawal["exit_bid_usd_per_mt"] = json!("10");
        assert!(validate("swap", &withdrawal, &w, now).is_err());
        for status in ["paused", "stopped", "expired"] {
            w.status = status.into();
            assert_eq!(
                evaluate(Some(&bid), Some(&ask), &w, now),
                json!({"state":"waiting","reason":"inactive"})
            );
        }
    }
}
