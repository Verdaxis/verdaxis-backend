//! Use actual committed chat events so the recap and the quote tool cannot
//! silently drift apart on event mode, ownership, serialization or replay.
use super::*;

fn watch_path(watch: &Value) -> String {
    format!("{DESK}/watches/{}", watch["watch_id"].as_str().unwrap())
}

async fn recap(f: &Fixture, watch: &Value) -> Value {
    let request = Request::builder()
        .method(Method::GET)
        .uri(format!("{}/recap", watch_path(watch)))
        .header("authorization", format!("Bearer {}", token(f.buyer)))
        .body(Body::empty())
        .unwrap();
    let response = f.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap()
}

pub(super) async fn check(
    f: &Fixture,
    thread: Uuid,
    watch: &Value,
    delivery: &str,
    mode: &str,
) -> Value {
    let mut quote = voyage_quote_args(watch);
    quote["delivery_usd_per_mt"] = json!(delivery);
    let body = json!({
        "mode":mode,"client_turn_id":Uuid::new_v4(),
        "text":format!("Check Aurora for me at 2060 physical, {delivery} delivery, 2052 exit bid, zero other costs in USD/MT.")
    });
    let (status, turn) = f
        .turn(
            f.buyer,
            thread,
            body,
            vec![
                tool_reply("find_voyages", json!({"vessel":"Aurora"})),
                tool_reply("check_voyage", quote),
                text_reply("Here is the spread on your figures."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(
        turn["artifacts"][0]["artifact_type"], "voyage_quote",
        "{turn}"
    );
    turn["artifacts"][0].clone()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_later_check_satisfies_only_its_own_early_nudge_and_never_the_booking_deadline() {
    use verdaxis_read::desk::proactive::booking::reminder_pass;
    let (f, sender, _) = super::desk_reference::push_fixture(&[
        "https://push.example.test/send/other",
        "https://push.example.test/send/phone",
    ])
    .await;
    let now = Utc::now();
    let terms = |minutes, hours: u16| {
        let mut body = voyage_arguments();
        body["cutoff_at"] = json!(
            (now + chrono::Duration::minutes(minutes))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        );
        body["timezone"] = json!("UTC");
        body["heads_up_hours"] = json!(hours);
        body
    };
    let first = save_voyage(&f, terms(70, 2), &json!(Uuid::new_v4())).await;
    let second = save_voyage(&f, terms(80, 1), &json!(Uuid::new_v4())).await;
    let gate = sender.hold_next_response();
    assert_eq!(reminder_pass(&f.state, now).await.unwrap(), 1);
    let first_notice = sender.wait_for(1).await[0].2["url"].clone();
    // Same buyer, vessel and port, different voyage. The first reminder is
    // still relevant. This check also predates the second early reminder.
    check(&f, f.thread(f.buyer).await, &second, "22", "type").await;
    gate.notify_one();
    assert_eq!(sender.wait_for(2).await[1].2["url"], first_notice);
    let gate = sender.hold_next_response();
    assert_eq!(
        reminder_pass(&f.state, now + chrono::Duration::minutes(25))
            .await
            .unwrap(),
        1
    );
    let early = sender.wait_for(3).await[2].2["url"].clone();
    assert_ne!(early, first_notice);
    check(&f, f.thread(f.buyer).await, &second, "20", "dictate").await;
    assert_eq!(
        recap(&f, &second).await["last_check"]["spread_usd_per_mt"],
        "28"
    );
    assert!(recap(&f, &first).await["last_check"].is_null());
    gate.notify_one();
    // Both final deadlines remain independent of either optional check.
    assert_eq!(
        reminder_pass(&f.state, now + chrono::Duration::minutes(55))
            .await
            .unwrap(),
        2
    );
    assert_eq!(feed(&f, f.buyer).await.len(), 4);
    drop(f);
    let sent = sender.drained().await;
    assert_eq!(sent.len(), 7);
    assert_eq!(sent.iter().filter(|(_, _, n)| n["url"] == early).count(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn recap_and_followup_share_the_last_verified_scenario_without_reusing_inputs() {
    let f = Fixture::with_watches(true).await;
    let watch = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    assert_eq!(
        recap(&f, &watch).await,
        json!({
            "watch_id":watch["watch_id"], "revision":1, "comparator":"lt",
            "target_usd_per_mt":"35","last_check":null
        })
    );
    let thread = f.thread(f.buyer).await;
    let first = check(&f, thread, &watch, "30", "type").await;
    assert!(first["previous_check"].is_null());
    let prior = recap(&f, &watch).await["last_check"].clone();
    assert!(
        prior["checked_at"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<Utc>>()
            .is_ok()
    );
    assert_eq!(
        prior,
        json!({"checked_at":prior["checked_at"], "spread_usd_per_mt":"38",
        "required_bid_usd_per_mt":"2055","target_met":false})
    );

    // Even the same vessel at the same port is not the same watch.
    let other = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    assert!(recap(&f, &other).await["last_check"].is_null());
    let next_thread = f.thread(f.buyer).await;
    let next = check(&f, next_thread, &watch, "20.000001", "dictate").await;
    assert_eq!(next["previous_check"], prior);
    assert!(next.get("comparison").is_none());
    let history = voyage_tool_result(&f, "check_voyage");
    assert_eq!(
        history["comparison"],
        json!({
            "delivered_plus_other_costs_change_usd_per_mt":"-9.999999",
            "exit_bid_change_usd_per_mt":"0",
            "spread_change_usd_per_mt":"-9.999999",
            "effective_total_change_usd":"-4999.9995"
        })
    );
    assert_eq!(
        f.model.last_verifier_payload()["current_cards"][0]["comparison"],
        history["comparison"]
    );
    assert_eq!(
        history["previous_check"],
        json!({"checked_at":prior["checked_at"], "spread_usd_per_mt":"38",
            "delivered_plus_other_costs_usd_per_mt":"2090","exit_bid_usd_per_mt":"2052",
            "exit_bid_boundary_usd_per_mt":"2055","exit_bid_condition":"above","target_met":false})
    );
    assert_eq!(
        f.model.last_verifier_payload()["current_cards"][0]["previous_check"],
        history["previous_check"]
    );
    let current = recap(&f, &watch).await;
    assert_eq!(current["last_check"]["spread_usd_per_mt"], "28.000001");
    assert_eq!(
        current["last_check"]["required_bid_usd_per_mt"],
        "2045.000001"
    );
    assert_eq!(current["last_check"]["target_met"], true);
    assert_eq!(f.events(f.buyer, thread).await[1]["artifacts"][0], first);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_commands").await, 2);
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn recap_is_private_active_and_revision_scoped() {
    let f = Fixture::with_watches(true).await;
    let watch = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let path = watch_path(&watch);
    let read = format!("{path}/recap");
    let thread = f.thread(f.buyer).await;
    check(&f, thread, &watch, "20", "type").await;
    assert!(recap(&f, &watch).await["last_check"].is_object());
    for (user, expected) in [
        (f.other_buyer, StatusCode::NOT_FOUND),
        (f.supplier, StatusCode::FORBIDDEN),
    ] {
        let (status, body) = f.send(Method::GET, &read, Some(user), None).await;
        assert_eq!(status, expected, "{body}");
        assert!(body.get("target_usd_per_mt").is_none());
    }
    for (action, revision) in [("pause", 1), ("resume", 2), ("stop", 3)] {
        let command = json!({"command_id":Uuid::new_v4(),"expected_revision":revision});
        let (status, body) = f
            .send(
                Method::POST,
                &format!("{path}/{action}"),
                Some(f.buyer),
                Some(command),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if action == "resume" {
            let fresh = recap(&f, &watch).await;
            assert_eq!(fresh["revision"], 3);
            assert!(fresh["last_check"].is_null());
        } else {
            let (status, body) = f.send(Method::GET, &read, Some(f.buyer), None).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(body.get("target_usd_per_mt").is_none());
        }
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn recap_excludes_tainted_threads_and_recalculates_saved_checks() {
    let f = Fixture::with_watches(true).await;
    let watch = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    check(&f, thread, &watch, "30", "forwarded").await;
    assert!(recap(&f, &watch).await["last_check"].is_null());
    check(&f, thread, &watch, "20", "type").await;
    assert!(recap(&f, &watch).await["last_check"].is_null());

    let clean = f.thread(f.buyer).await;
    let card = check(&f, clean, &watch, "20", "type").await;
    assert!(card["previous_check"].is_null());
    assert!(recap(&f, &watch).await["last_check"].is_object());
    for pointer in [
        "/quote/exit_bid_usd_per_mt",
        "/result/spread_usd_per_mt",
        "/watch/target_usd_per_mt",
    ] {
        let mut changed = card.clone();
        *changed.pointer_mut(pointer).unwrap() = json!("100");
        sqlx::query("UPDATE public.desk_events SET artifacts=$2 WHERE thread_id=$1 AND kind='assistant_turn'")
            .bind(clean).bind(json!([changed])).execute(&f.admin).await.unwrap();
        assert!(recap(&f, &watch).await["last_check"].is_null(), "{pointer}");
    }
    sqlx::query(
        "UPDATE public.desk_events SET artifacts=$2 WHERE thread_id=$1 AND kind='assistant_turn'",
    )
    .bind(clean)
    .bind(json!([card]))
    .execute(&f.admin)
    .await
    .unwrap();
    sqlx::query("UPDATE public.desk_events SET content=content || jsonb_build_object('attached_untrusted_text','supplier') WHERE thread_id=$1 AND seq=1")
        .bind(clean).execute(&f.admin).await.unwrap();
    assert!(recap(&f, &watch).await["last_check"].is_null());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_model_cannot_recycle_an_old_swap_bid_into_a_fresh_check() {
    let f = Fixture::with_watches(true).await;
    let watch = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    check(&f, thread, &watch, "20", "type").await;
    let before = recap(&f, &watch).await;
    assert_eq!(before["last_check"]["spread_usd_per_mt"], "28");
    let mut args = voyage_quote_args(&watch);
    args["physical_ask_usd_per_mt"] = json!("2050");
    let (status, turn) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","client_turn_id":Uuid::new_v4(),
            "text":"Physical is down to 2050, delivery 20, no other costs. Can you check again?"}),
            vec![
                tool_reply("find_voyages", json!({"vessel":"Aurora"})),
                tool_reply("check_voyage", args),
                text_reply("What is the current swap bid to close?"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(turn["artifacts"], json!([]));
    assert!(voyage_tool_result(&f, "check_voyage")["error"].is_object());
    assert_eq!(recap(&f, &watch).await["last_check"], before["last_check"]);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_partial_lift_or_swap_exit_cannot_replace_the_last_matched_check() {
    let f = Fixture::with_watches(true).await;
    let watch = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    check(&f, thread, &watch, "30", "type").await;
    let before = recap(&f, &watch).await;
    assert_eq!(before["last_check"]["spread_usd_per_mt"], "38");
    assert_eq!(before["last_check"]["target_met"], false);
    // Even if a model reuses the original ID and all four quote fields,
    // no old-size total or verdict should become evidence for this stem.
    let ask = async |words: &str| {
        let body = json!({"mode":"type","text":words,"client_turn_id":Uuid::new_v4()});
        let (status, turn) = f
            .turn(
                f.buyer,
                thread,
                body.clone(),
                vec![
                    tool_reply("find_voyages", json!({"vessel":"Aurora"})),
                    tool_reply("check_voyage", voyage_quote_args(&watch)),
                    text_reply("Please confirm the remaining fuel and swap quantities."),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(turn["proposals"], json!([]));
        let (status, replay) = f.post_turn(f.buyer, thread, body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["artifacts"], turn["artifacts"]);
        turn
    };
    let quotes = "Physical $2060/MT plus $20 delivery, exit bid $2052/MT. No other costs.";
    for question in [
        format!("I closed 40% of Aurora’s 500 MT swap. {quotes}"),
        format!("I lifted 300 MT on Aurora. Only 200 MT remains. {quotes}"),
        "What about that now?".to_owned(),
        format!("Check Aurora again. {quotes}"),
        format!("I closed 300 MT of Aurora’s swap. I still need all 500 MT of physical. {quotes}"),
        format!("I partly unwound Aurora's swap. {quotes}"),
        format!("Aurora is not fully hedged for 500 MT anymore. {quotes}"),
        format!("These are for Vega, not Aurora. {quotes}"),
        "Aurora 已经加了300吨，实货2060，运费20，掉期平仓买价2052，无其他费用。".to_owned(),
        "Aurora 的掉期已经平仓300吨。实货2060，运费20，掉期买价2052，无其他费用。".to_owned(),
        "Aurora 的掉期已平仓40%，仍需500吨。实货2060，运费20，掉期买价2052，无其他费用。"
            .to_owned(),
    ] {
        let turn = ask(&question).await;
        assert_eq!(turn["artifacts"], json!([]), "{question}");
        assert!(voyage_tool_result(&f, "check_voyage")["error"].is_object());
        assert_eq!(recap(&f, &watch).await["last_check"], before["last_check"]);
    }
    let corrected = ask(&format!(
        "Correction. Both legs of Aurora remain fully open for 500 MT. The 40% referred to ETS. {quotes}"
    ))
    .await;
    assert_eq!(
        corrected["artifacts"][0]["result"]["effective_total_usd"],
        "1014000"
    );
    assert_eq!(
        recap(&f, &watch).await["last_check"]["spread_usd_per_mt"],
        "28"
    );
    let next = check(&f, thread, &watch, "21", "type").await;
    assert_eq!(next["previous_check"]["spread_usd_per_mt"], "28");
    assert_eq!(next["result"]["spread_usd_per_mt"], "29");
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_commands").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM desk_proposals").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_monitors").await,
        0
    );
}
