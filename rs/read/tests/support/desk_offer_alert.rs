//! The buyer approves one offer for a saved quantity, never an indicative
//! price or a standing instruction to buy. All checks use the real reactor.
use super::desk_physical_booking::{physical, request, schedule};
use super::desk_port_comparison::{market, quote};
use super::*;

const ALL: &str = "/api/desk/triggers?include_physical=true";
const TRIGGERS: &str = "/api/desk/triggers";
const STRICT: &str =
    "Let me know if I can get all 500 MT for Aurora below $950 before booking closes.";
const INCLUSIVE: &str = "如果 Aurora 的 500 MT 现货报价不高于每吨 950 美元，提醒我一次。";

fn enable(f: &mut Fixture, on: bool) {
    Arc::make_mut(&mut f.state.config)
        .phase2
        .desk
        .physical_offer_alerts_enabled = on;
    physical(f, true);
}

async fn save(f: &Fixture, port: &str, spot: bool) -> Value {
    let mut proposed = request(schedule());
    proposed["command_id"] = json!(Uuid::new_v4());
    proposed["port"] = json!(port);
    if spot {
        proposed["delivery_window"] = json!("SPOT");
    }
    let (status, watch) = f
        .send(
            Method::POST,
            "/api/desk/watches",
            Some(f.buyer),
            Some(proposed),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{watch}");
    watch
}

async fn fixture() -> (Fixture, Value, Uuid) {
    let (mut f, full, _) = market().await;
    enable(&mut f, true);
    let watch = save(&f, "Rotterdam", true).await;
    (f, watch, full)
}

fn message(text: &str) -> Value {
    json!({"mode":"type","client_turn_id":Uuid::new_v4(),"text":text})
}

const WORDS: &str = "Please check the terms on the card.";

/// The model finds the saved voyage, then drafts the buyer's own target.
fn offer_replies(watch: &Value, comparator: &str) -> Vec<ChatReply> {
    vec![
        tool_reply("find_voyages", json!({"vessel":"Aurora"})),
        tool_reply(
            "draft_offer_alert",
            json!({"watch_id":watch["watch_id"],"comparator":comparator,"target_usd_per_mt":"950"}),
        ),
        text_reply(WORDS),
    ]
}

async fn send(f: &Fixture, thread: Uuid, input: Value, replies: Vec<ChatReply>) -> Value {
    let (status, response) = f.turn(f.buyer, thread, input, replies).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["proposals"], json!([]));
    assert_eq!(
        response["assistant_event"]["content"]["guard"]["replaced"],
        false
    );
    response
}

/// The strict or inclusive reading that the buyer's words ask for.
fn comparator(text: &str) -> &'static str {
    if text == INCLUSIVE { "lte" } else { "lt" }
}

fn review(response: &Value, watch: &Value) -> Value {
    let [card] = response["artifacts"].as_array().unwrap().as_slice() else {
        panic!("{response}")
    };
    assert_eq!(card["artifact_type"], "physical_offer_draft");
    let terms = &card["terms"];
    assert_eq!(terms["watch_id"], watch["watch_id"]);
    assert_eq!(terms["revision"], watch["revision"]);
    assert_eq!(terms["vessel"], "Aurora");
    assert_eq!(terms["delivery_point"], "Rotterdam");
    assert_eq!(terms["market_product"], "BIO_METHANOL");
    assert_eq!(terms["availability_window"], "SPOT");
    assert_eq!(terms["quantity_mt"], "500");
    assert_eq!(terms["target_usd_per_mt"], "950");
    assert_eq!(terms["expires_at"], watch["cutoff_at"]);
    assert!(terms.get("entry_usd_per_mt").is_none());
    assert!(terms.get("ask_usd_per_mt").is_none());
    card.clone()
}

async fn draft(f: &Fixture, watch: &Value, text: &str) -> Value {
    let thread = f.thread(f.buyer).await;
    draft_in(f, thread, watch, text).await
}

async fn draft_in(f: &Fixture, thread: Uuid, watch: &Value, text: &str) -> Value {
    let replies = offer_replies(watch, comparator(text));
    let response = send(f, thread, message(text), replies).await;
    let content = &response["assistant_event"]["content"];
    assert_eq!(content["reply"], WORDS);
    let card = review(&response, watch);
    assert_eq!(
        content["turn_evidence"],
        json!([{"physical_offer":card["terms"]}])
    );
    card
}

fn id(card: &Value) -> &str {
    card["artifact_id"].as_str().unwrap()
}

async fn accept(f: &Fixture, card: &Value, user: Uuid, body: Value, expected: StatusCode) -> Value {
    let path = format!("{TRIGGERS}/from-physical-offer/{}", id(card));
    let (status, response) = f.send(Method::POST, &path, Some(user), Some(body)).await;
    assert_eq!(status, expected, "{response}");
    response
}

