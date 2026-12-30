//! A buyer can book a physical stem without inventing a hedge. The draft is
//! conversational and read-only. Only an explicit owner command may save it.
use super::*;
use chrono::{DateTime, Duration, SecondsFormat};
use verdaxis_read::desk::proactive::booking::reminder_pass;

const WATCHES: &str = "/api/desk/watches";
const BOTH: &str = "/api/desk/watches?include_physical=true";
const HEDGE: [&str; 5] = [
    "matched_long",
    "entry_usd_per_mt",
    "hedge_period",
    "target_usd_per_mt",
    "comparator",
];

pub(super) fn physical(f: &mut Fixture, enabled: bool) {
    let desk = &mut Arc::make_mut(&mut f.state.config).phase2.desk;
    desk.watches_enabled = true;
    desk.physical_voyages_enabled = enabled;
    let runtime = DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: Some(VoiceRuntime::new(Arc::new(f.voice.clone()))),
    };
    f.router = user_routes(runtime.clone()).merge(admin_routes(runtime));
}

pub(super) fn schedule() -> DateTime<Utc> {
    (Utc::now() + Duration::hours(26))
        .format("%Y-%m-%dT%H:%M:00Z")
        .to_string()
        .parse()
        .unwrap()
}

pub(super) fn request(cutoff: DateTime<Utc>) -> Value {
    json!({
        "objective": "physical", "vessel":"Aurora", "port":"Rotterdam", "product":"Bio Methanol",
        "quantity_mt":"500", "delivery_window":(cutoff+Duration::days(2)).format("%Y-%m-%d").to_string(),
        "timezone":"UTC", "cutoff_at":cutoff.to_rfc3339_opts(SecondsFormat::Secs,true),
        "heads_up_hours":24
    })
}

pub(super) fn message(cutoff: DateTime<Utc>, zh: bool) -> String {
    let delivery = (cutoff + Duration::days(2)).format("%Y-%m-%d");
    let at = cutoff.format("%Y-%m-%d %H:%M");
    if zh {
        format!(
            "提醒我为 Aurora 在 Rotterdam 预订 500 吨生物甲醇，交付日期 {delivery}。预订截止时间为 {at} UTC。请提前 24 小时提醒我。"
        )
    } else {
        format!(
            "Remind me to book 500 MT of Bio Methanol for Aurora in Rotterdam for {delivery}. Booking closes at {at} UTC. Give me 24 hours’ notice."
        )
    }
}

fn body(text: &str) -> Value {
    json!({"mode":"type","text":text,"client_turn_id":Uuid::new_v4()})
}

fn command(terms: &Value, id: Value) -> Value {
    let mut input = terms.clone();
    input["command_id"] = id;
    input
}

fn path(watch: &Value) -> String {
    format!("{WATCHES}/{}", watch["watch_id"].as_str().unwrap())
}

fn no_hedge(object: &Value) {
    assert!(object.is_object());
    for key in HEDGE {
        assert!(object.get(key).is_none(), "{key}: {object}");
    }
}

async fn get(f: &Fixture, url: &str) -> Value {
    let (status, reply) = f.send(Method::GET, url, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{url} {reply}");
    reply
}

async fn post(f: &Fixture, url: &str, data: Value, expected: StatusCode) -> Value {
    let (status, reply) = f.send(Method::POST, url, Some(f.buyer), Some(data)).await;
    assert_eq!(status, expected, "{url} {reply}");
    reply
}

const WORDS: &str = "Please check the booking details on the card.";

/// The model reads the buyer's message and proposes these terms.
fn booking_replies(terms: &Value) -> Vec<ChatReply> {
    vec![tool_reply("draft_voyage", terms.clone()), text_reply(WORDS)]
}

async fn send(f: &Fixture, thread: Uuid, data: Value, replies: Vec<ChatReply>) -> Value {
    let (status, reply) = f.turn(f.buyer, thread, data, replies).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["proposals"], json!([]));
    assert_eq!(
        reply["assistant_event"]["content"]["reply_to"],
        reply["user_event"]["id"]
    );
    assert_eq!(
        reply["assistant_event"]["content"]["guard"]["replaced"],
        false
    );
    reply
}

