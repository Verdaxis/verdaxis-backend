//! Durable, in-Desk reminders for manual voyages. The timer can run without
//! the market reactor. It never reads prices, calls a model or submits orders.
//! A final reminder is eligible until cutoff. An optional early check-in
//! expires 45 minutes before cutoff. Each has its own durable notice key.
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    reactor::{ReactorHandle, WakeBudget, wake_budget},
    scan::{PassStop, ScanCursor, wrapped_page},
};
use crate::{
    ApiError, AppState,
    desk::{
        DeskActor, DeskRole,
        artifacts::DeskArtifact,
        audit::{self, ActorMode, AuditEvent, AuditKind},
        audit_unavailable,
        feed::{self, FeedEventKind, FeedMessage, FeedScope},
        routes::CONTROL_LOCK,
    },
};

/// An independent lane keeps order-book reads out of the deadline loop.
pub fn start_book(app: &AppState) -> Option<ReactorHandle> {
    if !crate::runtime::desk::watches_mounts(app) || !app.config.phase2.desk.book_watches_enabled {
        return None;
    }
    let app = app.clone();
    Some(ReactorHandle::spawn(move |mut stopped| async move {
        let stop = PassStop::watching(stopped.clone());
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                ()=crate::runtime::shutdown::stopped(&mut stopped)=>return,
                _=tick.tick()=>{
                    if let Err(err)=crate::desk::watches::spread::reference::pass(&app,&stop,false).await{
                        tracing::warn!(status=err.status.as_u16(),"desk book comparison failed");
                    }
                }
            }
        }
    }))
}

/// Evaluate one page now using the same membership and price checks as the service.
pub async fn book_pass(app: &AppState) -> Result<usize, ApiError> {
    crate::desk::watches::spread::reference::pass(app, &PassStop::never(), true).await
}

/// Erase expired quote bodies even when pricing has been switched off.
pub async fn retention_pass(app: &AppState) -> Result<u64, ApiError> {
    crate::desk::watches::spread::retention::sweep(app).await
}

// Expiry must keep running after a switch rollback or a model startup
// failure. This worker has no dependency on the model, alerts or a feed.
pub(crate) fn start_retention(app: &AppState) -> ReactorHandle {
    let app = app.clone();
    ReactorHandle::spawn(move |mut stopped| async move {
        let mut clean = tokio::time::interval(Duration::from_secs(30));
        clean.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = crate::runtime::shutdown::stopped(&mut stopped) => return,
                _ = clean.tick() => {
                    if let Err(err) = retention_pass(&app).await {
                        tracing::warn!(status = err.status.as_u16(), "desk spread retention pass failed");
                    }
                }
            }
        }
    })
}

pub fn start(app: &AppState) -> Option<ReactorHandle> {
    crate::runtime::desk::watches_mounts(app)
        .then(|| ReactorHandle::spawn(|stop| run(app.clone(), stop)))
}

async fn run(app: AppState, mut stopped: watch::Receiver<bool>) {
    let stop = PassStop::watching(stopped.clone());
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cursors = Cursors::default();
    loop {
        tokio::select! {
            biased;
            () = crate::runtime::shutdown::stopped(&mut stopped) => return,
            _ = tick.tick() => {
                if let Err(err) = pass(&app, Utc::now(), &stop, &mut cursors).await {
                    tracing::warn!(status = err.status.as_u16(), "desk booking reminder pass failed");
                }
            }
        }
    }
}

/// Run one page of each stage and count the feed entries committed.
pub async fn reminder_pass(app: &AppState, now: DateTime<Utc>) -> Result<usize, ApiError> {
    pass(app, now, &PassStop::never(), &mut Cursors::default()).await
}

#[derive(sqlx::FromRow)]
struct Candidate {
    id: Uuid,
    reminder_at: DateTime<Utc>,
    user_id: Uuid,
    organization_id: Uuid,
    eligible: bool,
}

#[derive(Default)]
struct Cursors {
    closing: Option<ScanCursor>,
    early: Option<ScanCursor>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Closing,
    Early,
}

