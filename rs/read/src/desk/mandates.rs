//! Buyer mandates and supplier quote rules: their terms, storage and routes.
//!
//! A mandate lets the mandate engine (`desk::policy`) place orders for the
//! user inside fixed bounds: one market (`rules.market_product` and
//! `rules.delivery_point`), a largest order, a daily total, a price bound and
//! an expiry. A buyer has buyer mandates only and a supplier has supplier
//! quote rules only.
//!
//! Every change that widens what the engine may do is signed with the user's
//! passkey when the user has one (`desk::webauthn`): a create is bound to the
//! SHA-256 digest of its canonical terms (`create-mandate:<digest>`), a
//! resume to `resume-mandate:<id>`, and a revoke to `revoke-mandate:<id>`. A
//! pause only narrows what the engine may do, so it is never signed.
//!
//! A create is idempotent by `(user_id, client_request_id)`: the mandate id
//! is derived from that pair, so a retry with the same terms gets the stored
//! mandate, and a retry with other terms is refused. The replay is checked
//! before the checks of a new mandate, so a retry after the expiry check
//! would fail (for example, near the end of the mandate) still gets it.
use std::sync::Arc;

use axum::{
    Router,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::artifacts::{MandateKind, MandateStatus};
use super::audit::AuditKind;
use super::orchestrator::DeskRuntime;
use super::proactive::scan::ScanCursor;
use super::routes::{
    Gate, QueryResult, append_audit, authenticated, desk_actor, page_limit, query_value, user_event,
};
use super::webauthn::{
    StepUp, StepUpPurpose, WebAuthnAssertion, WebAuthnSettings, require_step_up,
};
use super::{
    DeskActor, DeskRole, amounts, conflict, invalid_request, is_bounded_text, not_found, refusal,
};
use crate::{ApiError, MarketPolicy, auth::AuthenticatedTransaction};

pub const MANDATES: &str = "/api/desk/mandates";
pub const MANDATE: &str = "/api/desk/mandates/{mandate_id}";
pub const MANDATE_REVOKE: &str = "/api/desk/mandates/{mandate_id}/revoke";

/// The schema bounds of a mandate.
const MAX_ORDER_QTY_MT: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);
const MAX_DAILY_QTY_MT: Decimal = Decimal::from_parts(500_000, 0, 0, false, 0);
const MAX_PRICE_USD: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);
/// The largest spread over the index, either way, in USD per tonne.
const MAX_SPREAD_USD: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);
/// The longest label, as the schema check.
const MAX_LABEL_CHARS: usize = 120;
/// A mandate expires at most this many days after its creation.
const MAX_LIFETIME_DAYS: i64 = 366;
/// A new mandate must be valid for at least this long.
const MIN_LIFETIME_SECONDS: i64 = 60;
/// The most active or paused mandates of one user.
const MAX_LIVE_MANDATES: i64 = 20;
/// The longest catalog code or point name that a rule may hold.
const MAX_RULE_CHARS: usize = 120;
/// ASCII `DMND`: serializes the creates of one derived mandate id.
const MANDATE_LOCK_SPACE: i32 = i32::from_be_bytes(*b"DMND");

// ---- terms -------------------------------------------------------------------

/// The wire spelling of a mandate kind.
pub fn kind_text(kind: MandateKind) -> &'static str {
    match kind {
        MandateKind::BuyerMandate => "buyer_mandate",
        MandateKind::SupplierQuoteRule => "supplier_quote_rule",
    }
}

fn parse_kind(text: &str) -> Option<MandateKind> {
    match text {
        "buyer_mandate" => Some(MandateKind::BuyerMandate),
        "supplier_quote_rule" => Some(MandateKind::SupplierQuoteRule),
        _ => None,
    }
}

/// The only mandate kind of each role.
pub fn kind_for_role(role: DeskRole) -> MandateKind {
    match role {
        DeskRole::Buyer => MandateKind::BuyerMandate,
        DeskRole::Supplier => MandateKind::SupplierQuoteRule,
    }
}

/// The body of `POST /api/desk/mandates`. The text fields are kept as the
/// client sent them, because the passkey challenge of a create is bound to
/// the digest of exactly these values.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MandateInput {
    pub kind: MandateKind,
    pub label: String,
    pub rules: Value,
    pub max_order_qty_mt: String,
    pub max_daily_qty_mt: String,
    #[serde(default)]
    pub max_price_usd: Option<String>,
    #[serde(default)]
    pub spread_over_index_usd: Option<String>,
    #[serde(default)]
    pub last_look_threshold_mt: Option<String>,
    pub expires_at: String,
    /// Idempotency only; not a term and not part of the digest.
    pub client_request_id: Uuid,
    #[serde(default)]
    pub webauthn_assertion: Option<WebAuthnAssertion>,
}

