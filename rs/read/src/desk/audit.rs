//! Append-only desk evidence: a SHA-256 hash chain over `desk_audit_events`.
//!
//! The hash of a row is SHA-256 over the previous row's hash and one canonical
//! line: the UTC time in RFC 3339 microseconds, the kind, the actor mode, the
//! user, organization and thread identifiers, and the payload as PostgreSQL
//! writes its `jsonb` text. Hashing the stored `jsonb` text makes the check
//! independent of how a caller spelled the JSON. The first row follows
//! [`GENESIS_HASH`]. The chain detects a changed or removed retained row; it
//! does not survive a privileged rewrite of every later hash.
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// ASCII `DESKAUDT`: the transaction lock that orders appends to the chain.
const CHAIN_LOCK: i64 = i64::from_be_bytes(*b"DESKAUDT");
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// The largest payload that one event may hold, as JSON text.
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
/// Rows read per query while the chain is checked.
const VERIFY_BATCH: i64 = 500;

/// The mode of the actor that caused an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorMode {
    Type,
    Dictate,
    Call,
    Proactive,
    UserClick,
    Mandate,
    Admin,
}

impl ActorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Type => "type",
            Self::Dictate => "dictate",
            Self::Call => "call",
            Self::Proactive => "proactive",
            Self::UserClick => "user_click",
            Self::Mandate => "mandate",
            Self::Admin => "admin",
        }
    }
}

/// The audit event kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditKind {
    TurnCompleted,
    TurnFailed,
    ProposalCreated,
    ProposalConfirmed,
    ProposalDiscarded,
    /// Pending proposals of a failed turn attempt were marked `rejected`.
    ProposalsWithdrawn,
    LadderConfirmed,
    ProfileUpdated,
    SupplyProfileCreated,
    SupplyProfileArchived,
    MemorySaved,
    MemoryDeleted,
    ControlChanged,
    /// A voice call or dictation started. No audio or transcript is kept.
    VoiceSessionStarted,
    /// A voice call or dictation ended, with how it ended.
    VoiceSessionEnded,
    /// A buyer mandate or supplier quote rule was created, active.
    MandateCreated,
    MandatePaused,
    MandateResumed,
    MandateRevoked,
    /// The mandate engine placed an order inside an active mandate.
    MandateExecuted,
    /// An order at or above the last-look size waits for the user's confirmation.
    MandateLastLook,
    PasskeyRegistered,
    PasskeyRevoked,
    PushSubscribed,
    PushRevoked,
    TriggerCreated,
    TriggerUpdated,
    TriggerDeleted,
    /// The buyer saved or changed a manual voyage reminder.
    WatchChanged,
    /// The reactor stored a proactive card in the user's feed.
    ProactiveCardSent,
    /// Background review admitted before calling the model, including silent outcomes.
    IntelligenceReviewStarted,
}

