//! Buyer opt-in for a matched, firm spread. Every new source observation
//! evaluates the pair, even without an open chat or a running model turn.
//! Only the private status endpoint returns quote values.
mod alerts;
pub(in crate::desk) mod chat;
mod connectors;
mod evidence;
mod lifetime;
mod math;
pub(super) mod physical;
mod question;
pub(in crate::desk) mod reference;
pub(in crate::desk) mod retention;
mod timed;

use super::*;
use crate::AppState;
use crate::{
    desk::{artifacts::DeskArtifact, profile, routes::CONTROL_LOCK},
    runtime::desk_config::DeskOptions,
};
use axum::response::IntoResponse;
use reference::Reference;

const MONITOR: &str = "/api/desk/watches/{watch_id}/monitor";
const INPUTS: &str = "/api/desk/spread-feeds/{leg}";

pub(in crate::desk) fn routes(firm: bool) -> Router<DeskRuntime> {
    let routes = Router::new().route(MONITOR, get(status).post(set_enabled));
    if firm {
        routes.route(
            INPUTS,
            get(connectors::subscriptions).post(connectors::deliver),
        )
    } else {
        routes
    }
}

pub(in crate::desk) fn can_monitor(options: &DeskOptions, actor: DeskActor) -> bool {
    eligible(options, actor)
        || (actor.role == DeskRole::Buyer
            && options.enabled
            && options.watches_enabled
            && options.book_watches_enabled)
}

pub(in crate::desk) fn eligible(options: &DeskOptions, actor: DeskActor) -> bool {
    options.spreads_configured()
        && actor.role == DeskRole::Buyer
        && options.spread_connectors.iter().any(|source| {
            source.user_id == actor.user_id && source.organization_id == actor.organization_id
        })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Consent {
    enabled: bool,
    expected_revision: i32,
    expected_version: i32,
    #[serde(default)]
    expected_enabled: bool,
    reference: Option<Reference>,
    /// For a time-qualified review the server looks up the original
    /// deadline. The client cannot set or refresh it with a duration.
    review_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct Monitor {
    watch_id: Uuid,
    subscription_id: Uuid,
    watch_revision: i32,
    enabled: bool,
    version: i32,
    mode: String,
    reference_terms: Option<Value>,
    reference_until: Option<DateTime<Utc>>,
    swap_seq: i64,
    supply_seq: i64,
    swap_quote: Option<Value>,
    supply_quote: Option<Value>,
    latched: bool,
    episode: i64,
}

impl Monitor {
    fn live(&self, mode: &str, watch: &Watch, now: DateTime<Utc>) -> bool {
        self.enabled
            && !watch.terms.physical()
            && self.mode == mode
            && self.watch_revision == watch.revision
            && (mode == "firm" || self.reference_until.is_some_and(|end| end > now))
    }
    fn prices(&self, watch: &Watch, now: DateTime<Utc>) -> Value {
        math::evaluate(
            self.swap_quote.as_ref(),
            self.supply_quote.as_ref(),
            watch,
            now,
        )
    }
}

fn database(_: sqlx::Error) -> ApiError {
    ApiError::database()
}

async fn db_now(conn: &mut PgConnection) -> Result<DateTime<Utc>, ApiError> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(conn)
        .await
        .map_err(database)
}

// Serialize opt-in and reads with administrator pauses. Do not hold this
// lock while waiting on a network request.
async fn controls(conn: &mut PgConnection) -> Result<(), ApiError> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(CONTROL_LOCK)
        .execute(conn)
        .await
        .map_err(database)?;
    Ok(())
}

// Caller holds the exclusive control lock. While an operator pause applies,
// even a withdrawal can be refused. Clear both prices on entry, then move
// the observation cutoff on resume so delayed messages cannot restore them.
// Keep sequence numbers and the crossing latch across the interruption.
pub(in crate::desk) async fn invalidate_for_pause(
    conn: &mut PgConnection,
    change: &profile::ControlUpdate,
) -> Result<(), ApiError> {
    sqlx::query(
        "UPDATE public.desk_spread_monitors
            SET swap_quote=jsonb_build_object('invalid','stale','observed_at',statement_timestamp()),
                supply_quote=jsonb_build_object('invalid','stale','observed_at',statement_timestamp()),
                updated_at=statement_timestamp()
          WHERE enabled AND mode='firm' AND
            ($1='global' OR ($1='user' AND user_id=$2) OR ($1='organization' AND organization_id=$2))",
    )
    .bind(&change.scope)
    .bind(change.scope_id)
    .execute(conn)
    .await
    .map_err(database)?;
    Ok(())
}

