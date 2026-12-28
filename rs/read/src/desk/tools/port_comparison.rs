//! One SPOT stem at either of two buyer-named ports. Only the asks come
//! from the book. Time, incremental costs and delivery are supplied by the
//! buyer. No inference about a route, vessel, compliance or berth slot.
use super::{ToolContext, ToolError, ToolName, ToolOutput, voyage};
use crate::{
    ApiError, AppState, MarketPolicy,
    desk::{
        DeskActor, DeskRole,
        amounts::{MAX_PRICE_USD, MAX_QUANTITY_MT, money_text, plain_text},
        artifacts::DeskArtifact,
        check_market, invalid_request, profile,
    },
    market::visibility::{
        OrderQuery, PublicOrderFilters, VisibilityClock, bind_order_query, order_query_sql,
    },
    market_matching::{DEMO_ACTIVITY_BUYER_ORG_ID, DEMO_ACTIVITY_SELLER_ORG_ID},
    runtime::desk_config::DeskOptions,
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use std::sync::LazyLock;
use uuid::Uuid;

const MAX_AGE_MINUTES: i32 = 15;
const WINDOW: &str = "SPOT";

pub(super) const COMPARE_PORT_OFFERS: (&str, &str) = (
    "Compare live Verdaxis SPOT asks for one whole stem at two buyer-named ports. \
     Use compare_port_costs instead for the buyer's own prices. Ask for every missing cost. \
     Zero must be explicit or included. Never infer the route, time or fuel. Every figure must be the buyer's. \
     On a correction repeat the other checked costs. Read checked_summary for the outcome. \
     Recheck both asks on corrections. Positive net_savings_usd favors the alternate. \
     A null result means a qualifying full-size ask is missing. No EU costs, slot, watch or bid.",
    r#"{"type":"object","properties":{
        "watch_id":{"type":"string","description":"Only for a voyage from find_voyages. Repeat its fuel, port and tonnes."},
        "market_product":{"type":"string","description":"Exact standard fuel code from list_markets."},
        "planned_port":{"type":"string","description":"Planned loading point, not necessarily the voyage origin."},
        "alternate_port":{"type":"string","description":"Different loading point requested by the buyer."},
        "quantity_mt":{"type":"string","description":"Whole stem in MT."},
        "planned_delivery_usd_per_mt":{"type":"string","description":"USD/MT outside the planned ask, including any barging."},
        "alternate_delivery_usd_per_mt":{"type":"string","description":"USD/MT outside the alternate ask, including any barging."},
        "extra_fuel_usd":{"type":"string","description":"Incremental fuel cost in USD for the whole diversion."},
        "extra_port_fees_usd":{"type":"string","description":"Incremental USD total excluding delivery, fuel and time."},
        "extra_hours":{"type":"string","description":"Total added hours."},
        "hourly_cost_usd":{"type":"string","description":"USD per extra hour."},
        "min_net_savings_usd":{"type":"string","description":"Optional minimum net USD saving over the whole stem."}
    },"required":["market_product","planned_port","alternate_port","quantity_mt",
        "planned_delivery_usd_per_mt","alternate_delivery_usd_per_mt","extra_fuel_usd",
        "extra_port_fees_usd","extra_hours","hourly_cost_usd"],"additionalProperties":false}"#,
);

pub fn eligible(options: &DeskOptions, actor: DeskActor) -> bool {
    actor.role == DeskRole::Buyer
        && options.procurement_configured()
        && ![DEMO_ACTIVITY_BUYER_ORG_ID, DEMO_ACTIVITY_SELLER_ORG_ID]
            .contains(&actor.organization_id)
}

pub async fn compare(context: &ToolContext, terms: Terms) -> Result<ToolOutput, ToolError> {
    if !ToolName::ComparePortOffers.available_for(context) {
        return Err(ToolError::forbidden(
            "Port comparisons are unavailable for this request.",
        ));
    }
    let actor = context.actor;
    let app = context.app.clone();
    let evidence = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move { read(conn, &app, actor, Utc::now(), terms).await })
    })
    .await?;
    Ok(evidence.output())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Terms {
    pub market_product: String,
    pub planned_port: String,
    pub alternate_port: String,
    pub quantity_mt: String,
    pub planned_delivery_usd_per_mt: String,
    pub alternate_delivery_usd_per_mt: String,
    pub extra_fuel_usd: String,
    pub extra_port_fees_usd: String,
    pub extra_hours: String,
    pub hourly_cost_usd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_net_savings_usd: Option<String>,
}

