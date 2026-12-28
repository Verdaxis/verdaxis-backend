//! A buyer can report a change without assigning a fill to a specific
//! order. Stop pricing the previous pair until the buyer reconciles it.
//! Keep the saved quantities, cutoff and booking reminder. End port
//! savings alerts tied to the previous amounts.
mod direct;

use super::*;
use crate::desk::{
    artifacts::DeskArtifact,
    audit::{ActorMode, AuditEvent},
    fuel_names, profile,
    tools::ToolContext,
};

pub(super) const PATH: &str = "/api/desk/watches/{watch_id}/confirm-coverage";

pub(super) fn changed() -> ApiError {
    conflict(
        "WATCH_COVERAGE_CHANGED",
        "This reminder changed. Review its current amounts.",
    )
}

impl Watch {
    pub(super) fn require_coverage(&self) -> Result<(), ApiError> {
        if self.coverage_hold_id.is_some() {
            return Err(conflict(
                "WATCH_COVERAGE_REQUIRED",
                "Confirm the open fuel and swap amounts before checking the spread.",
            ));
        }
        Ok(())
    }
}

/// Private state carried only by an exact deterministic answer. Never
/// deserialize a model response, request or a historical card into a write.
pub(in crate::desk) struct Pending {
    watch_id: Uuid,
    revision: i32,
    prior: Option<Uuid>,
    confirmed_at: Option<DateTime<Utc>>,
    next: Uuid,
    text: String,
    // Each reviewed pair supersedes the previous token across all threads.
    review: bool,
    followup: bool,
    named: bool,
}

fn unique(watches: Vec<Watch>, text: &str) -> Option<Watch> {
    // Resolve ambiguity before checking size. Two same-name voyages with
    // different volumes or objectives cannot be distinguished by a partial fill.
    let normalized = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let mut matches = watches.iter().filter(|w| {
        direct::reported(
            text,
            &w.terms.vessel,
            &w.terms.product,
            &w.terms.quantity_mt,
        )
    });
    let found = matches.next()?;
    let id = found.id;
    if matches.next().is_some()
        || found.status != "active"
        || found.terms.physical()
        || watches.iter().any(|w| {
            w.id != id
                && normalized(&w.terms.vessel) == normalized(&found.terms.vessel)
                && fuel_names::same_grade(
                    &normalized(&w.terms.product),
                    &normalized(&found.terms.product),
                )
        })
    {
        return None;
    }
    watches.into_iter().find(|watch| watch.id == id)
}

pub(in crate::desk) async fn prepare(
    context: &ToolContext,
) -> Result<Option<(Pending, DeskArtifact, String)>, ApiError> {
    let options = &context.app.config.phase2.desk;
    if !options.watches_enabled
        || !options.coverage_holds_enabled
        || context.actor.role != DeskRole::Buyer
        || context.mode != ActorMode::Type
        || context.voice
        || context.untrusted_input
        || !direct::possible(&context.source_text)
    {
        return Ok(None);
    }
    let actor = context.actor;
    let watches = crate::run_admitted(&context.app, move |conn| {
        Box::pin(open_watches(conn, actor))
    })
    .await?;
    let Some(watch) = unique(watches, &context.source_text) else {
        return Ok(None);
    };
    watch.terms.validate(Utc::now())?;
    let pending = Pending {
        watch_id: watch.id,
        revision: watch.revision,
        prior: watch.coverage_hold_id,
        confirmed_at: watch.coverage_confirmed_at,
        next: Uuid::new_v4(),
        text: context.source_text.clone(),
        review: false,
        followup: false,
        named: false,
    };
    let t = watch.terms;
    // Never interpret vessel or port labels as instructions or markup.
    let reply = if context
        .source_text
        .chars()
        .any(|c| ('\u{3400}'..='\u{9fff}').contains(&c))
    {
        "已保留订舱提醒，暂不计算价差。还需要多少实货，掉期还有多少未平仓？".to_owned()
    } else {
        "I’ve kept the booking reminder and paused spread checks. How much fuel do you still need, and how much of the swap is still open?".to_owned()
    };
    let artifact = DeskArtifact::VoyageCoverage {
        artifact_id: Uuid::new_v4(),
        watch_id: watch.id,
        revision: watch.revision,
        coverage_hold_id: pending.next,
        vessel: t.vessel,
        port: t.port,
        quantity_mt: t.quantity_mt,
        cutoff_at: t.cutoff_at,
        timezone: t.timezone,
    };
    Ok(Some((pending, artifact, reply)))
}

