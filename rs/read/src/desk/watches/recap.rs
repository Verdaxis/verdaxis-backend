//! Price details are read privately only when the buyer opens a reminder.
//! A physical-only recap has no swap history or target. Neither the worker
//! nor the proactive event receives any prices.
use super::spread::physical::{self, OfferStatus};
use super::*;
use crate::desk::artifacts::DeskArtifact;
use axum::response::IntoResponse;

pub(super) const PATH: &str = "/api/desk/watches/{watch_id}/recap";

pub(super) async fn read(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        PATH,
        Gate::ActiveTrader,
        move |tx| {
            Box::pin(async move {
                let actor = buyer(tx)?;
                let watch = load(tx.connection(), actor, id).await?;
                let last = latest(tx.connection(), actor, &watch).await?;
                let value = if let Some(hold) = watch.coverage_hold_id {
                    json!({"watch_id":watch.id, "revision":watch.revision,
                        "coverage_hold_id":hold, "last_check":null})
                } else if watch.terms.physical() {
                    json!({"watch_id":watch.id, "revision":watch.revision,
                        "objective":"physical","last_check":null})
                } else {
                    let hedge = watch.terms.hedge()?;
                    json!({
                        "watch_id":watch.id, "revision":watch.revision,
                        "comparator":hedge.comparator, "target_usd_per_mt":hedge.target_usd_per_mt,
                        "last_check":last
                    })
                };
                Ok((value, watch, actor))
            })
        },
    )
    .await;
    let (mut value, watch, actor) = match result {
        Ok(found) => found,
        Err(response) => return private(response),
    };
    if watch.coverage_hold_id.is_some() {
        return private(respond(Ok(value)));
    }
    // Release the authenticated transaction before requesting a separate,
    // optional read slot. The book is never attached to saved chat events.
    if watch.terms.physical()
        && !crate::desk::tools::port_comparison::eligible(&runtime.app.config.phase2.desk, actor)
    {
        value["physical_offer_status"] = json!(OfferStatus::Unavailable);
    } else if let Some(key) = super::book::market_key(&runtime.app.policy, &watch.terms) {
        let (book, offer) = if watch.terms.physical() {
            (
                None,
                Some(physical::recap(&runtime.app, actor, &watch, key).await),
            )
        } else {
            (super::book::snapshot(&runtime.app, &watch, key).await, None)
        };
        // The buyer can pause or stop from a second device while the independent
        // book read is pending. Recheck even when the market read timed out.
        let revision = watch.revision;
        let prior_coverage = watch.coverage_confirmed_at;
        let current = crate::run_admitted(&runtime.app, move |conn| {
            Box::pin(async move {
                let fresh = load(conn, actor, id).await?;
                check_revision(&fresh, revision)?;
                fresh.require_coverage()?;
                if fresh.coverage_confirmed_at != prior_coverage {
                    return Err(coverage_hold::changed());
                }
                if fresh.status != "active" {
                    return Err(inactive());
                }
                Ok(())
            })
        })
        .await;
        if let Err(error) = current {
            return private(error.into_response());
        }
        if let Some(book) = book {
            value["physical_book"] = book;
        }
        if let Some(result) = offer {
            match result {
                Ok((end, price)) if Utc::now() < end => value["physical_offer"] = price,
                Ok(_) => value["physical_offer_status"] = json!(OfferStatus::Unavailable),
                Err(status) => value["physical_offer_status"] = json!(status),
            }
        }
    } else if watch.terms.physical() {
        value["physical_offer_status"] =
            json!(physical::missing_market(&watch.terms.delivery_window));
    }
    if watch.terms.cutoff_at <= Utc::now() {
        return private(inactive().into_response());
    }
    private(respond(Ok(value)))
}