// Older early notices used "daily_cap" for both decisions.
pub(in crate::desk) const EARLY_DAILY_CAP: &str = "early_daily_cap";
pub(in crate::desk) const EARLY_RESERVED: &str = "early_reserved_for_closing";

async fn pass(
    app: &AppState,
    now: DateTime<Utc>,
    stop: &PassStop,
    cursors: &mut Cursors,
) -> Result<usize, ApiError> {
    // Finals get the first page. Run both before reporting errors so one
    // failing final cannot starve the early queue on every subsequent tick.
    let closing = page(app, now, stop, &mut cursors.closing, Stage::Closing).await;
    let early = page(app, now, stop, &mut cursors.early, Stage::Early).await;
    Ok(closing? + early?)
}

async fn page(
    app: &AppState,
    now: DateTime<Utc>,
    stop: &PassStop,
    cursor: &mut Option<ScanCursor>,
    stage: Stage,
) -> Result<usize, ApiError> {
    let desk = &app.config.phase2.desk;
    if !desk.enabled || !desk.watches_enabled || stop.requested(app) {
        return Ok(0);
    }
    // Both scans use the partial active-reminders index. Limit the early
    // search to a week. Project early eligibility rather than filtering
    // rows by it: even if no one opted in, advance by one bounded page.
    let (join, window, eligible) = match stage {
        Stage::Closing => ("", "w.reminder_at <= $1 AND w.cutoff_at > $1", "true"),
        Stage::Early => (
            "JOIN public.desk_requirements r ON r.id = w.requirement_id
                AND r.user_id = w.user_id AND r.organization_id = w.organization_id
             CROSS JOIN LATERAL (SELECT CASE WHEN jsonb_typeof(r.terms->'heads_up_hours') = 'number'
                    AND r.terms->>'heads_up_hours' ~ '^[1-9][0-9]{0,2}$'
                    THEN (r.terms->>'heads_up_hours')::int END AS hours) h",
            "w.reminder_at > $1 AND w.reminder_at <= $1 + interval '168 hours'",
            "w.cutoff_at > $1::timestamptz + interval '45 minutes' AND h.hours BETWEEN 1 AND 168
             AND w.cutoff_at - make_interval(hours => h.hours) <= $1
             AND NOT EXISTS (SELECT 1 FROM public.desk_watch_notices n
                             WHERE n.watch_id = w.id
                               AND n.cutoff_at = w.cutoff_at - make_interval(hours => h.hours))",
        ),
    };
    // The cursor advances even for paused owners and locked rows. A busy
    // tenant cannot permanently hold up reminders on subsequent pages.
    let due = wrapped_page(*cursor, 200, |after, through, limit| {
        crate::run_admitted(app, move |conn| {
            Box::pin(async move {
                let sql = format!(
                    "SELECT w.id, w.reminder_at, w.user_id, w.organization_id, ({eligible}) IS TRUE AS eligible
                     FROM public.desk_spread_watches w
                     JOIN public.users u ON u.id = w.user_id AND u.organization_id = w.organization_id
                     {join}
                     WHERE w.status = 'active' AND NOT w.reminder_sent AND {window}
                       AND u.status::text = 'APPROVED' AND u.role::text = 'BUYER'
                       AND u.offboarded_at IS NULL AND NOT u.must_change_password
                       AND ($2::timestamptz IS NULL OR (w.reminder_at,w.id) > ($2,$3::uuid))
                       AND ($4::timestamptz IS NULL OR (w.reminder_at,w.id) <= ($4,$5::uuid))
                     ORDER BY w.reminder_at,w.id LIMIT $6",
                );
                sqlx::query_as::<_, Candidate>(sqlx::AssertSqlSafe(sql))
                .bind(now)
                .bind(after.map(|c| c.created_at))
                .bind(after.map(|c| c.id))
                .bind(through.map(|c| c.created_at))
                .bind(through.map(|c| c.id))
                .bind(limit)
                .fetch_all(conn)
                .await
                .map_err(|_| ApiError::database())
            })
        })
    }).await?;
    let mut posted = 0;
    let mut failure = None;
    for candidate in due {
        if stop.requested(app) {
            break;
        }
        *cursor = Some(ScanCursor {
            id: candidate.id,
            created_at: candidate.reminder_at,
        });
        if !candidate.eligible {
            continue;
        }
        let actor = DeskActor {
            user_id: candidate.user_id,
            organization_id: candidate.organization_id,
            role: DeskRole::Buyer,
        };
        let result = crate::run_admitted(app, move |conn| {
            Box::pin(store(conn, actor, candidate.id, now, stage))
        })
        .await;
        match result {
            Ok(Some((event, until))) => {
                super::push::dispatch_watch(app, actor, &event, until);
                app.desk_feed
                    .publish(FeedScope::of(&actor), FeedMessage::ProactiveCard { event });
                posted += 1;
            }
            Ok(None) => {}
            Err(err) => failure = Some(err),
        }
    }
    failure.map_or(Ok(posted), Err)
}

