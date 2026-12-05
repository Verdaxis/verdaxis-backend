//! Passkeys: WebAuthn ES256 registration and the step-up of sensitive desk
//! actions.
//!
//! A user with at least one active passkey must sign each sensitive action
//! with it: a proposal or ladder confirmation, a mandate change, and the
//! addition or removal of a passkey. A stolen bearer session alone therefore
//! cannot place orders, widen a mandate or remove the passkey protection.
//!
//! Each ceremony uses a server challenge of 32 random bytes that lives for
//! [`CHALLENGE_TTL_SECONDS`] and is bound to one user, one purpose and the
//! SHA-256 digest of one exact target text (for example the proposal id or
//! `revoke-credential:<id>`). One atomic `UPDATE ... RETURNING` consumes a
//! challenge, so an assertion cannot be used twice.
//!
//! The checks follow WebAuthn Level 2: `clientDataJSON` type, challenge and
//! origin; the relying party id hash; the user-present and user-verified
//! flags; the ES256 signature over `authenticatorData || SHA-256(clientDataJSON)`
//! with the stored P-256 COSE key; and a sign counter that must increase when
//! the authenticator keeps one. The attestation statement is not checked
//! (the server asks for `attestation: "none"`).
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, ParsedPublicKey, UnparsedPublicKey};
use axum::{
    Router,
    body::to_bytes,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{delete, get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::audit::AuditKind;
use super::orchestrator::DeskRuntime;
use super::routes::{
    Gate, append_audit, authenticated, body, created, desk_actor, respond, user_event,
};
use super::{conflict, invalid_request, is_bounded_text, not_found, refusal};
use crate::{ApiError, AppState, auth::AuthenticatedTransaction};

pub const REGISTER_START: &str = "/api/desk/webauthn/register/start";
pub const REGISTER_FINISH: &str = "/api/desk/webauthn/register/finish";
pub const CREDENTIALS: &str = "/api/desk/webauthn/credentials";
pub const CREDENTIAL: &str = "/api/desk/webauthn/credentials/{credential_id}";
pub const STEP_UP_START: &str = "/api/desk/webauthn/step-up/start";

/// The life of one challenge, in seconds.
pub const CHALLENGE_TTL_SECONDS: i64 = 60;

/// The target of a registration challenge.
const REGISTER_TARGET: &str = "register-credential";
/// The step-up target that allows a user with a passkey to add another one.
const ADD_CREDENTIAL_TARGET: &str = "add-credential";
/// The step-up target prefix of a passkey removal: `revoke-credential:<id>`.
const REVOKE_TARGET_PREFIX: &str = "revoke-credential:";
/// The relying party name that the browser shows.
const RP_NAME: &str = "Verdaxis";
/// The COSE algorithm identifier of ES256 (ECDSA P-256 with SHA-256).
const COSE_ES256: i64 = -7;
const CHALLENGE_BYTES: usize = 32;
/// The most active passkeys of one user.
const MAX_CREDENTIALS: usize = 10;
/// The most open (unused and unexpired) challenges of one user.
const MAX_OPEN_CHALLENGES: i64 = 20;
const MAX_LABEL_CHARS: usize = 120;
const MAX_TARGET_BYTES: usize = 200;
/// The largest decoded binary field of a ceremony.
const MAX_FIELD_BYTES: usize = 16 * 1024;
/// The longest base64url text of a field of [`MAX_FIELD_BYTES`].
const MAX_ENCODED_CHARS: usize = MAX_FIELD_BYTES.div_ceil(3) * 4;
/// A credential id has at most 1023 bytes (WebAuthn Level 2).
const MAX_CREDENTIAL_ID_BYTES: usize = 1023;
const MIN_CREDENTIAL_ID_BYTES: usize = 16;
/// The largest request body of these routes.
const BODY_BYTES: usize = 128 * 1024;
const MAX_TRANSPORTS: usize = 8;

/// Authenticator data flags.
const FLAG_USER_PRESENT: u8 = 0x01;
const FLAG_USER_VERIFIED: u8 = 0x04;
const FLAG_ATTESTED_CREDENTIAL: u8 = 0x40;
const FLAG_EXTENSIONS: u8 = 0x80;

/// The JSON of one stored credential `c`, as the client lists it.
const CREDENTIAL_JSON: &str = "jsonb_build_object('id', c.id, 'label', c.label, \
     'created_at', c.created_at, 'last_used_at', c.last_used_at)";

// ---- settings and wire types ----------------------------------------------------

/// The relying party of this deployment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebAuthnSettings {
    /// The relying party id: the origin host or a registrable suffix of it.
    pub rp_id: String,
    /// The exact origin, `https://host[:port]`.
    pub origin: String,
}

impl WebAuthnSettings {
    /// The settings of `DESK_WEBAUTHN_ORIGIN` (else `FRONTEND_URL`) and
    /// `DESK_WEBAUTHN_RP_ID` (else the origin host). `None` when the origin
    /// is not https or the relying party id does not cover its host.
    pub fn from_app(app: &AppState) -> Option<Self> {
        let options = &app.config.phase2;
        let origin = options
            .desk
            .webauthn_origin
            .as_deref()
            .or(options.frontend_url.as_deref());
        Self::resolve(origin, options.desk.webauthn_rp_id.as_deref())
    }

    fn resolve(origin: Option<&str>, rp_id: Option<&str>) -> Option<Self> {
        let url = url::Url::parse(origin?.trim()).ok()?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        let host = url.host_str()?.to_ascii_lowercase();
        let origin = match url.port() {
            Some(port) => format!("https://{host}:{port}"),
            None => format!("https://{host}"),
        };
        let rp_id = rp_id
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_else(|| host.clone());
        let covers_host = host == rp_id || host.ends_with(&format!(".{rp_id}"));
        (!rp_id.is_empty() && covers_host).then_some(Self { rp_id, origin })
    }
}

/// The purposes that `desk_webauthn_challenges.purpose` allows. A passkey
/// addition or removal uses `register`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepUpPurpose {
    Register,
    ConfirmProposal,
    ConfirmLadder,
    ActivateMandate,
    WithdrawOrder,
}

impl StepUpPurpose {
    pub const ALL: [Self; 5] = [
        Self::Register,
        Self::ConfirmProposal,
        Self::ConfirmLadder,
        Self::ActivateMandate,
        Self::WithdrawOrder,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::ConfirmProposal => "confirm_proposal",
            Self::ConfirmLadder => "confirm_ladder",
            Self::ActivateMandate => "activate_mandate",
            Self::WithdrawOrder => "withdraw_order",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|purpose| purpose.as_str() == text)
    }
}

/// A browser assertion; every binary field is unpadded base64url.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebAuthnAssertion {
    pub challenge_id: Uuid,
    pub credential_id: String,
    pub client_data_json: String,
    pub authenticator_data: String,
    pub signature: String,
    #[serde(default)]
    pub user_handle: Option<String>,
}

/// The result of a step-up check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepUp {
    /// The user has no active passkey.
    NotRequired,
    /// The assertion of this credential (the row id) was verified.
    Verified { credential_id: Uuid },
}

// ---- refusals ------------------------------------------------------------------

fn database(_: sqlx::Error) -> ApiError {
    ApiError::database()
}

