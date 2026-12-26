//! Single-use admission tickets of the voice socket.
//!
//! A browser cannot send a header on a WebSocket. So the browser asks
//! `POST /api/desk/voice/ticket` with its bearer token, and puts the ticket
//! that it gets in the socket URL. A ticket:
//!
//! * is an HS256 token with the JWT secret, the issuer and the audience of
//!   the access tokens, and its own token type `desk.voice`, which is its
//!   scope. The shared verifier refuses a ticket as an access or a stream
//!   token, and refuses an access or a stream token as a ticket;
//! * names one user, organization, thread and mode, and has a random `jti`;
//! * lives [`TICKET_TTL_SECONDS`]. The socket refuses an expired ticket, but
//!   the expiry of the ticket does not end an open call: the call checks the
//!   account, its revocation cutoffs and the desk every minute instead;
//! * admits one socket. The process keeps each consumed `jti` until the
//!   ticket expires, in a bounded set ([`ConsumedTickets`]).
use std::{
    collections::HashMap,
    fmt,
    sync::{Mutex, PoisonError},
};

use chrono::{DateTime, Duration, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use uuid::Uuid;

use super::VoiceMode;
use crate::{
    Phase2Options,
    auth::{TokenIssuance, TokenType, VerificationSettings, verify_token},
};

/// How long a ticket admits a socket after it was issued.
pub const TICKET_TTL_SECONDS: i64 = 60;
/// The longest ticket that is parsed. Longer input is refused before any
/// decoding.
pub const MAX_TICKET_BYTES: usize = 4 * 1024;
/// The most consumed tickets that one process remembers. A ticket lives one
/// minute, and each one comes from an authenticated trader, so this bound is
/// far above normal use. When it is full, new tickets are refused (fail
/// closed) until old ones expire.
const MAX_CONSUMED_TICKETS: usize = 4096;
/// The most unexpired consumed tickets of one user: sixteen sockets a minute,
/// far above the one session that a user holds. A ticket that a full session
/// slot refused is released, so retries do not count. One user can therefore
/// never fill the whole set and refuse the tickets of other users.
const MAX_CONSUMED_TICKETS_PER_USER: usize = 16;

// Only the signed claim uses this variant. Older sockets reject an unknown
// mode, whereas they would silently ignore an extra precondition claim.
const FIRST_CALL: &str = "call_if_empty";

/// What one ticket admits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TicketGrant {
    pub user_id: Uuid,
    pub organization_id: Uuid,
    pub thread_id: Uuid,
    pub mode: VoiceMode,
    pub expect_empty: bool,
}

/// A signed ticket and its expiry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssuedTicket {
    pub ticket: String,
    pub expires_at: DateTime<Utc>,
}

/// Signs tickets with the current JWT secret. It has no `Debug` output of
/// the key.
pub struct TicketSigner {
    key: EncodingKey,
    issuer: String,
    audience: String,
    environment: String,
}

impl fmt::Debug for TicketSigner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TicketSigner")
            .field("key", &"[REDACTED]")
            .field("issuer", &self.issuer)
            .finish_non_exhaustive()
    }
}

impl TicketSigner {
    /// The signer of the deployed token settings, or `None` without them.
    pub fn from_options(options: &Phase2Options, environment: &str) -> Option<Self> {
        let secret = options
            .jwt_secret
            .as_deref()
            .filter(|secret| !secret.is_empty())?;
        Some(Self {
            key: EncodingKey::from_secret(secret.as_bytes()),
            issuer: options.jwt_issuer.clone()?,
            audience: options.jwt_audience.clone()?,
            environment: normalized_environment(environment),
        })
    }

