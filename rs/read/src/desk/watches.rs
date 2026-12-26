//! Buyer-owned voyage requirements. A watch schedules a final and optional early
//! booking reminder. Quotes are supplied anew on each read-only review.
//! Command retries return the response of that revision, not the latest state.
pub(super) mod balance;
mod book;
mod booking_clock;
pub(super) mod chat;
pub(super) mod coverage_hold;
pub(in crate::desk) mod offer;
mod recap;
mod review;
pub(super) mod spread;
mod terms;

use axum::{
    Router,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
    routing::{MethodRouter, get, post},
};
use chrono::{DateTime, Datelike, Duration, Utc};
use chrono_tz::Tz;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use super::audit::AuditKind;
use super::orchestrator::DeskRuntime;
use super::routes::{
    Gate, QueryResult, append_audit, authenticated, body, created, desk_actor, query_value,
    respond, user_event,
};
use super::{
    DeskActor, DeskRole, amounts, conflict, invalid_request, is_bounded_text, not_found, refusal,
};
use crate::{ApiError, auth::AuthenticatedTransaction};

const COLLECTION: &str = "/api/desk/watches";
const ITEM: &str = "/api/desk/watches/{watch_id}";
const REVIEW: &str = "/api/desk/watches/{watch_id}/review";
const PAUSE: &str = "/api/desk/watches/{watch_id}/pause";
const RESUME: &str = "/api/desk/watches/{watch_id}/resume";
const STOP: &str = "/api/desk/watches/{watch_id}/stop";
const MAX_OPEN: i64 = 50;
const LEAD_TIME: Duration = Duration::minutes(30);