/// Display the exact booking deadline reviewed by the buyer. This scope
/// never enters the SPOT pricing inputs or the market-facing tool schema.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Voyage {
    pub vessel: String,
    pub timezone: String,
    pub cutoff_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortAsk {
    pub ask_usd_per_mt: String,
    pub available_mt: String,
    pub updated_at: DateTime<Utc>,
    /// Earlier of the actual quote expiry and the buyer's freshness cutoff.
    pub expires_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortResult {
    pub planned_delivered_usd_per_mt: String,
    pub alternate_delivered_usd_per_mt: String,
    pub planned_total_usd: String,
    pub alternate_total_usd: String,
    pub time_cost_usd: String,
    pub deviation_cost_usd: String,
    /// Positive saves money at the alternate port. No rounding before testing.
    pub net_savings_usd: String,
    pub meets_target: bool,
    pub max_alternate_ask_usd_per_mt: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Evidence {
    pub terms: Terms,
    pub availability_window: String,
    pub as_of: DateTime<Utc>,
    pub max_age_minutes: i32,
    pub planned: Option<PortAsk>,
    pub alternate: Option<PortAsk>,
    pub result: Option<PortResult>,
}

/// Prices from the independent check when the buyer opted in. A missing
/// full-volume ask is explicit. These observations never authorize a trade.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Baseline {
    as_of: DateTime<Utc>,
    planned_ask_usd_per_mt: Option<String>,
    alternate_ask_usd_per_mt: Option<String>,
    net_savings_usd: Option<String>,
}

impl Baseline {
    /// Older rows carry no baseline. An incomplete or inconsistent record
    /// must not explain a change, or suppress an otherwise valid live alert.
    pub(in crate::desk) fn verified(
        stored: &Value,
        saved_at: DateTime<Utc>,
        current: &Evidence,
        policy: &MarketPolicy,
    ) -> Option<Self> {
        if stored.as_object()?.len() != 4 {
            return None;
        }
        let earlier: Self = serde_json::from_value(stored.clone()).ok()?;
        if earlier.as_of.timestamp_micros() > saved_at.timestamp_micros()
            || earlier.as_of >= current.as_of
            || current.as_of - earlier.as_of >= chrono::Duration::hours(24)
        {
            return None;
        }
        let parse = |price: &Option<String>| {
            price
                .as_ref()
                .map(|raw| {
                    crate::desk::amounts::parse_exact(raw)
                        .filter(|v| {
                            *v > Decimal::ZERO
                                && *v <= MAX_PRICE_USD
                                && v.scale() <= 2
                                && plain_text(*v) == *raw
                        })
                        .ok_or(())
                })
                .transpose()
        };
        let planned = parse(&earlier.planned_ask_usd_per_mt).ok()?;
        let alternate = parse(&earlier.alternate_ask_usd_per_mt).ok()?;
        let expected = if let (Some(p), Some(a)) = (planned, alternate) {
            let prior = current.terms.inputs(policy).ok()?.compare(p, a);
            if prior.meets_target {
                return None;
            }
            Some(prior.net_savings_usd)
        } else {
            None
        };
        (earlier.net_savings_usd == expected).then_some(earlier)
    }
}

/// A change to the buyer's incremental charges only. Neither market
/// price nor the difference between two net savings figures enters it.
pub(in crate::desk) struct DetourChange {
    pub fuel: bool,
    pub fees: bool,
    pub time: bool,
    pub amount: Decimal,
}

impl Evidence {
    /// Check the stored pair against its own assumptions before explaining
    /// an edit. A new comparison always prices from the latest book alone.
    fn reviewed(&self, policy: &MarketPolicy, now: DateTime<Utc>) -> Option<Inputs> {
        if self.availability_window != WINDOW
            || self.as_of > now
            || !(1..=MAX_AGE_MINUTES).contains(&self.max_age_minutes)
        {
            return None;
        }
        let inputs = self.terms.inputs(policy).ok()?;
        let valid = |ask: &PortAsk| {
            let price = crate::desk::amounts::parse_exact(&ask.ask_usd_per_mt)?;
            let available = crate::desk::amounts::parse_exact(&ask.available_mt)?;
            (price > Decimal::ZERO
                && price <= MAX_PRICE_USD
                && price.scale() <= 2
                && available >= inputs.quantity
                && ask.updated_at <= self.as_of
                && now < ask.expires_at
                && ask.expires_at - ask.updated_at
                    <= chrono::Duration::minutes(i64::from(self.max_age_minutes)))
            .then_some(price)
        };
        let recomputed = inputs.compare(
            valid(self.planned.as_ref()?)?,
            valid(self.alternate.as_ref()?)?,
        );
        (self.result.as_ref()? == &recomputed).then_some(inputs)
    }

    pub(in crate::desk) fn detour_change(
        &self,
        before: &Self,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Option<DetourChange> {
        if before.as_of >= self.as_of || before.max_age_minutes != self.max_age_minutes {
            return None;
        }
        let old = before.reviewed(policy, now)?;
        let new = self.reviewed(policy, now)?;
        if old.product != new.product
            || old.points != new.points
            || old.quantity != new.quantity
            || old.planned_delivery != new.planned_delivery
            || old.alternate_delivery != new.alternate_delivery
            || old.floor != new.floor
        {
            return None;
        }
        let fuel = new.fuel - old.fuel;
        let fees = new.fees - old.fees;
        let time = new.time_cost() - old.time_cost();
        let amount = fuel + fees + time;
        (!amount.is_zero()).then_some(DetourChange {
            fuel: !fuel.is_zero(),
            fees: !fees.is_zero(),
            time: !time.is_zero(),
            amount,
        })
    }

    pub fn output(self) -> ToolOutput {
        ToolOutput::with_artifact(
            json!({"port_comparison":self, "input_source":"spot_book_with_buyer_costs", "executable":false}),
            DeskArtifact::PortComparison {
                artifact_id: Uuid::new_v4(),
                comparison: Box::new(self),
                voyage_linked: None,
                voyage: None,
            },
        )
    }

    pub(in crate::desk) fn baseline(&self, saved_at: DateTime<Utc>) -> Baseline {
        let age = chrono::Duration::minutes(i64::from(self.max_age_minutes.min(MAX_AGE_MINUTES)));
        let price = |ask: &PortAsk| {
            (ask.updated_at <= self.as_of
                && saved_at < ask.expires_at
                && saved_at - ask.updated_at < age)
                .then(|| ask.ask_usd_per_mt.clone())
        };
        let planned = self.planned.as_ref().and_then(price);
        let alternate = self.alternate.as_ref().and_then(price);
        let net_savings_usd = self
            .result
            .as_ref()
            .filter(|_| planned.is_some() && alternate.is_some())
            .map(|r| r.net_savings_usd.clone());
        Baseline {
            as_of: self.as_of,
            planned_ask_usd_per_mt: planned,
            alternate_ask_usd_per_mt: alternate,
            net_savings_usd,
        }
    }

    /// A result can expire between the book read and an alert's budget claim.
    pub fn qualifies(&self, now: DateTime<Utc>) -> bool {
        self.as_of <= now
            && self.result.as_ref().is_some_and(|r| r.meets_target)
            && self.planned.as_ref().is_some_and(|p| now < p.expires_at)
            && self.alternate.as_ref().is_some_and(|p| now < p.expires_at)
    }
}

struct Inputs {
    product: Uuid,
    points: [Uuid; 2],
    quantity: Decimal,
    planned_delivery: Decimal,
    alternate_delivery: Decimal,
    fuel: Decimal,
    fees: Decimal,
    hours: Decimal,
    hourly: Decimal,
    floor: Decimal,
}

impl Terms {
    pub fn validate(&self, policy: &MarketPolicy) -> Result<(), ApiError> {
        self.inputs(policy).map(|_| ())
    }

    fn inputs(&self, policy: &MarketPolicy) -> Result<Inputs, ApiError> {
        let product = check_market(policy, &self.market_product, &self.planned_port)?;
        check_market(policy, &self.market_product, &self.alternate_port)?;
        if product.execution_mode != "ORDERBOOK" || product.qualification_profile != "scalar" {
            return Err(invalid_request(
                "Choose one fuel with standard order book terms.",
            ));
        }
        let point = |name: &str| {
            policy
                .points
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.id)
                .ok_or_else(|| invalid_request("Choose a catalog port."))
        };
        let points = [point(&self.planned_port)?, point(&self.alternate_port)?];
        if points[0] == points[1] {
            return Err(invalid_request("Choose two different loading ports."));
        }
        let amount = |name: &str, raw: &str, max, scale: usize| {
            let (whole, fraction) = raw
                .split_once('.')
                .map_or((raw, None), |(w, f)| (w, Some(f)));
            let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
            if whole.len() > 11
                || !digits(whole)
                || (whole.len() > 1 && whole.starts_with('0'))
                || fraction.is_some_and(|f| f.len() > scale || !digits(f))
            {
                return Err(invalid_request(&format!(
                    "Use plain decimal text with at most {scale} places for {name}."
                )));
            }
            voyage::amount(name, raw, max, name != "quantity_mt")
                .map_err(|e| invalid_request(&e.message))
        };
        let total = MAX_QUANTITY_MT * MAX_PRICE_USD;
        Ok(Inputs {
            product: product.id,
            points,
            quantity: amount("quantity_mt", &self.quantity_mt, MAX_QUANTITY_MT, 2)?,
            planned_delivery: amount(
                "planned_delivery_usd_per_mt",
                &self.planned_delivery_usd_per_mt,
                MAX_PRICE_USD,
                6,
            )?,
            alternate_delivery: amount(
                "alternate_delivery_usd_per_mt",
                &self.alternate_delivery_usd_per_mt,
                MAX_PRICE_USD,
                6,
            )?,
            fuel: amount("extra_fuel_usd", &self.extra_fuel_usd, total, 6)?,
            fees: amount("extra_port_fees_usd", &self.extra_port_fees_usd, total, 6)?,
            hours: amount("extra_hours", &self.extra_hours, Decimal::from(8784), 6)?,
            hourly: amount("hourly_cost_usd", &self.hourly_cost_usd, total, 6)?,
            floor: amount(
                "min_net_savings_usd",
                self.min_net_savings_usd.as_deref().unwrap_or("0"),
                total,
                2,
            )?,
        })
    }
}

impl Inputs {
    // One cent of ASK changes the whole cost by quantity / 100. Take the
    // remainder in dollars first, avoiding a rounded, recurring unit price.
    fn maximum_ask(&self, budget: Decimal) -> Option<String> {
        if budget <= Decimal::ZERO {
            return None;
        }
        let tick = self.quantity / Decimal::from(100);
        let mut spend = budget - budget % tick;
        if self.floor.is_zero() && spend == budget {
            spend -= tick;
        }
        (spend > Decimal::ZERO).then(|| money_text((spend / self.quantity).min(MAX_PRICE_USD)))
    }

    fn time_cost(&self) -> Decimal {
        self.hours * self.hourly
    }

    fn compare(&self, planned_ask: Decimal, alternate_ask: Decimal) -> PortResult {
        let planned = planned_ask + self.planned_delivery;
        let alternate = alternate_ask + self.alternate_delivery;
        let time = self.time_cost();
        let deviation = self.fuel + self.fees + time;
        let planned_total = planned * self.quantity;
        let alternate_total = alternate * self.quantity + deviation;
        let saving = planned_total - alternate_total;
        let budget =
            planned_total - self.quantity * self.alternate_delivery - deviation - self.floor;
        PortResult {
            planned_delivered_usd_per_mt: plain_text(planned),
            alternate_delivered_usd_per_mt: plain_text(alternate),
            planned_total_usd: plain_text(planned_total),
            alternate_total_usd: plain_text(alternate_total),
            time_cost_usd: plain_text(time),
            deviation_cost_usd: plain_text(deviation),
            net_savings_usd: plain_text(saving),
            meets_target: saving > Decimal::ZERO && saving >= self.floor,
            max_alternate_ask_usd_per_mt: self.maximum_ask(budget),
        }
    }
}

// Both ports share a single statement snapshot. Public order visibility
// enforces catalog lanes, SPOT, open status, declared certifications, MSDS
// and the fuel's required specification. Require independent, identified,
// approved suppliers even when a public board would show demo or grace rows.
// Filter whole-stem size before ranking. No summing, splitting or page limit.
const ASKS: &str = "
    SELECT DISTINCT ON (o.delivery_point_id)
           o.delivery_point_id, o.price_per_mt_usd, o.remaining_quantity_mt, o.updated_at,
           least(o.expires_at, o.updated_at + make_interval(mins => $18)) AS valid_until,
           (o.created_at <= o.updated_at AND o.updated_at <= $2) AS observed
      FROM eligible_orders o
      JOIN products p ON p.id=o.product_id AND p.unit='MT'
      JOIN organizations seller ON seller.id=o.organization_id
      JOIN users owner ON owner.id=o.owner_user_id AND owner.organization_id=seller.id
     WHERE o.delivery_point_id=ANY($14::uuid[])
       AND o.provenance='REAL' AND seller.provenance='REAL'
       AND seller.verification_status='APPROVED'
       AND seller.id<>ALL($15::uuid[]) AND owner.id<>$16
       AND owner.status='APPROVED' AND owner.role='SUPPLIER'
       AND owner.email_verified AND NOT owner.must_change_password AND owner.offboarded_at IS NULL
       AND owner.kyc_status='APPROVED' AND owner.kyc_organization_id=seller.id
       AND NOT o.off_spec AND o.fame_terms IS NULL AND o.lng_terms IS NULL
       AND o.delivery_window_start IS NULL AND o.delivery_window_end IS NULL
       AND o.remaining_quantity_mt >= $17 AND $17 >= p.min_lot_size AND p.min_lot_size > 0
       AND o.price_per_mt_usd BETWEEN 0.01 AND $19
       AND o.expires_at > greatest($2, clock_timestamp())
       AND o.updated_at + make_interval(mins => $18) > greatest($2, clock_timestamp())
     ORDER BY o.delivery_point_id, o.price_per_mt_usd, o.acceptance_ordinal, o.id";

pub async fn read(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    now: DateTime<Utc>,
    terms: Terms,
) -> Result<Evidence, ApiError> {
    if !eligible(&app.config.phase2.desk, actor) {
        return Err(invalid_request(
            "Port comparisons are unavailable for this account.",
        ));
    }
    let inputs = terms.inputs(&app.policy)?;
    let AskResult {
        asks,
        max_age_minutes,
        ..
    } = full_asks(
        conn,
        app,
        actor,
        now,
        AskScreen {
            product: inputs.product,
            points: inputs.points,
            quantity: inputs.quantity,
            window: WINDOW,
        },
    )
    .await?;
    let [planned, alternate] = asks;
    let result = planned
        .as_ref()
        .zip(alternate.as_ref())
        .map(|(p, a)| inputs.compare(p.0, a.0));
    Ok(Evidence {
        terms,
        availability_window: WINDOW.to_owned(),
        as_of: now,
        max_age_minutes,
        planned: planned.map(|(_, ask)| ask),
        alternate: alternate.map(|(_, ask)| ask),
        result,
    })
}

// Both callers resolve exact scalar markets first. The single-port recap
// and the two-port comparison must agree on owner eligibility, freshness,
// lot size and seller screening. A paired read uses one statement snapshot.
pub(in crate::desk) struct AskScreen<'a, const N: usize> {
    pub product: Uuid,
    pub points: [Uuid; N],
    pub quantity: Decimal,
    pub window: &'a str,
}