/// The checked terms of a new mandate.
#[derive(Clone, Debug, PartialEq)]
pub struct MandateTerms {
    pub kind: MandateKind,
    pub label: String,
    pub market_product: String,
    pub delivery_point: String,
    pub max_order_qty: Decimal,
    pub max_daily_qty: Decimal,
    pub max_price: Option<Decimal>,
    pub spread_over_index: Option<Decimal>,
    pub last_look_threshold: Option<Decimal>,
    /// Whole seconds.
    pub expires_at: DateTime<Utc>,
}

impl MandateInput {
    /// The canonical terms that the client's passkey challenge names: every
    /// term as sent, an absent optional limit as null, no request id.
    pub fn canonical_terms(&self) -> Value {
        json!({
            "kind": kind_text(self.kind),
            "label": self.label,
            "rules": self.rules,
            "max_order_qty_mt": self.max_order_qty_mt,
            "max_daily_qty_mt": self.max_daily_qty_mt,
            "max_price_usd": self.max_price_usd,
            "spread_over_index_usd": self.spread_over_index_usd,
            "last_look_threshold_mt": self.last_look_threshold_mt,
            "expires_at": self.expires_at,
        })
    }

    /// The lowercase hex SHA-256 of the canonical terms: keys sorted at every
    /// level, compact JSON, UTF-8. The client computes the same digest.
    pub fn terms_digest(&self) -> Result<String, ApiError> {
        crate::market::terms::digest_terms(&self.canonical_terms())
            .map_err(|_| ApiError::internal())
    }

    /// Check the terms for a user of `role` at `now`.
    pub fn validate(
        &self,
        role: DeskRole,
        policy: &MarketPolicy,
        now: DateTime<Utc>,
    ) -> Result<MandateTerms, ApiError> {
        if self.kind != kind_for_role(role) {
            return Err(refusal(
                StatusCode::FORBIDDEN,
                "MANDATE_KIND_NOT_ALLOWED",
                "Buyers create buyer mandates and suppliers create quote rules.",
            ));
        }
        if !is_bounded_text(&self.label, MAX_LABEL_CHARS) {
            return Err(invalid_request("A mandate label has 1 to 120 characters."));
        }
        let (market_product, delivery_point) = checked_rules(&self.rules, policy)?;
        let max_order_qty =
            amounts::parse_bounded(&self.max_order_qty_mt, Decimal::ZERO, MAX_ORDER_QTY_MT)
                .ok_or_else(|| {
                    invalid_request("max_order_qty_mt is above 0 and at most 100000.")
                })?;
        let max_daily_qty =
            amounts::parse_bounded(&self.max_daily_qty_mt, Decimal::ZERO, MAX_DAILY_QTY_MT)
                .ok_or_else(|| {
                    invalid_request("max_daily_qty_mt is above 0 and at most 500000.")
                })?;
        if max_order_qty > max_daily_qty {
            return Err(invalid_request(
                "max_order_qty_mt cannot be above max_daily_qty_mt.",
            ));
        }
        let max_price = optional_decimal(self.max_price_usd.as_deref(), "max_price_usd")?;
        let spread_over_index = optional_decimal(
            self.spread_over_index_usd.as_deref(),
            "spread_over_index_usd",
        )?;
        let last_look_threshold = optional_decimal(
            self.last_look_threshold_mt.as_deref(),
            "last_look_threshold_mt",
        )?;
        check_price_bounds(self.kind, max_price, spread_over_index)?;
        if let Some(threshold) = last_look_threshold
            && (threshold <= Decimal::ZERO || threshold > MAX_ORDER_QTY_MT)
        {
            return Err(invalid_request(
                "last_look_threshold_mt is above 0 and at most 100000.",
            ));
        }
        let expires_at = checked_expiry(&self.expires_at, now)?;
        Ok(MandateTerms {
            kind: self.kind,
            label: self.label.trim().to_owned(),
            market_product,
            delivery_point,
            max_order_qty,
            max_daily_qty,
            max_price,
            spread_over_index,
            last_look_threshold,
            expires_at,
        })
    }
}

/// A buyer mandate needs a price cap; its spread over the index is an
/// optional second cap. A supplier quote rule sells at or above the index
/// plus its spread, which it needs, and has no price cap.
fn check_price_bounds(
    kind: MandateKind,
    max_price: Option<Decimal>,
    spread_over_index: Option<Decimal>,
) -> Result<(), ApiError> {
    if let Some(spread) = spread_over_index
        && spread.abs() > MAX_SPREAD_USD
    {
        return Err(invalid_request(
            "spread_over_index_usd is at most 100000 either way.",
        ));
    }
    match kind {
        MandateKind::BuyerMandate => {
            let price =
                max_price.ok_or_else(|| invalid_request("A buyer mandate needs max_price_usd."))?;
            if price <= Decimal::ZERO || price > MAX_PRICE_USD {
                return Err(invalid_request(
                    "max_price_usd is above 0 and at most 100000.",
                ));
            }
        }
        MandateKind::SupplierQuoteRule => {
            if max_price.is_some() {
                return Err(invalid_request(
                    "A supplier quote rule has no max_price_usd; set spread_over_index_usd.",
                ));
            }
            if spread_over_index.is_none() {
                return Err(invalid_request(
                    "A supplier quote rule needs spread_over_index_usd.",
                ));
            }
        }
    }
    Ok(())
}

