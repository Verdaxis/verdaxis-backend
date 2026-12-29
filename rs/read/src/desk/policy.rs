//! The execution policy gate, the immutable terms of a proposal and the
//! mandate engine.
//!
//! An order enters the order command through a human confirmation
//! ([`ExecutionPath::HumanConfirm`]) or through the mandate engine
//! ([`ExecutionPath::Mandate`]) inside an active mandate that the user
//! signed. Both paths pass the same gate: owner, side of the role and the
//! compliance snapshot of an ASK.
//!
//! The terms digest binds every economic term of a proposal: owner, side,
//! market, quantity, price, expiry, ladder position and the compliance
//! snapshot of an ASK. The confirm recomputes it from the locked row, so a
//! changed row is refused before any order exists.
use std::collections::HashMap;

use axum::http::StatusCode;
use chrono::{DateTime, Duration, SecondsFormat, SubsecRound, Utc};
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, Row};
use uuid::Uuid;

use super::artifacts::{DeskArtifact, ExecutedVia, MandateKind, MandateStatus, Provenance, Side};
use super::audit::{self, ActorMode, AuditEvent, AuditKind};
use super::confirm::{self, MandateExecuted, MandateExecution, Reconciled, UNRESOLVED_RESERVATION};
use super::feed::{self, FeedEventKind, FeedMessage, FeedScope};
use super::mandates::{self, StoredMandate};
use super::proactive::push::{self, PushNotice};
use super::proactive::scan::{PassStop, ScanLane, wrapped_page};
use super::profile::{self, EffectiveLimits};
use super::tools::proposals::{MarketCheck, owned_proposal};
use super::{DeskActor, DeskRole, USER_ORGANIZATION_LOCK, amounts, audit_unavailable};
use crate::{ApiError, ApiErrorKind, AppState};

/// How an order may enter the order command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionPath {
    /// The user clicked Confirm on this proposal.
    HumanConfirm,
    /// The mandate engine, inside an active mandate or quote rule.
    Mandate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposalKind {
    SingleOrder,
    OrderLadder,
}

impl ProposalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SingleOrder => "single_order",
            Self::OrderLadder => "order_ladder",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "single_order" => Some(Self::SingleOrder),
            "order_ladder" => Some(Self::OrderLadder),
            _ => None,
        }
    }
}

/// Every economic term of one proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalTerms {
    pub kind: ProposalKind,
    pub user_id: Uuid,
    pub organization_id: Uuid,
    pub side: Side,
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub quantity_mt: Decimal,
    pub limit_price_usd: Decimal,
    /// Whole seconds, so the stored value and the digest input agree.
    pub expires_at: Option<DateTime<Utc>>,
    pub ladder_group_id: Option<Uuid>,
    pub ladder_row_index: Option<i32>,
    /// The supply profile terms that an ASK copies; `None` for a BID.
    pub compliance_snapshot: Option<Value>,
}

impl ProposalTerms {
    /// The canonical terms: exact decimal text, UTC time text, sorted keys.
    pub fn canonical(&self) -> Value {
        json!({
            "kind": self.kind.as_str(),
            "user_id": self.user_id,
            "organization_id": self.organization_id,
            "side": self.side.as_str(),
            "market_product": self.market_product,
            "delivery_point": self.delivery_point,
            "availability_window": self.availability_window,
            "quantity_mt": amounts::plain_text(self.quantity_mt),
            "limit_price_usd": amounts::plain_text(self.limit_price_usd),
            "expires_at": self
                .expires_at
                .map(|time| time.to_rfc3339_opts(SecondsFormat::Secs, true)),
            "ladder_group_id": self.ladder_group_id,
            "ladder_row_index": self.ladder_row_index,
            "compliance_snapshot": self.compliance_snapshot,
        })
    }

    /// The lowercase hex SHA-256 digest of the canonical terms.
    pub fn digest(&self) -> Result<String, ApiError> {
        crate::market::terms::digest_terms(&self.canonical()).map_err(|_| ApiError::internal())
    }

    /// `quantity x price`, the value of the proposal in USD.
    pub fn total_value(&self) -> Option<Decimal> {
        amounts::product(self.quantity_mt, self.limit_price_usd)
    }
}

/// Why the gate refuses an execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateRefusal {
    /// The proposal belongs to another user or organization.
    NotOwner,
    /// A buyer may only bid and a supplier may only ask.
    WrongSide,
    /// An ASK needs the compliance snapshot of a supply profile.
    MissingComplianceSnapshot,
}

impl GateRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotOwner => "PROPOSAL_NOT_FOUND",
            Self::WrongSide => "PROPOSAL_SIDE_NOT_ALLOWED",
            Self::MissingComplianceSnapshot => "PROPOSAL_COMPLIANCE_REQUIRED",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::NotOwner => "The proposal was not found.",
            Self::WrongSide => "Buyers can only bid and suppliers can only offer.",
            Self::MissingComplianceSnapshot => "An offer needs a supply compliance profile.",
        }
    }
}

/// The unified execution gate: may `actor` execute `terms` by `path`? The
/// mandate path has its own bounds before this gate (see
/// [`decide_mandate`]); the gate itself is the same for both paths.
pub fn check_execution(
    actor: &DeskActor,
    terms: &ProposalTerms,
    _path: ExecutionPath,
) -> Result<(), GateRefusal> {
    if terms.user_id != actor.user_id || terms.organization_id != actor.organization_id {
        return Err(GateRefusal::NotOwner);
    }
    check_side(actor.role, terms.side)?;
    if terms.side == Side::Ask && terms.compliance_snapshot.is_none() {
        return Err(GateRefusal::MissingComplianceSnapshot);
    }
    Ok(())
}

/// Buyers bid and suppliers ask.
pub fn check_side(role: DeskRole, side: Side) -> Result<(), GateRefusal> {
    if role.proposal_side() != side {
        return Err(GateRefusal::WrongSide);
    }
    Ok(())
}

// ---- mandate engine -------------------------------------------------------------
//
// The engine runs only while the desk and its proactive switch are on. For
// each active, unexpired mandate it reads the mandate's market once, then
// decides with exact decimals ([`decide_mandate`]): no model call is made.
// An order that the mandate allows runs in two steps:
//
// 1. One READ WRITE transaction takes a cross-process advisory lock on the
//    mandate and its row lock, checks it again with fresh limits and usage,
//    and stores a pending proposal that names the mandate
//    (`executed_by_mandate_id`). The proposal reserves its quantity in the
//    daily limit at once, and while it is open the mandate waits.
// 2. `confirm::execute_mandate_proposal` places the order with the proposal's
//    key and marks it `auto_executed`, with the receipt event and evidence.
//
// At or above the last-look size, step 2 does not run: the pending proposal
// is shown to the user as a card and a push, and only the user's confirm can
// place its order.

/// The window of every mandate order: mandates trade the prompt market.
pub const MANDATE_WINDOW: &str = "SPOT";
/// How long an order of the mandate engine, or its last-look card, stays open.
const MANDATE_ORDER_MINUTES: i64 = 60;
/// The most mandates that one engine pass reads.
const MAX_MANDATES_PER_PASS: i64 = 200;
/// Order quantities have at most two decimal places.
const QUANTITY_SCALE: u32 = 2;
/// ASCII `DMRN`: one evaluation of one mandate at a time, in all processes.
const MANDATE_RUN_SPACE: i32 = i32::from_be_bytes(*b"DMRN");
/// ASCII `DMRS`: one reservation of one user in one organization at a time,
/// in all processes. The hourly and daily limits span the user's mandates.
const MANDATE_RESERVE_SPACE: i32 = i32::from_be_bytes(*b"DMRS");
/// The most unresolved mandate orders that one engine pass checks.
const MAX_RECONCILED_PER_PASS: i64 = 50;
const BEGIN_READ_WRITE: &str = "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE";

