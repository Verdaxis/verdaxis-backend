//! Desk Web Push routes and delivery on a migrated disposable PostgreSQL with
//! deployed ACLs. A recording sender stands in for the push services, so no
//! case sends a network request. Run by `run_desk_postgres.sh`; every case
//! starts from emptied desk tables.
#![cfg(feature = "contract-tests")]

#[path = "support/desk_fixture.rs"]
mod desk_fixture;

use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use uuid::Uuid;
use verdaxis_read::desk::proactive::push::{
    self, DeliveryReport, PushFuture, PushNotice, PushOutcome, PushRequest, PushSender,
    PushService, VapidKeys,
};

use desk_fixture::{DESK, DeskFixture};

// The key pairs of RFC 8291 appendix A: the application server pair serves
// as the VAPID pair, the user agent pair as the browser's subscription keys.
const VAPID_PUBLIC: &str =
    "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
const VAPID_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
const BROWSER_PUBLIC: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const BROWSER_PRIVATE: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
const BROWSER_AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

struct Sent {
    endpoint: String,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

/// Records each request and answers `Gone` for the endpoints in `gone`.
#[derive(Default)]
struct RecordingSender {
    sent: Mutex<Vec<Sent>>,
    gone: Mutex<Vec<String>>,
}

impl PushSender for RecordingSender {
    fn send(&self, request: PushRequest) -> PushFuture<'_> {
        let endpoint = request.endpoint.as_str().to_owned();
        let outcome = if self.gone.lock().unwrap().contains(&endpoint) {
            PushOutcome::Gone
        } else {
            PushOutcome::Delivered
        };
        self.sent.lock().unwrap().push(Sent {
            endpoint,
            headers: request.headers,
            body: request.body,
        });
        Box::pin(async move { outcome })
    }
}

/// Turn push on in the fixture state with a recording sender.
fn with_push(fixture: &mut DeskFixture) -> Arc<RecordingSender> {
    let sender = Arc::new(RecordingSender::default());
    let keys = VapidKeys::from_base64url(VAPID_PUBLIC, VAPID_PRIVATE).unwrap();
    fixture.state.desk_push = Some(PushService::new(keys, sender.clone()));
    sender
}

fn subscription_body(endpoint: &str) -> Value {
    json!({
        "endpoint": endpoint,
        "p256dh": BROWSER_PUBLIC,
        "auth": BROWSER_AUTH,
        "user_agent": "Desk test browser",
    })
}

async fn subscribe(f: &DeskFixture, user: Uuid, endpoint: &str) -> (StatusCode, Value) {
    f.send(
        Method::POST,
        &format!("{DESK}/push/subscriptions"),
        Some(user),
        Some(subscription_body(endpoint)),
    )
    .await
}

/// Subscribe and return the subscription id.
async fn subscribed(f: &DeskFixture, user: Uuid, endpoint: &str) -> String {
    let (status, body) = subscribe(f, user, endpoint).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["subscription"]["endpoint"], endpoint);
    body["subscription"]["id"].as_str().unwrap().to_owned()
}

