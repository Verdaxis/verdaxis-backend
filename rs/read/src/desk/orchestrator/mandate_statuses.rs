//! Resolve immutable mandate drafts for history, replay and model context.
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::ApiError;
use crate::desk::{
    DeskActor,
    mandates::{MIN_LIFETIME_SECONDS, draft_input, mandate_id_for},
};

/// Cards can appear twice in the model context. Match each copy by the same
/// request ID and exact signed terms used by mandate creation. One left join
/// preserves input order and supplies the database clock even for unsigned drafts.
pub(super) async fn refresh(
    conn: &mut PgConnection,
    actor: &DeskActor,
    groups: Vec<&mut Value>,
) -> Result<(), ApiError> {
    let mut cards = Vec::new();
    let mut ids = Vec::new();
    let mut digests = Vec::new();
    for group in groups {
        for card in group.as_array_mut().into_iter().flatten() {
            if card["artifact_type"] != "mandate_proposal" {
                continue;
            }
            let Some(input) = draft_input(card) else {
                continue;
            };
            ids.push(mandate_id_for(actor.user_id, input.client_request_id));
            digests.push(input.terms_digest()?);
            cards.push(card);
        }
    }
    if cards.is_empty() {
        return Ok(());
    }

    type Projection = (
        Option<Uuid>,
        Option<String>,
        Option<DateTime<Utc>>,
        DateTime<Utc>,
    );
    let rows: Vec<Projection> = sqlx::query_as(
        "SELECT m.id, CASE WHEN m.status IN ('active','paused') AND m.expires_at <= now() \
         THEN 'expired' ELSE m.status END, m.updated_at, now() \
         FROM unnest($1::uuid[], $2::text[]) WITH ORDINALITY AS d(id, digest, position) \
         LEFT JOIN public.desk_mandates m ON m.id = d.id AND m.terms_digest = d.digest \
           AND m.user_id = $3 AND m.organization_id = $4 \
         ORDER BY d.position",
    )
    .bind(ids)
    .bind(digests)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_all(conn)
    .await
    .map_err(|_| ApiError::database())?;

    for (card, (id, status, updated_at, now)) in cards.into_iter().zip(rows) {
        project(card, id, status.as_deref(), updated_at, now);
    }
    Ok(())
}

fn project(
    card: &mut Value,
    id: Option<Uuid>,
    status: Option<&str>,
    updated_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) {
    if let (Some(id), Some(status), Some(updated_at)) = (id, status, updated_at) {
        card["mandate_id"] = json!(id);
        card["status"] = json!(status);
        // Preserve PostgreSQL precision when a pause and resume both land in one second.
        card["updated_at"] = json!(updated_at.to_rfc3339_opts(SecondsFormat::Micros, true));
    } else if let Some(expiry) = card["expires_at"].as_str()
        && let Ok(time) = DateTime::parse_from_rfc3339(expiry)
        && time.timestamp() <= now.timestamp() + MIN_LIFETIME_SECONDS
    {
        // Activation requires more than the minimum lifetime, in whole seconds.
        // A mandate that was already signed remains valid until its actual expiry.
        card["status"] = json!("expired");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unsigned_drafts_expire_at_the_activation_cutoff() {
        let now = DateTime::parse_from_rfc3339("2026-12-11T12:00:00.250Z")
            .unwrap()
            .with_timezone(&Utc);
        for (expiry, expected) in [
            ("2026-12-11T11:59:59Z", "expired"),
            ("2026-12-11T20:01:00.999+08:00", "expired"),
            ("2026-12-11T12:01:01Z", "proposed"),
        ] {
            let mut card = json!({"status":"proposed","expires_at":expiry,"mandate_id":null});
            project(&mut card, None, None, None, now);
            assert_eq!(
                card,
                json!({"status":expected,"expires_at":expiry,"mandate_id":null})
            );
        }
        let id = Uuid::from_u128(1);
        for status in ["active", "paused", "revoked", "expired"] {
            let mut card = json!({
                "status":"proposed","expires_at":"2026-12-11T12:00:30Z",
                "max_price_usd":"123.4500", "mandate_id": null
            });
            project(&mut card, Some(id), Some(status), Some(now), now);
            assert_eq!(card["mandate_id"], json!(id));
            assert_eq!(card["status"], status);
            assert_eq!(card["updated_at"], "2026-12-11T12:00:00.250000Z");
            assert_eq!(card["max_price_usd"], "123.4500");
        }
    }
}
