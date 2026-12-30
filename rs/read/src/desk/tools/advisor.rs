//! `evaluate_compliant_options`: rank open offers by Total Compliant Cost.
//!
//! For each of the cheapest open asks, the cost per tonne of fuel is
//!
//! ```text
//! total = fuel price + EU ETS cost + FuelEU delta
//! ```
//!
//! with these explicit, reviewable assumptions:
//!
//! * The EU share of the voyage is 100 % when both ports are EU ports, 50 %
//!   when one is, and 0 % otherwise (EU ports come from
//!   `deploy/rust/voyage-properties.json`, the voyage planner's data). Both
//!   the ETS cost and the FuelEU delta use this share.
//! * ETS cost = tCO2 per tonne of fuel (voyage properties) x allowance price x
//!   the ETS phase-in of the reporting year (`compliance::scoring`) x share.
//! * FuelEU delta = (intensity - target) x energy per tonne x EUR 2,400 /
//!   (denominator intensity x 41,000 MJ) x share. For a deficit the
//!   denominator is the actual intensity (Annex IV Part B). A surplus is a
//!   negative delta: an illustrative pooling value against a VLSFO deficit, so
//!   its denominator is the VLSFO reference intensity. It is not a cash
//!   entitlement. The target comes from `market::fueleu`. The intensity and
//!   the energy density are the offer's declared values, else the product
//!   defaults.
//! * EUR amounts become USD at the given rate, else the runtime rate, else
//!   the pricing core's default.
//!
//! Every input carries a provenance tag and every result is `CALCULATED` from
//! tagged inputs. The model never computes any of these numbers.
mod book;
pub mod plan;
pub(in crate::desk) mod review;

use chrono::{DateTime, Datelike, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::market::{FindOffersArguments, OfferSearch};
use super::{ToolContext, ToolError, ToolOutput};
use crate::desk::amounts;
use crate::desk::artifacts::{CompliantOption, CostAssumptions, DeskArtifact, Provenance};
use crate::market::visibility::{
    PublicOrderFilters, VisibilityClock, bind_order_query, order_query_sql,
};
use crate::{ApiError, AppState};

/// Keep the offer identity on the buyer's review card. Neither model
/// needs it, even when asked about a comparison from an earlier turn.
pub(in crate::desk) fn model_view(item: &mut Value) {
    // The saved comparison preserves the historical unit-price ranking.
    // Scaling a partial ask to the whole voyage would invent a purchasable
    // total. Keep its actual size and unit price in the model's evidence.
    if let Some(rows) = item.get_mut("options").and_then(Value::as_array_mut) {
        for option in rows.iter_mut().filter_map(Value::as_object_mut) {
            if option
                .get("covers_requested_quantity")
                .and_then(Value::as_bool)
                == Some(false)
            {
                option.remove("total_voyage_compliant_usd");
            }
        }
    }
    if let Some(legs) = item
        .get_mut("recommendation")
        .and_then(|plan| plan.get_mut("legs"))
        .and_then(Value::as_array_mut)
    {
        for leg in legs.iter_mut().filter_map(Value::as_object_mut) {
            leg.remove("offer_id");
            leg.remove("offer_version");
        }
        // Keep the same cost boundary visible to the answering model and
        // the verifier, including when they revisit an older recommendation.
        item["pricing_scope"] = json!(
            "Compare fuel and modeled compliance at the checked ports. Name the loading port. \
             Delivery, transport and detours are unpriced except for any explicit second-delivery \
             charge on a split. Never claim the lowest delivered cost. A limit bid can match \
             several sellers and does not reserve the compared offer."
        );
        if item["recommendation"]["port_comparison"].is_object() {
            item["detour_scope"] = json!(
                "Compare the selected loading port with the full-volume offer at the voyage origin. \
                 Both use the same route assumptions. Mention the whole-stem extra-cost budget. \
                 Additional delivery, time, fuel, port and compliance costs must stay strictly \
                 below break_even_usd or at most max_extra_usd. Ask what the diversion would cost."
            );
        }
        if item["recommendation"]["reason"] == "split_for_coverage" {
            item["savings_scope"] = json!(
                "Only a split covers the requested quantity. There is no full single-offer \
                 comparison, so net savings and any minimum savings goal are unverified."
            );
        }
    }
}

/// Annex IV Part B: the energy of one tonne of VLSFO, in MJ.
const VLSFO_ENERGY_MJ_PER_TONNE: Decimal = Decimal::from_parts(41_000, 0, 0, false, 0);
const KG_PER_TONNE: Decimal = Decimal::from_parts(1_000, 0, 0, false, 0);
const PERCENT: Decimal = Decimal::from_parts(100, 0, 0, false, 0);
const HALF: Decimal = Decimal::from_parts(5, 0, 0, false, 1);
/// The most offers that one ranking prices.
const MAX_OPTIONS: u32 = 10;
/// The largest allowance price or exchange rate that the advisor accepts.
const MAX_ASSUMPTION: Decimal = Decimal::from_parts(10_000, 0, 0, false, 0);

pub const EVALUATE_COMPLIANT_OPTIONS: (&str, &str) = (
    "Rank open offers for one supported product by Total Compliant Cost (fuel + EU ETS + FuelEU) \
     per tonne and for the whole quantity. Queries offers directly; do not scan with find_offers \
     first. All numbers are computed exactly from stated assumptions. Call list_markets for \
     compliant_cost_products. Identify the loading port and whether one offer covers \
     the full quantity. A cheaper partial quote does not. Compare fuel and compliance only. \
     Include alternative loading ports or a region only if the buyer requested them. \
     Specialist products are informational only and require review in the full order form. For a split, \
     use the buyer’s explicit incremental delivery charge for the entire purchase or leave \
     it unknown. A recommendation is a snapshot. The buyer can request a bid for review \
     only from the current recommendation in chat. Do not call create_proposal for it.",
    r#"{"type":"object","properties":{
        "market_product":{"type":"string"},
        "availability_window":{"type":"string","description":"SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL."},
        "quantity_mt":{"type":"string","description":"Exact decimal text, for example \"500\"."},
        "from_port":{"type":"string","description":"Voyage start, a delivery point name."},
        "to_port":{"type":"string","description":"Voyage end, a delivery point name."},
        "reporting_year":{"type":"integer","minimum":2025,"maximum":2050},
        "ets_price_eur_per_tonne":{"type":"string","description":"Exact decimal text; default 68."},
        "eur_to_usd":{"type":"string","description":"Exact decimal text; default is the desk rate."},
        "vessel_name":{"type":"string"},
        "delivery_points":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":8,"description":"Loading ports requested by the buyer. Buyer recommendations default to the voyage origin."},
        "region":{"type":"string","description":"Use only if the buyer requests a sourcing region instead of individual loading ports."},
        "delivery_on":{"type":"string","description":"Only if requested, exact delivery date YYYY-MM-DD."},
        "specification":{"type":"string","description":"Exact standard requested by the buyer."},
        "max_quote_age_minutes":{"type":"integer","minimum":1,"maximum":10080},
        "allow_split":{"type":"boolean","description":"False for a single offer only. True cannot override saved limits."},
        "split_delivery_usd":{"type":"string","description":"Additional USD for a split, whole purchase, only if explicitly known."},
        "min_net_savings_usd":{"type":"string","description":"Minimum total net USD savings requested for splitting."}
    },"required":["market_product","availability_window","quantity_mt","from_port","to_port"],
    "additionalProperties":false}"#,
);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompliantOptionsArguments {
    pub market_product: String,
    pub availability_window: String,
    pub quantity_mt: String,
    pub from_port: String,
    pub to_port: String,
    pub reporting_year: Option<i32>,
    pub ets_price_eur_per_tonne: Option<String>,
    pub eur_to_usd: Option<String>,
    pub vessel_name: Option<String>,
    pub delivery_points: Option<Vec<String>>,
    pub region: Option<String>,
    pub delivery_on: Option<chrono::NaiveDate>,
    pub specification: Option<String>,
    pub max_quote_age_minutes: Option<u32>,
    pub allow_split: Option<bool>,
    pub split_delivery_usd: Option<String>,
    pub min_net_savings_usd: Option<String>,
}