fn optional_decimal(text: Option<&str>, field: &str) -> Result<Option<Decimal>, ApiError> {
    match text {
        None => Ok(None),
        Some(text) => amounts::parse_exact(text)
            .map(Some)
            .ok_or_else(|| invalid_request(&format!("Use exact decimal text for {field}."))),
    }
}

/// `rules` is `{ "market_product": <catalog code>, "delivery_point": <catalog
/// point> }`: both are required and no other key is allowed.
fn checked_rules(rules: &Value, policy: &MarketPolicy) -> Result<(String, String), ApiError> {
    let invalid = || {
        invalid_request("rules has a catalog market_product and delivery_point and no other key.")
    };
    let map = rules.as_object().ok_or_else(invalid)?;
    if map
        .keys()
        .any(|key| key != "market_product" && key != "delivery_point")
    {
        return Err(invalid());
    }
    let text = |key: &str| {
        map.get(key)
            .and_then(Value::as_str)
            .filter(|value| is_bounded_text(value, MAX_RULE_CHARS))
            .map(str::to_owned)
            .ok_or_else(invalid)
    };
    let market_product = text("market_product")?;
    let delivery_point = text("delivery_point")?;
    let known_product = policy
        .products
        .iter()
        .any(|product| product.code == market_product);
    let known_point = policy
        .points
        .iter()
        .any(|point| point.name == delivery_point);
    if !known_product || !known_point {
        return Err(invalid_request("The mandate market is not in the catalog."));
    }
    Ok((market_product, delivery_point))
}

