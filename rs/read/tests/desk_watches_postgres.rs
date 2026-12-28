//! Exercise manual watch commands, reviews and reminder delivery with the
//! deployed role grants on a disposable PostgreSQL. No provider is called.
#![cfg(feature = "contract-tests")]

#[path = "support/desk_spreads.rs"]
mod desk_spreads;

#[path = "support/desk_fixture.rs"]
mod desk_fixture;

use axum::http::{Method, StatusCode};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use desk_fixture::{DESK, DeskFixture};
use serde_json::{Value, json};
use uuid::Uuid;
use verdaxis_read::desk::proactive::booking::reminder_pass;

const WATCHES: &str = "/api/desk/watches";

async fn fixture() -> DeskFixture {
    // In particular, the market reactor and mandates are off.
    DeskFixture::with_desk(json!({"enabled": true, "watches_enabled": true})).await
}

fn terms() -> Value {
    json!({
        "command_id": Uuid::new_v4(),
        "vessel": "Aurora", "port": "Rotterdam", "product": "Biomethanol",
        "delivery_window": "11–12 January", "quantity_mt": "500",
        "entry_usd_per_mt": "2000", "hedge_period": "January · index A",
        "matched_long": true, "target_usd_per_mt": "35", "comparator": "lt",
        "cutoff_at": (Utc::now() + Duration::hours(2)).to_rfc3339_opts(SecondsFormat::Secs, true),
        "timezone": "Europe/Amsterdam",
    })
}

fn quote(revision: u32) -> Value {
    json!({
        "expected_revision": revision,
        "physical_ask_usd_per_mt": "2060", "delivery_usd_per_mt": "20",
        "exit_bid_usd_per_mt": "2052", "other_costs_usd_per_mt": "0",
    })
}

fn command(revision: u32) -> Value {
    json!({"command_id": Uuid::new_v4(), "expected_revision": revision})
}

async fn post(f: &DeskFixture, url: &str, body: Value, expected: StatusCode) -> Value {
    let (status, answer) = f.send(Method::POST, url, Some(f.buyer), Some(body)).await;
    assert_eq!(status, expected, "{url} returned {answer}");
    answer
}