fn unavailable() -> ApiError {
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "WEBAUTHN_UNAVAILABLE",
        "Passkeys are not configured.",
    )
}

fn required() -> ApiError {
    refusal(
        StatusCode::FORBIDDEN,
        "WEBAUTHN_REQUIRED",
        "Confirm this action with your passkey.",
    )
}

fn challenge_invalid() -> ApiError {
    refusal(
        StatusCode::FORBIDDEN,
        "WEBAUTHN_CHALLENGE_INVALID",
        "The passkey check is not valid. Start it again.",
    )
}

fn assertion_invalid() -> ApiError {
    refusal(
        StatusCode::FORBIDDEN,
        "WEBAUTHN_ASSERTION_INVALID",
        "The passkey check failed.",
    )
}

fn registration_invalid() -> ApiError {
    refusal(
        StatusCode::FORBIDDEN,
        "WEBAUTHN_REGISTRATION_INVALID",
        "The passkey could not be registered.",
    )
}

// ---- ceremony checks -----------------------------------------------------------

/// Why a ceremony failed. The client gets one refusal code; the variants
/// tell the tests which check failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CeremonyError {
    Encoding,
    Cbor,
    ClientData,
    ClientType,
    Challenge,
    Origin,
    CrossOrigin,
    RelyingParty,
    UserPresence,
    UserVerification,
    Attestation,
    AttestedCredential,
    CredentialId,
    PublicKey,
    Signature,
    Counter,
}

/// Decode one unpadded base64url field of at most [`MAX_FIELD_BYTES`].
fn decode_field(text: &str) -> Result<Vec<u8>, CeremonyError> {
    if text.len() > MAX_ENCODED_CHARS {
        return Err(CeremonyError::Encoding);
    }
    URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| CeremonyError::Encoding)
}

/// The lowercase hex SHA-256 digest of a step-up target text, as
/// `desk_webauthn_challenges.target_digest` stores it.
pub fn target_digest(target_id: &str) -> String {
    Sha256::digest(target_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Check `clientDataJSON`: the ceremony type, the exact challenge, the exact
/// origin, and no cross-origin use.
fn check_client_data(
    client_data_json: &[u8],
    kind: &str,
    challenge: &[u8],
    origin: &str,
) -> Result<(), CeremonyError> {
    let client: Value =
        serde_json::from_slice(client_data_json).map_err(|_| CeremonyError::ClientData)?;
    if client["type"].as_str() != Some(kind) {
        return Err(CeremonyError::ClientType);
    }
    let expected = URL_SAFE_NO_PAD.encode(challenge);
    if client["challenge"].as_str() != Some(expected.as_str()) {
        return Err(CeremonyError::Challenge);
    }
    if client["origin"].as_str() != Some(origin) {
        return Err(CeremonyError::Origin);
    }
    match client.get("crossOrigin") {
        None | Some(Value::Bool(false)) => Ok(()),
        Some(_) => Err(CeremonyError::CrossOrigin),
    }
}

/// One decoded CBOR item. Floats, tags and indefinite lengths are refused.
/// The ceremonies never read the elements of an array or the value of a
/// simple item, so those are checked and then dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Cbor {
    Integer(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array,
    Map(Vec<(Cbor, Cbor)>),
    /// `false`, `true`, `null` or `undefined` (simple values 20 to 23).
    Simple,
}

impl Cbor {
    fn entry(&self, is_key: impl Fn(&Cbor) -> bool) -> Option<&Cbor> {
        match self {
            Self::Map(entries) => entries
                .iter()
                .find(|(key, _)| is_key(key))
                .map(|(_, value)| value),
            _ => None,
        }
    }

    fn text_key(&self, key: &str) -> Option<&Cbor> {
        self.entry(|candidate| matches!(candidate, Self::Text(text) if text == key))
    }

    fn integer_key(&self, key: i128) -> Option<&Cbor> {
        self.entry(|candidate| *candidate == Self::Integer(key))
    }
}

/// The deepest CBOR nesting that a ceremony accepts.
const MAX_CBOR_DEPTH: usize = 8;
/// The most CBOR items in one decode.
const MAX_CBOR_ITEMS: usize = 512;

/// A bounded reader of definite-length CBOR and of authenticator data.
struct CborReader<'a> {
    input: &'a [u8],
    position: usize,
    items: usize,
}

impl<'a> CborReader<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            position: 0,
            items: 0,
        }
    }

    fn remaining(&self) -> usize {
        self.input.len().saturating_sub(self.position)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], CeremonyError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or(CeremonyError::Cbor)?;
        let slice = self
            .input
            .get(self.position..end)
            .ok_or(CeremonyError::Cbor)?;
        self.position = end;
        Ok(slice)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], CeremonyError> {
        self.take(N)?.try_into().map_err(|_| CeremonyError::Cbor)
    }

    fn byte(&mut self) -> Result<u8, CeremonyError> {
        Ok(self.fixed::<1>()?[0])
    }

    /// The argument of an initial byte with additional information `info`.
    fn argument(&mut self, info: u8) -> Result<u64, CeremonyError> {
        match info {
            0..=23 => Ok(u64::from(info)),
            24 => Ok(u64::from(self.byte()?)),
            25 => Ok(u64::from(u16::from_be_bytes(self.fixed()?))),
            26 => Ok(u64::from(u32::from_be_bytes(self.fixed()?))),
            27 => Ok(u64::from_be_bytes(self.fixed()?)),
            _ => Err(CeremonyError::Cbor),
        }
    }

    /// A length or an element count: each byte, element or pair needs at
    /// least one more input byte, so a larger value cannot be valid.
    fn length(&mut self, info: u8) -> Result<usize, CeremonyError> {
        let length = usize::try_from(self.argument(info)?).map_err(|_| CeremonyError::Cbor)?;
        if length > self.remaining() {
            return Err(CeremonyError::Cbor);
        }
        Ok(length)
    }

    fn item(&mut self, depth: usize) -> Result<Cbor, CeremonyError> {
        self.items += 1;
        if depth > MAX_CBOR_DEPTH || self.items > MAX_CBOR_ITEMS {
            return Err(CeremonyError::Cbor);
        }
        let initial = self.byte()?;
        let info = initial & 0x1f;
        match initial >> 5 {
            0 => Ok(Cbor::Integer(i128::from(self.argument(info)?))),
            1 => Ok(Cbor::Integer(-1 - i128::from(self.argument(info)?))),
            2 => {
                let length = self.length(info)?;
                Ok(Cbor::Bytes(self.take(length)?.to_vec()))
            }
            3 => {
                let length = self.length(info)?;
                let text =
                    std::str::from_utf8(self.take(length)?).map_err(|_| CeremonyError::Cbor)?;
                Ok(Cbor::Text(text.to_owned()))
            }
            4 => {
                let count = self.length(info)?;
                for _ in 0..count {
                    self.item(depth + 1)?;
                }
                Ok(Cbor::Array)
            }
            5 => {
                let count = self.length(info)?;
                let mut entries: Vec<(Cbor, Cbor)> = Vec::new();
                for _ in 0..count {
                    let key = self.item(depth + 1)?;
                    if entries.iter().any(|(known, _)| *known == key) {
                        return Err(CeremonyError::Cbor);
                    }
                    let value = self.item(depth + 1)?;
                    entries.push((key, value));
                }
                Ok(Cbor::Map(entries))
            }
            7 if (20..=23).contains(&info) => Ok(Cbor::Simple),
            _ => Err(CeremonyError::Cbor),
        }
    }
}