impl AuditKind {
    pub const ALL: [Self; 31] = [
        Self::TurnCompleted,
        Self::TurnFailed,
        Self::ProposalCreated,
        Self::ProposalConfirmed,
        Self::ProposalDiscarded,
        Self::ProposalsWithdrawn,
        Self::LadderConfirmed,
        Self::ProfileUpdated,
        Self::SupplyProfileCreated,
        Self::SupplyProfileArchived,
        Self::MemorySaved,
        Self::MemoryDeleted,
        Self::ControlChanged,
        Self::VoiceSessionStarted,
        Self::VoiceSessionEnded,
        Self::MandateCreated,
        Self::MandatePaused,
        Self::MandateResumed,
        Self::MandateRevoked,
        Self::MandateExecuted,
        Self::MandateLastLook,
        Self::PasskeyRegistered,
        Self::PasskeyRevoked,
        Self::PushSubscribed,
        Self::PushRevoked,
        Self::TriggerCreated,
        Self::TriggerUpdated,
        Self::TriggerDeleted,
        Self::WatchChanged,
        Self::ProactiveCardSent,
        Self::IntelligenceReviewStarted,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TurnCompleted => "turn_completed",
            Self::TurnFailed => "turn_failed",
            Self::ProposalCreated => "proposal_created",
            Self::ProposalConfirmed => "proposal_confirmed",
            Self::ProposalDiscarded => "proposal_discarded",
            Self::ProposalsWithdrawn => "proposals_withdrawn",
            Self::LadderConfirmed => "ladder_confirmed",
            Self::ProfileUpdated => "profile_updated",
            Self::SupplyProfileCreated => "supply_profile_created",
            Self::SupplyProfileArchived => "supply_profile_archived",
            Self::MemorySaved => "memory_saved",
            Self::MemoryDeleted => "memory_deleted",
            Self::ControlChanged => "control_changed",
            Self::VoiceSessionStarted => "voice_session_started",
            Self::VoiceSessionEnded => "voice_session_ended",
            Self::MandateCreated => "mandate_created",
            Self::MandatePaused => "mandate_paused",
            Self::MandateResumed => "mandate_resumed",
            Self::MandateRevoked => "mandate_revoked",
            Self::MandateExecuted => "mandate_executed",
            Self::MandateLastLook => "mandate_last_look",
            Self::PasskeyRegistered => "passkey_registered",
            Self::PasskeyRevoked => "passkey_revoked",
            Self::PushSubscribed => "push_subscribed",
            Self::PushRevoked => "push_revoked",
            Self::TriggerCreated => "trigger_created",
            Self::TriggerUpdated => "trigger_updated",
            Self::TriggerDeleted => "trigger_deleted",
            Self::WatchChanged => "watch_changed",
            Self::ProactiveCardSent => "proactive_card_sent",
            Self::IntelligenceReviewStarted => "intelligence_review_started",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// One event before it is appended.
pub struct AuditEvent {
    pub kind: AuditKind,
    pub mode: ActorMode,
    pub user_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub thread_id: Option<Uuid>,
    pub payload: Value,
}

/// Errors hold no database text and no event content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditError {
    Database,
    ReadOnlyTransaction,
    PayloadTooLarge,
}

impl From<sqlx::Error> for AuditError {
    fn from(_: sqlx::Error) -> Self {
        Self::Database
    }
}

/// The identity fields of one row, as the hash reads them.
struct HashInput<'a> {
    at: DateTime<Utc>,
    kind: &'a str,
    actor_mode: &'a str,
    user_id: Option<Uuid>,
    organization_id: Option<Uuid>,
    thread_id: Option<Uuid>,
    payload_text: &'a str,
}

fn optional_id(id: Option<Uuid>) -> String {
    id.map(|id| id.to_string()).unwrap_or_default()
}

fn event_hash(prev_hash: &str, input: &HashInput<'_>) -> String {
    let at = input.at.to_rfc3339_opts(SecondsFormat::Micros, true);
    let line = [
        at,
        input.kind.to_owned(),
        input.actor_mode.to_owned(),
        optional_id(input.user_id),
        optional_id(input.organization_id),
        optional_id(input.thread_id),
        input.payload_text.to_owned(),
    ]
    .join("\n");
    let mut digest = Sha256::new();
    digest.update(prev_hash.as_bytes());
    digest.update(line.as_bytes());
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Append `event` inside the caller's READ WRITE transaction and return its
/// row id. The chain lock is held until the caller's transaction ends.
pub async fn append(conn: &mut PgConnection, event: AuditEvent) -> Result<i64, AuditError> {
    let read_only: String = sqlx::query_scalar("SHOW transaction_read_only")
        .fetch_one(&mut *conn)
        .await?;
    if read_only != "off" {
        return Err(AuditError::ReadOnlyTransaction);
    }
    let payload_json = event.payload.to_string();
    if payload_json.len() > MAX_PAYLOAD_BYTES {
        return Err(AuditError::PayloadTooLarge);
    }
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(CHAIN_LOCK)
        .execute(&mut *conn)
        .await?;
    // The stored jsonb text, so the hash input is what a later check reads.
    let payload_text: String = sqlx::query_scalar("SELECT ($1::jsonb)::text")
        .bind(&payload_json)
        .fetch_one(&mut *conn)
        .await?;
    let prev_hash: Option<String> =
        sqlx::query_scalar("SELECT hash FROM public.desk_audit_events ORDER BY id DESC LIMIT 1")
            .fetch_optional(&mut *conn)
            .await?;
    let prev_hash = prev_hash.unwrap_or_else(|| GENESIS_HASH.to_owned());
    let microseconds = Utc::now().timestamp_micros();
    let at = DateTime::from_timestamp_micros(microseconds).ok_or(AuditError::Database)?;
    let input = HashInput {
        at,
        kind: event.kind.as_str(),
        actor_mode: event.mode.as_str(),
        user_id: event.user_id,
        organization_id: event.organization_id,
        thread_id: event.thread_id,
        payload_text: &payload_text,
    };
    let hash = event_hash(&prev_hash, &input);
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO public.desk_audit_events \
         (at, user_id, organization_id, thread_id, kind, actor_mode, payload, prev_hash, hash) \
         VALUES ($1, $2, $3, $4, $5, $6, $7::jsonb, $8, $9) RETURNING id",
    )
    .bind(at)
    .bind(event.user_id)
    .bind(event.organization_id)
    .bind(event.thread_id)
    .bind(event.kind.as_str())
    .bind(event.mode.as_str())
    .bind(&payload_json)
    .bind(&prev_hash)
    .bind(&hash)
    .fetch_one(&mut *conn)
    .await?;
    Ok(id)
}

