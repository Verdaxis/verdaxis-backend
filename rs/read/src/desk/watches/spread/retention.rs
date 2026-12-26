//! Bounded expiry of quote payloads, independent of which feeds this
//! particular replica serves. A rolling restart must not revoke a different
//! replica's new subscriptions just because its switches differ.
use super::*;
use sqlx::Connection;

fn expires(quote: &Value) -> Option<DateTime<Utc>> {
    if quote["status"] != "firm" {
        return None;
    }
    // Only validated firm quotes are stored. Never retain an unreadable one.
    let at = math::instant(&quote["observed_at"]);
    let end = math::instant(&quote["valid_until"]);
    Some(match (at, end) {
        (Ok(at), Ok(end)) => end.min(at + math::AGE),
        _ => DateTime::<Utc>::UNIX_EPOCH,
    })
}

pub(super) fn deadline(row: &Monitor, cutoff: DateTime<Utc>) -> DateTime<Utc> {
    [
        row.reference_until,
        row.swap_quote.as_ref().and_then(expires),
        row.supply_quote.as_ref().and_then(expires),
    ]
    .into_iter()
    .flatten()
    .fold(cutoff, std::cmp::min)
}

#[derive(sqlx::FromRow)]
struct Due {
    #[sqlx(flatten)]
    monitor: Monitor,
    cutoff_at: DateTime<Utc>,
    sweep_time: DateTime<Utc>,
    invalid_owner_or_watch: bool,
}

impl Due {
    fn cleanup(mut self) -> Value {
        let now = self.sweep_time;
        let row = &mut self.monitor;
        let disable = self.invalid_owner_or_watch
            || self.cutoff_at <= now
            || row.reference_until.is_some_and(|end| end <= now);
        // Discard expired legs before scheduling the next wake. Only flags
        // go back to SQL, never a second copy of the live leg's private data.
        let clear = |leg: &mut Option<Value>| {
            leg.take_if(|q| expires(q).is_some_and(|end| end <= now))
                .is_some()
        };
        let swap = clear(&mut row.swap_quote);
        let supply = clear(&mut row.supply_quote);
        json!({
            "subscription_id": row.subscription_id, "disable": disable,
            "clear_swap": swap, "clear_supply": supply,
            "purge_at": deadline(row, self.cutoff_at)
        })
    }
}

pub(in crate::desk) async fn sweep(app: &AppState) -> Result<u64, ApiError> {
    crate::run_admitted(app, |conn| {
        Box::pin(async move {
            let mut tx = conn
                .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
                .await
                .map_err(database)?;
            // Take only monitor locks, in deadline order. Never wait on an
            // in-flight replacement, crossing, opt-out or another sweeper.
            let due: Vec<Due> = sqlx::query_as(
                "WITH due AS MATERIALIZED (
                    SELECT * FROM public.desk_spread_monitors
                     WHERE enabled AND purge_at <= now()
                     ORDER BY purge_at, watch_id LIMIT 100 FOR UPDATE SKIP LOCKED
                 )
                 SELECT d.*, w.cutoff_at, now() AS sweep_time,
                        (w.status <> 'active' OR w.revision <> d.watch_revision
                         OR u.id IS NULL) AS invalid_owner_or_watch
                   FROM due d
                   JOIN public.desk_spread_watches w ON w.id=d.watch_id
                    AND w.user_id=d.user_id AND w.organization_id=d.organization_id
                   LEFT JOIN public.users u ON u.id=d.user_id AND u.organization_id=d.organization_id
                    AND u.role::text='BUYER' AND u.status::text='APPROVED'
                    AND u.offboarded_at IS NULL AND NOT u.must_change_password",
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(database)?;
            let mut changed = 0;
            if !due.is_empty() {
                let plan = Value::Array(due.into_iter().map(Due::cleanup).collect());
                // A tombstone preserves the observed-at fence used by
                // replacement(). Expiry does not reset sequence, re-arm an
                // episode or invalidate a buyer's pending consent review.
                changed = sqlx::query(
                    "UPDATE public.desk_spread_monitors m SET
                        enabled=NOT p.disable,
                        version=m.version + CASE WHEN p.disable THEN 1 ELSE 0 END,
                        reference_terms=CASE WHEN NOT p.disable THEN m.reference_terms END,
                        reference_until=CASE WHEN NOT p.disable THEN m.reference_until END,
                        latched=m.latched AND NOT p.disable,
                        swap_quote=CASE WHEN p.disable THEN NULL WHEN p.clear_swap THEN
                            jsonb_build_object('invalid','stale','observed_at',m.swap_quote->'observed_at')
                            ELSE m.swap_quote END,
                        supply_quote=CASE WHEN p.disable THEN NULL WHEN p.clear_supply THEN
                            jsonb_build_object('invalid','stale','observed_at',m.supply_quote->'observed_at')
                            ELSE m.supply_quote END,
                        purge_at=p.purge_at, updated_at=clock_timestamp()
                     FROM jsonb_to_recordset($1) AS p(subscription_id uuid, disable boolean,
                          clear_swap boolean, clear_supply boolean, purge_at timestamptz)
                     WHERE m.subscription_id=p.subscription_id AND m.enabled",
                )
                .bind(plan)
                .execute(&mut *tx)
                .await
                .map_err(database)?
                .rows_affected();
            }
            tx.commit().await.map_err(database)?;
            Ok(changed)
        })
    })
    .await
}
