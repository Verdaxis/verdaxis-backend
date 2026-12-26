//! The proactive reactor: a background worker that watches the market, runs
//! the users' triggers and active mandates, and writes the morning briefs.
//!
//! It runs only while the desk is mounted and `DESK_V2_PROACTIVE_ENABLED` is
//! true (`serve` starts it and stops it at shutdown). It wakes:
//!
//! * when the stream hub reports a price or order book change, after a short
//!   pause so a burst of changes gives one pass ([`MARKET_DEBOUNCE`]);
//! * every [`TICK`], for the scheduled work (morning briefs and matched
//!   trades) and for a market pass that also runs without a stream hub.
//!
//! Every rule is deterministic: SQL and exact decimals decide when a card is
//! due, and no model call is made. A card is stored only when no pause
//! applies, the trigger's cooldown has passed (claimed atomically, so two
//! processes never both fire one trigger) and the user is under the daily
//! wake cap (`desk_controls.max_daily_proactive_wakes`, counted and taken
//! under one lock per user and organization). The card goes to the user's
//! feed and the live feed hub; during the user's quiet hours it is not
//! pushed.
//!
//! Each pass reads a bounded page of triggers and continues after the last
//! trigger that the previous pass evaluated (`proactive::scan`); market and
//! scheduled triggers keep separate positions. A stop is checked between
//! triggers, so a shutdown does not wait for the rest of a pass.
pub(crate) mod annual;

use std::collections::HashMap;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, Row};
use tokio::{sync::watch, task::JoinHandle, time::Instant};
use uuid::Uuid;

use super::push::{self, PushNotice};
use super::scan::{PassStop, ScanLane, wrapped_page};
use crate::{
    ApiError, AppState, MarketPolicy,
    compliance::scoring::DEFAULT_ETS_PRICE_EUR,
    desk::{
        DeskActor, DeskRole, USER_ORGANIZATION_LOCK, amounts,
        artifacts::{DeskArtifact, MorningBrief, MorningBriefMarket, PriceAlert, Provenance, Side},
        audit::{self, ActorMode, AuditEvent, AuditKind},
        audit_unavailable,
        feed::{self, FeedEventKind, FeedMessage, FeedScope},
        policy::{self, MarketSnapshot},
        profile,
        tools::{
            advisor::{self, Candidate, PricedOption},
            market::OfferSearch,
        },
        triggers::{self, StoredTrigger, TriggerKind},
    },
    streams::bus::{Delivery, PublicChannel, Subscription},
};

/// The period of the scheduled work and of the fallback market pass.
pub const TICK: StdDuration = StdDuration::from_secs(60);
/// The pause after a market change before the market pass runs.
pub const MARKET_DEBOUNCE: StdDuration = StdDuration::from_secs(5);
/// The most triggers in a cursor page or its one bounded buyer precheck.
const MAX_TRIGGERS_PER_PASS: i64 = 200;
/// A morning brief is sent at most this long after its scheduled time, so a
/// process that was down does not send yesterday's brief late in the day.
const BRIEF_WINDOW_HOURS: i64 = 2;
/// The default brief time of a profile: 23:40 UTC.
const DEFAULT_BRIEF_HOUR: u32 = 23;
const DEFAULT_BRIEF_MINUTE: u32 = 40;
/// The most slices that one morning brief reads.
const MAX_BRIEF_SLICES: usize = 4;
/// The most live offers of one slice that a compliant savings check prices.
const MAX_COMPARED_OFFERS: i64 = 10;
/// ASCII `DWAK`: one wake-budget decision of one user in one organization at
/// a time, in all processes.
const WAKE_BUDGET_SPACE: i32 = i32::from_be_bytes(*b"DWAK");
const BEGIN_READ_WRITE: &str = "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE";

/// Exclude disabled one-shots from the scan itself. They still have
/// owner receipts, but cannot crowd live alerts out of a market page.
fn market_kinds(app: &AppState) -> Vec<TriggerKind> {
    let mut kinds = vec![
        TriggerKind::PriceBelow,
        TriggerKind::PriceAbove,
        TriggerKind::CompliantSavings,
        TriggerKind::BidDemand,
    ];
    let desk = &app.config.phase2.desk;
    if desk.proactive_enabled && desk.procurement_configured() {
        kinds.push(TriggerKind::PortSavings);
        if desk.watches_enabled && desk.physical_offer_alerts_enabled {
            kinds.push(TriggerKind::PhysicalOffer);
        }
    }
    kinds
}

/// The trigger kinds of the scheduled pass.
const SCHEDULED_KINDS: [TriggerKind; 2] = [TriggerKind::MorningBrief, TriggerKind::MatchApproval];

/// The running reactor. [`ReactorHandle::shutdown`] stops it and waits for
/// the pass in progress.
pub struct ReactorHandle {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl ReactorHandle {
    /// Start one independently gated worker, with its own shutdown signal.
    pub(super) fn spawn<F>(run: impl FnOnce(watch::Receiver<bool>) -> F) -> Self
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let (stop, stopped) = watch::channel(false);
        Self {
            stop,
            task: Some(tokio::spawn(run(stopped))),
        }
    }