/// The result of one chain check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainReport {
    pub checked: u64,
    pub first_broken_id: Option<i64>,
}

/// Check every retained row in id order. The first row must follow the
/// genesis hash; each later row must follow the row before it.
pub async fn verify_chain(conn: &mut PgConnection) -> Result<ChainReport, AuditError> {
    let mut expected_prev = GENESIS_HASH.to_owned();
    let mut after_id = 0_i64;
    let mut checked = 0_u64;
    loop {
        let rows = sqlx::query(
            "SELECT id, at, kind, actor_mode, user_id, organization_id, thread_id, \
             payload::text AS payload_text, prev_hash, hash \
             FROM public.desk_audit_events WHERE id > $1 ORDER BY id LIMIT $2",
        )
        .bind(after_id)
        .bind(VERIFY_BATCH)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            return Ok(ChainReport {
                checked,
                first_broken_id: None,
            });
        }
        for row in &rows {
            let id: i64 = row.try_get("id")?;
            let prev_hash: String = row.try_get("prev_hash")?;
            let stored_hash: String = row.try_get("hash")?;
            let kind: String = row.try_get("kind")?;
            let actor_mode: String = row.try_get("actor_mode")?;
            let payload_text: String = row.try_get("payload_text")?;
            let input = HashInput {
                at: row.try_get("at")?,
                kind: &kind,
                actor_mode: &actor_mode,
                user_id: row.try_get("user_id")?,
                organization_id: row.try_get("organization_id")?,
                thread_id: row.try_get("thread_id")?,
                payload_text: &payload_text,
            };
            let recomputed = event_hash(&prev_hash, &input);
            if prev_hash != expected_prev || recomputed != stored_hash {
                return Ok(ChainReport {
                    checked,
                    first_broken_id: Some(id),
                });
            }
            checked += 1;
            expected_prev = stored_hash;
            after_id = id;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(payload_text: &str) -> HashInput<'_> {
        HashInput {
            at: DateTime::from_timestamp_micros(1_764_720_000_123_456).unwrap(),
            kind: "proposal_created",
            actor_mode: "type",
            user_id: Some(Uuid::nil()),
            organization_id: None,
            thread_id: None,
            payload_text,
        }
    }

    #[test]
    fn hash_depends_on_the_previous_hash_and_every_field() {
        let first = event_hash(GENESIS_HASH, &input("{\"a\": 1}"));
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
        assert_eq!(first, event_hash(GENESIS_HASH, &input("{\"a\": 1}")));
        assert_ne!(first, event_hash(&first, &input("{\"a\": 1}")));
        assert_ne!(first, event_hash(GENESIS_HASH, &input("{\"a\": 2}")));
    }

    #[test]
    fn kinds_round_trip_through_their_names() {
        for kind in AuditKind::ALL {
            assert_eq!(AuditKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(AuditKind::parse("unknown"), None);
    }
}
