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
use verdaxis_read::desk::{DeskActor, DeskRole};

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
pub(crate) struct RecordingSender {
    sent: Mutex<Vec<Sent>>,
    gone: Mutex<Vec<String>>,
    hold: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl RecordingSender {
    pub(crate) fn hold_next_response(&self) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        self.hold.lock().unwrap().replace(gate.clone());
        gate
    }

    /// Drop the fixture first. The delivery task holds its own sender
    /// reference until the entire device list is finished. A negative
    /// assertion made earlier could pass just because that task is slow.
    pub(crate) async fn drained(self: &Arc<Self>) -> Vec<(String, u32, Value)> {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while Arc::strong_count(self) != 1 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("finish all queued devices");
        self.recorded()
    }

    pub(crate) fn treat_as_gone(&self, endpoint: &str) {
        self.gone.lock().unwrap().push(endpoint.to_owned());
    }

    /// Decode the test browser's encrypted payload and the provider's TTL.
    pub(crate) fn recorded(&self) -> Vec<(String, u32, Value)> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let ttl = request
                    .headers
                    .iter()
                    .find(|(key, _)| *key == "ttl")
                    .unwrap()
                    .1
                    .parse()
                    .unwrap();
                let plain =
                    push::decrypt(&bytes(BROWSER_PRIVATE), &bytes(BROWSER_AUTH), &request.body)
                        .unwrap();
                (
                    request.endpoint.clone(),
                    ttl,
                    serde_json::from_slice(&plain).unwrap(),
                )
            })
            .collect()
    }

    pub(crate) async fn wait_for(&self, count: usize) -> Vec<(String, u32, Value)> {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while self.sent.lock().unwrap().len() < count {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expected a Web Push request");
        let sent = self.recorded();
        assert_eq!(sent.len(), count);
        sent
    }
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
        let gate = self.hold.lock().unwrap().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            outcome
        })
    }
}

/// Turn push on in the fixture state with a recording sender.
fn with_push(fixture: &mut DeskFixture) -> Arc<RecordingSender> {
    install_recording_push(&mut fixture.state)
}

pub(crate) fn install_recording_push(app: &mut verdaxis_read::AppState) -> Arc<RecordingSender> {
    let sender = Arc::new(RecordingSender::default());
    let keys = VapidKeys::from_base64url(VAPID_PUBLIC, VAPID_PRIVATE).unwrap();
    app.desk_push = Some(PushService::new(keys, sender.clone()));
    sender
}

