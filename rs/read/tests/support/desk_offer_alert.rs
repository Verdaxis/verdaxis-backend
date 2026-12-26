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

async fn send(f: &Fixture, thread: Uuid, input: Value) -> Value {
    let calls = f.model.calls();
    let (status, response) = f.post_turn(f.buyer, thread, input).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["proposals"], json!([]));
    assert_eq!(
        response["assistant_event"]["content"]["guard"]["replaced"],
        false
    );
    assert_eq!(f.model.calls(), calls, "buyer terms need no model rewrite");
    response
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
    review(&send(f, thread, message(text)).await, watch)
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
    )
    .await;
    assert_eq!(first["artifacts"], json!([]));
    assert!(
        first["assistant_event"]["content"]["reply"]
            .as_str()
            .unwrap()
            .contains("vessel")
    );
    let input = message("For Aurora.");
    let answer = send(&f, thread, input.clone()).await;
    let card = review(&answer, &watch);
    assert_eq!(card["terms"]["comparator"], "lt");
    assert_eq!(review(&send(&f, thread, input).await, &watch), card);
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
    let old = review(&send(&f, thread, message(STRICT)).await, &watch);
    let new = review(&send(&f, thread, message(INCLUSIVE)).await, &watch);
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
async fn questions_never_silently_change_the_saved_grade_size_port_or_delivery_window() {
    let (mut f, _, _) = market().await;
    enable(&mut f, true);
    let dated = save(&f, "Houston", false).await;
    let thread = f.thread(f.buyer).await;
    let wrong_window = send(&f, thread, message(STRICT)).await;
    assert_eq!(wrong_window["artifacts"], json!([]));
    assert_ne!(dated["delivery_window"], "SPOT");
    let watch = save(&f, "rotterdam", true).await;
    let which = send(&f, thread, message(INCLUSIVE)).await;
    assert_eq!(which["artifacts"], json!([]));
    assert!(
        which["assistant_event"]["content"]["reply"]
            .as_str()
            .unwrap()
            .contains('港')
    );
    let named = send(&f, thread, message("在鹿特丹。")).await;
    assert_eq!(review(&named, &watch)["terms"]["comparator"], "lte");

    // A correction carries forward only the requested comparison. Even
    // when it matches the saved requirement, the buyer still has to opt in.
    for (question, correction) in [
        (
            "Alert me if 550 MT for Aurora in Rotterdam is below $950.",
            "500 MT.",
        ),
        (
            "Alert me if 500 MT for Solstice in Rotterdam is below $950.",
            "Aurora.",
        ),
        (
            "Alert me if 500 MT for Aurora in Singapore is below $950.",
            "Rotterdam.",
        ),
    ] {
        let thread = f.thread(f.buyer).await;
        let retry = send(&f, thread, message(question)).await;
        assert_eq!(retry["artifacts"], json!([]));
        let corrected = send(&f, thread, message(correction)).await;
        assert_eq!(review(&corrected, &watch)["terms"]["comparator"], "lt");
    }
    for text in [
        "Alert me if 550 MT for Aurora in Rotterdam costs below $950.",
        "Alert me if 550 MT for Aurora in Rotterdam is below $950.",
        "Alert me if 500 MT of VLSFO for Aurora in Rotterdam is below $950.",
        "Alert me if 500 MT for Aurora in Singapore is below $950.",
        "Ping me if 500 MT for Aurora in Rotterdam is below $950 including delivery.",
        "Let me know if 500 MT for Aurora in Rotterdam is under $950 until Friday.",
    ] {
        let clarification = send(&f, thread, message(text)).await;
        assert_eq!(clarification["artifacts"], json!([]), "{text}");
    }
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