fn draft(turn: &Value, expected: &Value) -> Value {
    assert_eq!(
        turn["assistant_event"]["content"]["tool_calls"],
        json!(["draft_voyage"])
    );
    let cards = turn["artifacts"].as_array().unwrap();
    assert_eq!(cards.len(), 1);
    let card = &cards[0];
    assert_eq!(card["artifact_type"], "voyage_draft");
    assert_eq!(card["terms"], *expected);
    assert!(card["saved_watch"].is_null());
    card.clone()
}

pub(super) async fn no_trades(f: &Fixture) {
    for sql in [
        "SELECT count(*) FROM public.desk_proposals WHERE side='BID'",
        "SELECT count(*) FROM public.orderbook_orders WHERE side='BID'",
        "SELECT count(*) FROM public.desk_mandates",
        "SELECT count(*) FROM public.trades",
        "SELECT count(*) FROM public.desk_proactive_triggers",
        "SELECT count(*) FROM public.desk_spread_monitors",
        "SELECT count(*) FROM public.desk_spread_crossings",
    ] {
        assert_eq!(f.count(sql).await, 0, "{sql}");
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_physical_booking_needs_explicit_save_then_delivers_two_reminders_and_stops() {
    let mut f = Fixture::with_watches(true).await;
    physical(&mut f, true);
    let cutoff = schedule();
    let terms = request(cutoff);
    let caps = format!("{DESK}/capabilities");
    assert_eq!(get(&f, &caps).await["physical_voyages"], true);
    let (status, seller) = f.send(Method::GET, &caps, Some(f.supplier), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(seller["physical_voyages"], true);
    let mut reviewed = None;
    for zh in [true, false] {
        let thread = f.thread(f.buyer).await;
        let data = body(&message(cutoff, zh));
        let first = send(&f, thread, data.clone(), booking_replies(&terms)).await;
        assert_eq!(first["replayed"], false);
        assert_eq!(first["assistant_event"]["content"]["reply"], WORDS);
        let shown = draft(&first, &terms);
        let calls = f.model.calls();
        let replay = send(&f, thread, data, Vec::new()).await;
        assert_eq!(f.model.calls(), calls);
        assert_eq!(replay["replayed"], true);
        assert_eq!(draft(&replay, &terms), shown);
        assert_eq!(f.events(f.buyer, thread).await[1]["artifacts"][0], shown);
        assert_eq!(
            f.count("SELECT count(*) FROM public.desk_requirements")
                .await,
            0
        );
        assert_eq!(
            f.count("SELECT count(*) FROM public.desk_spread_watches")
                .await,
            0
        );
        assert_eq!(
            f.count("SELECT count(*) FROM public.desk_watch_commands")
                .await,
            0
        );
        assert!(feed(&f, f.buyer).await.is_empty());
        reviewed = Some((thread, shown));
    }
    let (thread, shown) = reviewed.unwrap();
    let calls = f.model.calls();
    let input = command(&terms, shown["artifact_id"].clone());
    let save = || post(&f, WATCHES, input.clone(), StatusCode::CREATED);
    let (watch, replay) = tokio::join!(save(), save());
    assert_eq!(watch, replay);
    for (key, value) in terms.as_object().unwrap() {
        assert_eq!(&watch[key], value, "{key}");
    }
    no_hedge(&watch);
    assert_eq!(watch["status"], "active");
    assert_eq!(watch["revision"], 1);
    assert_eq!(get(&f, BOTH).await["watches"], json!([watch]));
    assert_eq!(get(&f, WATCHES).await["watches"], json!([]));
    let item = path(&watch);
    assert_eq!(get(&f, &item).await, watch);
    assert_eq!(
        f.events(f.buyer, thread).await[1]["artifacts"][0]["saved_watch"],
        watch
    );
    let recap = get(&f, &format!("{item}/recap")).await;
    assert_eq!(recap["objective"], "physical");
    assert_eq!(recap.get("last_check"), Some(&Value::Null));
    assert!(recap["physical_offer"].is_null());
    assert_eq!(recap["physical_offer_status"], "unavailable");
    no_hedge(&recap);
    for url in [&item, &format!("{item}/recap")] {
        assert_eq!(
            f.send(Method::GET, url, Some(f.other_buyer), None).await.0,
            StatusCode::NOT_FOUND
        );
    }
    let mut changed = input.clone();
    changed["quantity_mt"] = json!("600");
    let err = post(&f, WATCHES, changed, StatusCode::CONFLICT).await;
    assert_eq!(err["detail"]["code"], "WATCH_COMMAND_CONFLICT");

    let early = cutoff - Duration::hours(24);
    let closing = cutoff - Duration::minutes(30);
    assert_eq!(watch["remind_at"], json!(closing));
    for at in [early, closing] {
        assert_eq!(
            reminder_pass(&f.state, at - Duration::seconds(1))
                .await
                .unwrap(),
            0
        );
        assert_eq!(reminder_pass(&f.state, at).await.unwrap(), 1);
        assert_eq!(reminder_pass(&f.state, at).await.unwrap(), 0);
    }
    let events = feed(&f, f.buyer).await;
    assert_eq!(events.len(), 2);
    let mut heads = 0;
    for event in events {
        let note = &event["artifacts"][0];
        assert_eq!(note["artifact_type"], "booking_reminder");
        assert_eq!(note["watch_id"], watch["watch_id"]);
        assert_eq!(note["cutoff_at"], watch["cutoff_at"]);
        if !note["heads_up_hours"].is_null() {
            assert_eq!(note["heads_up_hours"], 24);
            heads += 1;
        }
        no_hedge(note);
    }
    assert_eq!(heads, 1);
    assert!(feed(&f, f.other_buyer).await.is_empty());
    let end = format!("{item}/stop");
    let stop = json!({"command_id":Uuid::new_v4(),"expected_revision":1});
    let stopped = post(&f, &end, stop.clone(), StatusCode::OK).await;
    assert_eq!(post(&f, &end, stop, StatusCode::OK).await, stopped);
    assert_eq!(stopped["revision"], 2);
    assert_eq!(stopped["status"], "stopped");
    no_hedge(&stopped);
    // A retry of the earlier command returns its old receipt, never a new schedule.
    assert_eq!(save().await, watch);
    assert_eq!(get(&f, &item).await, stopped);
    assert_eq!(
        f.events(f.buyer, thread).await[1]["artifacts"][0]["saved_watch"]["status"],
        "stopped"
    );
    assert!(
        get(&f, BOTH).await["watches"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(reminder_pass(&f.state, closing).await.unwrap(), 0);
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_watch_commands")
            .await,
        2
    );
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_watch_notices")
            .await,
        2
    );
    assert_eq!(f.model.calls(), calls, "reminders need no model");
    no_trades(&f).await;
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_physical_stem_without_a_booking_clock_asks_first_and_keeps_the_buyers_terms() {
    let mut f = Fixture::with_watches(true).await;
    physical(&mut f, true);
    let cutoff = schedule();
    let thread = f.thread(f.buyer).await;
    let when = format!("Booking closes at {} UTC.", cutoff.format("%Y-%m-%d %H:%M"));
    let prompt = message(cutoff, false).replace(&format!("{when} "), "");
    let terms = request(cutoff);
    // The model must not fill in a deadline that the buyer never gave.
    let replies = vec![
        tool_reply("draft_voyage", terms.clone()),
        text_reply("What time does booking close?"),
    ];
    let question = send(&f, thread, body(&prompt), replies).await;
    assert_eq!(question["artifacts"], json!([]));
    let refused = voyage_tool_result(&f, "draft_voyage");
    let reason = refused["error"]["message"].as_str().unwrap();
    assert!(reason.contains("local booking deadline"), "{reason}");
    assert_eq!(get(&f, BOTH).await["watches"], json!([]));
    let checked = send(&f, thread, body(&when), booking_replies(&terms)).await;
    draft(&checked, &terms);
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_watch_commands")
            .await,
        0
    );
    no_trades(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn physical_bookings_reject_hedge_commands_and_legacy_readers_keep_matched_watches() {
    let mut f = Fixture::with_watches(true).await;
    physical(&mut f, true);
    let terms = request(schedule());
    let legacy = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    assert_eq!(legacy["matched_long"], true);
    let data = command(&terms, json!(Uuid::new_v4()));
    for key in HEDGE {
        let mut mixed = data.clone();
        mixed[key] = legacy[key].clone();
        post(&f, WATCHES, mixed, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    let (status, _) = f
        .send(Method::POST, WATCHES, Some(f.supplier), Some(data.clone()))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let watch = post(&f, WATCHES, data.clone(), StatusCode::CREATED).await;
    let item = path(&watch);
    let mut quote = voyage_quote_args(&watch);
    quote.as_object_mut().unwrap().remove("watch_id");
    post(
        &f,
        &format!("{item}/review"),
        quote,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    post(
        &f,
        &format!("{item}/monitor"),
        json!({"enabled":true,"expected_revision":1,"expected_version":0}),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    for enabled in [true, false] {
        physical(&mut f, enabled);
        assert_eq!(get(&f, WATCHES).await["watches"], json!([legacy]));
        let all = get(&f, BOTH).await;
        let rows = all["watches"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.contains(&watch) && rows.contains(&legacy));
        assert_eq!(get(&f, &item).await, watch);
    }
    // A rollback prevents new saves, but a lost response for a committed
    // command must still resolve to the same private receipt.
    assert_eq!(post(&f, WATCHES, data, StatusCode::CREATED).await, watch);
    let error = post(
        &f,
        WATCHES,
        command(&terms, json!(Uuid::new_v4())),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(error["detail"]["code"], "PHYSICAL_VOYAGE_UNAVAILABLE");
    let stopped = post(
        &f,
        &format!("{item}/stop"),
        json!({"command_id":Uuid::new_v4(),"expected_revision":1}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_requirements")
            .await,
        2
    );
    no_trades(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn physical_recap_prices_only_exact_fresh_whole_stems_and_never_invents_a_swap() {
    let (mut f, planned, _) = super::desk_port_comparison::market().await;
    physical(&mut f, true);
    let mut terms = request(schedule());
    terms["quantity_mt"] = json!("3000");
    let save = |data: &Value| {
        post(
            &f,
            WATCHES,
            command(data, json!(Uuid::new_v4())),
            StatusCode::CREATED,
        )
    };
    let dated = save(&terms).await;
    let recap = get(&f, &format!("{}/recap", path(&dated))).await;
    assert!(recap["physical_offer"].is_null());
    assert_eq!(recap["physical_offer_status"], "needs_window");
    terms["delivery_window"] = json!("SPOT");
    let mut unsupported = terms.clone();
    unsupported["port"] = json!("Outside the listed ports");
    let custom = save(&unsupported).await;
    let recap = get(&f, &format!("{}/recap", path(&custom))).await;
    assert!(recap["physical_offer"].is_null());
    assert_eq!(recap["physical_offer_status"], "unsupported");
    let spot = save(&terms).await;
    let endpoint = format!("{}/recap", path(&spot));
    let current = get(&f, &endpoint).await;
    assert_eq!(current["objective"], "physical");
    assert_eq!(current.get("last_check"), Some(&Value::Null));
    no_hedge(&current);
    assert!(current.get("physical_offer_status").is_none());
    let offer = &current["physical_offer"];
    for (field, value) in [
        ("market_product", "BIO_METHANOL"),
        ("quantity_mt", "3000"),
        ("delivery_point", "Rotterdam"),
        ("availability_window", "SPOT"),
        ("ask_usd_per_mt", "1000"),
        ("available_mt", "3000"),
    ] {
        assert_eq!(offer[field], value, "{current}");
    }
    for key in ["as_of", "updated_at", "expires_at"] {
        assert!(
            offer[key]
                .as_str()
                .unwrap()
                .parse::<DateTime<Utc>>()
                .is_ok()
        );
    }
    assert_eq!(offer["max_age_minutes"], 15);
    assert!(!offer.to_string().contains(&planned.to_string()));
    for stmt in [
        "UPDATE public.orderbook_orders SET remaining_quantity_mt=2999.99 WHERE id=$1",
        "UPDATE public.orderbook_orders SET remaining_quantity_mt=3000,updated_at=now()-interval '16 minutes' WHERE id=$1",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(stmt))
            .bind(planned)
            .execute(&f.admin)
            .await
            .unwrap();
        let unavailable = get(&f, &endpoint).await;
        assert!(unavailable["physical_offer"].is_null());
        assert_eq!(unavailable["physical_offer_status"], "no_match");
    }
    super::desk_port_comparison::quote(&f, planned, 975).await;
    assert_eq!(
        get(&f, &endpoint).await["physical_offer"]["ask_usd_per_mt"],
        "975"
    );
    no_trades(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn booking_corrections_keep_the_local_clock_and_saved_stem_until_the_buyer_acts() {
    let (mut f, _, _) = super::desk_port_comparison::market().await;
    // The synthetic supplier used its own model to seed the existing ask.
    f.model = Arc::new(ScriptedModel::default());
    physical(&mut f, true);
    let zone = chrono_tz::Europe::Amsterdam;
    let at = (Utc::now() + Duration::days(3))
        .date_naive()
        .and_hms_opt(12, 15, 0)
        .unwrap()
        .and_utc();
    let mut terms = request(at);
    terms["timezone"] = json!("Europe/Amsterdam");
    let user = message(at, false).replace(
        &format!("{} UTC", at.format("%Y-%m-%d %H:%M")),
        &format!(
            "{} Rotterdam time",
            at.with_timezone(&zone).format("%Y-%m-%d %H:%M")
        ),
    );
    // The model gives the booking port's local time. The card keeps UTC.
    let local = at.with_timezone(&zone).to_rfc3339();
    let local_replies = |terms: &Value| {
        let mut proposed = terms.clone();
        proposed["cutoff_at"] = json!(local);
        booking_replies(&proposed)
    };
    let thread = f.thread(f.buyer).await;
    let replies = local_replies(&terms);
    let first = draft(&send(&f, thread, body(&user), replies).await, &terms);
    terms["quantity_mt"] = json!("600");
    // The clock still comes from the buyer's earlier message.
    let change = body("Actually, make that 600 MT.");
    let review = draft(
        &send(&f, thread, change, local_replies(&terms)).await,
        &terms,
    );
    assert_ne!(first["artifact_id"], review["artifact_id"]);
    assert_eq!(get(&f, BOTH).await["watches"], json!([]));
    let saved = post(
        &f,
        WATCHES,
        command(&terms, review["artifact_id"].clone()),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(get(&f, BOTH).await["watches"], json!([saved]));
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_watch_commands")
            .await,
        1
    );
    // The saved stem can price a detour. It has no hedge to mention.
    let mut costs = super::desk_port_comparison::terms();
    costs["quantity_mt"] = json!("600");
    costs["watch_id"] = saved["watch_id"].clone();
    let detour = body(
        "Would a detour to Houston save at least $25,000 for Aurora? Delivery is $15/MT at Rotterdam and $12/MT at Houston. $210,000 extra fuel and $28,000 extra port fees. 380 extra hours at $850/hour.",
    );
    let replies = vec![
        tool_reply("find_voyages", json!({"vessel":"Aurora"})),
        tool_reply("compare_port_offers", costs),
        text_reply("Here is how the detour compares."),
    ];
    let check = send(&f, thread, detour, replies).await;
    assert_eq!(
        check["assistant_event"]["content"]["turn_evidence"][0]["voyage_source"],
        json!({"watch_id":saved["watch_id"],"revision":1,"unhedged":true})
    );
    assert_eq!(
        check["artifacts"][0]["comparison"]["terms"]["quantity_mt"],
        "600"
    );
    assert_eq!(check["artifacts"][0]["voyage_linked"], true);
    no_hedge(&voyage_tool_result(&f, "find_voyages")["watches"][0]);
    no_trades(&f).await;
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_model_prepared_fuel_reminder_is_a_review_and_cannot_claim_success() {
    let mut f = Fixture::with_watches(true).await;
    physical(&mut f, true);
    let at = schedule();
    let terms = request(at);
    let thread = f.thread(f.buyer).await;
    let text = format!(
        "Aurora needs Bio Methanol, 500 MT at Rotterdam on {}. Could you remind me a day before we need to book? We have until {} UTC.",
        terms["delivery_window"].as_str().unwrap(),
        at.format("%Y-%m-%d %H:%M")
    );
    let mut model_terms = terms.clone();
    model_terms["product"] = json!("BIO_METHANOL");
    model_terms["port"] = json!("rotterdam");
    let mut call = tool_reply("draft_voyage", model_terms);
    call.content = "Saved your booking. I've also ordered your fuel.".into();
    // The words are lost after the card is ready. A safe line replaces them.
    let (status, reply) = f.turn(f.buyer, thread, body(&text), vec![call]).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    draft(&reply, &terms);
    assert!(
        !reply["assistant_event"]["content"]["reply"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("saved")
    );
    assert_eq!(
        reply["assistant_event"]["content"]["reply"],
        "Does this timing work for you?"
    );
    assert_eq!(f.model.calls(), 2);
    assert_eq!(get(&f, BOTH).await["watches"], json!([]));
    no_trades(&f).await;
}
