//! Desk profiles, supply compliance profiles, persistent memory and controls.
//!
//! Every function runs on the caller's connection. A function that writes
//! must run inside the caller's `BEGIN ... READ WRITE` transaction. Every
//! query filters by the actor's user and organization.
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{DeskActor, DeskRole, amounts, invalid_request, is_bounded_text, not_found, refusal};
use crate::{ApiError, MarketPolicy};

/// The daily allowance of a user without a stored profile, in US cents.
pub const DEFAULT_DAILY_BUDGET_CENTS: i32 = 500;
/// The schema bound of `daily_budget_cents`.
pub const MAX_DAILY_BUDGET_CENTS: i32 = 50_000;
/// Each completed or running model turn is charged this many cents against
/// the daily allowance: the default allowance gives 250 turns per UTC day.
pub const TURN_COST_CENTS: i64 = 2;
/// ASCII `DSKB`: the key space of the per-user budget lock. The two-key
/// advisory lock form never shares keys with the one-key form.
const BUDGET_LOCK_SPACE: i32 = i32::from_be_bytes(*b"DSKB");
/// The most preferred hubs or products in one profile.
pub(super) const MAX_PREFERENCES: usize = 8;
/// The largest JSON object in one profile setting.
const MAX_SETTING_BYTES: usize = 8 * 1024;
/// The largest value of one memory fact, as JSON text.
const MAX_FACT_BYTES: usize = 2 * 1024;
/// The most memory facts that one request lists.
pub const MAX_MEMORY_ITEMS: i64 = 100;
/// The most active supply compliance profiles of one supplier.
pub const MAX_SUPPLY_PROFILES: i64 = 50;
/// A carbon intensity above this many gCO2e/MJ is not a fuel value.
const MAX_CARBON_INTENSITY: Decimal = Decimal::from_parts(1_000, 0, 0, false, 0);

fn database(_: sqlx::Error) -> ApiError {
    ApiError::database()
}

// ---- trader desk profiles ---------------------------------------------------

const PROFILE_JSON: &str = "jsonb_build_object('user_id', p.user_id, \
     'organization_id', p.organization_id, 'role', p.role, 'fleet_defaults', p.fleet_defaults, \
     'preferred_hubs', to_jsonb(p.preferred_hubs), 'preferred_products', to_jsonb(p.preferred_products), \
     'compliance_posture', p.compliance_posture, 'brief_schedule', p.brief_schedule, \
     'quiet_hours', p.quiet_hours, 'daily_budget_cents', p.daily_budget_cents, \
     'created_at', p.created_at, 'updated_at', p.updated_at)";

/// The stored profile of the actor, or the defaults that the schema stores.
pub async fn read_profile(conn: &mut PgConnection, actor: &DeskActor) -> Result<Value, ApiError> {
    let sql = format!(
        "SELECT {PROFILE_JSON} FROM public.trader_desk_profiles p \
         WHERE p.user_id = $1 AND p.organization_id = $2"
    );
    let stored: Option<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(database)?;
    Ok(stored.unwrap_or_else(|| default_profile(actor)))
}

fn default_profile(actor: &DeskActor) -> Value {
    json!({
        "user_id": actor.user_id,
        "organization_id": actor.organization_id,
        "role": actor.role.as_str(),
        "fleet_defaults": {},
        "preferred_hubs": [],
        "preferred_products": [],
        "compliance_posture": {},
        "brief_schedule": {"enabled": false, "hour_utc": 23, "minute_utc": 40},
        "quiet_hours": {"enabled": false, "start_hour_utc": 14, "end_hour_utc": 22},
        "daily_budget_cents": DEFAULT_DAILY_BUDGET_CENTS,
        "created_at": null,
        "updated_at": null,
    })
}

/// Advisory limits for a single-port purchase. No preference authorizes an order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcurementPreferences {
    pub allow_split: bool,
    pub max_quote_age_minutes: Option<u32>,
    pub minimum_net_split_savings_usd: Option<Decimal>,
}

/// Read the buyer's stored profile. A malformed legacy setting must not silently
/// widen the set of eligible quotes or lower the buyer's savings threshold.
pub fn procurement_preferences(profile: &Value) -> Result<ProcurementPreferences, ApiError> {
    if !profile.is_object() {
        return Err(invalid_request("Use a profile object."));
    }
    match profile.get("compliance_posture") {
        None => Ok(ProcurementPreferences::default()),
        Some(Value::Object(posture)) => match posture.get("procurement") {
            None => Ok(ProcurementPreferences::default()),
            Some(settings) => parse_procurement(settings),
        },
        _ => Err(invalid_request("Use a compliance settings object.")),
    }
}

fn parse_procurement(settings: &Value) -> Result<ProcurementPreferences, ApiError> {
    let settings = settings
        .as_object()
        .ok_or_else(|| invalid_request("Use a buying preferences object."))?;
    let allow_split = match settings.get("allow_split") {
        None => false,
        Some(Value::Bool(allow)) => *allow,
        _ => return Err(invalid_request("Use true or false for split purchases.")),
    };
    let max_quote_age_minutes = match settings.get("max_quote_age_minutes") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|minutes| (1..=10_080).contains(minutes))
                .ok_or_else(|| invalid_request("Use 1 to 10080 whole minutes for quote age."))?
                as u32,
        ),
    };
    let minimum_net_split_savings_usd = match settings.get("minimum_net_split_savings_usd") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_str().and_then(split_savings).ok_or_else(|| {
            invalid_request(
                "Use decimal text from 0 to 1000000 USD with at most two decimal places.",
            )
        })?),
    };
    Ok(ProcurementPreferences {
        allow_split,
        max_quote_age_minutes,
        minimum_net_split_savings_usd,
    })
}

