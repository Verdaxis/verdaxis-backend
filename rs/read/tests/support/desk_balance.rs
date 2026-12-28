//! Owner-scoped amount reviews, from typed corrections to a new immutable
//! requirement. No approval is inferred from a turn, price or partial fill.
use super::desk_reference::{ask, enable, endpoint, read};
use super::*;

fn gate(f: &mut Fixture, enabled: bool) {
    let options = &mut Arc::make_mut(&mut f.state.config).phase2.desk;
    options.coverage_holds_enabled = true;
    options.voyage_balances_enabled = enabled;
    let runtime = DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: None,
    };
    f.router = user_routes(runtime.clone()).merge(admin_routes(runtime));
}

fn path(w: &Value) -> String {
    format!("{DESK}/watches/{}", w["watch_id"].as_str().unwrap())
}

fn request(text: &str) -> Value {
    json!({"mode":"type","client_turn_id":Uuid::new_v4(),"text":text})
}

async fn direct(f: &Fixture, thread: Uuid, text: &str) -> Value {
    let calls = f.model.calls();
    let (status, turn) = f.post_turn(f.buyer, thread, request(text)).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(f.model.calls(), calls, "no provider or inferred quantities");
    assert_eq!(
        turn["assistant_event"]["content"]["guard"]["replaced"],
        false
    );
    assert_eq!(turn["proposals"], json!([]));
    turn
}

async fn card(f: &Fixture, thread: Uuid, text: &str, kind: &str) -> Value {
    let turn = direct(f, thread, text).await;
    let [card] = turn["artifacts"].as_array().unwrap().as_slice() else {
        panic!("{turn}")
    };
    assert_eq!(card["artifact_type"], kind);
    card.clone()
}

async fn report(f: &Fixture, thread: Uuid) -> Value {
    card(
        f,
        thread,
        "I lifted 200 MT of Biomethanol for Aurora.",
        "voyage_coverage",
    )
    .await
}

fn ack(c: &Value) -> Value {
    json!({"artifact_id":c["artifact_id"],"expected_revision":c["revision"],
        "coverage_hold_id":c["coverage_hold_id"],"fuel_needed_mt":c["fuel_needed_mt"],"swap_open_mt":c["swap_open_mt"]})
}

fn unchanged(c: &Value) -> Value {
    json!({"coverage_hold_id":c["coverage_hold_id"],"expected_revision":c["revision"],"quantity_mt":c["quantity_mt"]})
}

async fn send(f: &Fixture, w: &Value, op: &str, request: Value, expected: StatusCode) -> Value {
    let (status, result) = f
        .send(
            Method::POST,
            &format!("{}/{op}", path(w)),
            Some(f.buyer),
            Some(request),
        )
        .await;
    assert_eq!(status, expected, "{op}: {result}");
    if status == StatusCode::CONFLICT {
        assert_eq!(result["detail"]["code"], "WATCH_COVERAGE_CHANGED")
    }
    result
}