#[derive(sqlx::FromRow)]
struct Reminder {
    revision: i32,
    cutoff_at: DateTime<Utc>,
    vessel: String,
    port: String,
    timezone: String,
    heads_up_hours: Option<String>,
}

impl Reminder {
    fn card(&self, id: Uuid, hours: Option<u16>) -> (String, DeskArtifact) {
        let zone = self
            .timezone
            .parse::<chrono_tz::Tz>()
            .unwrap_or(chrono_tz::UTC);
        let prompt = if hours.is_some() {
            "Time to request fresh quotes."
        } else {
            "Check a fresh quote."
        };
        let format = if self.cutoff_at.timestamp() % 60 == 0
            && self.cutoff_at.timestamp_subsec_nanos() == 0
        {
            "%Y-%m-%d %H:%M %:z"
        } else {
            "%Y-%m-%d %H:%M:%S%.f %:z"
        };
        let summary = format!(
            "Booking for {} in {} closes at {} ({}). {prompt}",
            self.vessel,
            self.port,
            self.cutoff_at.with_timezone(&zone).format(format),
            zone
        );
        let artifact = DeskArtifact::BookingReminder {
            artifact_id: Uuid::new_v4(),
            watch_id: id,
            revision: self.revision,
            cutoff_at: self.cutoff_at.to_rfc3339_opts(SecondsFormat::AutoSi, true),
            vessel: self.vessel.clone(),
            port: self.port.clone(),
            timezone: self.timezone.clone(),
            heads_up_hours: hours,
        };
        (summary, artifact)
    }
}

/// Under the per-owner wake lock, give imminent bookings precedence
/// over early reminders and optional spread notifications.
pub(in crate::desk) async fn reserve_for_closing(
    conn: &mut PgConnection,
    actor: DeskActor,
    now: DateTime<Utc>,
    remaining: i64,
) -> Result<bool, ApiError> {
    let database = |_| ApiError::database();
    let finals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.desk_spread_watches
              WHERE user_id = $1 AND organization_id = $2
                AND status = 'active' AND NOT reminder_sent AND cutoff_at > $3
                AND reminder_at < date_trunc('day', $3::timestamptz, 'UTC') + interval '24 hours'",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(now)
    .fetch_one(conn)
    .await
    .map_err(database)?;
    Ok(remaining <= finals)
}

