//! Buyer scenarios. These tools price the supplied assumptions only. They have
//! no access to live offers, vessel movements, commitments or contract terms.
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;

use super::{ToolError, ToolOutput};
use crate::desk::amounts::{self, MAX_PRICE_USD, MAX_QUANTITY_MT, plain_text};

pub const COMPARE_PORT_COSTS: (&str, &str) = (
    "Compare the same stem at a planned call and an alternative requiring a deviation. \
     Use decimal strings for supplied assumptions. Delivery includes only charges outside \
     the ask, including barging. Extra fuel and port fees are incremental USD for the whole \
     voyage. Ask for missing figures. Use zero only for known zero or included charges.",
    r#"{"type":"object","properties":{
        "quantity_mt":{"type":"string"},
        "planned_ask_usd_per_mt":{"type":"string"},
        "planned_delivery_usd_per_mt":{"type":"string"},
        "alternate_ask_usd_per_mt":{"type":"string"},
        "alternate_delivery_usd_per_mt":{"type":"string"},
        "extra_fuel_usd":{"type":"string"},
        "extra_port_fees_usd":{"type":"string"},
        "extra_hours":{"type":"string"},
        "hourly_cost_usd":{"type":"string"}
    },"required":["quantity_mt","planned_ask_usd_per_mt","planned_delivery_usd_per_mt",
        "alternate_ask_usd_per_mt","alternate_delivery_usd_per_mt","extra_fuel_usd",
        "extra_port_fees_usd","extra_hours","hourly_cost_usd"],"additionalProperties":false}"#,
);

