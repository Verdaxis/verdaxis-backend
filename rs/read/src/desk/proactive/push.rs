//! Web Push for the proactive desk.
//!
//! A browser subscribes with its push service endpoint and its two message
//! keys (`p256dh`, `auth`). A notice to a user is sent to each active
//! subscription of the user:
//!
//! * the payload is encrypted with `aes128gcm` (RFC 8291 over RFC 8188): an
//!   ephemeral P-256 key agreement with the browser key, HKDF-SHA256 key
//!   derivation and one AES-128-GCM record. The push service never sees the
//!   notice text;
//! * the request carries a VAPID token (RFC 8292): an ES256 JWT for the
//!   endpoint origin, signed with `DESK_VAPID_PRIVATE_KEY`;
//! * an answer of 404 or 410 means that the subscription is gone, so it is
//!   revoked and gets no later notice.
//!
//! The production sender refuses an endpoint that is not an `https` host name
//! and a host name that resolves to a loopback, private, link-local or other
//! non-public address, so a subscription cannot make the server call an
//! internal service. It follows no redirect and uses no proxy.
//!
//! A sign-out, a password reset and an account cutoff revoke subscriptions.
//! Messages already in transit carry a binding the worker can compare with
//! the current registration, including after a shared browser changes users.
use std::{
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use aws_lc_rs::{
    aead, agreement, hmac,
    rand::SystemRandom,
    signature::{self, EcdsaKeyPair},
};
use axum::{
    Router,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use url::{Host, Url};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    ApiError, AppState,
    auth::AuthenticatedTransaction,
    desk::{
        DeskActor, DeskRole,
        audit::AuditKind,
        not_found,
        orchestrator::DeskRuntime,
        profile, refusal,
        routes::{
            Gate, append_audit, authenticated, body, created, desk_actor, respond, user_event,
        },
        triggers::{self, TriggerKind},
        watches,
    },
    runtime::desk_config::DeskOptions,
};

pub const VAPID_KEY: &str = "/api/desk/push/vapid-key";
pub const SUBSCRIPTIONS: &str = "/api/desk/push/subscriptions";
pub const SUBSCRIPTION: &str = "/api/desk/push/subscriptions/{subscription_id}";
/// The contact of the application server in every VAPID token.
pub const VAPID_SUBJECT: &str = "mailto:desk@verdaxis.exchange";

/// A VAPID token is valid for 12 hours; RFC 8292 allows at most 24.
const VAPID_TOKEN_SECONDS: i64 = 12 * 60 * 60;
/// The length of an uncompressed P-256 point: `0x04 || X || Y`.
const PUBLIC_KEY_BYTES: usize = 65;
/// The length of a P-256 private scalar.
const PRIVATE_KEY_BYTES: usize = 32;
const UNCOMPRESSED_POINT_TAG: u8 = 0x04;
/// The length of the browser's authentication secret.
const AUTH_SECRET_BYTES: usize = 16;
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 12;
const CONTENT_KEY_BYTES: usize = 16;
/// HKDF-SHA256 output length of the combined input keying material.
const IKM_BYTES: usize = 32;
const TAG_BYTES: usize = 16;
/// The record size of the one encrypted record. Push services accept a body
/// of at most 4096 bytes.
const RECORD_SIZE: u32 = 4096;
/// `salt (16) || record size (4) || key id length (1) || key id (65)`.
const HEADER_BYTES: usize = SALT_BYTES + 4 + 1 + PUBLIC_KEY_BYTES;
/// The padding delimiter of the last (and only) record.
const LAST_RECORD_DELIMITER: u8 = 0x02;
/// The largest plaintext that fits one 4096-byte message: the header, the
/// delimiter and the AES-GCM tag take the rest.
pub const MAX_PLAINTEXT_BYTES: usize = RECORD_SIZE as usize - HEADER_BYTES - TAG_BYTES - 1;
const KEY_INFO_LABEL: &[u8] = b"WebPush: info\0";
const CEK_INFO: &[u8] = b"Content-Encoding: aes128gcm\0";
const NONCE_INFO: &[u8] = b"Content-Encoding: nonce\0";

/// The most active subscriptions of one user.
const MAX_SUBSCRIPTIONS: i64 = 10;
const MAX_ENDPOINT_CHARS: usize = 2048;
const MAX_USER_AGENT_CHARS: usize = 512;
/// How long a push service may keep an undelivered notice, in seconds.
const PUSH_TTL_SECONDS: u32 = 86_400;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const BEGIN_READ_WRITE: &str = "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE";

const KEY_INVALID: &str = "push_key_invalid";
const AUTH_INVALID: &str = "push_auth_invalid";
const ENCRYPTION_FAILED: &str = "push_encryption_failed";
const ENDPOINT_INVALID: &str = "PUSH_ENDPOINT_INVALID";

// ---- keys -------------------------------------------------------------------------

/// The application server key pair of VAPID. The private scalar is only in
/// the signing key; the decoded copy is zeroized after the key is built.
pub struct VapidKeys {
    key_pair: EcdsaKeyPair,
    /// The public key, base64url without padding: the browser's
    /// `applicationServerKey` and the `k` parameter of each request.
    public_key: String,
}

impl VapidKeys {
    /// The key pair of a base64url public point (65 bytes, uncompressed) and
    /// a base64url private scalar (32 bytes). The two must belong together.
    pub fn from_base64url(public: &str, private: &str) -> Result<Self, &'static str> {
        let public_bytes = decode_base64url(public)
            .filter(|bytes| is_uncompressed_point(bytes))
            .ok_or("desk_vapid_public_key_invalid")?;
        let private_bytes = Zeroizing::new(
            decode_base64url(private)
                .filter(|bytes| bytes.len() == PRIVATE_KEY_BYTES)
                .ok_or("desk_vapid_private_key_invalid")?,
        );
        let key_pair = EcdsaKeyPair::from_private_key_and_public_key(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            private_bytes.as_slice(),
            &public_bytes,
        )
        .map_err(|_| "desk_vapid_keys_mismatch")?;
        Ok(Self {
            key_pair,
            public_key: URL_SAFE_NO_PAD.encode(&public_bytes),
        })
    }

    pub fn public_key(&self) -> &str {
        &self.public_key
    }
}

/// The Web Push sender of this process: the VAPID keys and the transport.
#[derive(Clone)]
pub struct PushService {
    keys: Arc<VapidKeys>,
    sender: Arc<dyn PushSender>,
}

impl PushService {
    /// The service of the deployed settings. `Ok(None)` when either VAPID key
    /// is absent; an error code when a key is rejected or the HTTP client
    /// cannot start. The codes never contain a key.
    pub fn from_options(options: &DeskOptions) -> Result<Option<Self>, &'static str> {
        let (Some(public), Some(private)) = (
            options.vapid_public_key.as_deref(),
            options.vapid_private_key.as_deref(),
        ) else {
            return Ok(None);
        };
        let keys = VapidKeys::from_base64url(public, private)?;
        let sender = HttpPushSender::new()?;
        Ok(Some(Self::new(keys, Arc::new(sender))))
    }

    /// A service with its own transport; tests record the requests.
    pub fn new(keys: VapidKeys, sender: Arc<dyn PushSender>) -> Self {
        Self {
            keys: Arc::new(keys),
            sender,
        }
    }

    pub fn public_key(&self) -> &str {
        self.keys.public_key()
    }
}

// ---- transport ---------------------------------------------------------------------

/// One encrypted notice for one push service endpoint.
pub struct PushRequest {
    pub endpoint: Url,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

/// What the push service answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    /// A 2xx answer: the service accepted the notice.
    Delivered,
    /// 404 or 410: the subscription no longer exists.
    Gone,
    /// Any other answer, a timeout or a refused address.
    Failed,
}

/// The future of one send.
pub type PushFuture<'a> = Pin<Box<dyn Future<Output = PushOutcome> + Send + 'a>>;

/// The transport of a notice. The production sender is [`HttpPushSender`].
pub trait PushSender: Send + Sync {
    fn send(&self, request: PushRequest) -> PushFuture<'_>;
}

/// The outcome of a push service status code.
fn outcome_for(status: u16) -> PushOutcome {
    match status {
        200..=299 => PushOutcome::Delivered,
        404 | 410 => PushOutcome::Gone,
        _ => PushOutcome::Failed,
    }
}