/// The reviewed properties of one fuel from the voyage planner's data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FuelProperties {
    pub lcv_mj_per_kg: Decimal,
    pub ets_co2_t_per_t: Decimal,
    pub default_intensity_gco2_mj: Option<Decimal>,
}

fn voyage_properties() -> &'static Value {
    static DATA: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!(
            "../../../../../deploy/rust/voyage-properties.json"
        ))
        .expect("reviewed voyage properties")
    });
    &DATA
}

/// Sorted product codes with reviewed fuel properties for compliant-cost
/// ranking (excludes the conventional reference fuel).
pub fn compliant_cost_products() -> Vec<String> {
    let data = voyage_properties();
    let conventional = data["conventional_fuel"].as_str().unwrap_or("VLSFO");
    let mut codes: Vec<String> = data["fuels"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(code, _)| code.as_str() != conventional)
        .filter(|(code, _)| fuel_properties(code).is_some())
        .map(|(code, _)| code.clone())
        .collect();
    codes.sort();
    codes
}

/// The reviewed properties of `product`, or `None` for a product without them.
pub fn fuel_properties(product: &str) -> Option<FuelProperties> {
    let fuel = &voyage_properties()["fuels"][product];
    let decimal = |key: &str| fuel[key].as_str().and_then(amounts::parse_exact);
    Some(FuelProperties {
        lcv_mj_per_kg: decimal("lcv_mj_per_kg")?,
        ets_co2_t_per_t: decimal("ets_co2_t_per_t")?,
        default_intensity_gco2_mj: decimal("default_intensity_gco2e_per_mj"),
    })
}

/// The EU share of a voyage: 1, 0.5 or 0.
pub fn eu_share(from_port: &str, to_port: &str) -> Decimal {
    let eu_ports = voyage_properties()["eu_ports"].as_array();
    let is_eu = |port: &str| eu_ports.is_some_and(|ports| ports.iter().any(|item| item == port));
    match (is_eu(from_port), is_eu(to_port)) {
        (true, true) => Decimal::ONE,
        (true, false) | (false, true) => HALF,
        (false, false) => Decimal::ZERO,
    }
}

/// The checked assumptions of one ranking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assumptions {
    pub reporting_year: i32,
    pub ets_price_eur: Decimal,
    pub eur_to_usd: Decimal,
    pub fueleu_target: Decimal,
    pub ets_phase_in_pct: Decimal,
    pub eu_share: Decimal,
}

/// One offer to price: its fuel price and its declared values, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub delivery_point: String,
    pub price_usd_per_mt: Decimal,
    pub quantity_mt: Option<Decimal>,
    pub carbon_intensity_gco2_mj: Option<Decimal>,
    pub energy_density_mj_kg: Option<Decimal>,
    pub provenance: Provenance,
}

/// The exact per-tonne costs of one candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PricedOption {
    pub candidate: Candidate,
    pub ets_usd_per_mt: Decimal,
    pub fueleu_delta_usd_per_mt: Decimal,
    pub total_usd_per_mt: Decimal,
    pub total_voyage_usd: Decimal,
    pub intensity: Decimal,
    pub intensity_declared: bool,
}

