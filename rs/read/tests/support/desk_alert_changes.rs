//! Chat-driven changes, exercised through real turn and confirmation routes.
use super::*;

async fn create(f: &Fixture, actor: Uuid, args: Value) -> Value {
    let (status, created) = f
        .send(Method::POST, triggers::TRIGGERS, Some(actor), Some(args))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created["trigger"].clone()
}

fn price(value: &str) -> Value {
    json!({"kind":"price_below","config":{"market_product":PRODUCT,
        "delivery_point":POINT,"threshold_usd_per_mt":value}})
}

async fn review(f: &Fixture, actor: Uuid, text: &str, args: Value) -> (String, Value) {
    let thread = f.thread(actor).await;
    let body = json!({"text":text,"mode":"type","client_turn_id":Uuid::new_v4()});
    let (status, turn) = f
        .turn(
            actor,
            thread,
            body,
            vec![
                tool_reply("list_alerts", json!({})),
                tool_reply("draft_alert_change", args),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(turn["artifacts"].as_array().unwrap().len(), 1, "{turn}");
    let card = &turn["artifacts"][0];
    assert_eq!(card["artifact_type"], "alert_change", "{turn}");
    assert_eq!(f.events(actor, thread).await[1]["artifacts"][0], *card);
    let id = card["artifact_id"].as_str().unwrap();
    (format!("{DESK}/triggers/changes/{id}"), card.clone())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn chat_alert_changes_are_owner_scoped_and_retries_preserve_later_edits() {
    let f = Fixture::new().await;
    let existing = create(&f, f.buyer, price("905")).await;
    let hidden = create(&f, f.other_buyer, price("915")).await;
    let (path, card) = review(
        &f,
        f.buyer,
        "Change my Singapore alert to $890.50 per tonne and pause it.",
        json!({"trigger_id":existing["id"],"enabled":false,"threshold":"890.50"}),
    )
    .await;
    let listed = voyage_tool_result(&f, "list_alerts");
    assert_eq!(listed["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(listed["alerts"][0]["id"], existing["id"]);
    assert_ne!(listed["alerts"][0]["id"], hidden["id"]);
    assert_eq!(card["before"], existing);
    assert_eq!(card["after"]["config"]["threshold_usd_per_mt"], "890.5");
    assert_eq!(card["after"]["enabled"], false);
    let (status, denied) = f
        .send(Method::POST, &path, Some(f.other_buyer), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    let (status, denied) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(json!({"enabled":true})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{denied}");
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_audit_events WHERE kind='trigger_updated'")
            .await,
        0
    );
    let confirm = || f.send(Method::POST, &path, Some(f.buyer), Some(json!({})));
    let (first, second) = tokio::join!(confirm(), confirm());
    for (status, reply) in [first, second] {
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["trigger"]["id"], existing["id"]);
        assert_eq!(reply["trigger"]["enabled"], false);
        assert_eq!(reply["trigger"]["config"], card["after"]["config"]);
        assert_ne!(reply["trigger"]["updated_at"], existing["updated_at"]);
    }
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_audit_events WHERE kind='trigger_updated'")
            .await,
        1
    );
    let item = format!("{DESK}/triggers/{}", existing["id"].as_str().unwrap());
    let (status, patched) = f
        .send(
            Method::PATCH,
            &item,
            Some(f.buyer),
            Some(json!({"enabled":true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    let (status, replay) = confirm().await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["trigger"], patched["trigger"]);
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_audit_events WHERE kind='trigger_updated'")
            .await,
        2
    );
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn chat_alert_change_detects_a_duplicate_or_a_new_revision_even_with_identical_terms() {
    let f = Fixture::new().await;
    let existing = create(&f, f.buyer, price("910")).await;
    let (path, _) = review(
        &f,
        f.buyer,
        "Move my alert down to $880.",
        json!({"trigger_id":existing["id"],"threshold":"880.00"}),
    )
    .await;
    create(&f, f.buyer, price("880")).await;
    let confirm = || f.send(Method::POST, &path, Some(f.buyer), Some(json!({})));
    let (status, refused) = confirm().await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["detail"]["code"], "TRIGGER_EXISTS");
    let item = format!("{DESK}/triggers/{}", existing["id"].as_str().unwrap());
    for enabled in [false, true] {
        let (status, reply) = f
            .send(
                Method::PATCH,
                &item,
                Some(f.buyer),
                Some(json!({"enabled":enabled})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    let (status, stale) = confirm().await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["detail"]["code"], "TRIGGER_CHANGED");
    let (status, _) = f.send(Method::DELETE, &item, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, deleted) = confirm().await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{deleted}");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn chat_alert_brief_time_change_observes_the_profile_revision_and_preserves_preferences() {
    let f = Fixture::new().await;
    let existing = create(
        &f,
        f.supplier,
        json!({"kind":"morning_brief","config":{},"enabled":false}),
    )
    .await;
    let args = json!({"trigger_id":existing["id"],"enabled":true,"hour_utc":6,"minute_utc":30});
    let request = "Resume my morning brief and send it at 06:30 UTC.";
    let (path, _) = review(&f, f.supplier, request, args.clone()).await;
    let profile = format!("{DESK}/profile");
    let newer = json!({"enabled":false,"hour_utc":9,"minute_utc":15});
    let (status, reply) = f
        .send(
            Method::PUT,
            &profile,
            Some(f.supplier),
            Some(json!({"brief_schedule":newer,"preferred_hubs":[POINT],"daily_budget_cents":800})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, stale) = f
        .send(Method::POST, &path, Some(f.supplier), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["detail"]["code"], "TRIGGER_CHANGED");
    let (path, card) = review(&f, f.supplier, request, args).await;
    assert_eq!(card["before"]["brief_schedule"], newer);
    assert_eq!(card["before"]["enabled"], false);
    let (status, saved) = f
        .send(Method::POST, &path, Some(f.supplier), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["trigger"]["enabled"], true);
    let moved = json!({"enabled":false,"hour_utc":6,"minute_utc":30});
    assert_eq!(saved["trigger"]["brief_schedule"], moved);
    let (_, current) = f.send(Method::GET, &profile, Some(f.supplier), None).await;
    assert_eq!(current["brief_schedule"], moved);
    assert_eq!(current["preferred_hubs"], json!([POINT]));
    assert_eq!(current["daily_budget_cents"], 800);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn current_settings_verify_saved_prices_without_becoming_market_evidence() {
    let f = Fixture::new().await;
    let saved = create(&f, f.buyer, price("905")).await;
    let (status, _) = create_mandate(&f, f.buyer, mandate_body(Uuid::new_v4())).await;
    assert_eq!(status, StatusCode::CREATED);
    let thread = f.thread(f.buyer).await;
    let (status, turn) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"What are my Singapore alert and rule limits?"}),
            vec![
                tool_reply("list_alerts", json!({})),
                tool_reply("list_mandates", json!({})),
                text_reply(
                    "Your alert is $905 per tonne. Your buying rule is capped at $910 per tonne.",
                ),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let payload = f.model.last_verifier_payload();
    let settings = &payload["desk_context"]["saved_settings"];
    assert_eq!(settings["alerts"][0]["config"], saved["config"]);
    assert_eq!(settings["mandates"][0]["max_price_usd"], "910.00");
    assert!(settings["alerts"][0].get("id").is_none());
    assert_eq!(payload["evidence"], json!([]));
    let (status, _) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"Is that a live offer?"}),
            vec![text_reply(
                "The $905 threshold is yours. I would need a fresh offer.",
            )],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let next = f.model.last_verifier_payload();
    assert!(next["desk_context"].get("saved_settings").is_none());
    assert_eq!(next["earlier_evidence"], json!([]));
}