    /// A new ticket for `grant`, with a new random `jti`.
    pub fn issue(&self, grant: TicketGrant, now: DateTime<Utc>) -> IssuedTicket {
        let expires_at = now + Duration::seconds(TICKET_TTL_SECONDS);
        let mode = match grant.mode {
            VoiceMode::Call if grant.expect_empty => FIRST_CALL,
            mode => mode.as_str(),
        };
        let claims = json!({
            "type": TokenType::DeskVoice.claim(),
            "sub": grant.user_id.to_string(),
            "org_id": grant.organization_id.to_string(),
            "thread_id": grant.thread_id.to_string(),
            "mode": mode,
            "environment": self.environment,
            "jti": Uuid::new_v4().to_string(),
            "iat": now.timestamp(),
            "iat_us": now.timestamp_micros(),
            "exp": expires_at.timestamp(),
            "iss": self.issuer,
            "aud": self.audience,
        });
        let ticket = encode(&Header::new(Algorithm::HS256), &claims, &self.key)
            .expect("HS256 claims of strings and integers always serialize");
        // The signed expiry has whole seconds.
        let expires_at = DateTime::from_timestamp(expires_at.timestamp(), 0).unwrap_or(expires_at);
        IssuedTicket { ticket, expires_at }
    }
}

/// A verified ticket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceTicket {
    pub jti: Uuid,
    pub grant: TicketGrant,
    pub expires_at: DateTime<Utc>,
    /// The issuance time that the account cutoffs compare against.
    pub issuance: TokenIssuance,
}

/// Why a ticket does not admit a socket. No claim value is carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketRefusal {
    /// Not a valid, unexpired ticket of this environment.
    Invalid,
    /// The ticket already admitted a socket.
    Used,
    /// The process remembers its most consumed tickets.
    Busy,
}

/// Verify the signature, the `desk.voice` type, the time claims and every
/// claim of a ticket.
pub fn verify(
    token: &str,
    settings: &VerificationSettings,
    environment: &str,
    now: DateTime<Utc>,
) -> Result<VoiceTicket, TicketRefusal> {
    if token.is_empty() || token.len() > MAX_TICKET_BYTES {
        return Err(TicketRefusal::Invalid);
    }
    let verified = verify_token(token, settings, TokenType::DeskVoice, now)
        .map_err(|_| TicketRefusal::Invalid)?;
    let text = |name: &str| verified.claim(name).and_then(Value::as_str);
    let uuid = |name: &str| text(name).and_then(|value| Uuid::parse_str(value).ok());
    if text("environment") != Some(normalized_environment(environment).as_str()) {
        return Err(TicketRefusal::Invalid);
    }
    let (mode, expect_empty) = match text("mode").ok_or(TicketRefusal::Invalid)? {
        FIRST_CALL => (VoiceMode::Call, true),
        mode => (VoiceMode::parse(mode).ok_or(TicketRefusal::Invalid)?, false),
    };
    let grant = TicketGrant {
        user_id: verified.subject(),
        organization_id: uuid("org_id").ok_or(TicketRefusal::Invalid)?,
        thread_id: uuid("thread_id").ok_or(TicketRefusal::Invalid)?,
        mode,
        expect_empty,
    };
    Ok(VoiceTicket {
        jti: uuid("jti").ok_or(TicketRefusal::Invalid)?,
        grant,
        expires_at: verified.expires_at(),
        issuance: verified.issuance(),
    })
}

/// The issuer writes the configured environment in this form.
fn normalized_environment(environment: &str) -> String {
    environment.trim().to_lowercase()
}

/// The tickets that admitted a socket in this process, each until it
/// expires.
#[derive(Debug, Default)]
pub struct ConsumedTickets {
    by_jti: Mutex<HashMap<Uuid, Consumed>>,
}

/// The owner and the expiry of one consumed ticket.
#[derive(Clone, Copy, Debug)]
struct Consumed {
    user_id: Uuid,
    expires_at: DateTime<Utc>,
}