/// Price one candidate. `None` when the inputs are missing or the result
/// leaves the decimal range.
pub fn price_candidate(
    candidate: &Candidate,
    fuel: &FuelProperties,
    assumptions: &Assumptions,
    quantity_mt: Decimal,
) -> Option<PricedOption> {
    let intensity_declared = candidate.carbon_intensity_gco2_mj.is_some();
    let intensity = candidate
        .carbon_intensity_gco2_mj
        .or(fuel.default_intensity_gco2_mj)?;
    let lcv = candidate.energy_density_mj_kg.unwrap_or(fuel.lcv_mj_per_kg);
    let energy_mj_per_tonne = lcv.checked_mul(KG_PER_TONNE)?;
    let ets_eur = fuel
        .ets_co2_t_per_t
        .checked_mul(assumptions.ets_price_eur)?
        .checked_mul(assumptions.ets_phase_in_pct)?
        .checked_div(PERCENT)?
        .checked_mul(assumptions.eu_share)?;
    let ets_usd = ets_eur.checked_mul(assumptions.eur_to_usd)?;
    let denominator_intensity = if intensity > assumptions.fueleu_target {
        intensity
    } else {
        crate::market::fueleu::FUELEU_REFERENCE_GHG
    };
    let fueleu_eur = intensity
        .checked_sub(assumptions.fueleu_target)?
        .checked_mul(energy_mj_per_tonne)?
        .checked_mul(crate::market::fueleu::FUELEU_PENALTY_EUR_PER_TONNE)?
        .checked_div(denominator_intensity.checked_mul(VLSFO_ENERGY_MJ_PER_TONNE)?)?
        .checked_mul(assumptions.eu_share)?;
    let fueleu_usd = fueleu_eur.checked_mul(assumptions.eur_to_usd)?;
    let total = amounts::sum([candidate.price_usd_per_mt, ets_usd, fueleu_usd])?;
    let total_voyage = total.checked_mul(quantity_mt)?;
    Some(PricedOption {
        candidate: candidate.clone(),
        ets_usd_per_mt: ets_usd,
        fueleu_delta_usd_per_mt: fueleu_usd,
        total_usd_per_mt: total,
        total_voyage_usd: total_voyage,
        intensity,
        intensity_declared,
    })
}

/// The Total Compliant Cost saving per tonne of the best live offer in one
/// slice against its comparable baseline, with that offer priced.
///
/// The baseline is the slice's benchmark index priced on the same voyage
/// with the product's default intensity and energy density: what a buyer
/// pays per tonne, compliance included, at the index. The offers are priced
/// with their declared values, else the product defaults. `None` when the
/// product has no default intensity, no live offer can be priced, or the
/// result leaves the decimal range. A negative saving means that the best
/// live offer costs more than the baseline once compliance is included.
pub fn compliant_saving(
    delivery_point: &str,
    index_price: Decimal,
    offers: &[Candidate],
    fuel: &FuelProperties,
    assumptions: &Assumptions,
) -> Option<(Decimal, PricedOption)> {
    let baseline = Candidate {
        delivery_point: delivery_point.to_owned(),
        price_usd_per_mt: index_price,
        quantity_mt: None,
        carbon_intensity_gco2_mj: None,
        energy_density_mj_kg: None,
        provenance: Provenance::Benchmark,
    };
    let baseline = price_candidate(&baseline, fuel, assumptions, Decimal::ONE)?;
    let live: Vec<PricedOption> = offers
        .iter()
        .filter(|offer| offer.provenance == Provenance::Live)
        .filter_map(|offer| price_candidate(offer, fuel, assumptions, Decimal::ONE))
        .collect();
    let best = rank(live).into_iter().next()?;
    let saving = baseline
        .total_usd_per_mt
        .checked_sub(best.total_usd_per_mt)?;
    Some((saving, best))
}

/// Rank by total cost per tonne, then fuel price, then delivery point.
pub fn rank(mut options: Vec<PricedOption>) -> Vec<PricedOption> {
    options.sort_by(|left, right| {
        left.total_usd_per_mt
            .cmp(&right.total_usd_per_mt)
            .then(
                left.candidate
                    .price_usd_per_mt
                    .cmp(&right.candidate.price_usd_per_mt),
            )
            .then(
                left.candidate
                    .delivery_point
                    .cmp(&right.candidate.delivery_point),
            )
    });
    options
}

fn reason(option: &PricedOption, share: Decimal, requested_quantity: Decimal) -> String {
    let intensity_source = if option.intensity_declared {
        "declared by the offer"
    } else {
        "product default"
    };
    let market = match option.candidate.provenance {
        Provenance::Live => "live offer",
        Provenance::Demo => "demo offer, not executable",
        Provenance::Benchmark => "benchmark, not executable",
        Provenance::Calculated => "calculated",
    };
    let share_pct = share.checked_mul(PERCENT).unwrap_or(Decimal::ZERO);
    let mut text = format!(
        "{market} at {}; intensity {} gCO2e/MJ ({intensity_source}); EU share {}%",
        option.candidate.delivery_point,
        amounts::plain_text(option.intensity),
        amounts::plain_text(share_pct),
    );
    if let Some(available) = option.candidate.quantity_mt
        && available < requested_quantity
    {
        text.push_str(&format!(
            "; available {} mt is less than requested {} mt",
            amounts::plain_text(available),
            amounts::plain_text(requested_quantity),
        ));
    }
    text
}

fn assumption(text: Option<&str>, default: Decimal, name: &str) -> Result<Decimal, ToolError> {
    match text {
        None => Ok(default),
        Some(text) => {
            amounts::parse_bounded(text, Decimal::ZERO, MAX_ASSUMPTION).ok_or_else(|| {
                ToolError::invalid(format!("Use exact positive decimal text for {name}."))
            })
        }
    }
}

fn checked_port(app: &AppState, port: &str) -> Result<(), ToolError> {
    if app.policy.points.iter().any(|point| point.name == port) {
        return Ok(());
    }
    Err(ToolError::invalid(
        "Use delivery point names from list_markets for the ports.",
    ))
}