/// The HTTPS sender: no redirect, no proxy, a bounded time and a resolver
/// that accepts only public addresses.
struct HttpPushSender {
    client: reqwest::Client,
}

impl HttpPushSender {
    fn new() -> Result<Self, &'static str> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(SEND_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .https_only(true)
            .dns_resolver(Arc::new(PublicOnlyResolver))
            .user_agent("Verdaxis/1.0 Rust desk push")
            .build()
            .map_err(|_| "desk_push_client_unavailable")?;
        Ok(Self { client })
    }
}

impl PushSender for HttpPushSender {
    fn send(&self, request: PushRequest) -> PushFuture<'_> {
        Box::pin(async move {
            let mut builder = self.client.post(request.endpoint);
            for (name, value) in request.headers {
                builder = builder.header(name, value);
            }
            match builder.body(request.body).send().await {
                Ok(response) => outcome_for(response.status().as_u16()),
                Err(_) => PushOutcome::Failed,
            }
        })
    }
}

/// A resolver that refuses a host name with any non-public address, so a
/// subscription cannot point the sender at an internal service.
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(resolve_public(name.as_str().to_owned()))
    }
}

type ResolveError = Box<dyn std::error::Error + Send + Sync>;

async fn resolve_public(host: String) -> Result<reqwest::dns::Addrs, ResolveError> {
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
    let all_public = addresses
        .iter()
        .all(|address| is_public_address(address.ip()));
    if addresses.is_empty() || !all_public {
        return Err("the push service host has no public address".into());
    }
    let addresses: reqwest::dns::Addrs = Box::new(addresses.into_iter());
    Ok(addresses)
}

/// True for an address on the public internet. Loopback, private, shared
/// (CGNAT), link-local, unique-local, multicast, documentation, reserved and
/// unspecified addresses are refused, also inside an IPv4-mapped address.
fn is_public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => match address.to_ipv4() {
            Some(embedded) => is_public_v4(embedded),
            None => is_public_v6(address),
        },
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let [first, second, third, _] = address.octets();
    let this_network = first == 0;
    let shared = first == 100 && (second & 0xc0) == 64;
    let protocol_assignments = first == 192 && second == 0 && third == 0;
    let benchmarking = first == 198 && (second & 0xfe) == 18;
    let reserved = first >= 240;
    !(address.is_unspecified()
        || address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_broadcast()
        || address.is_documentation()
        || address.is_multicast()
        || this_network
        || shared
        || protocol_assignments
        || benchmarking
        || reserved)
}

fn is_public_v6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    let documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
    let nat64 = segments[0] == 0x0064 && segments[1] == 0xff9b;
    let site_local = (segments[0] & 0xffc0) == 0xfec0;
    !(address.is_unspecified()
        || address.is_loopback()
        || address.is_multicast()
        || address.is_unique_local()
        || address.is_unicast_link_local()
        || site_local
        || documentation
        || nat64)
}

/// Check a push service endpoint: an `https` URL of a public host name on the
/// default port, at most 2048 characters, without user information or a
/// fragment. IP literals, `localhost`, single-label names and the `.local`,
/// `.localhost` and `.internal` names (cloud metadata hosts among them) are
/// refused. The sender's resolver checks the addresses again at send time.
pub fn validate_endpoint(text: &str) -> Result<Url, &'static str> {
    let unsafe_text = text.is_empty()
        || text.len() > MAX_ENDPOINT_CHARS
        || text
            .chars()
            .any(|character| character.is_control() || character.is_whitespace());
    if unsafe_text {
        return Err(ENDPOINT_INVALID);
    }
    let url = Url::parse(text).map_err(|_| ENDPOINT_INVALID)?;
    let plain_https = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.port().is_none_or(|port| port == 443);
    if !plain_https {
        return Err(ENDPOINT_INVALID);
    }
    let Some(Host::Domain(domain)) = url.host() else {
        return Err(ENDPOINT_INVALID);
    };
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let internal = domain == "localhost"
        || !domain.contains('.')
        || [".localhost", ".local", ".internal", ".home.arpa"]
            .iter()
            .any(|suffix| domain.ends_with(suffix));
    if internal {
        return Err(ENDPOINT_INVALID);
    }
    Ok(url)
}

// ---- VAPID -------------------------------------------------------------------------

/// The `Authorization` value of one request: `vapid t=<JWT>, k=<public key>`.
/// The JWT is ES256 with the endpoint origin as `aud`, an expiry 12 hours
/// after `now` and [`VAPID_SUBJECT`] as `sub`.
pub fn vapid_authorization(
    keys: &VapidKeys,
    endpoint: &Url,
    now: DateTime<Utc>,
) -> Result<String, &'static str> {
    let audience = endpoint.origin().ascii_serialization();
    let expires = now
        .timestamp()
        .checked_add(VAPID_TOKEN_SECONDS)
        .ok_or("push_token_time_invalid")?;
    let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = json!({"aud": audience, "exp": expires, "sub": VAPID_SUBJECT});
    let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
    let signing_input = format!("{header}.{claims}");
    let signature = keys
        .key_pair
        .sign(&SystemRandom::new(), signing_input.as_bytes())
        .map_err(|_| "push_token_signature_failed")?;
    let signature = URL_SAFE_NO_PAD.encode(signature.as_ref());
    Ok(format!(
        "vapid t={signing_input}.{signature}, k={}",
        keys.public_key
    ))
}

// ---- payload encryption -----------------------------------------------------------

/// Encrypt `plaintext` for one subscription with a new ephemeral key and a
/// random salt. The result is the whole request body.
pub fn encrypt(
    ua_public: &[u8],
    auth_secret: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let private_key =
        agreement::PrivateKey::generate(&agreement::ECDH_P256).map_err(|_| ENCRYPTION_FAILED)?;
    let mut salt = [0u8; SALT_BYTES];
    aws_lc_rs::rand::fill(&mut salt).map_err(|_| ENCRYPTION_FAILED)?;
    encrypt_with_key(&private_key, ua_public, auth_secret, plaintext, salt)
}

/// [`encrypt`] with a given application server private key and salt, for the
/// RFC 8291 test vector. Never reuse a key and salt pair in production.
pub fn encrypt_with(
    ua_public: &[u8],
    auth_secret: &[u8],
    plaintext: &[u8],
    as_private: &[u8],
    salt: [u8; 16],
) -> Result<Vec<u8>, &'static str> {
    let private_key = agreement::PrivateKey::from_private_key(&agreement::ECDH_P256, as_private)
        .map_err(|_| KEY_INVALID)?;
    encrypt_with_key(&private_key, ua_public, auth_secret, plaintext, salt)
}

fn encrypt_with_key(
    private_key: &agreement::PrivateKey,
    ua_public: &[u8],
    auth_secret: &[u8],
    plaintext: &[u8],
    salt: [u8; SALT_BYTES],
) -> Result<Vec<u8>, &'static str> {
    if !is_uncompressed_point(ua_public) {
        return Err(KEY_INVALID);
    }
    if auth_secret.len() != AUTH_SECRET_BYTES {
        return Err(AUTH_INVALID);
    }
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        return Err("push_payload_too_large");
    }
    let as_public = private_key
        .compute_public_key()
        .map_err(|_| ENCRYPTION_FAILED)?;
    let as_public = as_public.as_ref();
    let ecdh_secret = shared_secret(private_key, ua_public)?;
    let keys = ContentKeys::derive(auth_secret, &ecdh_secret, ua_public, as_public, &salt)?;
    let mut record = Vec::with_capacity(plaintext.len() + 1 + TAG_BYTES);
    record.extend_from_slice(plaintext);
    record.push(LAST_RECORD_DELIMITER);
    keys.key()?
        .seal_in_place_append_tag(keys.nonce()?, aead::Aad::empty(), &mut record)
        .map_err(|_| ENCRYPTION_FAILED)?;
    let mut message = Vec::with_capacity(HEADER_BYTES + record.len());
    message.extend_from_slice(&salt);
    message.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    message.push(PUBLIC_KEY_BYTES as u8);
    message.extend_from_slice(as_public);
    message.extend_from_slice(&record);
    Ok(message)
}