/// Decode exactly one CBOR item that fills all of `input`.
fn decode_cbor(input: &[u8]) -> Result<Cbor, CeremonyError> {
    let mut reader = CborReader::new(input);
    let item = reader.item(0)?;
    if reader.remaining() != 0 {
        return Err(CeremonyError::Cbor);
    }
    Ok(item)
}

/// The uncompressed P-256 point of an ES256 COSE key (kty 2, alg -7,
/// crv 1), checked to be on the curve.
fn cose_point(cose: &Cbor) -> Result<[u8; 65], CeremonyError> {
    let field = move |key: i128| cose.integer_key(key);
    let is_es256 = matches!(field(1), Some(Cbor::Integer(2)))
        && matches!(field(3), Some(Cbor::Integer(alg)) if *alg == i128::from(COSE_ES256))
        && matches!(field(-1), Some(Cbor::Integer(1)));
    if !is_es256 {
        return Err(CeremonyError::PublicKey);
    }
    let (Some(Cbor::Bytes(x)), Some(Cbor::Bytes(y))) = (field(-2), field(-3)) else {
        return Err(CeremonyError::PublicKey);
    };
    if x.len() != 32 || y.len() != 32 {
        return Err(CeremonyError::PublicKey);
    }
    let mut point = [0u8; 65];
    point[0] = 0x04;
    point[1..33].copy_from_slice(x);
    point[33..].copy_from_slice(y);
    ParsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point).map_err(|_| CeremonyError::PublicKey)?;
    Ok(point)
}

/// The credential that a registration attests.
#[derive(Debug)]
struct AttestedCredential {
    credential_id: Vec<u8>,
    /// The raw COSE key bytes, as stored.
    public_key_cose: Vec<u8>,
}

#[derive(Debug)]
struct AuthenticatorData {
    rp_id_hash: [u8; 32],
    flags: u8,
    sign_count: u32,
    attested: Option<AttestedCredential>,
}

/// Parse authenticator data: the relying party id hash, the flags, the
/// counter, the attested credential when the AT flag is set, and the
/// extensions map when the ED flag is set. Nothing may follow.
fn parse_authenticator_data(bytes: &[u8]) -> Result<AuthenticatorData, CeremonyError> {
    let mut reader = CborReader::new(bytes);
    let rp_id_hash = reader.fixed::<32>()?;
    let flags = reader.byte()?;
    let sign_count = u32::from_be_bytes(reader.fixed()?);
    let attested = if flags & FLAG_ATTESTED_CREDENTIAL != 0 {
        reader.take(16)?;
        let length = usize::from(u16::from_be_bytes(reader.fixed()?));
        if !(MIN_CREDENTIAL_ID_BYTES..=MAX_CREDENTIAL_ID_BYTES).contains(&length) {
            return Err(CeremonyError::CredentialId);
        }
        let credential_id = reader.take(length)?.to_vec();
        let start = reader.position;
        let cose = reader.item(0)?;
        cose_point(&cose)?;
        Some(AttestedCredential {
            credential_id,
            public_key_cose: bytes[start..reader.position].to_vec(),
        })
    } else {
        None
    };
    if flags & FLAG_EXTENSIONS != 0 && !matches!(reader.item(0)?, Cbor::Map(_)) {
        return Err(CeremonyError::Cbor);
    }
    if reader.remaining() != 0 {
        return Err(CeremonyError::Cbor);
    }
    Ok(AuthenticatorData {
        rp_id_hash,
        flags,
        sign_count,
        attested,
    })
}

/// The relying party id hash and the user-present and user-verified flags.
fn check_relying_party(
    data: &AuthenticatorData,
    settings: &WebAuthnSettings,
) -> Result<(), CeremonyError> {
    if data.rp_id_hash[..] != Sha256::digest(settings.rp_id.as_bytes())[..] {
        return Err(CeremonyError::RelyingParty);
    }
    if data.flags & FLAG_USER_PRESENT == 0 {
        return Err(CeremonyError::UserPresence);
    }
    if data.flags & FLAG_USER_VERIFIED == 0 {
        return Err(CeremonyError::UserVerification);
    }
    Ok(())
}

/// The key that a verified registration stores.
#[derive(Debug)]
struct RegisteredKey {
    public_key_cose: Vec<u8>,
    sign_count: u32,
}

fn verify_registration(
    settings: &WebAuthnSettings,
    challenge: &[u8],
    credential_id: &[u8],
    client_data_json: &[u8],
    attestation_object: &[u8],
) -> Result<RegisteredKey, CeremonyError> {
    check_client_data(
        client_data_json,
        "webauthn.create",
        challenge,
        &settings.origin,
    )?;
    let attestation = decode_cbor(attestation_object)?;
    let shaped = matches!(attestation.text_key("fmt"), Some(Cbor::Text(_)))
        && matches!(attestation.text_key("attStmt"), Some(Cbor::Map(_)));
    let Some(Cbor::Bytes(auth_data)) = attestation.text_key("authData") else {
        return Err(CeremonyError::Attestation);
    };
    if !shaped {
        return Err(CeremonyError::Attestation);
    }
    let data = parse_authenticator_data(auth_data)?;
    check_relying_party(&data, settings)?;
    let attested = data.attested.ok_or(CeremonyError::AttestedCredential)?;
    if attested.credential_id != credential_id {
        return Err(CeremonyError::CredentialId);
    }
    Ok(RegisteredKey {
        public_key_cose: attested.public_key_cose,
        sign_count: data.sign_count,
    })
}

/// An assertion with its fields decoded.
struct DecodedAssertion {
    credential_id: Vec<u8>,
    client_data_json: Vec<u8>,
    authenticator_data: Vec<u8>,
    signature: Vec<u8>,
    user_handle: Option<Vec<u8>>,
}

impl DecodedAssertion {
    fn decode(assertion: &WebAuthnAssertion) -> Result<Self, CeremonyError> {
        let user_handle = assertion
            .user_handle
            .as_deref()
            .filter(|handle| !handle.is_empty())
            .map(decode_field)
            .transpose()?;
        Ok(Self {
            credential_id: decode_field(&assertion.credential_id)?,
            client_data_json: decode_field(&assertion.client_data_json)?,
            authenticator_data: decode_field(&assertion.authenticator_data)?,
            signature: decode_field(&assertion.signature)?,
            user_handle,
        })
    }
}

/// Verify an assertion against the stored key and counter; the new counter.
fn verify_assertion(
    settings: &WebAuthnSettings,
    challenge: &[u8],
    public_key_cose: &[u8],
    stored_count: i64,
    assertion: &DecodedAssertion,
) -> Result<i64, CeremonyError> {
    check_client_data(
        &assertion.client_data_json,
        "webauthn.get",
        challenge,
        &settings.origin,
    )?;
    let data = parse_authenticator_data(&assertion.authenticator_data)?;
    check_relying_party(&data, settings)?;
    let point = cose_point(&decode_cbor(public_key_cose)?)?;
    let mut message = Vec::with_capacity(assertion.authenticator_data.len() + 32);
    message.extend_from_slice(&assertion.authenticator_data);
    message.extend_from_slice(&Sha256::digest(&assertion.client_data_json));
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point)
        .verify(&message, &assertion.signature)
        .map_err(|_| CeremonyError::Signature)?;
    let new_count = i64::from(data.sign_count);
    // An authenticator without a counter always sends 0; one with a counter
    // must send a larger value each time, or it may be a clone.
    if (stored_count != 0 || new_count != 0) && new_count <= stored_count {
        return Err(CeremonyError::Counter);
    }
    Ok(new_count)
}