pub(super) fn user_routes() -> Router<DeskRuntime> {
    Router::new()
        .route(COLLECTION, get(list).post(create))
        .route(ITEM, get(read))
        .route(recap::PATH, get(recap::read))
        .route(REVIEW, post(review_quote))
        .route(coverage_hold::PATH, post(coverage_hold::confirm))
        .route(balance::PATH, post(balance::confirm))
        .route(PAUSE, change_route(Action::Pause, PAUSE))
        .route(RESUME, change_route(Action::Resume, RESUME))
        .route(STOP, change_route(Action::Stop, STOP))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Comparator {
    Lt,
    Lte,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum Objective {
    Physical,
}

// This field order is part of the command digest for existing hedged voyages.
#[derive(Debug, Serialize)]
struct Hedge {
    entry_usd_per_mt: String,
    hedge_period: String,
    matched_long: bool,
    target_usd_per_mt: String,
    comparator: Comparator,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Coverage {
    Hedged(Hedge),
    Physical { objective: Objective },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(try_from = "terms::Input")]
struct VoyageTerms {
    vessel: String,
    port: String,
    product: String,
    delivery_window: String,
    quantity_mt: String,
    #[serde(flatten)]
    coverage: Coverage,
    cutoff_at: DateTime<Utc>,
    timezone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    heads_up_hours: Option<u16>,
}

// Match the forms' bounded decimal syntax before parsing exact amounts.
// Otherwise a padded number accepted by the API can break the entire list.
fn valid_decimal_shape(value: &str) -> bool {
    let digits = |s: &str| (1..=6).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_digit());
    match value.split_once('.') {
        Some((whole, fraction)) => digits(whole) && digits(fraction),
        None => digits(value),
    }
}

impl VoyageTerms {
    fn physical(&self) -> bool {
        matches!(self.coverage, Coverage::Physical { .. })
    }

    fn hedge(&self) -> Result<&Hedge, ApiError> {
        match &self.coverage {
            Coverage::Hedged(hedge) if hedge.matched_long => Ok(hedge),
            _ => Err(invalid_request(
                "Spread checks require a matched long swap.",
            )),
        }
    }

    #[cfg(test)]
    fn hedge_mut(&mut self) -> &mut Hedge {
        let Coverage::Hedged(hedge) = &mut self.coverage else {
            panic!("expected hedged voyage")
        };
        hedge
    }

    fn validate(&self, now: DateTime<Utc>) -> Result<(), ApiError> {
        for text in [
            &self.vessel,
            &self.port,
            &self.product,
            &self.delivery_window,
            &self.timezone,
        ] {
            if text.trim() != text || !is_bounded_text(text, 120) {
                return Err(invalid_request(
                    "Use trimmed voyage fields of 1 to 120 characters.",
                ));
            }
        }
        if self
            .heads_up_hours
            .is_some_and(|hours| !(1..=168).contains(&hours))
        {
            return Err(invalid_request(
                "Choose an earlier check-in from 1 to 168 hours before booking closes.",
            ));
        }
        let valid = |field: &str, max: Decimal, signed: bool| {
            let unsigned = if signed {
                field.strip_prefix('-').unwrap_or(field)
            } else {
                field
            };
            valid_decimal_shape(unsigned)
                && amounts::parse_exact(field)
                    .is_some_and(|n| n <= max && if signed { n >= -max } else { n > Decimal::ZERO })
        };
        if !valid(&self.quantity_mt, amounts::MAX_QUANTITY_MT, false) {
            return Err(invalid_request(
                "Use a positive quantity up to 100000 MT with at most six decimal places.",
            ));
        }
        if !self.physical() {
            let hedge = self.hedge()?;
            if hedge.hedge_period.trim() != hedge.hedge_period
                || !is_bounded_text(&hedge.hedge_period, 120)
                || !valid(&hedge.entry_usd_per_mt, amounts::MAX_PRICE_USD, false)
                || !valid(&hedge.target_usd_per_mt, amounts::MAX_PRICE_USD, true)
            {
                return Err(invalid_request(
                    "Use a matched hedge period, positive entry and signed target up to 100000 with at most six decimal places.",
                ));
            }
        }
        // Store an absolute instant with the IANA identifier for display. The
        // database clock and all watch keys are precise to microseconds.
        if self.timezone.parse::<Tz>().is_err() {
            return Err(invalid_request(
                "Choose an IANA time zone for this booking.",
            ));
        }
        if self.cutoff_at <= now
            || self.cutoff_at.year() > 9999
            || DateTime::from_timestamp_micros(self.cutoff_at.timestamp_micros())
                != Some(self.cutoff_at)
        {
            return Err(invalid_request(
                "Choose a future booking deadline with at most microsecond precision.",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct Watch {
    #[serde(rename = "watch_id")]
    id: Uuid,
    revision: i32,
    status: String,
    #[serde(flatten)]
    #[sqlx(json)]
    terms: VoyageTerms,
    remind_at: DateTime<Utc>,
    reminded_at: Option<DateTime<Utc>>,
    reminder_suppressed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage_hold_id: Option<Uuid>,
    #[serde(skip_serializing)]
    balance_review_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    balance_review_required: Option<bool>,
    #[sqlx(json)]
    #[serde(skip_serializing_if = "Option::is_none")]
    open_balance: Option<balance::Pair>,
    #[serde(skip)]
    coverage_confirmed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Create {
    command_id: Uuid,
    #[serde(flatten)]
    terms: VoyageTerms,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Change {
    command_id: Uuid,
    expected_revision: i32,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Pause,
    Resume,
    Stop,
}

impl Action {
    fn operation(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Stop => "stop",
        }
    }

    fn next_status(self, status: &str) -> Result<&'static str, ApiError> {
        match (self, status) {
            (Self::Pause, "active") => Ok("paused"),
            (Self::Resume, "paused") => Ok("active"),
            (Self::Stop, "active" | "paused") => Ok("stopped"),
            _ => Err(inactive()),
        }
    }
}

fn buyer(tx: &AuthenticatedTransaction<'_>) -> Result<DeskActor, ApiError> {
    let actor = desk_actor(tx)?;
    if actor.role != DeskRole::Buyer {
        return Err(refusal(
            StatusCode::FORBIDDEN,
            "BUYER_REQUIRED",
            "Buyer access is required.",
        ));
    }
    Ok(actor)
}

fn inactive() -> ApiError {
    conflict(
        "WATCH_INACTIVE",
        "This watch is no longer available for that action.",
    )
}

fn check_revision(watch: &Watch, expected: i32) -> Result<(), ApiError> {
    if watch.revision != expected {
        return Err(conflict(
            "WATCH_REVISION_CONFLICT",
            "This watch changed. Refresh before continuing.",
        ));
    }
    Ok(())
}

fn private(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

const OWNER_WATCHES: &str = "
    SELECT w.id, w.revision,
           CASE WHEN w.coverage_confirmed_at IS NULL AND w.status IN ('active','paused')
                  AND w.cutoff_at > clock_timestamp() THEN w.coverage_hold_id END AS coverage_hold_id,
           w.coverage_confirmed_at, w.balance_review_id,
           CASE WHEN w.balance_review_id IS NOT NULL AND w.status IN ('active','paused')
                AND w.cutoff_at > clock_timestamp() THEN true END AS balance_review_required,
           CASE WHEN w.fuel_needed_mt IS NOT NULL AND w.status IN ('active','paused')
                AND w.cutoff_at > clock_timestamp()
                THEN jsonb_build_object('fuel_needed_mt',trim_scale(w.fuel_needed_mt)::text,
                                         'swap_open_mt',trim_scale(w.swap_open_mt)::text)
                ELSE 'null'::jsonb END AS open_balance,
           CASE WHEN w.status <> 'stopped' AND w.cutoff_at <= clock_timestamp()
                THEN 'expired' ELSE w.status END AS status,
           r.terms, w.reminder_at AS remind_at,
           CASE WHEN n.event_id IS NOT NULL THEN n.created_at END AS reminded_at,
           COALESCE(n.suppression_reason = 'daily_cap', false) AS reminder_suppressed
      FROM public.desk_spread_watches w
      JOIN public.desk_requirements r
        ON r.id = w.requirement_id AND r.user_id = w.user_id AND r.organization_id = w.organization_id
 LEFT JOIN public.desk_watch_notices n
        ON n.watch_id = w.id AND n.user_id = w.user_id AND n.organization_id = w.organization_id
       AND n.cutoff_at = w.cutoff_at
     WHERE w.user_id = $1 AND w.organization_id = $2";

// The create command uses the draft's artifact ID. Reload current status,
// never the original command receipt, and do not change stored chat events.
#[derive(sqlx::FromRow)]
struct SavedDraft {
    command_id: Uuid,
    command_revision: i32,
    request_digest: Vec<u8>,
    #[sqlx(flatten)]
    watch: Watch,
}

pub(super) async fn project_drafts(
    conn: &mut PgConnection,
    actor: &DeskActor,
    enabled: bool,
    events: &mut [Value],
) -> Result<(), ApiError> {
    let mut cards = Vec::new();
    for card in events
        .iter_mut()
        .filter_map(|event| event.get_mut("artifacts")?.as_array_mut())
        .flatten()
    {
        if !matches!(
            card["artifact_type"].as_str(),
            Some("voyage_draft" | "voyage_balance")
        ) {
            continue;
        }
        if let Some(fields) = card.as_object_mut() {
            fields.remove("saved_watch");
            fields.remove("superseded_watch");
            fields.remove("confirmed_revision");
        }
        if enabled
            && actor.role == DeskRole::Buyer
            && let Some(id) = card["artifact_id"]
                .as_str()
                .and_then(|s| s.parse::<Uuid>().ok())
        {
            cards.push((id, card));
        }
    }
    if cards.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "SELECT c.command_id, c.revision AS command_revision, c.request_digest, owned.*
        FROM public.desk_watch_commands c
        JOIN LATERAL ({OWNER_WATCHES} AND w.id = c.watch_id) owned ON true
        WHERE c.user_id = $1 AND c.organization_id = $2
          AND c.operation IN ('create','confirm_balance') AND c.command_id = ANY($3::uuid[])"
    );
    let ids: Vec<Uuid> = cards.iter().map(|(id, _)| *id).collect();
    let rows: Vec<SavedDraft> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(ids)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::database())?;
    apply_saved(cards, rows);
    Ok(())
}

fn apply_saved(cards: Vec<(Uuid, &mut Value)>, rows: Vec<SavedDraft>) {
    let saved: std::collections::HashMap<_, _> =
        rows.into_iter().map(|row| (row.command_id, row)).collect();
    for (id, card) in cards {
        let Some(row) = saved.get(&id) else { continue };
        let watch = &row.watch;
        if card["artifact_type"] == "voyage_balance" {
            if balance::approved(row, card) {
                card["confirmed_revision"] = json!(row.command_revision);
            }
            continue;
        }
        if row.command_revision != 1 {
            continue;
        }
        if card["terms"] == json!(watch.terms) {
            card["saved_watch"] = json!(watch);
        } else if watch.revision > 1
            && !watch.terms.physical()
            && let Ok(terms) = serde_json::from_value::<VoyageTerms>(card["terms"].clone())
            && Command::Create(Box::new(Create {
                command_id: id,
                terms,
            }))
            .digest()
            .ok()
            .as_ref()
                == Some(&row.request_digest)
        {
            // Keep the original reviewed size immutable. Never attach a
            // resized watch to the old terms or offer to create it again.
            card["superseded_watch"] = json!({"watch_id":watch.id,"revision":watch.revision});
        }
    }
}

async fn load(conn: &mut PgConnection, actor: DeskActor, id: Uuid) -> Result<Watch, ApiError> {
    let sql = format!("{OWNER_WATCHES} AND w.id = $3");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())?
        .ok_or_else(|| not_found("WATCH_NOT_FOUND", "The voyage watch was not found."))
}

/// A verified check in chat can satisfy the optional early nudge. It does
/// not mean a booking was made, so the final reminder remains independent.
pub(super) async fn needs_check_in(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    revision: i32,
    posted_at: DateTime<Utc>,
) -> Result<bool, ApiError> {
    let watch = load(conn, actor, id).await?;
    if watch.status != "active" || watch.revision != revision {
        return Ok(false);
    }
    if watch.terms.physical() {
        return Ok(true);
    }
    let last = recap::latest(conn, actor, &watch).await?;
    let checked_at = last
        .as_ref()
        .and_then(|row| row["checked_at"].as_str())
        .and_then(|value| value.parse::<DateTime<Utc>>().ok());
    Ok(checked_at.is_none_or(|at| at <= posted_at))
}

async fn read(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        ITEM,
        Gate::ActiveTrader,
        move |tx| {
            Box::pin(async move {
                let actor = buyer(tx)?;
                let watch = load(tx.connection(), actor, id).await?;
                Ok(json!(watch))
            })
        },
    )
    .await;
    private(respond(result))
}

async fn open_watches(conn: &mut PgConnection, actor: DeskActor) -> Result<Vec<Watch>, ApiError> {
    let sql = format!("{OWNER_WATCHES} AND w.status IN ('active','paused') AND w.cutoff_at > statement_timestamp()
        ORDER BY w.cutoff_at, w.id LIMIT $3");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(MAX_OPEN)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::database())
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ListView {
    Attention,
}

// Older clients validate the whole list and assume every entry has a swap.
// Only the explicit attention view mixes both kinds without full terms.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListOptions {
    #[serde(default)]
    include_physical: bool,
    view: Option<ListView>,
}

async fn list(
    State(runtime): State<DeskRuntime>,
    headers: HeaderMap,
    query: QueryResult<ListOptions>,
) -> Response {
    let options = query_value(query);
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        COLLECTION,
        Gate::ActiveTrader,
        move |tx| {
            Box::pin(async move {
                let actor = buyer(tx)?;
                let options = options?;
                if let Some(ListView::Attention) = options.view {
                    return chat::owner_attention(tx.connection(), actor).await;
                }
                let mut watches = open_watches(tx.connection(), actor).await?;
                if !options.include_physical {
                    watches.retain(|watch| !watch.terms.physical());
                }
                Ok(json!({"watches": watches}))
            })
        },
    )
    .await;
    private(respond(result))
}

fn reviewed(
    watch: &Watch,
    input: &review::ReviewRequest,
    now: DateTime<Utc>,
) -> Result<review::ReviewResponse, ApiError> {
    check_revision(watch, input.expected_revision)?;
    if watch.status != "active" || watch.terms.cutoff_at <= now {
        return Err(inactive());
    }
    watch.terms.validate(now)?;
    watch.require_coverage()?;
    review::calculate(watch, input)
}

async fn review_quote(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let input = body::<review::ReviewRequest>(request).await;
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        REVIEW,
        Gate::ActiveTrader,
        move |tx| {
            Box::pin(async move {
                let actor = buyer(tx)?;
                let input = input?;
                let watch = load(tx.connection(), actor, id).await?;
                Ok(json!(reviewed(&watch, &input, Utc::now())?))
            })
        },
    )
    .await;
    private(respond(result))
}

async fn create(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<Create>(request).await;
    let options = &runtime.app.config.phase2.desk;
    let allow_physical = options.watches_enabled && options.physical_voyages_enabled;
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        COLLECTION,
        Gate::ActiveTrader,
        move |tx| {
            Box::pin(async move {
                let actor = buyer(tx)?;
                let input = parsed?;
                persist(
                    tx.connection(),
                    actor,
                    Command::Create(Box::new(input)),
                    allow_physical,
                )
                .await
            })
        },
    )
    .await;
    private(created(result))
}

fn change_route(action: Action, path: &'static str) -> MethodRouter<DeskRuntime> {
    post(
        move |State(runtime): State<DeskRuntime>, Path(id): Path<Uuid>, request: Request| async move {
            let headers = request.headers().clone();
            let parsed = body::<Change>(request).await;
            let gate = if matches!(action, Action::Resume) {
                Gate::ActiveTrader
            } else {
                Gate::Trader
            };
            let result = authenticated(&runtime, &headers, "POST", path, gate, move |tx| {
                Box::pin(async move {
                    let actor = buyer(tx)?;
                    persist(
                        tx.connection(),
                        actor,
                        Command::Change(id, action, parsed?),
                        false,
                    )
                    .await
                })
            })
            .await;
            private(respond(result))
        },
    )
}

// Serialize typed commands in declaration order. The digest includes the
// operation, watch ID and revision, independent of JSON input key order.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Command {
    Create(Box<Create>),
    Change(Uuid, Action, Change),
    ConfirmBalance(Uuid, balance::Approval),
}

impl Command {
    fn digest(&self) -> Result<Vec<u8>, ApiError> {
        let bytes = serde_json::to_vec(self).map_err(|_| ApiError::internal())?;
        Ok(Sha256::digest(bytes).to_vec())
    }
}

// Authenticated writes take the user's FOR UPDATE lock before this function.
// It serializes the open-count check, retries and changes from other devices.
// The command receipt, change and audit all share that transaction.
async fn persist(
    conn: &mut PgConnection,
    actor: DeskActor,
    command: Command,
    allow_new: bool,
) -> Result<Value, ApiError> {
    let (command_id, operation) = match &command {
        Command::Create(input) => (input.command_id, "create"),
        Command::Change(_, action, input) => (input.command_id, action.operation()),
        Command::ConfirmBalance(_, input) => (input.artifact_id, "confirm_balance"),
    };
    if command_id.is_nil() {
        return Err(invalid_request("Use a unique command ID."));
    }
    let digest = command.digest()?;
    let prior: Option<(Vec<u8>, Value)> = sqlx::query_as(
        "SELECT request_digest, response FROM public.desk_watch_commands
          WHERE user_id = $1 AND organization_id = $2 AND command_id = $3",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    if let Some((previous, response)) = prior {
        if previous == digest {
            return Ok(response);
        }
        if matches!(&command, Command::ConfirmBalance(..)) {
            return Err(coverage_hold::changed());
        }
        return Err(conflict(
            "WATCH_COMMAND_CONFLICT",
            "Use a new command ID for different terms.",
        ));
    }
    let revised = !matches!(&command, Command::Create(_));
    let id = match command {
        // Rollbacks disable new saves, never retries of accepted commands.
        Command::Create(input) if input.terms.physical() && !allow_new => {
            return Err(not_found(
                "PHYSICAL_VOYAGE_UNAVAILABLE",
                "New physical voyage reminders are unavailable.",
            ));
        }
        Command::Create(input) => insert_watch(conn, actor, &input.terms).await?,
        Command::ConfirmBalance(id, input) => {
            if !allow_new {
                return Err(not_found(
                    "VOYAGE_BALANCE_UNAVAILABLE",
                    "New balance approvals are unavailable.",
                ));
            }
            balance::apply(conn, actor, id, input).await?;
            id
        }
        Command::Change(id, action, input) => {
            let watch = load(conn, actor, id).await?;
            check_revision(&watch, input.expected_revision)?;
            let status = action.next_status(&watch.status)?;
            let changed = sqlx::query(
                "UPDATE public.desk_spread_watches
                    SET status = $1, revision = revision + 1, updated_at = clock_timestamp()
                  WHERE user_id = $2 AND organization_id = $3 AND id = $4 AND revision = $5
                    AND status = $6 AND cutoff_at > clock_timestamp()",
            )
            .bind(status)
            .bind(actor.user_id)
            .bind(actor.organization_id)
            .bind(id)
            .bind(watch.revision)
            .bind(&watch.status)
            .execute(&mut *conn)
            .await
            .map_err(|_| ApiError::database())?;
            if changed.rows_affected() != 1 {
                return Err(inactive());
            }
            spread::revoke(conn, actor, id).await?;
            if watch.terms.physical() {
                super::triggers::physical_offer::revoke(conn, actor, id).await?;
            }
            id
        }
    };
    if revised {
        super::triggers::port_savings::revoke(conn, actor, id).await?;
    }
    let watch = load(conn, actor, id).await?;
    let response = json!(watch);
    sqlx::query(
        "INSERT INTO public.desk_watch_commands
            (user_id, organization_id, command_id, watch_id, revision, operation, request_digest, response)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(command_id)
    .bind(id)
    .bind(watch.revision)
    .bind(operation)
    .bind(digest)
    .bind(&response)
    .execute(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    let event = user_event(
        &actor,
        AuditKind::WatchChanged,
        json!({"watch_id": id, "revision": watch.revision, "operation": operation, "command_id": command_id}),
    );
    append_audit(conn, event).await?;
    Ok(response)
}

async fn insert_watch(
    conn: &mut PgConnection,
    actor: DeskActor,
    terms: &VoyageTerms,
) -> Result<Uuid, ApiError> {
    terms.validate(Utc::now())?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.desk_spread_watches
          WHERE user_id = $1 AND organization_id = $2 AND status IN ('active','paused')
            AND cutoff_at > statement_timestamp()",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    if count >= MAX_OPEN {
        return Err(conflict(
            "WATCH_LIMIT",
            "Stop one of your 50 open voyage watches before adding another.",
        ));
    }
    let id = Uuid::new_v4();
    let requirement_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO public.desk_requirements (id, user_id, organization_id, terms)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(requirement_id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(sqlx::types::Json(terms))
    .execute(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    let inserted = sqlx::query(
        "INSERT INTO public.desk_spread_watches
            (id, user_id, organization_id, requirement_id, cutoff_at, reminder_at)
         SELECT $1, $2, $3, $4, $5, $6 WHERE $5::timestamptz > clock_timestamp()",
    )
    .bind(id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(requirement_id)
    .bind(terms.cutoff_at)
    .bind(terms.cutoff_at - LEAD_TIME)
    .execute(conn)
    .await
    .map_err(|_| ApiError::database())?;
    if inserted.rows_affected() != 1 {
        return Err(invalid_request("Choose a future booking deadline."));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn watch() -> Watch {
        let cutoff_at = DateTime::from_timestamp(1_900_000_000, 0).unwrap();
        Watch {
            id: Uuid::new_v4(),
            revision: 1,
            status: "active".into(),
            terms: VoyageTerms {
                vessel: "Aurora".into(),
                port: "Rotterdam".into(),
                product: "Biomethanol".into(),
                delivery_window: "Friday afternoon".into(),
                quantity_mt: "500".into(),
                coverage: Coverage::Hedged(Hedge {
                    entry_usd_per_mt: "2000".into(),
                    hedge_period: "January matched index".into(),
                    matched_long: true,
                    target_usd_per_mt: "35".into(),
                    comparator: Comparator::Lt,
                }),
                cutoff_at,
                timezone: "Europe/Amsterdam".into(),
                heads_up_hours: None,
            },
            remind_at: cutoff_at - LEAD_TIME,
            reminded_at: None,
            reminder_suppressed: false,
            coverage_hold_id: None,
            coverage_confirmed_at: None,
            balance_review_id: None,
            balance_review_required: None,
            open_balance: None,
        }
    }

    pub(super) fn physical_watch() -> Watch {
        let mut physical = watch();
        physical.terms.coverage = Coverage::Physical {
            objective: Objective::Physical,
        };
        physical
    }

    #[test]
    fn a_physical_requirement_is_explicit_and_never_partially_hedged() {
        let saved = physical_watch();
        let mut value = json!(saved.terms);
        value["command_id"] = json!(Uuid::new_v4());
        value["heads_up_hours"] = json!(24);
        let create = serde_json::from_value::<Create>(value.clone()).unwrap();
        assert_eq!(json!(create), value);
        assert!(create.terms.validate(saved.remind_at).is_ok());
        assert!(create.terms.hedge().is_err());
        assert!(create.terms.validate(saved.terms.cutoff_at).is_err());
        let mut empty_lead = value.clone();
        empty_lead["heads_up_hours"] = Value::Null;
        assert!(serde_json::from_value::<Create>(empty_lead).is_err());
        let legacy = json!(watch().terms);
        for field in [
            "entry_usd_per_mt",
            "hedge_period",
            "target_usd_per_mt",
            "matched_long",
            "comparator",
        ] {
            assert!(value.get(field).is_none());
            for extra in [legacy[field].clone(), Value::Null] {
                let mut mixed = value.clone();
                mixed[field] = extra;
                assert!(serde_json::from_value::<Create>(mixed).is_err(), "{field}");
            }
        }
        for bad in [
            Value::Null,
            json!("Physical"),
            json!("hedge"),
            json!(false),
            json!({"physical":null}),
        ] {
            let mut malformed = value.clone();
            malformed["objective"] = bad;
            assert!(serde_json::from_value::<Create>(malformed).is_err());
        }
        value.as_object_mut().unwrap().remove("objective");
        assert!(serde_json::from_value::<Create>(value.clone()).is_err());
        value["matched_long"] = json!(false);
        assert!(serde_json::from_value::<Create>(value).is_err());
        let mut old = legacy;
        old["matched_long"] = json!(false);
        assert!(serde_json::from_value::<VoyageTerms>(old).is_err());
    }

    #[test]
    fn legacy_hedge_command_bytes_survive_the_new_variant() {
        let mut old = create_value();
        old["heads_up_hours"] = Value::Null;
        let accepted: Create = serde_json::from_value(old).unwrap();
        assert!(json!(accepted).get("heads_up_hours").is_none());
        let mut terms = watch().terms;
        terms.heads_up_hours = Some(24);
        terms.hedge_mut().target_usd_per_mt = "-0.25".into();
        let command = Command::Create(Box::new(Create {
            command_id: Uuid::from_u128(1),
            terms,
        }));
        let legacy = concat!(
            r#"{"create":{"command_id":"00000000-0000-0000-0000-000000000001","vessel":"Aurora","port":"Rotterdam","product":"Biomethanol","#,
            r#""delivery_window":"Friday afternoon","quantity_mt":"500","entry_usd_per_mt":"2000","hedge_period":"January matched index","#,
            r#""matched_long":true,"target_usd_per_mt":"-0.25","comparator":"lt","cutoff_at":"2030-03-17T17:46:40Z","#,
            r#""timezone":"Europe/Amsterdam","heads_up_hours":24}}"#,
        );
        assert_eq!(serde_json::to_string(&command).unwrap(), legacy);
        assert_eq!(command.digest().unwrap(), Sha256::digest(legacy).to_vec());
    }

    fn create_value() -> Value {
        let mut value = json!(watch().terms);
        value["command_id"] = json!(Uuid::new_v4());
        value
    }

    #[test]
    fn history_projects_current_watch_only_for_its_exact_draft() {
        let mut current = watch();
        current.revision = 3;
        current.status = "stopped".into();
        let command_id = Uuid::new_v4();
        let mut draft = json!({"terms":current.terms});
        let mut changed = draft.clone();
        changed["terms"]["quantity_mt"] = json!("600");
        let mut unrelated = draft.clone();
        let expected = json!(current);
        apply_saved(
            vec![
                (command_id, &mut draft),
                (command_id, &mut changed),
                (Uuid::new_v4(), &mut unrelated),
            ],
            vec![SavedDraft {
                command_id,
                command_revision: 1,
                request_digest: vec![],
                watch: current,
            }],
        );
        assert_eq!(draft["saved_watch"], expected);
        assert!(changed.get("saved_watch").is_none());
        assert!(unrelated.get("saved_watch").is_none());
    }

    #[test]
    fn all_watch_reads_and_command_receipts_use_the_same_flat_shape() {
        let watch = watch();
        let mut expected = json!(watch.terms);
        expected["watch_id"] = json!(watch.id);
        expected["revision"] = json!(1);
        expected["status"] = json!("active");
        expected["remind_at"] = json!(watch.remind_at);
        expected["reminded_at"] = Value::Null;
        expected["reminder_suppressed"] = json!(false);
        assert_eq!(json!(watch), expected);
    }

    #[test]
    fn optional_check_in_is_bounded_and_part_of_the_reviewed_command() {
        let original = create_value();
        let create = |value| serde_json::from_value::<Create>(value).unwrap();
        assert!(original.get("heads_up_hours").is_none());
        let digest = Command::Create(Box::new(create(original.clone())))
            .digest()
            .unwrap();
        for hours in [0, 1, 24, 168, 169] {
            let mut request = original.clone();
            request["heads_up_hours"] = json!(hours);
            let body = create(request);
            assert_eq!(
                body.terms.validate(Utc::now()).is_ok(),
                (1..=168).contains(&hours)
            );
            assert_ne!(Command::Create(Box::new(body)).digest().unwrap(), digest);
        }
    }

    #[test]
    fn owner_and_worker_fields_cannot_be_supplied_on_create() {
        let mut value = create_value();
        let input: Create = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(json!(input), value);
        for field in [
            "organization_id",
            "user_id",
            "watch_id",
            "status",
            "remind_at",
            "reminder_suppressed",
            "reminded_at",
            "mode",
            "revision",
        ] {
            value[field] = json!("extra");
            assert!(
                serde_json::from_value::<Create>(value.clone()).is_err(),
                "{field}"
            );
            value.as_object_mut().unwrap().remove(field);
        }
        value.as_object_mut().unwrap().remove("matched_long");
        assert!(serde_json::from_value::<Create>(value).is_err());
    }

    #[test]
    fn required_terms_are_bounded_and_match_the_full_volume() {
        let mut terms = watch().terms;
        let now = terms.cutoff_at - Duration::hours(1);
        assert!(terms.validate(now).is_ok());
        for invalid in [
            "",
            " ",
            " hidden",
            "hello\nworld",
            "trailing ",
            &"舶".repeat(121),
        ] {
            terms.vessel = invalid.to_string();
            assert!(terms.validate(now).is_err());
        }
        terms.vessel = "舶".repeat(120);
        assert!(terms.validate(now).is_ok());
        terms.hedge_mut().matched_long = false;
        assert!(terms.validate(now).is_err());
    }

    #[test]
    fn cutoff_is_strict_but_urgent_bookings_can_be_saved() {
        let mut terms = watch().terms;
        let cutoff = terms.cutoff_at;
        assert!(terms.validate(cutoff - Duration::seconds(10)).is_ok());
        assert!(terms.validate(cutoff).is_err());
        assert!(terms.validate(cutoff + Duration::hours(1)).is_err());
        terms.timezone = "Example/Unknown".into();
        assert!(terms.validate(cutoff - Duration::hours(1)).is_err());
    }

    #[test]
    fn numbers_are_compatible_with_the_client_decimal_parser() {
        for good in ["0", "000001", "0.000001", "100000.000000"] {
            assert!(valid_decimal_shape(good), "{good}");
        }
        for bad in [
            "",
            ".5",
            "5.",
            "1.2.3",
            "1.0000000",
            "0000001",
            "-0",
            "+0",
            "1e0",
            "１",
        ] {
            assert!(!valid_decimal_shape(bad), "{bad}");
        }
    }

    #[test]
    fn exact_target_can_be_signed_but_price_and_quantity_are_positive() {
        let mut value = json!(watch().terms);
        let now = watch().remind_at;
        for field in ["quantity_mt", "entry_usd_per_mt", "target_usd_per_mt"] {
            let original = value[field].clone();
            for invalid in [
                "1.0000001",
                "100000.000001",
                "-100001",
                "NaN",
                "1e2",
                "",
                "1 2",
            ] {
                value[field] = json!(invalid);
                let terms: VoyageTerms = serde_json::from_value(value.clone()).unwrap();
                assert!(terms.validate(now).is_err());
            }
            for allowed in ["-35", "0", "0.000001", "100000"] {
                value[field] = json!(allowed);
                let terms: VoyageTerms = serde_json::from_value(value.clone()).unwrap();
                assert_eq!(
                    terms.validate(now).is_ok(),
                    field == "target_usd_per_mt" || allowed == "0.000001" || allowed == "100000"
                );
            }
            value[field] = original;
        }
    }

    #[test]
    fn retries_bind_the_operation_revision_watch_and_terms() {
        let mut value = create_value();
        let command = |v| {
            Command::Create(Box::new(serde_json::from_value(v).unwrap()))
                .digest()
                .unwrap()
        };
        let digest = command(value.clone());
        let id = value.as_object_mut().unwrap().remove("command_id").unwrap();
        value["command_id"] = id.clone();
        assert_eq!(digest, command(value.clone()));
        value["comparator"] = json!("lte");
        assert_ne!(digest, command(value));
        let change = |watch_id, action, revision| {
            Command::Change(
                watch_id,
                action,
                Change {
                    command_id: serde_json::from_value(id.clone()).unwrap(),
                    expected_revision: revision,
                },
            )
            .digest()
            .unwrap()
        };
        let watch_id = Uuid::new_v4();
        let paused = change(watch_id, Action::Pause, 1);
        assert_ne!(paused, change(watch_id, Action::Stop, 1));
        assert_ne!(paused, change(Uuid::new_v4(), Action::Pause, 1));
        assert_ne!(paused, change(watch_id, Action::Pause, 2));
    }

    #[test]
    fn stopped_or_expired_revisions_cannot_be_reactivated() {
        for status in ["expired", "stopped"] {
            for action in [Action::Pause, Action::Resume, Action::Stop] {
                assert!(action.next_status(status).is_err());
            }
        }
        assert_eq!(Action::Pause.next_status("active").unwrap(), "paused");
        assert_eq!(Action::Resume.next_status("paused").unwrap(), "active");
        assert_eq!(Action::Stop.next_status("paused").unwrap(), "stopped");
        assert_eq!(Action::Stop.next_status("active").unwrap(), "stopped");
        assert!(check_revision(&watch(), 0).is_err());
    }
}