/// The receiving side of [`encrypt`]: the plaintext of a one-record message
/// for the browser key pair whose private scalar is `ua_private`. Tests and
/// operators use it to check a captured message.
pub fn decrypt(
    ua_private: &[u8],
    auth_secret: &[u8],
    message: &[u8],
) -> Result<Vec<u8>, &'static str> {
    if message.len() < HEADER_BYTES + TAG_BYTES + 1 || auth_secret.len() != AUTH_SECRET_BYTES {
        return Err(ENCRYPTION_FAILED);
    }
    let (header, record) = message.split_at(HEADER_BYTES);
    let salt = &header[..SALT_BYTES];
    let key_id_length = header[SALT_BYTES + 4];
    if usize::from(key_id_length) != PUBLIC_KEY_BYTES {
        return Err(ENCRYPTION_FAILED);
    }
    let as_public = &header[SALT_BYTES + 5..];
    let private_key = agreement::PrivateKey::from_private_key(&agreement::ECDH_P256, ua_private)
        .map_err(|_| KEY_INVALID)?;
    let ua_public = private_key
        .compute_public_key()
        .map_err(|_| ENCRYPTION_FAILED)?;
    let ecdh_secret = shared_secret(&private_key, as_public)?;
    let keys = ContentKeys::derive(
        auth_secret,
        &ecdh_secret,
        ua_public.as_ref(),
        as_public,
        salt,
    )?;
    let mut buffer = record.to_vec();
    let opened = keys
        .key()?
        .open_in_place(keys.nonce()?, aead::Aad::empty(), &mut buffer)
        .map_err(|_| ENCRYPTION_FAILED)?;
    // The plaintext ends at the delimiter; zero bytes after it are padding.
    let delimiter = opened
        .iter()
        .rposition(|byte| *byte != 0)
        .ok_or(ENCRYPTION_FAILED)?;
    if opened[delimiter] != LAST_RECORD_DELIMITER {
        return Err(ENCRYPTION_FAILED);
    }
    Ok(opened[..delimiter].to_vec())
}

/// The ECDH shared secret of `private_key` and a peer's uncompressed point.
fn shared_secret(
    private_key: &agreement::PrivateKey,
    peer_public: &[u8],
) -> Result<Zeroizing<Vec<u8>>, &'static str> {
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, peer_public);
    agreement::agree(private_key, peer, KEY_INVALID, |secret| {
        Ok(Zeroizing::new(secret.to_vec()))
    })
}

/// The content encryption key and nonce of one message (RFC 8291 section 3.4
/// and RFC 8188 section 2.2).
struct ContentKeys {
    key: Zeroizing<Vec<u8>>,
    nonce: Zeroizing<Vec<u8>>,
}

impl ContentKeys {
    fn derive(
        auth_secret: &[u8],
        ecdh_secret: &[u8],
        ua_public: &[u8],
        as_public: &[u8],
        salt: &[u8],
    ) -> Result<Self, &'static str> {
        let mut key_info =
            Vec::with_capacity(KEY_INFO_LABEL.len() + ua_public.len() + as_public.len());
        key_info.extend_from_slice(KEY_INFO_LABEL);
        key_info.extend_from_slice(ua_public);
        key_info.extend_from_slice(as_public);
        let ikm = hkdf_sha256(auth_secret, ecdh_secret, &key_info, IKM_BYTES)?;
        Ok(Self {
            key: hkdf_sha256(salt, &ikm, CEK_INFO, CONTENT_KEY_BYTES)?,
            nonce: hkdf_sha256(salt, &ikm, NONCE_INFO, NONCE_BYTES)?,
        })
    }

    fn key(&self) -> Result<aead::LessSafeKey, &'static str> {
        let unbound = aead::UnboundKey::new(&aead::AES_128_GCM, self.key.as_slice())
            .map_err(|_| ENCRYPTION_FAILED)?;
        Ok(aead::LessSafeKey::new(unbound))
    }

    fn nonce(&self) -> Result<aead::Nonce, &'static str> {
        let bytes: [u8; NONCE_BYTES] = self
            .nonce
            .as_slice()
            .try_into()
            .map_err(|_| ENCRYPTION_FAILED)?;
        Ok(aead::Nonce::assume_unique_for_key(bytes))
    }
}

/// HKDF-SHA256 (RFC 5869) for an output of at most one hash block (32
/// bytes): extract with `salt`, then one expand step with `info || 0x01`.
fn hkdf_sha256(
    salt: &[u8],
    ikm: &[u8],
    info: &[u8],
    length: usize,
) -> Result<Zeroizing<Vec<u8>>, &'static str> {
    let pseudorandom_key = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, salt), ikm);
    let expand_key = hmac::Key::new(hmac::HMAC_SHA256, pseudorandom_key.as_ref());
    let mut block_input = Vec::with_capacity(info.len() + 1);
    block_input.extend_from_slice(info);
    block_input.push(1);
    let block = hmac::sign(&expand_key, &block_input);
    let output = block.as_ref().get(..length).ok_or(ENCRYPTION_FAILED)?;
    Ok(Zeroizing::new(output.to_vec()))
}

fn is_uncompressed_point(bytes: &[u8]) -> bool {
    bytes.len() == PUBLIC_KEY_BYTES && bytes[0] == UNCOMPRESSED_POINT_TAG
}

/// Base64url with or without padding, as browsers send push keys.
fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
}

// ---- delivery ----------------------------------------------------------------------

/// The shared text of one notification. Callers keep it short and generic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PushNotice {
    pub title: String,
    pub body: String,
    /// The app path that a click opens, for example `/m/desk`.
    pub url: String,
    /// A notification with the same tag replaces the earlier one.
    pub tag: String,
}

/// Bind delayed notifications to the browser endpoint inside the encrypted
/// payload. Hash the exact string supplied by PushSubscription.endpoint,
/// before URL parsing. A matching endpoint alone cannot prove account ownership.
#[derive(Serialize)]
struct BrowserNotice<'a> {
    #[serde(flatten)]
    notice: &'a PushNotice,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_zh: Option<&'static str>,
    subscription_sha256: String,
    subscription_binding: String,
}

fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Correlate a successful registration with a notice for its original owner.
/// Both browser keys use canonical unpadded base64url. The auth text keys
/// this domain-separated HMAC independently of Web Push's binary HKDF inputs.
/// This opaque marker grants no access and is never accepted from clients.
fn subscription_binding(actor: DeskActor, endpoint: &str, p256dh: &str, auth: &str) -> String {
    let scope = format!(
        "verdaxis.desk.push.owner.v1\0{}\0{}\0{}\0{p256dh}\0{endpoint}",
        actor.user_id,
        actor.organization_id,
        actor.role.as_str()
    );
    let key = hmac::Key::new(hmac::HMAC_SHA256, auth.as_bytes());
    let tag = hmac::sign(&key, scope.as_bytes());
    format!("v1:{}", lower_hex(tag.as_ref()))
}

/// What one delivery did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeliveryReport {
    pub delivered: usize,
    /// Subscriptions that the push service reported gone and that are now revoked.
    pub revoked: usize,
    pub failed: usize,
}

#[derive(Clone)]
struct StoredSubscription {
    id: Uuid,
    endpoint: String,
    p256dh: String,
    auth: String,
}

/// Only the opaque event link leaves the app. Prices, targets, vessel, port
/// and deadlines stay in the authenticated feed. A later revision, pause or
/// expired quote can make even this nudge unnecessary before dispatch.
#[derive(Clone, Copy)]
struct WatchDelivery {
    event_id: Uuid,
    watch_id: Uuid,
    revision: i32,
    kind: WatchNotice,
    until: DateTime<Utc>,
}

#[derive(Clone, Copy)]
enum WatchNotice {
    Early(DateTime<Utc>),
    Closing,
    Crossing,
}

impl WatchNotice {
    // Keep commercial data out of the lock screen. The worker selects one
    // line in the buyer's language, with English for older app versions.
    fn copy(self) -> (&'static str, &'static str) {
        match self {
            Self::Early(_) => ("Time to recheck your quotes.", "该核对最新报价了。"),
            Self::Closing => ("Your booking deadline is approaching.", "预订即将截止。"),
            Self::Crossing => ("Check the latest spread.", "查看最新价差。"),
        }
    }
}