/// Specialist offers remain available for price comparisons. Their typed
/// terms cannot be represented by a standard Desk order or a split plan.
#[derive(Clone, Debug, serde::Serialize)]
struct SpecialistTerms {
    delivery_on: Option<chrono::NaiveDate>,
    specification: Option<String>,
    max_quote_age_minutes: Option<u32>,
    full_quantity_only: bool,
}

impl SpecialistTerms {
    fn for_product(
        product: &crate::ProductPolicy,
        args: &CompliantOptionsArguments,
    ) -> Result<Option<Self>, ToolError> {
        if product.qualification_profile == "scalar" {
            return Ok(None);
        }
        if args.allow_split == Some(true)
            || args.split_delivery_usd.is_some()
            || args.min_net_savings_usd.is_some()
        {
            return Err(ToolError::invalid(
                "This product requires specialist terms. I can compare individual offers, \
                 but cannot evaluate a split. Check the terms in the full order form.",
            ));
        }
        Ok(Some(Self {
            delivery_on: args.delivery_on,
            specification: args.specification.clone(),
            max_quote_age_minutes: args.max_quote_age_minutes,
            full_quantity_only: args.allow_split == Some(false),
        }))
    }

    fn apply_saved_age(&mut self, saved: Option<u32>) {
        self.max_quote_age_minutes = self.max_quote_age_minutes.into_iter().chain(saved).min();
    }
}

fn comparison_option(
    option: &PricedOption,
    rank: u32,
    share: Decimal,
    quantity: Decimal,
    specialist: bool,
) -> CompliantOption {
    let mut description = reason(option, share, quantity);
    if specialist {
        description.push_str(". Specialist terms require review in the full order form.");
    }
    CompliantOption {
        rank,
        delivery_point: option.candidate.delivery_point.clone(),
        fuel_price_usd_per_mt: amounts::money_text(option.candidate.price_usd_per_mt),
        ets_cost_usd_per_mt: amounts::money_text(option.ets_usd_per_mt),
        fueleu_delta_usd_per_mt: amounts::money_text(option.fueleu_delta_usd_per_mt),
        total_compliant_usd_per_mt: amounts::money_text(option.total_usd_per_mt),
        total_voyage_compliant_usd: amounts::money_text(option.total_voyage_usd),
        provenance: option.candidate.provenance,
        executable: !specialist && option.candidate.provenance == Provenance::Live,
        reason: description,
        available_quantity_mt: option.candidate.quantity_mt.map(amounts::plain_text),
        covers_requested_quantity: option
            .candidate
            .quantity_mt
            .map(|available| available >= quantity),
    }
}

