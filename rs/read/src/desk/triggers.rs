//! The user's proactive triggers: `GET/POST /api/desk/triggers` and
//! `PATCH/DELETE /api/desk/triggers/{id}`.
//!
//! A trigger tells the proactive reactor which market condition to watch for
//! the user. Each kind has one fixed `config` shape; the routes refuse other
//! keys, and every threshold is exact decimal text. The reactor reads the due
//! triggers a page at a time with [`scan_due_triggers`], continuing after the
//! last trigger that it evaluated, and claims each one with [`claim_fire`], so
//! two reactors never fire one trigger twice inside its cooldown.
use axum::{
    Router,
    extract::{Path, Request, State},
    http::HeaderMap,
    response::Response,
    routing::get,
};
use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::audit::AuditKind;
use super::orchestrator::DeskRuntime;
use super::proactive::scan::ScanCursor;
use super::routes::{
    Gate, append_audit, authenticated, body, created, desk_actor, respond, user_event,
};
use super::{DeskActor, DeskRole, amounts, conflict, invalid_request, not_found};
use crate::{ApiError, MarketPolicy, auth::AuthenticatedTransaction};

pub const TRIGGERS: &str = "/api/desk/triggers";
pub const TRIGGER: &str = "/api/desk/triggers/{trigger_id}";

/// The most triggers of one user.
pub const MAX_TRIGGERS_PER_USER: i64 = 20;
/// The wait between two alerts of a trigger when the request names none (30 minutes).
pub const DEFAULT_COOLDOWN_SECONDS: i32 = 1_800;
/// The shortest wait between two alerts; the table's CHECK has the same floor.
pub const MIN_COOLDOWN_SECONDS: i32 = 60;
/// The longest wait between two alerts (7 days).
pub const MAX_COOLDOWN_SECONDS: i32 = 604_800;
/// The largest threshold: the same as the largest price or order quantity.
const MAX_THRESHOLD: i64 = 100_000;

const MARKET_PRODUCT: &str = "market_product";
const DELIVERY_POINT: &str = "delivery_point";
const THRESHOLD_USD_PER_MT: &str = "threshold_usd_per_mt";
const MIN_SAVINGS_USD_PER_MT: &str = "min_savings_usd_per_mt";
const MIN_QUANTITY_MT: &str = "min_quantity_mt";

/// The six trigger kinds of `desk_proactive_triggers.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    /// The lowest real offer at a hub falls to or below a price.
    PriceBelow,
    /// The highest real bid at a hub rises to or above a price.
    PriceAbove,
    /// A real offer is cheaper than the benchmark by at least an amount.
    CompliantSavings,
    /// Real bids at a hub add up to at least a quantity.
    BidDemand,
    /// One of the user's orders matched.
    MatchApproval,
    /// The scheduled morning brief.
    MorningBrief,
}