async fn has_push(f: &DeskFixture, user: Uuid) -> bool {
    let (status, body) = f
        .send(
            Method::GET,
            &format!("{DESK}/capabilities"),
            Some(user),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["has_push"].as_bool().unwrap()
}

async fn revoke(f: &DeskFixture, user: Uuid, id: &str) -> (StatusCode, Value) {
    let path = format!("{DESK}/push/subscriptions/{id}");
    f.send(Method::DELETE, &path, Some(user), None).await
}

fn bytes(text: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(text).unwrap()
}

#[tokio::test]
#[ignore = "requires the disposable desk database"]
async fn the_vapid_key_route_answers_only_while_push_is_configured() {
    let mut f = DeskFixture::new().await;
    let path = format!("{DESK}/push/vapid-key");
    let (status, body) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"]["code"], "PUSH_NOT_CONFIGURED");
    let (status, body) = subscribe(&f, f.buyer, "https://push.example.test/send/one").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"]["code"], "PUSH_NOT_CONFIGURED");

    with_push(&mut f);
    let (status, body) = f.send(Method::GET, &path, Some(f.supplier), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vapid_public_key"], VAPID_PUBLIC);
    let (status, body) = f.send(Method::GET, &path, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) = f
        .send(Method::GET, &path, Some(f.administrator), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["detail"]["code"], "TRADER_REQUIRED");
}

#[tokio::test]
#[ignore = "requires the disposable desk database"]
async fn subscriptions_refuse_unsafe_endpoints_and_bad_keys() {
    let mut f = DeskFixture::new().await;
    with_push(&mut f);
    for endpoint in [
        "http://push.example.test/send/one",
        "https://127.0.0.1/send/one",
        "https://[::1]/send/one",
        "https://169.254.169.254/latest",
        "https://localhost/send/one",
        "https://metadata.google.internal/computeMetadata",
        "https://push.example.test:8443/send/one",
    ] {
        let (status, body) = subscribe(&f, f.buyer, endpoint).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{endpoint}: {body}"
        );
        assert_eq!(body["detail"]["code"], "PUSH_ENDPOINT_INVALID");
    }
    let short_key = URL_SAFE_NO_PAD.encode(&bytes(BROWSER_PUBLIC)[..64]);
    let short_auth = URL_SAFE_NO_PAD.encode(&bytes(BROWSER_AUTH)[..15]);
    for (p256dh, auth) in [
        (short_key.as_str(), BROWSER_AUTH),
        (BROWSER_PUBLIC, short_auth.as_str()),
        ("not base64 !", BROWSER_AUTH),
    ] {
        let body = json!({"endpoint": "https://push.example.test/send/one",
            "p256dh": p256dh, "auth": auth});
        let (status, answer) = f
            .send(
                Method::POST,
                &format!("{DESK}/push/subscriptions"),
                Some(f.buyer),
                Some(body),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["detail"]["code"], "PUSH_KEYS_INVALID");
    }
    let mut unknown_field = subscription_body("https://push.example.test/send/one");
    unknown_field["device"] = json!("phone");
    let (status, answer) = f
        .send(
            Method::POST,
            &format!("{DESK}/push/subscriptions"),
            Some(f.buyer),
            Some(unknown_field),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_push_subscriptions")
            .await,
        0
    );
    assert!(!has_push(&f, f.buyer).await);
}

/// The owner and state of the subscription of `endpoint`.
async fn stored_owner(f: &DeskFixture, endpoint: &str) -> (Uuid, bool) {
    sqlx::query_as(
        "SELECT user_id, revoked_at IS NULL FROM public.desk_push_subscriptions \
         WHERE endpoint = $1",
    )
    .bind(endpoint)
    .fetch_one(&f.admin)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires the disposable desk database"]
async fn an_active_endpoint_moves_only_with_the_same_browser_keys() {
    let mut f = DeskFixture::new().await;
    with_push(&mut f);
    let endpoint = "https://push.example.test/send/shared-browser";
    let id = subscribed(&f, f.buyer, endpoint).await;
    assert!(has_push(&f, f.buyer).await);

    // The next user of the same browser sends the same keys: the active row
    // moves to that user, so the earlier user gets no notice on this device.
    let moved = subscribed(&f, f.other_buyer, endpoint).await;
    assert_eq!(moved, id);
    assert_eq!(stored_owner(&f, endpoint).await, (f.other_buyer, true));
    assert!(has_push(&f, f.other_buyer).await);
    assert!(!has_push(&f, f.buyer).await);
    let (status, body) = revoke(&f, f.buyer, &id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"]["code"], "PUSH_SUBSCRIPTION_NOT_FOUND");

    // A caller that knows only the endpoint cannot take an active row: other
    // keys are refused and the row stays as it is.
    let other_keys = json!({
        "endpoint": endpoint,
        "p256dh": VAPID_PUBLIC,
        "auth": URL_SAFE_NO_PAD.encode([7u8; 16]),
    });
    let path = format!("{DESK}/push/subscriptions");
    let (status, body) = f
        .send(
            Method::POST,
            &path,
            Some(f.supplier),
            Some(other_keys.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "PUSH_SUBSCRIPTION_CONFLICT");
    assert_eq!(stored_owner(&f, endpoint).await, (f.other_buyer, true));
    assert!(!has_push(&f, f.supplier).await);

    // A revoked row is free: the new keys take it.
    let (status, body) = revoke(&f, f.other_buyer, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revoked"], 1);
    let (status, body) = f
        .send(Method::POST, &path, Some(f.supplier), Some(other_keys))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["subscription"]["id"], id.as_str());
    assert_eq!(stored_owner(&f, endpoint).await, (f.supplier, true));
    assert!(has_push(&f, f.supplier).await);
    assert!(!has_push(&f, f.other_buyer).await);
    assert_eq!(
        f.count(
            "SELECT count(*) FROM public.desk_audit_events \
             WHERE kind IN ('push_subscribed', 'push_revoked')"
        )
        .await,
        4
    );
}

#[tokio::test]
#[ignore = "requires the disposable desk database"]
async fn revocations_work_while_the_desk_is_paused() {
    let mut f = DeskFixture::new().await;
    with_push(&mut f);
    let first = subscribed(&f, f.buyer, "https://push.example.test/send/first").await;
    subscribed(&f, f.buyer, "https://push.example.test/send/second").await;
    f.pause(true).await;
    let (status, body) = subscribe(&f, f.buyer, "https://push.example.test/send/third").await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert_eq!(body["detail"]["code"], "DESK_PAUSED");

    let (status, body) = revoke(&f, f.buyer, &first).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revoked"], 1);
    let (status, body) = revoke(&f, f.buyer, &first).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revoked"], 0);
    let (status, body) = revoke(&f, f.buyer, &Uuid::new_v4().to_string()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let all = format!("{DESK}/push/subscriptions");
    let (status, body) = f.send(Method::DELETE, &all, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revoked"], 1);
    let (status, body) = f.send(Method::DELETE, &all, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revoked"], 0);
    f.pause(false).await;
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_push_subscriptions WHERE revoked_at IS NULL")
            .await,
        0
    );
}

#[tokio::test]
#[ignore = "requires the disposable desk database"]
async fn delivery_encrypts_each_notice_and_revokes_a_gone_subscription() {
    let mut f = DeskFixture::new().await;
    let sender = with_push(&mut f);
    let live = "https://push.example.test/send/live";
    let gone = "https://push.example.test/send/gone";
    subscribed(&f, f.buyer, live).await;
    subscribed(&f, f.buyer, gone).await;
    sender.gone.lock().unwrap().push(gone.to_owned());
    let notice = PushNotice {
        title: "Desk alert".to_owned(),
        body: "A new card is ready.".to_owned(),
        url: "/m/desk".to_owned(),
        tag: "desk-test".to_owned(),
    };

    let report = push::deliver(&f.state, f.buyer, &notice).await.unwrap();
    assert_eq!(
        report,
        DeliveryReport {
            delivered: 1,
            revoked: 1,
            failed: 0,
        }
    );
    let sent = std::mem::take(&mut *sender.sent.lock().unwrap());
    assert_eq!(sent.len(), 2);
    for request in &sent {
        assert!([live, gone].contains(&request.endpoint.as_str()));
        let header = |name: &str| {
            request
                .headers
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
                .unwrap_or_default()
        };
        assert_eq!(header("content-encoding"), "aes128gcm");
        assert_eq!(header("ttl"), "86400");
        let authorization = header("authorization");
        assert!(authorization.starts_with("vapid t="), "{authorization}");
        assert!(authorization.ends_with(&format!(", k={VAPID_PUBLIC}")));
        // The push service sees only ciphertext; the browser key opens it.
        let text = String::from_utf8_lossy(&request.body);
        assert!(!text.contains("Desk alert"));
        let plaintext =
            push::decrypt(&bytes(BROWSER_PRIVATE), &bytes(BROWSER_AUTH), &request.body).unwrap();
        let opened: Value = serde_json::from_slice(&plaintext).unwrap();
        assert_eq!(
            opened,
            json!({"title": "Desk alert", "body": "A new card is ready.",
                "url": "/m/desk", "tag": "desk-test"})
        );
    }
    let (live_active, gone_active): (bool, bool) = sqlx::query_as(
        "SELECT bool_or(revoked_at IS NULL) FILTER (WHERE endpoint = $1), \
         bool_or(revoked_at IS NULL) FILTER (WHERE endpoint = $2) \
         FROM public.desk_push_subscriptions",
    )
    .bind(live)
    .bind(gone)
    .fetch_one(&f.admin)
    .await
    .unwrap();
    assert!(live_active);
    assert!(!gone_active);

    // The next notice goes only to the remaining subscription; a user without
    // a subscription gets none.
    let report = push::deliver(&f.state, f.buyer, &notice).await.unwrap();
    assert_eq!(report.delivered, 1);
    assert_eq!(report.revoked, 0);
    let report = push::deliver(&f.state, f.other_buyer, &notice)
        .await
        .unwrap();
    assert_eq!(report, DeliveryReport::default());
}