pub(crate) fn subscription_body(endpoint: &str) -> Value {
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

/// Subscribe and return the stable row id and opaque owner binding.
async fn subscribed(f: &DeskFixture, user: Uuid, endpoint: &str) -> (String, String) {
    let (status, body) = subscribe(f, user, endpoint).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let saved = &body["subscription"];
    assert_eq!(saved["endpoint"], endpoint);
    assert_eq!(saved.as_object().unwrap().len(), 4);
    let binding = saved["subscription_binding"].as_str().unwrap();
    let mac = binding.strip_prefix("v1:").unwrap();
    assert_eq!(mac.len(), 64);
    assert!(
        mac.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    (saved["id"].as_str().unwrap().to_owned(), binding.to_owned())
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
async fn device_status_is_private_and_another_active_device_cannot_mask_its_removal() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    let mut f = DeskFixture::new().await;
    let sender = with_push(&mut f);
    let endpoint = "https://push.example.test/send/this-device";
    let (id, _) = subscribed(&f, f.buyer, endpoint).await;
    let (other, _) = subscribed(&f, f.buyer, "https://push.example.test/send/another").await;
    let verify = async |user: Uuid, id: &str, active: bool| {
        let request = Request::builder()
            .uri(format!("{DESK}/push/subscriptions/{id}"))
            .header(
                "authorization",
                format!("Bearer {}", desk_fixture::token(user)),
            )
            .body(Body::empty())
            .unwrap();
        let response = f.router().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"active": active})
        );
    };
    let path = format!("{DESK}/push/subscriptions/{id}");
    assert_eq!(
        f.send(Method::GET, &path, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    verify(f.buyer, &id, true).await;
    verify(f.other_buyer, &id, false).await;
    verify(f.buyer, &Uuid::new_v4().to_string(), false).await;
    assert_eq!(revoke(&f, f.buyer, &id).await.0, StatusCode::OK);
    assert!(has_push(&f, f.buyer).await);
    verify(f.buyer, &id, false).await;
    verify(f.buyer, &other, true).await;
    let (moved, _) = subscribed(&f, f.other_buyer, endpoint).await;
    assert_eq!(moved, id);
    f.pause(true).await;
    verify(f.buyer, &id, false).await;
    verify(f.other_buyer, &id, true).await;
    assert_eq!(revoke(&f, f.other_buyer, &id).await.0, StatusCode::OK);
    verify(f.other_buyer, &id, false).await;
    assert!(sender.recorded().is_empty());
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
    let (id, previous) = subscribed(&f, f.buyer, endpoint).await;
    assert!(has_push(&f, f.buyer).await);

    // The next user of the same browser sends the same keys: the active row
    // moves to that user, so the earlier user gets no notice on this device.
    let (moved, current) = subscribed(&f, f.other_buyer, endpoint).await;
    assert_eq!(moved, id);
    assert_ne!(current, previous);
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
    assert_ne!(
        body["subscription"]["subscription_binding"],
        current.as_str()
    );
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
    let (first, _) = subscribed(&f, f.buyer, "https://push.example.test/send/first").await;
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
    let buyer = DeskActor {
        user_id: f.buyer,
        organization_id: f.buyer_organization,
        role: DeskRole::Buyer,
    };
    let other = DeskActor {
        user_id: f.other_buyer,
        ..buyer
    };
    // The service worker uses this same endpoint and fingerprint as a test vector.
    let live = "https://push.example/first";
    let gone = "https://push.example.test/send/gone";
    let (live_id, live_binding) = subscribed(&f, f.buyer, live).await;
    let (_, gone_binding) = subscribed(&f, f.buyer, gone).await;
    assert_ne!(live_binding, gone_binding);
    assert_eq!(subscribed(&f, f.buyer, live).await.1, live_binding);
    sender.gone.lock().unwrap().push(gone.to_owned());
    let notice = PushNotice {
        title: "Desk alert".to_owned(),
        body: "A new card is ready.".to_owned(),
        url: "/m/desk".to_owned(),
        tag: "desk-test".to_owned(),
    };

    let report = push::deliver(&f.state, buyer, &notice).await.unwrap();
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
        let binding = if request.endpoint == live {
            live_binding.as_str()
        } else {
            gone_binding.as_str()
        };
        let fingerprint = if request.endpoint == live {
            "2f6a6fb678eb96439938d6f36a527b21e073b708109462050d8abc33d7f8b410"
        } else {
            "464fd19e06e0fa9ceb216786684a983dbe9275c7da7cd56b88f45b45dc009e8c"
        };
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
        assert!(!text.contains(fingerprint));
        assert!(!text.contains(binding));
        assert!(
            !request
                .headers
                .iter()
                .any(|(_, value)| value.contains(fingerprint) || value.contains(binding))
        );
        let plaintext =
            push::decrypt(&bytes(BROWSER_PRIVATE), &bytes(BROWSER_AUTH), &request.body).unwrap();
        let opened: Value = serde_json::from_slice(&plaintext).unwrap();
        assert_eq!(
            opened,
            json!({"title": "Desk alert", "body": "A new card is ready.",
                "url": "/m/desk", "tag": "desk-test", "subscription_sha256": fingerprint,
                "subscription_binding": binding})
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
    let report = push::deliver(&f.state, buyer, &notice).await.unwrap();
    assert_eq!(report.delivered, 1);
    assert_eq!(report.revoked, 0);
    let report = push::deliver(&f.state, other, &notice).await.unwrap();
    assert_eq!(report, DeliveryReport::default());

    // Two notices delivered to exactly the same browser, across an account
    // transfer. The delayed first notice must fail the second user's check.
    let (moved_id, moved_binding) = subscribed(&f, f.other_buyer, live).await;
    assert_eq!(moved_id, live_id);
    assert_ne!(moved_binding, live_binding);
    assert_eq!(
        push::deliver(&f.state, buyer, &notice).await.unwrap(),
        DeliveryReport::default()
    );
    assert_eq!(
        push::deliver(&f.state, other, &notice)
            .await
            .unwrap()
            .delivered,
        1
    );
    let sent = std::mem::take(&mut *sender.sent.lock().unwrap());
    assert_eq!(sent.len(), 2);
    for (request, expected) in sent.iter().zip([live_binding, moved_binding]) {
        assert_eq!(request.endpoint, live);
        let plaintext =
            push::decrypt(&bytes(BROWSER_PRIVATE), &bytes(BROWSER_AUTH), &request.body).unwrap();
        let opened: Value = serde_json::from_slice(&plaintext).unwrap();
        assert_eq!(opened["subscription_binding"], expected.as_str());
    }
    assert_eq!(
        f.count(
            "SELECT count(*) FROM public.desk_audit_events WHERE payload ? 'subscription_binding'"
        )
        .await,
        0
    );

    // Both markers count against the single-record limit.
    let mut full = notice;
    full.body.push_str(&"x".repeat(4096 - sent[1].body.len()));
    assert_eq!(
        push::deliver(&f.state, other, &full)
            .await
            .unwrap()
            .delivered,
        1
    );
    full.body.push('x');
    assert!(push::deliver(&f.state, other, &full).await.is_err());
    let sent = std::mem::take(&mut *sender.sent.lock().unwrap());
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body.len(), 4096);
}