fn split_savings(text: &str) -> Option<Decimal> {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let whole = match text.split_once('.') {
        Some((whole, cents)) if digits(cents) && cents.len() <= 2 => whole,
        Some(_) => return None,
        None => text,
    };
    if !digits(whole) {
        return None;
    }
    amounts::parse_exact(text).filter(|value| *value <= Decimal::from(1_000_000))
}

/// Older clients can omit buying preferences or echo an existing value even
/// when the switch is off. Explicit null limits clear individual preferences.
fn updated_posture(
    current: &Value,
    incoming: Option<&Value>,
    role: DeskRole,
    procurement_enabled: bool,
) -> Result<Value, ApiError> {
    let Some(incoming) = incoming else {
        return Ok(current.clone());
    };
    let mut next = incoming
        .as_object()
        .ok_or_else(|| invalid_request("Use a compliance settings object."))?
        .clone();
    let stored = current.get("procurement");
    // A client changing a split preference alone must not reset an existing
    // quote age or savings limit. An explicit null still clears either limit.
    if let (Some(Value::Object(existing)), Some(Value::Object(changes))) =
        (stored, next.get_mut("procurement"))
    {
        for (key, value) in existing {
            changes.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    match next.get("procurement") {
        None => {
            if let Some(existing) = stored {
                next.insert("procurement".to_owned(), existing.clone());
            }
        }
        Some(given) if Some(given) == stored => {}
        Some(given) => {
            if role != DeskRole::Buyer {
                return Err(refusal(
                    StatusCode::FORBIDDEN,
                    "BUYER_REQUIRED",
                    "Only buyers can change buying preferences.",
                ));
            }
            if !procurement_enabled {
                return Err(refusal(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "DESK_PROCUREMENT_OFF",
                    "Buying preferences are unavailable.",
                ));
            }
            parse_procurement(given)?;
        }
    }
    let next = Value::Object(next);
    if next.to_string().len() > MAX_SETTING_BYTES {
        return Err(invalid_request(
            "Profile settings must be small JSON objects.",
        ));
    }
    Ok(next)
}

/// A partial profile update. An absent field keeps its stored value.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileUpdate {
    pub fleet_defaults: Option<Value>,
    pub preferred_hubs: Option<Vec<String>>,
    pub preferred_products: Option<Vec<String>>,
    pub compliance_posture: Option<Value>,
    pub brief_schedule: Option<Value>,
    pub quiet_hours: Option<Value>,
    pub daily_budget_cents: Option<i32>,
}

impl ProfileUpdate {
    pub fn validate(&self, policy: &MarketPolicy) -> Result<(), ApiError> {
        let settings = [
            &self.fleet_defaults,
            &self.compliance_posture,
            &self.brief_schedule,
            &self.quiet_hours,
        ];
        for setting in settings.into_iter().flatten() {
            if !setting.is_object() || setting.to_string().len() > MAX_SETTING_BYTES {
                return Err(invalid_request(
                    "Profile settings must be small JSON objects.",
                ));
            }
        }
        if let Some(hubs) = &self.preferred_hubs {
            let known = hubs
                .iter()
                .all(|hub| policy.points.iter().any(|point| &point.name == hub));
            if hubs.len() > MAX_PREFERENCES || !known {
                return Err(invalid_request(
                    "Use up to 8 delivery points from the catalog.",
                ));
            }
        }
        if let Some(products) = &self.preferred_products {
            let known = products
                .iter()
                .all(|code| policy.products.iter().any(|product| &product.code == code));
            if products.len() > MAX_PREFERENCES || !known {
                return Err(invalid_request(
                    "Use up to 8 market products from the catalog.",
                ));
            }
        }
        let budget_in_range = self
            .daily_budget_cents
            .is_none_or(|cents| (0..=MAX_DAILY_BUDGET_CENTS).contains(&cents));
        if !budget_in_range {
            return Err(invalid_request("Use a daily budget from 0 to 50000 cents."));
        }
        Ok(())
    }
}

/// Internal changes such as brief delivery time never modify buying preferences.
pub async fn update_profile(
    conn: &mut PgConnection,
    actor: &DeskActor,
    update: &ProfileUpdate,
) -> Result<Value, ApiError> {
    update_profile_with_procurement(conn, actor, update, false).await
}

/// Read, validate and persist under the authenticated transaction's user lock.
pub(super) async fn update_profile_with_procurement(
    conn: &mut PgConnection,
    actor: &DeskActor,
    update: &ProfileUpdate,
    procurement_enabled: bool,
) -> Result<Value, ApiError> {
    let current = read_profile(&mut *conn, actor).await?;
    let posture = updated_posture(
        &current["compliance_posture"],
        update.compliance_posture.as_ref(),
        actor.role,
        procurement_enabled,
    )?;
    let setting =
        |given: &Option<Value>, key: &str| given.clone().unwrap_or_else(|| current[key].clone());
    let list = |given: &Option<Vec<String>>, key: &str| -> Vec<String> {
        match given {
            Some(values) => values.clone(),
            None => current[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect(),
        }
    };
    let stored_budget = current["daily_budget_cents"]
        .as_i64()
        .and_then(|cents| i32::try_from(cents).ok())
        .unwrap_or(DEFAULT_DAILY_BUDGET_CENTS);
    let budget = update.daily_budget_cents.unwrap_or(stored_budget);
    sqlx::query(
        "INSERT INTO public.trader_desk_profiles (user_id, organization_id, role, fleet_defaults, \
         preferred_hubs, preferred_products, compliance_posture, brief_schedule, quiet_hours, \
         daily_budget_cents) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         ON CONFLICT (user_id) DO UPDATE SET organization_id = EXCLUDED.organization_id, \
         role = EXCLUDED.role, fleet_defaults = EXCLUDED.fleet_defaults, \
         preferred_hubs = EXCLUDED.preferred_hubs, preferred_products = EXCLUDED.preferred_products, \
         compliance_posture = EXCLUDED.compliance_posture, brief_schedule = EXCLUDED.brief_schedule, \
         quiet_hours = EXCLUDED.quiet_hours, daily_budget_cents = EXCLUDED.daily_budget_cents, \
         updated_at = now()",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(actor.role.as_str())
    .bind(setting(&update.fleet_defaults, "fleet_defaults"))
    .bind(list(&update.preferred_hubs, "preferred_hubs"))
    .bind(list(&update.preferred_products, "preferred_products"))
    .bind(posture)
    .bind(setting(&update.brief_schedule, "brief_schedule"))
    .bind(setting(&update.quiet_hours, "quiet_hours"))
    .bind(budget)
    .execute(&mut *conn)
    .await
    .map_err(database)?;
    read_profile(conn, actor).await
}

// ---- supply compliance profiles ---------------------------------------------

/// One reusable set of supplier compliance terms. An ASK proposal copies it
/// into its immutable compliance snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupplyProfile {
    pub id: Uuid,
    pub label: String,
    pub market_product: String,
    pub default_delivery_point: Option<String>,
    pub certification_declared: bool,
    pub certification_scheme: String,
    pub specification_standard: String,
    pub feedstock: String,
    pub origin: String,
    /// Exact decimal text, gCO2e per MJ.
    pub carbon_intensity_gco2_mj: String,
    pub msds_available: bool,
}

impl SupplyProfile {
    /// The terms that an ASK order copies. The snapshot is part of the
    /// proposal's terms digest, so a later profile change cannot alter it.
    pub fn compliance_snapshot(&self) -> Value {
        json!({
            "profile_id": self.id,
            "label": self.label,
            "certification_declared": self.certification_declared,
            "certification_scheme": self.certification_scheme,
            "specification_standard": self.specification_standard,
            "feedstock": self.feedstock,
            "origin": self.origin,
            "carbon_intensity_gco2_mj": self.carbon_intensity_gco2_mj,
            "msds_available": self.msds_available,
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "market_product": self.market_product,
            "default_delivery_point": self.default_delivery_point,
            "certification_declared": self.certification_declared,
            "certification_scheme": self.certification_scheme,
            "specification_standard": self.specification_standard,
            "feedstock": self.feedstock,
            "origin": self.origin,
            "carbon_intensity_gco2_mj": self.carbon_intensity_gco2_mj,
            "msds_available": self.msds_available,
        })
    }
}

const SUPPLY_PROFILE_COLUMNS: &str = "id, label, market_product, default_delivery_point, \
     certification_declared, certification_scheme, specification_standard, feedstock, origin, \
     carbon_intensity_gco2_mj::text AS carbon_intensity, msds_available";

fn supply_profile_from_row(row: &sqlx::postgres::PgRow) -> Result<SupplyProfile, ApiError> {
    let carbon_intensity: String = row.try_get("carbon_intensity").map_err(database)?;
    let carbon_intensity =
        amounts::parse_exact(&carbon_intensity).ok_or_else(ApiError::internal)?;
    Ok(SupplyProfile {
        id: row.try_get("id").map_err(database)?,
        label: row.try_get("label").map_err(database)?,
        market_product: row.try_get("market_product").map_err(database)?,
        default_delivery_point: row.try_get("default_delivery_point").map_err(database)?,
        certification_declared: row.try_get("certification_declared").map_err(database)?,
        certification_scheme: row.try_get("certification_scheme").map_err(database)?,
        specification_standard: row.try_get("specification_standard").map_err(database)?,
        feedstock: row.try_get("feedstock").map_err(database)?,
        origin: row.try_get("origin").map_err(database)?,
        carbon_intensity_gco2_mj: amounts::plain_text(carbon_intensity),
        msds_available: row.try_get("msds_available").map_err(database)?,
    })
}

/// The actor's active supply profiles, newest first. A buyer has none.
pub async fn list_supply_profiles(
    conn: &mut PgConnection,
    actor: &DeskActor,
) -> Result<Vec<SupplyProfile>, ApiError> {
    if actor.role != DeskRole::Supplier {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {SUPPLY_PROFILE_COLUMNS} FROM public.supply_compliance_profiles \
         WHERE organization_id = $1 AND owner_user_id = $2 AND archived_at IS NULL \
         ORDER BY created_at DESC, id DESC LIMIT $3"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(actor.organization_id)
        .bind(actor.user_id)
        .bind(MAX_SUPPLY_PROFILES)
        .fetch_all(&mut *conn)
        .await
        .map_err(database)?;
    rows.iter().map(supply_profile_from_row).collect()
}

/// One active supply profile of the actor, or `None`.
pub async fn active_supply_profile(
    conn: &mut PgConnection,
    actor: &DeskActor,
    id: Uuid,
) -> Result<Option<SupplyProfile>, ApiError> {
    let sql = format!(
        "SELECT {SUPPLY_PROFILE_COLUMNS} FROM public.supply_compliance_profiles \
         WHERE id = $1 AND organization_id = $2 AND owner_user_id = $3 AND archived_at IS NULL"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(actor.organization_id)
        .bind(actor.user_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(database)?;
    row.as_ref().map(supply_profile_from_row).transpose()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupplyProfileInput {
    pub label: String,
    pub market_product: String,
    pub default_delivery_point: Option<String>,
    #[serde(default = "declared_by_default")]
    pub certification_declared: bool,
    pub certification_scheme: String,
    pub specification_standard: String,
    pub feedstock: String,
    pub origin: String,
    pub carbon_intensity_gco2_mj: String,
    #[serde(default = "declared_by_default")]
    pub msds_available: bool,
}

fn declared_by_default() -> bool {
    true
}

/// The checked input: trimmed text and the exact carbon intensity.
struct CheckedSupplyProfile {
    carbon_intensity: Decimal,
}

impl SupplyProfileInput {
    fn check(&self, policy: &MarketPolicy) -> Result<CheckedSupplyProfile, ApiError> {
        let texts = [
            &self.label,
            &self.certification_scheme,
            &self.specification_standard,
            &self.feedstock,
            &self.origin,
        ];
        if !texts.iter().all(|text| is_bounded_text(text, 120)) {
            return Err(invalid_request(
                "Each supply profile text has 1 to 120 characters.",
            ));
        }
        let product = policy
            .products
            .iter()
            .find(|product| product.code == self.market_product)
            .ok_or_else(|| invalid_request("Use a market product from the catalog."))?;
        if let Some(point_name) = &self.default_delivery_point {
            let point = policy
                .points
                .iter()
                .find(|point| &point.name == point_name)
                .ok_or_else(|| invalid_request("Use a delivery point from the catalog."))?;
            if !product.lanes.contains(&point.id) {
                return Err(invalid_request(
                    "The product is not traded at that delivery point.",
                ));
            }
        }
        let carbon_intensity = amounts::parse_exact(&self.carbon_intensity_gco2_mj)
            .filter(|value| *value >= Decimal::ZERO && *value <= MAX_CARBON_INTENSITY)
            .ok_or_else(|| {
                invalid_request("Use exact decimal text from 0 to 1000 for carbon intensity.")
            })?;
        Ok(CheckedSupplyProfile { carbon_intensity })
    }
}

fn supplier_required() -> ApiError {
    refusal(
        StatusCode::FORBIDDEN,
        "SUPPLIER_REQUIRED",
        "Only a supplier can manage supply profiles.",
    )
}

pub async fn create_supply_profile(
    conn: &mut PgConnection,
    actor: &DeskActor,
    input: &SupplyProfileInput,
    policy: &MarketPolicy,
) -> Result<SupplyProfile, ApiError> {
    if actor.role != DeskRole::Supplier {
        return Err(supplier_required());
    }
    let checked = input.check(policy)?;
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.supply_compliance_profiles \
         WHERE organization_id = $1 AND owner_user_id = $2 AND archived_at IS NULL",
    )
    .bind(actor.organization_id)
    .bind(actor.user_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(database)?;
    if active >= MAX_SUPPLY_PROFILES {
        return Err(refusal(
            StatusCode::CONFLICT,
            "SUPPLY_PROFILE_LIMIT",
            "Archive a supply profile before adding another.",
        ));
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO public.supply_compliance_profiles (id, organization_id, owner_user_id, label, \
         market_product, default_delivery_point, certification_declared, certification_scheme, \
         specification_standard, feedstock, origin, carbon_intensity_gco2_mj, msds_available) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
    )
    .bind(id)
    .bind(actor.organization_id)
    .bind(actor.user_id)
    .bind(input.label.trim())
    .bind(&input.market_product)
    .bind(&input.default_delivery_point)
    .bind(input.certification_declared)
    .bind(input.certification_scheme.trim())
    .bind(input.specification_standard.trim())
    .bind(input.feedstock.trim())
    .bind(input.origin.trim())
    .bind(checked.carbon_intensity)
    .bind(input.msds_available)
    .execute(&mut *conn)
    .await
    .map_err(database)?;
    active_supply_profile(conn, actor, id)
        .await?
        .ok_or_else(ApiError::internal)
}

/// Archive one active supply profile of the actor. Proposals keep their
/// snapshots, so archiving changes no proposal.
pub async fn archive_supply_profile(
    conn: &mut PgConnection,
    actor: &DeskActor,
    id: Uuid,
) -> Result<SupplyProfile, ApiError> {
    if actor.role != DeskRole::Supplier {
        return Err(supplier_required());
    }
    let profile = active_supply_profile(&mut *conn, actor, id)
        .await?
        .ok_or_else(|| {
            not_found(
                "SUPPLY_PROFILE_NOT_FOUND",
                "The supply profile was not found.",
            )
        })?;
    sqlx::query(
        "UPDATE public.supply_compliance_profiles SET archived_at = now(), updated_at = now() \
         WHERE id = $1 AND organization_id = $2 AND owner_user_id = $3 AND archived_at IS NULL",
    )
    .bind(id)
    .bind(actor.organization_id)
    .bind(actor.user_id)
    .execute(&mut *conn)
    .await
    .map_err(database)?;
    Ok(profile)
}

// ---- memory -----------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCategory {
    Fleet,
    Preference,
    Constraint,
    Compliance,
    Note,
}

impl MemoryCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fleet => "fleet",
            Self::Preference => "preference",
            Self::Constraint => "constraint",
            Self::Compliance => "compliance",
            Self::Note => "note",
        }
    }
}

/// One fact to remember. A new fact replaces the active fact of the same
/// category and key; the replaced row stays, marked deleted.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryFact {
    pub category: MemoryCategory,
    pub fact_key: String,
    pub fact_value: Value,
}

impl MemoryFact {
    pub fn validate(&self) -> Result<(), ApiError> {
        let key_ok = is_bounded_text(&self.fact_key, 80);
        let value_ok =
            !self.fact_value.is_null() && self.fact_value.to_string().len() <= MAX_FACT_BYTES;
        if !key_ok || !value_ok {
            return Err(invalid_request(
                "A memory fact has a key of 1 to 80 characters and a small value.",
            ));
        }
        Ok(())
    }
}

const MEMORY_JSON: &str = "jsonb_build_object('id', m.id, 'category', m.category, \
     'fact_key', m.fact_key, 'fact_value', m.fact_value, 'confidence', m.confidence, \
     'source_event_id', m.source_event_id, 'created_at', m.created_at)";

/// The actor's active memory facts, newest first.
pub async fn list_memory(
    conn: &mut PgConnection,
    actor: &DeskActor,
) -> Result<Vec<Value>, ApiError> {
    let sql = format!(
        "SELECT {MEMORY_JSON} FROM public.desk_memory_items m \
         WHERE m.user_id = $1 AND m.organization_id = $2 AND m.deleted_at IS NULL \
         ORDER BY m.created_at DESC, m.id DESC LIMIT $3"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(MAX_MEMORY_ITEMS)
        .fetch_all(conn)
        .await
        .map_err(database)
}

/// Store `fact` as stated by the user and return it.
pub async fn save_memory(
    conn: &mut PgConnection,
    actor: &DeskActor,
    fact: &MemoryFact,
    source_event_id: Option<Uuid>,
) -> Result<Value, ApiError> {
    fact.validate()?;
    let key = fact.fact_key.trim();
    sqlx::query(
        "UPDATE public.desk_memory_items SET deleted_at = now() \
         WHERE user_id = $1 AND organization_id = $2 AND category = $3 AND fact_key = $4 \
         AND deleted_at IS NULL",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(fact.category.as_str())
    .bind(key)
    .execute(&mut *conn)
    .await
    .map_err(database)?;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO public.desk_memory_items (id, user_id, organization_id, category, fact_key, \
         fact_value, source_event_id, confidence) VALUES ($1, $2, $3, $4, $5, $6, $7, 'user_stated')",
    )
    .bind(id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(fact.category.as_str())
    .bind(key)
    .bind(&fact.fact_value)
    .bind(source_event_id)
    .execute(&mut *conn)
    .await
    .map_err(database)?;
    let sql = format!("SELECT {MEMORY_JSON} FROM public.desk_memory_items m WHERE m.id = $1");
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(conn)
        .await
        .map_err(database)
}

/// Forget one active fact of the actor.
pub async fn delete_memory(
    conn: &mut PgConnection,
    actor: &DeskActor,
    id: Uuid,
) -> Result<Value, ApiError> {
    let sql = format!(
        "UPDATE public.desk_memory_items m SET deleted_at = now() \
         WHERE m.id = $1 AND m.user_id = $2 AND m.organization_id = $3 AND m.deleted_at IS NULL \
         RETURNING {MEMORY_JSON}"
    );
    let deleted: Option<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(conn)
        .await
        .map_err(database)?;
    deleted.ok_or_else(|| not_found("MEMORY_NOT_FOUND", "The memory item was not found."))
}

// ---- controls and budget ----------------------------------------------------

/// The reason of the first pause that applies to the actor: global, then
/// organization, then user. `None` when the desk is not paused.
pub async fn pause_reason(
    conn: &mut PgConnection,
    user_id: Uuid,
    organization_id: Uuid,
) -> Result<Option<String>, ApiError> {
    sqlx::query_scalar(
        "SELECT reason FROM public.desk_controls WHERE paused AND (scope = 'global' \
         OR (scope = 'organization' AND scope_id = $2) OR (scope = 'user' AND scope_id = $1)) \
         ORDER BY CASE scope WHEN 'global' THEN 0 WHEN 'organization' THEN 1 ELSE 2 END LIMIT 1",
    )
    .bind(user_id)
    .bind(organization_id)
    .fetch_optional(conn)
    .await
    .map_err(database)
}

/// 423 `DESK_PAUSED` with the operator's reason when a pause applies.
pub async fn ensure_not_paused(conn: &mut PgConnection, actor: &DeskActor) -> Result<(), ApiError> {
    let Some(reason) = pause_reason(conn, actor.user_id, actor.organization_id).await? else {
        return Ok(());
    };
    let mut paused = refusal(StatusCode::LOCKED, "DESK_PAUSED", "The desk is paused.");
    paused.detail["reason"] = json!(reason);
    Err(paused)
}

/// 429 `DESK_DAILY_BUDGET_EXCEEDED` when one more turn would pass the
/// actor's daily allowance. Today's turns of the actor in the actor's
/// current organization count: completed attempts, and running attempts
/// whose lease is live, so a running turn holds its share. The per-user lock
/// serializes this check with the caller's attempt insert across all of the
/// user's threads; the caller must insert its attempt in the same
/// transaction. Returns the admission time, `clock_timestamp()` after the
/// lock was taken, not `now()`, the time when the transaction began. A lease
/// is live when it ends after the admission time, and the UTC day starts
/// from it, so a transaction that began before midnight and took the lock
/// after it counts the new day. The caller dates its attempt and starts its
/// lease at the same admission time, so the attempt counts on the day that
/// admitted it.
pub async fn ensure_budget(
    conn: &mut PgConnection,
    actor: &DeskActor,
) -> Result<DateTime<Utc>, ApiError> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2::text))")
        .bind(BUDGET_LOCK_SPACE)
        .bind(actor.user_id)
        .execute(&mut *conn)
        .await
        .map_err(database)?;
    let admitted_at: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *conn)
        .await
        .map_err(database)?;
    let row = sqlx::query(
        "SELECT coalesce((SELECT daily_budget_cents FROM public.trader_desk_profiles \
         WHERE user_id = $1 AND organization_id = $2), $3)::bigint AS budget, \
         (SELECT count(*) FROM public.desk_turn_attempts WHERE user_id = $1 \
         AND organization_id = $2 \
         AND created_at >= date_trunc('day', $4 AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' \
         AND (status = 'completed' \
         OR (status = 'running' AND lease_expires_at > $4))) AS turns",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(DEFAULT_DAILY_BUDGET_CENTS)
    .bind(admitted_at)
    .fetch_one(conn)
    .await
    .map_err(database)?;
    let budget: i64 = row.try_get("budget").map_err(database)?;
    let turns: i64 = row.try_get("turns").map_err(database)?;
    let spent = turns.saturating_mul(TURN_COST_CENTS);
    if spent.saturating_add(TURN_COST_CENTS) > budget {
        return Err(refusal(
            StatusCode::TOO_MANY_REQUESTS,
            "DESK_DAILY_BUDGET_EXCEEDED",
            "The daily desk allowance is used up.",
        ));
    }
    Ok(admitted_at)
}