/// The best real order on the side that a mandate trades with, in one slice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opportunity {
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    /// The lowest real ask for a buyer, the highest real bid for a supplier.
    pub price: Decimal,
    /// All real quantity at that price.
    pub quantity: Decimal,
    /// The benchmark index of the slice, when there is one.
    pub index_price: Option<Decimal>,
    /// The smallest order quantity of the product.
    pub minimum_lot: Decimal,
}

/// One read of a mandate market: the real orders and the index.
#[derive(Clone, Debug, PartialEq)]
pub struct MarketSnapshot {
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    /// `{side, price, quantity, provenance}` rows of the eligible orders.
    pub orders: Vec<Value>,
    pub index_price: Option<Decimal>,
    pub minimum_lot: Decimal,
}

impl MarketSnapshot {
    /// The best real price of `side` (the lowest ask or the highest bid) and
    /// all real quantity at that price. Demo orders never count.
    pub fn best_real(&self, side: Side) -> Option<(Decimal, Decimal)> {
        let mut best: Option<(Decimal, Decimal)> = None;
        for order in self.real_orders(side) {
            let (price, quantity) = order?;
            best = match best {
                None => Some((price, quantity)),
                Some((best_price, best_quantity)) => {
                    let better = match side {
                        Side::Ask => price < best_price,
                        Side::Bid => price > best_price,
                    };
                    if better {
                        Some((price, quantity))
                    } else if price == best_price {
                        Some((best_price, best_quantity.checked_add(quantity)?))
                    } else {
                        Some((best_price, best_quantity))
                    }
                }
            };
        }
        best
    }

    /// All real quantity of `side`.
    pub fn real_quantity(&self, side: Side) -> Option<Decimal> {
        let mut total = Decimal::ZERO;
        for order in self.real_orders(side) {
            let (_, quantity) = order?;
            total = total.checked_add(quantity)?;
        }
        Some(total)
    }

    /// The `(price, quantity)` of each real order of `side`; `None` for a
    /// row that is not exact decimal text.
    fn real_orders(&self, side: Side) -> impl Iterator<Item = Option<(Decimal, Decimal)>> + '_ {
        self.orders
            .iter()
            .filter(move |order| order["side"] == side.as_str() && order["provenance"] == "REAL")
            .map(|order| {
                let price = amounts::parse_exact(order["price"].as_str()?)?;
                let quantity = amounts::parse_exact(order["quantity"].as_str()?)?;
                Some((price, quantity))
            })
    }

    /// The opportunity of a mandate of `kind`: a buyer mandate buys from the
    /// asks and a supplier quote rule sells into the bids.
    pub fn opportunity(&self, kind: MandateKind) -> Option<Opportunity> {
        let side = match kind {
            MandateKind::BuyerMandate => Side::Ask,
            MandateKind::SupplierQuoteRule => Side::Bid,
        };
        let (price, quantity) = self.best_real(side)?;
        Some(Opportunity {
            market_product: self.market_product.clone(),
            delivery_point: self.delivery_point.clone(),
            availability_window: self.availability_window.clone(),
            price,
            quantity,
            index_price: self.index_price,
            minimum_lot: self.minimum_lot,
        })
    }
}

/// Read one market (`MANDATE_WINDOW`) with its real orders, its index and
/// the minimum lot of its product.
pub async fn read_market(
    app: &AppState,
    market_product: &str,
    delivery_point: &str,
    now: DateTime<Utc>,
) -> Result<MarketSnapshot, ApiError> {
    let product_id = app
        .policy
        .products
        .iter()
        .find(|product| product.code == market_product)
        .map(|product| product.id)
        .ok_or_else(ApiError::internal)?;
    let read = crate::mcp::prices::market_slice_with_orders(
        app,
        market_product,
        delivery_point,
        MANDATE_WINDOW,
        now,
    )
    .await?;
    let availability_window = read.slice["availability_window"]
        .as_str()
        .ok_or_else(ApiError::internal)?
        .to_owned();
    let index_price = read
        .reference_benchmark
        .as_deref()
        .and_then(amounts::parse_exact)
        .filter(|price| *price > Decimal::ZERO);
    let minimum_lot = crate::run_admitted(app, move |conn| {
        Box::pin(async move {
            crate::market_create::product_minimum_lot(conn, product_id)
                .await
                .map_err(|_| ApiError::database())
        })
    })
    .await?
    .unwrap_or(Decimal::ZERO);
    Ok(MarketSnapshot {
        market_product: market_product.to_owned(),
        delivery_point: delivery_point.to_owned(),
        availability_window,
        orders: read.orders,
        index_price,
        minimum_lot,
    })
}

/// What a mandate has used of its limits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MandateUsage {
    /// The quantity of the mandate's orders and open cards of this UTC day.
    pub reserved_today_mt: Decimal,
    /// Lifetime submissions and reservations, including cancelled orders.
    pub committed_mt: Decimal,
    /// The engine proposals of all of the user's mandates in the last hour,
    /// in any status: a refused order also counts, so a mandate whose orders
    /// keep failing stops at the hourly limit.
    pub orders_last_hour: i64,
    /// The engine orders of the user in the last 24 hours, and how many of
    /// them are cancelled now.
    pub orders_last_day: i64,
    pub cancelled_last_day: i64,
    /// True while the mandate has an open card or a live order: the engine
    /// waits for it before it acts again.
    pub open_work: bool,
}

/// The switches and account state that every mandate order needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineGates {
    /// `DESK_V2_PROACTIVE_ENABLED`.
    pub proactive_enabled: bool,
    /// A global, organization or user pause applies.
    pub paused: bool,
    /// `KYC_EXECUTION_GATE_ENABLED`.
    pub kyc_gate_enabled: bool,
    /// The user's KYC is approved for the mandate's organization.
    pub kyc_approved: bool,
}

/// Why the engine does not act on a mandate now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    ProactiveOff,
    Paused,
    NotActive,
    Expired,
    WrongKind,
    KycRequired,
    OtherMarket,
    NoIndex,
    PriceOutOfBounds,
    OpenWork,
    HourlyLimit,
    CancelRatio,
    DailyLimit,
    BelowMinimumLot,
    ScheduleLimit,
    TargetReached,
    InvalidStrategy,
    NoSupplyProfile,
    /// Another process evaluates this mandate now.
    Busy,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProactiveOff => "proactive_off",
            Self::Paused => "paused",
            Self::NotActive => "not_active",
            Self::Expired => "expired",
            Self::WrongKind => "wrong_kind",
            Self::KycRequired => "kyc_required",
            Self::OtherMarket => "other_market",
            Self::NoIndex => "no_index",
            Self::PriceOutOfBounds => "price_out_of_bounds",
            Self::OpenWork => "open_work",
            Self::HourlyLimit => "hourly_limit",
            Self::CancelRatio => "cancel_ratio",
            Self::DailyLimit => "daily_limit",
            Self::ScheduleLimit => "schedule_limit",
            Self::TargetReached => "target_reached",
            Self::InvalidStrategy => "invalid_strategy",
            Self::BelowMinimumLot => "below_minimum_lot",
            Self::NoSupplyProfile => "no_supply_profile",
            Self::Busy => "busy",
        }
    }
}