impl WatchDelivery {
    fn from_event(event: &Value, until: DateTime<Utc>) -> Option<Self> {
        let card = event["artifacts"].as_array()?.first()?;
        let kind = match card["artifact_type"].as_str()? {
            "booking_reminder" if card["heads_up_hours"].is_number() => {
                WatchNotice::Early(event["created_at"].as_str()?.parse().ok()?)
            }
            "booking_reminder" => WatchNotice::Closing,
            "spread_monitor"
                if matches!(card["kind"].as_str(), Some("crossing" | "book_crossing")) =>
            {
                WatchNotice::Crossing
            }
            _ => return None,
        };
        Some(Self {
            event_id: event["id"].as_str()?.parse().ok()?,
            watch_id: card["watch_id"].as_str()?.parse().ok()?,
            revision: card["revision"].as_i64()?.try_into().ok()?,
            kind,
            until,
        })
    }

    fn notice(self) -> PushNotice {
        PushNotice {
            title: "Vela".to_owned(),
            body: self.kind.copy().0.to_owned(),
            url: format!("/m/desk?event={}", self.event_id),
            tag: format!("desk-event-{}", self.event_id),
        }
    }

    /// Read after the posting transaction released all locks. Updated
    /// evidence may shorten the notification window but never extend it.
    async fn delivery_until(
        self,
        app: &AppState,
        actor: DeskActor,
        device: &StoredSubscription,
    ) -> Result<Option<DateTime<Utc>>, ApiError> {
        let device = device.clone();
        let state = app.clone();
        crate::run_admitted(app, move |conn| Box::pin(async move {
            if profile::pause_reason(&mut *conn, actor.user_id, actor.organization_id).await?.is_some() {
                return Ok(None);
            }
            let quiet: Option<Value> = sqlx::query_scalar(
                "SELECT coalesce(p.quiet_hours, '{}'::jsonb)
                 FROM public.desk_spread_watches w
                 JOIN public.users u ON u.id=w.user_id AND u.organization_id=w.organization_id
                 LEFT JOIN public.trader_desk_profiles p ON p.user_id=u.id AND p.organization_id=u.organization_id
                 WHERE w.id=$1 AND w.user_id=$2 AND w.organization_id=$3 AND w.revision=$4
                   AND w.status='active' AND w.cutoff_at > clock_timestamp()
                   AND u.status::text='APPROVED' AND u.role::text='BUYER'
                   AND u.offboarded_at IS NULL AND NOT u.must_change_password
                   AND (NOT $5 OR EXISTS (
                       SELECT 1 FROM public.desk_spread_monitors m
                       JOIN public.desk_spread_crossings c ON c.subscription_id=m.subscription_id AND c.episode=m.episode
                       WHERE m.watch_id=w.id AND m.watch_revision=w.revision AND m.enabled AND m.latched
                         AND c.event_id=$6
                         AND (w.coverage_hold_id IS NULL OR c.created_at > w.coverage_confirmed_at)))
                   AND EXISTS (
                       SELECT 1 FROM public.desk_push_subscriptions d
                       WHERE d.id=$7 AND d.user_id=w.user_id AND d.revoked_at IS NULL
                         AND d.endpoint=$8 AND d.p256dh=$9 AND d.auth=$10)",
            )
            .bind(self.watch_id)
            .bind(actor.user_id)
            .bind(actor.organization_id)
            .bind(self.revision)
            .bind(matches!(self.kind, WatchNotice::Crossing))
            .bind(self.event_id)
            .bind(device.id)
            .bind(device.endpoint)
            .bind(device.p256dh)
            .bind(device.auth)
            .fetch_optional(&mut *conn).await.map_err(|_| ApiError::database())?;
            let Some(quiet) = quiet else {
                return Ok(None);
            };
            let until = match self.kind {
                WatchNotice::Closing => self.until,
                WatchNotice::Early(posted_at) => {
                    if !watches::needs_check_in(conn, actor, self.watch_id, self.revision, posted_at).await? {
                        return Ok(None);
                    }
                    self.until
                }
                WatchNotice::Crossing => {
                    let Some(valid_until) = watches::spread::crossing_until(
                        conn, &state, actor, self.watch_id, self.revision,
                    ).await? else {
                        return Ok(None);
                    };
                    self.until.min(valid_until)
                }
            };
            Ok((!super::reactor::in_quiet_hours(&quiet, Utc::now())).then_some(until))
        })).await
    }
}

/// The caller has committed a unique feed event. This optional delivery
/// neither delays its poll loop nor records a receipt on the buyer's behalf.
pub(in crate::desk) fn dispatch_watch(
    app: &AppState,
    actor: DeskActor,
    event: &Value,
    until: DateTime<Utc>,
) {
    let desk = &app.config.phase2.desk;
    if app.desk_push.is_none()
        || actor.role != DeskRole::Buyer
        || !desk.enabled
        || !desk.proactive_enabled
        || !desk.watches_enabled
    {
        return;
    }
    if let Some(window) = WatchDelivery::from_event(event, until) {
        dispatch_notice(
            app,
            actor,
            window.notice(),
            Some(DeliveryWindow::Watch(window)),
        );
    }
}

#[derive(Clone, Copy)]
enum DeliveryWindow {
    Watch(WatchDelivery),
    OneShot {
        kind: TriggerKind,
        trigger_id: Uuid,
        event_id: Uuid,
        until: DateTime<Utc>,
    },
}

impl DeliveryWindow {
    fn body_zh(self) -> &'static str {
        match self {
            Self::Watch(watch) => watch.kind.copy().1,
            Self::OneShot { .. } => "请查看最新消息。",
        }
    }

    fn until(self) -> DateTime<Utc> {
        match self {
            Self::Watch(watch) => watch.until,
            Self::OneShot { until, .. } => until,
        }
    }

    async fn delivery_until(
        self,
        app: &AppState,
        actor: DeskActor,
        device: &StoredSubscription,
    ) -> Result<Option<DateTime<Utc>>, ApiError> {
        let (kind, trigger_id, event_id, until) = match self {
            Self::Watch(watch) => return watch.delivery_until(app, actor, device).await,
            Self::OneShot {
                kind,
                trigger_id,
                event_id,
                until,
            } => (kind, trigger_id, event_id, until),
        };
        if !triggers::one_shot::eligible(app, actor, kind) || until <= Utc::now() {
            return Ok(None);
        }
        let device = device.clone();
        let state = app.clone();
        // A save, cancellation or device revocation can commit during a
        // slow book read. Recheck consent and the exact source afterwards.
        // Neither the DB connection nor any lock survives the network send.
        crate::run_admitted(app, move |conn| {
            Box::pin(async move {
                let Some(approved) =
                    one_shot_consent(conn, actor, &device, kind, trigger_id, event_id).await?
                else {
                    return Ok(None);
                };
                let expiry = if kind == TriggerKind::PhysicalOffer {
                    let notice = serde_json::from_value(approved.evidence.clone())
                        .map_err(|_| ApiError::internal())?;
                    triggers::physical_offer::recheck(conn, &state, actor, &notice).await?
                } else {
                    let comparison = serde_json::from_value(approved.evidence.clone())
                        .map_err(|_| ApiError::internal())?;
                    triggers::port_savings::recheck(
                        conn,
                        &state,
                        actor,
                        &comparison,
                        until,
                        &approved.config,
                    )
                    .await?
                };
                let Some(valid_until) = expiry.map(|value| value.min(until)) else {
                    return Ok(None);
                };
                let after =
                    one_shot_consent(conn, actor, &device, kind, trigger_id, event_id).await?;
                Ok((after == Some(approved) && valid_until > Utc::now()).then_some(valid_until))
            })
        })
        .await
    }
}

#[derive(sqlx::FromRow, PartialEq)]
struct OneShotConsent {
    quiet: Value,
    evidence: Value,
    max_age: Option<String>,
    config: Value,
}