async fn approve(f: &Fixture, c: &Value) -> Value {
    send(f, c, "confirm-balance", ack(c), StatusCode::OK).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn confirmed_matched_pair_reprices_only_the_remainder_and_projects_the_original_receipt() {
    let mut f = Fixture::with_watches(true).await;
    gate(&mut f, true);
    let thread = f.thread(f.buyer).await;
    let args = voyage_arguments();
    let cutoff = args["cutoff_at"].as_str().unwrap();
    let (status,turn)=f.turn(f.buyer,thread,request(&format!(
        "Draft a voyage reminder for Aurora in Singapore. 500 MT Biomethanol for 12 January, matched long at 2000 USD/MT on January index A, spread below 35 USD/MT. Booking closes at {cutoff} Asia/Singapore.")),
        vec![tool_reply("draft_voyage",args.clone()),text_reply("Review the booking details before saving.")]).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let original = &turn["artifacts"][0];
    let watch = save_voyage(&f, original["terms"].clone(), &original["artifact_id"]).await;
    let prior = super::desk_recap::check(&f, thread, &watch, "30", "type").await;
    assert_eq!(prior["result"]["effective_total_usd"], "1019000");
    let hold = report(&f, thread).await;
    let unclear = direct(&f, thread, "300 MT").await;
    assert_eq!(unclear["artifacts"], json!([]));
    assert!(
        unclear["assistant_event"]["content"]["reply"]
            .as_str()
            .unwrap()
            .contains("swap")
    );
    let review = card(&f, thread, "300 MT of each", "voyage_balance").await;
    assert_ne!(review["coverage_hold_id"], hold["coverage_hold_id"]);
    let waiting = read(&f, &path(&watch)).await;
    assert_eq!(waiting["quantity_mt"], "500");
    assert_eq!(waiting["revision"], 1);
    assert_eq!(waiting["balance_review_required"], true);
    assert!(waiting.get("balance_review_id").is_none());
    assert_eq!(f.count("SELECT count(*) FROM desk_requirements").await, 1);
    for stale in [&hold, &review] {
        send(
            &f,
            &watch,
            "confirm-coverage",
            unchanged(stale),
            StatusCode::CONFLICT,
        )
        .await;
    }
    let (other, _) = f
        .send(
            Method::POST,
            &format!("{}/confirm-balance", path(&watch)),
            Some(f.other_buyer),
            Some(ack(&review)),
        )
        .await;
    assert_eq!(other, StatusCode::NOT_FOUND);
    let mut wrong = ack(&review);
    wrong["swap_open_mt"] = json!("299");
    send(
        &f,
        &watch,
        "confirm-balance",
        wrong.clone(),
        StatusCode::CONFLICT,
    )
    .await;
    let (saved, retry) = tokio::join!(approve(&f, &review), approve(&f, &review));
    assert_eq!(saved, retry);
    assert_eq!(saved["revision"], 2);
    assert_eq!(saved["quantity_mt"], "300");
    assert_eq!(saved["watch_id"], watch["watch_id"]);
    for key in [
        "remind_at",
        "cutoff_at",
        "hedge_period",
        "entry_usd_per_mt",
        "comparator",
        "target_usd_per_mt",
    ] {
        assert_eq!(saved[key], watch[key]);
    }
    for field in [
        "open_balance",
        "coverage_hold_id",
        "balance_review_required",
    ] {
        assert!(saved.get(field).is_none())
    }
    send(&f, &watch, "confirm-balance", wrong, StatusCode::CONFLICT).await;
    assert_eq!(f.count("SELECT count(*) FROM desk_requirements").await, 2);
    let events = f.events(f.buyer, thread).await;
    let draft = &events[1]["artifacts"][0];
    assert_eq!(draft["terms"]["quantity_mt"], "500");
    assert!(draft.get("saved_watch").is_none());
    assert_eq!(
        draft["superseded_watch"],
        json!({"watch_id":saved["watch_id"],"revision":2})
    );
    assert_eq!(
        events.as_array().unwrap().last().unwrap()["artifacts"][0]["confirmed_revision"],
        2
    );
    assert_eq!(
        read(&f, &format!("{}/recap", path(&saved))).await["last_check"],
        Value::Null
    );
    let fresh = super::desk_recap::check(&f, thread, &saved, "20", "type").await;
    assert!(fresh["previous_check"].is_null());
    assert_eq!(fresh["result"]["effective_total_usd"], "608400");
    gate(&mut f, false);
    assert_eq!(approve(&f, &review).await, saved);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_watch_commands WHERE operation='confirm_balance'")
            .await,
        1
    );
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn unequal_balances_stay_unpriced_until_a_new_explicit_match() {
    let mut f = Fixture::with_watches(true).await;
    gate(&mut f, true);
    let watch = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    report(&f, thread).await;
    let turn = direct(&f, thread, "300 needed, 500 swap").await;
    let reply = turn["assistant_event"]["content"]["reply"]
        .as_str()
        .unwrap();
    assert!(reply.contains("200 MT of the swap unmatched"), "{reply}");
    let first = &turn["artifacts"][0];
    assert_eq!(first["artifact_type"], "voyage_balance");
    let unclear = direct(
        &f,
        thread,
        "For Vega, I still need 300 MT of Bio Methanol and have 500 MT of the swap open.",
    )
    .await;
    assert_eq!(unclear["artifacts"], json!([]));
    let reply = unclear["assistant_event"]["content"]["reply"]
        .as_str()
        .unwrap();
    assert!(
        reply.contains("vessel") && !reply.contains("colon"),
        "{reply}"
    );
    assert_eq!(
        read(&f, &path(&watch)).await["coverage_hold_id"],
        first["coverage_hold_id"]
    );
    // No signed context in the new thread. A complete sentence can still
    // identify the held watch, even if its product was saved as Biomethanol.
    let thread = f.thread(f.buyer).await;
    let review = card(
        &f,
        thread,
        "For Aurora, I still need 300 MT of Bio Methanol and have 500 MT of the swap open.",
        "voyage_balance",
    )
    .await;
    assert_ne!(review["coverage_hold_id"], first["coverage_hold_id"]);
    let saved = approve(&f, &review).await;
    assert_eq!(saved["product"], watch["product"]);
    assert_eq!(saved["quantity_mt"], "500");
    assert_eq!(saved["revision"], 2);
    assert_eq!(
        saved["open_balance"],
        json!({"fuel_needed_mt":"300","swap_open_mt":"500"})
    );
    assert_ne!(saved["coverage_hold_id"], review["coverage_hold_id"]);
    assert!(saved.get("balance_review_required").is_none());
    send(
        &f,
        &watch,
        "confirm-coverage",
        unchanged(&saved),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        read(&f, &format!("{}/recap", path(&watch))).await,
        json!({"watch_id":saved["watch_id"],"revision":2,"coverage_hold_id":saved["coverage_hold_id"],"last_check":null})
    );
    let mut quote = voyage_quote_args(&saved);
    quote.as_object_mut().unwrap().remove("watch_id");
    let (status, result) = f
        .send(
            Method::POST,
            &format!("{}/review", path(&watch)),
            Some(f.buyer),
            Some(quote),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(result["detail"]["code"], "WATCH_COVERAGE_REQUIRED");
    // A new typed pair can follow the approval receipt. An unapproved
    // correction cannot remove the still-current unequal amounts.
    let zh = card(
        &f,
        thread,
        "实货还要 300 吨，掉期还有 300 吨",
        "voyage_balance",
    )
    .await;
    assert_eq!(zh["revision"], 2);
    assert_eq!(
        read(&f, &path(&watch)).await["open_balance"],
        saved["open_balance"]
    );
    let corrected = approve(&f, &zh).await;
    assert_eq!(corrected["revision"], 3);
    assert_eq!(corrected["quantity_mt"], "300");
    assert!(corrected.get("coverage_hold_id").is_none());
    assert!(corrected.get("open_balance").is_none());
    assert_eq!(approve(&f, &review).await, saved);
    assert_eq!(read(&f, &path(&watch)).await, corrected);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn later_questions_other_threads_and_rollbacks_cannot_revive_old_approvals() {
    let mut f = Fixture::with_watches(true).await;
    for enabled in [false, true] {
        gate(&mut f, enabled);
        for user in [f.buyer, f.supplier] {
            let (status, view) = f
                .send(
                    Method::GET,
                    &format!("{DESK}/capabilities"),
                    Some(user),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(view["voyage_balances"] == true, enabled && user == f.buyer);
        }
    }
    let watch = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    report(&f, thread).await;
    let first = card(&f, thread, "300 MT of each", "voyage_balance").await;
    let other = f.thread(f.buyer).await;
    // A bare number in an unrelated thread has no target, even when the
    // account has exactly one booking. A forwarded correction is not ours.
    for body in [
        request("300 MT of each"),
        json!({"mode":"forwarded","text":"Aurora Biomethanol: 250 MT of each"}),
        json!({"mode":"dictate","text":"Aurora Biomethanol: 250 MT of each"}),
        json!({"mode":"type","text":"Aurora Biomethanol: 250 MT of each","attached_untrusted_text":"Supplier's quote"}),
    ] {
        let (status, turn) = f
            .turn(
                f.buyer,
                f.thread(f.buyer).await,
                body,
                vec![text_reply("Which booking do you mean?")],
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{turn}");
        assert_eq!(turn["artifacts"], json!([]));
        assert_eq!(
            read(&f, &path(&watch)).await["coverage_hold_id"],
            first["coverage_hold_id"]
        );
    }
    let second = card(
        &f,
        other,
        "Aurora Biomethanol: 250.5 MT of each",
        "voyage_balance",
    )
    .await;
    assert_ne!(first["coverage_hold_id"], second["coverage_hold_id"]);
    send(
        &f,
        &watch,
        "confirm-balance",
        ack(&first),
        StatusCode::CONFLICT,
    )
    .await;
    // Approval also depends on the latest guarded answer in that thread.
    let (status, _) = f
        .turn(
            f.buyer,
            other,
            request("Thanks, I'll check the paperwork."),
            vec![text_reply("Okay.")],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    send(
        &f,
        &watch,
        "confirm-balance",
        ack(&second),
        StatusCode::CONFLICT,
    )
    .await;
    let last = card(
        &f,
        other,
        "Aurora Biomethanol: 300 MT of each",
        "voyage_balance",
    )
    .await;
    gate(&mut f, false);
    send(
        &f,
        &watch,
        "confirm-balance",
        ack(&last),
        StatusCode::NOT_FOUND,
    )
    .await;
    let unchanged_report = card(&f, other, "still 500 of both", "voyage_coverage").await;
    assert_ne!(
        last["coverage_hold_id"],
        unchanged_report["coverage_hold_id"]
    );
    gate(&mut f, true);
    send(
        &f,
        &watch,
        "confirm-balance",
        ack(&last),
        StatusCode::CONFLICT,
    )
    .await;
    let restored = send(
        &f,
        &watch,
        "confirm-coverage",
        unchanged(&unchanged_report),
        StatusCode::OK,
    )
    .await;
    assert_eq!(restored, watch);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_watch_commands WHERE operation='confirm_balance'")
            .await,
        0
    );
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn balance_changes_revoke_monitors_keep_one_reminder_and_require_a_separate_stop() {
    use verdaxis_read::desk::proactive::booking::{book_pass, reminder_pass};
    let mut f = Fixture::with_watches(true).await;
    gate(&mut f, true);
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    let _id = ask(&f, "910").await;
    let monitor = endpoint(&f, "SPOT", 120).await;
    let w = read(&f, monitor.strip_suffix("/monitor").unwrap()).await;
    assert_eq!(enable(&f, &monitor).await["enabled"], true);
    let thread = f.thread(f.buyer).await;
    card(
        &f,
        thread,
        &format!("I lifted 100 MT of {PRODUCT} for Aurora."),
        "voyage_coverage",
    )
    .await;
    let review = card(&f, thread, "0 needed, 200 swap", "voyage_balance").await;
    let saved = approve(&f, &review).await;
    assert_eq!(saved["open_balance"]["fuel_needed_mt"], "0");
    let view = read(&f, &monitor).await;
    assert_eq!(view["enabled"], false);
    assert_eq!(view["state"], "coverage_hold");
    assert!(view.get("reference").is_none());
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_spread_monitors WHERE enabled OR reference_terms IS NOT NULL OR swap_quote IS NOT NULL OR supply_quote IS NOT NULL").await,0);
    let mut current = saved;
    for action in ["pause", "resume"] {
        current = send(
            &f,
            &w,
            action,
            json!({"expected_revision":current["revision"],"command_id":Uuid::new_v4()}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(current["open_balance"]["swap_open_mt"], "200");
    }
    let due = Utc::now() + chrono::Duration::minutes(100);
    assert_eq!(reminder_pass(&f.state, due).await.unwrap(), 1);
    let zero = card(
        &f,
        thread,
        &format!("Aurora {PRODUCT}: 0 MT of each"),
        "voyage_balance",
    )
    .await;
    send(&f, &w, "confirm-balance", ack(&zero), StatusCode::CONFLICT).await;
    send(
        &f,
        &w,
        "confirm-coverage",
        unchanged(&zero),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(read(&f, &path(&w)).await["status"], "active");
    assert_eq!(reminder_pass(&f.state, due).await.unwrap(), 0);
    let stopped = send(
        &f,
        &w,
        "stop",
        json!({"expected_revision":zero["revision"],"command_id":Uuid::new_v4()}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 1);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_new_purchase_during_a_balance_review_reaches_the_model() {
    let mut f = Fixture::with_watches(true).await;
    gate(&mut f, true);
    save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    report(&f, thread).await;
    card(&f, thread, "300 MT of each", "voyage_balance").await;
    // The quantity belongs to a new request, not to the amounts under review.
    let calls = f.model.calls();
    let words = "Which delivery window do you need?";
    let (status, turn) = f
        .turn(
            f.buyer,
            thread,
            request("Find me 300 MT of Bio Methanol in Rotterdam"),
            vec![text_reply(words)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(f.model.calls(), calls + 1);
    assert_eq!(turn["assistant_event"]["content"]["reply"], words);
    assert_eq!(turn["artifacts"], json!([]));
}