pub(in crate::desk) struct AskResult<const N: usize> {
    pub asks: [Option<(Decimal, PortAsk)>; N],
    pub max_age_minutes: i32,
    /// A price changed after the observation clock or expired in transit.
    /// Its absence cannot establish that no matching offer exists.
    pub transient: bool,
}

/// Apply the same minimum trade size and buyer's quote lifetime to a
/// port, a single fuel requirement and an existing hedge monitor. The
/// caller owns feature availability and the delivery-window checks.
pub(in crate::desk) async fn quote_age_limit(
    conn: &mut PgConnection,
    actor: DeskActor,
    product: Uuid,
    quantity: Decimal,
) -> Result<i32, ApiError> {
    // Re-read the buyer's freshness preference on each check, including
    // background checks. Split settings never apply to this comparison.
    let (lot, posture): (Option<Decimal>, Value) = sqlx::query_as(
        "SELECT p.min_lot_size, coalesce(profile.compliance_posture,'{}'::jsonb)
           FROM products p
           JOIN users u ON u.id=$1 AND u.organization_id=$2 AND u.role='BUYER'
             AND u.status='APPROVED' AND u.offboarded_at IS NULL
             AND u.email_verified AND NOT u.must_change_password
           JOIN organizations buyer ON buyer.id=u.organization_id
             AND buyer.verification_status='APPROVED' AND buyer.provenance='REAL'
           LEFT JOIN public.trader_desk_profiles profile ON profile.user_id=u.id
             AND profile.organization_id=buyer.id AND profile.role=u.role
          WHERE p.id=$3 AND p.is_active AND p.unit='MT'",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(product)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?
    .ok_or_else(|| invalid_request("This market is unavailable for this account."))?;
    if lot.is_none_or(|v| v <= Decimal::ZERO || v > quantity) {
        return Err(invalid_request(
            "Use a quantity that meets this product's minimum lot.",
        ));
    }
    let preferences = profile::procurement_preferences(&json!({"compliance_posture":posture}))?;
    let max_age_minutes = preferences
        .max_quote_age_minutes
        .map_or(MAX_AGE_MINUTES, |n| (n as i32).min(MAX_AGE_MINUTES));
    Ok(max_age_minutes)
}

pub(in crate::desk) async fn full_asks<const N: usize>(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    now: DateTime<Utc>,
    inputs: AskScreen<'_, N>,
) -> Result<AskResult<N>, ApiError> {
    if !eligible(&app.config.phase2.desk, actor) {
        return Err(invalid_request(
            "Physical offers are unavailable for this account.",
        ));
    }
    profile::ensure_not_paused(&mut *conn, &actor).await?;
    let max_age_minutes = quote_age_limit(conn, actor, inputs.product, inputs.quantity).await?;
    static QUERY: LazyLock<OrderQuery> = LazyLock::new(|| order_query_sql(ASKS));
    let filters = PublicOrderFilters {
        side: Some("ASK"),
        product_id: Some(inputs.product),
        availability_window: Some(inputs.window),
        ..Default::default()
    };
    let rows = bind_order_query(
        &QUERY,
        &app.policy,
        &VisibilityClock::at(now),
        &app.config,
        &filters,
    )
    .map_err(|_| ApiError::internal())?
    .bind(inputs.points.as_slice())
    .bind(vec![
        actor.organization_id,
        DEMO_ACTIVITY_BUYER_ORG_ID,
        DEMO_ACTIVITY_SELLER_ORG_ID,
    ])
    .bind(actor.user_id)
    .bind(inputs.quantity)
    .bind(max_age_minutes)
    .bind(MAX_PRICE_USD)
    .fetch_all(conn)
    .await
    .map_err(|_| ApiError::database())?;
    let bad = |_| ApiError::internal();
    let mut asks = std::array::from_fn(|_| None);
    let mut transient = false;
    for row in rows {
        let expires_at = row.try_get("valid_until").map_err(bad)?;
        // If the best ask changed after the observation clock, wait for a
        // fresh read. Falling through could make the planned port look dearer.
        if !row.try_get::<bool, _>("observed").map_err(bad)? || expires_at <= Utc::now() {
            transient = true;
            continue;
        }
        let id: Uuid = row.try_get("delivery_point_id").map_err(bad)?;
        let index = inputs
            .points
            .iter()
            .position(|p| *p == id)
            .ok_or_else(ApiError::internal)?;
        let price = row.try_get("price_per_mt_usd").map_err(bad)?;
        asks[index] = Some((
            price,
            PortAsk {
                ask_usd_per_mt: plain_text(price),
                available_mt: plain_text(row.try_get("remaining_quantity_mt").map_err(bad)?),
                updated_at: row.try_get("updated_at").map_err(bad)?,
                expires_at,
            },
        ));
    }
    Ok(AskResult {
        asks,
        max_age_minutes,
        transient,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::{amounts::parse_exact, test_support::product_code};

    fn policy() -> MarketPolicy {
        serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap()
    }

    fn terms() -> Terms {
        Terms {
            market_product: product_code("Methanol", "Bio"),
            planned_port: "Rotterdam".into(),
            alternate_port: "Houston".into(),
            quantity_mt: "3000".into(),
            planned_delivery_usd_per_mt: "15".into(),
            alternate_delivery_usd_per_mt: "12".into(),
            extra_fuel_usd: "210000".into(),
            extra_port_fees_usd: "28000".into(),
            extra_hours: "380".into(),
            hourly_cost_usd: "850".into(),
            min_net_savings_usd: Some("25000".into()),
        }
    }

    fn compare(terms: &Terms, planned: &str, alternate: &str) -> PortResult {
        terms.inputs(&policy()).unwrap().compare(
            parse_exact(planned).unwrap(),
            parse_exact(alternate).unwrap(),
        )
    }

    fn observed(t: Terms, planned: &str, alternate: &str, at: DateTime<Utc>) -> Evidence {
        let ask = |price: &str| PortAsk {
            ask_usd_per_mt: price.into(),
            available_mt: "3000".into(),
            updated_at: at - chrono::Duration::seconds(1),
            expires_at: at + chrono::Duration::minutes(10),
        };
        Evidence {
            planned: Some(ask(planned)),
            alternate: Some(ask(alternate)),
            as_of: at,
            max_age_minutes: 15,
            result: Some(compare(&t, planned, alternate)),
            availability_window: "SPOT".into(),
            terms: t,
        }
    }

    #[test]
    fn fuel_and_time_explain_only_the_reviewed_cost_change_even_when_both_prices_move() {
        use crate::desk::orchestrator::port_chat::{lead, spoken_lead};
        let now = Utc::now();
        let old = now - chrono::Duration::minutes(1);
        let original = observed(terms(), "1000", "800", old);
        let revised = Terms {
            extra_fuel_usd: "260000".into(),
            extra_hours: "400".into(),
            ..terms()
        };
        let updated = observed(revised.clone(), "1000", "800", now);
        let explain = |e: &Evidence, zh| lead(e, zh, e.detour_change(&original, &policy(), now));
        assert_eq!(
            explain(&updated, false),
            "Rotterdam is now $19,000 cheaper. Your detour estimate for fuel and time rose by $67,000. To save $25,000, you’d need an offer in Houston at $785.33/MT or less."
        );
        assert_eq!(
            explain(&updated, true),
            "鹿特丹现在便宜 19,000 美元。绕航燃料费和时间成本合计增加了 67,000 美元。要净省 25,000 美元，休斯敦的报价不能高于每公吨 785.33 美元。"
        );
        assert_eq!(
            spoken_lead(&updated, false),
            "Rotterdam is $19,000 cheaper with the detour included."
        );
        let moved = observed(revised, "1010", "790", now);
        assert_eq!(
            explain(&moved, false),
            "Houston is now $41,000 cheaper. Your detour estimate for fuel and time rose by $67,000. You’d meet your $25,000 target at up to $795.33/MT in Houston."
        );
        let cheaper = observed(
            Terms {
                extra_port_fees_usd: "27999.875".into(),
                ..terms()
            },
            "1000",
            "800",
            now,
        );
        assert!(explain(&cheaper, false).contains("estimate for port fees fell by $0.125."));
        assert!(explain(&cheaper, true).contains("港杂费减少了 0.125 美元。"));
    }

    #[test]
    fn a_missing_stale_or_inconsistent_pair_cannot_explain_a_revision() {
        let now = Utc::now();
        let old = now - chrono::Duration::minutes(1);
        let updated = observed(
            Terms {
                extra_hours: "400".into(),
                ..terms()
            },
            "1000",
            "800",
            now,
        );
        let original = observed(terms(), "1000", "800", old);
        let can_explain =
            |before: &Evidence| updated.detour_change(before, &policy(), now).is_some();
        assert!(can_explain(&original));
        let mut expired = original.clone();
        expired.planned.as_mut().unwrap().expires_at = now;
        let mut thin = original.clone();
        thin.alternate.as_mut().unwrap().available_mt = "2999".into();
        let mut corrupt = original.clone();
        corrupt.result.as_mut().unwrap().deviation_cost_usd = "1".into();
        let mut missing = original.clone();
        missing.planned = None;
        let mut off_window = original.clone();
        off_window.availability_window = "JAN".into();
        for before in [
            expired,
            thin,
            corrupt,
            missing,
            off_window,
            observed(terms(), "1000", "800", now),
            observed(updated.terms.clone(), "1000", "845", old),
        ] {
            assert!(!can_explain(&before), "{before:?}");
        }
        for edit in [
            |t: &mut Terms| t.quantity_mt = "500".into(),
            |t: &mut Terms| std::mem::swap(&mut t.planned_port, &mut t.alternate_port),
            |t: &mut Terms| t.alternate_delivery_usd_per_mt = "18".into(),
            |t: &mut Terms| t.min_net_savings_usd = None,
            // The extra fuel offsets exactly twenty hours at 850.
            |t: &mut Terms| t.extra_fuel_usd = "227000".into(),
        ] {
            let mut prior = terms();
            edit(&mut prior);
            assert!(!can_explain(&observed(prior, "1000", "800", old)));
        }
    }

    #[test]
    fn price_drop_and_corrected_time_and_fuel_reverse_the_decision() {
        let mut terms = terms();
        let first = compare(&terms, "1000", "845");
        assert_eq!(first.net_savings_usd, "-87000");
        assert!(!first.meets_target);
        let second = compare(&terms, "1000", "800");
        assert_eq!(second.planned_total_usd, "3045000");
        assert_eq!(second.alternate_total_usd, "2997000");
        assert_eq!(second.time_cost_usd, "323000");
        assert_eq!(second.deviation_cost_usd, "561000");
        assert_eq!(second.net_savings_usd, "48000");
        assert!(second.meets_target);
        assert_eq!(
            second.max_alternate_ask_usd_per_mt.as_deref(),
            Some("807.66")
        );
        assert!(compare(&terms, "1000", "807.66").meets_target);
        assert!(!compare(&terms, "1000", "807.67").meets_target);
        terms.extra_hours = "400".into();
        terms.extra_fuel_usd = "260000".into();
        let updated = compare(&terms, "1000", "800");
        assert_eq!(updated.net_savings_usd, "-19000");
        assert!(!updated.meets_target);
    }

    #[test]
    fn inclusive_floor_and_strict_gain_use_unrounded_costs() {
        let mut terms = Terms {
            quantity_mt: "500".into(),
            planned_delivery_usd_per_mt: "0".into(),
            alternate_delivery_usd_per_mt: "0".into(),
            extra_fuel_usd: "0".into(),
            extra_port_fees_usd: "0".into(),
            extra_hours: "0".into(),
            hourly_cost_usd: "0.000001".into(),
            min_net_savings_usd: Some("10000".into()),
            ..terms()
        };
        let exact = compare(&terms, "1000", "980");
        assert!(exact.meets_target);
        assert_eq!(
            exact.max_alternate_ask_usd_per_mt.as_deref(),
            Some("980.00")
        );
        terms.extra_hours = "0.000001".into();
        let short = compare(&terms, "1000", "980");
        assert_eq!(short.net_savings_usd, "9999.999999999999");
        assert!(!short.meets_target);
        assert_eq!(
            short.max_alternate_ask_usd_per_mt.as_deref(),
            Some("979.99")
        );
        terms.extra_hours = "0".into();
        for floor in [None, Some("0".into())] {
            terms.min_net_savings_usd = floor;
            let tie = compare(&terms, "1000", "1000");
            assert!(!tie.meets_target);
            assert_eq!(tie.max_alternate_ask_usd_per_mt.as_deref(), Some("999.99"));
            assert_eq!(
                compare(&terms, "0.01", "0.01").max_alternate_ask_usd_per_mt,
                None
            );
        }
        terms.planned_delivery_usd_per_mt = "100000".into();
        assert_eq!(
            compare(&terms, "1", "1")
                .max_alternate_ask_usd_per_mt
                .as_deref(),
            Some("100000.00")
        );
    }

    #[test]
    fn no_implied_costs_prices_or_unsupported_markets() {
        let policy = policy();
        let mut input = serde_json::to_value(terms()).unwrap();
        input["planned_ask_usd_per_mt"] = json!("900");
        assert!(serde_json::from_value::<Terms>(input).is_err());
        for field in [
            "planned_delivery_usd_per_mt",
            "alternate_delivery_usd_per_mt",
            "extra_hours",
            "hourly_cost_usd",
            "extra_fuel_usd",
            "extra_port_fees_usd",
        ] {
            let mut input = serde_json::to_value(terms()).unwrap();
            input.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Terms>(input).is_err(), "{field}");
        }
        for (field, value) in [
            ("quantity_mt", "0"),
            ("quantity_mt", "500.001"),
            ("quantity_mt", "0250"),
            ("hourly_cost_usd", "-1"),
            ("extra_hours", "8784.000001"),
            ("extra_hours", "1e2"),
            ("planned_delivery_usd_per_mt", "0.0000001"),
            ("extra_fuel_usd", " 1"),
            ("extra_port_fees_usd", ""),
            ("min_net_savings_usd", "0.001"),
            ("alternate_port", "Rotterdam"),
            ("planned_port", "Brazil"),
        ] {
            let mut input = serde_json::to_value(terms()).unwrap();
            input[field] = json!(value);
            assert!(
                serde_json::from_value::<Terms>(input)
                    .unwrap()
                    .validate(&policy)
                    .is_err(),
                "{field}={value}"
            );
        }
        let mut specialist = policy;
        let product = specialist
            .products
            .iter_mut()
            .find(|p| p.code == terms().market_product)
            .unwrap();
        product.qualification_profile = "specialist".into();
        assert!(terms().validate(&specialist).is_err());
    }

    #[test]
    fn mixed_fractional_charges_match_the_manual_comparison() {
        let terms = Terms {
            quantity_mt: "450.12".into(),
            planned_delivery_usd_per_mt: "2.999999".into(),
            alternate_delivery_usd_per_mt: "11.011".into(),
            extra_hours: "2.789".into(),
            hourly_cost_usd: "360.123456".into(),
            ..terms()
        };
        let mut args = serde_json::to_value(&terms).unwrap();
        for key in [
            "market_product",
            "planned_port",
            "alternate_port",
            "min_net_savings_usd",
        ] {
            args.as_object_mut().unwrap().remove(key);
        }
        args["planned_ask_usd_per_mt"] = json!("1000");
        args["alternate_ask_usd_per_mt"] = json!("800");
        let manual = voyage::compare_port_costs(serde_json::from_value(args).unwrap()).unwrap();
        let live = serde_json::to_value(compare(&terms, "1000", "800")).unwrap();
        for field in [
            "planned_delivered_usd_per_mt",
            "alternate_delivered_usd_per_mt",
            "planned_total_usd",
            "alternate_total_usd",
            "time_cost_usd",
            "deviation_cost_usd",
        ] {
            assert_eq!(live[field], manual.content[field], "{field}");
        }
        assert_eq!(manual.content["cheaper_option"], "planned");
        assert_eq!(
            live["net_savings_usd"],
            format!(
                "-{}",
                manual.content["cost_difference_usd"].as_str().unwrap()
            )
        );
    }

    #[test]
    fn a_spoken_target_change_answers_with_the_checked_ceiling_only_for_the_same_trip() {
        use crate::desk::orchestrator::port_chat::{Prompt, spoken_reply};
        let now = Utc::now();
        let ask = |price: &str| PortAsk {
            ask_usd_per_mt: price.into(),
            available_mt: "3200".into(),
            updated_at: now,
            expires_at: now + chrono::Duration::minutes(5),
        };
        let mut prior = terms();
        prior.min_net_savings_usd = None;
        let before = Prompt::checked(&prior, false).unwrap();
        let mut value = Evidence {
            terms: terms(),
            availability_window: WINDOW.into(),
            as_of: now,
            max_age_minutes: MAX_AGE_MINUTES,
            planned: Some(ask("1000")),
            alternate: Some(ask("845")),
            result: Some(compare(&terms(), "1000", "845")),
        };
        let line = spoken_reply(&value, false, Some(&before));
        assert!(line.contains("$807.66 a tonne or less"), "{line}");
        assert_eq!(line.matches('$').count(), 1);
        assert!(spoken_reply(&value, true, Some(&before)).contains("不能超过每吨 807.66"));
        assert!(spoken_reply(&value, false, None).contains("$87,000"));
        let same = Prompt::checked(&value.terms, false).unwrap();
        value.alternate = Some(ask("800"));
        value.result = Some(compare(&terms(), "1000", "800"));
        assert!(spoken_reply(&value, false, Some(&before)).contains("up to $807.66"));
        assert!(spoken_reply(&value, false, Some(&same)).contains("$48,000"));
        prior.extra_hours = "400".to_owned();
        let other = Prompt::checked(&prior, false).unwrap();
        assert!(spoken_reply(&value, false, Some(&other)).contains("$48,000"));
        value.alternate = None;
        value.result = None;
        let missing = spoken_reply(&value, false, Some(&before));
        assert!(missing.contains("No fresh offer") && !missing.contains('$'));
    }

    #[test]
    fn both_asks_must_still_be_current_when_a_saving_is_used() {
        let now = Utc::now();
        let ask = |price: &str, seconds| PortAsk {
            ask_usd_per_mt: price.into(),
            available_mt: "3200".into(),
            updated_at: now,
            expires_at: now + chrono::Duration::seconds(seconds),
        };
        let mut value = Evidence {
            terms: terms(),
            availability_window: WINDOW.into(),
            as_of: now,
            max_age_minutes: MAX_AGE_MINUTES,
            planned: Some(ask("1000", 5)),
            alternate: Some(ask("800", 10)),
            result: Some(compare(&terms(), "1000", "800")),
        };
        // At registration, treat an expired leg as absent. A later fresh
        // pair may be the first complete comparison, never a zero-cost leg.
        let mut initial = value.clone();
        initial.alternate = Some(ask("845", 10));
        initial.result = Some(compare(&terms(), "1000", "845"));
        let later = now + chrono::Duration::seconds(6);
        let current = Evidence {
            as_of: later,
            planned: Some(ask("1000", 10)),
            ..value.clone()
        };
        assert!(current.qualifies(later));
        let saved = json!(initial.baseline(now));
        assert_eq!(saved["net_savings_usd"], "-87000");
        let verify = |data: &Value| Baseline::verified(data, now, &current, &policy());
        assert!(verify(&saved).is_some());
        assert!(verify(&json!(value.baseline(now))).is_none());
        assert!(verify(&Value::Null).is_none());
        for (field, invalid) in [
            ("planned_ask_usd_per_mt", json!("1000.001")),
            ("alternate_ask_usd_per_mt", json!("-1")),
            ("net_savings_usd", json!("-87001")),
            ("as_of", json!(later)),
            ("as_of", json!(now - chrono::Duration::hours(24))),
        ] {
            let mut altered = saved.clone();
            altered[field] = invalid;
            assert!(verify(&altered).is_none(), "{field}");
        }
        let incomplete = json!(initial.baseline(now + chrono::Duration::seconds(5)));
        assert_eq!(incomplete["alternate_ask_usd_per_mt"], "845");
        assert!(incomplete["planned_ask_usd_per_mt"].is_null());
        assert!(incomplete["net_savings_usd"].is_null());
        assert!(
            Baseline::verified(
                &incomplete,
                now + chrono::Duration::seconds(5),
                &current,
                &policy()
            )
            .is_some()
        );
        initial.max_age_minutes = 1;
        initial.alternate.as_mut().unwrap().updated_at = now - chrono::Duration::minutes(1);
        assert!(initial.baseline(now).alternate_ask_usd_per_mt.is_none());
        assert!(value.qualifies(now));
        assert!(!value.qualifies(now + chrono::Duration::seconds(5)));
        std::mem::swap(&mut value.planned, &mut value.alternate);
        assert!(!value.qualifies(now + chrono::Duration::seconds(5)));
        value.alternate = None;
        assert!(!value.qualifies(now));
    }
}