/// One statement snapshot per check. A different buyer preference can
/// invalidate a quote even when neither the alert nor the device changed.
async fn one_shot_consent(
    conn: &mut PgConnection,
    actor: DeskActor,
    device: &StoredSubscription,
    kind: TriggerKind,
    trigger_id: Uuid,
    event_id: Uuid,
) -> Result<Option<OneShotConsent>, ApiError> {
    let row: Option<OneShotConsent> = sqlx::query_as(
        "SELECT coalesce(p.quiet_hours, '{}'::jsonb) AS quiet,
                    CASE WHEN t.kind='physical_offer' THEN e.artifacts->0->'physical_offer_alert'
                         ELSE e.artifacts->0->'port_savings'->'comparison' END AS evidence,
                    p.compliance_posture #>> '{procurement,max_quote_age_minutes}' AS max_age, t.config
                   FROM public.desk_proactive_triggers t
                   JOIN public.users u ON u.id=t.user_id AND u.organization_id=t.organization_id
                   JOIN public.organizations g ON g.id=t.organization_id
                     AND g.verification_status='APPROVED' AND g.provenance='REAL'
                   LEFT JOIN public.trader_desk_profiles p ON p.user_id=u.id AND p.organization_id=u.organization_id
                   JOIN public.desk_events e ON e.user_id=t.user_id AND e.organization_id=t.organization_id
                     AND e.id=$4 AND e.kind='proactive_card' AND e.mode='proactive'
                     AND e.artifacts->0->>'trigger_kind'=t.kind
                     AND CASE WHEN t.kind='physical_offer' THEN
                         e.artifacts->0->'physical_offer_alert'->>'trigger_id'=t.id::text
                         AND e.artifacts->0->'physical_offer_alert'->'terms'=t.config->'terms'
                       ELSE e.artifacts->0->'port_savings'->>'trigger_id'=t.id::text
                         AND e.artifacts->0->'port_savings'->'comparison'->'terms'=t.config->'terms'
                         AND (e.artifacts->0->'port_savings'->'voyage') IS NOT DISTINCT FROM (t.config->'voyage')
                         AND (e.artifacts->0->'port_savings'->>'expires_at')::timestamptz=t.expires_at END
                  WHERE t.id=$1 AND t.user_id=$2 AND t.organization_id=$3
                    AND t.kind=$9 AND NOT t.enabled AND t.last_fired_at IS NOT NULL
                    AND t.expires_at>clock_timestamp()
                    AND u.role='BUYER' AND u.status='APPROVED' AND u.offboarded_at IS NULL
                    AND u.email_verified AND NOT u.must_change_password
                    AND NOT EXISTS (SELECT FROM public.desk_controls c WHERE c.paused
                       AND (c.scope='global' OR (c.scope='organization' AND c.scope_id=t.organization_id)
                            OR (c.scope='user' AND c.scope_id=t.user_id)))
                    AND (t.kind<>'physical_offer' OR EXISTS (
                       SELECT FROM public.desk_spread_watches w
                         WHERE w.id=(t.config->'terms'->>'watch_id')::uuid
                           AND w.user_id=t.user_id AND w.organization_id=t.organization_id
                           AND w.status='active' AND w.cutoff_at=t.expires_at
                           AND w.revision=(t.config->'terms'->>'revision')::integer))
                    AND (t.kind<>'port_savings' OR NOT t.config ?| ARRAY['voyage_source','voyage'] OR EXISTS (
                       SELECT FROM public.desk_spread_watches w
                         WHERE w.id=(t.config->'voyage_source'->>'watch_id')::uuid
                           AND w.user_id=t.user_id AND w.organization_id=t.organization_id
                           AND w.status='active' AND w.cutoff_at>=t.expires_at
                           AND w.cutoff_at=(t.config->'voyage'->>'cutoff_at')::timestamptz
                           AND w.revision=(t.config->'voyage_source'->>'revision')::integer
                           AND (w.coverage_hold_id IS NULL OR w.coverage_confirmed_at IS NOT NULL)
                           AND w.balance_review_id IS NULL AND w.fuel_needed_mt IS NULL AND w.swap_open_mt IS NULL
                           AND w.coverage_confirmed_at IS NOT DISTINCT FROM
                               (t.config->'voyage_source'->>'coverage_confirmed_at')::timestamptz))
                    AND EXISTS (SELECT 1 FROM public.desk_push_subscriptions d WHERE d.id=$5
                      AND d.user_id=t.user_id AND d.revoked_at IS NULL AND d.endpoint=$6 AND d.p256dh=$7 AND d.auth=$8)"
    )
    .bind(trigger_id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(event_id)
    .bind(device.id)
    .bind(&device.endpoint)
    .bind(&device.p256dh)
    .bind(&device.auth)
    .bind(kind.as_str())
    .fetch_optional(conn)
    .await
    .map_err(|_| ApiError::database())?;
    Ok(row.filter(|consent| !super::reactor::in_quiet_hours(&consent.quiet, Utc::now())))
}

/// The URL identifies the committed event. All commercial terms stay in
/// authenticated storage, even if the device queues a push while offline.
pub(in crate::desk) fn dispatch_one_shot(
    app: &AppState,
    actor: DeskActor,
    kind: TriggerKind,
    trigger_id: Uuid,
    event_id: Uuid,
    until: DateTime<Utc>,
) {
    if !triggers::one_shot::eligible(app, actor, kind) || until <= Utc::now() {
        return;
    }
    let notice = PushNotice {
        title: "Vela".to_owned(),
        body: "Review the latest update.".to_owned(),
        url: format!("/m/desk?event={event_id}"),
        tag: format!("desk-event-{event_id}"),
    };
    dispatch_notice(
        app,
        actor,
        notice,
        Some(DeliveryWindow::OneShot {
            kind,
            trigger_id,
            event_id,
            until,
        }),
    );
}

/// Send `notice` to every active subscription of the user in a task of its
/// own. Nothing happens while push is off. A failure is logged by status
/// only; no endpoint, key or text is logged.
pub fn dispatch(app: &AppState, actor: DeskActor, notice: PushNotice) {
    dispatch_notice(app, actor, notice, None);
}

fn dispatch_notice(
    app: &AppState,
    actor: DeskActor,
    notice: PushNotice,
    watch: Option<DeliveryWindow>,
) {
    if app.desk_push.is_none() {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        if let Err(error) = deliver_notice(&app, actor, &notice, watch).await {
            tracing::warn!(status = error.status.as_u16(), "desk push delivery failed");
        }
    });
}

/// Send `notice` to each active subscription of the user, one at a time, and
/// revoke each subscription that the push service reports gone. No database
/// connection is held while a request is on its way.
pub async fn deliver(
    app: &AppState,
    actor: DeskActor,
    notice: &PushNotice,
) -> Result<DeliveryReport, ApiError> {
    deliver_notice(app, actor, notice, None).await
}

async fn deliver_notice(
    app: &AppState,
    actor: DeskActor,
    notice: &PushNotice,
    watch: Option<DeliveryWindow>,
) -> Result<DeliveryReport, ApiError> {
    let Some(service) = app.desk_push.clone() else {
        return Ok(DeliveryReport::default());
    };
    let subscriptions = active_subscriptions(app, actor.user_id).await?;
    let mut report = DeliveryReport::default();
    for subscription in subscriptions {
        // A slow endpoint can give the owner time to revoke another
        // subscription, mute the watch or change quiet hours between sends.
        let ttl = if let Some(window) = watch {
            if window.until() <= Utc::now() {
                break;
            }
            let Some(until) = window.delivery_until(app, actor, &subscription).await? else {
                continue;
            };
            let remaining = (until - Utc::now()).num_seconds();
            if remaining <= 0 {
                break;
            }
            remaining.min(i64::from(PUSH_TTL_SECONDS)) as u32
        } else {
            PUSH_TTL_SECONDS
        };
        let payload = serde_json::to_vec(&BrowserNotice {
            notice,
            body_zh: watch.map(DeliveryWindow::body_zh),
            subscription_sha256: lower_hex(&Sha256::digest(subscription.endpoint.as_bytes())),
            subscription_binding: subscription_binding(
                actor,
                &subscription.endpoint,
                &subscription.p256dh,
                &subscription.auth,
            ),
        })
        .map_err(|_| ApiError::internal())?;
        if payload.len() > MAX_PLAINTEXT_BYTES {
            return Err(ApiError::internal());
        }
        let outcome = match push_request(&service, &subscription, &payload, Utc::now(), ttl) {
            Ok(request) => service.sender.send(request).await,
            Err(_) => PushOutcome::Failed,
        };
        match outcome {
            PushOutcome::Delivered => report.delivered += 1,
            PushOutcome::Failed => report.failed += 1,
            PushOutcome::Gone => {
                if revoke_gone(app, actor.user_id, &subscription).await? {
                    report.revoked += 1;
                }
            }
        }
    }
    Ok(report)
}