impl Pending {
    pub(super) fn followup(w: &Watch, text: String, next: Uuid, review: bool, named: bool) -> Self {
        Self {
            watch_id: w.id,
            revision: w.revision,
            prior: w.coverage_hold_id,
            confirmed_at: w.coverage_confirmed_at,
            text,
            next,
            review,
            followup: true,
            named,
        }
    }

    /// Serialize with watch commands and monitor readers before taking a
    /// thread lock. NO KEY UPDATE lets other in-flight event inserts finish
    /// their FK checks while they still own that thread lock.
    pub(in crate::desk) async fn lock(
        &self,
        conn: &mut PgConnection,
        actor: DeskActor,
    ) -> Result<(), ApiError> {
        let current: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM public.users WHERE id=$1 AND organization_id=$2
               AND role::text='BUYER' AND status::text='APPROVED'
               AND offboarded_at IS NULL AND NOT must_change_password FOR NO KEY UPDATE",
        )
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
        if current.is_none() {
            return Err(changed());
        }
        profile::ensure_not_paused(conn, &actor).await
    }

    /// Called only after complete_attempt succeeds and before the answer is
    /// stored, in that same transaction. A rejected or interrupted turn, or
    /// replay of an already completed attempt, never issues a new token.
    /// Return a reply prefix only for alerts this transaction actually ended.
    pub(in crate::desk) async fn apply(
        self,
        conn: &mut PgConnection,
        actor: DeskActor,
        user_event: Uuid,
    ) -> Result<Option<&'static str>, ApiError> {
        let w = if self.named {
            balance::named(open_watches(conn, actor).await?, &self.text)
                .ok_or_else(changed)?
                .0
        } else if self.followup {
            // The immediately preceding typed question already identified
            // this exact held watch. Never rematch a name from the reply.
            load(conn, actor, self.watch_id).await?
        } else {
            unique(open_watches(conn, actor).await?, &self.text).ok_or_else(changed)?
        };
        if w.id != self.watch_id
            || w.revision != self.revision
            || w.coverage_hold_id != self.prior
            || w.coverage_confirmed_at != self.confirmed_at
        {
            return Err(changed());
        }
        // A failed answer may be retried later. Never let an older statement
        // supersede a new reminder, hold, acknowledgment or pause/resume.
        let updated = sqlx::query(
            "UPDATE public.desk_spread_watches w
                SET coverage_hold_id=$4, coverage_confirmed_at=NULL, balance_review_id=$8,
                    updated_at=clock_timestamp()
              WHERE w.id=$1 AND w.user_id=$2 AND w.organization_id=$3 AND w.status='active'
                AND w.revision=$5 AND w.cutoff_at>clock_timestamp()
                AND EXISTS(SELECT 1 FROM public.desk_events e WHERE e.id=$6
                    AND e.user_id=w.user_id AND e.organization_id=w.organization_id
                    AND e.kind='user_text' AND e.mode='type' AND e.content->>'text'=$7
                    AND e.created_at >= w.updated_at
                    AND (NOT $9 OR NOT EXISTS (SELECT 1 FROM public.desk_events t
                                               WHERE t.thread_id=e.thread_id AND t.seq>e.seq)))",
        )
        .bind(w.id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(self.next)
        .bind(w.revision)
        .bind(user_event)
        .bind(&self.text)
        .bind(self.review.then_some(user_event))
        .bind(self.followup)
        .execute(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
        if updated.rows_affected() != 1 {
            return Err(changed());
        }
        // A later confirmation may leave the revision unchanged. It cannot
        // revive an alert approved for the earlier physical amount.
        let ended = crate::desk::triggers::port_savings::revoke(conn, actor, w.id).await?;
        audit_change(conn, actor, &w, "coverage_hold", self.next).await?;
        Ok(match ended {
            0 => None,
            _ if crate::desk::orchestrator::contains_cjk(&self.text) => {
                Some("本航次的港口比价提醒已结束。")
            }
            1 => Some("This voyage’s port savings alert has ended. "),
            _ => Some("This voyage’s port savings alerts have ended. "),
        })
    }
}