impl ConsumedTickets {
    /// Consume `ticket` once. A second use is `Used`; a full set, or a user
    /// with the most consumed tickets, is `Busy`.
    pub fn consume(&self, ticket: &VoiceTicket, now: DateTime<Utc>) -> Result<(), TicketRefusal> {
        let mut consumed = self.by_jti.lock().unwrap_or_else(PoisonError::into_inner);
        // An expired ticket is refused by its signature check, so its entry
        // is no longer needed.
        consumed.retain(|_, entry| entry.expires_at > now);
        if consumed.contains_key(&ticket.jti) {
            return Err(TicketRefusal::Used);
        }
        let user_id = ticket.grant.user_id;
        let of_user = consumed
            .values()
            .filter(|entry| entry.user_id == user_id)
            .count();
        if of_user >= MAX_CONSUMED_TICKETS_PER_USER || consumed.len() >= MAX_CONSUMED_TICKETS {
            return Err(TicketRefusal::Busy);
        }
        let entry = Consumed {
            user_id,
            expires_at: ticket.expires_at,
        };
        consumed.insert(ticket.jti, entry);
        Ok(())
    }

    /// Forget a consumed ticket that admitted no socket, for example one
    /// that a busy session slot refused, so a retry may use it.
    pub fn release(&self, jti: Uuid) {
        self.by_jti
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&jti);
    }

    /// The number of remembered tickets.
    pub fn len(&self) -> usize {
        self.by_jti
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "voice-ticket-test-secret-at-least-32-characters";
    const ISSUER: &str = "voice-ticket-test";

    fn options() -> Phase2Options {
        Phase2Options {
            jwt_secret: Some(SECRET.to_owned()),
            jwt_issuer: Some(ISSUER.to_owned()),
            jwt_audience: Some(ISSUER.to_owned()),
            ..Phase2Options::default()
        }
    }

    fn settings() -> VerificationSettings {
        VerificationSettings::new(
            SECRET.to_owned(),
            None,
            ISSUER.to_owned(),
            ISSUER.to_owned(),
        )
    }

    fn grant() -> TicketGrant {
        TicketGrant {
            user_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
            thread_id: Uuid::from_u128(3),
            mode: VoiceMode::Call,
            expect_empty: false,
        }
    }

    #[test]
    fn a_first_call_round_trips_only_through_the_guarded_ticket_parser() {
        let signer = TicketSigner::from_options(&options(), "test").unwrap();
        let now = Utc::now();
        let grant = TicketGrant {
            expect_empty: true,
            ..grant()
        };
        let issued = signer.issue(grant, now);
        let token = verify_token(&issued.ticket, &settings(), TokenType::DeskVoice, now).unwrap();
        let mode = token.claim("mode").and_then(Value::as_str).unwrap();
        assert_eq!(VoiceMode::parse(mode), None);
        assert_eq!(
            verify(&issued.ticket, &settings(), "test", now)
                .unwrap()
                .grant,
            grant
        );
    }

    #[test]
    fn a_ticket_round_trips_and_names_its_user_thread_and_mode() {
        let signer = TicketSigner::from_options(&options(), " Test ").unwrap();
        assert!(!format!("{signer:?}").contains(SECRET));
        let now = Utc::now();
        let issued = signer.issue(grant(), now);
        assert!(issued.expires_at > now);
        assert!(issued.expires_at <= now + Duration::seconds(TICKET_TTL_SECONDS));
        let ticket = verify(&issued.ticket, &settings(), "test", now).unwrap();
        assert_eq!(ticket.grant, grant());
        assert_eq!(ticket.expires_at, issued.expires_at);
        assert!(ticket.issuance.issued_at.is_some());
        // Another environment, an expired ticket and a changed byte refuse.
        assert_eq!(
            verify(&issued.ticket, &settings(), "production", now),
            Err(TicketRefusal::Invalid)
        );
        let later = now + Duration::seconds(TICKET_TTL_SECONDS + 1);
        assert_eq!(
            verify(&issued.ticket, &settings(), "test", later),
            Err(TicketRefusal::Invalid)
        );
        // A changed first byte of the signature: 'A' and 'Q' differ in the
        // high bits of their base64 value.
        let signature_at = issued.ticket.rfind('.').unwrap() + 1;
        let mut changed = issued.ticket.clone();
        let first = &issued.ticket[signature_at..=signature_at];
        let replacement = if first == "A" { "Q" } else { "A" };
        changed.replace_range(signature_at..=signature_at, replacement);
        assert_eq!(
            verify(&changed, &settings(), "test", now),
            Err(TicketRefusal::Invalid)
        );
        assert_eq!(
            verify(&"a".repeat(MAX_TICKET_BYTES + 1), &settings(), "test", now),
            Err(TicketRefusal::Invalid)
        );
        assert!(TicketSigner::from_options(&Phase2Options::default(), "test").is_none());
    }

    #[test]
    fn tickets_access_tokens_and_stream_tokens_never_stand_in_for_each_other() {
        let now = Utc::now();
        let ticket = TicketSigner::from_options(&options(), "test")
            .unwrap()
            .issue(grant(), now)
            .ticket;
        assert!(verify_token(&ticket, &settings(), TokenType::Access, now).is_err());
        assert!(verify_token(&ticket, &settings(), TokenType::Stream, now).is_err());
        let issuer = crate::auth::TokenIssuer::new(SECRET, ISSUER, ISSUER);
        let access = issuer.access(Uuid::from_u128(1), now, None);
        let stream = issuer.stream(Uuid::from_u128(1), Uuid::from_u128(2), "test", now);
        for other in [access, stream] {
            assert_eq!(
                verify(&other, &settings(), "test", now),
                Err(TicketRefusal::Invalid)
            );
        }
    }

    #[test]
    fn a_ticket_is_consumed_once_and_forgotten_after_its_expiry() {
        let now = Utc::now();
        let signer = TicketSigner::from_options(&options(), "test").unwrap();
        let ticket = verify(&signer.issue(grant(), now).ticket, &settings(), "test", now).unwrap();
        let consumed = ConsumedTickets::default();
        assert_eq!(consumed.consume(&ticket, now), Ok(()));
        assert_eq!(consumed.consume(&ticket, now), Err(TicketRefusal::Used));
        let other = verify(&signer.issue(grant(), now).ticket, &settings(), "test", now).unwrap();
        assert_ne!(other.jti, ticket.jti);
        assert_eq!(consumed.consume(&other, now), Ok(()));
        assert_eq!(consumed.len(), 2);
        // A released ticket can be used again.
        consumed.release(other.jti);
        assert_eq!(consumed.consume(&other, now), Ok(()));
        assert_eq!(consumed.len(), 2);
        // After the expiry the entries are pruned.
        let later = ticket.expires_at + Duration::seconds(1);
        let fresh = VoiceTicket {
            jti: Uuid::new_v4(),
            expires_at: later + Duration::seconds(TICKET_TTL_SECONDS),
            ..ticket
        };
        assert_eq!(consumed.consume(&fresh, later), Ok(()));
        assert_eq!(consumed.len(), 1);
    }

    #[test]
    fn a_full_set_or_a_busy_user_refuses_new_tickets() {
        let now = Utc::now();
        let ticket_of = |user: Uuid| VoiceTicket {
            jti: Uuid::new_v4(),
            grant: TicketGrant {
                user_id: user,
                ..grant()
            },
            expires_at: now + Duration::seconds(TICKET_TTL_SECONDS),
            issuance: TokenIssuance::default(),
        };
        // One user is refused after the per-user limit; another is not.
        let consumed = ConsumedTickets::default();
        let busy_user = Uuid::new_v4();
        for _ in 0..MAX_CONSUMED_TICKETS_PER_USER {
            assert_eq!(consumed.consume(&ticket_of(busy_user), now), Ok(()));
        }
        assert_eq!(
            consumed.consume(&ticket_of(busy_user), now),
            Err(TicketRefusal::Busy)
        );
        assert_eq!(consumed.consume(&ticket_of(Uuid::new_v4()), now), Ok(()));
        // The whole set has its own limit.
        let consumed = ConsumedTickets::default();
        for _ in 0..MAX_CONSUMED_TICKETS {
            assert_eq!(consumed.consume(&ticket_of(Uuid::new_v4()), now), Ok(()));
        }
        assert_eq!(
            consumed.consume(&ticket_of(Uuid::new_v4()), now),
            Err(TicketRefusal::Busy)
        );
        assert!(!consumed.is_empty());
    }
}
