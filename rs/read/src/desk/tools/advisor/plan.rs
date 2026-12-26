//! A point-in-time comparison of complete purchases. The caller supplies
//! visible asks for the requested market, delivery date and specification.
//! This module never reserves volume, creates a proposal or places an order.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use num_bigint::BigInt;
use num_traits::{Signed, Zero};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::PricedOption;
use crate::desk::amounts::{
    MAX_PRICE_USD, MAX_QUANTITY_MT, has_cent_scale, money_text, plain_text,
};
use crate::desk::artifacts::Provenance;

/// Request one extra row from the book to detect a truncated comparison.
pub const MAX_OFFERS: usize = 64;
const REVIEW_WINDOW: Duration = Duration::minutes(2);

#[derive(Clone, Debug)]
pub struct PlanRequest {
    pub now: DateTime<Utc>,
    pub quantity_mt: Decimal,
    /// The share used to cost the offers, from the voyage assumptions.
    pub eu_share: Decimal,
    pub min_lot_mt: Option<Decimal>,
    pub origin: String,
    pub searched_points: Vec<String>,
    pub delivery_on: Option<NaiveDate>,
    pub specification: Option<String>,
    pub max_quote_age_minutes: Option<u32>,
    pub allow_split: bool,
    /// Incremental total charge for a second delivery. None is unknown.
    pub split_delivery_usd: Option<Decimal>,
    pub min_net_savings_usd: Decimal,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanOffer {
    pub id: Uuid,
    pub version: i64,
    pub updated_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub priced: PricedOption,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanAction {
    ReviewBid,
    ReviewSplit,
    Wait,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanReason {
    FullCoverage,
    LowerCostSplit,
    SplitForCoverage,
    NoEligibleVolume,
    InsufficientVolume,
    BelowMinimumLot,
    MissingMinimumLot,
    SplitChargesUnknown,
    NarrowSearch,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanLeg {
    pub offer_id: Uuid,
    pub offer_version: i64,
    pub delivery_point: String,
    pub size_mt: String,
    pub ask_usd_per_mt: String,
    pub estimated_compliant_usd_per_mt: String,
    pub offer_updated_at: DateTime<Utc>,
}

/// How much more the alternative loading port can cost on the same
/// voyage. This is a budget, not an observation of the cost of deviating.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortComparison {
    pub origin: String,
    pub origin_total_usd: String,
    /// Strict break-even when exactly expressible in whole cents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub break_even_usd: Option<String>,
    /// Largest whole-cent additional charge that still improves the total.
    pub max_extra_usd: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcurementPlan {
    pub action: PlanAction,
    pub reason: PlanReason,
    pub observed_at: DateTime<Utc>,
    pub review_by: DateTime<Utc>,
    pub delivery_on: Option<NaiveDate>,
    pub specification: Option<String>,
    pub max_quote_age_minutes: Option<u32>,
    pub allow_split: bool,
    pub split_delivery_usd: Option<String>,
    pub min_net_savings_usd: String,
    pub max_split_delivery_for_savings_usd: Option<String>,
    pub considered_split_net_savings_usd: Option<String>,
    pub can_prepare_bid: bool,
    pub searched_points: Vec<String>,
    pub max_covered_mt: String,
    pub estimated_total_compliant_usd: Option<String>,
    pub estimated_total_fuel_usd: Option<String>,
    pub limit_usd_per_mt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_comparison: Option<PortComparison>,
    pub legs: Vec<PlanLeg>,
}

impl ProcurementPlan {
    fn waiting(request: &PlanRequest) -> Self {
        Self {
            action: PlanAction::Wait,
            reason: PlanReason::NoEligibleVolume,
            observed_at: request.now,
            review_by: request
                .now
                .checked_add_signed(REVIEW_WINDOW)
                .unwrap_or(request.now),
            delivery_on: request.delivery_on,
            specification: request.specification.clone(),
            max_quote_age_minutes: request.max_quote_age_minutes,
            allow_split: request.allow_split,
            split_delivery_usd: request.split_delivery_usd.map(money_text),
            min_net_savings_usd: money_text(request.min_net_savings_usd),
            max_split_delivery_for_savings_usd: None,
            considered_split_net_savings_usd: None,
            can_prepare_bid: false,
            searched_points: request.searched_points.clone(),
            max_covered_mt: "0".to_owned(),
            estimated_total_compliant_usd: None,
            estimated_total_fuel_usd: None,
            limit_usd_per_mt: None,
            port_comparison: None,
            legs: Vec::new(),
        }
    }
}

impl PlanOffer {
    fn unit_cost(&self) -> (Decimal, Decimal, &str, Uuid) {
        (
            self.priced.total_usd_per_mt,
            self.priced.candidate.price_usd_per_mt,
            &self.priced.candidate.delivery_point,
            self.id,
        )
    }
}

/// Keep the price ordering, but reserve room in a short comparison for
/// the actual recommendation, its origin benchmark, and full-size offers.
/// Ten cheap partials must not crowd out the only way to buy the stem.
pub(super) fn comparison_rows(
    request: &PlanRequest,
    plan: &ProcurementPlan,
    mut offers: Vec<PlanOffer>,
    limit: usize,
) -> Vec<PricedOption> {
    offers.sort_by(|a, b| a.unit_cost().cmp(&b.unit_cost()));
    if offers.len() > limit {
        let mut pinned = std::collections::BTreeSet::new();
        let mut ports = std::collections::BTreeSet::new();
        let mut alternatives = Vec::new();
        for offer in &offers {
            if plan.legs.iter().any(|leg| leg.offer_id == offer.id) {
                pinned.insert(offer.id);
            }
            let Some(q) = request
                .min_lot_mt
                .and_then(|lot| Quote::eligible(request, offer, lot))
            else {
                continue;
            };
            let point = &offer.priced.candidate.delivery_point;
            if q.capacity >= request.quantity_mt && ports.insert(point) {
                if *point == request.origin {
                    pinned.insert(offer.id);
                } else {
                    alternatives.push(offer.id);
                }
            }
        }
        for id in alternatives
            .into_iter()
            .chain(offers.iter().map(|offer| offer.id))
        {
            if pinned.len() >= limit {
                break;
            }
            pinned.insert(id);
        }
        offers.retain(|offer| pinned.contains(&offer.id));
    }
    offers
        .into_iter()
        .take(limit)
        .map(|offer| offer.priced)
        .collect()
}

#[derive(Clone, Copy)]
struct Quote<'a> {
    offer: &'a PlanOffer,
    capacity: Decimal,
    deadline: DateTime<Utc>,
}

impl<'a> Quote<'a> {
    fn eligible(request: &PlanRequest, offer: &'a PlanOffer, lot: Decimal) -> Option<Self> {
        let ask = &offer.priced.candidate;
        let capacity = ask.quantity_mt?;
        if ask.provenance != Provenance::Live
            || offer.id.is_nil()
            || offer.version < 1
            || offer.updated_at > request.now
            || ask.delivery_point.trim().is_empty()
            || !request.searched_points.contains(&ask.delivery_point)
            || ask.price_usd_per_mt <= Decimal::ZERO
            || ask.price_usd_per_mt > MAX_PRICE_USD
            || capacity < lot
        {
            return None;
        }
        let mut deadline = request.now.checked_add_signed(REVIEW_WINDOW)?;
        if let Some(expiry) = offer.expires_at {
            deadline = deadline.min(expiry);
        }
        if let Some(minutes) = request.max_quote_age_minutes {
            deadline = deadline.min(
                offer
                    .updated_at
                    .checked_add_signed(Duration::minutes(i64::from(minutes)))?,
            );
        }
        (deadline > request.now).then_some(Self {
            offer,
            capacity: capacity.min(request.quantity_mt),
            deadline,
        })
    }

    fn leg(self, size: Decimal) -> PlanLeg {
        let ask = &self.offer.priced.candidate;
        PlanLeg {
            offer_id: self.offer.id,
            offer_version: self.offer.version,
            delivery_point: ask.delivery_point.clone(),
            size_mt: plain_text(size),
            ask_usd_per_mt: if has_cent_scale(ask.price_usd_per_mt) {
                money_text(ask.price_usd_per_mt)
            } else {
                plain_text(ask.price_usd_per_mt)
            },
            estimated_compliant_usd_per_mt: money_text(self.offer.priced.total_usd_per_mt),
            offer_updated_at: self.offer.updated_at,
        }
    }
}

// A unit cost can already use all 96 bits of Decimal after EU pricing.
// Multiplying each leg separately in Decimal can make two identical quotes
// appear cheaper when split. Keep products, sums and fee tests exact at the
// common scale of two Decimals. Only the final display rounds to cents.
const COST_SCALE: u32 = Decimal::MAX_SCALE * 2;

fn extended_cost(rate: Decimal, quantity: Decimal) -> BigInt {
    let shift = COST_SCALE - rate.scale() - quantity.scale();
    BigInt::from(rate.mantissa()) * quantity.mantissa() * BigInt::from(10u8).pow(shift)
}

fn cent() -> BigInt {
    BigInt::from(10u8).pow(COST_SCALE - 2)
}

fn fixed_text(amount: &BigInt, scale: u32) -> String {
    let digits = format!("{:0width$}", amount.abs(), width = scale as usize + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale as usize);
    let sign = if amount.is_negative() { "-" } else { "" };
    format!("{sign}{whole}.{fraction}")
}

fn rounded_cents(amount: &BigInt) -> BigInt {
    let unit = cent();
    let rounded = (amount.abs() + &unit / 2u8) / unit;
    if amount.is_negative() {
        -rounded
    } else {
        rounded
    }
}

fn savings_text(net: &BigInt, floor: &BigInt) -> String {
    let rounded = rounded_cents(net);
    // Show extra digits if cent rounding would hide the sign of a saving
    // or suggest the buyer's minimum had been reached when it had not.
    if (!net.is_zero() && rounded.is_zero()) || (net < floor && &rounded * cent() >= *floor) {
        return fixed_text(net, COST_SCALE).trim_end_matches('0').to_owned();
    }
    fixed_text(&rounded, 2)
}

struct Purchase<'a> {
    first: Quote<'a>,
    first_size: Decimal,
    second: Option<(Quote<'a>, Decimal)>,
    compliant: BigInt,
    fuel: BigInt,
    deadline: DateTime<Utc>,
}

impl<'a> Purchase<'a> {
    fn cost(first: Quote<'a>, first_size: Decimal, second: Option<(Quote<'a>, Decimal)>) -> Self {
        let mut compliant = extended_cost(first.offer.priced.total_usd_per_mt, first_size);
        let mut fuel = extended_cost(first.offer.priced.candidate.price_usd_per_mt, first_size);
        let mut deadline = first.deadline;
        if let Some((other, size)) = second {
            compliant += extended_cost(other.offer.priced.total_usd_per_mt, size);
            fuel += extended_cost(other.offer.priced.candidate.price_usd_per_mt, size);
            deadline = deadline.min(other.deadline);
        }
        Self {
            first,
            first_size,
            second,
            compliant,
            fuel,
            deadline,
        }
    }
}

/// Evaluate each pair once, in stable cost order. With a fixed additional
/// delivery charge and linear per-tonne costs, the optimal split maximizes
/// the cheaper leg while leaving at least one minimum lot for the other.
fn best_split<'a>(
    quotes: &[Quote<'a>],
    quantity: Decimal,
    lot: Decimal,
    covered: &mut Decimal,
) -> Option<Purchase<'a>> {
    let most_for_first = quantity.checked_sub(lot)?;
    if most_for_first < lot {
        return None;
    }
    let mut best: Option<Purchase<'_>> = None;
    for (index, &first) in quotes.iter().enumerate() {
        for &second in &quotes[index + 1..] {
            if first.offer.priced.candidate.delivery_point
                != second.offer.priced.candidate.delivery_point
            {
                continue;
            }
            let size = first.capacity.min(most_for_first);
            let remainder = quantity.checked_sub(size)?;
            if second.capacity < remainder {
                *covered = (*covered).max(size.checked_add(second.capacity)?);
                continue;
            }
            let purchase = Purchase::cost(first, size, Some((second, remainder)));
            *covered = quantity;
            if best.as_ref().is_none_or(|old| {
                (&purchase.compliant, &purchase.fuel) < (&old.compliant, &old.fuel)
            }) {
                best = Some(purchase);
            }
        }
    }
    best
}

/// Split only on an improvement after charges, allowing an exact positive
/// savings floor. Return the greatest whole-cent fee meeting the same rule.
fn fee_ceiling(gross: BigInt, floor: BigInt) -> Option<String> {
    if !gross.is_positive() || gross < floor {
        return None;
    }
    // At a zero floor, leave at least one unit at COST_SCALE for a saving.
    let cents = (gross - floor.max(BigInt::from(1u8))) / cent();
    Some(fixed_text(&cents, 2))
}

pub fn build_plan(request: &PlanRequest, offers: &[PlanOffer]) -> ProcurementPlan {
    let mut plan = ProcurementPlan::waiting(request);
    let quantity = request.quantity_mt;
    let Some(lot) = request.min_lot_mt.filter(|&value| value > Decimal::ZERO) else {
        plan.reason = PlanReason::MissingMinimumLot;
        return plan;
    };
    if quantity < lot {
        plan.reason = PlanReason::BelowMinimumLot;
        return plan;
    }
    if request.truncated || offers.len() > MAX_OFFERS {
        plan.reason = PlanReason::NarrowSearch;
        return plan;
    }
    let valid_charge = |value| {
        (Decimal::ZERO..=Decimal::from(1_000_000)).contains(&value) && has_cent_scale(value)
    };
    if quantity > MAX_QUANTITY_MT
        || !valid_charge(request.min_net_savings_usd)
        || request
            .split_delivery_usd
            .is_some_and(|fee| !valid_charge(fee))
        || request
            .max_quote_age_minutes
            .is_some_and(|age| !(1..=10_080).contains(&age))
    {
        return plan;
    }

    // Identical rows represent one available quantity. A conflict about the
    // same order is unusable, regardless of the order rows arrived in.
    let mut unique = std::collections::BTreeMap::new();
    for offer in offers {
        let value = unique.entry(offer.id).or_insert(Some(offer));
        if *value != Some(offer) {
            *value = None;
        }
    }
    let mut quotes: Vec<_> = unique
        .into_values()
        .flatten()
        .filter_map(|offer| Quote::eligible(request, offer, lot))
        .collect();
    quotes.sort_by(|a, b| a.offer.unit_cost().cmp(&b.offer.unit_cost()));
    let mut covered = quotes
        .iter()
        .map(|quote| quote.capacity)
        .max()
        .unwrap_or_default();
    let single = quotes
        .iter()
        .find(|quote| quote.capacity >= quantity)
        .map(|&quote| Purchase::cost(quote, quantity, None));
    let split = if request.allow_split {
        best_split(&quotes, quantity, lot, &mut covered)
    } else {
        None
    };
    plan.max_covered_mt = plain_text(covered);

    let had_single = single.is_some();
    let mut selected = single;
    if let Some(mut pair) = split {
        let fee = request
            .split_delivery_usd
            .map(|v| extended_cost(v, Decimal::ONE));
        let floor = extended_cost(request.min_net_savings_usd, Decimal::ONE);
        let choose_split = match (selected.as_ref(), fee.as_ref()) {
            (Some(whole), Some(fee)) => {
                let net = &whole.compliant - &pair.compliant - fee;
                plan.considered_split_net_savings_usd = Some(savings_text(&net, &floor));
                plan.review_by = whole.deadline.min(pair.deadline);
                net.is_positive() && net >= floor
            }
            (Some(whole), None) => {
                plan.max_split_delivery_for_savings_usd =
                    fee_ceiling(&whole.compliant - &pair.compliant, floor);
                if plan.max_split_delivery_for_savings_usd.is_some() {
                    plan.review_by = pair.deadline;
                }
                false
            }
            (None, Some(_)) => true,
            (None, None) => {
                plan.review_by = pair.deadline;
                plan.reason = PlanReason::SplitChargesUnknown;
                return plan;
            }
        };
        if choose_split && let Some(fee) = fee {
            pair.compliant += fee;
            selected = Some(pair);
        }
    }
    let Some(purchase) = selected else {
        if covered > Decimal::ZERO {
            plan.reason = PlanReason::InsufficientVolume;
        }
        return plan;
    };
    plan.review_by = plan.review_by.min(purchase.deadline);
    plan.estimated_total_compliant_usd = Some(fixed_text(&rounded_cents(&purchase.compliant), 2));
    plan.estimated_total_fuel_usd = Some(fixed_text(&rounded_cents(&purchase.fuel), 2));
    plan.legs.push(purchase.first.leg(purchase.first_size));
    if let Some((other, size)) = purchase.second {
        plan.action = PlanAction::ReviewSplit;
        plan.reason = if had_single {
            PlanReason::LowerCostSplit
        } else {
            PlanReason::SplitForCoverage
        };
        plan.legs.push(other.leg(size));
    } else {
        plan.action = PlanAction::ReviewBid;
        plan.reason = PlanReason::FullCoverage;
        // Use the best *eligible full-volume* offer at the actual voyage
        // origin, independent of row limits on the displayed comparison.
        // The same voyage compliance assumptions apply to both prices.
        if purchase.first.offer.priced.candidate.delivery_point != request.origin
            && let Some(origin) = quotes.iter().find(|q| {
                q.capacity >= quantity && q.offer.priced.candidate.delivery_point == request.origin
            })
        {
            let base = Purchase::cost(*origin, quantity, None);
            let gross = &base.compliant - &purchase.compliant;
            if let Some(max_extra_usd) = fee_ceiling(gross.clone(), BigInt::ZERO) {
                plan.review_by = plan.review_by.min(base.deadline);
                plan.port_comparison = Some(PortComparison {
                    origin: request.origin.clone(),
                    origin_total_usd: fixed_text(&rounded_cents(&base.compliant), 2),
                    break_even_usd: (&gross % cent())
                        .is_zero()
                        .then(|| fixed_text(&(&gross / cent()), 2)),
                    max_extra_usd,
                });
            }
        }
        let ask = &purchase.first.offer.priced.candidate;
        // The ordinary order can express only product, point, window, size
        // and price. Supplier intensity and energy density affect this
        // estimate only when part of the voyage is in EU scope.
        plan.can_prepare_bid = request.delivery_on.is_none()
            && request.specification.is_none()
            && (request.eu_share.is_zero()
                || (ask.carbon_intensity_gco2_mj.is_none() && ask.energy_density_mj_kg.is_none()))
            && has_cent_scale(ask.price_usd_per_mt)
            && has_cent_scale(quantity);
        if plan.can_prepare_bid {
            plan.limit_usd_per_mt = Some(money_text(ask.price_usd_per_mt));
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::super::Candidate;
    use super::*;

    fn d(text: &str) -> Decimal {
        Decimal::from_str_exact(text).unwrap()
    }

    fn request() -> PlanRequest {
        PlanRequest {
            now: "2026-12-03T11:35:09.213457Z".parse().unwrap(),
            quantity_mt: d("100"),
            eu_share: d("0.5"),
            min_lot_mt: Some(d("20")),
            origin: "Singapore".into(),
            searched_points: vec!["Singapore".into(), "Rotterdam".into()],
            delivery_on: None,
            specification: None,
            max_quote_age_minutes: None,
            allow_split: false,
            split_delivery_usd: None,
            min_net_savings_usd: Decimal::ZERO,
            truncated: false,
        }
    }

    fn offer(id: u128, size: &str, cost: &str) -> PlanOffer {
        let fuel = d("700");
        PlanOffer {
            id: Uuid::from_u128(id),
            version: 1,
            updated_at: request().now - Duration::seconds(15),
            expires_at: None,
            priced: PricedOption {
                candidate: Candidate {
                    delivery_point: "Singapore".into(),
                    price_usd_per_mt: fuel,
                    quantity_mt: Some(d(size)),
                    carbon_intensity_gco2_mj: None,
                    energy_density_mj_kg: None,
                    provenance: Provenance::Live,
                },
                ets_usd_per_mt: Decimal::ZERO,
                fueleu_delta_usd_per_mt: d(cost) - fuel,
                total_usd_per_mt: d(cost),
                // A full voyage calculation from a different scenario must
                // never substitute for costing the selected volume.
                total_voyage_usd: Decimal::ONE,
                intensity: d("88"),
                intensity_declared: false,
            },
        }
    }

    #[test]
    fn a_cheaper_port_gets_a_budget_only_against_a_live_full_origin_offer() {
        let req = request();
        let mut alternative = offer(1, "100", "735");
        alternative.priced.candidate.delivery_point = "Rotterdam".into();
        let mut origin = offer(2, "100", "770");
        let cheap_partial = offer(3, "99", "700");
        origin.expires_at = Some(req.now + Duration::seconds(30));
        let mut book = [alternative, origin, cheap_partial, offer(4, "100", "775")];
        let plan = build_plan(&req, &book);
        let comparison = plan.port_comparison.as_ref().unwrap();
        assert_eq!(comparison.origin, "Singapore");
        assert_eq!(comparison.origin_total_usd, "77000.00");
        assert_eq!(comparison.break_even_usd.as_deref(), Some("3500.00"));
        assert_eq!(comparison.max_extra_usd, "3499.99");
        assert_eq!(plan.review_by, req.now + Duration::seconds(30));
        book[1].priced.total_usd_per_mt = d("735.00011");
        let tight = build_plan(&req, &book).port_comparison.unwrap();
        assert!(tight.break_even_usd.is_none());
        assert_eq!(tight.max_extra_usd, "0.01");
        book[1].priced.total_usd_per_mt = d("735");
        assert!(build_plan(&req, &book).port_comparison.is_none());
        book[1].expires_at = Some(req.now);
        assert!(build_plan(&req, &book[..3]).port_comparison.is_none());
        book[1].expires_at = None;
        book[1].priced.total_usd_per_mt = d("730");
        assert!(build_plan(&req, &book).port_comparison.is_none());
    }

    #[test]
    fn a_page_of_partial_prices_does_not_hide_the_recommendation_or_its_benchmark() {
        let req = request();
        let mut book: Vec<_> = (1..=15).map(|id| offer(id, "99", "705")).collect();
        let mut alternative = offer(30, "100", "725");
        alternative.priced.candidate.delivery_point = "Rotterdam".into();
        book.extend([alternative, offer(40, "200", "740")]);
        let plan = build_plan(&req, &book);
        let rows = comparison_rows(&req, &plan, book.clone(), 10);
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[0].total_usd_per_mt, d("705"));
        assert_eq!(rows[8].total_usd_per_mt, d("725"));
        assert_eq!(rows[9].total_usd_per_mt, d("740"));
        book.reverse();
        assert_eq!(comparison_rows(&req, &plan, book, 10), rows);
    }

    #[test]
    fn picks_unrounded_full_cost_and_round_trips_quote_evidence() {
        let req = request();
        let book = [
            offer(1, "120", "755.004"),
            offer(2, "100", "755.003"),
            offer(3, "99.9999999999999", "680"),
        ];
        let plan = build_plan(&req, &book);
        assert_eq!(plan.action, PlanAction::ReviewBid);
        assert_eq!(plan.reason, PlanReason::FullCoverage);
        assert_eq!(plan.max_covered_mt, "100");
        assert_eq!(
            plan.estimated_total_compliant_usd.as_deref(),
            Some("75500.30")
        );
        assert_eq!(plan.estimated_total_fuel_usd.as_deref(), Some("70000.00"));
        assert_eq!(plan.limit_usd_per_mt.as_deref(), Some("700.00"));
        assert!(plan.can_prepare_bid);
        assert_eq!(plan.review_by, req.now + Duration::minutes(2));
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(json["action"], "review_bid");
        assert_eq!(json["reason"], "full_coverage");
        assert_eq!(json["observed_at"], "2026-12-03T11:35:09.213457Z");
        assert_eq!(json["legs"][0]["offer_id"], book[1].id.to_string());
        assert_eq!(json["legs"][0]["offer_version"], 1);
        assert_eq!(
            json["legs"][0]["offer_updated_at"],
            "2026-12-03T11:34:54.213457Z"
        );
        assert_eq!(
            serde_json::from_value::<ProcurementPlan>(json).unwrap(),
            plan
        );
    }

    #[test]
    fn refuses_ineligible_sources_and_unknown_volume() {
        let req = request();
        let mut candidates: Vec<_> = (0..11).map(|i| offer(i, "100", "689")).collect();
        candidates[1].priced.candidate.provenance = Provenance::Demo;
        candidates[2].priced.candidate.provenance = Provenance::Calculated;
        candidates[3].priced.candidate.provenance = Provenance::Benchmark;
        candidates[4].priced.candidate.delivery_point = "Busan".into();
        candidates[5].priced.candidate.quantity_mt = None;
        candidates[6].priced.candidate.quantity_mt = Some(d("19.99999"));
        candidates[7].version = 0;
        candidates[8].updated_at = req.now + Duration::microseconds(1);
        candidates[9].priced.candidate.price_usd_per_mt = Decimal::ZERO;
        candidates[10].expires_at = Some(req.now);
        let plan = build_plan(&req, &candidates);
        assert_eq!(plan.reason, PlanReason::NoEligibleVolume);
        assert_eq!(plan.max_covered_mt, "0");
        assert!(plan.legs.is_empty());
        assert!(!plan.can_prepare_bid);
    }

    #[test]
    fn age_and_expiry_have_strict_microsecond_deadlines() {
        let mut req = request();
        req.max_quote_age_minutes = Some(1);
        let mut quote = offer(1, "120", "750");
        quote.updated_at = req.now - Duration::minutes(1);
        assert_eq!(build_plan(&req, &[quote.clone()]).action, PlanAction::Wait);
        quote.updated_at += Duration::microseconds(1);
        let last = build_plan(&req, &[quote.clone()]);
        assert_eq!(last.review_by, req.now + Duration::microseconds(1));
        assert!(last.can_prepare_bid);
        quote.updated_at = req.now;
        quote.expires_at = Some(req.now + Duration::milliseconds(200));
        assert_eq!(
            build_plan(&req, &[quote.clone()]).review_by,
            quote.expires_at.unwrap()
        );
        req.now = quote.expires_at.unwrap();
        assert_eq!(build_plan(&req, &[quote]).action, PlanAction::Wait);
    }

    #[test]
    fn requires_verified_minimum_lot_and_complete_search() {
        let mut req = request();
        let book: Vec<_> = (1..=MAX_OFFERS + 1)
            .map(|i| offer(i as u128, "100", "705"))
            .collect();
        assert_eq!(build_plan(&req, &book).reason, PlanReason::NarrowSearch);
        assert_eq!(
            build_plan(&req, &book[..MAX_OFFERS]).action,
            PlanAction::ReviewBid
        );
        req.truncated = true;
        assert_eq!(
            build_plan(&req, &book[..1]).reason,
            PlanReason::NarrowSearch
        );
        req.truncated = false;
        for (lot, reason) in [
            (None, PlanReason::MissingMinimumLot),
            (Some(Decimal::ZERO), PlanReason::MissingMinimumLot),
            (Some(d("100.001")), PlanReason::BelowMinimumLot),
        ] {
            req.min_lot_mt = lot;
            let plan = build_plan(&req, &book[..1]);
            assert_eq!(plan.reason, reason);
            assert!(!plan.can_prepare_bid);
        }
    }

    #[test]
    fn special_terms_require_manual_review() {
        let mut req = request();
        let quote = offer(1, "110", "750");
        for condition in 0..6 {
            let mut req = req.clone();
            let mut quote = quote.clone();
            match condition {
                0 => req.delivery_on = Some(req.now.date_naive()),
                1 => req.specification = Some("ISO 8217".into()),
                2 => quote.priced.candidate.carbon_intensity_gco2_mj = Some(d("79")),
                3 => quote.priced.candidate.energy_density_mj_kg = Some(d("41")),
                4 => req.quantity_mt = d("100.001"),
                _ => quote.priced.candidate.price_usd_per_mt = d("700.001"),
            }
            let plan = build_plan(&req, &[quote]);
            assert_eq!(plan.reason, PlanReason::FullCoverage);
            assert!(!plan.can_prepare_bid, "condition {condition}");
            assert!(plan.limit_usd_per_mt.is_none());
        }
        let mut declared = offer(2, "100", "700");
        declared.priced.candidate.carbon_intensity_gco2_mj = Some(d("18.40"));
        req.eu_share = Decimal::ZERO;
        assert!(build_plan(&req, &[declared.clone()]).can_prepare_bid);
        req.specification = Some("IMPCA".into());
        assert!(!build_plan(&req, &[declared]).can_prepare_bid);
    }

    #[test]
    fn coverage_never_stacks_ports_or_duplicates_or_a_third_leg() {
        let mut req = request();
        let mut book = vec![
            offer(1, "45.05", "720"),
            offer(2, "30.25", "740"),
            offer(3, "30", "730"),
            offer(4, "55", "710"),
        ];
        book[3].priced.candidate.delivery_point = "Rotterdam".into();
        assert_eq!(build_plan(&req, &book).max_covered_mt, "55");
        req.allow_split = true;
        book.push(book[3].clone());
        let plan = build_plan(&req, &book);
        assert_eq!(plan.max_covered_mt, "75.3");
        assert_eq!(plan.reason, PlanReason::InsufficientVolume);
        assert!(plan.legs.is_empty());
        assert!(plan.estimated_total_compliant_usd.is_none());
        book[4].version = 2;
        book[4].priced.candidate.quantity_mt = Some(d("120"));
        assert_eq!(build_plan(&req, &book), plan);
        book.reverse();
        assert_eq!(build_plan(&req, &book), plan);
    }

    #[test]
    fn split_to_cover_needs_explicit_fees_and_each_leg_must_clear_the_minimum() {
        let mut req = request();
        req.allow_split = true;
        let mut book = [offer(1, "95.25", "690"), offer(2, "40", "705")];
        book[1].expires_at = Some(req.now + Duration::seconds(45));
        let waiting = build_plan(&req, &book);
        assert_eq!(waiting.reason, PlanReason::SplitChargesUnknown);
        assert_eq!(waiting.max_covered_mt, "100");
        assert!(waiting.legs.is_empty());
        assert_eq!(waiting.review_by, book[1].expires_at.unwrap());
        req.split_delivery_usd = Some(Decimal::ZERO);
        let plan = build_plan(&req, &book);
        assert_eq!(plan.action, PlanAction::ReviewSplit);
        assert_eq!(plan.reason, PlanReason::SplitForCoverage);
        assert_eq!(plan.legs[0].size_mt, "80");
        assert_eq!(plan.legs[1].size_mt, "20");
        assert_eq!(plan.review_by, book[1].expires_at.unwrap());
        assert_eq!(
            plan.estimated_total_compliant_usd.as_deref(),
            Some("69300.00")
        );
        assert!(!plan.can_prepare_bid);
        assert!(plan.limit_usd_per_mt.is_none());
        assert!(plan.considered_split_net_savings_usd.is_none());
    }

    #[test]
    fn split_savings_are_net_of_one_fee_and_meet_the_floor_before_rounding() {
        let mut req = request();
        req.allow_split = true;
        req.min_net_savings_usd = d("150.00");
        let mut book = [offer(1, "100", "750"), offer(2, "50", "746")];
        let unknown = build_plan(&req, &book);
        assert_eq!(unknown.action, PlanAction::ReviewBid);
        assert_eq!(
            unknown.max_split_delivery_for_savings_usd.as_deref(),
            Some("50.00")
        );
        req.split_delivery_usd = Some(d("50"));
        let equal = build_plan(&req, &book);
        assert_eq!(equal.reason, PlanReason::LowerCostSplit);
        assert_eq!(
            equal.estimated_total_compliant_usd.as_deref(),
            Some("74850.00")
        );
        assert_eq!(equal.estimated_total_fuel_usd.as_deref(), Some("70000.00"));
        assert_eq!(
            equal.considered_split_net_savings_usd.as_deref(),
            Some("150.00")
        );
        book[1].priced.total_usd_per_mt = d("746.000001");
        assert_eq!(build_plan(&req, &book).reason, PlanReason::FullCoverage);
        assert_eq!(
            build_plan(&req, &book)
                .considered_split_net_savings_usd
                .as_deref(),
            Some("149.99995")
        );
        req.split_delivery_usd = None;
        assert_eq!(
            build_plan(&req, &book)
                .max_split_delivery_for_savings_usd
                .as_deref(),
            Some("49.99")
        );
        req.min_net_savings_usd = Decimal::ZERO;
        book[1].priced.total_usd_per_mt = d("746");
        assert_eq!(
            build_plan(&req, &book)
                .max_split_delivery_for_savings_usd
                .as_deref(),
            Some("199.99")
        );
        req.split_delivery_usd = Some(d("200"));
        assert_eq!(build_plan(&req, &book).reason, PlanReason::FullCoverage);
        req.split_delivery_usd = Some(d("200.01"));
        assert_eq!(
            build_plan(&req, &book)
                .considered_split_net_savings_usd
                .as_deref(),
            Some("-0.01")
        );
    }

    #[test]
    fn eu_charges_cancel_exactly_for_equal_terms_and_one_cent_price_differences() {
        use super::super::{Assumptions, FuelProperties, price_candidate};

        let props = FuelProperties {
            lcv_mj_per_kg: d("19.9"),
            ets_co2_t_per_t: Decimal::ZERO,
            default_intensity_gco2_mj: Some(d("31")),
        };
        for share in [d("0.5"), Decimal::ONE] {
            let assumptions = Assumptions {
                reporting_year: 2026,
                ets_price_eur: d("67.008"),
                eur_to_usd: d("1.08"),
                fueleu_target: d("89.3368"),
                ets_phase_in_pct: d("100"),
                eu_share: share,
            };
            for size in ["500.01", "999.99", "2100.99", "10000"] {
                for partial in ["122", "150", "200"] {
                    let mut req = request();
                    req.quantity_mt = d(size);
                    req.allow_split = true;
                    req.eu_share = share;
                    let quote = |id, volume, price| {
                        let mut row = offer(id, volume, price);
                        row.priced.candidate.price_usd_per_mt = d(price);
                        row.priced = price_candidate(
                            &row.priced.candidate,
                            &props,
                            &assumptions,
                            req.quantity_mt,
                        )
                        .unwrap();
                        row
                    };
                    let mut book = [quote(1, partial, "905.25"), quote(2, size, "905.25")];
                    let cheaper = quote(1, partial, "905.24");
                    let tied = build_plan(&req, &book);
                    assert!(tied.max_split_delivery_for_savings_usd.is_none());
                    req.split_delivery_usd = Some(Decimal::ZERO);
                    let free = build_plan(&req, &book);
                    assert_eq!(free.action, PlanAction::ReviewBid);
                    assert_eq!(
                        free.considered_split_net_savings_usd.as_deref(),
                        Some("0.00")
                    );

                    book[0] = cheaper;
                    let fee = d("0.50");
                    req.min_net_savings_usd = d(partial) * d("0.01") - fee;
                    req.split_delivery_usd = None;
                    let ceiling = build_plan(&req, &book);
                    assert_eq!(
                        ceiling.max_split_delivery_for_savings_usd.as_deref(),
                        Some("0.50")
                    );
                    req.split_delivery_usd = Some(fee);
                    let exact = build_plan(&req, &book);
                    assert_eq!(exact.action, PlanAction::ReviewSplit);
                    assert_eq!(
                        exact.considered_split_net_savings_usd,
                        Some(money_text(req.min_net_savings_usd))
                    );
                    req.split_delivery_usd = Some(d("0.51"));
                    assert_eq!(build_plan(&req, &book).action, PlanAction::ReviewBid);
                }
            }
        }
    }

    #[test]
    fn compares_mixed_leg_costs_and_displays_small_differences_across_both_thresholds() {
        // The two partial offers share a port. One is dearer than the only
        // full offer, which is at a different port and cannot join the pair.
        let mut req = request();
        req.allow_split = true;
        req.split_delivery_usd = Some(d("0.01"));
        req.min_net_savings_usd = d("19.99");
        let mut book = [
            offer(1, "100", "500.33333333333333333333333333"),
            offer(2, "60", "499.33333333333333333333333333"),
            offer(3, "40", "501.33333333333333333333333333"),
        ];
        book[0].priced.candidate.delivery_point = "Rotterdam".into();
        let equal = build_plan(&req, &book);
        assert_eq!(equal.action, PlanAction::ReviewSplit);
        assert_eq!(
            equal.considered_split_net_savings_usd.as_deref(),
            Some("19.99")
        );
        assert_eq!(
            equal.estimated_total_compliant_usd.as_deref(),
            Some("50013.34")
        );

        book[2].priced.total_usd_per_mt = d("501.33333333333333333333333334");
        let below = build_plan(&req, &book);
        assert_eq!(below.action, PlanAction::ReviewBid);
        assert_eq!(
            below.considered_split_net_savings_usd.as_deref(),
            Some("19.9899999999999999999999996")
        );
        req.split_delivery_usd = None;
        assert_eq!(
            build_plan(&req, &book)
                .max_split_delivery_for_savings_usd
                .as_deref(),
            Some("0.00")
        );

        book[2].priced.total_usd_per_mt = d("501.33333333333333333333333332");
        req.min_net_savings_usd = Decimal::ZERO;
        req.split_delivery_usd = Some(d("20.00"));
        let positive = build_plan(&req, &book);
        assert_eq!(positive.action, PlanAction::ReviewSplit);
        assert_eq!(
            positive.considered_split_net_savings_usd.as_deref(),
            Some("0.0000000000000000000000004")
        );
        book.reverse();
        assert_eq!(build_plan(&req, &book), positive);
    }

    #[test]
    fn every_small_market_matches_exhaustive_allocations_independent_of_row_order() {
        let mut req = request();
        req.allow_split = true;
        req.quantity_mt = d("7");
        req.min_lot_mt = Some(d("2"));
        req.split_delivery_usd = Some(d("3"));
        let prices = [703, 700, 704];
        for a in 1..=8 {
            for b in 1..=8 {
                for c in 1..=8 {
                    let sizes = [a, b, c];
                    let mut book: Vec<_> = sizes
                        .iter()
                        .enumerate()
                        .map(|(i, size)| {
                            offer((i + 1) as u128, &size.to_string(), &prices[i].to_string())
                        })
                        .collect();
                    let mut optimum = None;
                    for x in 0..=a {
                        for y in 0..=b {
                            let z = 7 - x - y;
                            if z < 0 || z > c || [x, y, z].contains(&1) {
                                continue;
                            }
                            let count = [x, y, z].into_iter().filter(|&n| n > 0).count();
                            if count > 2 {
                                continue;
                            }
                            let cost = x * prices[0]
                                + y * prices[1]
                                + z * prices[2]
                                + if count == 2 { 3 } else { 0 };
                            optimum = Some(optimum.map_or(cost, |best: i32| best.min(cost)));
                        }
                    }
                    let plan = build_plan(&req, &book);
                    assert_eq!(
                        plan.estimated_total_compliant_usd,
                        optimum.map(|cost| format!("{cost}.00")),
                        "{sizes:?}"
                    );
                    book.reverse();
                    assert_eq!(build_plan(&req, &book), plan);
                }
            }
        }
    }
}