pub async fn evaluate_compliant_options(
    context: &ToolContext,
    args: CompliantOptionsArguments,
) -> Result<ToolOutput, ToolError> {
    let fuel = fuel_properties(&args.market_product).ok_or_else(|| {
        ToolError::invalid(format!(
            "This product has no reviewed fuel properties for a compliant-cost ranking. \
             Supported products: {}.",
            compliant_cost_products().join(", "),
        ))
    })?;
    let quantity =
        amounts::parse_bounded(&args.quantity_mt, Decimal::ZERO, amounts::MAX_QUANTITY_MT)
            .ok_or_else(|| {
                ToolError::invalid(
                    "Use exact decimal text above 0 and at most 100000 for quantity_mt.",
                )
            })?;
    checked_port(&context.app, &args.from_port)?;
    checked_port(&context.app, &args.to_port)?;
    let constraints = book::Constraints::from_args(context, &args)?;
    // An unspecified source means the vessel's departure port for a buying
    // plan. Retain the existing catalog-wide search for legacy cost estimates.
    let default_origin =
        constraints.is_some() && args.delivery_points.is_none() && args.region.is_none();
    let search = FindOffersArguments {
        summarize_supply: None,
        compare_ci_with: None,
        market_product: args.market_product.clone(),
        availability_window: args.availability_window.clone(),
        delivery_points: if default_origin {
            Some(vec![args.from_port.clone()])
        } else {
            args.delivery_points.clone()
        },
        region: args.region.clone(),
        certified_only: None,
        limit: Some(MAX_OPTIONS),
    }
    .search(&context.app.policy, context.now)?;
    let product = context
        .app
        .policy
        .products
        .iter()
        .find(|product| product.id == search.product_id)
        .ok_or_else(|| ToolError::invalid("Choose a product from the market catalog."))?;
    let specialist = SpecialistTerms::for_product(product, &args)?;
    let assumptions = build_assumptions(context, &args, &search.window)?;
    let app = context.app.clone();
    let actor = context.actor;
    let now = Utc::now();
    let query_search = search.clone();
    let (ranked, recommendation, specialist) = if let Some(constraints) = constraints.as_ref()
        && specialist.is_none()
    {
        let check = book::Check {
            origin: args.from_port.clone(),
            search: query_search,
            constraints: constraints.clone(),
            quantity,
            fuel,
            assumptions: assumptions.clone(),
        };
        let (ranked, mut plan) = crate::run_admitted(&context.app, move |conn| {
            Box::pin(async move { check.read(conn, &app, actor, now).await })
        })
        .await?;
        if context.untrusted_input || context.in_call() || plan.review_by <= Utc::now() {
            plan.can_prepare_bid = false;
            plan.limit_usd_per_mt = None;
        }
        (ranked, Some(Box::new(plan)), None)
    } else {
        let (candidates, terms) = crate::run_admitted(&context.app, move |conn| {
            Box::pin(async move {
                let mut terms = specialist;
                if let Some(terms) = &mut terms
                    && constraints.is_some()
                {
                    let profile = crate::desk::profile::read_profile(&mut *conn, &actor).await?;
                    let preferences = crate::desk::profile::procurement_preferences(&profile)?;
                    terms.apply_saved_age(preferences.max_quote_age_minutes);
                }
                let candidates = match &terms {
                    Some(terms) => {
                        read_candidates(conn, &app, &query_search, now, Some((terms, quantity)))
                            .await?
                    }
                    None => select_candidates(conn, &app, &query_search, now).await?,
                };
                Ok((candidates, terms))
            })
        })
        .await?;
        let priced = candidates
            .iter()
            .filter_map(|candidate| price_candidate(candidate, &fuel, &assumptions, quantity))
            .collect();
        (rank(priced), None, terms)
    };
    let options: Vec<CompliantOption> = ranked
        .iter()
        .zip(1_u32..)
        .map(|(option, rank)| {
            comparison_option(
                option,
                rank,
                assumptions.eu_share,
                quantity,
                specialist.is_some(),
            )
        })
        .collect();
    let cost_assumptions = CostAssumptions {
        vessel_name: args.vessel_name.clone(),
        from_port: args.from_port.clone(),
        to_port: args.to_port.clone(),
        reporting_year: assumptions.reporting_year,
        // A review must be able to reproduce the same ETS calculation.
        ets_price_eur_per_tonne: if amounts::has_cent_scale(assumptions.ets_price_eur) {
            amounts::money_text(assumptions.ets_price_eur)
        } else {
            amounts::plain_text(assumptions.ets_price_eur)
        },
        eur_to_usd: amounts::plain_text(assumptions.eur_to_usd),
        fueleu_target_gco2_mj: amounts::plain_text(assumptions.fueleu_target),
    };
    let mut content = json!({
        "market_product": args.market_product,
        "availability_window": search.window,
        "quantity_mt": amounts::plain_text(quantity),
        "assumptions": cost_assumptions,
        "eu_share_pct": amounts::plain_text(assumptions.eu_share * PERCENT),
        "ets_phase_in_pct": amounts::plain_text(assumptions.ets_phase_in_pct),
        "ets_co2_t_per_t": amounts::plain_text(fuel.ets_co2_t_per_t),
        "options": options,
        "note": "FuelEU surplus is valued at the penalty rate as an illustration; \
                 pooling, banking and borrowing are excluded.",
    });
    if fuel.ets_co2_t_per_t.is_zero() {
        content["ets_note"] = json!(
            "This fuel has 0 tCO2/t EU ETS emissions factor under reviewed fuel properties, \
             so changing ets_price_eur_per_tonne does not change its ETS cost."
        );
    }
    if let Some(terms) = &specialist {
        content["specialist_terms"] = json!(terms);
        content["searched_points"] = json!(
            search
                .points
                .iter()
                .map(|(_, point)| point)
                .collect::<Vec<_>>()
        );
        content["decision"] = json!(
            "Show these as indicative fuel and compliance estimates at the checked ports. \
             Specialist terms and eligibility require review in the full order form. \
             Do not offer a Desk bid or split, or claim a delivered price."
        );
    }
    if let Some(plan) = &recommendation {
        content["recommendation"] = json!(plan);
        if default_origin {
            content["sourcing"] = json!(
                "Explain that this comparison uses the voyage origin as the loading port. \
                 Ask for another port or region if the buyer wants a wider search."
            );
        }
        content["decision"] = json!(
            "Use recommendation for full coverage. A wait or manual review is never a bid. Additional delivery is a total USD charge. Do not treat a price as reserved."
        );
    } else if options.is_empty() {
        return Ok(ToolOutput::content(content));
    }
    model_view(&mut content);
    let artifact = DeskArtifact::CompliantCostRanking {
        artifact_id: Uuid::new_v4(),
        market_product: args.market_product,
        availability_window: search.window,
        quantity_mt: amounts::plain_text(quantity),
        assumptions: cost_assumptions,
        options,
        recommendation,
    };
    Ok(ToolOutput::with_artifact(content, artifact))
}

fn window_reporting_year(window: &str, fallback_year: i32) -> i32 {
    window
        .split('-')
        .next()
        .filter(|prefix| prefix.len() == 4 && prefix.chars().all(|c| c.is_ascii_digit()))
        .and_then(|year| year.parse::<i32>().ok())
        .map(|year| year.max(2025))
        .unwrap_or(fallback_year)
}

fn build_assumptions(
    context: &ToolContext,
    args: &CompliantOptionsArguments,
    window: &str,
) -> Result<Assumptions, ToolError> {
    let year = args
        .reporting_year
        .unwrap_or_else(|| window_reporting_year(window, context.now.year()));
    let explicit_rate = args
        .eur_to_usd
        .as_deref()
        .map(|text| assumption(Some(text), Decimal::ONE, "eur_to_usd"))
        .transpose()?;
    let rate = explicit_rate.or(context.app.config.compliance_eur_usd_rate);
    let ets_price = assumption(
        args.ets_price_eur_per_tonne.as_deref(),
        crate::compliance::scoring::DEFAULT_ETS_PRICE_EUR,
        "ets_price_eur_per_tonne",
    )?;
    voyage_assumptions(year, ets_price, rate, &args.from_port, &args.to_port).ok_or_else(|| {
        ToolError::invalid("Use a reporting year from 2025 and a positive exchange rate.")
    })
}

/// The assumptions of one voyage from `from_port` to `to_port` in the
/// reporting `year`: the FuelEU target and the ETS phase-in of the year, the
/// EU share of the voyage, the allowance price, and the EUR to USD rate
/// (`eur_usd_rate`, else the pricing core's default). `None` for a year
/// before FuelEU or a rate that is not positive.
pub fn voyage_assumptions(
    year: i32,
    ets_price_eur: Decimal,
    eur_usd_rate: Option<Decimal>,
    from_port: &str,
    to_port: &str,
) -> Option<Assumptions> {
    let core = crate::compliance::pricing::LifecycleOverlayCore::assumptions(year, 0, eur_usd_rate)
        .ok()?;
    Some(Assumptions {
        reporting_year: year,
        ets_price_eur,
        eur_to_usd: core.eur_usd_rate,
        fueleu_target: core.year_target,
        ets_phase_in_pct: crate::compliance::scoring::ets_phase_in(year),
        eu_share: eu_share(from_port, to_port),
    })
}