/// The checks of a registration ceremony without the database: the same
/// checks that `register/finish` runs after it consumes its challenge. The
/// fields are base64url as the client sends them. The stored COSE key and
/// the authenticator's counter.
pub fn check_registration(
    settings: &WebAuthnSettings,
    challenge: &[u8],
    credential_id: &str,
    client_data_json: &str,
    attestation_object: &str,
) -> Result<(Vec<u8>, u32), CeremonyError> {
    let key = verify_registration(
        settings,
        challenge,
        &decode_field(credential_id)?,
        &decode_field(client_data_json)?,
        &decode_field(attestation_object)?,
    )?;
    Ok((key.public_key_cose, key.sign_count))
}

/// The checks of a step-up assertion without the database: the same checks
/// that [`require_step_up`] runs after it consumes the challenge and locks
/// the credential. The new counter.
pub fn check_assertion(
    settings: &WebAuthnSettings,
    challenge: &[u8],
    public_key_cose: &[u8],
    stored_count: i64,
    assertion: &WebAuthnAssertion,
) -> Result<i64, CeremonyError> {
    let decoded = DecodedAssertion::decode(assertion)?;
    verify_assertion(settings, challenge, public_key_cose, stored_count, &decoded)
}

// ---- storage ---------------------------------------------------------------------

/// True when the user has at least one passkey that is not revoked.
pub async fn has_active_credential(
    conn: &mut PgConnection,
    user_id: Uuid,
) -> Result<bool, ApiError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public.desk_webauthn_credentials \
         WHERE user_id = $1 AND revoked_at IS NULL)",
    )
    .bind(user_id)
    .fetch_one(conn)
    .await
    .map_err(database)
}

/// The credential ids of the user's active passkeys, oldest first.
async fn active_credential_ids(
    conn: &mut PgConnection,
    user_id: Uuid,
) -> Result<Vec<Vec<u8>>, ApiError> {
    sqlx::query_scalar(
        "SELECT credential_id FROM public.desk_webauthn_credentials \
         WHERE user_id = $1 AND revoked_at IS NULL ORDER BY created_at, id",
    )
    .bind(user_id)
    .fetch_all(conn)
    .await
    .map_err(database)
}

/// Store a new challenge for `purpose` and `target_id`; its id and bytes.
/// The authenticated transaction holds the user's row, so the open
/// challenge count cannot race.
async fn create_challenge(
    conn: &mut PgConnection,
    user_id: Uuid,
    purpose: StepUpPurpose,
    target_id: &str,
) -> Result<(Uuid, Vec<u8>), ApiError> {
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.desk_webauthn_challenges \
         WHERE user_id = $1 AND used_at IS NULL AND expires_at > now()",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(database)?;
    if open >= MAX_OPEN_CHALLENGES {
        return Err(refusal(
            StatusCode::TOO_MANY_REQUESTS,
            "WEBAUTHN_CHALLENGE_LIMIT",
            "Too many passkey checks are open. Wait one minute and try again.",
        ));
    }
    let mut challenge = vec![0u8; CHALLENGE_BYTES];
    getrandom::fill(&mut challenge).map_err(|_| ApiError::internal())?;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO public.desk_webauthn_challenges \
         (id, user_id, purpose, target_digest, challenge, expires_at) \
         VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6::double precision))",
    )
    .bind(id)
    .bind(user_id)
    .bind(purpose.as_str())
    .bind(target_digest(target_id))
    .bind(challenge.as_slice())
    .bind(CHALLENGE_TTL_SECONDS as f64)
    .execute(&mut *conn)
    .await
    .map_err(database)?;
    Ok((id, challenge))
}

/// End every unfinished registration ceremony of the user, so that none
/// can finish later. The caller holds the user's row lock (the
/// authenticated transaction) and calls this when a passkey is enrolled or
/// revoked: a ceremony that started under the earlier set of passkeys, for
/// example a second start while the account had none, must not add a passkey
/// without the step-up that the new set requires.
async fn expire_registration_challenges(
    conn: &mut PgConnection,
    user_id: Uuid,
) -> Result<(), ApiError> {
    sqlx::query(
        "UPDATE public.desk_webauthn_challenges SET used_at = now() \
         WHERE user_id = $1 AND purpose = $2 AND target_digest = $3 AND used_at IS NULL",
    )
    .bind(user_id)
    .bind(StepUpPurpose::Register.as_str())
    .bind(target_digest(REGISTER_TARGET))
    .execute(conn)
    .await
    .map_err(database)?;
    Ok(())
}

/// Consume one open challenge of this user, purpose and target; its bytes.
async fn consume_challenge(
    conn: &mut PgConnection,
    challenge_id: Uuid,
    user_id: Uuid,
    purpose: StepUpPurpose,
    target_id: &str,
) -> Result<Vec<u8>, ApiError> {
    let challenge: Option<Vec<u8>> = sqlx::query_scalar(
        "UPDATE public.desk_webauthn_challenges SET used_at = now() \
         WHERE id = $1 AND user_id = $2 AND purpose = $3 AND target_digest = $4 \
         AND used_at IS NULL AND expires_at > now() RETURNING challenge",
    )
    .bind(challenge_id)
    .bind(user_id)
    .bind(purpose.as_str())
    .bind(target_digest(target_id))
    .fetch_optional(conn)
    .await
    .map_err(database)?;
    challenge.ok_or_else(challenge_invalid)
}

/// Require a passkey assertion for `purpose` and `target_id` when the user
/// has an active passkey. Runs in the caller's READ WRITE transaction: the
/// challenge is consumed and the counter is advanced only if that
/// transaction commits.
pub async fn require_step_up(
    conn: &mut PgConnection,
    settings: Option<&WebAuthnSettings>,
    user_id: Uuid,
    purpose: StepUpPurpose,
    target_id: &str,
    assertion: Option<&WebAuthnAssertion>,
) -> Result<StepUp, ApiError> {
    if !has_active_credential(&mut *conn, user_id).await? {
        return Ok(StepUp::NotRequired);
    }
    let settings = settings.ok_or_else(unavailable)?;
    let assertion = assertion.ok_or_else(required)?;
    let decoded = DecodedAssertion::decode(assertion).map_err(|_| assertion_invalid())?;
    let challenge = consume_challenge(
        &mut *conn,
        assertion.challenge_id,
        user_id,
        purpose,
        target_id,
    )
    .await?;
    let row = sqlx::query(
        "SELECT id, public_key_cose, sign_count FROM public.desk_webauthn_credentials \
         WHERE credential_id = $1 AND user_id = $2 AND revoked_at IS NULL FOR UPDATE",
    )
    .bind(decoded.credential_id.as_slice())
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(database)?
    .ok_or_else(assertion_invalid)?;
    let id: Uuid = row.try_get("id").map_err(database)?;
    let public_key_cose: Vec<u8> = row.try_get("public_key_cose").map_err(database)?;
    let stored_count: i64 = row.try_get("sign_count").map_err(database)?;
    if let Some(handle) = &decoded.user_handle
        && handle.as_slice() != user_id.as_bytes()
    {
        return Err(assertion_invalid());
    }
    let new_count = verify_assertion(
        settings,
        &challenge,
        &public_key_cose,
        stored_count,
        &decoded,
    )
    .map_err(|_| assertion_invalid())?;
    sqlx::query(
        "UPDATE public.desk_webauthn_credentials SET sign_count = $2, last_used_at = now() \
         WHERE id = $1",
    )
    .bind(id)
    .bind(new_count)
    .execute(&mut *conn)
    .await
    .map_err(database)?;
    Ok(StepUp::Verified { credential_id: id })
}

