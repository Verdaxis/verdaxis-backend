//! Contract coverage for the buyer's read-only daily booking question.
use super::*;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn voyage_attention_is_private_replayable_and_read_only() {
    let f = Fixture::with_watches(true).await;
    let mut terms = voyage_arguments();
    terms["cutoff_at"] = json!(
        (Utc::now() + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    let saved = save_voyage(&f, terms, &json!(Uuid::new_v4())).await;
    let id = saved["watch_id"].as_str().unwrap().parse::<Uuid>().unwrap();
    sqlx::query(
        "INSERT INTO desk_watch_notices (watch_id, user_id, organization_id, cutoff_at, suppression_reason)
         SELECT id, user_id, organization_id, cutoff_at, 'daily_cap' FROM desk_spread_watches WHERE id = $1"
    ).bind(id).execute(&f.admin).await.unwrap();

    let thread = f.thread(f.buyer).await;
    let question = || json!({"text":"Which voyages need attention today?", "mode":"type", "client_turn_id":Uuid::new_v4()});
    let body = question();
    let (status, turn) = f
        .turn(
            f.buyer,
            thread,
            body.clone(),
            vec![
                tool_reply("voyage_attention", json!({})),
                text_reply("Aurora is coming up first."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let content = voyage_tool_result(&f, "voyage_attention");
    let card = &turn["artifacts"][0];
    assert_eq!(card["artifact_type"], "voyage_attention", "{turn}");
    let summary = &card["summary"];
    assert_eq!(summary["items"], content["items"]);
    assert_eq!(summary["total"], 1);
    assert_eq!(summary["items"][0]["vessel"], "Aurora");
    assert_eq!(summary["items"][0]["priority"], "urgent");
    assert_eq!(summary["items"][0]["reminder"], "suppressed");
    for secret in [
        "target_usd_per_mt",
        "entry_usd_per_mt",
        "January index A",
        "watch_id",
        "quantity_mt",
    ] {
        assert!(!content.to_string().contains(secret));
        assert!(!card.to_string().contains(secret));
    }
    assert_eq!(turn["proposals"], json!([]));
    let (status, replay) = f.post_turn(f.buyer, thread, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["artifacts"], turn["artifacts"]);

    let other = f.thread(f.other_buyer).await;
    let (status, answer) = f
        .turn(
            f.other_buyer,
            other,
            question(),
            vec![
                tool_reply("voyage_attention", json!({})),
                text_reply("Nothing is due today."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["artifacts"][0]["summary"]["items"], json!([]));
    assert!(!f.model.last_messages().contains("Aurora"));
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_commands").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}