/// The encrypted request of one notice for one subscription.
fn push_request(
    service: &PushService,
    subscription: &StoredSubscription,
    payload: &[u8],
    now: DateTime<Utc>,
    ttl: u32,
) -> Result<PushRequest, &'static str> {
    let endpoint = validate_endpoint(&subscription.endpoint)?;
    let ua_public = decode_base64url(&subscription.p256dh).ok_or(KEY_INVALID)?;
    let auth_secret = decode_base64url(&subscription.auth).ok_or(AUTH_INVALID)?;
    let body = encrypt(&ua_public, &auth_secret, payload)?;
    let authorization = vapid_authorization(&service.keys, &endpoint, now)?;
    Ok(PushRequest {
        endpoint,
        headers: vec![
            ("ttl", ttl.to_string()),
            ("content-encoding", "aes128gcm".to_owned()),
            ("content-type", "application/octet-stream".to_owned()),
            ("urgency", "normal".to_owned()),
            ("authorization", authorization),
        ],
        body,
    })
}

async fn active_subscriptions(
    app: &AppState,
    user_id: Uuid,
) -> Result<Vec<StoredSubscription>, ApiError> {
    crate::run_admitted(app, move |conn| {
        Box::pin(async move {
            let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(
                "SELECT id, endpoint, p256dh, auth FROM public.desk_push_subscriptions \
                 WHERE user_id = $1 AND revoked_at IS NULL \
                 ORDER BY created_at DESC, id DESC LIMIT $2",
            )
            .bind(user_id)
            .bind(MAX_SUBSCRIPTIONS)
            .fetch_all(conn)
            .await
            .map_err(|_| ApiError::database())?;
            Ok(rows
                .into_iter()
                .map(|(id, endpoint, p256dh, auth)| StoredSubscription {
                    id,
                    endpoint,
                    p256dh,
                    auth,
                })
                .collect())
        })
    })
    .await
}

/// Revoke one subscription that its push service reported gone. True when
/// it was active.
///
/// A refresh or a transfer of the endpoint reuses the row id, so the update
/// also requires the owner and the browser keys that this send used. A
/// delayed 404 or 410 then cannot revoke the newer subscription.
async fn revoke_gone(
    app: &AppState,
    user_id: Uuid,
    subscription: &StoredSubscription,
) -> Result<bool, ApiError> {
    let sent = subscription.clone();
    crate::run_admitted(app, move |conn| {
        Box::pin(async move {
            let mut tx = conn
                .begin_with(BEGIN_READ_WRITE)
                .await
                .map_err(|_| ApiError::database())?;
            let revoked = sqlx::query(
                "UPDATE public.desk_push_subscriptions SET revoked_at = now() \
                 WHERE id = $1 AND user_id = $2 AND endpoint = $3 AND p256dh = $4 \
                 AND auth = $5 AND revoked_at IS NULL",
            )
            .bind(sent.id)
            .bind(user_id)
            .bind(&sent.endpoint)
            .bind(&sent.p256dh)
            .bind(&sent.auth)
            .execute(&mut *tx)
            .await
            .map_err(|_| ApiError::database())?
            .rows_affected();
            tx.commit().await.map_err(|_| ApiError::database())?;
            Ok(revoked > 0)
        })
    })
    .await
}

/// Revoke every active subscription of one user in the caller's transaction.
/// Returns the number revoked.
pub async fn revoke_user_subscriptions(
    conn: &mut PgConnection,
    user_id: Uuid,
) -> Result<u64, sqlx::Error> {
    crate::auth::offboarding::revoke_push_subscriptions(conn, user_id).await
}

// ---- routes ------------------------------------------------------------------------

pub fn user_routes() -> Router<DeskRuntime> {
    Router::new()
        .route(VAPID_KEY, get(vapid_key))
        .route(SUBSCRIPTIONS, post(subscribe).delete(revoke_all))
        .route(SUBSCRIPTION, get(device_status).delete(revoke_one))
}

fn push_not_configured() -> ApiError {
    not_found("PUSH_NOT_CONFIGURED", "Web Push is not configured.")
}

/// `GET /api/desk/push/vapid-key`, also while the desk is paused.
async fn vapid_key(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let public_key = runtime
        .app
        .desk_push
        .as_ref()
        .map(|service| service.public_key().to_owned());
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        VAPID_KEY,
        Gate::Trader,
        move |tx| Box::pin(vapid_key_in(tx, public_key)),
    )
    .await;
    respond(result)
}

async fn vapid_key_in(
    tx: &mut AuthenticatedTransaction<'_>,
    public_key: Option<String>,
) -> Result<Value, ApiError> {
    desk_actor(tx)?;
    let public_key = public_key.ok_or_else(push_not_configured)?;
    Ok(json!({"vapid_public_key": public_key}))
}

/// The body of `POST /api/desk/push/subscriptions`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscriptionInput {
    endpoint: String,
    p256dh: String,
    auth: String,
    #[serde(default)]
    user_agent: Option<String>,
}

/// A subscription that passed every check, with its keys in canonical
/// base64url.
#[derive(Debug, PartialEq, Eq)]
struct CheckedSubscription {
    endpoint: String,
    p256dh: String,
    auth: String,
    user_agent: Option<String>,
}

fn keys_invalid() -> ApiError {
    refusal(
        StatusCode::UNPROCESSABLE_ENTITY,
        "PUSH_KEYS_INVALID",
        "The subscription keys are not valid.",
    )
}

impl SubscriptionInput {
    fn check(self) -> Result<CheckedSubscription, ApiError> {
        validate_endpoint(&self.endpoint).map_err(|_| {
            refusal(
                StatusCode::UNPROCESSABLE_ENTITY,
                ENDPOINT_INVALID,
                "Use the https endpoint of a public push service.",
            )
        })?;
        let p256dh = decode_base64url(&self.p256dh)
            .filter(|bytes| is_valid_browser_key(bytes))
            .ok_or_else(keys_invalid)?;
        let auth = decode_base64url(&self.auth)
            .filter(|bytes| bytes.len() == AUTH_SECRET_BYTES)
            .ok_or_else(keys_invalid)?;
        let user_agent = match self.user_agent.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(text) => {
                let bounded = text.chars().count() <= MAX_USER_AGENT_CHARS
                    && !text.chars().any(char::is_control);
                if !bounded {
                    return Err(crate::desk::invalid_request(
                        "A user agent has at most 512 characters.",
                    ));
                }
                Some(text.to_owned())
            }
        };
        Ok(CheckedSubscription {
            endpoint: self.endpoint,
            p256dh: URL_SAFE_NO_PAD.encode(p256dh),
            auth: URL_SAFE_NO_PAD.encode(auth),
            user_agent,
        })
    }
}

/// An uncompressed P-256 point that is on the curve.
fn is_valid_browser_key(bytes: &[u8]) -> bool {
    if !is_uncompressed_point(bytes) {
        return false;
    }
    let key = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, bytes);
    agreement::ParsedPublicKey::try_from(&key).is_ok()
}

async fn subscribe(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<SubscriptionInput>(request).await;
    let configured = runtime.app.desk_push.is_some();
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        SUBSCRIPTIONS,
        Gate::ActiveTrader,
        move |tx| Box::pin(subscribe_in(tx, parsed, configured)),
    )
    .await;
    created(result)
}