/// The operating limits that apply to one user: the most restrictive value
/// of the global, organization and user controls, or the schema default
/// where no control row exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveLimits {
    pub max_daily_proactive_wakes: i64,
    pub max_mandate_orders_per_hour: i64,
    pub max_cancel_ratio: Decimal,
}

impl Default for EffectiveLimits {
    /// The defaults of `desk_controls`.
    fn default() -> Self {
        Self {
            max_daily_proactive_wakes: 24,
            max_mandate_orders_per_hour: 10,
            max_cancel_ratio: Decimal::new(50, 2),
        }
    }
}

/// The [`EffectiveLimits`] of one user in one organization.
pub async fn effective_limits(
    conn: &mut PgConnection,
    user_id: Uuid,
    organization_id: Uuid,
) -> Result<EffectiveLimits, ApiError> {
    let row = sqlx::query(
        "SELECT min(max_daily_proactive_wakes)::bigint AS wakes, \
         min(max_mandate_orders_per_hour)::bigint AS orders, \
         min(max_cancel_ratio)::text AS cancel_ratio \
         FROM public.desk_controls WHERE scope = 'global' \
         OR (scope = 'organization' AND scope_id = $2) OR (scope = 'user' AND scope_id = $1)",
    )
    .bind(user_id)
    .bind(organization_id)
    .fetch_one(conn)
    .await
    .map_err(database)?;
    let defaults = EffectiveLimits::default();
    let wakes: Option<i64> = row.try_get("wakes").map_err(database)?;
    let orders: Option<i64> = row.try_get("orders").map_err(database)?;
    let cancel_ratio: Option<String> = row.try_get("cancel_ratio").map_err(database)?;
    let cancel_ratio = match cancel_ratio {
        Some(text) => amounts::parse_exact(&text).ok_or_else(ApiError::internal)?,
        None => defaults.max_cancel_ratio,
    };
    Ok(EffectiveLimits {
        max_daily_proactive_wakes: wakes.unwrap_or(defaults.max_daily_proactive_wakes),
        max_mandate_orders_per_hour: orders.unwrap_or(defaults.max_mandate_orders_per_hour),
        max_cancel_ratio: cancel_ratio,
    })
}