    pub async fn shutdown(mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ReactorHandle {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

/// Start the reactor, or `None` while the desk or its proactive switch is off.
pub fn start(app: &AppState) -> Option<ReactorHandle> {
    if !crate::runtime::desk::proactive_mounts(app) {
        return None;
    }
    Some(ReactorHandle::spawn(|stopped| run(app.clone(), stopped)))
}

/// Why the reactor woke.
enum Wake {
    Stop,
    Tick,
    MarketDue,
    Delivery(PublicChannel, Option<Delivery>),
}

async fn run(app: AppState, mut stopped: watch::Receiver<bool>) {
    let mut watch = MarketWatch::default();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut market_due: Option<Instant> = None;
    let stop = PassStop::watching(stopped.clone());
    loop {
        let due = market_due;
        let market_wait = async move {
            match due {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let wake = tokio::select! {
            biased;
            () = crate::runtime::shutdown::stopped(&mut stopped) => Wake::Stop,
            _ = tick.tick() => Wake::Tick,
            () = market_wait => Wake::MarketDue,
            delivery = next_delivery(&mut watch.prices) => {
                Wake::Delivery(PublicChannel::Prices, delivery)
            }
            delivery = next_delivery(&mut watch.orderbook) => {
                Wake::Delivery(PublicChannel::Orderbook, delivery)
            }
        };
        match wake {
            Wake::Stop => return,
            Wake::Tick => {
                watch.subscribe(&app);
                let now = Utc::now();
                scheduled_pass_until(&app, now, &stop).await;
                market_pass_until(&app, now, &stop).await;
                market_due = None;
            }
            Wake::MarketDue => {
                market_due = None;
                market_pass_until(&app, Utc::now(), &stop).await;
            }
            Wake::Delivery(channel, delivery) => {
                if watch.changed(channel, delivery) && market_due.is_none() {
                    market_due = Some(Instant::now() + MARKET_DEBOUNCE);
                }
            }
        }
    }
}

/// The reactor's public stream subscriptions. A subscription that ends is
/// dropped and taken again at the next tick; while the hub is unavailable
/// the tick's market pass still runs.
#[derive(Default)]
struct MarketWatch {
    prices: Option<Subscription>,
    orderbook: Option<Subscription>,
}

impl MarketWatch {
    fn subscribe(&mut self, app: &AppState) {
        let Some(streams) = app.streams.as_ref() else {
            return;
        };
        if self.prices.is_none() {
            self.prices = streams.hub.subscribe_public(PublicChannel::Prices).ok();
        }
        if self.orderbook.is_none() {
            self.orderbook = streams.hub.subscribe_public(PublicChannel::Orderbook).ok();
        }
    }

    /// True when the delivery reports a market change. A terminal delivery,
    /// or the end of the queue, drops the subscription.
    fn changed(&mut self, channel: PublicChannel, delivery: Option<Delivery>) -> bool {
        match delivery {
            Some(Delivery::PublicInvalidation) => true,
            Some(Delivery::Private(_)) => false,
            Some(Delivery::Terminal(_)) | None => {
                match channel {
                    PublicChannel::Prices => self.prices = None,
                    PublicChannel::Orderbook => self.orderbook = None,
                }
                false
            }
        }
    }
}

/// The next delivery of a subscription; never ready without one.
async fn next_delivery(subscription: &mut Option<Subscription>) -> Option<Delivery> {
    match subscription {
        Some(subscription) => subscription.recv().await,
        None => std::future::pending().await,
    }
}

// ---- passes ------------------------------------------------------------------

/// One market pass; see [`market_pass_until`].
pub async fn market_pass(app: &AppState, now: DateTime<Utc>) {
    market_pass_until(app, now, &PassStop::never()).await;
}

/// One market pass: the mandate engine, then a page of market triggers
/// after the last one that the previous pass evaluated.
pub async fn market_pass_until(app: &AppState, now: DateTime<Utc>, stop: &PassStop) {
    if let Err(error) = policy::run_mandates_until(app, now, stop).await {
        tracing::warn!(status = error.status.as_u16(), "desk mandate pass failed");
    }
    if stop.requested(app) {
        return;
    }
    let lane = ScanLane::MarketTriggers;
    let kinds = market_kinds(app);
    let Ok(due) = due_page(app, &kinds, lane, now).await else {
        tracing::warn!("desk trigger read failed");
        return;
    };
    // Before a repeating rule takes a buyer's last wake, check the
    // expiring one-shots on this page, plus one bounded look beyond a
    // full page for these same buyers. A miss reserves nothing.
    let mut checks: Vec<_> = due
        .iter()
        .filter(|(_, t)| t.kind.one_shot())
        .cloned()
        .collect();
    if due.len() == MAX_TRIGGERS_PER_PASS as usize
        && due
            .iter()
            .any(|(actor, t)| actor.role == DeskRole::Buyer && !t.kind.one_shot())
        && kinds.iter().any(|kind| kind.one_shot())
        && !stop.requested(app)
    {
        let page: Vec<_> = due.iter().map(|(_, t)| t.id).collect();
        let one_shots: Vec<_> = kinds
            .into_iter()
            .filter(|kind| kind.one_shot())
            .map(TriggerKind::as_str)
            .collect();
        let extra = crate::run_admitted(app, move |conn| {
            Box::pin(async move {
                triggers::one_shot::beyond_page(conn, &page, &one_shots, now, MAX_TRIGGERS_PER_PASS)
                    .await
            })
        })
        .await;
        match extra {
            Ok(rows) => checks.extend(rows),
            Err(_) => tracing::warn!("desk one-shot page check failed"),
        }
    }
    checks.sort_by_key(|(_, t)| (t.expires_at, t.created_at, t.id));
    for (actor, trigger) in checks {
        if stop.requested(app) {
            return;
        }
        if let Err(err) = triggers::one_shot::evaluate(app, actor, trigger, now).await {
            tracing::warn!(
                status = err.status.as_u16(),
                "desk one-shot market check failed"
            );
        }
    }
    let mut markets = MarketCache::default();
    for (actor, trigger) in due {
        if stop.requested(app) {
            break;
        }
        app.desk_scans.advance(lane, trigger.scan_cursor());
        if trigger.kind.one_shot() {
            continue;
        }
        if let Some(card) = market_card(app, actor, &trigger, &mut markets, now).await {
            fire_logged(app, actor, &trigger, card, None, now).await;
        }
    }
}

/// One scheduled pass; see [`scheduled_pass_until`].
pub async fn scheduled_pass(app: &AppState, now: DateTime<Utc>) {
    scheduled_pass_until(app, now, &PassStop::never()).await;
}

/// One scheduled pass: a page of morning briefs and matched-trade triggers
/// after the last one that the previous pass evaluated.
pub async fn scheduled_pass_until(app: &AppState, now: DateTime<Utc>, stop: &PassStop) {
    if stop.requested(app) {
        return;
    }
    if crate::desk::mandates::resume_due(app, now).await.is_err() {
        tracing::warn!("scheduled mandate restart check failed");
    }
    let lane = ScanLane::ScheduledTriggers;
    let Ok(due) = due_page(app, &SCHEDULED_KINDS, lane, now).await else {
        tracing::warn!("desk trigger read failed");
        return;
    };
    let mut markets = MarketCache::default();
    for (actor, trigger) in due {
        if stop.requested(app) {
            break;
        }
        app.desk_scans.advance(lane, trigger.scan_cursor());
        let card = match trigger.kind {
            TriggerKind::MorningBrief => {
                morning_brief(app, actor, &trigger, &mut markets, now).await
            }
            TriggerKind::MatchApproval => match_approval(app, actor, &trigger, now)
                .await
                .map(|card| (card, None)),
            _ => None,
        };
        if let Some((card, brief)) = card {
            fire_logged(app, actor, &trigger, card, brief, now).await;
        }
    }
}

/// The due triggers of `kinds` that the next pass of `lane` evaluates: a
/// bounded page after the lane's position, wrapping to the first trigger.
async fn due_page(
    app: &AppState,
    kinds: &[TriggerKind],
    lane: ScanLane,
    now: DateTime<Utc>,
) -> Result<Vec<(DeskActor, StoredTrigger)>, ApiError> {
    let start = app.desk_scans.position(lane);
    wrapped_page(start, MAX_TRIGGERS_PER_PASS, |after, through, limit| {
        let kinds = kinds.to_vec();
        crate::run_admitted(app, move |conn| {
            Box::pin(async move {
                triggers::scan_due_triggers(conn, &kinds, now, after, through, limit).await
            })
        })
    })
    .await
}

/// The market reads of one pass, one per product and point.
#[derive(Default)]
struct MarketCache {
    reads: HashMap<(String, String), Option<MarketSnapshot>>,
}

impl MarketCache {
    async fn get(
        &mut self,
        app: &AppState,
        product: &str,
        point: &str,
        now: DateTime<Utc>,
    ) -> Option<&MarketSnapshot> {
        let key = (product.to_owned(), point.to_owned());
        if !self.reads.contains_key(&key) {
            let read = policy::read_market(app, product, point, now).await.ok();
            self.reads.insert(key.clone(), read);
        }
        self.reads.get(&key).and_then(Option::as_ref)
    }
}

// ---- cards -------------------------------------------------------------------

/// The text of one proactive card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub price_alert: Option<Box<PriceAlert>>,
    pub headline: String,
    pub summary: String,
    pub savings_usd_per_mt: Option<String>,
    pub provenance: Provenance,
    /// True for a card that is pushed also during quiet hours.
    pub critical: bool,
}

/// The card of a market trigger, when its condition holds now.
async fn market_card(
    app: &AppState,
    actor: DeskActor,
    trigger: &StoredTrigger,
    markets: &mut MarketCache,
    now: DateTime<Utc>,
) -> Option<Card> {
    let product = trigger.market_product()?.to_owned();
    let threshold = trigger.threshold()?;
    if trigger.kind == TriggerKind::CompliantSavings {
        return savings_card(app, actor, &product, threshold, markets, now).await;
    }
    let point = trigger.delivery_point()?.to_owned();
    let snapshot = markets.get(app, &product, &point, now).await?;
    price_card(trigger.kind, snapshot, threshold)
}

/// The card of a price or demand trigger on one slice, when it holds:
///
/// * `price_below`: the best real offer is at or below the threshold;
/// * `price_above`: the best real bid is at or above the threshold;
/// * `bid_demand`: the real bid quantity is at least the threshold.
pub fn price_card(
    kind: TriggerKind,
    snapshot: &MarketSnapshot,
    threshold: Decimal,
) -> Option<Card> {
    let market = format!("{} at {}", snapshot.market_product, snapshot.delivery_point);
    let card = |headline, summary, price_alert| Card {
        headline,
        summary,
        price_alert,
        savings_usd_per_mt: None,
        provenance: Provenance::Live,
        critical: false,
    };
    let (side, name, relation) = match kind {
        TriggerKind::PriceBelow => (Side::Ask, "offer", "at or below"),
        TriggerKind::PriceAbove => (Side::Bid, "bid", "at or above"),
        TriggerKind::BidDemand => {
            let quantity = snapshot.real_quantity(Side::Bid)?;
            return (quantity >= threshold && quantity > Decimal::ZERO).then(|| {
                card(
                    format!("{market}: demand of {} t", amounts::plain_text(quantity)),
                    format!(
                        "Live bids total {} t, at or above your {} t alert.",
                        amounts::plain_text(quantity),
                        amounts::plain_text(threshold),
                    ),
                    None,
                )
            });
        }
        _ => return None,
    };
    let (price, quantity) = snapshot.best_real(side)?;
    if !crate::desk::alert_price::meets(side, price, threshold) {
        return None;
    }
    let price = crate::desk::alert_price::price_text(price);
    let threshold = crate::desk::alert_price::price_text(threshold);
    let quantity = amounts::plain_text(quantity);
    Some(card(
        format!("{market}: {name} at {price} USD/t"),
        format!(
            "The best live {name} is {price} USD/t for {quantity} t, {relation} your {threshold} USD/t alert."
        ),
        Some(Box::new(PriceAlert {
            market_product: snapshot.market_product.clone(),
            delivery_point: snapshot.delivery_point.clone(),
            availability_window: snapshot.availability_window.clone(),
            side,
            threshold_usd_per_mt: threshold,
            price_usd_per_mt: price,
            quantity_mt: quantity,
        })),
    ))
}

/// The compliant savings card of a product, by Total Compliant Cost (fuel +
/// EU ETS + FuelEU, `tools::advisor`) on the user's voyage: the delivery
/// point where the best live offer costs furthest below its comparable
/// baseline, the benchmark index of the same slice, when that saving is at
/// least `minimum`. A lower raw price is not a saving when the offer's
/// compliance cost is higher.
///
/// No card is made without the voyage (`fleet_defaults.from_port` and
/// `to_port` of the profile, both catalog points), the product's reviewed
/// fuel properties, or an index and a priced live offer in some slice.
async fn savings_card(
    app: &AppState,
    actor: DeskActor,
    product: &str,
    minimum: Decimal,
    markets: &mut MarketCache,
    now: DateTime<Utc>,
) -> Option<Card> {
    let settings = read_settings(app, actor).await.ok()?;
    let (from_port, to_port) = voyage_ports(&settings.fleet_defaults, &app.policy)?;
    let fuel = advisor::fuel_properties(product)?;
    let assumptions = advisor::voyage_assumptions(
        now.year(),
        DEFAULT_ETS_PRICE_EUR,
        app.config.compliance_eur_usd_rate,
        &from_port,
        &to_port,
    )?;
    let catalog_product = app
        .policy
        .products
        .iter()
        .find(|item| item.code == product)?;
    let product_id = catalog_product.id;
    let lanes: Vec<(Uuid, String)> = app
        .policy
        .points
        .iter()
        .filter(|point| catalog_product.lanes.contains(&point.id))
        .map(|point| (point.id, point.name.clone()))
        .collect();
    let mut best: Option<(Decimal, PricedOption)> = None;
    for (point_id, point) in lanes {
        let Some(snapshot) = markets.get(app, product, &point, now).await else {
            continue;
        };
        let Some(index) = snapshot.index_price else {
            continue;
        };
        let search = OfferSearch {
            product_id,
            window: snapshot.availability_window.clone(),
            points: vec![(point_id, point.clone())],
            region_alias: None,
            certified_only: false,
            limit: MAX_COMPARED_OFFERS,
        };
        let Ok(offers) = read_offers(app, search, now).await else {
            continue;
        };
        let Some((saving, offer)) =
            advisor::compliant_saving(&point, index, &offers, &fuel, &assumptions)
        else {
            continue;
        };
        if best.as_ref().is_none_or(|(current, _)| saving > *current) {
            best = Some((saving, offer));
        }
    }
    let (saving, offer) = best?;
    compliant_savings_card(product, minimum, saving, &offer)
}

/// The card of the best compliant saving, when it is at least `minimum`.
pub fn compliant_savings_card(
    product: &str,
    minimum: Decimal,
    saving: Decimal,
    offer: &PricedOption,
) -> Option<Card> {
    if saving < minimum || saving <= Decimal::ZERO {
        return None;
    }
    let point = &offer.candidate.delivery_point;
    Some(Card {
        price_alert: None,
        headline: format!(
            "{product} at {point}: {} USD/t below the index, compliance included",
            amounts::money_text(saving)
        ),
        summary: format!(
            "The best live offer at {point} is {} USD/t. With EU ETS {} USD/t and FuelEU {} USD/t \
             on your voyage, its Total Compliant Cost is {} USD/t: {} USD/t below the \
             benchmark index on the same basis.",
            amounts::money_text(offer.candidate.price_usd_per_mt),
            amounts::money_text(offer.ets_usd_per_mt),
            amounts::money_text(offer.fueleu_delta_usd_per_mt),
            amounts::money_text(offer.total_usd_per_mt),
            amounts::money_text(saving),
        ),
        savings_usd_per_mt: Some(amounts::money_text(saving)),
        provenance: Provenance::Calculated,
        critical: false,
    })
}

/// The voyage of the profile's fleet defaults: both ports, each a catalog
/// delivery point.
pub(in crate::desk) fn voyage_ports(
    fleet_defaults: &Value,
    policy: &MarketPolicy,
) -> Option<(String, String)> {
    let port = |key: &str| {
        let name = fleet_defaults.get(key)?.as_str()?.trim();
        policy
            .points
            .iter()
            .any(|point| point.name == name)
            .then(|| name.to_owned())
    };
    Some((port("from_port")?, port("to_port")?))
}

/// The cheapest open asks of one search with their declared values.
async fn read_offers(
    app: &AppState,
    search: OfferSearch,
    now: DateTime<Utc>,
) -> Result<Vec<Candidate>, ApiError> {
    let query_app = app.clone();
    crate::run_admitted(app, move |conn| {
        Box::pin(async move { advisor::select_candidates(conn, &query_app, &search, now).await })
    })
    .await
}

struct Brief {
    snapshot: Box<MorningBrief>,
    annual_market: Option<AppState>,
}

/// The morning brief of one user, when it is due: the user's open work and
/// the best live prices of the user's preferred markets.
async fn morning_brief(
    app: &AppState,
    actor: DeskActor,
    trigger: &StoredTrigger,
    markets: &mut MarketCache,
    now: DateTime<Utc>,
) -> Option<(Card, Option<Brief>)> {
    let settings = read_settings(app, actor).await.ok()?;
    if !brief_due(&settings.brief_schedule, trigger.last_fired_at, now) {
        return None;
    }
    let work = read_open_work(app, actor).await.ok()?;
    let mut snapshot = MorningBrief {
        pending_proposals: work.pending_proposals,
        active_mandates: work.active_mandates,
        mandate_orders_today: work.mandate_orders_today,
        markets: Vec::new(),
    };
    let mut lines = vec![format!(
        "{} pending proposals, {} active mandates, {} mandate orders today.",
        work.pending_proposals, work.active_mandates, work.mandate_orders_today
    )];
    let slices = settings
        .preferred_products
        .iter()
        .flat_map(|product| {
            settings
                .preferred_hubs
                .iter()
                .map(move |hub| (product.clone(), hub.clone()))
        })
        .take(MAX_BRIEF_SLICES)
        .collect::<Vec<_>>();
    for (product, hub) in slices {
        let Some(market) = markets.get(app, &product, &hub, now).await else {
            continue;
        };
        let line = brief_market(market);
        lines.push(market_line(&line));
        snapshot.markets.push(line);
    }
    let desk = &app.config.phase2.desk;
    let brief = Brief {
        snapshot: Box::new(snapshot),
        annual_market: (actor.role == DeskRole::Buyer
            && desk.proactive_enabled
            && desk.procurement_configured())
        .then(|| app.clone()),
    };
    Some((
        Card {
            price_alert: None,
            headline: "Morning brief".to_owned(),
            summary: lines.join(" "),
            savings_usd_per_mt: None,
            provenance: Provenance::Live,
            critical: false,
        },
        Some(brief),
    ))
}

/// One market line of a brief, with exact prices or "no live offer".
pub fn slice_line(snapshot: &MarketSnapshot) -> String {
    market_line(&brief_market(snapshot))
}

fn brief_market(snapshot: &MarketSnapshot) -> MorningBriefMarket {
    let price = |side| {
        snapshot
            .best_real(side)
            .map(|(p, _)| amounts::money_text(p))
    };
    MorningBriefMarket {
        market_product: snapshot.market_product.clone(),
        delivery_point: snapshot.delivery_point.clone(),
        ask_usd_per_mt: price(Side::Ask),
        bid_usd_per_mt: price(Side::Bid),
    }
}

fn market_line(snapshot: &MorningBriefMarket) -> String {
    let side_text = |side: &Option<String>, name: &str| match side {
        Some(price) => format!("best live {name} {price} USD/t"),
        None => format!("no live {name}"),
    };
    format!(
        "{} at {}: {}, {}.",
        snapshot.market_product,
        snapshot.delivery_point,
        side_text(&snapshot.ask_usd_per_mt, "offer"),
        side_text(&snapshot.bid_usd_per_mt, "bid"),
    )
}

/// The card of matched trades that wait for the user's confirmation since
/// the trigger last fired (or since it was created).
async fn match_approval(
    app: &AppState,
    actor: DeskActor,
    trigger: &StoredTrigger,
    now: DateTime<Utc>,
) -> Option<Card> {
    let since = trigger.last_fired_at.unwrap_or(trigger.created_at);
    let waiting: i64 = crate::run_admitted(app, move |conn| {
        Box::pin(async move {
            sqlx::query_scalar(
                "SELECT count(*) FROM public.trades \
                 WHERE status = 'PENDING_CONFIRMATION' AND created_at > $2 AND created_at <= $3 \
                 AND (buyer_user_id = $1 OR seller_user_id = $1)",
            )
            .bind(actor.user_id)
            .bind(since)
            .bind(now)
            .fetch_one(conn)
            .await
            .map_err(|_| ApiError::database())
        })
    })
    .await
    .ok()?;
    (waiting > 0).then(|| Card {
        price_alert: None,
        headline: "Matched trades wait for you".to_owned(),
        summary: format!("{waiting} matched trades wait for your confirmation."),
        savings_usd_per_mt: None,
        provenance: Provenance::Live,
        critical: true,
    })
}

// ---- schedule rules ----------------------------------------------------------

/// True when `now` is in the user's quiet hours. `quiet` is the profile's
/// `{enabled, start_hour_utc, end_hour_utc}`; a window whose end is before
/// its start runs past midnight, and equal hours mean no quiet time.
pub fn in_quiet_hours(quiet: &Value, now: DateTime<Utc>) -> bool {
    if quiet["enabled"].as_bool() != Some(true) {
        return false;
    }
    let (Some(start), Some(end)) = (
        quiet["start_hour_utc"].as_u64(),
        quiet["end_hour_utc"].as_u64(),
    ) else {
        return false;
    };
    if start > 23 || end > 24 || start == end {
        return false;
    }
    let hour = u64::from(now.hour());
    if start < end {
        (start..end).contains(&hour)
    } else {
        hour >= start || hour < end
    }
}

/// True when the brief of `schedule` (`{hour_utc, minute_utc}`, by default
/// 23:40) is due at `now`: today's time has passed, by less than
/// [`BRIEF_WINDOW_HOURS`], and no brief was sent since.
pub fn brief_due(
    schedule: &Value,
    last_fired_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    let hour = schedule["hour_utc"]
        .as_u64()
        .and_then(|hour| u32::try_from(hour).ok())
        .unwrap_or(DEFAULT_BRIEF_HOUR);
    let minute = schedule["minute_utc"]
        .as_u64()
        .and_then(|minute| u32::try_from(minute).ok())
        .unwrap_or(DEFAULT_BRIEF_MINUTE);
    let Some(scheduled) = now.date_naive().and_hms_opt(hour, minute, 0) else {
        return false;
    };
    let scheduled = scheduled.and_utc();
    let in_window = now >= scheduled && now < scheduled + Duration::hours(BRIEF_WINDOW_HOURS);
    in_window && last_fired_at.is_none_or(|fired| fired < scheduled)
}

// ---- storage -----------------------------------------------------------------

/// The profile settings that the reactor reads, with the schema defaults.
struct ReactorSettings {
    fleet_defaults: Value,
    brief_schedule: Value,
    quiet_hours: Value,
    preferred_hubs: Vec<String>,
    preferred_products: Vec<String>,
}

async fn read_settings(app: &AppState, actor: DeskActor) -> Result<ReactorSettings, ApiError> {
    crate::run_admitted(app, move |conn| {
        Box::pin(async move { read_settings_on(conn, actor).await })
    })
    .await
}

async fn read_settings_on(
    conn: &mut PgConnection,
    actor: DeskActor,
) -> Result<ReactorSettings, ApiError> {
    let database = |_| ApiError::database();
    let row = sqlx::query(
        "SELECT fleet_defaults, brief_schedule, quiet_hours, preferred_hubs, preferred_products \
         FROM public.trader_desk_profiles WHERE user_id = $1 AND organization_id = $2",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_optional(conn)
    .await
    .map_err(database)?;
    let Some(row) = row else {
        return Ok(ReactorSettings {
            fleet_defaults: json!({}),
            brief_schedule: json!({}),
            quiet_hours: json!({"enabled": false}),
            preferred_hubs: Vec::new(),
            preferred_products: Vec::new(),
        });
    };
    Ok(ReactorSettings {
        fleet_defaults: row.try_get("fleet_defaults").map_err(database)?,
        brief_schedule: row.try_get("brief_schedule").map_err(database)?,
        quiet_hours: row.try_get("quiet_hours").map_err(database)?,
        preferred_hubs: row.try_get("preferred_hubs").map_err(database)?,
        preferred_products: row.try_get("preferred_products").map_err(database)?,
    })
}

/// The counts of a morning brief.
struct OpenWork {
    pending_proposals: i64,
    active_mandates: i64,
    mandate_orders_today: i64,
}

async fn read_open_work(app: &AppState, actor: DeskActor) -> Result<OpenWork, ApiError> {
    crate::run_admitted(app, move |conn| {
        Box::pin(async move {
            let database = |_| ApiError::database();
            let row = sqlx::query(
                "SELECT (SELECT count(*) FROM public.desk_proposals WHERE user_id = $1 \
                   AND organization_id = $2 AND status = 'pending' \
                   AND (expires_at IS NULL OR expires_at > now())) AS pending, \
                 (SELECT count(*) FROM public.desk_mandates WHERE user_id = $1 \
                   AND organization_id = $2 AND status = 'active' AND expires_at > now()) AS mandates, \
                 (SELECT count(*) FROM public.desk_proposals WHERE user_id = $1 \
                   AND organization_id = $2 AND status = 'auto_executed' \
                   AND created_at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC') \
                   AS orders_today",
            )
            .bind(actor.user_id)
            .bind(actor.organization_id)
            .fetch_one(conn)
            .await
            .map_err(database)?;
            Ok(OpenWork {
                pending_proposals: row.try_get("pending").map_err(database)?,
                active_mandates: row.try_get("mandates").map_err(database)?,
                mandate_orders_today: row.try_get("orders_today").map_err(database)?,
            })
        })
    })
    .await
}

/// [`fire`], with a failure logged by its status only.
async fn fire_logged(
    app: &AppState,
    actor: DeskActor,
    trigger: &StoredTrigger,
    card: Card,
    brief: Option<Brief>,
    now: DateTime<Utc>,
) {
    if let Err(error) = fire_with_brief(app, actor, trigger, card, brief, now).await {
        tracing::warn!(status = error.status.as_u16(), "desk proactive card failed");
    }
}

/// What the store step of a card decided.
enum Stored {
    /// A pause, the daily wake cap or the cooldown held the card back.
    HeldBack,
    /// The card is stored: its feed event and the user's quiet hours.
    Card { event: Value, quiet_hours: Value },
}

/// Store one card in the user's feed in one READ WRITE transaction, then
/// show it on the live feed and push it outside quiet hours. True when the
/// card was stored.
pub async fn fire(
    app: &AppState,
    actor: DeskActor,
    trigger: &StoredTrigger,
    card: Card,
    now: DateTime<Utc>,
) -> Result<bool, ApiError> {
    fire_with_brief(app, actor, trigger, card, None, now).await
}

async fn fire_with_brief(
    app: &AppState,
    actor: DeskActor,
    trigger: &StoredTrigger,
    card: Card,
    brief: Option<Brief>,
    now: DateTime<Utc>,
) -> Result<bool, ApiError> {
    let trigger_id = trigger.id;
    if trigger.user_id != actor.user_id || trigger.organization_id != actor.organization_id {
        return Ok(false);
    }
    let trigger = trigger.clone();
    let headline = card.headline.clone();
    let critical = card.critical;
    let desk = &app.config.phase2.desk;
    let reserve_finals =
        desk.enabled && desk.watches_enabled && actor.role == DeskRole::Buyer && !critical;
    let stored = crate::run_admitted(app, move |conn| {
        Box::pin(store_card(
            conn,
            actor,
            trigger,
            card,
            now,
            reserve_finals,
            brief,
        ))
    })
    .await?;
    let Stored::Card { event, quiet_hours } = stored else {
        return Ok(false);
    };
    let event_id = event["id"].as_str().unwrap_or_default().to_owned();
    app.desk_feed
        .publish(FeedScope::of(&actor), FeedMessage::ProactiveCard { event });
    if critical || !in_quiet_hours(&quiet_hours, now) {
        push::dispatch(
            app,
            actor,
            PushNotice {
                title: headline,
                body: "Open the Desk to see the card.".to_owned(),
                url: format!("/m/desk?event={event_id}"),
                tag: format!("desk-trigger-{trigger_id}"),
            },
        );
    }
    Ok(true)
}

pub(in crate::desk) enum WakeBudget {
    Paused,
    Capped,
    Available { remaining: i64 },
}

/// Call within the same transaction as the feed append to share the cap
/// between the market reactor and the independent booking worker.
pub(in crate::desk) async fn wake_budget(
    conn: &mut PgConnection,
    actor: DeskActor,
    now: DateTime<Utc>,
) -> Result<WakeBudget, ApiError> {
    let database = |_| ApiError::database();
    // A market alert and a reminder can race. One lock per user and
    // organization, held from the count of today's wakes to the commit of
    // the card, stops both from taking the last wake.
    sqlx::query(USER_ORGANIZATION_LOCK)
        .bind(WAKE_BUDGET_SPACE)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .execute(&mut *conn)
        .await
        .map_err(database)?;
    let paused = profile::pause_reason(&mut *conn, actor.user_id, actor.organization_id)
        .await?
        .is_some();
    if paused {
        return Ok(WakeBudget::Paused);
    }
    let limits =
        profile::effective_limits(&mut *conn, actor.user_id, actor.organization_id).await?;
    let wakes_today: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.desk_events WHERE user_id = $1 AND organization_id = $2 \
         AND kind = 'proactive_card' AND mode = 'proactive' \
         AND created_at >= date_trunc('day', $3 AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(now)
    .fetch_one(&mut *conn)
    .await
    .map_err(database)?;
    if wakes_today >= limits.max_daily_proactive_wakes {
        return Ok(WakeBudget::Capped);
    }
    Ok(WakeBudget::Available {
        remaining: limits.max_daily_proactive_wakes - wakes_today,
    })
}

async fn store_card(
    conn: &mut PgConnection,
    actor: DeskActor,
    trigger: StoredTrigger,
    card: Card,
    now: DateTime<Utc>,
    reserve_finals: bool,
    brief: Option<Brief>,
) -> Result<Stored, ApiError> {
    let database = |_| ApiError::database();
    let mut tx = conn.begin_with(BEGIN_READ_WRITE).await.map_err(database)?;
    let WakeBudget::Available { remaining } = wake_budget(&mut tx, actor, now).await? else {
        return Ok(Stored::HeldBack);
    };
    // Keep the wake lock through the reservation check and feed append.
    // A deferred market alert or brief must not start its cooldown.
    if reserve_finals && super::booking::reserve_for_closing(&mut tx, actor, now, remaining).await?
    {
        return Ok(Stored::HeldBack);
    }
    let trigger_id = trigger.id;
    let trigger_kind = trigger.kind;
    if !triggers::claim_fire(&mut tx, &trigger, now).await? {
        return Ok(Stored::HeldBack);
    }
    let settings = read_settings_on(&mut tx, actor).await?;
    // Only after the brief has won its ordinary budget and cooldown. The
    // observation never creates a second feed event or enters the push text.
    let annual_availability = match brief.as_ref().and_then(|b| b.annual_market.as_ref()) {
        Some(app) if brief_due(&settings.brief_schedule, trigger.last_fired_at, now) => {
            annual::read(&mut tx, app, actor, &settings, now).await
        }
        _ => None,
    };
    let artifact = DeskArtifact::ProactiveOpportunity {
        morning_brief: brief.map(|b| b.snapshot),
        annual_availability,
        port_savings: None,
        physical_offer_alert: None,
        price_alert: card.price_alert,
        artifact_id: Uuid::new_v4(),
        trigger_kind: trigger_kind.as_str().to_owned(),
        headline: card.headline.clone(),
        summary: card.summary.clone(),
        recommended_proposal_id: None,
        savings_usd_per_mt: card.savings_usd_per_mt.clone(),
        provenance: card.provenance,
    };
    let event = feed::append_feed_event(
        &mut tx,
        &actor,
        FeedEventKind::ProactiveCard,
        &card.summary,
        std::slice::from_ref(&artifact),
    )
    .await?;
    let evidence = AuditEvent {
        kind: AuditKind::ProactiveCardSent,
        mode: ActorMode::Proactive,
        user_id: Some(actor.user_id),
        organization_id: Some(actor.organization_id),
        thread_id: event["thread_id"].as_str().and_then(|id| id.parse().ok()),
        payload: json!({
            "trigger_id": trigger_id,
            "trigger_kind": trigger_kind.as_str(),
            "event_id": event["id"],
        }),
    };
    audit::append(&mut tx, evidence)
        .await
        .map_err(|_| audit_unavailable())?;
    tx.commit().await.map_err(database)?;
    Ok(Stored::Card {
        event,
        quiet_hours: settings.quiet_hours,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 4, hour, minute, 0).unwrap()
    }

    fn snapshot(orders: Value, index: Option<&str>) -> MarketSnapshot {
        MarketSnapshot {
            market_product: "B100".to_owned(),
            delivery_point: "Singapore".to_owned(),
            availability_window: "SPOT".to_owned(),
            orders: orders.as_array().unwrap().clone(),
            index_price: index.map(|text| amounts::parse_exact(text).unwrap()),
            minimum_lot: Decimal::new(200, 0),
        }
    }

    fn book() -> MarketSnapshot {
        snapshot(
            json!([
                {"side": "ASK", "price": "905.25", "quantity": "300", "provenance": "REAL"},
                {"side": "ASK", "price": "905.25", "quantity": "200", "provenance": "REAL"},
                {"side": "ASK", "price": "880.00", "quantity": "900", "provenance": "DEMO"},
                {"side": "ASK", "price": "910.00", "quantity": "100", "provenance": "REAL"},
                {"side": "BID", "price": "899.50", "quantity": "400", "provenance": "REAL"},
                {"side": "BID", "price": "901.00", "quantity": "250", "provenance": "REAL"}
            ]),
            Some("915.75"),
        )
    }

    #[test]
    fn quiet_hours_cover_their_window_and_wrap_past_midnight() {
        let day = json!({"enabled": true, "start_hour_utc": 14, "end_hour_utc": 22});
        assert!(in_quiet_hours(&day, at(14, 0)));
        assert!(in_quiet_hours(&day, at(21, 59)));
        assert!(!in_quiet_hours(&day, at(22, 0)));
        assert!(!in_quiet_hours(&day, at(13, 59)));
        let night = json!({"enabled": true, "start_hour_utc": 22, "end_hour_utc": 6});
        assert!(in_quiet_hours(&night, at(23, 0)));
        assert!(in_quiet_hours(&night, at(5, 0)));
        assert!(!in_quiet_hours(&night, at(12, 0)));
        let off = json!({"enabled": false, "start_hour_utc": 0, "end_hour_utc": 23});
        assert!(!in_quiet_hours(&off, at(12, 0)));
        assert!(!in_quiet_hours(&json!({"enabled": true}), at(12, 0)));
    }

    #[test]
    fn a_brief_is_due_once_inside_its_window() {
        let schedule = json!({"enabled": true, "hour_utc": 7, "minute_utc": 30});
        assert!(!brief_due(&schedule, None, at(7, 29)));
        assert!(brief_due(&schedule, None, at(7, 30)));
        assert!(brief_due(&schedule, Some(at(7, 29)), at(8, 0)));
        assert!(!brief_due(&schedule, Some(at(7, 31)), at(8, 0)));
        assert!(!brief_due(&schedule, None, at(9, 30)));
        // The default time is 23:40 UTC.
        assert!(brief_due(&json!({}), None, at(23, 45)));
        assert!(!brief_due(&json!({"hour_utc": 25}), None, at(23, 45)));
    }

    #[test]
    fn price_cards_use_only_live_orders_and_exact_text() {
        let book = book();
        let below = price_card(TriggerKind::PriceBelow, &book, Decimal::new(906, 0)).unwrap();
        assert!(
            below.summary.contains("905.25 USD/t for 500 t"),
            "{}",
            below.summary
        );
        assert!(price_card(TriggerKind::PriceBelow, &book, Decimal::new(900, 0)).is_none());
        let above = price_card(TriggerKind::PriceAbove, &book, Decimal::new(901, 0)).unwrap();
        assert!(above.headline.contains("901.00"), "{}", above.headline);
        assert!(price_card(TriggerKind::PriceAbove, &book, Decimal::new(90101, 2)).is_none());
        let demand = price_card(TriggerKind::BidDemand, &book, Decimal::new(650, 0)).unwrap();
        assert!(demand.headline.contains("650 t"), "{}", demand.headline);
        assert!(price_card(TriggerKind::BidDemand, &book, Decimal::new(651, 0)).is_none());
        assert!(price_card(TriggerKind::MorningBrief, &book, Decimal::ONE).is_none());
    }

    #[test]
    fn price_alerts_keep_the_exact_level_when_the_threshold_lies_between_cents() {
        let mut snapshot = book();
        let threshold = Decimal::new(905255, 3);
        let below = price_card(TriggerKind::PriceBelow, &snapshot, threshold).unwrap();
        assert!(
            below
                .summary
                .contains("at or below your 905.255 USD/t alert")
        );
        let alert = below.price_alert.unwrap();
        assert_eq!(alert.threshold_usd_per_mt, "905.255");
        assert_eq!(alert.price_usd_per_mt, "905.25");
        assert_eq!(alert.quantity_mt, "500");
        assert_eq!(alert.side, Side::Ask);
        snapshot.orders[0]["price"] = json!("905.26");
        snapshot.orders[1]["price"] = json!("905.26");
        assert!(price_card(TriggerKind::PriceBelow, &snapshot, threshold).is_none());
        let demand = price_card(TriggerKind::BidDemand, &snapshot, Decimal::ONE).unwrap();
        assert!(demand.price_alert.is_none());
    }

    fn methanol_offer(price: &str, intensity: &str) -> Candidate {
        Candidate {
            delivery_point: "Rotterdam".to_owned(),
            price_usd_per_mt: amounts::parse_exact(price).unwrap(),
            quantity_mt: None,
            carbon_intensity_gco2_mj: amounts::parse_exact(intensity),
            energy_density_mj_kg: None,
            provenance: Provenance::Live,
        }
    }

    #[test]
    fn a_lower_ask_with_a_higher_compliant_cost_is_not_a_saving() {
        let product = crate::desk::test_support::product_code("Methanol", "Bio");
        let fuel = advisor::fuel_properties(&product).unwrap();
        let voyage = advisor::voyage_assumptions(
            2026,
            DEFAULT_ETS_PRICE_EUR,
            Some(Decimal::new(108, 2)),
            "Rotterdam",
            "Rotterdam",
        )
        .unwrap();
        let index = Decimal::new(91575, 2);
        let minimum = Decimal::new(5, 0);
        // 10.50 USD/t below the index by raw price, but its declared
        // intensity is far above the FuelEU target: no card.
        let dirty = [methanol_offer("905.25", "95")];
        let (saving, offer) =
            advisor::compliant_saving("Rotterdam", index, &dirty, &fuel, &voyage).unwrap();
        assert!(saving < Decimal::ZERO, "{saving}");
        assert_eq!(
            compliant_savings_card(&product, minimum, saving, &offer),
            None
        );
        // The same price at the product's default intensity is a saving.
        let clean = [methanol_offer("905.25", "31.00")];
        let (saving, offer) =
            advisor::compliant_saving("Rotterdam", index, &clean, &fuel, &voyage).unwrap();
        let card = compliant_savings_card(&product, minimum, saving, &offer).unwrap();
        assert_eq!(card.savings_usd_per_mt.as_deref(), Some("10.50"));
        assert_eq!(card.provenance, Provenance::Calculated);
        assert!(
            card.summary.contains("Total Compliant Cost"),
            "{}",
            card.summary
        );
        assert_eq!(
            compliant_savings_card(&product, Decimal::new(11, 0), saving, &offer),
            None
        );
    }

    #[test]
    fn the_voyage_needs_two_catalog_ports() {
        let policy: MarketPolicy = serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap();
        let both = json!({"from_port": "Rotterdam", "to_port": " Singapore "});
        assert_eq!(
            voyage_ports(&both, &policy),
            Some(("Rotterdam".to_owned(), "Singapore".to_owned()))
        );
        for missing in [
            json!({}),
            json!({"from_port": "Rotterdam"}),
            json!({"from_port": "Rotterdam", "to_port": "Atlantis"}),
            json!({"from_port": 7, "to_port": "Singapore"}),
        ] {
            assert_eq!(voyage_ports(&missing, &policy), None, "{missing}");
        }
    }

    #[test]
    fn structured_brief_preserves_exact_real_prices_and_nulls() {
        let row = brief_market(&book());
        assert_eq!(row.ask_usd_per_mt.as_deref(), Some("905.25"));
        assert_eq!(row.bid_usd_per_mt.as_deref(), Some("901.00"));
        assert_eq!(market_line(&row), slice_line(&book()));
        let demo = snapshot(
            json!([
                {"side":"ASK","price":"880","quantity":"900","provenance":"DEMO"}
            ]),
            Some("900"),
        );
        assert_eq!(
            json!(brief_market(&demo)),
            json!({
                "market_product":"B100","delivery_point":"Singapore",
                "ask_usd_per_mt":null,"bid_usd_per_mt":null
            })
        );
    }

    #[test]
    fn a_slice_line_shows_the_best_live_prices() {
        let line = slice_line(&book());
        assert_eq!(
            line,
            "B100 at Singapore: best live offer 905.25 USD/t, best live bid 901.00 USD/t."
        );
    }
}