/// An RFC 3339 expiry after the shortest lifetime and within the longest,
/// truncated to whole seconds.
fn checked_expiry(text: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, ApiError> {
    let parsed = DateTime::parse_from_rfc3339(text)
        .map_err(|_| invalid_request("expires_at is an RFC 3339 time."))?
        .with_timezone(&Utc);
    let whole = DateTime::from_timestamp(parsed.timestamp(), 0)
        .ok_or_else(|| invalid_request("expires_at is an RFC 3339 time."))?;
    if whole <= now + Duration::seconds(MIN_LIFETIME_SECONDS)
        || whole > now + Duration::days(MAX_LIFETIME_DAYS)
    {
        return Err(invalid_request(
            "expires_at is in the future and at most 366 days away.",
        ));
    }
    Ok(whole)
}

/// The id of the mandate that one create request makes. A retry of the same
/// request (same user, same `client_request_id`) names the same mandate.
pub fn mandate_id_for(user_id: Uuid, client_request_id: Uuid) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(b"verdaxis-desk-mandate\0");
    hasher.update(user_id.as_bytes());
    hasher.update(client_request_id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 9562 version 8 (custom) and the RFC 4122 variant.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// The passkey step-up targets of the mandate changes, as the client names them.
pub fn create_target(terms_digest: &str) -> String {
    format!("create-mandate:{terms_digest}")
}

pub fn resume_target(mandate_id: Uuid) -> String {
    format!("resume-mandate:{mandate_id}")
}

pub fn revoke_target(mandate_id: Uuid) -> String {
    format!("revoke-mandate:{mandate_id}")
}

// ---- storage -----------------------------------------------------------------

/// The columns of a stored mandate `m`. `past_expiry` uses the database clock.
pub const MANDATE_COLUMNS: &str = "m.id, m.user_id, m.organization_id, m.kind, m.label, \
     m.rules, m.max_order_qty_mt::text AS max_order, m.max_daily_qty_mt::text AS max_daily, \
     m.max_price_usd::text AS max_price, m.spread_over_index_usd::text AS spread, \
     m.last_look_threshold_mt::text AS last_look, m.expires_at, m.status, m.terms_digest, \
     m.created_at, m.updated_at, (m.expires_at <= now()) AS past_expiry";

/// One stored mandate.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredMandate {
    pub id: Uuid,
    pub user_id: Uuid,
    pub organization_id: Uuid,
    pub kind: MandateKind,
    pub label: String,
    pub rules: Value,
    pub max_order_qty: Decimal,
    pub max_daily_qty: Decimal,
    pub max_price: Option<Decimal>,
    pub spread_over_index: Option<Decimal>,
    pub last_look_threshold: Option<Decimal>,
    pub expires_at: DateTime<Utc>,
    /// The stored status; see [`StoredMandate::status`].
    pub stored_status: MandateStatus,
    pub past_expiry: bool,
    pub terms_digest: String,
    pub created_at: DateTime<Utc>,
    /// The time of the last status change: the engine places its orders
    /// with this as the issuance time, so a later revocation of the user's
    /// credentials stops the mandate.
    pub updated_at: DateTime<Utc>,
}

impl StoredMandate {
    /// The scan position of this mandate in the engine's passes.
    pub fn scan_cursor(&self) -> ScanCursor {
        ScanCursor {
            created_at: self.created_at,
            id: self.id,
        }
    }

    /// The status that the user sees: an active or paused mandate past its
    /// expiry is expired.
    pub fn status(&self) -> MandateStatus {
        let live = matches!(
            self.stored_status,
            MandateStatus::Active | MandateStatus::Paused
        );
        if live && self.past_expiry {
            return MandateStatus::Expired;
        }
        self.stored_status
    }

    pub fn market_product(&self) -> &str {
        self.rules["market_product"].as_str().unwrap_or_default()
    }

    pub fn delivery_point(&self) -> &str {
        self.rules["delivery_point"].as_str().unwrap_or_default()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": kind_text(self.kind),
            "label": self.label,
            "rules": self.rules,
            "max_order_qty_mt": amounts::plain_text(self.max_order_qty),
            "max_daily_qty_mt": amounts::plain_text(self.max_daily_qty),
            "max_price_usd": self.max_price.map(amounts::money_text),
            "spread_over_index_usd": self.spread_over_index.map(amounts::money_text),
            "last_look_threshold_mt": self.last_look_threshold.map(amounts::plain_text),
            "expires_at": self.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            "status": status_text(self.status()),
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

pub fn status_text(status: MandateStatus) -> &'static str {
    match status {
        MandateStatus::Proposed => "proposed",
        MandateStatus::Active => "active",
        MandateStatus::Paused => "paused",
        MandateStatus::Revoked => "revoked",
        MandateStatus::Expired => "expired",
    }
}

fn parse_status(text: &str) -> Option<MandateStatus> {
    match text {
        "active" => Some(MandateStatus::Active),
        "paused" => Some(MandateStatus::Paused),
        "revoked" => Some(MandateStatus::Revoked),
        "expired" => Some(MandateStatus::Expired),
        _ => None,
    }
}

pub fn mandate_from_row(row: &sqlx::postgres::PgRow) -> Result<StoredMandate, ApiError> {
    let read = |_| ApiError::database();
    let decimal = |text: String| amounts::parse_exact(&text).ok_or_else(ApiError::internal);
    let optional = |text: Option<String>| text.map(decimal).transpose();
    let kind: String = row.try_get("kind").map_err(read)?;
    let status: String = row.try_get("status").map_err(read)?;
    Ok(StoredMandate {
        id: row.try_get("id").map_err(read)?,
        user_id: row.try_get("user_id").map_err(read)?,
        organization_id: row.try_get("organization_id").map_err(read)?,
        kind: parse_kind(&kind).ok_or_else(ApiError::internal)?,
        label: row.try_get("label").map_err(read)?,
        rules: row.try_get("rules").map_err(read)?,
        max_order_qty: decimal(row.try_get("max_order").map_err(read)?)?,
        max_daily_qty: decimal(row.try_get("max_daily").map_err(read)?)?,
        max_price: optional(row.try_get("max_price").map_err(read)?)?,
        spread_over_index: optional(row.try_get("spread").map_err(read)?)?,
        last_look_threshold: optional(row.try_get("last_look").map_err(read)?)?,
        expires_at: row.try_get("expires_at").map_err(read)?,
        stored_status: parse_status(&status).ok_or_else(ApiError::internal)?,
        past_expiry: row.try_get("past_expiry").map_err(read)?,
        terms_digest: row.try_get("terms_digest").map_err(read)?,
        created_at: row.try_get("created_at").map_err(read)?,
        updated_at: row.try_get("updated_at").map_err(read)?,
    })
}

/// The actor's mandates, newest first.
pub async fn list_mandates(
    conn: &mut PgConnection,
    actor: &DeskActor,
    limit: i64,
) -> Result<Vec<StoredMandate>, ApiError> {
    let sql = format!(
        "SELECT {MANDATE_COLUMNS} FROM public.desk_mandates m \
         WHERE m.user_id = $1 AND m.organization_id = $2 \
         ORDER BY m.created_at DESC, m.id DESC LIMIT $3"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(limit)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::database())?;
    rows.iter().map(mandate_from_row).collect()
}

/// One mandate of the actor, locked until the caller's transaction ends.
pub async fn lock_owned_mandate(
    conn: &mut PgConnection,
    actor: &DeskActor,
    id: Uuid,
) -> Result<Option<StoredMandate>, ApiError> {
    let sql = format!(
        "SELECT {MANDATE_COLUMNS} FROM public.desk_mandates m \
         WHERE m.id = $1 AND m.user_id = $2 AND m.organization_id = $3 FOR UPDATE OF m"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())?;
    row.as_ref().map(mandate_from_row).transpose()
}

/// One mandate by id with any owner, locked: a create checks whether its
/// derived id is taken.
async fn lock_mandate(
    conn: &mut PgConnection,
    id: Uuid,
) -> Result<Option<StoredMandate>, ApiError> {
    let sql = format!(
        "SELECT {MANDATE_COLUMNS} FROM public.desk_mandates m WHERE m.id = $1 FOR UPDATE OF m"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())?;
    row.as_ref().map(mandate_from_row).transpose()
}

/// Every active, unexpired mandate whose owner is an approved, current
/// buyer or supplier of the mandate's organization, with that owner, in
/// `(created_at, id)` order: strictly after `after` and at or before
/// `through` (an absent bound is open), at most `limit`. The mandate engine
/// reads this list a page at a time and continues after the last mandate
/// that it evaluated.
pub async fn active_mandates(
    conn: &mut PgConnection,
    after: Option<ScanCursor>,
    through: Option<ScanCursor>,
    limit: i64,
) -> Result<Vec<(DeskActor, StoredMandate)>, ApiError> {
    let sql = format!(
        "SELECT {MANDATE_COLUMNS}, u.role::text AS owner_role FROM public.desk_mandates m \
         JOIN public.users u ON u.id = m.user_id AND u.organization_id = m.organization_id \
         WHERE m.status = 'active' AND m.expires_at > now() \
         AND u.status::text = 'APPROVED' AND u.offboarded_at IS NULL \
         AND u.role::text IN ('BUYER', 'SUPPLIER') \
         AND ($1::timestamptz IS NULL OR (m.created_at, m.id) > ($1::timestamptz, $2::uuid)) \
         AND ($3::timestamptz IS NULL OR (m.created_at, m.id) <= ($3::timestamptz, $4::uuid)) \
         ORDER BY m.created_at, m.id LIMIT $5"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(after.map(|cursor| cursor.created_at))
        .bind(after.map(|cursor| cursor.id))
        .bind(through.map(|cursor| cursor.created_at))
        .bind(through.map(|cursor| cursor.id))
        .bind(limit)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::database())?;
    let mut mandates = Vec::with_capacity(rows.len());
    for row in &rows {
        let mandate = mandate_from_row(row)?;
        let role: String = row
            .try_get("owner_role")
            .map_err(|_| ApiError::database())?;
        let role = DeskRole::from_user_role(Some(&role)).ok_or_else(ApiError::internal)?;
        let actor = DeskActor {
            user_id: mandate.user_id,
            organization_id: mandate.organization_id,
            role,
        };
        mandates.push((actor, mandate));
    }
    Ok(mandates)
}

fn mandate_not_found() -> ApiError {
    not_found("MANDATE_NOT_FOUND", "The mandate was not found.")
}

/// The lowercase hex SHA-256 of a challenge id, kept as the evidence that a
/// passkey signed the mandate change.
fn challenge_hash(step_up: &StepUp, assertion: Option<&WebAuthnAssertion>) -> Option<String> {
    match (step_up, assertion) {
        (StepUp::Verified { .. }, Some(assertion)) => {
            let digest = Sha256::digest(assertion.challenge_id.as_bytes());
            Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
        }
        _ => None,
    }
}

// ---- routes ------------------------------------------------------------------

pub fn user_routes() -> Router<DeskRuntime> {
    Router::new()
        .route(MANDATES, get(list).post(create))
        .route(MANDATE, patch(set_status))
        .route(MANDATE_REVOKE, post(revoke))
}

fn with_status(result: Result<(StatusCode, Value), Response>) -> Response {
    match result {
        Ok((status, value)) => (status, axum::Json(value)).into_response(),
        Err(response) => response,
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<i64>,
}

async fn list(
    State(runtime): State<DeskRuntime>,
    query: QueryResult<ListQuery>,
    headers: HeaderMap,
) -> Response {
    let query = query_value(query);
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        MANDATES,
        Gate::ActiveTrader,
        move |tx| Box::pin(list_in(tx, query)),
    )
    .await;
    super::routes::respond(result)
}

async fn list_in(
    tx: &mut AuthenticatedTransaction<'_>,
    query: Result<ListQuery, ApiError>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let limit = page_limit(query?.limit)?;
    let mandates = list_mandates(tx.connection(), &actor, limit).await?;
    let items: Vec<Value> = mandates.iter().map(StoredMandate::to_json).collect();
    Ok(json!({"mandates": items}))
}

async fn create(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = super::routes::body::<MandateInput>(request).await;
    let policy = runtime.app.policy.clone();
    let settings = WebAuthnSettings::from_app(&runtime.app);
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        MANDATES,
        Gate::ActiveTrader,
        move |tx| Box::pin(create_in(tx, parsed, policy, settings)),
    )
    .await;
    with_status(result)
}

async fn create_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<MandateInput, ApiError>,
    policy: Arc<MarketPolicy>,
    settings: Option<WebAuthnSettings>,
) -> Result<(StatusCode, Value), ApiError> {
    let actor = desk_actor(tx)?;
    let input = parsed?;
    let digest = input.terms_digest()?;
    let id = mandate_id_for(actor.user_id, input.client_request_id);
    let conn = tx.connection();
    sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2::text))")
        .bind(MANDATE_LOCK_SPACE)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
    if let Some(stored) = lock_mandate(&mut *conn, id).await? {
        let same_request = stored.user_id == actor.user_id
            && stored.organization_id == actor.organization_id
            && stored.terms_digest == digest;
        if !same_request {
            return Err(conflict(
                "MANDATE_REQUEST_CONFLICT",
                "This request id was used for other mandate terms.",
            ));
        }
        return Ok((StatusCode::OK, json!({"mandate": stored.to_json()})));
    }
    // Only a new mandate is checked against the clock and the catalog.
    let terms = input.validate(actor.role, &policy, Utc::now())?;
    let step_up = require_step_up(
        &mut *conn,
        settings.as_ref(),
        actor.user_id,
        StepUpPurpose::ActivateMandate,
        &create_target(&digest),
        input.webauthn_assertion.as_ref(),
    )
    .await?;
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.desk_mandates WHERE user_id = $1 AND organization_id = $2 \
         AND status IN ('active', 'paused') AND expires_at > now()",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    if live >= MAX_LIVE_MANDATES {
        return Err(conflict(
            "MANDATE_LIMIT",
            "Revoke a mandate before you create another.",
        ));
    }
    let rules = json!({
        "market_product": terms.market_product,
        "delivery_point": terms.delivery_point,
    });
    let sql = format!(
        "INSERT INTO public.desk_mandates AS m (id, user_id, organization_id, kind, label, rules, \
         max_order_qty_mt, max_daily_qty_mt, max_price_usd, spread_over_index_usd, \
         last_look_threshold_mt, expires_at, status, terms_digest, passkey_challenge_hash) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 'active', $13, $14) \
         RETURNING {MANDATE_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(kind_text(terms.kind))
        .bind(&terms.label)
        .bind(&rules)
        .bind(terms.max_order_qty)
        .bind(terms.max_daily_qty)
        .bind(terms.max_price)
        .bind(terms.spread_over_index)
        .bind(terms.last_look_threshold)
        .bind(terms.expires_at)
        .bind(&digest)
        .bind(challenge_hash(&step_up, input.webauthn_assertion.as_ref()))
        .fetch_one(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
    let stored = mandate_from_row(&row)?;
    let payload = json!({
        "mandate": stored.to_json(),
        "terms_digest": digest,
        "passkey": matches!(step_up, StepUp::Verified { .. }),
    });
    append_audit(conn, user_event(&actor, AuditKind::MandateCreated, payload)).await?;
    Ok((StatusCode::CREATED, json!({"mandate": stored.to_json()})))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusBody {
    status: String,
    #[serde(default)]
    webauthn_assertion: Option<WebAuthnAssertion>,
}

async fn set_status(
    State(runtime): State<DeskRuntime>,
    Path(mandate_id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let parsed = super::routes::body::<StatusBody>(request).await;
    let settings = WebAuthnSettings::from_app(&runtime.app);
    let result = authenticated(
        &runtime,
        &headers,
        "PATCH",
        MANDATE,
        Gate::ActiveTrader,
        move |tx| Box::pin(set_status_in(tx, mandate_id, parsed, settings)),
    )
    .await;
    super::routes::respond(result)
}

async fn set_status_in(
    tx: &mut AuthenticatedTransaction<'_>,
    mandate_id: Uuid,
    parsed: Result<StatusBody, ApiError>,
    settings: Option<WebAuthnSettings>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let body = parsed?;
    let requested = match body.status.as_str() {
        "active" => MandateStatus::Active,
        "paused" => MandateStatus::Paused,
        _ => return Err(invalid_request("Set status to active or paused.")),
    };
    let conn = tx.connection();
    let stored = lock_owned_mandate(&mut *conn, &actor, mandate_id)
        .await?
        .ok_or_else(mandate_not_found)?;
    let current = stored.status();
    if current == requested {
        return Ok(json!({"mandate": stored.to_json()}));
    }
    match current {
        MandateStatus::Revoked => {
            return Err(conflict("MANDATE_REVOKED", "The mandate is revoked."));
        }
        MandateStatus::Expired => {
            return Err(conflict("MANDATE_EXPIRED", "The mandate has expired."));
        }
        _ => {}
    }
    let kind = if requested == MandateStatus::Active {
        require_step_up(
            &mut *conn,
            settings.as_ref(),
            actor.user_id,
            StepUpPurpose::ActivateMandate,
            &resume_target(mandate_id),
            body.webauthn_assertion.as_ref(),
        )
        .await?;
        AuditKind::MandateResumed
    } else {
        AuditKind::MandatePaused
    };
    let changed = update_status(&mut *conn, mandate_id, requested).await?;
    let payload = json!({"mandate_id": mandate_id, "status": status_text(requested)});
    append_audit(conn, user_event(&actor, kind, payload)).await?;
    Ok(json!({"mandate": changed.to_json()}))
}

async fn update_status(
    conn: &mut PgConnection,
    mandate_id: Uuid,
    status: MandateStatus,
) -> Result<StoredMandate, ApiError> {
    let sql = format!(
        "UPDATE public.desk_mandates AS m SET status = $2, updated_at = now() \
         WHERE m.id = $1 RETURNING {MANDATE_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(mandate_id)
        .bind(status_text(status))
        .fetch_one(conn)
        .await
        .map_err(|_| ApiError::database())?;
    mandate_from_row(&row)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeBody {
    #[serde(default)]
    webauthn_assertion: Option<WebAuthnAssertion>,
}

async fn revoke(
    State(runtime): State<DeskRuntime>,
    Path(mandate_id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let parsed = super::routes::optional_body::<RevokeBody>(request).await;
    let settings = WebAuthnSettings::from_app(&runtime.app);
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        MANDATE_REVOKE,
        Gate::ActiveTrader,
        move |tx| Box::pin(revoke_in(tx, mandate_id, parsed, settings)),
    )
    .await;
    super::routes::respond(result)
}

async fn revoke_in(
    tx: &mut AuthenticatedTransaction<'_>,
    mandate_id: Uuid,
    parsed: Result<RevokeBody, ApiError>,
    settings: Option<WebAuthnSettings>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let body = parsed?;
    let conn = tx.connection();
    let stored = lock_owned_mandate(&mut *conn, &actor, mandate_id)
        .await?
        .ok_or_else(mandate_not_found)?;
    if stored.stored_status == MandateStatus::Revoked {
        return Ok(json!({"mandate": stored.to_json()}));
    }
    require_step_up(
        &mut *conn,
        settings.as_ref(),
        actor.user_id,
        StepUpPurpose::ActivateMandate,
        &revoke_target(mandate_id),
        body.webauthn_assertion.as_ref(),
    )
    .await?;
    let revoked = update_status(&mut *conn, mandate_id, MandateStatus::Revoked).await?;
    let payload = json!({"mandate_id": mandate_id, "status": "revoked"});
    append_audit(conn, user_event(&actor, AuditKind::MandateRevoked, payload)).await?;
    Ok(json!({"mandate": revoked.to_json()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::test_support::product_code;
    use chrono::TimeZone;

    fn policy() -> MarketPolicy {
        serde_json::from_str(include_str!("../../../../deploy/rust/market-policy.json")).unwrap()
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 4, 8, 0, 0).unwrap()
    }

    fn buyer_input() -> MandateInput {
        MandateInput {
            kind: MandateKind::BuyerMandate,
            label: "Singapore methanol".to_owned(),
            rules: json!({
                "market_product": product_code("Methanol", "Bio"),
                "delivery_point": "Singapore",
            }),
            max_order_qty_mt: "500".to_owned(),
            max_daily_qty_mt: "1500".to_owned(),
            max_price_usd: Some("905.50".to_owned()),
            spread_over_index_usd: None,
            last_look_threshold_mt: None,
            expires_at: "2027-01-04T08:00:00.000Z".to_owned(),
            client_request_id: Uuid::from_u128(7),
            webauthn_assertion: None,
        }
    }

    #[test]
    fn the_terms_digest_matches_the_client_canonical_json() {
        let input = buyer_input();
        // The client hashes keys sorted at every level, compact separators,
        // and null for an absent optional limit.
        let product = product_code("Methanol", "Bio");
        let canonical = format!(
            "{{\"expires_at\":\"2027-01-04T08:00:00.000Z\",\"kind\":\"buyer_mandate\",\
             \"label\":\"Singapore methanol\",\"last_look_threshold_mt\":null,\
             \"max_daily_qty_mt\":\"1500\",\"max_order_qty_mt\":\"500\",\
             \"max_price_usd\":\"905.50\",\"rules\":{{\"delivery_point\":\"Singapore\",\
             \"market_product\":\"{product}\"}},\"spread_over_index_usd\":null}}"
        );
        let expected: String = Sha256::digest(canonical.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(input.terms_digest().unwrap(), expected);
        let retry = MandateInput {
            client_request_id: Uuid::from_u128(8),
            ..buyer_input()
        };
        assert_eq!(retry.terms_digest().unwrap(), expected);
        let other_cap = MandateInput {
            max_price_usd: Some("905.51".to_owned()),
            ..buyer_input()
        };
        assert_ne!(other_cap.terms_digest().unwrap(), expected);
        assert_eq!(
            create_target(&expected),
            format!("create-mandate:{expected}")
        );
    }

    #[test]
    fn a_buyer_mandate_is_checked_against_the_role_market_and_bounds() {
        let policy = policy();
        let terms = buyer_input()
            .validate(DeskRole::Buyer, &policy, now())
            .unwrap();
        assert_eq!(terms.max_order_qty, Decimal::new(500, 0));
        assert_eq!(terms.max_price, Some(Decimal::new(90550, 2)));
        assert_eq!(
            terms.expires_at,
            Utc.with_ymd_and_hms(2027, 1, 4, 8, 0, 0).unwrap()
        );
        let refused = buyer_input()
            .validate(DeskRole::Supplier, &policy, now())
            .unwrap_err();
        assert_eq!(refused.detail["code"], "MANDATE_KIND_NOT_ALLOWED");
        let cases = [
            MandateInput {
                max_order_qty_mt: "2000".to_owned(),
                ..buyer_input()
            },
            MandateInput {
                max_price_usd: None,
                ..buyer_input()
            },
            MandateInput {
                max_daily_qty_mt: "500001".to_owned(),
                ..buyer_input()
            },
            MandateInput {
                expires_at: "2026-12-04T08:00:30Z".to_owned(),
                ..buyer_input()
            },
            MandateInput {
                expires_at: "2028-01-04T08:00:00Z".to_owned(),
                ..buyer_input()
            },
            MandateInput {
                rules: json!({"market_product": "UNKNOWN", "delivery_point": "Singapore"}),
                ..buyer_input()
            },
            MandateInput {
                rules: json!({"delivery_point": "Singapore"}),
                ..buyer_input()
            },
            MandateInput {
                rules: json!({
                    "market_product": product_code("Methanol", "Bio"),
                    "delivery_point": "Singapore",
                    "window": "SPOT",
                }),
                ..buyer_input()
            },
            MandateInput {
                last_look_threshold_mt: Some("0".to_owned()),
                ..buyer_input()
            },
        ];
        for case in cases {
            let refused = case.validate(DeskRole::Buyer, &policy, now()).unwrap_err();
            assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{case:?}");
        }
    }

    #[test]
    fn a_supplier_quote_rule_needs_a_spread_and_no_price_cap() {
        let policy = policy();
        let rule = MandateInput {
            kind: MandateKind::SupplierQuoteRule,
            max_price_usd: None,
            spread_over_index_usd: Some("-2.50".to_owned()),
            last_look_threshold_mt: Some("400".to_owned()),
            ..buyer_input()
        };
        let terms = rule.validate(DeskRole::Supplier, &policy, now()).unwrap();
        assert_eq!(terms.spread_over_index, Some(Decimal::new(-250, 2)));
        assert_eq!(terms.last_look_threshold, Some(Decimal::new(400, 0)));
        let without_spread = MandateInput {
            spread_over_index_usd: None,
            ..rule.clone()
        };
        assert!(
            without_spread
                .validate(DeskRole::Supplier, &policy, now())
                .is_err()
        );
        let with_cap = MandateInput {
            max_price_usd: Some("900".to_owned()),
            ..rule
        };
        assert!(
            with_cap
                .validate(DeskRole::Supplier, &policy, now())
                .is_err()
        );
    }

    #[test]
    fn one_request_id_names_one_mandate_per_user() {
        let user = Uuid::from_u128(1);
        let request = Uuid::from_u128(2);
        let id = mandate_id_for(user, request);
        assert_eq!(id, mandate_id_for(user, request));
        assert_ne!(id, mandate_id_for(Uuid::from_u128(3), request));
        assert_ne!(id, mandate_id_for(user, Uuid::from_u128(4)));
        assert_eq!(id.get_version_num(), 8);
        assert_eq!(resume_target(id), format!("resume-mandate:{id}"));
        assert_eq!(revoke_target(id), format!("revoke-mandate:{id}"));
    }

    #[test]
    fn a_live_mandate_past_its_expiry_reads_as_expired() {
        let mandate = StoredMandate {
            id: Uuid::from_u128(1),
            user_id: Uuid::from_u128(2),
            organization_id: Uuid::from_u128(3),
            kind: MandateKind::BuyerMandate,
            label: "Test".to_owned(),
            rules: json!({"market_product": "B100", "delivery_point": "Singapore"}),
            max_order_qty: Decimal::new(500, 0),
            max_daily_qty: Decimal::new(1000, 0),
            max_price: Some(Decimal::new(900, 0)),
            spread_over_index: None,
            last_look_threshold: None,
            expires_at: now(),
            stored_status: MandateStatus::Paused,
            past_expiry: true,
            terms_digest: String::new(),
            created_at: now(),
            updated_at: now(),
        };
        assert_eq!(mandate.status(), MandateStatus::Expired);
        assert_eq!(mandate.to_json()["status"], "expired");
        assert_eq!(mandate.to_json()["max_price_usd"], "900.00");
        let revoked = StoredMandate {
            stored_status: MandateStatus::Revoked,
            ..mandate
        };
        assert_eq!(revoked.status(), MandateStatus::Revoked);
        assert_eq!(revoked.market_product(), "B100");
    }
}