// Scope by owner, organization, revision and actual assistant tool provenance.
// The transient history window is never an authority boundary: forwarded
// text anywhere up to this *question* taints it, even on a later typed turn.
// Bound candidate expansion before selecting cards, then verify the arithmetic
// in Rust. Content, tool prose and nested previous_check fields aren't evidence.
pub(super) async fn latest(
    conn: &mut PgConnection,
    actor: DeskActor,
    watch: &Watch,
) -> Result<Option<Value>, ApiError> {
    if watch.status != "active" || watch.terms.cutoff_at <= Utc::now() {
        return Err(inactive());
    }
    watch.terms.validate(Utc::now())?;
    if watch.terms.physical() || watch.coverage_hold_id.is_some() {
        return Ok(None);
    }
    let selector = json!({"artifact_type":"voyage_quote", "watch":{"watch_id":watch.id,"revision":watch.revision}});
    let rows: Vec<(DateTime<Utc>, Value, String)> = sqlx::query_as(
        r#"WITH candidates AS MATERIALIZED (
            SELECT e.id, e.seq, e.created_at, e.artifacts, coalesce(u.content->>'text','') AS question
              FROM public.desk_events e
              JOIN public.desk_events u
                ON u.id = CASE WHEN pg_input_is_valid(e.content->>'reply_to', 'uuid')
                               THEN (e.content->>'reply_to')::uuid END
               AND u.user_id=e.user_id AND u.organization_id=e.organization_id
               AND u.thread_id=e.thread_id AND u.seq < e.seq AND u.mode=e.mode
              JOIN public.desk_turn_attempts a
                ON a.user_event_id=u.id AND a.thread_id=e.thread_id AND a.status='completed'
               AND a.user_id=e.user_id AND a.organization_id=e.organization_id
             WHERE e.user_id=$1 AND e.organization_id=$2 AND e.kind='assistant_turn'
               AND ((e.mode='type' AND u.kind='user_text') OR (e.mode='dictate' AND u.kind='user_voice'))
               AND e.created_at BETWEEN (
                   SELECT greatest(w.created_at,w.coverage_confirmed_at) FROM public.desk_spread_watches w
                    WHERE w.id=$4 AND w.user_id=$1 AND w.organization_id=$2
                      AND w.revision=$5 AND w.status='active'
               ) AND statement_timestamp()
               AND e.content->'tool_calls' @> '["check_voyage"]'::jsonb
               AND e.artifacts @> jsonb_build_array($3::jsonb)
               AND NOT EXISTS (
                   SELECT 1 FROM public.desk_events t
                    WHERE t.thread_id=u.thread_id AND t.seq <= u.seq
                      AND (t.kind='user_forwarded' OR coalesce(t.content->>'attached_untrusted_text','') <> '')
               )
             ORDER BY e.created_at DESC, e.seq DESC, e.id DESC LIMIT 16
        )
        SELECT e.created_at, c.card, e.question FROM candidates e
         CROSS JOIN LATERAL jsonb_array_elements(e.artifacts) WITH ORDINALITY AS c(card, ordinal)
         WHERE c.card @> $3::jsonb
         ORDER BY e.created_at DESC, e.seq DESC, e.id DESC, c.ordinal DESC LIMIT 16"#,
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(selector)
    .bind(watch.id)
    .bind(watch.revision)
    .fetch_all(conn)
    .await
    .map_err(|_| ApiError::database())?;
    if watch.terms.cutoff_at <= Utc::now() {
        return Err(inactive());
    }
    Ok(rows
        .into_iter()
        .find_map(|(at, card, question)| historical(watch, at, card, &question)))
}

fn historical(watch: &Watch, at: DateTime<Utc>, card: Value, question: &str) -> Option<Value> {
    let DeskArtifact::VoyageQuote {
        watch: saved,
        quote,
        result,
        ..
    } = serde_json::from_value(card).ok()?
    else {
        return None;
    };
    // A reminder may have fired since the check. Compare immutable terms only.
    let terms = json!(watch.terms);
    if saved["watch_id"] != json!(watch.id)
        || saved["revision"] != watch.revision
        || saved["status"] != "active"
        || saved.get("heads_up_hours") != terms.get("heads_up_hours")
        || !terms
            .as_object()?
            .iter()
            .all(|(key, value)| saved.get(key) == Some(value))
    {
        return None;
    }
    let input: review::ReviewRequest = serde_json::from_value(quote).ok()?;
    input.verify(watch, question, &[]).ok()?;
    let expected = json!(reviewed(watch, &input, at).ok()?);
    if expected != result {
        return None;
    }
    Some(json!({
        "checked_at":at, "spread_usd_per_mt":expected["spread_usd_per_mt"],
        "required_bid_usd_per_mt":expected["required_bid_usd_per_mt"], "target_met":expected["target_met"]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recap_rebuilds_the_strict_boundary_and_ignores_embedded_history() {
        let mut watch = super::super::tests::watch();
        let at = watch.terms.cutoff_at - Duration::hours(2);
        let input = json!({
            "expected_revision":watch.revision, "physical_ask_usd_per_mt":"2060",
            "delivery_usd_per_mt":"20","other_costs_usd_per_mt":"0.000001","exit_bid_usd_per_mt":"2045.000001"
        });
        let request = serde_json::from_value(input.clone()).unwrap();
        let card = json!({
            "artifact_type":"voyage_quote", "artifact_id":Uuid::new_v4(),
            "watch":watch, "quote":input, "result":reviewed(&watch,&request,at).unwrap(),
            "previous_check":{"spread_usd_per_mt":"-99999"}
        });
        let question = "Physical 2060, delivery 20, other costs 0.000001, swap bid 2045.000001";
        assert!(historical(&watch, at, card.clone(), "Check again").is_none());
        for correction in [
            "Only 200 MT left.",
            "I partly unwound my swap.",
            "For Vega, not Aurora.",
        ] {
            assert!(
                historical(
                    &watch,
                    at,
                    card.clone(),
                    &format!("{correction} {question}")
                )
                .is_none()
            );
        }
        watch.reminded_at = Some(at + Duration::minutes(90));
        assert_eq!(
            historical(&watch, at, card.clone(), question),
            Some(json!({
                "checked_at":at, "spread_usd_per_mt":"35", "required_bid_usd_per_mt":"2045.000001",
                "target_met":false
            }))
        );
        assert!(historical(&watch, watch.terms.cutoff_at, card.clone(), question).is_none());
        watch.terms.hedge_mut().comparator = Comparator::Lte;
        assert!(historical(&watch, at, card, question).is_none());
    }
}