impl TriggerKind {
    pub const ALL: [Self; 6] = [
        Self::PriceBelow,
        Self::PriceAbove,
        Self::CompliantSavings,
        Self::BidDemand,
        Self::MatchApproval,
        Self::MorningBrief,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PriceBelow => "price_below",
            Self::PriceAbove => "price_above",
            Self::CompliantSavings => "compliant_savings",
            Self::BidDemand => "bid_demand",
            Self::MatchApproval => "match_approval",
            Self::MorningBrief => "morning_brief",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    /// The `config` keys of this kind: the product key, the hub key and the
    /// threshold key, each when the kind has it.
    fn shape(self) -> ConfigShape {
        match self {
            Self::PriceBelow | Self::PriceAbove => ConfigShape {
                product: true,
                hub: true,
                threshold: Some(THRESHOLD_USD_PER_MT),
            },
            Self::CompliantSavings => ConfigShape {
                product: true,
                hub: false,
                threshold: Some(MIN_SAVINGS_USD_PER_MT),
            },
            Self::BidDemand => ConfigShape {
                product: true,
                hub: true,
                threshold: Some(MIN_QUANTITY_MT),
            },
            Self::MatchApproval | Self::MorningBrief => ConfigShape {
                product: false,
                hub: false,
                threshold: None,
            },
        }
    }
}

/// Which keys a kind's `config` has; it has no other keys.
#[derive(Clone, Copy, Debug)]
struct ConfigShape {
    product: bool,
    hub: bool,
    threshold: Option<&'static str>,
}

impl ConfigShape {
    fn allows(self, key: &str) -> bool {
        (self.product && key == MARKET_PRODUCT)
            || (self.hub && key == DELIVERY_POINT)
            || self.threshold == Some(key)
    }
}

/// Check `config` against the shape of `kind` and return it in its stored
/// form: the catalog product code, the catalog hub name and the threshold as
/// its shortest exact decimal text.
pub fn validate_config(
    kind: TriggerKind,
    config: &Value,
    policy: &MarketPolicy,
) -> Result<Value, ApiError> {
    let Some(entries) = config.as_object() else {
        return Err(invalid_request("A trigger config is a JSON object."));
    };
    let shape = kind.shape();
    if let Some(key) = entries.keys().find(|key| !shape.allows(key)) {
        let message = format!("A {} trigger has no config key {key}.", kind.as_str());
        return Err(invalid_request(&message));
    }
    let mut stored = Map::new();
    if shape.product {
        let product = text_entry(entries, MARKET_PRODUCT)?;
        if !policy.products.iter().any(|known| known.code == product) {
            return Err(invalid_request("Use a market product of the catalog."));
        }
        stored.insert(MARKET_PRODUCT.to_owned(), json!(product));
    }
    if shape.hub {
        let point = text_entry(entries, DELIVERY_POINT)?;
        if !policy.points.iter().any(|known| known.name == point) {
            return Err(invalid_request("Use a delivery point of the catalog."));
        }
        stored.insert(DELIVERY_POINT.to_owned(), json!(point));
    }
    if let Some(key) = shape.threshold {
        let text = text_entry(entries, key)?;
        let value = amounts::parse_bounded(text, Decimal::ZERO, Decimal::from(MAX_THRESHOLD))
            .ok_or_else(|| {
                invalid_request("A threshold is exact decimal text above 0 and at most 100000.")
            })?;
        stored.insert(key.to_owned(), json!(amounts::plain_text(value)));
    }
    Ok(Value::Object(stored))
}

/// The trimmed text of one required `config` key.
fn text_entry<'a>(entries: &'a Map<String, Value>, key: &str) -> Result<&'a str, ApiError> {
    entries
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| invalid_request(&format!("The trigger config needs {key} as text.")))
}

fn check_cooldown(seconds: i32) -> Result<i32, ApiError> {
    if !(MIN_COOLDOWN_SECONDS..=MAX_COOLDOWN_SECONDS).contains(&seconds) {
        return Err(invalid_request(
            "Use a cooldown from 60 seconds to 7 days (604800 seconds).",
        ));
    }
    Ok(seconds)
}

/// True when a trigger last fired at `last_fired_at` may fire again at `now`.
pub fn cooldown_elapsed(
    last_fired_at: Option<DateTime<Utc>>,
    cooldown_seconds: i32,
    now: DateTime<Utc>,
) -> bool {
    match last_fired_at {
        None => true,
        Some(fired) => fired
            .checked_add_signed(Duration::seconds(i64::from(cooldown_seconds)))
            .is_some_and(|ready| ready <= now),
    }
}

// ---- stored triggers -------------------------------------------------------------