async fn monitor(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
) -> Result<Option<Monitor>, ApiError> {
    sqlx::query_as("SELECT watch_id, subscription_id, watch_revision, enabled, version,
                  swap_seq, supply_seq, swap_quote, supply_quote, latched, episode, mode, reference_terms, reference_until
             FROM public.desk_spread_monitors
            WHERE watch_id=$1 AND user_id=$2 AND organization_id=$3")
        .bind(id).bind(actor.user_id).bind(actor.organization_id)
        .fetch_optional(conn).await.map_err(database)
}

async fn view(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    watch: &Watch,
    row: Option<&Monitor>,
    mode: &str,
) -> Result<Value, ApiError> {
    let mut now = db_now(conn).await?;
    if watch.status != "active" || watch.terms.cutoff_at <= now {
        return Err(inactive());
    }
    let hedge = watch.terms.hedge()?;
    let live = row.filter(|r| r.live(mode, watch, now));
    let mut value = json!({
        "watch_id":watch.id, "revision":watch.revision, "version":row.map_or(0, |m| m.version),
        "mode":mode,"enabled":live.is_some(), "state":"off", "server_time":now,
        "vessel":watch.terms.vessel, "port":watch.terms.port, "product":watch.terms.product,
        "delivery_window":watch.terms.delivery_window, "hedge_period":hedge.hedge_period,
        "quantity_mt":watch.terms.quantity_mt, "entry_usd_per_mt":hedge.entry_usd_per_mt,
        "target_usd_per_mt":hedge.target_usd_per_mt, "comparator":hedge.comparator,
        "cutoff_at":watch.terms.cutoff_at, "timezone":watch.terms.timezone
    });
    if mode == "book" {
        value["book_supported"] = json!(physical::supported(&app.policy, watch, now));
    }
    if let Some(id) = watch.coverage_hold_id {
        value["state"] = json!("coverage_hold");
        value["coverage_hold_id"] = json!(id);
        return Ok(value);
    }
    if let Some(current) = live {
        let prices = if mode == "book" {
            let quote = reference::snapshot(conn, app, actor, watch, current, now).await?;
            now = db_now(conn).await?;
            if watch.terms.cutoff_at <= now {
                return Err(inactive());
            }
            value["server_time"] = json!(now);
            if !current.live(mode, watch, now) {
                value["enabled"] = json!(false);
                return Ok(value);
            }
            value["reference_until"] = json!(current.reference_until);
            value["reference"] = json!(current.reference_terms);
            if quote.valid_until.is_some_and(|end| end <= now) {
                reference::no_offer()
            } else {
                quote.body
            }
        } else {
            current.prices(watch, now)
        };
        let Value::Object(fields) = prices else {
            return Err(ApiError::internal());
        };
        value
            .as_object_mut()
            .ok_or_else(ApiError::internal)?
            .extend(fields);
    }
    Ok(value)
}

/// The latch also survives a missing quote. Before a delayed push, verify
/// the same live comparison the owner will see when opening the alert.
pub(in crate::desk) async fn crossing_until(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    id: Uuid,
    revision: i32,
) -> Result<Option<DateTime<Utc>>, ApiError> {
    let options = &app.config.phase2.desk;
    let watch = load(conn, actor, id).await?;
    if watch.status != "active"
        || watch.terms.physical()
        || watch.coverage_hold_id.is_some()
        || watch.revision != revision
        || !can_monitor(options, actor)
    {
        return Ok(None);
    }
    let Some(row) = monitor(conn, actor, id).await? else {
        return Ok(None);
    };
    let mode = if eligible(options, actor) {
        "firm"
    } else {
        "book"
    };
    if !row.latched || !row.live(mode, &watch, Utc::now()) {
        return Ok(None);
    }
    let prices = view(conn, app, actor, &watch, Some(&row), mode).await?;
    if prices["state"] != "inside" {
        return Ok(None);
    }
    Ok(math::instant(&prices["valid_until"]).ok())
}

async fn status(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    access(&runtime, id, &headers, None).await
}

async fn set_enabled(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let consent = match body::<Consent>(request).await {
        Ok(input) => input,
        Err(err) => return private(err.into_response()),
    };
    access(&runtime, id, &headers, Some(consent)).await
}

async fn access(
    runtime: &DeskRuntime,
    id: Uuid,
    headers: &HeaderMap,
    change: Option<Consent>,
) -> Response {
    let app = runtime.app.clone();
    // Stopping must remain possible while Desk is paused.
    let stop = change.as_ref().is_some_and(|request| !request.enabled);
    let method = if change.is_some() { "POST" } else { "GET" };
    let result = authenticated(runtime, headers, method, MONITOR, Gate::Trader, move |tx| {
        Box::pin(async move {
            let actor = buyer(tx)?;
            if !stop && !can_monitor(&app.config.phase2.desk, actor) {
                return Err(not_found(
                    "SPREAD_UNAVAILABLE",
                    "Spread feeds are unavailable.",
                ));
            }
            let conn = tx.connection();
            controls(conn).await?;
            if !stop {
                profile::ensure_not_paused(conn, &actor).await?;
            }
            let watch = load(conn, actor, id).await?;
            if watch.status != "active" {
                return Err(inactive());
            }
            watch.terms.hedge()?;
            let mut row = monitor(conn, actor, id).await?;
            let mode = if stop && row.as_ref().is_some_and(|m| m.mode == "book") {
                "book"
            } else if eligible(&app.config.phase2.desk, actor)
                || (stop && row.as_ref().is_some_and(|m| m.mode == "firm"))
            {
                "firm"
            } else {
                "book"
            };
            if let Some(mut request) = change {
                check_revision(&watch, request.expected_revision)?;
                if request.enabled {
                    watch.require_coverage()?;
                }
                if request.expected_version < 0 {
                    return Err(invalid_request("Use the current spread watch version."));
                }
                if request.enabled && mode == "book" {
                    request
                        .reference
                        .as_mut()
                        .ok_or_else(|| {
                            invalid_request("Choose a bid and charges for this comparison.")
                        })?
                        .normalize()?;
                } else if request.reference.is_some() || request.review_id.is_some() {
                    return Err(invalid_request(
                        "Quote assumptions can only be used for a book comparison.",
                    ));
                }
                let limit = match request.review_id {
                    Some(review_id) => {
                        Some(timed::approved_limit(conn, actor, id, &request, review_id).await?)
                    }
                    None => None,
                };
                let now = db_now(conn).await?;
                watch.terms.validate(now)?;
                if request.enabled
                    && mode == "book"
                    && !physical::supported(&app.policy, &watch, now)
                {
                    return Err(invalid_request(
                        "An exact, supported Verdaxis market and full trade size are required.",
                    ));
                }
                if limit.is_some_and(|end| end <= now) {
                    return Err(timed::expired());
                }
                let current = row.as_ref().map_or(0, |existing| existing.version);
                let same = row.as_ref().is_some_and(|existing| {
                    existing.watch_revision == watch.revision
                        && existing.mode == mode
                        && existing.enabled == request.enabled
                        && existing.reference_terms == request.reference.as_ref().map(|r| json!(r))
                        && limit.is_none_or(|end| {
                            existing.reference_until.is_some_and(|old| old <= end)
                        })
                });
                let repeated = same && current.checked_sub(1) == Some(request.expected_version);
                if current != request.expected_version && !repeated {
                    return Err(conflict(
                        "MONITOR_VERSION_CONFLICT",
                        "The spread watch changed. Check its current status.",
                    ));
                }
                let live = row.as_ref().is_some_and(|r| r.live(mode, &watch, now));
                // Replacing a running comparison uses a different confirmation from
                // starting one. Expiry while the buyer reads must not restart it.
                if !repeated
                    && request.enabled
                    && mode == "book"
                    && (request.expected_enabled || !same)
                    && request.expected_enabled != live
                {
                    return Err(conflict(
                        "MONITOR_VERSION_CONFLICT",
                        "The spread watch changed. Check its current status.",
                    ));
                }
                // A lost response must not extend a reference or replace a later decision.
                let change_needed = if request.enabled {
                    !live || !same
                } else {
                    row.as_ref().is_some_and(|m| m.enabled)
                };
                if !repeated && change_needed {
                    // A revised delivery fee cannot refresh a dealer bid. Even a
                    // complete new set with an unchanged bid keeps its deadline.
                    let until = request.reference.as_ref().map(|terms| {
                        let end = (now + Duration::minutes(15)).min(watch.terms.cutoff_at);
                        let end = limit.map_or(end, |specified| end.min(specified));
                        if live
                            && let Some(previous) = row.as_ref()
                            && previous
                                .reference_terms
                                .as_ref()
                                .is_some_and(|r| terms.same_bid(r))
                        {
                            return previous.reference_until.unwrap_or(now).min(end);
                        }
                        end
                    });
                    // A correction during an active book watch can leave
                    // the buyer inside the very same opportunity. Rotate
                    // the approval but keep that crossing quiet until an
                    // eligible offer actually falls outside the target.
                    let latched = live
                        && request.enabled
                        && mode == "book"
                        && row.as_ref().is_some_and(|m| m.latched);
                    toggle(conn, actor, &watch, &request, mode, until, latched).await?;
                    row = monitor(conn, actor, id).await?;
                }
            }
            view(conn, &app, actor, &watch, row.as_ref(), mode).await
        })
    })
    .await;
    private(respond(result))
}

// No provider or model can call this write. The watch owner confirms in
// the client. Each change rotates the subscription ID and erases prices,
// so delayed traffic cannot authorize a later monitoring session.
async fn toggle(
    conn: &mut PgConnection,
    actor: DeskActor,
    watch: &Watch,
    request: &Consent,
    mode: &str,
    until: Option<DateTime<Utc>>,
    latched: bool,
) -> Result<(), ApiError> {
    let enabled = request.enabled;
    let version = request.expected_version;
    let changed = sqlx::query(
        "INSERT INTO public.desk_spread_monitors AS m
          (watch_id, user_id, organization_id, watch_revision, subscription_id, enabled,mode,reference_terms,reference_until)
          VALUES ($1,$2,$3,$4,$5,$6,$8,$9,$10)
          ON CONFLICT (watch_id) DO UPDATE SET
            watch_revision=EXCLUDED.watch_revision, subscription_id=EXCLUDED.subscription_id,
            enabled=EXCLUDED.enabled, mode=EXCLUDED.mode, reference_terms=EXCLUDED.reference_terms,
            reference_until=EXCLUDED.reference_until, purge_at=EXCLUDED.purge_at, checked_at=NULL, version=m.version+1, swap_seq=0, supply_seq=0,
            swap_quote=NULL, supply_quote=NULL, latched=$11, episode=0,
            last_event_at=NULL, last_suppressed_at=NULL, updated_at=clock_timestamp()
          WHERE m.user_id=$2 AND m.organization_id=$3 AND m.version=$7",
    ).bind(watch.id).bind(actor.user_id).bind(actor.organization_id).bind(watch.revision)
     .bind(Uuid::new_v4()).bind(enabled).bind(version).bind(mode)
     .bind(request.reference.as_ref().map(|r|json!(r))).bind(until).bind(latched)
     .execute(&mut *conn).await.map_err(database)?;
    if changed.rows_affected() != 1 {
        return Err(conflict(
            "MONITOR_VERSION_CONFLICT",
            "The spread watch changed. Check its current status.",
        ));
    }
    append_audit(conn, user_event(&actor, AuditKind::WatchChanged, json!({
        "watch_id":watch.id,"revision":watch.revision,"version":version+1,
        "mode":mode,"operation":if enabled {"start_spread_monitor"} else {"stop_spread_monitor"}
    }))).await
}

// Voyage pauses, resumes and stops invalidate all source authority. Pausing
// also clears quotes, even if the deployment has since disabled monitoring.
pub(super) async fn revoke(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
) -> Result<(), ApiError> {
    sqlx::query("UPDATE public.desk_spread_monitors SET enabled=false, version=version+1,
                   swap_quote=NULL, supply_quote=NULL, reference_terms=NULL,reference_until=NULL,latched=false, updated_at=clock_timestamp()
                 WHERE watch_id=$1 AND user_id=$2 AND organization_id=$3 AND enabled")
        .bind(id).bind(actor.user_id).bind(actor.organization_id)
        .execute(conn).await.map_err(database)?;
    Ok(())
}

fn artifact(watch: &Watch, kind: &str) -> DeskArtifact {
    DeskArtifact::SpreadMonitor {
        question: None,
        expected_version: None,
        expected_enabled: None,
        review_until: None,
        artifact_id: Uuid::new_v4(),
        watch_id: watch.id,
        revision: watch.revision,
        kind: kind.to_owned(),
        reference: None,
        vessel: watch.terms.vessel.clone(),
        port: watch.terms.port.clone(),
        cutoff_at: watch
            .terms
            .cutoff_at
            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        timezone: watch.terms.timezone.clone(),
    }
}
