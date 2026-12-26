//! A buyer can put a shorter life on an assumed exit bid. Only a deadline
//! travels across turns. Prices still have to come from this message or
//! from the currently approved watch.
use super::*;

pub(super) fn expired() -> ApiError {
    conflict(
        "MONITOR_VERSION_CONFLICT",
        "That bid expired or changed. Check the watch and send a fresh bid.",
    )
}

pub(super) enum Prior {
    None,
    // A price reply can inherit a limit from an earlier blank invitation.
    FindInvitation,
    // The orchestrator already verified the immediately preceding review.
    Adjacent(DateTime<Utc>),
}

// Start at receipt of the buyer message. A slow model, a replay and time
// spent reviewing all use up the same window. If the buyer asked to watch
// for five minutes and then supplied the prices, keep the earlier deadline.
pub(super) async fn review_limit(
    conn: &mut PgConnection,
    actor: DeskActor,
    event: Uuid,
    watch: &Watch,
    version: i32,
    life: Option<Duration>,
    prior: Prior,
) -> Result<Option<DateTime<Utc>>, ApiError> {
    if life.is_none() && matches!(prior, Prior::None) {
        return Ok(None);
    }
    let (sent, previous): (DateTime<Utc>, Option<Value>) = sqlx::query_as(
        "SELECT u.created_at, CASE WHEN $4 THEN (
           SELECT CASE WHEN p.kind='assistant_turn' AND p.artifacts->1 IS NULL
                       THEN p.artifacts->0 END FROM public.desk_events p
            WHERE p.thread_id=u.thread_id AND p.user_id=u.user_id
              AND p.organization_id=u.organization_id AND p.seq<u.seq
              AND p.kind IN ('assistant_turn','user_text','user_voice','user_forwarded')
            ORDER BY p.seq DESC LIMIT 1
         ) END
         FROM public.desk_events u WHERE u.id=$1 AND u.user_id=$2 AND u.organization_id=$3
           AND u.kind IN ('user_text','user_voice')",
    )
    .bind(event)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(matches!(prior, Prior::FindInvitation))
    .fetch_one(conn)
    .await
    .map_err(database)?;
    let pending = previous.as_ref().filter(|card| {
        card["artifact_type"] == "spread_monitor"
            && card["kind"] == "review"
            && card["watch_id"] == watch.id.to_string()
            && card["revision"] == watch.revision
            && card["expected_version"] == version
            && card["expected_enabled"] == false
            && card["reference"].is_null()
            && !card["review_until"].is_null()
    });
    // Once a blank prompt expires, the buyer is asked to supply a new bid
    // and all charges. A reply sent before expiry still has the old limit,
    // even if processing it took the rest of that window.
    let inherited = match prior {
        Prior::Adjacent(end) => Some(end),
        _ => pending
            .map(|card| serde_json::from_value::<DateTime<Utc>>(card["review_until"].clone()))
            .transpose()
            .map_err(|_| expired())?,
    }
    .filter(|&end| end > sent);
    Ok(life
        .map(|duration| sent + duration)
        .into_iter()
        .chain(inherited)
        .min()
        .map(|end| end.min(watch.terms.cutoff_at)))
}

// Use the server's immutable assistant artifact, never a duration or price
// supplied by the client in place of the review the buyer actually saw.
pub(super) async fn approved_limit(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    request: &Consent,
    review: Uuid,
) -> Result<DateTime<Utc>, ApiError> {
    let selector = json!({
        "artifact_type":"spread_monitor", "kind":"review", "artifact_id":review,
        "watch_id":id, "revision":request.expected_revision,
        "expected_version":request.expected_version, "expected_enabled":request.expected_enabled,
        "reference":request.reference
    });
    let until: Option<String> = sqlx::query_scalar(
        "SELECT card->>'review_until' FROM public.desk_events e
           CROSS JOIN LATERAL jsonb_array_elements(e.artifacts) card
          WHERE e.user_id=$1 AND e.organization_id=$2 AND e.kind='assistant_turn'
            AND e.created_at > statement_timestamp() - interval '15 minutes'
            AND e.artifacts @> jsonb_build_array($3::jsonb)
            AND card @> $3 AND card->>'review_until' IS NOT NULL
          LIMIT 1",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(selector)
    .fetch_optional(conn)
    .await
    .map_err(database)?;
    until.and_then(|s| s.parse().ok()).ok_or_else(expired)
}
