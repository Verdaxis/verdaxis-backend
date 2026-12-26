//! Chat only proposes a pause. The owner approves its exact revision and,
//! for a scheduled restart, authorizes the future return to active trading.

use super::*;
use chrono::{DateTime, SecondsFormat, TimeDelta, Timelike};
use verdaxis_read::desk::mandates::resume_due;

fn deadline() -> DateTime<Utc> {
    (Utc::now() + TimeDelta::hours(2))
        .with_nanosecond(0)
        .unwrap()
}

async fn active(f: &Fixture) -> Value {
    let (status, mut created) = create_mandate(f, f.buyer, mandate_body(Uuid::new_v4())).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["mandate"]["status"], "active");
    created["mandate"].take()
}

async fn current(f: &Fixture) -> Value {
    let (status, mut page) = f
        .send(
            Method::GET,
            &format!("{DESK}/mandates"),
            Some(f.buyer),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["mandates"].as_array().unwrap().len(), 1);
    page["mandates"][0].take()
}

async fn draft(f: &Fixture, mandate: &Value, until: Option<DateTime<Utc>>) -> Uuid {
    let thread = f.thread(f.buyer).await;
    let mut args = json!({"mandate_id":mandate["id"]});
    let text = if let Some(time) = until {
        let wire = time.to_rfc3339_opts(SecondsFormat::Secs, true);
        args["resume_at"] = json!(wire);
        format!("Pause my Singapore bio methanol mandate until {wire}.")
    } else {
        "Pause my Singapore bio methanol mandate until I resume it myself.".to_owned()
    };
    let body = json!({"text":text, "mode":"type", "client_turn_id":Uuid::new_v4()});
    let mut proposal = tool_reply("draft_mandate_pause", args.clone());
    // The model cannot turn a preview into a success receipt.
    proposal.content = "Your mandate is paused.".into();
    let replies = vec![tool_reply("list_mandates", json!({})), proposal];
    let (status, turn) = f.turn(f.buyer, thread, body.clone(), replies).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let tools = f.model.last_tools();
    for tool in ["list_mandates", "draft_mandate_pause"] {
        assert!(tools.iter().any(|name| name == tool), "{tools:?}");
    }
    let messages = f.model.last_messages();
    assert!(
        messages.contains(mandate["id"].as_str().unwrap()),
        "{messages}"
    );
    let reply = &turn["assistant_event"]["content"]["reply"];
    assert!(!reply.as_str().unwrap().is_empty());
    assert_ne!(reply, "Your mandate is paused.");
    assert_eq!(turn["artifacts"].as_array().unwrap().len(), 1, "{turn}");
    let card = &turn["artifacts"][0];
    assert_eq!(card["artifact_type"], "mandate_pause");
    assert_eq!(card["mandate"], *mandate);
    assert_eq!(card.get("resume_at"), Some(&args["resume_at"]));
    let (status, replay) = f.post_turn(f.buyer, thread, body).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["artifacts"][0], *card);
    assert_eq!(current(f).await, *mandate);
    card["artifact_id"].as_str().unwrap().parse().unwrap()
}

async fn approve(f: &Fixture, user: Uuid, card: Uuid, body: Value) -> (StatusCode, Value) {
    f.send(
        Method::POST,
        &format!("{DESK}/mandates/pause-from-chat/{card}"),
        Some(user),
        Some(body),
    )
    .await
}

async fn change(f: &Fixture, mandate: &Value, status: &str) -> (StatusCode, Value) {
    f.send(
        Method::PATCH,
        &format!("{DESK}/mandates/{}", mandate["id"].as_str().unwrap()),
        Some(f.buyer),
        Some(json!({"status":status, "expected_updated_at":mandate["updated_at"]})),
    )
    .await
}

