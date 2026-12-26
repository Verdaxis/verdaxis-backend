//! Optional early booking check-ins share the daily wake budget but leave
//! the final reminder eligible and independently idempotent.
use super::*;

async fn early_watch(f: &DeskFixture, cutoff: DateTime<Utc>, hours: u16) -> Value {
    let mut body = terms();
    body["cutoff_at"] = json!(cutoff);
    body["heads_up_hours"] = json!(hours);
    create(f, body).await
}

fn tomorrow(hour: u32) -> DateTime<Utc> {
    (Utc::now().date_naive() + Duration::days(1))
        .and_hms_opt(hour, 0, 0)
        .unwrap()
        .and_utc()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn early_check_in_survives_races_and_resume_without_consuming_the_final_reminder() {
    let f = fixture().await;
    let cutoff = tomorrow(12);
    let watch = early_watch(&f, cutoff, 6).await;
    let url = path(&watch);
    let early = cutoff - Duration::hours(6);
    assert_eq!(pass(&f, early - Duration::microseconds(1)).await, 0);
    f.pause(true).await;
    assert_eq!(pass(&f, early).await, 0);
    f.pause(false).await;
    let (a, b) = tokio::join!(pass(&f, early), pass(&f, early));
    assert_eq!(a + b, 1);
    let page = get(&f, &format!("{DESK}/feed")).await;
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let card = &items[0]["artifacts"][0];
    assert_eq!(card["artifact_type"], "booking_reminder");
    assert_eq!(card["watch_id"], watch["watch_id"]);
    assert_eq!(card["heads_up_hours"], 6);
    assert_eq!(card["cutoff_at"], watch["cutoff_at"]);
    for secret in [
        "hedge_period",
        "quantity_mt",
        "entry_usd_per_mt",
        "target_usd_per_mt",
    ] {
        assert!(card.get(secret).is_none());
    }
    assert_eq!(get(&f, &url).await, watch);
    post(&f, &format!("{url}/pause"), command(1), StatusCode::OK).await;
    post(&f, &format!("{url}/resume"), command(2), StatusCode::OK).await;
    assert_eq!(pass(&f, early + Duration::hours(1)).await, 0);
    assert_eq!(pass(&f, due(&watch)).await, 1);
    assert_eq!(pass(&f, due(&watch)).await, 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 2);
    assert_eq!(f.count("SELECT count(*) FROM desk_audit_events WHERE kind='proactive_card_sent' AND payload->>'trigger_kind'='booking_heads_up'").await,1);
    let page = get(&f, &format!("{DESK}/feed")).await;
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let final_card = items
        .iter()
        .map(|e| &e["artifacts"][0])
        .find(|c| c["heads_up_hours"].is_null())
        .unwrap();
    assert_eq!(final_card["revision"], 3);
    assert_eq!(final_card["watch_id"], watch["watch_id"]);
    assert!(get(&f, &url).await["reminded_at"].is_string());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn early_check_in_expires_at_45_minutes_and_rolls_back_if_the_audit_fails() {
    let f = fixture().await;
    let cutoff = tomorrow(12);
    let watch = early_watch(&f, cutoff, 1).await;
    let early = cutoff - Duration::hours(1);
    sqlx::query(
        "ALTER TABLE desk_audit_events ADD CONSTRAINT fail_early_audit CHECK (false) NOT VALID",
    )
    .execute(&f.admin)
    .await
    .unwrap();
    let failed = reminder_pass(&f.state, early).await;
    sqlx::query("ALTER TABLE desk_audit_events DROP CONSTRAINT fail_early_audit")
        .execute(&f.admin)
        .await
        .unwrap();
    assert!(failed.is_err());
    assert_eq!(f.count("SELECT count(*) FROM desk_events").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 0);
    assert_eq!(pass(&f, cutoff - Duration::minutes(45)).await, 0);
    assert_eq!(pass(&f, due(&watch)).await, 1);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn early_check_in_leaves_the_last_daily_wake_for_the_final_but_allows_a_different_day() {
    let f = fixture().await;
    let cutoff = tomorrow(12);
    let watch = early_watch(&f, cutoff, 4).await;
    sqlx::query(
        "INSERT INTO desk_controls (scope,scope_id,max_daily_proactive_wakes,updated_by)
        VALUES ('user',$1,1,$2)",
    )
    .bind(f.buyer)
    .bind(f.administrator)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(pass(&f, cutoff - Duration::hours(4)).await, 0);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_watch_notices WHERE suppression_reason='daily_cap'")
            .await,
        1
    );
    let untouched = get(&f, &path(&watch)).await;
    assert_eq!(untouched["reminder_suppressed"], false);
    assert_eq!(untouched["reminded_at"], Value::Null);
    assert_eq!(pass(&f, due(&watch)).await, 1);
    let next = cutoff + Duration::days(3);
    early_watch(&f, next, 24).await;
    assert_eq!(pass(&f, next - Duration::hours(24)).await, 1);
    assert_eq!(pass(&f, next - Duration::hours(24)).await, 0);
}

async fn wake_limit(f: &DeskFixture, cap: i32) {
    sqlx::query(
        "INSERT INTO desk_controls (scope,scope_id,max_daily_proactive_wakes,updated_by)
         VALUES ('user',$1,$2,$3)",
    )
    .bind(f.buyer)
    .bind(cap)
    .bind(f.administrator)
    .execute(&f.admin)
    .await
    .unwrap();
}

async fn final_only(f: &DeskFixture, cutoff: DateTime<Utc>) -> Value {
    let mut body = terms();
    body["cutoff_at"] = json!(cutoff);
    create(f, body).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn an_early_check_for_tomorrow_leaves_todays_last_wake_for_another_voyage() {
    let f = fixture().await;
    wake_limit(&f, 1).await;
    let noon = tomorrow(12);
    // Midnight + 15 minutes is a next-day cutoff, but its final reminder
    // belongs to the previous day's budget.
    let final_watch = final_only(&f, noon + Duration::hours(12) + Duration::minutes(15)).await;
    let early = early_watch(&f, noon + Duration::hours(24), 24).await;
    assert_eq!(pass(&f, noon).await, 0);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_watch_notices WHERE suppression_reason='daily_cap'")
            .await,
        1
    );
    assert_eq!(pass(&f, due(&final_watch)).await, 1);
    assert!(get(&f, &path(&final_watch)).await["reminded_at"].is_string());
    assert!(get(&f, &path(&early)).await["reminded_at"].is_null());
    assert_eq!(pass(&f, due(&early)).await, 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn two_pending_finals_reserve_two_wakes_but_paused_watches_do_not() {
    let f = fixture().await;
    wake_limit(&f, 2).await;
    let noon = tomorrow(12);
    let first = early_watch(&f, noon + Duration::hours(4), 4).await;
    let second = final_only(&f, noon + Duration::hours(6)).await;
    assert_eq!(pass(&f, noon).await, 0);
    post(
        &f,
        &format!("{}/pause", path(&second)),
        command(1),
        StatusCode::OK,
    )
    .await;
    // The first check-in was durably suppressed. A different, newly due
    // check-in can take the slot freed by the pause.
    let next = early_watch(&f, noon + Duration::hours(25), 24).await;
    assert_eq!(pass(&f, noon + Duration::hours(1)).await, 1);
    let page = get(&f, &format!("{DESK}/feed")).await;
    assert_eq!(
        page["items"][0]["artifacts"][0]["watch_id"],
        next["watch_id"]
    );
    assert_eq!(pass(&f, due(&first)).await, 1);
    assert_eq!(pass(&f, due(&second)).await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn failed_closing_audit_leaves_the_early_queue_running_and_the_final_retryable() {
    let f = fixture().await;
    wake_limit(&f, 2).await;
    let noon = tomorrow(12);
    let closing = final_only(&f, noon + Duration::minutes(30)).await;
    let early = early_watch(&f, noon + Duration::hours(24), 24).await;
    sqlx::query(
        "ALTER TABLE desk_audit_events ADD CONSTRAINT fail_only_final
         CHECK (payload->>'trigger_kind' IS DISTINCT FROM 'booking_reminder') NOT VALID",
    )
    .execute(&f.admin)
    .await
    .unwrap();
    let failed = reminder_pass(&f.state, noon).await;
    sqlx::query("ALTER TABLE desk_audit_events DROP CONSTRAINT fail_only_final")
        .execute(&f.admin)
        .await
        .unwrap();
    assert!(failed.is_err());
    let page = get(&f, &format!("{DESK}/feed")).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        page["items"][0]["artifacts"][0]["watch_id"],
        early["watch_id"]
    );
    assert!(get(&f, &path(&closing)).await["reminded_at"].is_null());
    assert_eq!(pass(&f, noon + Duration::seconds(15)).await, 1);
    assert!(get(&f, &path(&closing)).await["reminded_at"].is_string());
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 2);
}