// ---- routes ----------------------------------------------------------------------

pub fn user_routes() -> Router<DeskRuntime> {
    Router::new()
        .route(REGISTER_START, post(register_start))
        .route(REGISTER_FINISH, post(register_finish))
        .route(CREDENTIALS, get(list_credentials))
        .route(CREDENTIAL, delete(revoke_credential))
        .route(STEP_UP_START, post(step_up_start))
}

/// A body that may carry a step-up assertion.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AssertionBody {
    #[serde(default)]
    webauthn_assertion: Option<WebAuthnAssertion>,
}

/// An optional JSON body: an empty body is the default value.
async fn optional_body<T: DeserializeOwned + Default>(request: Request) -> Result<T, ApiError> {
    let bytes = to_bytes(request.into_body(), BODY_BYTES)
        .await
        .map_err(|_| invalid_request("The body is too large."))?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| invalid_request("The body does not match the request schema."))
}

fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn credential_descriptors(ids: &[Vec<u8>]) -> Vec<Value> {
    ids.iter()
        .map(|id| json!({"id": encode(id), "type": "public-key"}))
        .collect()
}

async fn register_start(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = optional_body::<AssertionBody>(request).await;
    let settings = WebAuthnSettings::from_app(&runtime.app);
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        REGISTER_START,
        Gate::ActiveTrader,
        move |tx| Box::pin(register_start_in(tx, parsed, settings)),
    )
    .await;
    respond(result)
}