/// One stored trigger.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredTrigger {
    pub id: Uuid,
    pub user_id: Uuid,
    pub organization_id: Uuid,
    pub kind: TriggerKind,
    pub config: Value,
    pub enabled: bool,
    pub cooldown_seconds: i32,
    pub last_fired_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl StoredTrigger {
    /// The scan position of this trigger.
    pub fn scan_cursor(&self) -> ScanCursor {
        ScanCursor {
            created_at: self.created_at,
            id: self.id,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "config": self.config,
            "enabled": self.enabled,
            "cooldown_seconds": self.cooldown_seconds,
            "last_fired_at": self.last_fired_at,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }

    pub fn market_product(&self) -> Option<&str> {
        self.config.get(MARKET_PRODUCT).and_then(Value::as_str)
    }

    pub fn delivery_point(&self) -> Option<&str> {
        self.config.get(DELIVERY_POINT).and_then(Value::as_str)
    }

    /// The exact threshold of the kind: the price, the savings or the
    /// quantity. `None` for a kind without a threshold.
    pub fn threshold(&self) -> Option<Decimal> {
        let key = self.kind.shape().threshold?;
        self.config
            .get(key)
            .and_then(Value::as_str)
            .and_then(amounts::parse_exact)
    }
}

const TRIGGER_COLUMNS: &str = "t.id, t.user_id, t.organization_id, t.kind, t.config, t.enabled, \
     t.cooldown_seconds, t.last_fired_at, t.created_at, t.updated_at";

fn trigger_from_row(row: &sqlx::postgres::PgRow) -> Result<StoredTrigger, ApiError> {
    let read = |_| ApiError::database();
    let kind: String = row.try_get("kind").map_err(read)?;
    Ok(StoredTrigger {
        id: row.try_get("id").map_err(read)?,
        user_id: row.try_get("user_id").map_err(read)?,
        organization_id: row.try_get("organization_id").map_err(read)?,
        kind: TriggerKind::parse(&kind).ok_or_else(ApiError::internal)?,
        config: row.try_get("config").map_err(read)?,
        enabled: row.try_get("enabled").map_err(read)?,
        cooldown_seconds: row.try_get("cooldown_seconds").map_err(read)?,
        last_fired_at: row.try_get("last_fired_at").map_err(read)?,
        created_at: row.try_get("created_at").map_err(read)?,
        updated_at: row.try_get("updated_at").map_err(read)?,
    })
}

/// The first `limit` due triggers of `kinds` in scan order; see
/// [`scan_due_triggers`].
pub async fn due_triggers(
    conn: &mut PgConnection,
    kinds: &[TriggerKind],
    now: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<(DeskActor, StoredTrigger)>, ApiError> {
    scan_due_triggers(conn, kinds, now, None, None, limit).await
}

/// The enabled triggers of `kinds` whose cooldown has elapsed at `now` and
/// whose owner is an approved, not offboarded buyer or supplier of the
/// trigger's organization, in `(created_at, id)` order: strictly after
/// `after` and at or before `through` (an absent bound is open), at most
/// `limit`. The scan order never depends on `last_fired_at`, so a trigger
/// that is evaluated and does not fire cannot hold back the ones after it.
pub async fn scan_due_triggers(
    conn: &mut PgConnection,
    kinds: &[TriggerKind],
    now: DateTime<Utc>,
    after: Option<ScanCursor>,
    through: Option<ScanCursor>,
    limit: i64,
) -> Result<Vec<(DeskActor, StoredTrigger)>, ApiError> {
    let kinds: Vec<String> = kinds.iter().map(|kind| kind.as_str().to_owned()).collect();
    let sql = format!(
        "SELECT {TRIGGER_COLUMNS}, u.role::text AS role FROM public.desk_proactive_triggers t \
         JOIN public.users u ON u.id = t.user_id AND u.organization_id = t.organization_id \
         WHERE t.enabled AND t.kind = ANY($1::text[]) \
         AND u.status::text = 'APPROVED' AND u.offboarded_at IS NULL \
         AND u.role::text IN ('BUYER', 'SUPPLIER') \
         AND (t.last_fired_at IS NULL \
         OR t.last_fired_at + make_interval(secs => t.cooldown_seconds::double precision) <= $2) \
         AND ($3::timestamptz IS NULL OR (t.created_at, t.id) > ($3::timestamptz, $4::uuid)) \
         AND ($5::timestamptz IS NULL OR (t.created_at, t.id) <= ($5::timestamptz, $6::uuid)) \
         ORDER BY t.created_at, t.id LIMIT $7"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(kinds)
        .bind(now)
        .bind(after.map(|cursor| cursor.created_at))
        .bind(after.map(|cursor| cursor.id))
        .bind(through.map(|cursor| cursor.created_at))
        .bind(through.map(|cursor| cursor.id))
        .bind(limit)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::database())?;
    let mut due = Vec::with_capacity(rows.len());
    for row in &rows {
        let trigger = trigger_from_row(row)?;
        let role: Option<String> = row.try_get("role").map_err(|_| ApiError::database())?;
        let role = DeskRole::from_user_role(role.as_deref()).ok_or_else(ApiError::internal)?;
        let owner = DeskActor {
            user_id: trigger.user_id,
            organization_id: trigger.organization_id,
            role,
        };
        due.push((owner, trigger));
    }
    Ok(due)
}

/// Claim one alert of a trigger: true when this call set `last_fired_at` to
/// `now`. The update succeeds only for an enabled trigger whose cooldown has
/// elapsed, so of two concurrent claims at most one wins. Run it in a READ
/// WRITE transaction: the pool's sessions are read only by default.
pub async fn claim_fire(
    conn: &mut PgConnection,
    trigger_id: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, ApiError> {
    let claimed: Option<Uuid> = sqlx::query_scalar(
        "UPDATE public.desk_proactive_triggers SET last_fired_at = $2 \
         WHERE id = $1 AND enabled AND (last_fired_at IS NULL \
         OR last_fired_at + make_interval(secs => cooldown_seconds::double precision) <= $2) \
         RETURNING id",
    )
    .bind(trigger_id)
    .bind(now)
    .fetch_optional(conn)
    .await
    .map_err(|_| ApiError::database())?;
    Ok(claimed.is_some())
}

fn trigger_not_found() -> ApiError {
    not_found("TRIGGER_NOT_FOUND", "The trigger was not found.")
}

/// One trigger of the actor, locked until the transaction ends, or 404.
async fn lock_owned_trigger(
    conn: &mut PgConnection,
    actor: &DeskActor,
    trigger_id: Uuid,
) -> Result<StoredTrigger, ApiError> {
    let sql = format!(
        "SELECT {TRIGGER_COLUMNS} FROM public.desk_proactive_triggers t \
         WHERE t.id = $1 AND t.user_id = $2 AND t.organization_id = $3 FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(trigger_id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())?;
    row.as_ref()
        .map(trigger_from_row)
        .transpose()?
        .ok_or_else(trigger_not_found)
}

// ---- routes ------------------------------------------------------------------

pub fn user_routes() -> Router<DeskRuntime> {
    Router::new()
        .route(TRIGGERS, get(list_triggers).post(create_trigger))
        .route(
            TRIGGER,
            axum::routing::patch(update_trigger).delete(delete_trigger),
        )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TriggerInput {
    kind: TriggerKind,
    config: Value,
    enabled: Option<bool>,
    cooldown_seconds: Option<i32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TriggerUpdate {
    config: Option<Value>,
    enabled: Option<bool>,
    cooldown_seconds: Option<i32>,
}

async fn list_triggers(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        TRIGGERS,
        Gate::ActiveTrader,
        |tx| Box::pin(list_triggers_in(tx)),
    )
    .await;
    respond(result)
}

async fn list_triggers_in(tx: &mut AuthenticatedTransaction<'_>) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let sql = format!(
        "SELECT {TRIGGER_COLUMNS} FROM public.desk_proactive_triggers t \
         WHERE t.user_id = $1 AND t.organization_id = $2 \
         ORDER BY t.created_at DESC, t.id DESC LIMIT $3"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(MAX_TRIGGERS_PER_USER)
        .fetch_all(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    let triggers = rows
        .iter()
        .map(|row| trigger_from_row(row).map(|trigger| trigger.to_json()))
        .collect::<Result<Vec<Value>, ApiError>>()?;
    Ok(json!({"triggers": triggers}))
}

async fn create_trigger(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<TriggerInput>(request).await;
    let policy = runtime.app.policy.clone();
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        TRIGGERS,
        Gate::ActiveTrader,
        move |tx| Box::pin(create_trigger_in(tx, parsed, policy)),
    )
    .await;
    created(result)
}

/// The user's row lock of the authenticated transaction serializes the
/// limit check with the insert, so concurrent creates cannot pass the limit.
async fn create_trigger_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<TriggerInput, ApiError>,
    policy: std::sync::Arc<MarketPolicy>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let input = parsed?;
    let config = validate_config(input.kind, &input.config, &policy)?;
    let cooldown = check_cooldown(input.cooldown_seconds.unwrap_or(DEFAULT_COOLDOWN_SECONDS))?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.desk_proactive_triggers \
         WHERE user_id = $1 AND organization_id = $2",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_one(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    if count >= MAX_TRIGGERS_PER_USER {
        return Err(conflict(
            "TRIGGER_LIMIT",
            "Delete a trigger before you add another; the limit is 20.",
        ));
    }
    let sql = format!(
        "INSERT INTO public.desk_proactive_triggers AS t \
         (id, user_id, organization_id, kind, config, enabled, cooldown_seconds) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {TRIGGER_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(Uuid::new_v4())
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(input.kind.as_str())
        .bind(&config)
        .bind(input.enabled.unwrap_or(true))
        .bind(cooldown)
        .fetch_one(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    let trigger = trigger_from_row(&row)?.to_json();
    let event = user_event(
        &actor,
        AuditKind::TriggerCreated,
        json!({"trigger": trigger}),
    );
    append_audit(tx.connection(), event).await?;
    Ok(json!({"trigger": trigger}))
}

async fn update_trigger(
    State(runtime): State<DeskRuntime>,
    Path(trigger_id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<TriggerUpdate>(request).await;
    let policy = runtime.app.policy.clone();
    let result = authenticated(
        &runtime,
        &headers,
        "PATCH",
        TRIGGER,
        Gate::ActiveTrader,
        move |tx| Box::pin(update_trigger_in(tx, trigger_id, parsed, policy)),
    )
    .await;
    respond(result)
}

async fn update_trigger_in(
    tx: &mut AuthenticatedTransaction<'_>,
    trigger_id: Uuid,
    parsed: Result<TriggerUpdate, ApiError>,
    policy: std::sync::Arc<MarketPolicy>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let update = parsed?;
    let stored = lock_owned_trigger(tx.connection(), &actor, trigger_id).await?;
    let config = match &update.config {
        Some(config) => validate_config(stored.kind, config, &policy)?,
        None => stored.config.clone(),
    };
    let cooldown = match update.cooldown_seconds {
        Some(seconds) => check_cooldown(seconds)?,
        None => stored.cooldown_seconds,
    };
    let enabled = update.enabled.unwrap_or(stored.enabled);
    let sql = format!(
        "UPDATE public.desk_proactive_triggers AS t \
         SET config = $2, enabled = $3, cooldown_seconds = $4, updated_at = now() \
         WHERE t.id = $1 RETURNING {TRIGGER_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(trigger_id)
        .bind(&config)
        .bind(enabled)
        .bind(cooldown)
        .fetch_one(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    let trigger = trigger_from_row(&row)?.to_json();
    let event = user_event(
        &actor,
        AuditKind::TriggerUpdated,
        json!({"trigger": trigger, "previous": stored.to_json()}),
    );
    append_audit(tx.connection(), event).await?;
    Ok(json!({"trigger": trigger}))
}

/// The route reads no body, so an empty body and a JSON body are both accepted.
async fn delete_trigger(
    State(runtime): State<DeskRuntime>,
    Path(trigger_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "DELETE",
        TRIGGER,
        Gate::ActiveTrader,
        move |tx| Box::pin(delete_trigger_in(tx, trigger_id)),
    )
    .await;
    respond(result)
}

async fn delete_trigger_in(
    tx: &mut AuthenticatedTransaction<'_>,
    trigger_id: Uuid,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let stored = lock_owned_trigger(tx.connection(), &actor, trigger_id).await?;
    sqlx::query("DELETE FROM public.desk_proactive_triggers WHERE id = $1")
        .bind(trigger_id)
        .execute(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    let deleted = stored.to_json();
    let event = user_event(
        &actor,
        AuditKind::TriggerDeleted,
        json!({"trigger": deleted}),
    );
    append_audit(tx.connection(), event).await?;
    Ok(json!({"deleted": deleted}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    fn policy() -> MarketPolicy {
        serde_json::from_str(include_str!("../../../../deploy/rust/market-policy.json")).unwrap()
    }

    fn market(policy: &MarketPolicy) -> (String, String) {
        (
            policy.products[0].code.clone(),
            policy.points[0].name.clone(),
        )
    }

    #[test]
    fn every_kind_keeps_its_contract_spelling() {
        for kind in TriggerKind::ALL {
            assert_eq!(TriggerKind::parse(kind.as_str()), Some(kind));
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(kind.as_str()));
        }
        assert_eq!(TriggerKind::parse("price_drop"), None);
    }

    #[test]
    fn price_triggers_need_a_catalog_market_and_a_bounded_threshold() {
        let policy = policy();
        let (product, point) = market(&policy);
        let config = json!({
            "market_product": product,
            "delivery_point": format!(" {point} "),
            "threshold_usd_per_mt": "748.50",
        });
        for kind in [TriggerKind::PriceBelow, TriggerKind::PriceAbove] {
            let stored = validate_config(kind, &config, &policy).unwrap();
            assert_eq!(stored["delivery_point"], json!(point));
            assert_eq!(stored["threshold_usd_per_mt"], "748.5");
        }
        for threshold in ["0", "-1", "100000.01", "7e2", "abc", ""] {
            let bad = json!({"market_product": product, "delivery_point": point,
                "threshold_usd_per_mt": threshold});
            let refused = validate_config(TriggerKind::PriceBelow, &bad, &policy).unwrap_err();
            assert_eq!(
                refused.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{threshold}"
            );
        }
        let top = json!({"market_product": product, "delivery_point": point,
            "threshold_usd_per_mt": "100000"});
        assert!(validate_config(TriggerKind::PriceAbove, &top, &policy).is_ok());
        let unknown_point = json!({"market_product": product, "delivery_point": "Atlantis",
            "threshold_usd_per_mt": "700"});
        assert!(validate_config(TriggerKind::PriceBelow, &unknown_point, &policy).is_err());
        let unknown_product = json!({"market_product": "NOT_A_PRODUCT", "delivery_point": point,
            "threshold_usd_per_mt": "700"});
        assert!(validate_config(TriggerKind::PriceBelow, &unknown_product, &policy).is_err());
    }

    #[test]
    fn each_kind_refuses_keys_of_other_kinds_and_numbers() {
        let policy = policy();
        let (product, point) = market(&policy);
        let savings = json!({"market_product": product, "min_savings_usd_per_mt": "12"});
        assert!(validate_config(TriggerKind::CompliantSavings, &savings, &policy).is_ok());
        let with_hub = json!({"market_product": product, "delivery_point": point,
            "min_savings_usd_per_mt": "12"});
        assert!(validate_config(TriggerKind::CompliantSavings, &with_hub, &policy).is_err());
        let demand = json!({"market_product": product, "delivery_point": point,
            "min_quantity_mt": "500"});
        assert!(validate_config(TriggerKind::BidDemand, &demand, &policy).is_ok());
        let number = json!({"market_product": product, "delivery_point": point,
            "min_quantity_mt": 500});
        assert!(validate_config(TriggerKind::BidDemand, &number, &policy).is_err());
        let missing = json!({"market_product": product});
        assert!(validate_config(TriggerKind::BidDemand, &missing, &policy).is_err());
        for kind in [TriggerKind::MatchApproval, TriggerKind::MorningBrief] {
            assert_eq!(
                validate_config(kind, &json!({}), &policy).unwrap(),
                json!({})
            );
            assert!(validate_config(kind, &json!({"market_product": product}), &policy).is_err());
        }
        assert!(validate_config(TriggerKind::MorningBrief, &json!([]), &policy).is_err());
    }

    #[test]
    fn the_threshold_reads_the_key_of_the_kind() {
        let now = Utc::now();
        let trigger = StoredTrigger {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            organization_id: Uuid::nil(),
            kind: TriggerKind::BidDemand,
            config: json!({"market_product": "P", "delivery_point": "H", "min_quantity_mt": "500.5"}),
            enabled: true,
            cooldown_seconds: 60,
            last_fired_at: None,
            created_at: now,
            updated_at: now,
        };
        assert_eq!(trigger.threshold(), Some(Decimal::new(5005, 1)));
        assert_eq!(trigger.market_product(), Some("P"));
        assert_eq!(trigger.delivery_point(), Some("H"));
        let brief = StoredTrigger {
            kind: TriggerKind::MorningBrief,
            config: json!({}),
            ..trigger
        };
        assert_eq!(brief.threshold(), None);
        assert_eq!(brief.to_json()["kind"], "morning_brief");
    }

    #[test]
    fn cooldowns_are_bounded_and_elapse_at_their_end() {
        assert!(check_cooldown(59).is_err());
        assert_eq!(check_cooldown(60).unwrap(), 60);
        assert_eq!(check_cooldown(604_800).unwrap(), 604_800);
        assert!(check_cooldown(604_801).is_err());
        let now = Utc::now();
        assert!(cooldown_elapsed(None, 1_800, now));
        let fired = now - Duration::seconds(1_800);
        assert!(cooldown_elapsed(Some(fired), 1_800, now));
        assert!(!cooldown_elapsed(Some(fired), 1_801, now));
        assert!(!cooldown_elapsed(Some(now), 60, now));
    }
}