async fn schedule(f: &Fixture, until: DateTime<Utc>) -> Value {
    let mandate = active(f).await;
    let mut passkey = register_passkey(f, f.buyer).await;
    let card = draft(f, &mandate, Some(until)).await;
    let start = step_up(
        f,
        f.buyer,
        "activate_mandate",
        &format!("pause-until:{card}"),
    )
    .await;
    let signed = json!({"webauthn_assertion":passkey.assert(&start)});
    let (status, mut result) = approve(f, f.buyer, card, signed).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let paused = result["mandate"].take();
    assert_eq!(paused["id"], mandate["id"]);
    assert_eq!(paused["status"], "paused");
    assert_eq!(
        paused["resume_at"],
        until.to_rfc3339_opts(SecondsFormat::Secs, true)
    );
    assert_ne!(paused["updated_at"], mandate["updated_at"]);
    assert_eq!(current(f).await, paused);
    paused
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn chat_pause_signed_timer_resumes_at_the_boundary_once_across_workers() {
    let f = Fixture::new().await;
    let until = deadline();
    let paused = schedule(&f, until).await;
    assert_eq!(
        resume_due(&f.state, until - TimeDelta::seconds(1))
            .await
            .unwrap(),
        0
    );
    assert_eq!(current(&f).await, paused);
    let (a, b) = tokio::join!(resume_due(&f.state, until), resume_due(&f.state, until));
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    let resumed = current(&f).await;
    assert_eq!(resumed["id"], paused["id"]);
    assert_eq!(resumed["status"], "active");
    assert!(resumed["resume_at"].is_null());
    assert_ne!(resumed["updated_at"], paused["updated_at"]);
    assert_eq!(
        resume_due(&f.state, until + TimeDelta::minutes(1))
            .await
            .unwrap(),
        0
    );
    assert_eq!(current(&f).await, resumed);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn chat_pause_rejects_another_owner_and_a_signature_for_another_card() {
    let f = Fixture::new().await;
    let mandate = active(&f).await;
    let mut passkey = register_passkey(&f, f.buyer).await;
    let card = draft(&f, &mandate, Some(deadline())).await;
    let (status, refused) = approve(&f, f.other_buyer, card, json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert!(
        !refused
            .to_string()
            .contains(mandate["id"].as_str().unwrap())
    );
    let (status, refused) = approve(&f, f.buyer, card, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["detail"]["code"], "WEBAUTHN_REQUIRED");
    let wrong = format!("pause-until:{}", Uuid::new_v4());
    let start = step_up(&f, f.buyer, "activate_mandate", &wrong).await;
    let signed = json!({"webauthn_assertion":passkey.assert(&start)});
    let (status, refused) = approve(&f, f.buyer, card, signed).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["detail"]["code"], "WEBAUTHN_CHALLENGE_INVALID");
    assert_eq!(current(&f).await, mandate);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn chat_pause_cancellation_needs_the_paused_revision_but_no_signature() {
    let f = Fixture::new().await;
    let until = deadline();
    let paused = schedule(&f, until).await;
    let mut stale = paused.clone();
    let time = paused["updated_at"]
        .as_str()
        .unwrap()
        .parse::<DateTime<Utc>>()
        .unwrap();
    stale["updated_at"] =
        json!((time - TimeDelta::microseconds(1)).to_rfc3339_opts(SecondsFormat::Micros, true));
    let (status, refused) = change(&f, &stale, "paused").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(current(&f).await, paused);
    let (status, cancelled) = change(&f, &paused, "paused").await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    let kept = &cancelled["mandate"];
    assert_eq!(kept["status"], "paused");
    assert!(kept["resume_at"].is_null());
    assert_ne!(kept["updated_at"], paused["updated_at"]);
    assert_eq!(resume_due(&f.state, until).await.unwrap(), 0);
    assert_eq!(current(&f).await, *kept);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn chat_pause_indefinite_needs_no_signature_and_does_not_auto_resume() {
    let f = Fixture::new().await;
    let mandate = active(&f).await;
    let _passkey = register_passkey(&f, f.buyer).await;
    let card = draft(&f, &mandate, None).await;
    let (status, result) = approve(&f, f.buyer, card, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let paused = &result["mandate"];
    assert_eq!(paused["status"], "paused");
    assert!(paused["resume_at"].is_null());
    assert_eq!(
        resume_due(&f.state, Utc::now() + TimeDelta::days(7))
            .await
            .unwrap(),
        0
    );
    assert_eq!(current(&f).await, *paused);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn chat_pause_old_active_card_cannot_pause_a_manually_resumed_revision() {
    let f = Fixture::new().await;
    let mandate = active(&f).await;
    let card = draft(&f, &mandate, None).await;
    let (status, paused) = change(&f, &mandate, "paused").await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    let (status, resumed) = change(&f, &paused["mandate"], "active").await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["mandate"]["status"], "active");
    let (status, stale) = approve(&f, f.buyer, card, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(current(&f).await, resumed["mandate"]);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn chat_pause_account_revocation_invalidates_the_scheduled_authority() {
    let f = Fixture::new().await;
    let until = deadline();
    schedule(&f, until).await;
    sqlx::query(
        "UPDATE public.users SET authentication_revoked_at = clock_timestamp() WHERE id = $1",
    )
    .bind(f.buyer)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(resume_due(&f.state, until).await.unwrap(), 0);
    assert_eq!(
        resume_due(&f.state, until + TimeDelta::minutes(1))
            .await
            .unwrap(),
        0
    );
    // The signed-out account can no longer use the GET route.
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_mandates WHERE status = 'paused'")
            .await,
        1
    );
    f.assert_chain_valid().await;
}