async fn register_start_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<AssertionBody, ApiError>,
    settings: Option<WebAuthnSettings>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let request = parsed?;
    let settings = settings.ok_or_else(unavailable)?;
    let conn = tx.connection();
    let existing = active_credential_ids(&mut *conn, actor.user_id).await?;
    if existing.len() >= MAX_CREDENTIALS {
        return Err(conflict(
            "WEBAUTHN_CREDENTIAL_LIMIT",
            "Remove a passkey before you add another one.",
        ));
    }
    // A stolen session must not add an attacker's passkey: a user who has a
    // passkey signs the addition with it.
    if !existing.is_empty() {
        require_step_up(
            &mut *conn,
            Some(&settings),
            actor.user_id,
            StepUpPurpose::Register,
            ADD_CREDENTIAL_TARGET,
            request.webauthn_assertion.as_ref(),
        )
        .await?;
    }
    let email: String = sqlx::query_scalar("SELECT email::text FROM public.users WHERE id = $1")
        .bind(actor.user_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(database)?;
    let (challenge_id, challenge) = create_challenge(
        &mut *conn,
        actor.user_id,
        StepUpPurpose::Register,
        REGISTER_TARGET,
    )
    .await?;
    Ok(json!({
        "challenge_id": challenge_id,
        "options": {
            "challenge": encode(&challenge),
            "rp": {"id": settings.rp_id, "name": RP_NAME},
            "user": {
                "id": encode(actor.user_id.as_bytes()),
                "name": email,
                "displayName": email,
            },
            "pubKeyCredParams": [{"type": "public-key", "alg": COSE_ES256}],
            "timeout": CHALLENGE_TTL_SECONDS * 1_000,
            "excludeCredentials": credential_descriptors(&existing),
            "authenticatorSelection": {
                "residentKey": "preferred",
                "userVerification": "required",
            },
            "attestation": "none",
        },
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistrationCredential {
    credential_id: String,
    client_data_json: String,
    attestation_object: String,
    #[serde(default)]
    transports: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterFinishBody {
    challenge_id: Uuid,
    label: String,
    credential: RegistrationCredential,
}

async fn register_finish(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<RegisterFinishBody>(request).await;
    let settings = WebAuthnSettings::from_app(&runtime.app);
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        REGISTER_FINISH,
        Gate::ActiveTrader,
        move |tx| Box::pin(register_finish_in(tx, parsed, settings)),
    )
    .await;
    created(result)
}

async fn register_finish_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<RegisterFinishBody, ApiError>,
    settings: Option<WebAuthnSettings>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let finish = parsed?;
    let settings = settings.ok_or_else(unavailable)?;
    if !is_bounded_text(&finish.label, MAX_LABEL_CHARS) {
        return Err(invalid_request("A passkey label has 1 to 120 characters."));
    }
    let transports_bounded = finish.credential.transports.len() <= MAX_TRANSPORTS
        && finish
            .credential
            .transports
            .iter()
            .all(|transport| is_bounded_text(transport, 32));
    if !transports_bounded {
        return Err(invalid_request("The passkey transports are invalid."));
    }
    let credential = &finish.credential;
    let decoded = (
        decode_field(&credential.credential_id),
        decode_field(&credential.client_data_json),
        decode_field(&credential.attestation_object),
    );
    let (Ok(credential_id), Ok(client_data_json), Ok(attestation_object)) = decoded else {
        return Err(registration_invalid());
    };
    let conn = tx.connection();
    if active_credential_ids(&mut *conn, actor.user_id)
        .await?
        .len()
        >= MAX_CREDENTIALS
    {
        return Err(conflict(
            "WEBAUTHN_CREDENTIAL_LIMIT",
            "Remove a passkey before you add another one.",
        ));
    }
    let challenge = consume_challenge(
        &mut *conn,
        finish.challenge_id,
        actor.user_id,
        StepUpPurpose::Register,
        REGISTER_TARGET,
    )
    .await?;
    let key = verify_registration(
        &settings,
        &challenge,
        &credential_id,
        &client_data_json,
        &attestation_object,
    )
    .map_err(|_| registration_invalid())?;
    let label = finish.label.trim().to_owned();
    let sql = format!(
        "INSERT INTO public.desk_webauthn_credentials AS c \
         (id, user_id, credential_id, public_key_cose, sign_count, label) \
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (credential_id) DO NOTHING \
         RETURNING {CREDENTIAL_JSON}"
    );
    let stored: Option<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(Uuid::new_v4())
        .bind(actor.user_id)
        .bind(credential_id.as_slice())
        .bind(key.public_key_cose.as_slice())
        .bind(i64::from(key.sign_count))
        .bind(label.as_str())
        .fetch_optional(&mut *conn)
        .await
        .map_err(database)?;
    let stored = stored.ok_or_else(|| {
        conflict(
            "WEBAUTHN_CREDENTIAL_EXISTS",
            "This passkey is already registered.",
        )
    })?;
    expire_registration_challenges(&mut *conn, actor.user_id).await?;
    let payload = json!({"credential_id": stored["id"], "label": label});
    append_audit(
        &mut *conn,
        user_event(&actor, AuditKind::PasskeyRegistered, payload),
    )
    .await?;
    Ok(json!({"credential": stored}))
}

async fn list_credentials(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        CREDENTIALS,
        Gate::ActiveTrader,
        |tx| Box::pin(list_credentials_in(tx)),
    )
    .await;
    respond(result)
}

async fn list_credentials_in(tx: &mut AuthenticatedTransaction<'_>) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let sql = format!(
        "SELECT {CREDENTIAL_JSON} FROM public.desk_webauthn_credentials c \
         WHERE c.user_id = $1 AND c.revoked_at IS NULL ORDER BY c.created_at DESC, c.id DESC"
    );
    let credentials: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .fetch_all(tx.connection())
        .await
        .map_err(database)?;
    Ok(json!({"credentials": credentials}))
}

async fn revoke_credential(
    State(runtime): State<DeskRuntime>,
    Path(credential_id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let parsed = optional_body::<AssertionBody>(request).await;
    let settings = WebAuthnSettings::from_app(&runtime.app);
    let result = authenticated(
        &runtime,
        &headers,
        "DELETE",
        CREDENTIAL,
        Gate::ActiveTrader,
        move |tx| Box::pin(revoke_credential_in(tx, credential_id, parsed, settings)),
    )
    .await;
    respond(result)
}

async fn revoke_credential_in(
    tx: &mut AuthenticatedTransaction<'_>,
    credential_id: Uuid,
    parsed: Result<AssertionBody, ApiError>,
    settings: Option<WebAuthnSettings>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let request = parsed?;
    let conn = tx.connection();
    let found: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM public.desk_webauthn_credentials \
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL FOR UPDATE",
    )
    .bind(credential_id)
    .bind(actor.user_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(database)?;
    if found.is_none() {
        return Err(not_found(
            "WEBAUTHN_CREDENTIAL_NOT_FOUND",
            "The passkey was not found.",
        ));
    }
    // The removal lowers the protection of every confirmation, so it is
    // signed with a passkey and bound to this one credential.
    let target = format!("{REVOKE_TARGET_PREFIX}{credential_id}");
    require_step_up(
        &mut *conn,
        settings.as_ref(),
        actor.user_id,
        StepUpPurpose::Register,
        &target,
        request.webauthn_assertion.as_ref(),
    )
    .await?;
    let sql = format!(
        "UPDATE public.desk_webauthn_credentials AS c SET revoked_at = now() \
         WHERE c.id = $1 RETURNING {CREDENTIAL_JSON}"
    );
    let revoked: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(credential_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(database)?;
    // An enrollment that this passkey approved must not outlive it.
    expire_registration_challenges(&mut *conn, actor.user_id).await?;
    let payload = json!({"credential_id": credential_id});
    append_audit(
        &mut *conn,
        user_event(&actor, AuditKind::PasskeyRevoked, payload),
    )
    .await?;
    Ok(json!({"revoked": revoked}))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StepUpStartBody {
    purpose: StepUpPurpose,
    target_id: String,
}

async fn step_up_start(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<StepUpStartBody>(request).await;
    let settings = WebAuthnSettings::from_app(&runtime.app);
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        STEP_UP_START,
        Gate::ActiveTrader,
        move |tx| Box::pin(step_up_start_in(tx, parsed, settings)),
    )
    .await;
    respond(result)
}

/// A target is 1 to 200 printable ASCII characters without spaces.
fn is_valid_target(target_id: &str) -> bool {
    (1..=MAX_TARGET_BYTES).contains(&target_id.len())
        && target_id.bytes().all(|byte| byte.is_ascii_graphic())
}

/// True for the challenge that only `register/start` may create. That route
/// requires a step-up from an existing passkey first; a challenge of this
/// purpose and target made by `step-up/start` would let a stolen session
/// finish a registration without one.
fn is_reserved_target(purpose: StepUpPurpose, target_id: &str) -> bool {
    purpose == StepUpPurpose::Register && target_id == REGISTER_TARGET
}

async fn step_up_start_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<StepUpStartBody, ApiError>,
    settings: Option<WebAuthnSettings>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let start = parsed?;
    if !is_valid_target(&start.target_id) {
        return Err(invalid_request(
            "A step-up target has 1 to 200 printable characters.",
        ));
    }
    if is_reserved_target(start.purpose, &start.target_id) {
        return Err(invalid_request(
            "This target belongs to the passkey registration.",
        ));
    }
    let conn = tx.connection();
    let existing = active_credential_ids(&mut *conn, actor.user_id).await?;
    if existing.is_empty() {
        return Err(conflict(
            "WEBAUTHN_NOT_REGISTERED",
            "Register a passkey first.",
        ));
    }
    let settings = settings.ok_or_else(unavailable)?;
    let (challenge_id, challenge) =
        create_challenge(&mut *conn, actor.user_id, start.purpose, &start.target_id).await?;
    Ok(json!({
        "challenge_id": challenge_id,
        "options": {
            "challenge": encode(&challenge),
            "rpId": settings.rp_id,
            "timeout": CHALLENGE_TTL_SECONDS * 1_000,
            "allowCredentials": credential_descriptors(&existing),
            "userVerification": "required",
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair},
    };

    const ORIGIN: &str = "https://desk.example.test";
    const RP_ID: &str = "desk.example.test";

    fn settings() -> WebAuthnSettings {
        WebAuthnSettings {
            rp_id: RP_ID.to_owned(),
            origin: ORIGIN.to_owned(),
        }
    }

    // ---- a small CBOR writer and a software authenticator ----

    fn head(major: u8, value: u64) -> Vec<u8> {
        let major = major << 5;
        match value {
            0..=23 => vec![major | value as u8],
            24..=0xff => vec![major | 24, value as u8],
            0x100..=0xffff => [vec![major | 25], (value as u16).to_be_bytes().to_vec()].concat(),
            _ => [vec![major | 26], (value as u32).to_be_bytes().to_vec()].concat(),
        }
    }

    fn int(value: i64) -> Vec<u8> {
        if value >= 0 {
            head(0, value as u64)
        } else {
            head(1, (-1 - value) as u64)
        }
    }

    fn bytes(value: &[u8]) -> Vec<u8> {
        [head(2, value.len() as u64), value.to_vec()].concat()
    }

    fn text(value: &str) -> Vec<u8> {
        [head(3, value.len() as u64), value.as_bytes().to_vec()].concat()
    }

    fn map(entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
        let mut out = head(5, entries.len() as u64);
        for (key, value) in entries {
            out.extend_from_slice(key);
            out.extend_from_slice(value);
        }
        out
    }

    struct Authenticator {
        key: EcdsaKeyPair,
        credential_id: Vec<u8>,
    }

    impl Authenticator {
        fn new() -> Self {
            Self {
                key: EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING).unwrap(),
                credential_id: vec![7; 32],
            }
        }

        fn cose_key_with(&self, alg: i64) -> Vec<u8> {
            let point: &[u8] = self.key.public_key().as_ref();
            map(&[
                (int(1), int(2)),
                (int(3), int(alg)),
                (int(-1), int(1)),
                (int(-2), bytes(&point[1..33])),
                (int(-3), bytes(&point[33..65])),
            ])
        }

        fn cose_key(&self) -> Vec<u8> {
            self.cose_key_with(COSE_ES256)
        }

        fn auth_data(&self, rp_id: &str, flags: u8, count: u32, cose: Option<&[u8]>) -> Vec<u8> {
            let mut data = Sha256::digest(rp_id.as_bytes()).to_vec();
            data.push(flags);
            data.extend_from_slice(&count.to_be_bytes());
            if let Some(cose) = cose {
                data.extend_from_slice(&[0u8; 16]);
                data.extend_from_slice(&(self.credential_id.len() as u16).to_be_bytes());
                data.extend_from_slice(&self.credential_id);
                data.extend_from_slice(cose);
            }
            data
        }

        fn attestation(&self, auth_data: &[u8]) -> Vec<u8> {
            map(&[
                (text("fmt"), text("none")),
                (text("attStmt"), map(&[])),
                (text("authData"), bytes(auth_data)),
            ])
        }

        fn sign(&self, auth_data: &[u8], client_data: &[u8]) -> Vec<u8> {
            let mut message = auth_data.to_vec();
            message.extend_from_slice(&Sha256::digest(client_data));
            self.key
                .sign(&SystemRandom::new(), &message)
                .unwrap()
                .as_ref()
                .to_vec()
        }
    }

    fn client_data(kind: &str, challenge: &[u8], origin: &str) -> Vec<u8> {
        json!({"type": kind, "challenge": encode(challenge), "origin": origin, "crossOrigin": false})
            .to_string()
            .into_bytes()
    }

    const FLAGS: u8 = FLAG_USER_PRESENT | FLAG_USER_VERIFIED;
    const CHALLENGE: [u8; 32] = [9; 32];

    fn assertion(
        authenticator: &Authenticator,
        rp_id: &str,
        flags: u8,
        count: u32,
        client: Vec<u8>,
    ) -> DecodedAssertion {
        let authenticator_data = authenticator.auth_data(rp_id, flags, count, None);
        let signature = authenticator.sign(&authenticator_data, &client);
        DecodedAssertion {
            credential_id: authenticator.credential_id.clone(),
            client_data_json: client,
            authenticator_data,
            signature,
            user_handle: None,
        }
    }

    fn verify(
        authenticator: &Authenticator,
        stored: i64,
        decoded: &DecodedAssertion,
    ) -> Result<i64, CeremonyError> {
        verify_assertion(
            &settings(),
            &CHALLENGE,
            &authenticator.cose_key(),
            stored,
            decoded,
        )
    }

    #[test]
    fn settings_need_https_and_a_relying_party_that_covers_the_host() {
        let derived =
            WebAuthnSettings::resolve(Some("https://App.Example.test/m/desk"), None).unwrap();
        assert_eq!(derived.origin, "https://app.example.test");
        assert_eq!(derived.rp_id, "app.example.test");
        let suffix =
            WebAuthnSettings::resolve(Some("https://app.example.test:8443"), Some("example.test"))
                .unwrap();
        assert_eq!(suffix.origin, "https://app.example.test:8443");
        assert_eq!(suffix.rp_id, "example.test");
        assert!(WebAuthnSettings::resolve(Some("http://app.example.test"), None).is_none());
        assert!(
            WebAuthnSettings::resolve(Some("https://app.example.test"), Some("other.test"))
                .is_none()
        );
        assert!(
            WebAuthnSettings::resolve(Some("https://badexample.test"), Some("example.test"))
                .is_none()
        );
        assert!(WebAuthnSettings::resolve(None, Some("example.test")).is_none());
    }

    #[test]
    fn purposes_use_the_schema_spelling_and_targets_are_hashed() {
        for purpose in StepUpPurpose::ALL {
            assert_eq!(StepUpPurpose::parse(purpose.as_str()), Some(purpose));
        }
        let parsed: StepUpPurpose = serde_json::from_value(json!("confirm_ladder")).unwrap();
        assert_eq!(parsed, StepUpPurpose::ConfirmLadder);
        assert!(serde_json::from_value::<StepUpPurpose>(json!("revoke")).is_err());
        let digest = target_digest("revoke-credential:1");
        assert_eq!(digest.len(), 64);
        assert_ne!(digest, target_digest("revoke-credential:2"));
        assert!(is_valid_target("create-mandate:abc"));
        assert!(!is_valid_target("two words"));
        assert!(!is_valid_target(""));
    }

    #[test]
    fn a_software_registration_is_accepted() {
        let authenticator = Authenticator::new();
        let cose = authenticator.cose_key();
        let auth_data =
            authenticator.auth_data(RP_ID, FLAGS | FLAG_ATTESTED_CREDENTIAL, 0, Some(&cose));
        let client = client_data("webauthn.create", &CHALLENGE, ORIGIN);
        let key = verify_registration(
            &settings(),
            &CHALLENGE,
            &authenticator.credential_id,
            &client,
            &authenticator.attestation(&auth_data),
        )
        .unwrap();
        assert_eq!(key.public_key_cose, cose);
        assert_eq!(key.sign_count, 0);
    }

    #[test]
    fn a_registration_refuses_a_wrong_ceremony_or_credential() {
        let authenticator = Authenticator::new();
        let cose = authenticator.cose_key();
        let attested = FLAGS | FLAG_ATTESTED_CREDENTIAL;
        let auth_data = authenticator.auth_data(RP_ID, attested, 0, Some(&cose));
        let attestation = authenticator.attestation(&auth_data);
        let register = |client: &[u8], credential_id: &[u8], object: &[u8]| {
            verify_registration(&settings(), &CHALLENGE, credential_id, client, object).unwrap_err()
        };
        let id = authenticator.credential_id.clone();
        let get = client_data("webauthn.get", &CHALLENGE, ORIGIN);
        assert_eq!(register(&get, &id, &attestation), CeremonyError::ClientType);
        let other_origin = client_data("webauthn.create", &CHALLENGE, "https://evil.test");
        assert_eq!(
            register(&other_origin, &id, &attestation),
            CeremonyError::Origin
        );
        let other_challenge = client_data("webauthn.create", &[1; 32], ORIGIN);
        assert_eq!(
            register(&other_challenge, &id, &attestation),
            CeremonyError::Challenge
        );
        let create = client_data("webauthn.create", &CHALLENGE, ORIGIN);
        assert_eq!(
            register(&create, &[8; 32], &attestation),
            CeremonyError::CredentialId
        );
        let no_credential =
            authenticator.attestation(&authenticator.auth_data(RP_ID, FLAGS, 0, None));
        assert_eq!(
            register(&create, &id, &no_credential),
            CeremonyError::AttestedCredential
        );
        let unverified = authenticator.attestation(&authenticator.auth_data(
            RP_ID,
            FLAG_USER_PRESENT | FLAG_ATTESTED_CREDENTIAL,
            0,
            Some(&cose),
        ));
        assert_eq!(
            register(&create, &id, &unverified),
            CeremonyError::UserVerification
        );
        let cross = json!({"type": "webauthn.create", "challenge": encode(&CHALLENGE),
            "origin": ORIGIN, "crossOrigin": true})
        .to_string()
        .into_bytes();
        assert_eq!(
            register(&cross, &id, &attestation),
            CeremonyError::CrossOrigin
        );
    }

    #[test]
    fn only_es256_p256_cose_keys_are_accepted() {
        let authenticator = Authenticator::new();
        let rs256 = decode_cbor(&authenticator.cose_key_with(-257)).unwrap();
        assert_eq!(cose_point(&rs256), Err(CeremonyError::PublicKey));
        let es256 = decode_cbor(&authenticator.cose_key()).unwrap();
        let point = cose_point(&es256).unwrap();
        let expected: &[u8] = authenticator.key.public_key().as_ref();
        assert_eq!(point.as_slice(), expected);
        let off_curve = map(&[
            (int(1), int(2)),
            (int(3), int(-7)),
            (int(-1), int(1)),
            (int(-2), bytes(&[1; 32])),
            (int(-3), bytes(&[2; 32])),
        ]);
        assert_eq!(
            cose_point(&decode_cbor(&off_curve).unwrap()),
            Err(CeremonyError::PublicKey)
        );
    }

    #[test]
    fn a_valid_assertion_returns_the_new_counter() {
        let authenticator = Authenticator::new();
        let client = client_data("webauthn.get", &CHALLENGE, ORIGIN);
        let decoded = assertion(&authenticator, RP_ID, FLAGS, 5, client);
        assert_eq!(verify(&authenticator, 4, &decoded), Ok(5));
        let counterless = assertion(
            &authenticator,
            RP_ID,
            FLAGS,
            0,
            client_data("webauthn.get", &CHALLENGE, ORIGIN),
        );
        assert_eq!(verify(&authenticator, 0, &counterless), Ok(0));
    }

    #[test]
    fn an_assertion_for_another_ceremony_or_relying_party_is_refused() {
        let authenticator = Authenticator::new();
        let create = client_data("webauthn.create", &CHALLENGE, ORIGIN);
        let decoded = assertion(&authenticator, RP_ID, FLAGS, 1, create);
        assert_eq!(
            verify(&authenticator, 0, &decoded),
            Err(CeremonyError::ClientType)
        );
        let get = client_data("webauthn.get", &CHALLENGE, ORIGIN);
        let decoded = assertion(&authenticator, "other.test", FLAGS, 1, get);
        assert_eq!(
            verify(&authenticator, 0, &decoded),
            Err(CeremonyError::RelyingParty)
        );
        let wrong_challenge = client_data("webauthn.get", &[3; 32], ORIGIN);
        let decoded = assertion(&authenticator, RP_ID, FLAGS, 1, wrong_challenge);
        assert_eq!(
            verify(&authenticator, 0, &decoded),
            Err(CeremonyError::Challenge)
        );
    }

    #[test]
    fn an_assertion_without_presence_or_verification_is_refused() {
        let authenticator = Authenticator::new();
        let get = || client_data("webauthn.get", &CHALLENGE, ORIGIN);
        let unverified = assertion(&authenticator, RP_ID, FLAG_USER_PRESENT, 1, get());
        assert_eq!(
            verify(&authenticator, 0, &unverified),
            Err(CeremonyError::UserVerification)
        );
        let absent = assertion(&authenticator, RP_ID, FLAG_USER_VERIFIED, 1, get());
        assert_eq!(
            verify(&authenticator, 0, &absent),
            Err(CeremonyError::UserPresence)
        );
    }

    #[test]
    fn a_counter_that_does_not_increase_is_refused() {
        let authenticator = Authenticator::new();
        let get = || client_data("webauthn.get", &CHALLENGE, ORIGIN);
        let same = assertion(&authenticator, RP_ID, FLAGS, 7, get());
        assert_eq!(
            verify(&authenticator, 7, &same),
            Err(CeremonyError::Counter)
        );
        let back = assertion(&authenticator, RP_ID, FLAGS, 3, get());
        assert_eq!(
            verify(&authenticator, 7, &back),
            Err(CeremonyError::Counter)
        );
        let reset = assertion(&authenticator, RP_ID, FLAGS, 0, get());
        assert_eq!(
            verify(&authenticator, 7, &reset),
            Err(CeremonyError::Counter)
        );
    }

    #[test]
    fn a_changed_signature_or_another_key_is_refused() {
        let authenticator = Authenticator::new();
        let mut decoded = assertion(
            &authenticator,
            RP_ID,
            FLAGS,
            1,
            client_data("webauthn.get", &CHALLENGE, ORIGIN),
        );
        let last = decoded.signature.len() - 1;
        decoded.signature[last] ^= 0x01;
        assert_eq!(
            verify(&authenticator, 0, &decoded),
            Err(CeremonyError::Signature)
        );
        let signed_by_other = assertion(
            &Authenticator::new(),
            RP_ID,
            FLAGS,
            1,
            client_data("webauthn.get", &CHALLENGE, ORIGIN),
        );
        assert_eq!(
            verify(&authenticator, 0, &signed_by_other),
            Err(CeremonyError::Signature)
        );
    }

    #[test]
    fn cbor_is_bounded_and_definite() {
        assert_eq!(decode_cbor(&int(-7)), Ok(Cbor::Integer(-7)));
        assert_eq!(
            decode_cbor(&text("authData")),
            Ok(Cbor::Text("authData".to_owned()))
        );
        // A tag, an indefinite-length map and a float are refused.
        assert_eq!(decode_cbor(&[0xc0, 0x00]), Err(CeremonyError::Cbor));
        assert_eq!(decode_cbor(&[0xbf, 0xff]), Err(CeremonyError::Cbor));
        assert_eq!(decode_cbor(&[0xf9, 0x00, 0x00]), Err(CeremonyError::Cbor));
        // A length beyond the input, trailing bytes and a duplicate key.
        assert_eq!(
            decode_cbor(&[0x5a, 0xff, 0xff, 0xff, 0xff]),
            Err(CeremonyError::Cbor)
        );
        assert_eq!(decode_cbor(&[0x01, 0x02]), Err(CeremonyError::Cbor));
        let duplicate = map(&[(int(1), int(2)), (int(1), int(3))]);
        assert_eq!(decode_cbor(&duplicate), Err(CeremonyError::Cbor));
        // Eight nested arrays pass, nine do not.
        let nested = |depth: usize| {
            let mut out = vec![0x81; depth];
            out.push(0x00);
            out
        };
        assert!(decode_cbor(&nested(8)).is_ok());
        assert_eq!(decode_cbor(&nested(9)), Err(CeremonyError::Cbor));
        assert_eq!(decode_field("a+b/"), Err(CeremonyError::Encoding));
        assert_eq!(decode_field("AQ=="), Err(CeremonyError::Encoding));
        assert_eq!(decode_field("AQ"), Ok(vec![1]));
        let too_long = "A".repeat(MAX_ENCODED_CHARS + 1);
        assert_eq!(decode_field(&too_long), Err(CeremonyError::Encoding));
    }

    #[test]
    fn a_step_up_cannot_mint_the_registration_challenge() {
        assert!(is_reserved_target(StepUpPurpose::Register, REGISTER_TARGET));
        assert!(!is_reserved_target(
            StepUpPurpose::Register,
            ADD_CREDENTIAL_TARGET
        ));
        assert!(!is_reserved_target(
            StepUpPurpose::Register,
            "revoke-credential:00000000-0000-0000-0000-000000000001"
        ));
        assert!(!is_reserved_target(
            StepUpPurpose::ConfirmProposal,
            REGISTER_TARGET
        ));
    }
}