/// What the engine does with one mandate and one opportunity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MandateDecision {
    /// Place this order now.
    Execute {
        quantity: Decimal,
        price: Decimal,
    },
    /// The order is at or above the last-look size: ask the user.
    LastLook {
        quantity: Decimal,
        price: Decimal,
    },
    Skip(SkipReason),
}

/// Cumulative allocation through this UTC date. An expiry exactly at midnight
/// does not create an extra day. Round down only after calculating the fraction.
pub(super) fn allocation(
    plan: &mandates::Accumulation,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Decimal {
    if now < start || end <= start {
        return Decimal::ZERO;
    }
    let days = ((end - Duration::nanoseconds(1)).date_naive() - start.date_naive()).num_days() + 1;
    let elapsed = ((now.date_naive() - start.date_naive()).num_days() + 1).min(days);
    let weight = |d: i64| {
        if plan.accelerating {
            Decimal::from(d) * Decimal::from(d)
        } else {
            Decimal::from(d)
        }
    };
    (plan.target_mt * weight(elapsed) / weight(days))
        .round_dp_with_strategy(QUANTITY_SCALE, RoundingStrategy::ToZero)
}

/// The deterministic decision of the mandate engine. Every bound is checked
/// in this order: switches and pause, mandate state and kind, KYC, market,
/// price, open work, the hourly and cancel-ratio circuit breakers, then the
/// size (the opportunity, the largest order and the rest of the daily limit,
/// at least the minimum lot) and the last-look size.
pub fn decide_mandate(
    role: DeskRole,
    mandate: &StoredMandate,
    opportunity: &Opportunity,
    usage: &MandateUsage,
    limits: &EffectiveLimits,
    gates: &EngineGates,
    now: DateTime<Utc>,
) -> MandateDecision {
    use MandateDecision::Skip;
    if !gates.proactive_enabled {
        return Skip(SkipReason::ProactiveOff);
    }
    if gates.paused {
        return Skip(SkipReason::Paused);
    }
    match mandate.status() {
        MandateStatus::Active => {}
        MandateStatus::Expired => return Skip(SkipReason::Expired),
        _ => return Skip(SkipReason::NotActive),
    }
    if mandate.expires_at <= now {
        return Skip(SkipReason::Expired);
    }
    if mandate.kind != mandates::kind_for_role(role) {
        return Skip(SkipReason::WrongKind);
    }
    if gates.kyc_gate_enabled && !gates.kyc_approved {
        return Skip(SkipReason::KycRequired);
    }
    let same_market = mandate.market_product() == opportunity.market_product
        && mandate.delivery_point() == opportunity.delivery_point;
    if !same_market {
        return Skip(SkipReason::OtherMarket);
    }
    if let Err(reason) = check_price(mandate, opportunity) {
        return Skip(reason);
    }
    if usage.open_work {
        return Skip(SkipReason::OpenWork);
    }
    if usage.orders_last_hour >= limits.max_mandate_orders_per_hour {
        return Skip(SkipReason::HourlyLimit);
    }
    if cancel_ratio_tripped(usage, limits.max_cancel_ratio) {
        return Skip(SkipReason::CancelRatio);
    }
    let Some(remaining) = mandate
        .max_daily_qty
        .checked_sub(usage.reserved_today_mt)
        .filter(|remaining| *remaining > Decimal::ZERO)
    else {
        return Skip(SkipReason::DailyLimit);
    };
    let available = match mandates::accumulation(&mandate.rules) {
        Ok(None) => opportunity.quantity,
        Ok(Some(plan))
            if role == DeskRole::Buyer && opportunity.availability_window == MANDATE_WINDOW =>
        {
            if usage.committed_mt >= plan.target_mt {
                return Skip(SkipReason::TargetReached);
            }
            let released = allocation(&plan, mandate.created_at, mandate.expires_at, now);
            if released <= usage.committed_mt {
                return Skip(SkipReason::ScheduleLimit);
            }
            let Some(participation) = opportunity
                .quantity
                .checked_mul(plan.participation_pct)
                .and_then(|x| x.checked_div(Decimal::from(100)))
            else {
                return Skip(SkipReason::InvalidStrategy);
            };
            participation.min(released - usage.committed_mt)
        }
        _ => return Skip(SkipReason::InvalidStrategy),
    };
    let quantity = available
        .min(mandate.max_order_qty)
        .min(remaining)
        .round_dp_with_strategy(QUANTITY_SCALE, RoundingStrategy::ToZero);
    if quantity <= Decimal::ZERO || quantity < opportunity.minimum_lot {
        return Skip(SkipReason::BelowMinimumLot);
    }
    let price = opportunity.price;
    match mandate.last_look_threshold {
        Some(threshold) if quantity >= threshold => MandateDecision::LastLook { quantity, price },
        _ => MandateDecision::Execute { quantity, price },
    }
}

/// A buyer pays at most its cap, and at most the index plus its spread when
/// it set one. A supplier sells at no less than the index plus its spread.
/// A bound that needs the index and has none is not met.
fn check_price(mandate: &StoredMandate, opportunity: &Opportunity) -> Result<(), SkipReason> {
    // Both order prices and benchmarks are cent-scale. Their difference
    // fits exactly, while adding a 28-place signed spread to the index can
    // silently round the bound in favor of an otherwise ineligible order.
    let market_spread = || -> Result<Decimal, SkipReason> {
        let index = opportunity.index_price.ok_or(SkipReason::NoIndex)?;
        opportunity
            .price
            .checked_sub(index)
            .ok_or(SkipReason::PriceOutOfBounds)
    };
    match mandate.kind {
        MandateKind::BuyerMandate => {
            let cap = mandate.max_price.ok_or(SkipReason::PriceOutOfBounds)?;
            if opportunity.price > cap {
                return Err(SkipReason::PriceOutOfBounds);
            }
            if let Some(spread) = mandate.spread_over_index
                && market_spread()? > spread
            {
                return Err(SkipReason::PriceOutOfBounds);
            }
        }
        MandateKind::SupplierQuoteRule => {
            let spread = mandate
                .spread_over_index
                .ok_or(SkipReason::PriceOutOfBounds)?;
            if market_spread()? < spread {
                return Err(SkipReason::PriceOutOfBounds);
            }
        }
    }
    Ok(())
}

/// Compare the cancellation fraction at the exact scale of the control.
/// Decimal multiplication can round an allowance just below a whole order
/// up to that order. Long division retains the remainder for a strict test.
pub fn cancel_ratio_tripped(usage: &MandateUsage, max_ratio: Decimal) -> bool {
    if usage.orders_last_day <= 0 {
        return false;
    }
    let orders = i128::from(usage.orders_last_day);
    let cancelled = i128::from(usage.cancelled_last_day);
    if !(0..=orders).contains(&cancelled) {
        return true;
    }
    // The quotient is at most 10^28 and the dividend at most 10 * i64::MAX.
    let mut units = cancelled / orders;
    let mut remainder = cancelled % orders;
    for _ in 0..max_ratio.scale() {
        remainder *= 10;
        units = units * 10 + remainder / orders;
        remainder %= orders;
    }
    let limit = max_ratio.mantissa();
    units > limit || (units == limit && remainder != 0)
}

/// What one engine pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EngineReport {
    pub evaluated: usize,
    pub executed: usize,
    pub last_look: usize,
    pub skipped: usize,
    pub failed: usize,
    /// The last failed action's fixed error class and HTTP status.
    pub last_failure: Option<(&'static str, u16)>,
}

// A failed action can include details from the order command. Keep only
// fixed labels, including for unknown codes, in both the log and the report.
fn action_failure(error: &ApiError) -> (&'static str, u16) {
    let class = match error.kind {
        ApiErrorKind::Database => "database",
        ApiErrorKind::Unexpected => "internal",
        ApiErrorKind::Expected => match error.detail.get("code").and_then(Value::as_str) {
            Some("DESK_CONFIRM_BUSY") => "confirm_busy",
            Some("PROPOSAL_BUSY") => "proposal_busy",
            Some("ORDER_UNAVAILABLE") => "order_unavailable",
            Some("ORDER_REFUSED") => "order_refused",
            Some("PROPOSAL_ORDER_MISMATCH") => "order_mismatch",
            Some("DESK_AUDIT_UNAVAILABLE") => "audit_unavailable",
            // Read admission returns an unstructured 503 with Retry-After.
            None if error.status == StatusCode::SERVICE_UNAVAILABLE
                && error.retry_after.is_some() =>
            {
                "admission_busy"
            }
            _ if error.status.is_client_error() => "refused",
            _ => "other",
        },
    };
    (class, error.status.as_u16())
}

/// The result of the first step for one mandate.
enum Reserved {
    Skipped(SkipReason),
    /// A last-look card is stored; this is its feed event.
    LastLook {
        event: Value,
    },
    /// A pending proposal is stored for the order.
    Execute {
        proposal_id: Uuid,
        issued_at: DateTime<Utc>,
    },
}

/// One pass of the mandate engine; see [`run_mandates_until`].
pub async fn run_mandates(app: &AppState, now: DateTime<Utc>) -> Result<EngineReport, ApiError> {
    run_mandates_until(app, now, &PassStop::never()).await
}

/// One pass of the mandate engine. It first settles the automatic
/// reservations whose order outcome is not recorded, then evaluates at most
/// [`MAX_MANDATES_PER_PASS`] active mandates, continuing after the last
/// mandate that the previous pass evaluated. A market that cannot be read, or
/// a mandate whose order fails, does not stop the others. A stop request is
/// checked before each mandate.
pub async fn run_mandates_until(
    app: &AppState,
    now: DateTime<Utc>,
    stop: &PassStop,
) -> Result<EngineReport, ApiError> {
    let mut report = EngineReport::default();
    let desk = &app.config.phase2.desk;
    if !(desk.enabled && desk.proactive_enabled) {
        return Ok(report);
    }
    reconcile_reservations(app, stop).await?;
    let start = app.desk_scans.position(ScanLane::Mandates);
    let mandates = wrapped_page(start, MAX_MANDATES_PER_PASS, |after, through, limit| {
        crate::run_admitted(app, move |conn| {
            Box::pin(async move { mandates::active_mandates(conn, after, through, limit).await })
        })
    })
    .await?;
    let mut markets: HashMap<(String, String), Option<MarketSnapshot>> = HashMap::new();
    for (actor, mandate) in mandates {
        if stop.requested(app) {
            break;
        }
        report.evaluated += 1;
        app.desk_scans
            .advance(ScanLane::Mandates, mandate.scan_cursor());
        let key = (
            mandate.market_product().to_owned(),
            mandate.delivery_point().to_owned(),
        );
        if !markets.contains_key(&key) {
            let snapshot = read_market(app, &key.0, &key.1, now).await.ok();
            markets.insert(key.clone(), snapshot);
        }
        let opportunity = markets
            .get(&key)
            .and_then(Option::as_ref)
            .and_then(|snapshot| snapshot.opportunity(mandate.kind));
        let Some(opportunity) = opportunity else {
            report.skipped += 1;
            continue;
        };
        match act_on_mandate(app, actor, &mandate, opportunity, now).await {
            Ok(Reserved::Skipped(reason)) => {
                report.skipped += 1;
                tracing::debug!(reason = reason.as_str(), "desk mandate held");
            }
            Ok(Reserved::LastLook { .. }) => report.last_look += 1,
            Ok(Reserved::Execute { .. }) => report.executed += 1,
            Err(error) => {
                let (error_class, status) = action_failure(&error);
                report.failed += 1;
                report.last_failure = Some((error_class, status));
                tracing::warn!(error_class, status, "desk mandate action failed");
            }
        }
    }
    Ok(report)
}

/// Settle the automatic reservations whose order outcome is not recorded,
/// before the pass creates new work. Advance for every attempted check,
/// including locked rows, open reservations and mismatches. With a stable
/// queue and a running process each row gets a turn. Reservations stay
/// counted until settled ([`read_usage`]).
async fn reconcile_reservations(app: &AppState, stop: &PassStop) -> Result<(), ApiError> {
    let lane = ScanLane::Reservations;
    let after = app.desk_scans.position(lane);
    let unresolved = crate::run_admitted(app, move |conn| {
        Box::pin(
            async move { confirm::reservation_page(conn, after, MAX_RECONCILED_PER_PASS).await },
        )
    })
    .await?;
    for (cursor, reservation) in unresolved {
        if stop.requested(app) {
            break;
        }
        app.desk_scans.advance(lane, cursor);
        match confirm::reconcile_reservation(app, reservation).await {
            Ok(Reconciled::Executed(executed)) => {
                announce_execution(app, reservation.actor, reservation.proposal_id, executed);
            }
            Ok(Reconciled::Withdrawn | Reconciled::Open) => {}
            Err(error) => {
                tracing::warn!(
                    status = error.status.as_u16(),
                    "desk mandate reconciliation failed"
                );
            }
        }
    }
    Ok(())
}

/// Show a placed mandate order on the owner's live feed and push it.
fn announce_execution(
    app: &AppState,
    actor: DeskActor,
    proposal_id: Uuid,
    executed: MandateExecuted,
) {
    let scope = FeedScope::of(&actor);
    let event_id = executed.event["id"].as_str().unwrap_or_default().to_owned();
    app.desk_feed.publish(
        scope,
        FeedMessage::ExecutionReceipt {
            event: executed.event,
        },
    );
    app.desk_feed.publish(
        scope,
        FeedMessage::ProposalUpdated {
            proposal: executed.proposal,
        },
    );
    push::dispatch(
        app,
        actor,
        PushNotice {
            title: "Order placed by your mandate".to_owned(),
            body: "Open the Desk to see the receipt.".to_owned(),
            url: format!("/m/desk?event={event_id}"),
            tag: format!("desk-receipt-{proposal_id}"),
        },
    );
}

/// Both steps for one mandate, then the feed messages and the push.
async fn act_on_mandate(
    app: &AppState,
    actor: DeskActor,
    mandate: &StoredMandate,
    opportunity: Opportunity,
    now: DateTime<Utc>,
) -> Result<Reserved, ApiError> {
    if mandate.rules.get("accumulation").is_some() && !app.config.phase2.desk.accumulation_enabled {
        return Ok(Reserved::Skipped(SkipReason::ProactiveOff));
    }
    let mandate_id = mandate.id;
    let switches = (
        app.config.phase2.desk.proactive_enabled,
        app.config.kyc_execution_gate_enabled,
    );
    let reserved = crate::run_admitted(app, move |conn| {
        Box::pin(reserve_mandate_work(
            conn,
            actor,
            mandate_id,
            opportunity,
            switches,
            now,
        ))
    })
    .await?;
    match &reserved {
        Reserved::Skipped(_) => {}
        Reserved::LastLook { event } => {
            let event_id = event["id"].as_str().unwrap_or_default().to_owned();
            app.desk_feed.publish(
                FeedScope::of(&actor),
                FeedMessage::ProactiveCard {
                    event: event.clone(),
                },
            );
            push::dispatch(
                app,
                actor,
                PushNotice {
                    title: "Last-Look approval needed".to_owned(),
                    body: "A mandate order waits for your confirmation.".to_owned(),
                    url: format!("/m/desk?event={event_id}"),
                    tag: format!("desk-last-look-{mandate_id}"),
                },
            );
        }
        Reserved::Execute {
            proposal_id,
            issued_at,
        } => {
            let executed_via = match mandate.kind {
                MandateKind::BuyerMandate => ExecutedVia::BuyerMandate,
                MandateKind::SupplierQuoteRule => ExecutedVia::SupplierQuoteRule,
            };
            let execution = MandateExecution {
                actor,
                mandate_id,
                proposal_id: *proposal_id,
                issued_at: *issued_at,
                executed_via,
            };
            let executed = confirm::execute_mandate_proposal(app, execution).await?;
            announce_execution(app, actor, *proposal_id, executed);
        }
    }
    Ok(reserved)
}

/// Step 1 in one READ WRITE transaction: check the mandate again under its
/// locks and store the pending proposal (and, for a last look, its card).
async fn reserve_mandate_work(
    conn: &mut PgConnection,
    actor: DeskActor,
    mandate_id: Uuid,
    opportunity: Opportunity,
    (proactive_enabled, kyc_gate_enabled): (bool, bool),
    now: DateTime<Utc>,
) -> Result<Reserved, ApiError> {
    let database = |_| ApiError::database();
    let mut tx = conn.begin_with(BEGIN_READ_WRITE).await.map_err(database)?;
    let claimed: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1, hashtext($2::text))")
            .bind(MANDATE_RUN_SPACE)
            .bind(mandate_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(database)?;
    if !claimed {
        return Ok(Reserved::Skipped(SkipReason::Busy));
    }
    // The hourly order count and the daily order and cancel counts span all
    // of the user's mandates. One lock per user and organization, held from
    // the usage read to the commit of the new proposal, stops two workers on
    // different mandates from both taking the last slot.
    lock_user_reservations(&mut tx, &actor)
        .await
        .map_err(database)?;
    let Some(mandate) = mandates::lock_owned_mandate(&mut tx, &actor, mandate_id).await? else {
        return Ok(Reserved::Skipped(SkipReason::NotActive));
    };
    let paused = profile::pause_reason(&mut tx, actor.user_id, actor.organization_id)
        .await?
        .is_some();
    let kyc_approved: bool = sqlx::query_scalar(
        "SELECT coalesce(kyc_status = 'APPROVED' AND kyc_organization_id = $2, false) \
         FROM public.users WHERE id = $1",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(database)?;
    let limits = profile::effective_limits(&mut tx, actor.user_id, actor.organization_id).await?;
    let usage = read_usage(&mut tx, &actor, mandate_id, now).await?;
    let gates = EngineGates {
        proactive_enabled,
        paused,
        kyc_gate_enabled,
        kyc_approved,
    };
    let decision = decide_mandate(
        actor.role,
        &mandate,
        &opportunity,
        &usage,
        &limits,
        &gates,
        now,
    );
    let (quantity, price, last_look) = match decision {
        MandateDecision::Skip(reason) => {
            tx.commit().await.map_err(database)?;
            return Ok(Reserved::Skipped(reason));
        }
        MandateDecision::Execute { quantity, price } => (quantity, price, false),
        MandateDecision::LastLook { quantity, price } => (quantity, price, true),
    };
    let supply = match actor.role {
        DeskRole::Buyer => None,
        DeskRole::Supplier => match supply_profile_for(&mut tx, &actor, &mandate).await? {
            Some(chosen) => Some(chosen),
            None => {
                tx.commit().await.map_err(database)?;
                return Ok(Reserved::Skipped(SkipReason::NoSupplyProfile));
            }
        },
    };
    let thread_id = feed::ensure_feed_thread(&mut tx, &actor).await?;
    let terms = ProposalTerms {
        kind: ProposalKind::SingleOrder,
        user_id: actor.user_id,
        organization_id: actor.organization_id,
        side: actor.role.proposal_side(),
        market_product: opportunity.market_product.clone(),
        delivery_point: opportunity.delivery_point.clone(),
        availability_window: opportunity.availability_window.clone(),
        quantity_mt: quantity,
        limit_price_usd: price,
        expires_at: Some((now + Duration::minutes(MANDATE_ORDER_MINUTES)).trunc_subsecs(0)),
        ladder_group_id: None,
        ladder_row_index: None,
        compliance_snapshot: supply.as_ref().map(|(_, snapshot)| snapshot.clone()),
    };
    let digest = terms.digest()?;
    let proposal_id = Uuid::new_v4();
    let source = mandate_source_text(&mandate, &terms, last_look);
    sqlx::query(
        "INSERT INTO public.desk_proposals (id, thread_id, user_id, organization_id, kind, side, \
         market_product, delivery_point, availability_window, quantity_mt, limit_price_usd, \
         expires_at, compliance_profile_id, compliance_snapshot, terms_digest, source_text, \
         status, executed_by_mandate_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, \
         'pending', $17)",
    )
    .bind(proposal_id)
    .bind(thread_id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(terms.kind.as_str())
    .bind(terms.side.as_str())
    .bind(&terms.market_product)
    .bind(&terms.delivery_point)
    .bind(&terms.availability_window)
    .bind(terms.quantity_mt)
    .bind(terms.limit_price_usd)
    .bind(terms.expires_at)
    .bind(supply.as_ref().map(|(profile_id, _)| *profile_id))
    .bind(&terms.compliance_snapshot)
    .bind(&digest)
    .bind(&source)
    .bind(mandate_id)
    .execute(&mut *tx)
    .await
    .map_err(database)?;
    if !last_look {
        tx.commit().await.map_err(database)?;
        return Ok(Reserved::Execute {
            proposal_id,
            issued_at: mandate.updated_at,
        });
    }
    let stored = owned_proposal(&mut tx, &actor, proposal_id)
        .await?
        .ok_or_else(ApiError::internal)?;
    let market = MarketCheck {
        executable_market: true,
        accepts_orders: true,
    };
    let summary = format!(
        "{} {} t at {} USD/t in {} at {} reaches the last-look size of {}. Confirm or discard it.",
        terms.side.as_str(),
        amounts::plain_text(quantity),
        amounts::money_text(price),
        terms.market_product,
        terms.delivery_point,
        mandate.label,
    );
    let card = DeskArtifact::ProactiveOpportunity {
        morning_brief: None,
        annual_availability: None,
        port_savings: None,
        physical_offer_alert: None,
        price_alert: None,
        artifact_id: Uuid::new_v4(),
        trigger_kind: "mandate_last_look".to_owned(),
        headline: "Last-Look approval needed".to_owned(),
        summary: summary.clone(),
        recommended_proposal_id: Some(proposal_id),
        savings_usd_per_mt: None,
        provenance: Provenance::Live,
    };
    let artifacts = [card, stored.order_artifact(market)];
    let event = feed::append_feed_event(
        &mut tx,
        &actor,
        FeedEventKind::ProactiveCard,
        &summary,
        &artifacts,
    )
    .await?;
    // The card's event marks the proposal as a last look: only the user's
    // confirm places its order, so reconciliation never settles it.
    let event_id: Uuid = event["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(ApiError::internal)?;
    sqlx::query("UPDATE public.desk_proposals SET event_id = $2 WHERE id = $1")
        .bind(proposal_id)
        .bind(event_id)
        .execute(&mut *tx)
        .await
        .map_err(database)?;
    let evidence = AuditEvent {
        kind: AuditKind::MandateLastLook,
        mode: ActorMode::Mandate,
        user_id: Some(actor.user_id),
        organization_id: Some(actor.organization_id),
        thread_id: Some(thread_id),
        payload: json!({
            "mandate_id": mandate_id,
            "proposal_id": proposal_id,
            "terms_digest": digest,
            "quantity_mt": amounts::plain_text(quantity),
            "limit_price_usd": amounts::money_text(price),
        }),
    };
    audit::append(&mut tx, evidence)
        .await
        .map_err(|_| audit_unavailable())?;
    tx.commit().await.map_err(database)?;
    Ok(Reserved::LastLook { event })
}

/// Take the reservation lock of the actor's user and organization until the
/// caller's transaction ends.
pub(super) async fn lock_user_reservations(
    conn: &mut PgConnection,
    actor: &DeskActor,
) -> Result<(), sqlx::Error> {
    sqlx::query(USER_ORGANIZATION_LOCK)
        .bind(MANDATE_RESERVE_SPACE)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// The mandate's use of its limits, read under the mandate's row lock and
/// the user's reservation lock.
///
/// An automatic reservation whose order outcome is not recorded
/// ([`UNRESOLVED_RESERVATION`]) counts as reserved quantity and open work
/// also past its expiry: its order may exist. It stops counting only when
/// reconciliation records the order or withdraws the proposal.
///
/// Use the UTC day of the order once placed. A last-look card can be
/// confirmed after midnight, and its order can commit before the proposal
/// update. Look up the owner's order under the proposal key in that gap.
/// This only accounts for exposure. It never attaches an order to a card.
pub async fn read_usage(
    conn: &mut PgConnection,
    actor: &DeskActor,
    mandate_id: Uuid,
    now: DateTime<Utc>,
) -> Result<MandateUsage, ApiError> {
    let database = |_| ApiError::database();
    let sql = format!(
        "WITH activity AS ( \
         SELECT p.executed_by_mandate_id = $3 AS this_mandate, p.quantity_mt, p.status, p.created_at, \
           (p.status = 'pending' AND (p.expires_at IS NULL OR p.expires_at > $4::timestamptz) \
             OR {UNRESOLVED_RESERVATION}) AS held, \
           coalesce(o.created_at, k.created_at) AS placed_at, \
           coalesce(o.status, k.status) AS order_status \
         FROM public.desk_proposals p \
         LEFT JOIN public.orderbook_orders o ON o.id = p.order_id \
           AND o.organization_id = p.organization_id AND o.owner_user_id = p.user_id \
         LEFT JOIN public.orderbook_orders k ON p.order_id IS NULL AND p.status = 'pending' \
           AND p.executed_by_mandate_id = $3 AND k.idempotency_operation = 'order.create' \
           AND k.idempotency_key = 'desk-proposal-' || p.id::text \
           AND k.organization_id = p.organization_id AND k.owner_user_id = p.user_id \
           AND k.created_by_actor_user_id = p.user_id \
         WHERE p.user_id = $1 AND p.organization_id = $2 AND p.executed_by_mandate_id IS NOT NULL \
        ) SELECT coalesce(sum(quantity_mt) FILTER (WHERE this_mandate \
           AND (held OR status IN ('auto_executed', 'confirmed') OR placed_at IS NOT NULL) \
           AND coalesce(placed_at, created_at) >= date_trunc('day', $4 AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' \
           ), 0)::text AS reserved_today, \
         coalesce(sum(quantity_mt) FILTER (WHERE this_mandate AND (held OR status IN ('auto_executed','confirmed') OR placed_at IS NOT NULL)), 0)::text AS committed, \
         count(*) FILTER (WHERE created_at > $4 - interval '1 hour') AS last_hour, \
         count(*) FILTER (WHERE this_mandate AND (held OR order_status IN ('OPEN', 'PARTIALLY_FILLED'))) > 0 AS open_work, \
         count(*) FILTER (WHERE status = 'auto_executed' AND placed_at > $4 - interval '24 hours') AS day_orders, \
         count(*) FILTER (WHERE status = 'auto_executed' AND placed_at > $4 - interval '24 hours' \
           AND order_status = 'CANCELLED') AS day_cancelled \
         FROM activity"
    );
    let usage = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(mandate_id)
        .bind(now)
        .fetch_one(&mut *conn)
        .await
        .map_err(database)?;
    let reserved_today: String = usage.try_get("reserved_today").map_err(database)?;
    let committed: String = usage.try_get("committed").map_err(database)?;
    Ok(MandateUsage {
        committed_mt: amounts::parse_exact(&committed).ok_or_else(ApiError::internal)?,
        reserved_today_mt: amounts::parse_exact(&reserved_today).ok_or_else(ApiError::internal)?,
        orders_last_hour: usage.try_get("last_hour").map_err(database)?,
        orders_last_day: usage.try_get("day_orders").map_err(database)?,
        cancelled_last_day: usage.try_get("day_cancelled").map_err(database)?,
        open_work: usage.try_get("open_work").map_err(database)?,
    })
}

/// The supply profile that a quote rule's ASK copies: the newest active
/// profile of the product whose default point is the rule's point, else the
/// newest one without a default point.
async fn supply_profile_for(
    conn: &mut PgConnection,
    actor: &DeskActor,
    mandate: &StoredMandate,
) -> Result<Option<(Uuid, Value)>, ApiError> {
    let profiles = profile::list_supply_profiles(conn, actor).await?;
    let of_product = || {
        profiles
            .iter()
            .filter(|profile| profile.market_product == mandate.market_product())
    };
    let chosen = of_product()
        .find(|profile| profile.default_delivery_point.as_deref() == Some(mandate.delivery_point()))
        .or_else(|| of_product().find(|profile| profile.default_delivery_point.is_none()));
    Ok(chosen.map(|profile| (profile.id, profile.compliance_snapshot())))
}

/// The source text of a mandate proposal: who asked for it and its terms.
fn mandate_source_text(mandate: &StoredMandate, terms: &ProposalTerms, last_look: bool) -> String {
    let action = if last_look {
        "asks for your last look on"
    } else {
        "places"
    };
    format!(
        "Mandate {} {} {} {} t at {} USD/t in {} at {}.",
        mandate.label,
        action,
        terms.side.as_str(),
        amounts::plain_text(terms.quantity_mt),
        amounts::money_text(terms.limit_price_usd),
        terms.market_product,
        terms.delivery_point,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mandate_failures_distinguish_busy_and_order_errors_without_exposing_details() {
        use crate::desk::refusal;

        let unavailable = |code| refusal(StatusCode::SERVICE_UNAVAILABLE, code, "private detail");
        for (error, expected) in [
            (crate::busy(), "admission_busy"),
            (unavailable("DESK_CONFIRM_BUSY"), "confirm_busy"),
            (unavailable("PROPOSAL_BUSY"), "proposal_busy"),
            (unavailable("ORDER_UNAVAILABLE"), "order_unavailable"),
            (audit_unavailable(), "audit_unavailable"),
            (unavailable("unrecognised external code"), "other"),
        ] {
            assert_eq!(action_failure(&error), (expected, 503));
        }
        let mut refused = refusal(StatusCode::UNPROCESSABLE_ENTITY, "ORDER_REFUSED", "private");
        refused.detail["order_error"] = json!({"code": "private code", "message": "private text"});
        assert_eq!(action_failure(&refused), ("order_refused", 422));
        assert_eq!(action_failure(&ApiError::database()), ("database", 500));
        assert_eq!(action_failure(&ApiError::internal()), ("internal", 500));
    }

    fn actor(role: DeskRole) -> DeskActor {
        DeskActor {
            user_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
            role,
        }
    }

    fn terms(side: Side) -> ProposalTerms {
        ProposalTerms {
            kind: ProposalKind::SingleOrder,
            user_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
            side,
            market_product: "B100".to_owned(),
            delivery_point: "Singapore".to_owned(),
            availability_window: "SPOT".to_owned(),
            quantity_mt: Decimal::new(2505, 1),
            limit_price_usd: Decimal::new(90525, 2),
            expires_at: None,
            ladder_group_id: None,
            ladder_row_index: None,
            compliance_snapshot: None,
        }
    }

    #[test]
    fn digest_is_stable_and_binds_every_term() {
        let base = terms(Side::Bid);
        let digest = base.digest().unwrap();
        assert_eq!(digest.len(), 64);
        let same_value = ProposalTerms {
            quantity_mt: Decimal::new(25050, 2),
            ..base.clone()
        };
        assert_eq!(same_value.digest().unwrap(), digest);
        let other_price = ProposalTerms {
            limit_price_usd: Decimal::new(90526, 2),
            ..base.clone()
        };
        assert_ne!(other_price.digest().unwrap(), digest);
        let with_snapshot = ProposalTerms {
            compliance_snapshot: Some(json!({"feedstock": "Biogas"})),
            ..base.clone()
        };
        assert_ne!(with_snapshot.digest().unwrap(), digest);
        assert_eq!(base.total_value(), Some(Decimal::new(226_765_125, 3)));
    }

    #[test]
    fn the_gate_allows_only_the_owner_on_the_side_of_the_role() {
        let buyer = actor(DeskRole::Buyer);
        let supplier = actor(DeskRole::Supplier);
        let bid = terms(Side::Bid);
        assert_eq!(
            check_execution(&buyer, &bid, ExecutionPath::HumanConfirm),
            Ok(())
        );
        assert_eq!(
            check_execution(&supplier, &bid, ExecutionPath::HumanConfirm),
            Err(GateRefusal::WrongSide)
        );
        assert_eq!(
            check_execution(&buyer, &bid, ExecutionPath::Mandate),
            Ok(())
        );
        let ask = terms(Side::Ask);
        assert_eq!(
            check_execution(&supplier, &ask, ExecutionPath::HumanConfirm),
            Err(GateRefusal::MissingComplianceSnapshot)
        );
        let other_user = DeskActor {
            user_id: Uuid::from_u128(9),
            ..buyer
        };
        assert_eq!(
            check_execution(&other_user, &bid, ExecutionPath::HumanConfirm),
            Err(GateRefusal::NotOwner)
        );
    }

    fn mandate(kind: MandateKind) -> StoredMandate {
        let now = Utc::now();
        StoredMandate {
            id: Uuid::from_u128(5),
            user_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
            kind,
            label: "Test".to_owned(),
            rules: json!({"market_product": "B100", "delivery_point": "Singapore"}),
            max_order_qty: Decimal::new(500, 0),
            max_daily_qty: Decimal::new(800, 0),
            max_price: (kind == MandateKind::BuyerMandate).then_some(Decimal::new(910, 0)),
            spread_over_index: (kind == MandateKind::SupplierQuoteRule)
                .then_some(Decimal::new(-250, 2)),
            last_look_threshold: None,
            expires_at: now + Duration::days(1),
            stored_status: MandateStatus::Active,
            past_expiry: false,
            terms_digest: String::new(),
            created_at: now,
            updated_at: now,
        }
    }

    fn opportunity(price: Decimal, quantity: Decimal) -> Opportunity {
        Opportunity {
            market_product: "B100".to_owned(),
            delivery_point: "Singapore".to_owned(),
            availability_window: "SPOT".to_owned(),
            price,
            quantity,
            index_price: Some(Decimal::new(900, 0)),
            minimum_lot: Decimal::new(200, 0),
        }
    }

    fn open_gates() -> EngineGates {
        EngineGates {
            proactive_enabled: true,
            paused: false,
            kyc_gate_enabled: true,
            kyc_approved: true,
        }
    }

    #[test]
    fn scheduled_quantities_respect_liquidity_lots_and_lifetime_usage() {
        let mut buyer = mandate(MandateKind::BuyerMandate);
        let start = "2027-01-01T15:00:00Z".parse::<DateTime<Utc>>().unwrap();
        buyer.created_at = start;
        buyer.expires_at = "2027-01-05T00:00:00Z".parse().unwrap();
        buyer.rules["accumulation"] =
            json!({"target_mt":"4000","participation_pct":"20","pacing":"accelerating"});
        let price = Decimal::from(900);
        let decide = |quantity, used, day| {
            let usage = MandateUsage {
                committed_mt: Decimal::from(used),
                ..Default::default()
            };
            decide_mandate(
                DeskRole::Buyer,
                &buyer,
                &opportunity(price, quantity),
                &usage,
                &EffectiveLimits::default(),
                &open_gates(),
                start + Duration::days(day),
            )
        };
        let ask = Decimal::from(5000);
        assert_eq!(
            decide(ask, 0, 0),
            MandateDecision::Execute {
                quantity: Decimal::from(250),
                price
            }
        );
        assert_eq!(
            decide(ask, 250, 0),
            MandateDecision::Skip(SkipReason::ScheduleLimit)
        );
        assert_eq!(
            decide(Decimal::new(111111, 2), 250, 1),
            MandateDecision::Execute {
                quantity: Decimal::new(22222, 2),
                price
            }
        );
        assert_eq!(
            decide(Decimal::from(999), 250, 1),
            MandateDecision::Skip(SkipReason::BelowMinimumLot)
        );
        assert_eq!(
            decide(ask, 3775, 3),
            MandateDecision::Execute {
                quantity: Decimal::from(225),
                price
            }
        );
        assert_eq!(
            decide(ask, 4000, 3),
            MandateDecision::Skip(SkipReason::TargetReached)
        );
        assert_eq!(
            decide(ask, 0, 4),
            MandateDecision::Skip(SkipReason::Expired)
        );
    }

    #[test]
    fn pacing_is_monotone_bounded_and_releases_the_last_hundredth() {
        let start = "2028-02-27T23:00:00Z".parse::<DateTime<Utc>>().unwrap();
        for days in [1, 2, 3, 7, 30, 366] {
            let end = start + Duration::days(days) - Duration::hours(23);
            for accelerating in [false, true] {
                let plan = mandates::Accumulation {
                    target_mt: Decimal::new(500001, 2),
                    participation_pct: Decimal::ONE,
                    accelerating,
                };
                let mut prev = Decimal::ZERO;
                for i in 0..days {
                    let amount = allocation(&plan, start, end, start + Duration::days(i));
                    assert!(amount >= prev && amount <= plan.target_mt);
                    assert!(amount.scale() <= 2);
                    prev = amount;
                }
                assert_eq!(prev, plan.target_mt);
            }
        }
    }

    #[test]
    fn the_engine_sizes_a_buyer_order_inside_every_bound() {
        let buyer = mandate(MandateKind::BuyerMandate);
        let limits = EffectiveLimits::default();
        let usage = MandateUsage::default();
        let decide = |opportunity: &Opportunity, usage: &MandateUsage, gates: &EngineGates| {
            decide_mandate(
                DeskRole::Buyer,
                &buyer,
                opportunity,
                usage,
                &limits,
                gates,
                Utc::now(),
            )
        };
        let offer = opportunity(Decimal::new(90525, 2), Decimal::new(12_345, 1));
        assert_eq!(
            decide(&offer, &usage, &open_gates()),
            MandateDecision::Execute {
                quantity: Decimal::new(500, 0),
                price: Decimal::new(90525, 2)
            }
        );
        let used = MandateUsage {
            reserved_today_mt: Decimal::new(5005, 1),
            ..usage
        };
        // 800 - 500.5 leaves 299.5 of the daily limit.
        assert_eq!(
            decide(&offer, &used, &open_gates()),
            MandateDecision::Execute {
                quantity: Decimal::new(2995, 1),
                price: Decimal::new(90525, 2)
            }
        );
        let dear = opportunity(Decimal::new(91001, 2), Decimal::new(300, 0));
        assert_eq!(
            decide(&dear, &usage, &open_gates()),
            MandateDecision::Skip(SkipReason::PriceOutOfBounds)
        );
        let small = opportunity(Decimal::new(900, 0), Decimal::new(19999, 2));
        assert_eq!(
            decide(&small, &usage, &open_gates()),
            MandateDecision::Skip(SkipReason::BelowMinimumLot)
        );
        let no_kyc = EngineGates {
            kyc_approved: false,
            ..open_gates()
        };
        assert_eq!(
            decide(&offer, &usage, &no_kyc),
            MandateDecision::Skip(SkipReason::KycRequired)
        );
        let paused = EngineGates {
            paused: true,
            ..open_gates()
        };
        assert_eq!(
            decide(&offer, &usage, &paused),
            MandateDecision::Skip(SkipReason::Paused)
        );
        let full = MandateUsage {
            reserved_today_mt: Decimal::new(800, 0),
            ..usage
        };
        assert_eq!(
            decide(&offer, &full, &open_gates()),
            MandateDecision::Skip(SkipReason::DailyLimit)
        );
        let looked = StoredMandate {
            last_look_threshold: Some(Decimal::new(500, 0)),
            ..buyer.clone()
        };
        assert_eq!(
            decide_mandate(
                DeskRole::Buyer,
                &looked,
                &offer,
                &usage,
                &limits,
                &open_gates(),
                Utc::now()
            ),
            MandateDecision::LastLook {
                quantity: Decimal::new(500, 0),
                price: Decimal::new(90525, 2)
            }
        );
        assert_eq!(
            decide_mandate(
                DeskRole::Supplier,
                &buyer,
                &offer,
                &usage,
                &limits,
                &open_gates(),
                Utc::now()
            ),
            MandateDecision::Skip(SkipReason::WrongKind)
        );
    }

    #[test]
    fn signed_spread_limits_keep_the_last_decimal_at_the_execution_boundary() {
        let unit = Decimal::new(1, 28);
        for cents in [-1, 0, 1] {
            let quote = opportunity(Decimal::new(90_000 + cents, 2), Decimal::new(300, 0));
            let actual = Decimal::new(cents, 2);
            for kind in [MandateKind::BuyerMandate, MandateKind::SupplierQuoteRule] {
                let mut rule = mandate(kind);
                // A buyer accepts a lower spread, a supplier a higher one.
                let tolerance = match kind {
                    MandateKind::BuyerMandate => unit,
                    MandateKind::SupplierQuoteRule => -unit,
                };
                rule.spread_over_index = Some(actual - tolerance);
                assert_eq!(
                    check_price(&rule, &quote),
                    Err(SkipReason::PriceOutOfBounds)
                );
                rule.spread_over_index = Some(actual);
                assert_eq!(check_price(&rule, &quote), Ok(()));
                rule.spread_over_index = Some(actual + tolerance);
                assert_eq!(check_price(&rule, &quote), Ok(()));
            }
        }
    }

    #[test]
    fn a_quote_rule_sells_at_the_index_plus_spread_and_the_breakers_trip() {
        let rule = mandate(MandateKind::SupplierQuoteRule);
        let limits = EffectiveLimits::default();
        let usage = MandateUsage::default();
        // The floor is 900 - 2.50 = 897.50.
        let bid = opportunity(Decimal::new(89750, 2), Decimal::new(300, 0));
        let decide = |opportunity: &Opportunity, usage: &MandateUsage| {
            decide_mandate(
                DeskRole::Supplier,
                &rule,
                opportunity,
                usage,
                &limits,
                &open_gates(),
                Utc::now(),
            )
        };
        assert_eq!(
            decide(&bid, &usage),
            MandateDecision::Execute {
                quantity: Decimal::new(300, 0),
                price: Decimal::new(89750, 2)
            }
        );
        let low = opportunity(Decimal::new(89749, 2), Decimal::new(300, 0));
        assert_eq!(
            decide(&low, &usage),
            MandateDecision::Skip(SkipReason::PriceOutOfBounds)
        );
        let no_index = Opportunity {
            index_price: None,
            ..bid.clone()
        };
        assert_eq!(
            decide(&no_index, &usage),
            MandateDecision::Skip(SkipReason::NoIndex)
        );
        let busy_hour = MandateUsage {
            orders_last_hour: 10,
            ..usage
        };
        assert_eq!(
            decide(&bid, &busy_hour),
            MandateDecision::Skip(SkipReason::HourlyLimit)
        );
        let cancelling = MandateUsage {
            orders_last_day: 4,
            cancelled_last_day: 3,
            ..usage
        };
        assert_eq!(
            decide(&bid, &cancelling),
            MandateDecision::Skip(SkipReason::CancelRatio)
        );
        // Exactly half cancelled does not pass the 0.50 limit.
        let half = MandateUsage {
            orders_last_day: 4,
            cancelled_last_day: 2,
            ..usage
        };
        assert!(!cancel_ratio_tripped(&half, Decimal::new(50, 2)));
        let open = MandateUsage {
            open_work: true,
            ..usage
        };
        assert_eq!(
            decide(&bid, &open),
            MandateDecision::Skip(SkipReason::OpenWork)
        );
    }
}