/// Store the subscription, or move an existing one with the same endpoint to
/// this user and make it active again: the browser of a new user re-uses its
/// endpoint. An active subscription of another user moves only with the same
/// keys (409 `PUSH_SUBSCRIPTION_CONFLICT` otherwise).
async fn subscribe_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<SubscriptionInput, ApiError>,
    configured: bool,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    if !configured {
        return Err(push_not_configured());
    }
    let subscription = parsed?.check()?;
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.desk_push_subscriptions \
         WHERE user_id = $1 AND revoked_at IS NULL AND endpoint <> $2",
    )
    .bind(actor.user_id)
    .bind(&subscription.endpoint)
    .fetch_one(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    if others >= MAX_SUBSCRIPTIONS {
        return Err(crate::desk::conflict(
            "PUSH_SUBSCRIPTION_LIMIT",
            "Turn notifications off on another device first.",
        ));
    }
    // An active row of another user moves only when the request has the same
    // browser keys: that is the same browser subscription, and its earlier
    // user must stop getting notices on it. A caller that knows only the
    // endpoint cannot take the row.
    let stored: Option<Value> = sqlx::query_scalar(
        "INSERT INTO public.desk_push_subscriptions AS s \
         (id, user_id, endpoint, p256dh, auth, user_agent) VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (endpoint) DO UPDATE SET user_id = EXCLUDED.user_id, \
         p256dh = EXCLUDED.p256dh, auth = EXCLUDED.auth, user_agent = EXCLUDED.user_agent, \
         revoked_at = NULL \
         WHERE s.user_id = EXCLUDED.user_id OR s.revoked_at IS NOT NULL \
         OR (s.p256dh = EXCLUDED.p256dh AND s.auth = EXCLUDED.auth) \
         RETURNING jsonb_build_object('id', s.id, 'endpoint', s.endpoint, \
         'created_at', s.created_at)",
    )
    .bind(Uuid::new_v4())
    .bind(actor.user_id)
    .bind(&subscription.endpoint)
    .bind(&subscription.p256dh)
    .bind(&subscription.auth)
    .bind(&subscription.user_agent)
    .fetch_optional(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    let mut stored = stored.ok_or_else(|| {
        crate::desk::conflict(
            "PUSH_SUBSCRIPTION_CONFLICT",
            "Another account uses this push endpoint with other keys.",
        )
    })?;
    // The endpoint identifies a browser, so the evidence keeps only the id.
    let payload = json!({"subscription_id": stored["id"]});
    append_audit(
        tx.connection(),
        user_event(&actor, AuditKind::PushSubscribed, payload),
    )
    .await?;
    stored["subscription_binding"] = Value::String(subscription_binding(
        actor,
        &subscription.endpoint,
        &subscription.p256dh,
        &subscription.auth,
    ));
    Ok(json!({"subscription": stored}))
}

/// Device status is independent of the account-wide `has_push`. An old
/// browser can ask about its opaque registration ID during a pause. A
/// transferred, missing or revoked ID gives the same negative response.
async fn device_status(
    State(runtime): State<DeskRuntime>,
    Path(subscription_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        SUBSCRIPTION,
        Gate::Trader,
        move |tx| {
            Box::pin(async move {
                let actor = desk_actor(tx)?;
                let active: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM public.desk_push_subscriptions
                    WHERE id=$1 AND user_id=$2 AND revoked_at IS NULL)",
                )
                .bind(subscription_id)
                .bind(actor.user_id)
                .fetch_one(tx.connection())
                .await
                .map_err(|_| ApiError::database())?;
                Ok(json!({"active": active}))
            })
        },
    )
    .await;
    let mut response = respond(result);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

/// `DELETE /api/desk/push/subscriptions/{id}`: also while the desk is paused,
/// because a sign-out cleans up with it. A body is not read.
async fn revoke_one(
    State(runtime): State<DeskRuntime>,
    Path(subscription_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "DELETE",
        SUBSCRIPTION,
        Gate::Trader,
        move |tx| Box::pin(revoke_one_in(tx, subscription_id)),
    )
    .await;
    respond(result)
}

async fn revoke_one_in(
    tx: &mut AuthenticatedTransaction<'_>,
    subscription_id: Uuid,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let revoked: Option<bool> = sqlx::query_scalar(
        "WITH revoked AS (UPDATE public.desk_push_subscriptions SET revoked_at = now() \
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL RETURNING id) \
         SELECT EXISTS (SELECT 1 FROM revoked) FROM public.desk_push_subscriptions \
         WHERE id = $1 AND user_id = $2",
    )
    .bind(subscription_id)
    .bind(actor.user_id)
    .fetch_optional(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    let Some(revoked) = revoked else {
        return Err(not_found(
            "PUSH_SUBSCRIPTION_NOT_FOUND",
            "The push subscription was not found.",
        ));
    };
    if revoked {
        let payload = json!({"subscription_id": subscription_id});
        append_audit(
            tx.connection(),
            user_event(&actor, AuditKind::PushRevoked, payload),
        )
        .await?;
    }
    Ok(json!({"revoked": u64::from(revoked)}))
}

/// `DELETE /api/desk/push/subscriptions`: every active subscription of the
/// user, also while the desk is paused.
async fn revoke_all(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "DELETE",
        SUBSCRIPTIONS,
        Gate::Trader,
        |tx| Box::pin(revoke_all_in(tx)),
    )
    .await;
    respond(result)
}

