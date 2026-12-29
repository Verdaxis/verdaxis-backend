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

// The public book lookup may finish after its observation has expired.
// In that case it can neither re-arm a delivered alert nor consume a new one.
fn live_book(snapshot: &reference::Snapshot, at: DateTime<Utc>) -> bool {
    snapshot.identity.is_some() && snapshot.valid_until.is_some_and(|until| until > at)
}

fn confirm_book(
    prior: &reference::Snapshot,
    fresh: &reference::Snapshot,
    budget_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
) -> bool {
    // The push deadline is bound to the first snapshot. A later read of
    // the same order must not silently extend it or yesterday's wake budget.
    finished_at.date_naive() == budget_at.date_naive()
        && live_book(prior, finished_at)
        && live_book(fresh, finished_at)
        && fresh.identity == prior.identity
        && fresh.body["state"] == "inside"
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
            if row.latched
                && let Some((_, snapshot)) = book
                && !live_book(snapshot, db_now(conn).await?)
            {
                return Ok(None);
            }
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
                "A full-size offer met your target using your assumed swap bid and costs. Check a fresh exit bid."
            } else {
                "The supplier quote and swap exit bid met your spread target. Recheck both quotes."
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
        confirm_book(prior, &fresh, now, end)
    } else {
        at.date_naive() == now.date_naive() && row.prices(watch, at)["state"] == "inside"
    };
    if !still_inside {
        notice.rollback().await.map_err(database)?;
        return Ok(None);
    }
    notice.commit().await.map_err(database)?;
    row.latched = true;
    row.episode = episode;
    Ok(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(until: DateTime<Utc>) -> reference::Snapshot {
        reference::Snapshot {
            identity: Some((Uuid::nil(), 1)),
            valid_until: Some(until),
            body: json!({"state":"inside"}),
        }
    }

    #[test]
    fn late_book_read_cannot_renew_the_first_alert_deadline() {
        let start = "2027-01-11T01:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let end = start + Duration::seconds(15);
        let prior = snapshot(end);
        let fresh = snapshot(end + Duration::seconds(5));
        assert!(confirm_book(
            &prior,
            &fresh,
            start,
            end - Duration::microseconds(1)
        ));
        assert!(!live_book(&prior, end));
        assert!(!confirm_book(&prior, &fresh, start, end));
        assert!(!confirm_book(&fresh, &prior, start, end));
    }

    #[test]
    fn book_crossing_needs_the_same_offer_and_wake_day_after_recheck() {
        let start = "2027-01-10T23:59:58Z".parse::<DateTime<Utc>>().unwrap();
        let until = start + Duration::seconds(15);
        let prior = snapshot(until);
        let mut fresh = snapshot(until);
        assert!(confirm_book(
            &prior,
            &fresh,
            start,
            start + Duration::seconds(1)
        ));
        assert!(!confirm_book(
            &prior,
            &fresh,
            start,
            start + Duration::seconds(2)
        ));
        fresh.identity = Some((Uuid::nil(), 2));
        assert!(!confirm_book(&prior, &fresh, start, start));
        fresh.identity = prior.identity;
        fresh.body["state"] = json!("outside");
        assert!(!confirm_book(&prior, &fresh, start, start));
        fresh.identity = None;
        assert!(!live_book(&fresh, start));
    }
}