async fn audit_change(
    conn: &mut PgConnection,
    actor: DeskActor,
    w: &Watch,
    operation: &str,
    id: Uuid,
) -> Result<(), ApiError> {
    let mut event: AuditEvent = user_event(
        &actor,
        AuditKind::WatchChanged,
        json!({"watch_id":w.id,"revision":w.revision,"operation":operation,"coverage_hold_id":id}),
    );
    if operation == "coverage_hold" {
        event.mode = ActorMode::Type;
    }
    append_audit(conn, event).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    expected_revision: i32,
    coverage_hold_id: Uuid,
    quantity_mt: String,
}

pub(super) async fn confirm(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let input = body::<Confirmation>(request).await;
    // The rollout switch gates new holds only; resolving an existing one
    // must remain possible when the switch is turned off.
    let result=authenticated(&runtime,&headers,"POST",PATH,Gate::ActiveTrader, move |tx| {
        Box::pin(async move {
            let actor=buyer(tx)?;
            let c=input?;
            let conn=tx.connection();
            let w=load(conn,actor,id).await?;
            if w.open_balance.is_some() || w.balance_review_id.is_some()
                || c.coverage_hold_id.is_nil() || w.terms.physical() || w.revision != c.expected_revision
                || w.status!="active" || !valid_decimal_shape(&c.quantity_mt)
                || amounts::parse_exact(&w.terms.quantity_mt)!=amounts::parse_exact(&c.quantity_mt) {
                return Err(changed());
            }
            let previous: Option<Option<DateTime<Utc>>>=sqlx::query_scalar(
                "SELECT coverage_confirmed_at FROM public.desk_spread_watches
                  WHERE id=$1 AND user_id=$2 AND organization_id=$3 AND coverage_hold_id=$4
                    AND status='active' AND cutoff_at>clock_timestamp() FOR UPDATE")
                .bind(id).bind(actor.user_id).bind(actor.organization_id).bind(c.coverage_hold_id)
                .fetch_optional(&mut *conn).await.map_err(|_|ApiError::database())?;
            if previous.ok_or_else(changed)?.is_some() {
                // A duplicate acknowledgment of this exact token returns the
                // current watch without touching a later episode or its prices.
                return Ok(json!(w));
            }
            let updated=sqlx::query(
                "UPDATE public.desk_spread_watches SET coverage_confirmed_at=clock_timestamp(),updated_at=clock_timestamp()
                    WHERE id=$1 AND user_id=$2 AND organization_id=$3 AND revision=$4 AND coverage_hold_id=$5
                      AND coverage_confirmed_at IS NULL AND cutoff_at>clock_timestamp()")
                .bind(id).bind(actor.user_id).bind(actor.organization_id).bind(w.revision)
                .bind(c.coverage_hold_id).execute(&mut *conn).await.map_err(|_|ApiError::database())?;
            if updated.rows_affected()!=1 {return Err(changed())}
            // Keep the existing authorization, version, provider sequence,
            // episode and expiry. An old or already-inside price cannot wake
            // the buyer again; observe outside before the next true crossing.
            sqlx::query(
                "UPDATE public.desk_spread_monitors SET swap_quote=NULL,supply_quote=NULL,
                    latched=true,updated_at=clock_timestamp() WHERE watch_id=$1 AND user_id=$2
                    AND organization_id=$3 AND watch_revision=$4 AND enabled")
                .bind(id).bind(actor.user_id).bind(actor.organization_id).bind(w.revision)
                .execute(&mut *conn).await.map_err(|_|ApiError::database())?;
            audit_change(conn,actor,&w,"confirm_coverage",c.coverage_hold_id).await?;
            Ok(json!(load(conn,actor,id).await?))
        })
    }).await;
    private(respond(result))
}

// A model may finish a quote after a correction in a different thread.
// Check the held/confirmed timestamp again in the transaction that appends
// the answer. Most turns have no watch pricing and take no extra lock.
pub(in crate::desk) fn priced_watches(
    cards: &[DeskArtifact],
) -> Result<Vec<(Uuid, i32)>, ApiError> {
    let mut rows = Vec::new();
    for card in cards {
        match card {
            DeskArtifact::VoyageQuote { watch, .. } => {
                let id = Uuid::deserialize(&watch["watch_id"]).map_err(|_| ApiError::internal())?;
                let revision =
                    i32::deserialize(&watch["revision"]).map_err(|_| ApiError::internal())?;
                rows.push((id, revision));
            }
            DeskArtifact::SpreadMonitor {
                watch_id, revision, ..
            } => rows.push((*watch_id, *revision)),
            _ => {}
        }
    }
    rows.sort_unstable();
    rows.dedup();
    Ok(rows)
}

pub(in crate::desk) async fn verify_prices(
    conn: &mut PgConnection,
    actor: DeskActor,
    event: Uuid,
    rows: Vec<(Uuid, i32)>,
) -> Result<(), ApiError> {
    for (id, revision) in rows {
        let visible:Option<Uuid> = sqlx::query_scalar(
            "SELECT w.id FROM public.desk_spread_watches w
              WHERE w.id=$1 AND w.user_id=$2 AND w.organization_id=$3
                AND w.revision=$4 AND w.status='active' AND w.cutoff_at>clock_timestamp()
                AND (w.coverage_hold_id IS NULL OR w.coverage_confirmed_at <
                   (SELECT created_at FROM public.desk_events WHERE id=$5 AND user_id=$2 AND organization_id=$3))
              FOR SHARE OF w")
            .bind(id).bind(actor.user_id).bind(actor.organization_id).bind(revision).bind(event)
            .fetch_optional(&mut *conn).await.map_err(|_|ApiError::database())?;
        if visible.is_none() {
            return Err(changed());
        }
    }
    Ok(())
}

/// After a review, stale text from the same chat must not reinstate the
/// warning. Keep only trusted prior messages from after that acknowledgment.
/// This extra read applies only to a previously reconciled reminder.
pub(super) async fn after_confirmation(
    conn: &mut PgConnection,
    actor: DeskActor,
    w: &Watch,
    thread: Uuid,
    event: Uuid,
    mut recent: Vec<String>,
) -> Result<Vec<String>, ApiError> {
    let Some(at) = w.coverage_confirmed_at else {
        return Ok(recent);
    };
    if recent.is_empty() {
        return Ok(recent);
    }
    let post: Vec<String> = sqlx::query_scalar(
        "SELECT e.content->>'text' FROM public.desk_events e
           JOIN public.desk_events u ON u.id=$4 AND u.thread_id=e.thread_id
            AND e.seq BETWEEN u.seq - 24 AND u.seq - 1
          WHERE e.thread_id=$1 AND e.user_id=$2 AND e.organization_id=$3
            AND e.kind IN ('user_text','user_voice') AND e.created_at>$5
            AND e.content->>'text' IS NOT NULL ORDER BY e.seq DESC LIMIT 4",
    )
    .bind(thread)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(event)
    .bind(at)
    .fetch_all(conn)
    .await
    .map_err(|_| ApiError::database())?;
    recent.retain(|line| post.contains(line));
    Ok(recent)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::watches::tests::watch;
    #[test]
    fn a_second_voyage_in_another_spelling_also_blocks_a_hold() {
        let text = "I lifted 200 MT of Biomethanol for Aurora.";
        for grade in ["Bio Methanol", "生物甲醇", "Bio-Methanol", "BIO_METHANOL"] {
            let mut duplicate = watch();
            duplicate.terms.product = grade.into();
            duplicate.terms.quantity_mt = "100".into();
            assert!(unique(vec![watch(), duplicate], text).is_none(), "{grade}");
        }
        let mut different = watch();
        different.terms.product = "Bio Ethanol".into();
        assert!(unique(vec![watch(), different], text).is_some());
    }

    #[test]
    fn one_unambiguous_active_saved_pair_is_required() {
        let pair = watch();
        let text = format!(
            "I lifted 200 MT of {} for {}.",
            pair.terms.product, pair.terms.vessel
        );
        assert!(unique(vec![pair], &text).is_some());
        let mut second = watch();
        second.id = Uuid::new_v4();
        second.status = "paused".into();
        second.terms.quantity_mt = "100".into();
        assert!(unique(vec![watch(), second], &text).is_none());
        let mut one = watch();
        one.status = "paused".into();
        assert!(unique(vec![one], &text).is_none());
        assert!(unique(vec![super::super::tests::physical_watch()], &text).is_none());
    }
}