async fn confirm(f: &Fixture, card: &Value) -> Value {
    accept(f, card, f.buyer, json!({}), StatusCode::OK).await
}

async fn get(f: &Fixture, user: Uuid, path: &str) -> Value {
    let (status, response) = f.send(Method::GET, path, Some(user), None).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    response
}

async fn decision(f: &Fixture, card: &Value, expected: &str) {
    let path = format!("{TRIGGERS}?physical_offer_id={}", id(card));
    let mine = get(f, f.buyer, &path).await;
    assert_eq!(
        mine["decision"],
        json!({"id":id(card),"watch_status":expected})
    );
    for user in [f.other_buyer, f.supplier] {
        let theirs = get(f, user, &path).await;
        assert_eq!(theirs, json!({"triggers":[]}));
    }
}

async fn no_order(f: &Fixture) {
    for sql in [
        "SELECT count(*) FROM public.desk_proposals WHERE side='BID'",
        "SELECT count(*) FROM public.orderbook_orders WHERE side='BID'",
        "SELECT count(*) FROM public.desk_mandates",
        "SELECT count(*) FROM public.trades",
    ] {
        assert_eq!(f.count(sql).await, 0, "{sql}");
    }
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn one_short_answer_preserves_the_exact_lot_until_the_owner_confirms_once() {
    let (f, watch, _) = fixture().await;
    for user in [f.buyer, f.supplier] {
        let flags = get(&f, user, "/api/desk/capabilities").await;
        assert_eq!(
            flags["physical_offer_alerts"] == true,
            user == f.buyer,
            "{flags}"
        );
    }
    let thread = f.thread(f.buyer).await;
    let first = send(
        &f,
        thread,
        message("Ping me when one offer covers all 500 MT below $950."),
        vec![text_reply("Which vessel is it for?")],
    )
    .await;
    assert_eq!(first["artifacts"], json!([]));
    // The target comes from the earlier message of the same buyer.
    let input = message("For Aurora.");
    let answer = send(&f, thread, input.clone(), offer_replies(&watch, "lt")).await;
    let card = review(&answer, &watch);
    assert_eq!(card["terms"]["comparator"], "lt");
    let result = voyage_tool_result(&f, "draft_offer_alert");
    assert_eq!(result["active"], false);
    assert!(!result.to_string().contains("watch_id"));
    let calls = f.model.calls();
    let replay = send(&f, thread, input, Vec::new()).await;
    assert_eq!(review(&replay, &watch), card);
    assert_eq!(f.model.calls(), calls);
    assert_eq!(get(&f, f.buyer, ALL).await["triggers"], json!([]));
    assert!(feed(&f, f.buyer).await.is_empty());
    for user in [f.other_buyer, f.supplier] {
        accept(&f, &card, user, json!({}), StatusCode::NOT_FOUND).await;
    }
    accept(
        &f,
        &card,
        f.buyer,
        json!({"target_usd_per_mt":"1000"}),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let (left, right) = tokio::join!(confirm(&f, &card), confirm(&f, &card));
    assert_eq!(left, right);
    let row = &left["trigger"];
    assert_eq!(row["id"], id(&card));
    assert_eq!(row["kind"], "physical_offer");
    assert_eq!(row["watch_status"], "active");
    assert_eq!(row["enabled"], true);
    assert_eq!(row["config"], card["terms"]);
    assert!(left.get("physical_offer").is_none());
    assert_eq!(get(&f, f.buyer, TRIGGERS).await["triggers"], json!([]));
    assert_eq!(get(&f, f.buyer, ALL).await["triggers"], json!([row]));
    decision(&f, &card, "active").await;
    no_order(&f).await;
}

async fn size(f: &Fixture, order: Uuid, remaining: i32) {
    let changed = sqlx::query(
        "UPDATE public.orderbook_orders SET remaining_quantity_mt=$2::int,
        updated_at=now(),version=version+1 WHERE id=$1 AND side='ASK'",
    )
    .bind(order)
    .bind(remaining)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn strict_target_waits_for_fresh_full_quantity_and_two_workers_can_only_notify_once() {
    let (f, watch, full) = fixture().await;
    let card = draft(&f, &watch, STRICT).await;
    size(&f, full, 499).await;
    quote(&f, full, 845).await;
    assert_eq!(
        confirm(&f, &card).await["trigger"]["watch_status"],
        "active"
    );
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    size(&f, full, 500).await;
    quote(&f, full, 950).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(
        feed(&f, f.buyer).await.is_empty(),
        "below excludes equality"
    );
    quote(&f, full, 945).await;
    sqlx::query(
        "UPDATE public.orderbook_orders SET updated_at=now()-interval '16 minutes' WHERE id=$1",
    )
    .bind(full)
    .execute(&f.admin)
    .await
    .unwrap();
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(
        feed(&f, f.buyer).await.is_empty(),
        "an old offer is not actionable"
    );
    decision(&f, &card, "active").await;
    quote(&f, full, 945).await;
    let now = Utc::now();
    tokio::join!(
        reactor::market_pass(&f.state, now),
        reactor::market_pass(&f.state, now)
    );
    quote(&f, full, 940).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    let rows = feed(&f, f.buyer).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let opportunity = &rows[0]["artifacts"][0];
    assert_eq!(opportunity["trigger_kind"], "physical_offer");
    assert_eq!(opportunity["provenance"], "LIVE");
    assert!(opportunity["recommended_proposal_id"].is_null());
    let notice = &opportunity["physical_offer_alert"];
    assert_eq!(notice["trigger_id"], id(&card));
    assert_eq!(notice["terms"], card["terms"]);
    let q = &notice["physical_offer"];
    assert_eq!(q["ask_usd_per_mt"], "945");
    assert_eq!(q["available_mt"], "500");
    assert_eq!(q["quantity_mt"], "500");
    for field in [
        "swap",
        "hedge",
        "spread",
        "supplier_id",
        "delivery_usd_per_mt",
        "order_id",
    ] {
        assert!(q.get(field).is_none());
    }
    assert!(feed(&f, f.other_buyer).await.is_empty());
    let replay = confirm(&f, &card).await;
    assert_eq!(replay["trigger"]["watch_status"], "fired");
    assert!(!replay.to_string().contains("ask_usd_per_mt"));
    assert_eq!(get(&f, f.buyer, ALL).await["triggers"], json!([]));
    decision(&f, &card, "fired").await;
    no_order(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn an_inclusive_offer_met_at_approval_is_a_quiet_historical_receipt() {
    let (f, watch, full) = fixture().await;
    let card = draft(&f, &watch, INCLUSIVE).await;
    assert_eq!(card["terms"]["comparator"], "lte");
    quote(&f, full, 950).await;
    let receipt = confirm(&f, &card).await;
    let row = &receipt["trigger"];
    assert_eq!(row["watch_status"], "already_met");
    assert_eq!(row["enabled"], false);
    assert!(row["last_fired_at"].is_null());
    assert_eq!(receipt["physical_offer"]["ask_usd_per_mt"], "950");
    quote(&f, full, 995).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert_eq!(
        confirm(&f, &card).await,
        receipt,
        "the retry is not a new offer"
    );
    quote(&f, full, 880).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    decision(&f, &card, "already_met").await;
    assert!(feed(&f, f.buyer).await.is_empty());
    assert_eq!(get(&f, f.buyer, ALL).await["triggers"], json!([]));
    no_order(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn an_older_review_and_a_second_target_cannot_override_an_approved_rule() {
    let (f, watch, _) = fixture().await;
    let thread = f.thread(f.buyer).await;
    let old = draft_in(&f, thread, &watch, STRICT).await;
    let new = draft_in(&f, thread, &watch, INCLUSIVE).await;
    let rejected = accept(&f, &old, f.buyer, json!({}), StatusCode::CONFLICT).await;
    assert_eq!(rejected["detail"]["code"], "PHYSICAL_OFFER_CHANGED");
    let saved = confirm(&f, &new).await;
    let repeated = draft(&f, &watch, STRICT).await;
    let blocked = accept(&f, &repeated, f.buyer, json!({}), StatusCode::CONFLICT).await;
    assert_eq!(blocked["detail"]["code"], "TRIGGER_EXISTS");
    assert_eq!(confirm(&f, &new).await, saved);
    assert_eq!(
        get(&f, f.buyer, ALL).await["triggers"],
        json!([saved["trigger"]])
    );
    no_order(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_draft_uses_the_saved_stem_and_a_target_that_the_buyer_gave() {
    let (mut f, _, _) = market().await;
    enable(&mut f, true);
    let refused = async |f: &Fixture, text: &str, tool: &str, arguments: Value| {
        let replies = vec![
            tool_reply(tool, arguments),
            text_reply("Which target and voyage should I use?"),
        ];
        let turn = send(f, f.thread(f.buyer).await, message(text), replies).await;
        assert_eq!(turn["artifacts"], json!([]), "{text}");
        let result = voyage_tool_result(f, tool);
        assert!(result["error"].is_object(), "{result}");
        result["error"]["message"].as_str().unwrap().to_owned()
    };
    let offer = |watch: &Value, target: &str| json!({"watch_id":watch["watch_id"],"comparator":"lt","target_usd_per_mt":target});
    let tool = "draft_offer_alert";
    // A dated delivery is not SPOT, so no alert can stand for it.
    let dated = save(&f, "Houston", false).await;
    assert_ne!(dated["delivery_window"], "SPOT");
    refused(&f, STRICT, tool, offer(&dated, "950")).await;

    let watch = save(&f, "rotterdam", true).await;
    let reason = refused(&f, STRICT, tool, offer(&watch, "940")).await;
    assert!(reason.contains("did not give this target"), "{reason}");
    refused(
        &f,
        STRICT,
        tool,
        offer(&json!({"watch_id":Uuid::new_v4()}), "950"),
    )
    .await;
    // The saved voyage alone sets the grade, size, port and deadline.
    let mut resized = offer(&watch, "950");
    resized["quantity_mt"] = json!("550");
    refused(&f, STRICT, tool, resized).await;
    // A general price alert must not stand in for a whole-stem request.
    let price_only = json!({"kind":"price_below","config":{"market_product":PRODUCT,
        "delivery_point":"Rotterdam","threshold_usd_per_mt":"950"}});
    let reason = refused(&f, STRICT, "draft_alert", price_only).await;
    assert!(reason.contains("draft_offer_alert"), "{reason}");

    let card = draft(&f, &watch, INCLUSIVE).await;
    assert_eq!(card["terms"]["comparator"], "lte");
    assert_eq!(get(&f, f.buyer, ALL).await["triggers"], json!([]));
    no_order(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_disabled_offering_is_quiet_but_can_be_cancelled_and_never_rearms_on_replay() {
    let (mut f, watch, full) = fixture().await;
    let card = draft(&f, &watch, STRICT).await;
    let receipt = confirm(&f, &card).await;
    enable(&mut f, false);
    let flags = get(&f, f.buyer, "/api/desk/capabilities").await;
    assert!(flags.get("physical_offer_alerts").is_none());
    assert_eq!(flags["manage_physical_offer_alerts"], true);
    assert_eq!(confirm(&f, &card).await, receipt);
    quote(&f, full, 900).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    let path = format!("{TRIGGERS}/{}", id(&card));
    let (status, stopped) = f.send(Method::DELETE, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["deleted"]["watch_status"], "inactive");
    enable(&mut f, true);
    let denied = accept(&f, &card, f.buyer, json!({}), StatusCode::CONFLICT).await;
    assert_eq!(denied["detail"]["code"], "TRIGGER_REMOVED");
    decision(&f, &card, "inactive").await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    no_order(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn pausing_the_saved_requirement_retires_its_price_watch_and_all_old_reviews() {
    let (f, watch, full) = fixture().await;
    let card = draft(&f, &watch, STRICT).await;
    confirm(&f, &card).await;
    let other = draft(&f, &watch, INCLUSIVE).await;
    for (command, revision) in [("pause", 1), ("resume", 2)] {
        let path = format!(
            "/api/desk/watches/{}/{command}",
            watch["watch_id"].as_str().unwrap()
        );
        let body = json!({"expected_revision":revision,"command_id":Uuid::new_v4()});
        let (status, row) = f.send(Method::POST, &path, Some(f.buyer), Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{row}");
        assert_eq!(row["revision"], revision + 1);
        decision(&f, &card, "inactive").await;
    }
    quote(&f, full, 895).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert_eq!(
        confirm(&f, &card).await["trigger"]["watch_status"],
        "inactive"
    );
    let pending = accept(&f, &other, f.buyer, json!({}), StatusCode::CONFLICT).await;
    assert_eq!(pending["detail"]["code"], "PHYSICAL_OFFER_CHANGED");
    assert!(feed(&f, f.buyer).await.is_empty());
    no_order(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn an_offer_alert_from_a_call_is_approved_like_a_typed_one() {
    use super::desk_delivered::{begin_call, hang_up, script_call};
    let (f, watch, _) = fixture().await;
    let thread = f.thread(f.buyer).await;
    script_call(
        &f,
        STRICT,
        "draft_offer_alert",
        json!({"watch_id":watch["watch_id"],"comparator":"lt","target_usd_per_mt":"950"}),
        WORDS,
    );
    let mut socket = begin_call(&f, f.buyer, thread).await;
    let (frames, _) = voice_turn(&mut socket).await;
    hang_up(socket).await;
    assert_eq!(spoken_reply(&frames), [WORDS], "{frames:?}");
    let events = f.events(f.buyer, thread).await;
    let card = review(&events[1], &watch);
    assert_eq!(
        events[1]["content"]["turn_evidence"],
        json!([{"physical_offer":card["terms"]}])
    );
    confirm(&f, &card).await;
    decision(&f, &card, "active").await;
}