async fn revoke_all_in(tx: &mut AuthenticatedTransaction<'_>) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let revoked = revoke_user_subscriptions(tx.connection(), actor.user_id)
        .await
        .map_err(|_| ApiError::database())?;
    if revoked > 0 {
        let payload = json!({"revoked": revoked, "scope": "all"});
        append_audit(
            tx.connection(),
            user_event(&actor, AuditKind::PushRevoked, payload),
        )
        .await?;
    }
    Ok(json!({"revoked": revoked}))
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 8291 appendix A. The application server pair also serves as a VAPID
    // key pair in these tests: both are P-256 key pairs.
    const AS_PUBLIC: &str =
        "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
    const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
    const UA_PUBLIC: &str =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    const UA_PRIVATE: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
    const SALT: &str = "DGv6ra1nlYgDCS1FRnbzlw";
    const AUTH_SECRET: &str = "BTBZMqHH6r4Tts7J_aSIgg";
    const PLAINTEXT: &str = "When I grow up, I want to be a watermelon";
    const HEADER: &str = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
    const CIPHERTEXT: &str =
        "8pfeW0KbunFT06SuDKoJH9Ql87S1QUrdirN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ";

    fn bytes(text: &str) -> Vec<u8> {
        decode_base64url(text).unwrap()
    }

    #[test]
    fn the_rfc_8291_vector_encrypts_exactly() {
        let salt: [u8; 16] = bytes(SALT).try_into().unwrap();
        let message = encrypt_with(
            &bytes(UA_PUBLIC),
            &bytes(AUTH_SECRET),
            PLAINTEXT.as_bytes(),
            &bytes(AS_PRIVATE),
            salt,
        )
        .unwrap();
        let mut expected = bytes(HEADER);
        assert_eq!(expected.len(), HEADER_BYTES);
        expected.extend_from_slice(&bytes(CIPHERTEXT));
        assert_eq!(message, expected);
        let opened = decrypt(&bytes(UA_PRIVATE), &bytes(AUTH_SECRET), &message).unwrap();
        assert_eq!(opened, PLAINTEXT.as_bytes());
    }

    #[test]
    fn a_fresh_message_round_trips_with_a_new_key_and_salt() {
        let first = encrypt(&bytes(UA_PUBLIC), &bytes(AUTH_SECRET), b"notice").unwrap();
        let second = encrypt(&bytes(UA_PUBLIC), &bytes(AUTH_SECRET), b"notice").unwrap();
        assert_ne!(first[..HEADER_BYTES], second[..HEADER_BYTES]);
        assert_eq!(&first[SALT_BYTES..SALT_BYTES + 4], &4096u32.to_be_bytes());
        assert_eq!(first.len(), HEADER_BYTES + b"notice".len() + 1 + TAG_BYTES);
        for message in [first, second] {
            let opened = decrypt(&bytes(UA_PRIVATE), &bytes(AUTH_SECRET), &message).unwrap();
            assert_eq!(opened, b"notice");
        }
        let largest = vec![b'a'; MAX_PLAINTEXT_BYTES];
        let message = encrypt(&bytes(UA_PUBLIC), &bytes(AUTH_SECRET), &largest).unwrap();
        assert_eq!(message.len(), RECORD_SIZE as usize);
    }

    #[test]
    fn encryption_refuses_bad_keys_and_a_large_payload() {
        let public = bytes(UA_PUBLIC);
        let auth = bytes(AUTH_SECRET);
        assert_eq!(encrypt(&public[..64], &auth, b"x"), Err(KEY_INVALID));
        assert_eq!(encrypt(&public, &auth[..15], b"x"), Err(AUTH_INVALID));
        let too_large = vec![b'a'; MAX_PLAINTEXT_BYTES + 1];
        assert!(encrypt(&public, &auth, &too_large).is_err());
        let mut off_curve = vec![UNCOMPRESSED_POINT_TAG];
        off_curve.extend_from_slice(&[0u8; 64]);
        assert_eq!(encrypt(&off_curve, &auth, b"x"), Err(KEY_INVALID));
        let mut tampered = encrypt(&public, &auth, b"x").unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert!(decrypt(&bytes(UA_PRIVATE), &auth, &tampered).is_err());
    }

    #[test]
    fn the_vapid_token_names_the_origin_expiry_and_subject_and_verifies() {
        let keys = VapidKeys::from_base64url(AS_PUBLIC, AS_PRIVATE).unwrap();
        assert_eq!(keys.public_key(), AS_PUBLIC);
        let endpoint = Url::parse("https://fcm.googleapis.com/fcm/send/abc").unwrap();
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let value = vapid_authorization(&keys, &endpoint, now).unwrap();
        let (token, key) = value
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(", k=")
            .unwrap();
        assert_eq!(key, AS_PUBLIC);
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value = serde_json::from_slice(&bytes(parts[0])).unwrap();
        assert_eq!(header, json!({"typ": "JWT", "alg": "ES256"}));
        let claims: Value = serde_json::from_slice(&bytes(parts[1])).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["exp"], 1_800_000_000 + VAPID_TOKEN_SECONDS);
        assert_eq!(claims["sub"], VAPID_SUBJECT);
        let token_signature = bytes(parts[2]);
        assert_eq!(token_signature.len(), 64);
        let verifier = signature::UnparsedPublicKey::new(
            &signature::ECDSA_P256_SHA256_FIXED,
            bytes(AS_PUBLIC),
        );
        let signed = format!("{}.{}", parts[0], parts[1]);
        assert!(verifier.verify(signed.as_bytes(), &token_signature).is_ok());
        let mut forged = token_signature;
        forged[0] ^= 1;
        assert!(verifier.verify(signed.as_bytes(), &forged).is_err());
    }

    #[test]
    fn vapid_keys_must_be_a_matching_pair_of_the_right_lengths() {
        assert!(VapidKeys::from_base64url(UA_PUBLIC, AS_PRIVATE).is_err());
        assert!(VapidKeys::from_base64url(&AS_PUBLIC[..80], AS_PRIVATE).is_err());
        assert!(VapidKeys::from_base64url(AS_PUBLIC, &AS_PRIVATE[..40]).is_err());
        assert!(VapidKeys::from_base64url(AS_PUBLIC, "not base64 !").is_err());
        let padded = format!("{AS_PRIVATE}=");
        assert!(VapidKeys::from_base64url(AS_PUBLIC, &padded).is_ok());
    }

    #[tokio::test]
    async fn the_push_service_starts_only_with_both_keys() {
        let mut options = DeskOptions::default();
        assert!(PushService::from_options(&options).unwrap().is_none());
        options.vapid_public_key = Some(AS_PUBLIC.to_owned());
        assert!(PushService::from_options(&options).unwrap().is_none());
        options.vapid_private_key = Some(UA_PRIVATE.to_owned());
        assert_eq!(
            PushService::from_options(&options).err(),
            Some("desk_vapid_keys_mismatch")
        );
        options.vapid_private_key = Some(AS_PRIVATE.to_owned());
        let service = PushService::from_options(&options).unwrap().unwrap();
        assert_eq!(service.public_key(), AS_PUBLIC);
    }

    #[test]
    fn endpoints_must_be_https_public_host_names() {
        for good in [
            "https://fcm.googleapis.com/fcm/send/abc:def",
            "https://updates.push.services.mozilla.com/wpush/v2/gAAA",
            "https://web.push.apple.com:443/QGuQyavXutnMH",
        ] {
            assert!(validate_endpoint(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "http://fcm.googleapis.com/fcm/send/abc",
            "https://127.0.0.1/push",
            "https://2130706433/push",
            "https://[::1]/push",
            "https://[fd00:ec2::254]/latest",
            "https://169.254.169.254/latest",
            "https://localhost/push",
            "https://push.localhost/push",
            "https://printer.local/push",
            "https://metadata.google.internal/computeMetadata",
            "https://intranet/push",
            "https://user:pass@fcm.googleapis.com/push",
            "https://fcm.googleapis.com:8443/push",
            "https://fcm.googleapis.com/push#fragment",
            "https://fcm.googleapis.com/push path",
        ] {
            assert!(validate_endpoint(bad).is_err(), "{bad}");
        }
        let long = format!(
            "https://fcm.googleapis.com/{}",
            "a".repeat(MAX_ENDPOINT_CHARS)
        );
        assert!(validate_endpoint(&long).is_err());
    }

    #[test]
    fn only_public_addresses_are_resolved() {
        for public in ["8.8.8.8", "1.1.1.1", "2607:f8b0:4005:80a::200a"] {
            assert!(is_public_address(public.parse().unwrap()), "{public}");
        }
        for internal in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "192.0.2.1",
            "198.18.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fe80::1",
            "fd00:ec2::254",
            "fc00::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
        ] {
            assert!(!is_public_address(internal.parse().unwrap()), "{internal}");
        }
    }

    #[test]
    fn push_outcomes_follow_the_service_status() {
        assert_eq!(outcome_for(201), PushOutcome::Delivered);
        assert_eq!(outcome_for(202), PushOutcome::Delivered);
        assert_eq!(outcome_for(404), PushOutcome::Gone);
        assert_eq!(outcome_for(410), PushOutcome::Gone);
        assert_eq!(outcome_for(413), PushOutcome::Failed);
        assert_eq!(outcome_for(429), PushOutcome::Failed);
        assert_eq!(outcome_for(500), PushOutcome::Failed);
        assert_eq!(outcome_for(301), PushOutcome::Failed);
    }

    #[test]
    fn subscription_keys_are_checked_and_made_canonical() {
        let input = |p256dh: &str, auth: &str, user_agent: Option<String>| SubscriptionInput {
            endpoint: "https://fcm.googleapis.com/fcm/send/abc".to_owned(),
            p256dh: p256dh.to_owned(),
            auth: auth.to_owned(),
            user_agent,
        };
        let padded_auth = format!("{AUTH_SECRET}==");
        let checked = input(UA_PUBLIC, &padded_auth, Some("  Browser 1.0 ".to_owned()))
            .check()
            .unwrap();
        assert_eq!(checked.p256dh, UA_PUBLIC);
        assert_eq!(checked.auth, AUTH_SECRET);
        assert_eq!(checked.user_agent.as_deref(), Some("Browser 1.0"));
        // Registration and delivery use the canonical keys. The same browser
        // in a different workspace or role must receive a different marker.
        let actor = DeskActor {
            user_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
            role: crate::desk::DeskRole::Buyer,
        };
        let endpoint = "https://push.example/first";
        let bind = |actor| subscription_binding(actor, endpoint, &checked.p256dh, &checked.auth);
        let expected = "v1:a6111b139ca4870c97beafd2189a61bde59a07748fcb5474f41e228ec3cf4a9a";
        assert_eq!(bind(actor), expected);
        assert_ne!(
            bind(DeskActor {
                organization_id: Uuid::from_u128(3),
                ..actor
            }),
            expected
        );
        assert_ne!(
            bind(DeskActor {
                role: crate::desk::DeskRole::Supplier,
                ..actor
            }),
            expected
        );
        assert_ne!(
            subscription_binding(actor, endpoint, AS_PUBLIC, AUTH_SECRET),
            expected
        );
        assert_ne!(
            subscription_binding(
                actor,
                endpoint,
                UA_PUBLIC,
                &URL_SAFE_NO_PAD.encode([1u8; 16])
            ),
            expected
        );
        assert_eq!(
            input(UA_PUBLIC, AUTH_SECRET, Some(" ".to_owned()))
                .check()
                .unwrap()
                .user_agent,
            None
        );
        let short_key = URL_SAFE_NO_PAD.encode(&bytes(UA_PUBLIC)[..64]);
        let short_auth = URL_SAFE_NO_PAD.encode(&bytes(AUTH_SECRET)[..15]);
        let mut off_curve = vec![UNCOMPRESSED_POINT_TAG];
        off_curve.extend_from_slice(&[7u8; 64]);
        let off_curve = URL_SAFE_NO_PAD.encode(off_curve);
        for (key, auth) in [
            (short_key.as_str(), AUTH_SECRET),
            (off_curve.as_str(), AUTH_SECRET),
            (UA_PUBLIC, short_auth.as_str()),
            ("not base64 !", AUTH_SECRET),
        ] {
            let refused = input(key, auth, None).check().unwrap_err();
            assert_eq!(refused.detail["code"], "PUSH_KEYS_INVALID");
        }
        let long_agent = Some("a".repeat(MAX_USER_AGENT_CHARS + 1));
        assert!(input(UA_PUBLIC, AUTH_SECRET, long_agent).check().is_err());
        let mut plain = input(UA_PUBLIC, AUTH_SECRET, None);
        plain.endpoint = "http://fcm.googleapis.com/fcm/send/abc".to_owned();
        assert_eq!(plain.check().unwrap_err().detail["code"], ENDPOINT_INVALID);
    }
}
