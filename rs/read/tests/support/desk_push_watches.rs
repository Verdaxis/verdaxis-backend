//! Real delivery gates and persisted feed entries, with only the push provider
//! replaced by a recorder. No browser subscription contacts a physical device.
use super::*;
use crate::desk_push_postgres::{RecordingSender, install_recording_push, subscription_body};

const PHONE: &str = "https://push.example.test/send/phone";
const OTHER: &str = "https://push.example.test/send/other";

const REVOKED: &str = "SELECT count(*) FROM desk_push_subscriptions WHERE revoked_at IS NOT NULL";

async fn wait_for_revocations(f: &DeskFixture, count: i64) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while f.count(REVOKED).await < count {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retire the gone device");
}

fn enable_push(f: &mut DeskFixture) -> Arc<RecordingSender> {
    Arc::make_mut(&mut f.state.config)
        .phase2
        .desk
        .proactive_enabled = true;
    install_recording_push(&mut f.state)
}

async fn enroll(f: &DeskFixture, user: Uuid, endpoint: &str) -> Value {
    let (status, answer) = f
        .send(
            Method::POST,
            &format!("{DESK}/push/subscriptions"),
            Some(user),
            Some(subscription_body(endpoint)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    answer["subscription"].clone()
}

async fn linked_event(f: &DeskFixture, notice: &Value, device: &Value) -> Value {
    assert_eq!(notice["title"], "Vela");
    assert_eq!(
        notice["subscription_binding"],
        device["subscription_binding"]
    );
    assert_eq!(notice["subscription_sha256"].as_str().unwrap().len(), 64);
    let fields = notice.as_object().unwrap();
    assert_eq!(fields.len(), 7);
    assert!(fields.keys().all(|key| matches!(
        key.as_str(),
        "title"
            | "body"
            | "body_zh"
            | "url"
            | "tag"
            | "subscription_binding"
            | "subscription_sha256"
    )));
    let id = notice["url"]
        .as_str()
        .unwrap()
        .strip_prefix("/m/desk?event=")
        .unwrap();
    assert!(id.parse::<Uuid>().is_ok());
    assert_eq!(notice["tag"], format!("desk-event-{id}"));
    let path = format!("{DESK}/feed?event_id={id}");
    let page = get(f, &path).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["id"], id);
    let (status, other) = f.send(Method::GET, &path, Some(f.other_buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{other}");
    assert_eq!(other["items"], json!([]));
    page["items"][0].clone()
}

fn closing() -> Value {
    let mut input = terms();
    input["cutoff_at"] =
        json!((Utc::now() + Duration::minutes(20)).to_rfc3339_opts(SecondsFormat::Secs, true));
    input
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn overlapping_booking_passes_notify_only_active_devices_once_per_deadline() {
    let mut f = fixture().await;
    let sender = enable_push(&mut f);
    let before = get(&f, &format!("{DESK}/capabilities")).await;
    assert!(before["vapid_public_key"].is_string());
    assert_eq!(before["has_push"], false);
    let phone = enroll(&f, f.buyer, PHONE).await;
    let old = enroll(&f, f.buyer, "https://push.example.test/send/old").await;
    enroll(&f, f.other_buyer, OTHER).await;
    let path = format!("{DESK}/push/subscriptions/{}", old["id"].as_str().unwrap());
    assert_eq!(
        f.send(Method::DELETE, &path, Some(f.buyer), None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        get(&f, &format!("{DESK}/capabilities")).await["has_push"],
        true
    );
    let final_watch = create(&f, closing()).await;
    let mut early = terms();
    early["heads_up_hours"] = json!(2);
    early["cutoff_at"] =
        json!((Utc::now() + Duration::minutes(65)).to_rfc3339_opts(SecondsFormat::Secs, true));
    let early_watch = create(&f, early).await;
    let now = Utc::now();
    let (a, b) = tokio::join!(pass(&f, now), pass(&f, now));
    assert_eq!(a + b, 2);
    assert_eq!(pass(&f, now + Duration::seconds(15)).await, 0);
    let mut ids = Vec::new();
    for (endpoint, ttl, notice) in sender.wait_for(2).await {
        assert_eq!(endpoint, PHONE);
        // The check-in expires 45 minutes before cutoff. The final expires at cutoff.
        assert!((1..=20 * 60).contains(&ttl));
        let event = linked_event(&f, &notice, &phone).await;
        let card = &event["artifacts"][0];
        if card["heads_up_hours"].is_number() {
            assert_eq!(notice["body"], "Time to recheck your quotes.");
            assert_eq!(notice["body_zh"], "该核对最新报价了。");
        } else {
            assert_eq!(notice["body"], "Your booking deadline is approaching.");
            assert_eq!(notice["body_zh"], "预订即将截止。");
        }
        assert_eq!(card["artifact_type"], "booking_reminder");
        ids.push(card["watch_id"].clone());
    }
    assert!(ids.contains(&early_watch["watch_id"]));
    assert!(ids.contains(&final_watch["watch_id"]));
    assert_eq!(sender.recorded().len(), 2);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn quiet_hours_and_a_gone_device_never_erase_or_replay_a_booking() {
    let mut f = fixture().await;
    let sender = enable_push(&mut f);
    enroll(&f, f.buyer, PHONE).await;
    enroll(&f, f.other_buyer, OTHER).await;
    sender.treat_as_gone(OTHER);
    let quiet = json!({"quiet_hours":{"enabled":true,"start_hour_utc":0,"end_hour_utc":24}});
    let (status, body) = f
        .send(
            Method::PUT,
            &format!("{DESK}/profile"),
            Some(f.buyer),
            Some(quiet),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    create(&f, closing()).await;
    let (status, body) = f
        .send(Method::POST, WATCHES, Some(f.other_buyer), Some(closing()))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(pass(&f, Utc::now()).await, 2);
    let sent = sender.wait_for(1).await;
    assert_eq!(sent[0].0, OTHER);
    wait_for_revocations(&f, 1).await;
    for (user, opted_in) in [(f.buyer, true), (f.other_buyer, false)] {
        let (status, data) = f
            .send(
                Method::GET,
                &format!("{DESK}/capabilities"),
                Some(user),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(data["has_push"], opted_in);
        let (status, feed) = f
            .send(Method::GET, &format!("{DESK}/feed"), Some(user), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(feed["items"].as_array().unwrap().len(), 1);
    }
    assert_eq!(pass(&f, Utc::now()).await, 0);
    assert_eq!(sender.recorded().len(), 1);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn slow_push_does_not_stall_booking_or_send_to_a_device_revoked_while_waiting() {
    let mut f = fixture().await;
    let sender = enable_push(&mut f);
    // Newest first. Mark both ends gone so the final revocation is a
    // completion signal, independent of when the sender task is scheduled.
    enroll(&f, f.buyer, OTHER).await;
    let laptop = enroll(&f, f.buyer, "https://push.example.test/send/laptop").await;
    let phone = enroll(&f, f.buyer, PHONE).await;
    sender.treat_as_gone(PHONE);
    sender.treat_as_gone(OTHER);
    let gate = sender.hold_next_response();
    create(&f, closing()).await;
    let timeout = std::time::Duration::from_secs(5);
    let posted = tokio::time::timeout(timeout, pass(&f, Utc::now()))
        .await
        .expect("the scanner must not wait for push");
    assert_eq!(posted, 1);
    let pending = sender.wait_for(1).await;
    assert_eq!(pending[0].0, PHONE);
    assert_eq!(f.count(REVOKED).await, 0);
    linked_event(&f, &pending[0].2, &phone).await;
    let path = format!(
        "{DESK}/push/subscriptions/{}",
        laptop["id"].as_str().unwrap()
    );
    let (status, reply) =
        tokio::time::timeout(timeout, f.send(Method::DELETE, &path, Some(f.buyer), None))
            .await
            .expect("unsubscribe must not wait for push");
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(f.count(REVOKED).await, 1);
    assert_eq!(pass(&f, Utc::now()).await, 0);
    gate.notify_one();
    wait_for_revocations(&f, 3).await;
    let requests = sender.recorded();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].0, OTHER);
    assert_eq!(requests[1].2["url"], requests[0].2["url"]);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn withdrawn_leg_silences_queued_devices_even_when_the_crossing_stays_latched() {
    let mut f = configured().await;
    let sender = enable_push(&mut f);
    enroll(&f, f.buyer, OTHER).await;
    enroll(&f, f.buyer, PHONE).await;
    let watch = create(&f, terms()).await;
    let id = enable(&f, &watch).await;
    let gate = sender.hold_next_response();
    seed(&f, &id).await;
    assert_eq!(sender.wait_for(1).await[0].0, PHONE);
    let withdrawal = json!({"status":"withdrawn","quote_id":"private-swap-1",
        "observed_at":Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)});
    assert!(ingest(&f, &id, SWAP, 2, withdrawal).await);
    assert_eq!(get(&f, &endpoint(&watch)).await["state"], "waiting");
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_monitors WHERE latched")
            .await,
        1
    );
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_crossings").await,
        1
    );
    gate.notify_one();
    drop(f);
    assert_eq!(sender.drained().await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_crossing_has_one_short_lived_nudge_without_private_terms_or_prices() {
    let mut f = configured().await;
    let sender = enable_push(&mut f);
    let phone = enroll(&f, f.buyer, PHONE).await;
    let watch = create(&f, terms()).await;
    let id = enable(&f, &watch).await;
    seed(&f, &id).await;
    assert!(!ingest(&f, &id, SWAP, 1, observation(SWAP, 1)).await);
    let sent = sender.wait_for(1).await;
    let (device, ttl, notice) = &sent[0];
    assert_eq!(device, PHONE);
    assert!((1..=60).contains(ttl));
    assert_eq!(notice["body"], "Check the latest spread.");
    assert_eq!(notice["body_zh"], "查看最新价差。");
    let event = linked_event(&f, notice, &phone).await;
    assert_eq!(event["artifacts"][0]["kind"], "crossing");
    assert_eq!(event["artifacts"][0]["watch_id"], watch["watch_id"]);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_crossings").await,
        1
    );
    assert_eq!(sender.recorded().len(), 1);
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}