async fn store(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    now: DateTime<Utc>,
    stage: Stage,
) -> Result<Option<(Value, DateTime<Utc>)>, ApiError> {
    let database = |_| ApiError::database();
    let mut tx = conn
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
        .await
        .map_err(database)?;
    // An administrator changes Desk controls under the matching exclusive
    // lock. A pause or lower cap in progress takes precedence over this pass.
    let controls_ready: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
        .bind(CONTROL_LOCK)
        .fetch_one(&mut *tx)
        .await
        .map_err(database)?;
    if !controls_ready {
        return Ok(None);
    }
    let budget = wake_budget(&mut tx, actor, now).await?;
    if matches!(budget, WakeBudget::Paused) {
        return Ok(None);
    }
    // The scan provided an ID, never authority or terms. Read the latest
    // revision under lock. A pause/stop already in progress wins this pass.
    let reminder = sqlx::query_as::<_, Reminder>(
        "SELECT w.revision, w.cutoff_at, r.terms->>'vessel' AS vessel, r.terms->>'port' AS port,
                r.terms->>'timezone' AS timezone, r.terms->>'heads_up_hours' AS heads_up_hours
         FROM public.desk_spread_watches w
         JOIN public.desk_requirements r ON r.id = w.requirement_id
           AND r.user_id = w.user_id AND r.organization_id = w.organization_id
         JOIN public.users u ON u.id = w.user_id AND u.organization_id = w.organization_id
         WHERE w.id = $1 AND w.user_id = $2 AND w.organization_id = $3
           AND w.status = 'active' AND NOT w.reminder_sent
           AND ($5 OR w.reminder_at <= $4) AND w.cutoff_at > GREATEST($4,clock_timestamp())
           AND u.status::text = 'APPROVED' AND u.role::text = 'BUYER'
           AND u.offboarded_at IS NULL AND NOT u.must_change_password
         FOR UPDATE OF w SKIP LOCKED FOR SHARE OF u SKIP LOCKED",
    )
    .bind(id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(now)
    .bind(stage == Stage::Early)
    .fetch_optional(&mut *tx)
    .await
    .map_err(database)?;
    let Some(reminder) = reminder else {
        return Ok(None);
    };
    // The existing unique (watch_id, cutoff_at) ledger records one entry
    // per deadline. A check-in uses its own deadline, leaving the booking
    // cutoff and its reminder_sent bit exclusively for the closing reminder.
    let (deadline, hours, trigger_kind) = match stage {
        Stage::Closing => (reminder.cutoff_at, None, "booking_reminder"),
        Stage::Early => {
            let Some(hours @ 1..=168) = reminder
                .heads_up_hours
                .as_deref()
                .and_then(|s| s.parse::<u16>().ok())
            else {
                return Ok(None);
            };
            let early = reminder.cutoff_at - chrono::Duration::hours(i64::from(hours));
            if now < early || now >= reminder.cutoff_at - chrono::Duration::minutes(45) {
                return Ok(None);
            }
            (early, Some(hours), "booking_heads_up")
        }
    };
    // wake_budget holds the owner's lock through commit. Leave enough wakes
    // for every outstanding final before the UTC reset, including overdue
    // reminders whose booking deadline has not yet passed.
    let reserve_for_finals =
        if let (Stage::Early, WakeBudget::Available { remaining }) = (stage, &budget) {
            reserve_for_closing(&mut tx, actor, now, *remaining).await?
        } else {
            false
        };
    let (event, event_id, suppression) =
        if reserve_for_finals || matches!(budget, WakeBudget::Capped) {
            // Record suppression once, never replay a capped reminder after midnight.
            let reason = match stage {
                Stage::Closing => "daily_cap",
                Stage::Early if reserve_for_finals => EARLY_RESERVED,
                Stage::Early => EARLY_DAILY_CAP,
            };
            (None, None, Some(reason))
        } else {
            let (text, artifact) = reminder.card(id, hours);
            let event = feed::append_feed_event(
                &mut tx,
                &actor,
                FeedEventKind::ProactiveCard,
                &text,
                &[artifact],
            )
            .await?;
            let event_id = event["id"]
                .as_str()
                .and_then(|v| v.parse::<Uuid>().ok())
                .ok_or_else(ApiError::internal)?;
            audit::append(
                &mut tx,
                AuditEvent {
                    kind: AuditKind::ProactiveCardSent,
                    mode: ActorMode::Proactive,
                    user_id: Some(actor.user_id),
                    organization_id: Some(actor.organization_id),
                    thread_id: Some(feed::feed_thread_id(actor.user_id, actor.organization_id)),
                    payload: json!({
                        "trigger_kind": trigger_kind, "watch_id": id,
                        "revision": reminder.revision, "event_id": event_id,
                    }),
                },
            )
            .await
            .map_err(|_| audit_unavailable())?;
            (Some(event), Some(event_id), None)
        };
    let notice = sqlx::query(
        "INSERT INTO public.desk_watch_notices
         (watch_id,user_id,organization_id,cutoff_at,event_id,suppression_reason)
         VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (watch_id,cutoff_at) DO NOTHING",
    )
    .bind(id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(deadline)
    .bind(event_id)
    .bind(suppression)
    .execute(&mut *tx)
    .await
    .map_err(database)?;
    if notice.rows_affected() != 1 {
        return Ok(None);
    }
    // Waiting on a feed or audit lock can take us past the cutoff. Roll
    // back the entire transaction in that case, including any feed entry.
    let until = if stage == Stage::Early {
        let still_early: bool = sqlx::query_scalar(
            "SELECT clock_timestamp() < $1::timestamptz - interval '45 minutes'",
        )
        .bind(reminder.cutoff_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(database)?;
        if !still_early {
            return Ok(None);
        }
        reminder.cutoff_at - chrono::Duration::minutes(45)
    } else {
        let updated = sqlx::query(
            "UPDATE public.desk_spread_watches SET reminder_sent = true
         WHERE id = $1 AND user_id = $2 AND organization_id = $3
           AND cutoff_at > clock_timestamp()",
        )
        .bind(id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .execute(&mut *tx)
        .await
        .map_err(database)?;
        if updated.rows_affected() != 1 {
            return Ok(None);
        }
        reminder.cutoff_at
    };
    tx.commit().await.map_err(database)?;
    Ok(event.map(|event| (event, until)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_uses_the_ports_offset_at_booking_time() {
        let summer = Reminder {
            revision: 1,
            cutoff_at: "2027-07-08T14:00:00Z".parse().unwrap(),
            vessel: "Aurora".into(),
            port: "Rotterdam".into(),
            timezone: "Europe/Amsterdam".into(),
            heads_up_hours: None,
        };
        let (summary, _) = summer.card(Uuid::new_v4(), None);
        assert!(summary.contains("2027-07-08 16:00 +02:00 (Europe/Amsterdam)"));
    }

    #[test]
    fn reminder_keeps_the_saved_seconds_on_both_sides_of_a_clock_change() {
        for (instant, local) in [
            ("2026-10-25T00:10:43Z", "2026-10-25 02:10:43 +02:00"),
            ("2026-10-25T01:10:43Z", "2026-10-25 02:10:43 +01:00"),
        ] {
            let reminder = Reminder {
                revision: 1,
                cutoff_at: instant.parse().unwrap(),
                vessel: "Aurora".into(),
                port: "Rotterdam".into(),
                timezone: "Europe/Amsterdam".into(),
                heads_up_hours: None,
            };
            for hours in [None, Some(1)] {
                let (summary, _) = reminder.card(Uuid::new_v4(), hours);
                assert!(summary.contains(local), "{summary}");
            }
        }
    }

    #[test]
    fn booking_card_is_a_dated_reference_to_one_revision_without_price_data() {
        let id = Uuid::new_v4();
        let reminder = Reminder {
            revision: 3,
            cutoff_at: "2027-01-08T15:00:00+01:00".parse().unwrap(),
            vessel: "Aurora".into(),
            port: "Rotterdam".into(),
            timezone: "Europe/Amsterdam".into(),
            heads_up_hours: None,
        };
        let (summary, card) = reminder.card(id, None);
        assert!(summary.contains("2027-01-08 15:00 +01:00 (Europe/Amsterdam)"));
        assert_eq!(card.artifact_type(), "booking_reminder");
        let value = serde_json::to_value(&card).unwrap();
        assert_eq!(
            value,
            json!({
                "artifact_type": "booking_reminder",
                "artifact_id": value["artifact_id"],
                "watch_id": id, "revision": 3,
                "cutoff_at": "2027-01-08T14:00:00Z",
                "vessel": "Aurora", "port": "Rotterdam", "timezone": "Europe/Amsterdam"
            })
        );
        assert_eq!(serde_json::from_value::<DeskArtifact>(value).unwrap(), card);
    }
}