/// The cheapest open asks with their declared intensity and energy density.
/// Binds after the shared ones: $14 delivery point ids, $15 row limit.
const CANDIDATES_TAIL: &str = "SELECT delivery_point_name, price_per_mt_usd::text AS price, \
     remaining_quantity_mt::text AS quantity, \
     carbon_intensity_gco2_mj::text AS intensity, energy_density_mj_kg::text AS energy, \
     provenance::text AS provenance FROM eligible_orders \
     WHERE delivery_point_id = ANY($14::uuid[]) \
     ORDER BY price_per_mt_usd, remaining_quantity_mt, acceptance_ordinal LIMIT $15";

// A specialist declaration can carry energy density even when the
// order's scalar projection omits it. Apply terms before limiting rows.
const SPECIALIST_TAIL: &str = "SELECT delivery_point_name, price_per_mt_usd::text AS price,
     remaining_quantity_mt::text AS quantity,
     COALESCE(fame_terms->>'ci_gco2e_mj', carbon_intensity_gco2_mj::text) AS intensity,
     COALESCE(fame_terms->>'lhv_mj_kg', energy_density_mj_kg::text) AS energy,
     provenance::text AS provenance FROM eligible_orders
     WHERE delivery_point_id = ANY($14::uuid[])
       AND updated_at <= $2::timestamptz
       AND (expires_at IS NULL OR expires_at > clock_timestamp())
       AND ($16::date IS NULL OR $16::date BETWEEN delivery_window_start AND delivery_window_end)
       AND ($17::text IS NULL OR specification_standard = $17)
       AND ($18::timestamptz IS NULL OR updated_at > $18)
       AND ($19::numeric IS NULL OR remaining_quantity_mt >= $19)
     ORDER BY price_per_mt_usd, remaining_quantity_mt, acceptance_ordinal LIMIT $15";

pub(crate) async fn select_candidates(
    conn: &mut PgConnection,
    app: &AppState,
    search: &OfferSearch,
    now: DateTime<Utc>,
) -> Result<Vec<Candidate>, ApiError> {
    read_candidates(conn, app, search, now, None).await
}