/// One control change by an administrator.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlUpdate {
    pub scope: String,
    pub scope_id: Option<Uuid>,
    pub paused: bool,
    pub reason: String,
    pub max_daily_proactive_wakes: Option<i32>,
    pub max_mandate_orders_per_hour: Option<i32>,
    pub max_cancel_ratio: Option<String>,
}

/// The checked limits of one control update.
pub struct ControlLimits {
    pub max_daily_proactive_wakes: i32,
    pub max_mandate_orders_per_hour: i32,
    pub max_cancel_ratio: Decimal,
}

impl ControlUpdate {
    pub fn check(&self) -> Result<ControlLimits, ApiError> {
        let scope_ok = matches!(self.scope.as_str(), "global" | "organization" | "user")
            && (self.scope == "global") == self.scope_id.is_none();
        let reason_ok =
            self.reason.chars().count() <= 200 && !self.reason.chars().any(char::is_control);
        let wakes = self.max_daily_proactive_wakes.unwrap_or(24);
        let orders = self.max_mandate_orders_per_hour.unwrap_or(10);
        let ratio = match &self.max_cancel_ratio {
            Some(text) => amounts::parse_exact(text),
            None => Some(Decimal::new(50, 2)),
        };
        let ratio = ratio.filter(|value| *value >= Decimal::ZERO && *value <= Decimal::ONE);
        let (Some(ratio), true, true) = (ratio, scope_ok, reason_ok) else {
            return Err(invalid_request("The control change is invalid."));
        };
        if wakes < 0 || orders < 0 {
            return Err(invalid_request("Control limits cannot be negative."));
        }
        Ok(ControlLimits {
            max_daily_proactive_wakes: wakes,
            max_mandate_orders_per_hour: orders,
            max_cancel_ratio: ratio,
        })
    }
}

