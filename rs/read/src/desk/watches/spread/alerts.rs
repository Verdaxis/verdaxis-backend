//! Evaluation runs inside the connector's transaction, with the subscription
//! locked. A waiting pair neither fires nor re-arms the existing episode.
use super::*;
use crate::desk::{
    audit::{ActorMode, AuditEvent},
    feed::{self, FeedEventKind},
    proactive::{
        booking::reserve_for_closing,
        reactor::{WakeBudget, wake_budget},
    },
};
use sqlx::Connection;

pub(super) enum Prices<'a> {
    Firm(&'a Value),
    Book(&'a AppState, &'a reference::Snapshot),
}

pub(super) async fn evaluate(
    conn: &mut PgConnection,
    actor: DeskActor,
    watch: &Watch,
    row: &mut Monitor,
    now: DateTime<Utc>,
    prices: Prices<'_>,
) -> Result<Option<Value>, ApiError> {
    watch.require_coverage()?;
    let (current, book) = match prices {
        Prices::Firm(value) => (value, None),
        Prices::Book(app, snapshot) => (&snapshot.body, Some((app, snapshot))),
    };
    match current["state"].as_str() {
        Some("outside") => {
            row.latched = false;
            return Ok(None);
        }
        Some("inside") if !row.latched => {}
        _ => return Ok(None),
    }
    // No lock on the global audit chain or daily allowance for ordinary
    // quotes. Only a new crossing reaches this branch.
    let suppressed = match wake_budget(conn, actor, now).await? {
        WakeBudget::Paused => {
            return Err(refusal(
                StatusCode::LOCKED,
                "DESK_PAUSED",
                "The desk is paused.",
            ));
        }
        WakeBudget::Capped => true,
        WakeBudget::Available { remaining } => {
            reserve_for_closing(conn, actor, now, remaining).await?
        }
    };
    // A feed or audit lock can outlive a quote. A savepoint lets us drop
    // the alert while retaining the newer source sequence and price.
    let mut notice = conn.begin().await.map_err(database)?;
    let episode = row.episode.checked_add(1).ok_or_else(ApiError::internal)?;
    let (event, event_id, reason) = if suppressed {
        (None, None, Some("daily_cap"))
    } else {
        let event = feed::append_feed_event(
            &mut notice,
            &actor,
            FeedEventKind::ProactiveCard,
            if book.is_some() {
                "A Verdaxis offer fit your assumptions. Check a fresh swap bid."
            } else {
                "Your spread reached its target."
            },
            &[artifact(
                watch,
                if book.is_some() {
                    "book_crossing"
                } else {
                    "crossing"
                },
            )],
        )
        .await?;
        let id = event["id"]
            .as_str()
            .and_then(|s| s.parse::<Uuid>().ok())
            .ok_or_else(ApiError::internal)?;
        append_audit(&mut notice,AuditEvent{
            kind:AuditKind::ProactiveCardSent,
            mode:ActorMode::Proactive,user_id:Some(actor.user_id),organization_id:Some(actor.organization_id),
            thread_id:Some(feed::feed_thread_id(actor.user_id,actor.organization_id)),
            payload:json!({"trigger_kind":"spread_crossing","mode":row.mode,"watch_id":watch.id,
                "revision":watch.revision,"episode":episode,"event_id":id}),
        }).await?;
        (Some(event), Some(id), None)
    };
    sqlx::query(
        "INSERT INTO public.desk_spread_crossings
          (watch_id,user_id,organization_id,watch_revision,subscription_id,episode,swap_seq,supply_seq,event_id,suppression_reason,mode)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)"
    ).bind(watch.id).bind(actor.user_id).bind(actor.organization_id).bind(watch.revision)
     .bind(row.subscription_id).bind(episode).bind(row.swap_seq).bind(row.supply_seq).bind(event_id)
     .bind(reason).bind(&row.mode).execute(&mut *notice).await.map_err(database)?;
    sqlx::query(
        "UPDATE public.desk_spread_monitors
            SET last_event_at=CASE WHEN $2 THEN last_event_at ELSE clock_timestamp() END,
                last_suppressed_at=CASE WHEN $2 THEN clock_timestamp() ELSE last_suppressed_at END
          WHERE subscription_id=$1",
    )
    .bind(row.subscription_id)
    .bind(suppressed)
    .execute(&mut *notice)
    .await
    .map_err(database)?;
    let at = db_now(&mut notice).await?;
    let still_inside = if let Some((app, prior)) = book {
        let fresh = reference::snapshot(&mut notice, app, actor, watch, row, at).await?;
        let end = db_now(&mut notice).await?;
        fresh.identity == prior.identity
            && fresh.body["state"] == "inside"
            && fresh.valid_until.is_some_and(|until| until > end)
    } else {
        row.prices(watch, at)["state"] == "inside"
    };
    if !still_inside || at.date_naive() != now.date_naive() {
        notice.rollback().await.map_err(database)?;
        return Ok(None);
    }
    notice.commit().await.map_err(database)?;
    row.latched = true;
    row.episode = episode;
    Ok(event)
}