async fn read_candidates(
    conn: &mut PgConnection,
    app: &AppState,
    search: &OfferSearch,
    now: DateTime<Utc>,
    specialist: Option<(&SpecialistTerms, Decimal)>,
) -> Result<Vec<Candidate>, ApiError> {
    if search.points.is_empty() {
        return Ok(Vec::new());
    }
    let query = order_query_sql(if specialist.is_some() {
        SPECIALIST_TAIL
    } else {
        CANDIDATES_TAIL
    });
    let filters = PublicOrderFilters {
        side: Some("ASK"),
        product_id: Some(search.product_id),
        availability_window: Some(&search.window),
        ..Default::default()
    };
    let point_ids: Vec<Uuid> = search.points.iter().map(|(id, _)| *id).collect();
    let mut bound = bind_order_query(
        &query,
        &app.policy,
        &VisibilityClock::at(now),
        &app.config,
        &filters,
    )
    .map_err(|_| ApiError::internal())?
    .bind(point_ids)
    .bind(search.limit);
    if let Some((terms, quantity)) = specialist {
        bound = bound
            .bind(terms.delivery_on)
            .bind(terms.specification.as_deref())
            .bind(
                terms
                    .max_quote_age_minutes
                    .map(|age| now - chrono::Duration::minutes(i64::from(age))),
            )
            .bind(terms.full_quantity_only.then_some(quantity));
    }
    let rows = bound
        .fetch_all(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
    rows.iter().map(candidate_from_row).collect()
}

fn candidate_from_row(row: &sqlx::postgres::PgRow) -> Result<Candidate, ApiError> {
    let read_error = |_| ApiError::internal();
    let optional_decimal = |text: Option<String>| -> Result<Option<Decimal>, ApiError> {
        match text {
            None => Ok(None),
            Some(text) => amounts::parse_exact(&text)
                .map(Some)
                .ok_or_else(ApiError::internal),
        }
    };
    let price: String = row.try_get("price").map_err(read_error)?;
    let quantity: String = row.try_get("quantity").map_err(read_error)?;
    let provenance: String = row.try_get("provenance").map_err(read_error)?;
    let provenance = match provenance.as_str() {
        "REAL" => Provenance::Live,
        "DEMO" => Provenance::Demo,
        _ => return Err(ApiError::internal()),
    };
    Ok(Candidate {
        delivery_point: row.try_get("delivery_point_name").map_err(read_error)?,
        price_usd_per_mt: amounts::parse_exact(&price).ok_or_else(ApiError::internal)?,
        quantity_mt: Some(amounts::parse_exact(&quantity).ok_or_else(ApiError::internal)?),
        carbon_intensity_gco2_mj: optional_decimal(row.try_get("intensity").map_err(read_error)?)?,
        energy_density_mj_kg: optional_decimal(row.try_get("energy").map_err(read_error)?)?,
        provenance,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decimal(text: &str) -> Decimal {
        Decimal::from_str_exact(text).unwrap()
    }

    fn methanol_code() -> String {
        crate::desk::test_support::product_code("Methanol", "Bio")
    }

    fn assumptions(eu_share: Decimal) -> Assumptions {
        Assumptions {
            reporting_year: 2026,
            ets_price_eur: decimal("68"),
            eur_to_usd: decimal("1.08"),
            fueleu_target: crate::market::fueleu::fueleu_target(2026).unwrap(),
            ets_phase_in_pct: crate::compliance::scoring::ets_phase_in(2026),
            eu_share,
        }
    }

    fn candidate(point: &str, price: &str, intensity: Option<&str>) -> Candidate {
        Candidate {
            delivery_point: point.to_owned(),
            price_usd_per_mt: decimal(price),
            quantity_mt: None,
            carbon_intensity_gco2_mj: intensity.map(decimal),
            energy_density_mj_kg: None,
            provenance: Provenance::Live,
        }
    }

    fn specialist_request() -> (crate::ProductPolicy, CompliantOptionsArguments) {
        let policy: crate::MarketPolicy = serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap();
        let product = policy
            .products
            .into_iter()
            .find(|p| p.qualification_profile != "scalar" && fuel_properties(&p.code).is_some())
            .unwrap();
        let args = serde_json::from_value(json!({
            "market_product": product.code, "availability_window": "SPOT",
            "from_port": "Singapore", "to_port": "Busan", "quantity_mt": "500",
            "delivery_on": "2027-01-17", "specification": "EN_14214 2012",
            "max_quote_age_minutes": 30, "allow_split": false,
        }))
        .unwrap();
        (product, args)
    }

    #[test]
    fn specialist_prices_preserve_buyer_filters_and_are_informational_even_when_live() {
        let (product, args) = specialist_request();
        let mut terms = SpecialistTerms::for_product(&product, &args)
            .unwrap()
            .unwrap();
        terms.apply_saved_age(Some(60));
        assert_eq!(terms.max_quote_age_minutes, Some(30));
        terms.apply_saved_age(Some(10));
        assert_eq!(terms.max_quote_age_minutes, Some(10));
        assert_eq!(terms.delivery_on, args.delivery_on);
        assert_eq!(terms.specification, args.specification);
        assert!(terms.full_quantity_only);

        let quantity = decimal("500");
        let mut ask = candidate("Singapore", "880", None);
        ask.quantity_mt = Some(quantity);
        let fuel = fuel_properties(&product.code).unwrap();
        let priced = price_candidate(&ask, &fuel, &assumptions(Decimal::ZERO), quantity).unwrap();
        let row = comparison_option(&priced, 1, Decimal::ZERO, quantity, true);
        assert_eq!(row.provenance, Provenance::Live);
        assert_eq!(row.covers_requested_quantity, Some(true));
        assert_eq!(row.total_voyage_compliant_usd, "440000.00");
        assert!(!row.executable);
        assert!(row.reason.contains("Specialist terms"));
        assert!(comparison_option(&priced, 1, Decimal::ZERO, quantity, false).executable);
    }

    #[test]
    fn specialist_splits_and_fees_require_terms_the_comparison_cannot_check() {
        let (mut product, mut args) = specialist_request();
        args.allow_split = Some(true);
        assert!(SpecialistTerms::for_product(&product, &args).is_err());
        args.allow_split = None;
        args.split_delivery_usd = Some("0".into());
        assert!(SpecialistTerms::for_product(&product, &args).is_err());
        args.split_delivery_usd = None;
        args.min_net_savings_usd = Some("100".into());
        assert!(SpecialistTerms::for_product(&product, &args).is_err());
        product.qualification_profile = "scalar".into();
        assert!(
            SpecialistTerms::for_product(&product, &args)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reviewed_fuel_properties_and_eu_shares_come_from_the_voyage_data() {
        let methanol = fuel_properties(&methanol_code()).unwrap();
        assert_eq!(methanol.lcv_mj_per_kg, decimal("19.9"));
        assert_eq!(methanol.default_intensity_gco2_mj, Some(decimal("31.00")));
        assert!(fuel_properties("B30").is_none());
        assert_eq!(eu_share("Rotterdam", "Rotterdam"), Decimal::ONE);
        assert_eq!(eu_share("Singapore", "Rotterdam"), HALF);
        assert_eq!(eu_share("Singapore", "Busan"), Decimal::ZERO);
    }

    #[test]
    fn a_non_eu_voyage_costs_only_the_fuel() {
        let fuel = fuel_properties(&methanol_code()).unwrap();
        let option = price_candidate(
            &candidate("Singapore", "905.25", None),
            &fuel,
            &assumptions(Decimal::ZERO),
            decimal("250"),
        )
        .unwrap();
        assert_eq!(option.total_usd_per_mt, decimal("905.25"));
        assert_eq!(amounts::money_text(option.total_voyage_usd), "226312.50");
        assert_eq!(option.ets_usd_per_mt, Decimal::ZERO);
    }

    #[test]
    fn fueleu_surplus_lowers_the_cost_and_the_formula_is_exact() {
        let fuel = fuel_properties(&methanol_code()).unwrap();
        let option = price_candidate(
            &candidate("Rotterdam", "1000", Some("31")),
            &fuel,
            &assumptions(Decimal::ONE),
            decimal("1"),
        )
        .unwrap();
        // A surplus: (31 - target) x 19.9 MJ/kg x 1000 x 2400 / (91.16 x 41000)
        // EUR, then x 1.08 USD, in the order of the code.
        let rules = assumptions(Decimal::ONE);
        let energy = decimal("19.9") * KG_PER_TONNE;
        let penalty = crate::market::fueleu::FUELEU_PENALTY_EUR_PER_TONNE;
        let reference = crate::market::fueleu::FUELEU_REFERENCE_GHG;
        let expected_eur = (decimal("31") - rules.fueleu_target) * energy * penalty
            / (reference * VLSFO_ENERGY_MJ_PER_TONNE);
        let expected_usd = expected_eur * Decimal::ONE * decimal("1.08");
        assert_eq!(option.fueleu_delta_usd_per_mt, expected_usd);
        assert!(option.fueleu_delta_usd_per_mt < Decimal::ZERO);
        assert_eq!(option.ets_usd_per_mt, Decimal::ZERO);
        assert_eq!(
            option.total_usd_per_mt,
            decimal("1000") + option.fueleu_delta_usd_per_mt
        );
    }

    #[test]
    fn a_deficit_uses_the_actual_intensity_and_raises_the_cost() {
        let fuel = fuel_properties(&methanol_code()).unwrap();
        let rules = assumptions(Decimal::ONE);
        let option = price_candidate(
            &candidate("Rotterdam", "700", Some("95")),
            &fuel,
            &rules,
            Decimal::ONE,
        )
        .unwrap();
        let energy = decimal("19.9") * KG_PER_TONNE;
        let penalty = crate::market::fueleu::FUELEU_PENALTY_EUR_PER_TONNE;
        let expected_eur = (decimal("95") - rules.fueleu_target) * energy * penalty
            / (decimal("95") * VLSFO_ENERGY_MJ_PER_TONNE);
        assert_eq!(
            option.fueleu_delta_usd_per_mt,
            expected_eur * Decimal::ONE * decimal("1.08")
        );
        assert!(option.total_usd_per_mt > decimal("700"));
    }

    #[test]
    fn ranking_uses_total_cost_then_price_then_point() {
        let fuel = fuel_properties(&methanol_code()).unwrap();
        let rules = assumptions(Decimal::ONE);
        let cheap_dirty = price_candidate(
            &candidate("A", "900", Some("80")),
            &fuel,
            &rules,
            Decimal::ONE,
        )
        .unwrap();
        let dear_clean = price_candidate(
            &candidate("B", "950", Some("10")),
            &fuel,
            &rules,
            Decimal::ONE,
        )
        .unwrap();
        let ranked = rank(vec![cheap_dirty, dear_clean]);
        assert_eq!(ranked[0].candidate.delivery_point, "B");
        assert!(ranked[0].total_usd_per_mt < ranked[1].total_usd_per_mt);
    }

    #[test]
    fn a_compliant_saving_prices_the_index_and_the_offers_on_one_voyage() {
        let fuel = fuel_properties(&methanol_code()).unwrap();
        let rules = assumptions(Decimal::ONE);
        // The same intensity as the product default: the saving is the raw one.
        let clean = [candidate("Rotterdam", "905.25", Some("31.00"))];
        let (saving, best) =
            compliant_saving("Rotterdam", decimal("915.75"), &clean, &fuel, &rules).unwrap();
        assert_eq!(amounts::money_text(saving), "10.50");
        assert_eq!(best.candidate.price_usd_per_mt, decimal("905.25"));
        // A cheaper but dirtier offer costs more once FuelEU is included.
        let dirty = [candidate("Rotterdam", "905.25", Some("95"))];
        let (saving, _) =
            compliant_saving("Rotterdam", decimal("915.75"), &dirty, &fuel, &rules).unwrap();
        assert!(saving < Decimal::ZERO, "{saving}");
        // A demo offer is never compared.
        let demo = [Candidate {
            provenance: Provenance::Demo,
            ..candidate("Rotterdam", "800", None)
        }];
        assert!(compliant_saving("Rotterdam", decimal("915.75"), &demo, &fuel, &rules).is_none());
        let voyage = voyage_assumptions(
            2026,
            decimal("68"),
            Some(decimal("1.08")),
            "Rotterdam",
            "Busan",
        )
        .unwrap();
        assert_eq!(voyage.eu_share, HALF);
        assert!(voyage_assumptions(2024, decimal("68"), None, "Rotterdam", "Busan").is_none());
    }

    #[test]
    fn a_candidate_without_any_intensity_is_not_priced() {
        let ethanol =
            fuel_properties(&crate::desk::test_support::product_code("Ethanol", "Bio")).unwrap();
        assert_eq!(ethanol.default_intensity_gco2_mj, None);
        let priced = price_candidate(
            &candidate("Rotterdam", "800", None),
            &ethanol,
            &assumptions(Decimal::ONE),
            Decimal::ONE,
        );
        assert!(priced.is_none());
    }

    #[test]
    fn model_evidence_omits_unavailable_totals_without_losing_the_partial_quote() {
        let mut view = json!({
            "options": [
                {"covers_requested_quantity":false, "available_quantity_mt":"200",
                 "fuel_price_usd_per_mt":"880", "total_voyage_compliant_usd":"440000.00"},
                {"covers_requested_quantity":true, "total_voyage_compliant_usd":"452625.00"},
            ]
        });
        model_view(&mut view);
        assert!(
            view["options"][0]
                .get("total_voyage_compliant_usd")
                .is_none()
        );
        assert_eq!(view["options"][0]["available_quantity_mt"], "200");
        assert_eq!(view["options"][0]["fuel_price_usd_per_mt"], "880");
        assert_eq!(
            view["options"][1]["total_voyage_compliant_usd"],
            "452625.00"
        );

        view["recommendation"] = json!({"reason":"split_for_coverage","legs":[{
            "offer_id":"private", "offer_version":2, "size_mt":"200"
        }]});
        model_view(&mut view);
        assert!(!view.to_string().contains("private"));
        assert!(
            view["savings_scope"]
                .as_str()
                .unwrap()
                .contains("unverified")
        );
        let prior = view.clone();
        model_view(&mut view);
        assert_eq!(view, prior);
    }

    #[test]
    fn shortfall_reason_and_window_reporting_year() {
        let fuel = fuel_properties(&methanol_code()).unwrap();
        let rules = assumptions(Decimal::ONE);
        let small = Candidate {
            quantity_mt: Some(decimal("300")),
            ..candidate("Rotterdam", "905.25", Some("31.00"))
        };
        let option = price_candidate(&small, &fuel, &rules, decimal("1500")).unwrap();
        let note = reason(&option, Decimal::ONE, decimal("1500"));
        assert!(
            note.contains("available 300 mt is less than requested 1500 mt"),
            "{note}"
        );
        let covered = reason(&option, Decimal::ONE, decimal("250"));
        assert!(!covered.contains("is less than requested"), "{covered}");
        assert_eq!(window_reporting_year("2027-01", 2026), 2027);
        assert_eq!(window_reporting_year("2027-Q1", 2026), 2027);
        assert_eq!(window_reporting_year("SPOT", 2026), 2026);
    }
}