const CONTROL_JSON: &str = "jsonb_build_object('scope', c.scope, 'scope_id', c.scope_id, \
     'paused', c.paused, 'reason', c.reason, 'max_daily_proactive_wakes', c.max_daily_proactive_wakes, \
     'max_mandate_orders_per_hour', c.max_mandate_orders_per_hour, \
     'max_cancel_ratio', c.max_cancel_ratio::text, 'updated_by', c.updated_by, 'updated_at', c.updated_at)";

pub async fn list_controls(conn: &mut PgConnection) -> Result<Vec<Value>, ApiError> {
    let sql = format!(
        "SELECT {CONTROL_JSON} FROM public.desk_controls c ORDER BY c.scope, c.scope_id NULLS FIRST"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_all(conn)
        .await
        .map_err(database)
}

/// The control of one scope, locked for the rest of the transaction.
pub async fn locked_control(
    conn: &mut PgConnection,
    scope: &str,
    scope_id: Option<Uuid>,
) -> Result<Option<Value>, ApiError> {
    let sql = format!(
        "SELECT {CONTROL_JSON} FROM public.desk_controls c \
         WHERE c.scope = $1 AND c.scope_id IS NOT DISTINCT FROM $2 FOR UPDATE"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(scope)
        .bind(scope_id)
        .fetch_optional(conn)
        .await
        .map_err(database)
}

/// Insert or update the control of one scope and return it.
pub async fn upsert_control(
    conn: &mut PgConnection,
    update: &ControlUpdate,
    limits: &ControlLimits,
    updated_by: Uuid,
) -> Result<Value, ApiError> {
    let sql = format!(
        "INSERT INTO public.desk_controls AS c (scope, scope_id, paused, reason, \
         max_daily_proactive_wakes, max_mandate_orders_per_hour, max_cancel_ratio, updated_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (scope, scope_id) DO UPDATE SET \
         paused = EXCLUDED.paused, reason = EXCLUDED.reason, \
         max_daily_proactive_wakes = EXCLUDED.max_daily_proactive_wakes, \
         max_mandate_orders_per_hour = EXCLUDED.max_mandate_orders_per_hour, \
         max_cancel_ratio = EXCLUDED.max_cancel_ratio, updated_by = EXCLUDED.updated_by, \
         updated_at = now() RETURNING {CONTROL_JSON}"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(&update.scope)
        .bind(update.scope_id)
        .bind(update.paused)
        .bind(update.reason.trim())
        .bind(limits.max_daily_proactive_wakes)
        .bind(limits.max_mandate_orders_per_hour)
        .bind(limits.max_cancel_ratio)
        .bind(updated_by)
        .fetch_one(conn)
        .await
        .map_err(database)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> MarketPolicy {
        serde_json::from_str(include_str!("../../../../deploy/rust/market-policy.json")).unwrap()
    }

    #[test]
    fn procurement_preferences_default_to_one_offer_and_preserve_exact_savings() {
        for profile in [
            json!({}),
            json!({"compliance_posture":{"region":"EU"}}),
            json!({"compliance_posture":{"procurement":{"max_quote_age_minutes":null,
                "minimum_net_split_savings_usd":null}}}),
        ] {
            assert_eq!(
                procurement_preferences(&profile).unwrap(),
                ProcurementPreferences::default()
            );
        }
        for (minutes, usd, cents) in [
            (1, "0.00", 0),
            (90, "72.50", 7250),
            (10080, "1000000.00", 100000000),
        ] {
            let profile = json!({"compliance_posture":{"region":"EU","procurement":{
                "allow_split":true,"max_quote_age_minutes":minutes,"minimum_net_split_savings_usd":usd,
            }}});
            let preferences = procurement_preferences(&profile).unwrap();
            assert!(preferences.allow_split);
            assert_eq!(preferences.max_quote_age_minutes, Some(minutes));
            assert_eq!(
                preferences.minimum_net_split_savings_usd,
                Some(Decimal::new(cents, 2))
            );
        }
    }

    #[test]
    fn procurement_preferences_reject_malformed_values_instead_of_widening_a_search() {
        for invalid in [json!(null), json!([]), json!({"compliance_posture":null})] {
            assert!(procurement_preferences(&invalid).is_err(), "{invalid}");
        }
        for invalid in [
            json!(null),
            json!([]),
            json!(false),
            json!({"allow_split": "true"}),
            json!({"allow_split": null}),
            json!({"max_quote_age_minutes": "25"}),
            json!({"max_quote_age_minutes": 0}),
            json!({"max_quote_age_minutes": 1.5}),
            json!({"max_quote_age_minutes": 10081}),
            json!({"max_quote_age_minutes": -1}),
            json!({"minimum_net_split_savings_usd": 12.5}),
        ] {
            let profile = json!({"compliance_posture":{"procurement":invalid}});
            assert!(procurement_preferences(&profile).is_err(), "{invalid}");
        }
        for invalid in [
            "",
            " 1",
            ".5",
            "1.",
            "1e2",
            "1.000",
            "12.345",
            "+1",
            "-0",
            "1000000.01",
        ] {
            let settings = json!({"minimum_net_split_savings_usd":invalid});
            assert!(parse_procurement(&settings).is_err(), "{invalid}");
        }
    }

    #[test]
    fn procurement_preferences_survive_disabled_or_legacy_profile_saves() {
        // A previous deployment could store arbitrary data. Only an actual change
        // needs the new schema, the buyer role and an enabled recommendation engine.
        let old = json!({"procurement":{"max_quote_age_minutes":0},"region":"EU"});
        let changed_region = json!({"procurement":old["procurement"],"region":"UK"});
        let corrected = json!({"procurement":{"max_quote_age_minutes":60}});
        for (role, enabled) in [
            (DeskRole::Buyer, false),
            (DeskRole::Supplier, true),
            (DeskRole::Buyer, true),
        ] {
            assert_eq!(updated_posture(&old, None, role, enabled).unwrap(), old);
            for given in [&changed_region, &json!({"region":"UK"})] {
                assert_eq!(
                    updated_posture(&old, Some(given), role, enabled).unwrap(),
                    changed_region
                );
            }
            let result = updated_posture(&old, Some(&corrected), role, enabled);
            assert_eq!(result.is_ok(), enabled && role == DeskRole::Buyer);
        }
        let old = json!({"procurement":{"allow_split":true, "max_quote_age_minutes":60,
            "minimum_net_split_savings_usd":"18.70","future_setting":"keep"}});
        let partial = json!({"procurement":{"allow_split":false,"max_quote_age_minutes":null}});
        let merged = updated_posture(&old, Some(&partial), DeskRole::Buyer, true).unwrap();
        assert_eq!(
            merged,
            json!({"procurement":{"allow_split":false,"max_quote_age_minutes":null,
            "minimum_net_split_savings_usd":"18.70","future_setting":"keep"}})
        );
    }

    #[test]
    fn procurement_preferences_cannot_push_a_merged_setting_over_the_size_bound() {
        let current = json!({"procurement":{"allow_split":true}});
        let mut change = json!({"notes":""});
        change["notes"] = json!("x".repeat(MAX_SETTING_BYTES - change.to_string().len()));
        assert_eq!(change.to_string().len(), MAX_SETTING_BYTES);
        assert!(updated_posture(&current, Some(&change), DeskRole::Buyer, true).is_err());
    }

    #[test]
    fn profile_updates_accept_catalog_values_only() {
        let valid = ProfileUpdate {
            preferred_hubs: Some(vec!["Rotterdam".to_owned()]),
            preferred_products: Some(vec!["B100".to_owned()]),
            fleet_defaults: Some(json!({"vessel_name": "Example"})),
            daily_budget_cents: Some(800),
            ..Default::default()
        };
        assert!(valid.validate(&policy()).is_ok());
        let unknown_hub = ProfileUpdate {
            preferred_hubs: Some(vec!["Atlantis".to_owned()]),
            ..Default::default()
        };
        assert!(unknown_hub.validate(&policy()).is_err());
        let not_an_object = ProfileUpdate {
            quiet_hours: Some(json!([1, 2])),
            ..Default::default()
        };
        assert!(not_an_object.validate(&policy()).is_err());
        let over_budget = ProfileUpdate {
            daily_budget_cents: Some(MAX_DAILY_BUDGET_CENTS + 1),
            ..Default::default()
        };
        assert!(over_budget.validate(&policy()).is_err());
    }

    fn supply_input() -> SupplyProfileInput {
        SupplyProfileInput {
            label: "Singapore UCO methanol".to_owned(),
            market_product: "B100".to_owned(),
            default_delivery_point: Some("Singapore".to_owned()),
            certification_declared: true,
            certification_scheme: "ISCC EU".to_owned(),
            specification_standard: "IMPCA".to_owned(),
            feedstock: "Biogas".to_owned(),
            origin: "Singapore".to_owned(),
            carbon_intensity_gco2_mj: "18.40".to_owned(),
            msds_available: true,
        }
    }

    #[test]
    fn supply_profile_input_is_checked_against_the_catalog() {
        let checked = supply_input().check(&policy()).unwrap();
        assert_eq!(checked.carbon_intensity, Decimal::new(1840, 2));
        let wrong_point = SupplyProfileInput {
            // A product that is traded only away from the default point.
            market_product: crate::desk::test_support::product_code("LNG", "Bio"),
            ..supply_input()
        };
        assert!(wrong_point.check(&policy()).is_err());
        let blank = SupplyProfileInput {
            feedstock: "  ".to_owned(),
            ..supply_input()
        };
        assert!(blank.check(&policy()).is_err());
        let float_text = SupplyProfileInput {
            carbon_intensity_gco2_mj: "1e1".to_owned(),
            ..supply_input()
        };
        assert!(float_text.check(&policy()).is_err());
    }

    #[test]
    fn control_updates_require_a_matching_scope_and_bounded_limits() {
        let update = ControlUpdate {
            scope: "global".to_owned(),
            scope_id: None,
            paused: true,
            reason: "Maintenance".to_owned(),
            max_daily_proactive_wakes: None,
            max_mandate_orders_per_hour: None,
            max_cancel_ratio: Some("0.25".to_owned()),
        };
        let limits = update.check().unwrap();
        assert_eq!(limits.max_cancel_ratio, Decimal::new(25, 2));
        assert_eq!(limits.max_daily_proactive_wakes, 24);
        let mismatched = ControlUpdate {
            scope_id: Some(Uuid::nil()),
            ..update
        };
        assert!(mismatched.check().is_err());
    }

    #[test]
    fn memory_facts_have_bounded_keys_and_values() {
        let fact = MemoryFact {
            category: MemoryCategory::Fleet,
            fact_key: "main_vessel".to_owned(),
            fact_value: json!("MV Example"),
        };
        assert!(fact.validate().is_ok());
        let empty = MemoryFact {
            fact_value: Value::Null,
            ..fact.clone()
        };
        assert!(empty.validate().is_err());
        let long = MemoryFact {
            fact_value: json!("x".repeat(3000)),
            ..fact
        };
        assert!(long.validate().is_err());
    }
}