async fn get(f: &DeskFixture, url: &str) -> Value {
    let (status, answer) = f.send(Method::GET, url, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{url} returned {answer}");
    answer
}

async fn create(f: &DeskFixture, body: Value) -> Value {
    post(f, WATCHES, body, StatusCode::CREATED).await
}

fn path(watch: &Value) -> String {
    format!("{WATCHES}/{}", watch["watch_id"].as_str().unwrap())
}

fn due(watch: &Value) -> DateTime<Utc> {
    watch["remind_at"].as_str().unwrap().parse().unwrap()
}

async fn pass(f: &DeskFixture, time: DateTime<Utc>) -> usize {
    reminder_pass(&f.state, time).await.unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn only_a_buyer_with_the_manual_switch_can_save_a_watch() {
    let disabled = DeskFixture::new().await;
    let caps = format!("{DESK}/capabilities");
    let disabled_features = get(&disabled, &caps).await;
    assert_eq!(disabled_features["watch_mode"], "off");
    assert!(disabled_features.get("booking_attention").is_none());
    post(&disabled, WATCHES, terms(), StatusCode::NOT_FOUND).await;

    let f = fixture().await;
    let features = get(&f, &caps).await;
    assert_eq!(features["watch_mode"], "manual");
    assert_eq!(features["booking_attention"], true);
    let (status, seller) = f.send(Method::GET, &caps, Some(f.supplier), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(seller.get("booking_attention").is_none());
    assert_eq!(features["proactive_enabled"], false);
    let (status, answer) = f
        .send(Method::POST, WATCHES, Some(f.supplier), Some(terms()))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["detail"]["code"], "BUYER_REQUIRED");
    let (status, _) = f.send(Method::POST, WATCHES, None, Some(terms())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for (field, value) in [
        ("matched_long", json!(false)),
        ("timezone", json!("Rotterdam/NoSuchZone")),
        ("cutoff_at", json!("2001-01-01T12:00:00Z")),
        ("quantity_mt", json!("0")),
        ("target_usd_per_mt", json!("35.0000001")),
        ("side", json!("buy")),
    ] {
        let mut input = terms();
        input[field] = value;
        post(&f, WATCHES, input, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    assert_eq!(f.count("SELECT count(*) FROM desk_requirements").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn create_and_pause_are_idempotent_even_on_another_device() {
    let f = fixture().await;
    let body = terms();
    let (watch, retry) = tokio::join!(create(&f, body.clone()), create(&f, body.clone()));
    assert_eq!(watch, retry);
    assert_eq!(watch["revision"], 1);
    assert_eq!(watch["status"], "active");
    assert_eq!(watch["reminded_at"], Value::Null);
    let cutoff: DateTime<Utc> = body["cutoff_at"].as_str().unwrap().parse().unwrap();
    assert_eq!(due(&watch), cutoff - Duration::minutes(30));
    let url = path(&watch);
    assert_eq!(get(&f, &url).await, watch);
    assert_eq!(get(&f, WATCHES).await["watches"], json!([watch]));
    let mut altered = body.clone();
    altered["quantity_mt"] = json!("600");
    let error = post(&f, WATCHES, altered, StatusCode::CONFLICT).await;
    assert_eq!(error["detail"]["code"], "WATCH_COMMAND_CONFLICT");
    let pause = format!("{url}/pause");
    let input = command(1);
    let paused = post(&f, &pause, input.clone(), StatusCode::OK).await;
    assert_eq!(paused["revision"], 2);
    assert_eq!(paused["status"], "paused");
    assert_eq!(post(&f, &pause, input, StatusCode::OK).await, paused);
    // The lost create response is still retrievable. Replaying it cannot resume.
    assert_eq!(create(&f, body).await, watch);
    assert_eq!(get(&f, &url).await, paused);
    assert_eq!(get(&f, WATCHES).await["watches"], json!([paused]));
    assert_eq!(f.count("SELECT count(*) FROM desk_requirements").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_commands").await, 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn same_organization_does_not_share_private_watch_terms() {
    let f = fixture().await;
    let watch = create(&f, terms()).await;
    let url = path(&watch);
    for (endpoint, body) in [
        (url.clone(), None),
        (format!("{url}/review"), Some(quote(1))),
        (format!("{url}/stop"), Some(command(1))),
    ] {
        let method = if body.is_none() {
            Method::GET
        } else {
            Method::POST
        };
        let (status, error) = f.send(method, &endpoint, Some(f.other_buyer), body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{error}");
        assert_eq!(error["detail"]["code"], "WATCH_NOT_FOUND");
        assert!(!error.to_string().contains("Aurora"));
    }
    let (_, page) = f
        .send(Method::GET, WATCHES, Some(f.other_buyer), None)
        .await;
    assert_eq!(page["watches"], json!([]));
    assert_eq!(get(&f, &url).await, watch);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn fresh_quotes_use_the_saved_threshold_and_never_write_a_trade() {
    let f = fixture().await;
    let watch = create(&f, terms()).await;
    let review = format!("{}/review", path(&watch));
    let q = quote(1);
    let reply = post(&f, &review, q.clone(), StatusCode::OK).await;
    assert_eq!(
        reply,
        json!({
            "watch_id": watch["watch_id"], "revision": 1, "comparator": "lt",
            "delivered_usd_per_mt": "2080", "spread_usd_per_mt": "28",
            "effective_usd_per_mt": "2028", "effective_total_usd":"1014000",
            "target_met": true, "required_bid_usd_per_mt": "2045",
        })
    );
    let mut barge = q.clone();
    barge["delivery_usd_per_mt"] = json!("30");
    let latest = post(&f, &review, barge, StatusCode::OK).await;
    assert_eq!(latest["spread_usd_per_mt"], "38");
    assert_eq!(latest["required_bid_usd_per_mt"], "2055");
    assert_eq!(latest["target_met"], false);
    let mut equal = q.clone();
    equal["exit_bid_usd_per_mt"] = json!("2045");
    assert_eq!(
        post(&f, &review, equal.clone(), StatusCode::OK).await["target_met"],
        false
    );
    let mut inclusive = terms();
    inclusive["comparator"] = json!("lte");
    let second = create(&f, inclusive).await;
    let other = format!("{}/review", path(&second));
    assert_eq!(
        post(&f, &other, equal, StatusCode::OK).await["target_met"],
        true
    );
    let mut missing_cost = q;
    missing_cost
        .as_object_mut()
        .unwrap()
        .remove("other_costs_usd_per_mt");
    post(&f, &review, missing_cost, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(watch, get(&f, &path(&watch)).await);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_commands").await, 2);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_proposals").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_mandates").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM trades").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn two_passes_emit_one_dated_feed_item_even_after_resume() {
    let f = fixture().await;
    let watch = create(&f, terms()).await;
    let at = due(&watch);
    assert_eq!(pass(&f, at - Duration::microseconds(1)).await, 0);
    // An administrator is changing the pause or daily limit. The worker
    // must defer to that transaction and leave this reminder eligible.
    let mut controls = f.admin.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(i64::from_be_bytes(*b"DESKCTRL"))
        .execute(&mut *controls)
        .await
        .unwrap();
    let skipped = tokio::time::timeout(std::time::Duration::from_secs(5), pass(&f, at)).await;
    controls.commit().await.unwrap();
    assert_eq!(skipped.unwrap(), 0);
    // An authenticated Desk read also holds the buyer row for update.
    // Skip a busy buyer without consuming the reminder or waiting on the read.
    let mut reading = f.admin.begin().await.unwrap();
    sqlx::query("SELECT id FROM public.users WHERE id = $1 FOR UPDATE")
        .bind(f.buyer)
        .fetch_one(&mut *reading)
        .await
        .unwrap();
    let busy = tokio::time::timeout(std::time::Duration::from_secs(5), pass(&f, at)).await;
    reading.commit().await.unwrap();
    assert_eq!(busy.unwrap(), 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 0);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_watches WHERE reminder_sent")
            .await,
        0
    );
    let (first, second) = tokio::join!(pass(&f, at), pass(&f, at));
    assert_eq!(first + second, 1);
    let page = get(&f, &format!("{DESK}/feed")).await;
    let events = page["items"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event["kind"], "proactive_card");
    let card = &event["artifacts"][0];
    assert_eq!(card["artifact_type"], "booking_reminder");
    assert_eq!(card["watch_id"], watch["watch_id"]);
    assert_eq!(card["revision"], 1);
    assert_eq!(card["vessel"], "Aurora");
    assert_eq!(card["port"], "Rotterdam");
    assert_eq!(card["timezone"], "Europe/Amsterdam");
    assert_eq!(card["cutoff_at"], watch["cutoff_at"]);
    assert!(card.get("entry_usd_per_mt").is_none());
    let url = path(&watch);
    let result = get(&f, &url).await;
    assert_eq!(result["revision"], 1);
    assert!(result["reminded_at"].as_str().is_some());
    assert_eq!(result["reminder_suppressed"], false);
    post(&f, &format!("{url}/pause"), command(1), StatusCode::OK).await;
    post(&f, &format!("{url}/resume"), command(2), StatusCode::OK).await;
    assert_eq!(pass(&f, at + Duration::seconds(15)).await, 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn pause_blocks_reminders_and_stale_reviews_and_stop_is_terminal() {
    let f = fixture().await;
    let watch = create(&f, terms()).await;
    let url = path(&watch);
    let review = format!("{url}/review");
    let pause = format!("{url}/pause");
    f.pause(true).await;
    assert_eq!(pass(&f, due(&watch)).await, 0);
    post(&f, &pause, command(1), StatusCode::OK).await;
    f.pause(false).await;
    let stale = post(&f, &review, quote(1), StatusCode::CONFLICT).await;
    assert_eq!(stale["detail"]["code"], "WATCH_REVISION_CONFLICT");
    post(&f, &review, quote(2), StatusCode::CONFLICT).await;
    assert_eq!(pass(&f, due(&watch)).await, 0);
    let stop = format!("{url}/stop");
    post(&f, &stop, command(1), StatusCode::CONFLICT).await;
    let stopped = post(&f, &stop, command(2), StatusCode::OK).await;
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(get(&f, WATCHES).await["watches"], json!([]));
    post(
        &f,
        &format!("{url}/resume"),
        command(3),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(pass(&f, due(&watch)).await, 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn loss_of_membership_or_cutoff_suppresses_reminder() {
    let f = fixture().await;
    let watch = create(&f, terms()).await;
    sqlx::query("UPDATE users SET organization_id = $1 WHERE id = $2")
        .bind(f.supplier_organization)
        .bind(f.buyer)
        .execute(&f.admin)
        .await
        .unwrap();
    assert_eq!(pass(&f, due(&watch)).await, 0);
    assert_eq!(get(&f, WATCHES).await["watches"], json!([]));
    sqlx::query("UPDATE users SET organization_id = $1 WHERE id = $2")
        .bind(f.buyer_organization)
        .bind(f.buyer)
        .execute(&f.admin)
        .await
        .unwrap();
    assert_eq!(pass(&f, due(&watch) + Duration::minutes(30)).await, 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn daily_wake_cap_is_respected_and_not_retried() {
    let f = fixture().await;
    let watch = create(&f, terms()).await;
    sqlx::query(
        "INSERT INTO desk_controls (scope,scope_id,max_daily_proactive_wakes,updated_by)
                 VALUES ('user',$1,0,$2)",
    )
    .bind(f.buyer)
    .bind(f.administrator)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(pass(&f, due(&watch)).await, 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices WHERE suppression_reason='daily_cap' AND event_id IS NULL").await,1);
    sqlx::query("DELETE FROM desk_controls")
        .execute(&f.admin)
        .await
        .unwrap();
    assert_eq!(pass(&f, due(&watch)).await, 0);
    let result = get(&f, &path(&watch)).await;
    assert_eq!(result["reminded_at"], Value::Null);
    assert_eq!(result["reminder_suppressed"], true);
    assert_eq!(f.count("SELECT count(*) FROM desk_events").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn failed_reminder_audit_rolls_back_event_and_claim_for_safe_retry() {
    let f = fixture().await;
    let watch = create(&f, terms()).await;
    // A NOT VALID check leaves the existing creation audit intact.
    sqlx::query(
        "ALTER TABLE desk_audit_events ADD CONSTRAINT fail_watch_audit CHECK (false) NOT VALID",
    )
    .execute(&f.admin)
    .await
    .unwrap();
    let failure = reminder_pass(&f.state, due(&watch)).await;
    sqlx::query("ALTER TABLE desk_audit_events DROP CONSTRAINT fail_watch_audit")
        .execute(&f.admin)
        .await
        .unwrap();
    assert!(failure.is_err());
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_events").await, 0);
    assert_eq!(pass(&f, due(&watch)).await, 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn app_role_can_only_append_evidence_and_cannot_delete_watches() {
    let f = fixture().await;
    let (append_only, watch_access): (bool, bool) = sqlx::query_as(
        "SELECT (SELECT bool_and(has_table_privilege(name, 'SELECT')
               AND has_table_privilege(name, 'INSERT')
               AND NOT has_table_privilege(name, 'UPDATE, DELETE, TRUNCATE'))
             FROM unnest(ARRAY['desk_requirements','desk_watch_commands','desk_watch_notices']) t(name)),
           has_table_privilege('desk_spread_watches','UPDATE')
             AND NOT has_table_privilege('desk_spread_watches','DELETE, TRUNCATE')"
    ).fetch_one(&f.app).await.unwrap();
    assert!(append_only && watch_access);
}

#[path = "support/desk_early.rs"]
mod desk_early;

#[path = "support/desk_retention.rs"]
mod desk_retention;