pub const CHECK_ANNUAL_VOLUME: (&str, &str) = (
    "Compare one offer with uncommitted annual demand for the same product, port and year. \
     Supply offer_mt plus either the buyer's stated uncovered_mt alone or all three of \
     eligible_calls, stem_mt and committed_mt. Never mix the two methods. Ask for missing \
     demand or commitments. Past deliveries cannot establish future demand. Use decimal strings in MT.",
    r#"{"type":"object","properties":{
        "uncovered_mt":{"type":"string","description":"Annual MT the buyer still needs, already net of commitments."},
        "eligible_calls":{"type":"integer","minimum":0,"maximum":65535},
        "stem_mt":{"type":"string","description":"Expected MT per eligible call."},
        "committed_mt":{"type":"string","description":"Annual MT already covered for these calls."},
        "offer_mt":{"type":"string","description":"MT offered in one annual quote or term offer."}
    },"required":["offer_mt"],"additionalProperties":false}"#,
);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortCosts {
    quantity_mt: String,
    planned_ask_usd_per_mt: String,
    planned_delivery_usd_per_mt: String,
    alternate_ask_usd_per_mt: String,
    alternate_delivery_usd_per_mt: String,
    extra_fuel_usd: String,
    extra_port_fees_usd: String,
    extra_hours: String,
    hourly_cost_usd: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum AnnualVolume {
    Uncovered {
        uncovered_mt: String,
        offer_mt: String,
    },
    Calls {
        eligible_calls: u16,
        stem_mt: String,
        committed_mt: String,
        offer_mt: String,
    },
}

// Six decimal places per operand keep all products exact, even at the
// largest supported stem and rate. Round neither side before comparing.
pub(super) fn amount(
    name: &str,
    raw: &str,
    max: Decimal,
    allow_zero: bool,
) -> Result<Decimal, ToolError> {
    amounts::parse_exact(raw)
        .map(|n| n.normalize())
        .filter(|n| {
            n.scale() <= 6 && *n <= max && (*n > Decimal::ZERO || allow_zero && n.is_zero())
        })
        .ok_or_else(|| {
            let lower = if allow_zero {
                "at least zero"
            } else {
                "above zero"
            };
            ToolError::invalid(format!(
                "Use a decimal {lower} and at most {max} with up to six decimal places for {name}."
            ))
        })
}

pub fn compare_port_costs(args: PortCosts) -> Result<ToolOutput, ToolError> {
    let quantity = amount("quantity_mt", &args.quantity_mt, MAX_QUANTITY_MT, false)?;
    let ask = amount(
        "planned_ask_usd_per_mt",
        &args.planned_ask_usd_per_mt,
        MAX_PRICE_USD,
        false,
    )?;
    let delivery = amount(
        "planned_delivery_usd_per_mt",
        &args.planned_delivery_usd_per_mt,
        MAX_PRICE_USD,
        true,
    )?;
    let other = amount(
        "alternate_ask_usd_per_mt",
        &args.alternate_ask_usd_per_mt,
        MAX_PRICE_USD,
        false,
    )?;
    let other_delivery = amount(
        "alternate_delivery_usd_per_mt",
        &args.alternate_delivery_usd_per_mt,
        MAX_PRICE_USD,
        true,
    )?;
    let max_cost = MAX_QUANTITY_MT * MAX_PRICE_USD;
    let fuel = amount("extra_fuel_usd", &args.extra_fuel_usd, max_cost, true)?;
    let fees = amount(
        "extra_port_fees_usd",
        &args.extra_port_fees_usd,
        max_cost,
        true,
    )?;
    let hours = amount("extra_hours", &args.extra_hours, Decimal::from(8784), true)?;
    let hourly = amount("hourly_cost_usd", &args.hourly_cost_usd, max_cost, true)?;
    let planned = quantity * (ask + delivery);
    let alternate = quantity * (other + other_delivery);
    let time_cost = hours * hourly;
    let deviation = fuel + fees + time_cost;
    let difference = alternate + deviation - planned;
    let cheaper = match difference.cmp(&Decimal::ZERO) {
        std::cmp::Ordering::Less => "alternate",
        std::cmp::Ordering::Equal => "equal",
        std::cmp::Ordering::Greater => "planned",
    };
    Ok(ToolOutput::content(json!({
        "provenance":"CALCULATED", "input_source":"scenario", "executable":false,
        "quantity_mt":plain_text(quantity),
        "planned_delivered_usd_per_mt":plain_text(ask + delivery),
        "alternate_delivered_usd_per_mt":plain_text(other + other_delivery),
        "planned_total_usd":plain_text(planned),
        "alternate_delivered_usd":plain_text(alternate),
        "extra_hours":plain_text(hours),
        "time_cost_usd":plain_text(time_cost),
        "deviation_cost_usd":plain_text(deviation),
        "break_even_deviation_usd":(planned >= alternate).then(||plain_text(planned - alternate)),
        "alternate_total_usd":plain_text(alternate + deviation),
        "cheaper_option":cheaper, "cost_difference_usd":plain_text(difference.abs()),
        "note":"Scenario only. Check range, berth and delivery windows, certification and compliance cost differences."
    })))
}

pub fn check_annual_volume(args: AnnualVolume) -> Result<ToolOutput, ToolError> {
    let max_annual = Decimal::from(u16::MAX) * MAX_QUANTITY_MT;
    let (uncovered, offer_mt, calls) = match args {
        AnnualVolume::Uncovered {
            uncovered_mt,
            offer_mt,
        } => (
            amount("uncovered_mt", &uncovered_mt, max_annual, true)?,
            offer_mt,
            None,
        ),
        AnnualVolume::Calls {
            eligible_calls,
            stem_mt,
            committed_mt,
            offer_mt,
        } => {
            let stem = amount("stem_mt", &stem_mt, MAX_QUANTITY_MT, false)?;
            let committed = amount("committed_mt", &committed_mt, max_annual, true)?;
            let demand = Decimal::from(eligible_calls) * stem;
            (
                (demand - committed).max(Decimal::ZERO),
                offer_mt,
                Some((eligible_calls, stem, demand, committed)),
            )
        }
    };
    let offer = amount("offer_mt", &offer_mt, max_annual, false)?;
    let potential = uncovered.min(offer);
    let mut result = json!({
        "provenance":"CALCULATED", "input_source":"scenario", "executable":false,
        "uncovered_mt":plain_text(uncovered), "offer_mt":plain_text(offer),
        "potential_fit_mt":plain_text(potential),
        "excess_offer_mt":plain_text(offer - potential),
        "remaining_demand_mt":plain_text(uncovered - potential),
        "note":"Annual upper bound only. Check windows, minimum lifts, specifications, certification, pricing and take-or-pay terms."
    });
    // A net figure tells us nothing about the buyer's schedule or gross demand.
    if let Some((count, stem, demand, committed)) = calls {
        result["eligible_calls"] = json!(count);
        result["stem_mt"] = json!(plain_text(stem));
        result["annual_demand_mt"] = json!(plain_text(demand));
        result["committed_mt"] = json!(plain_text(committed));
    }
    Ok(ToolOutput::content(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ports(hours: &str) -> PortCosts {
        serde_json::from_value(json!({
            "quantity_mt":"500", "planned_ask_usd_per_mt":"2060", "planned_delivery_usd_per_mt":"20",
            "alternate_ask_usd_per_mt":"2020", "alternate_delivery_usd_per_mt":"25",
            "extra_fuel_usd":"9000", "extra_port_fees_usd":"3500", "extra_hours":hours,
            "hourly_cost_usd":"1000"
        })).unwrap()
    }

    #[test]
    fn cheaper_ask_loses_when_the_detour_costs_more_than_the_saving() {
        for (hours, cheaper, difference) in [
            ("12", "planned", "7000"),
            ("5", "equal", "0"),
            ("4", "alternate", "1000"),
            ("5.000001", "planned", "0.001"),
        ] {
            let result = compare_port_costs(ports(hours)).unwrap();
            assert_eq!(result.content["break_even_deviation_usd"], "17500");
            assert_eq!(result.content["cheaper_option"], cheaper);
            assert_eq!(result.content["cost_difference_usd"], difference);
            assert_eq!(result.content["executable"], false);
            assert!(result.artifacts.is_empty() && result.proposal_ids.is_empty());
        }
    }

    #[test]
    fn missing_or_impossible_costs_are_not_free() {
        for input in ["", "-1", "0.0000001", "1e2", "8785"] {
            assert!(compare_port_costs(ports(input)).is_err());
        }
        let mut input = ports("0");
        input.quantity_mt = "100000.01".into();
        assert!(compare_port_costs(input).is_err());
    }

    fn annual(calls: u16, committed: &str) -> AnnualVolume {
        AnnualVolume::Calls {
            eligible_calls: calls,
            stem_mt: "750".into(),
            committed_mt: committed.into(),
            offer_mt: "10000".into(),
        }
    }

    #[test]
    fn stated_uncovered_demand_uses_exact_tonnes_without_inventing_calls() {
        for (uncovered, offer, fit, excess, remaining) in [
            ("8000", "10000.25", "8000", "2000.25", "0"),
            ("10000.250001", "10000.25", "10000.25", "0", "0.000001"),
            ("0", "10000.25", "0", "10000.25", "0"),
            ("6553500000", "6553500000", "6553500000", "0", "0"),
        ] {
            let args =
                serde_json::from_value(json!({"uncovered_mt":uncovered,"offer_mt":offer})).unwrap();
            let result = check_annual_volume(args).unwrap();
            assert!(result.artifacts.is_empty() && result.proposal_ids.is_empty());
            let data = &result.content;
            assert_eq!(data["provenance"], "CALCULATED");
            assert_eq!(data["input_source"], "scenario");
            assert_eq!(data["executable"], false);
            assert_eq!(data["uncovered_mt"], uncovered);
            assert_eq!(data["potential_fit_mt"], fit);
            assert_eq!(data["excess_offer_mt"], excess);
            assert_eq!(data["remaining_demand_mt"], remaining);
            for key in [
                "eligible_calls",
                "stem_mt",
                "annual_demand_mt",
                "committed_mt",
            ] {
                assert!(data.get(key).is_none());
            }
        }
    }

    #[test]
    fn annual_demand_requires_one_complete_method_and_a_positive_offer() {
        for input in [
            json!({"offer_mt":"10000"}),
            json!({"uncovered_mt":"8000"}),
            json!({"offer_mt":"10000","uncovered_mt":8000}),
            json!({"offer_mt":"10000","uncovered_mt":"8000","committed_mt":"0"}),
            json!({"offer_mt":"10000","uncovered_mt":"8000","eligible_calls":12,
                   "stem_mt":"750","committed_mt":"1000"}),
            json!({"offer_mt":"10000","recorded_mt":"8000"}),
        ] {
            assert!(serde_json::from_value::<AnnualVolume>(input).is_err());
        }
        for (uncovered, offer) in [
            ("-1", "10000"),
            ("8000", "0"),
            ("1e3", "10000"),
            ("0.0000001", "1"),
            ("6553500000.000001", "10000"),
        ] {
            let args =
                serde_json::from_value(json!({"uncovered_mt":uncovered,"offer_mt":offer})).unwrap();
            assert!(check_annual_volume(args).is_err());
        }
    }

    #[test]
    fn recurring_calls_cover_only_uncommitted_tonnes() {
        let result = check_annual_volume(annual(12, "1000")).unwrap();
        assert_eq!(result.content["annual_demand_mt"], "9000");
        assert_eq!(result.content["potential_fit_mt"], "8000");
        assert_eq!(result.content["excess_offer_mt"], "2000");
        assert_eq!(result.content["remaining_demand_mt"], "0");
        assert!(result.artifacts.is_empty() && result.proposal_ids.is_empty());
        let larger = check_annual_volume(annual(15, "1000.25")).unwrap();
        assert_eq!(larger.content["remaining_demand_mt"], "249.75");
    }

    #[test]
    fn overcoverage_never_creates_negative_demand() {
        for calls in [0, 1] {
            let result = check_annual_volume(annual(calls, "1000")).unwrap();
            assert_eq!(result.content["potential_fit_mt"], "0");
            assert_eq!(result.content["excess_offer_mt"], "10000");
        }
        assert!(check_annual_volume(annual(12, "-100")).is_err());
        assert!(
            serde_json::from_value::<AnnualVolume>(json!({
                "eligible_calls":12, "stem_mt":"750", "offer_mt":"10000"
            }))
            .is_err()
        );
    }
}
