//! Exercise the indicative order-book comparison without any market connectors.
use super::*;
use crate::desk_push_postgres::{RecordingSender, install_recording_push, subscription_body};
use verdaxis_read::desk::proactive::booking::book_pass;

#[path = "desk_quote_references.rs"]
mod quote_references;

pub(super) async fn endpoint(f: &Fixture, window: &str, minutes: i64) -> String {
    endpoint_for_size(f, window, minutes, QUANTITY).await
}

async fn endpoint_for_size(f: &Fixture, window: &str, minutes: i64, quantity: &str) -> String {
    let mut terms = voyage_arguments();
    terms["product"] = json!(PRODUCT);
    terms["delivery_window"] = json!(window);
    terms["quantity_mt"] = json!(quantity);
    terms["entry_usd_per_mt"] = json!("900");
    terms["cutoff_at"] = json!(
        (Utc::now() + chrono::Duration::minutes(minutes))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    let watch = save_voyage(f, terms, &json!(Uuid::new_v4())).await;
    format!(
        "{DESK}/watches/{}/monitor",
        watch["watch_id"].as_str().unwrap()
    )
}

pub(super) fn consent() -> Value {
    json!({"enabled":true,"expected_revision":1,"expected_version":0,
        "reference":{"exit_bid_usd_per_mt":"900","delivery_usd_per_mt":"20","other_costs_usd_per_mt":"0"}})
}

pub(super) async fn read(f: &Fixture, path: &str) -> Value {
    let (status, view) = f.send(Method::GET, path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    view
}

pub(super) async fn enable(f: &Fixture, path: &str) -> Value {
    let (status, view) = f
        .send(Method::POST, path, Some(f.buyer), Some(consent()))
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["mode"], "book");
    assert_eq!(view["enabled"], true);
    view
}

fn approve_review(card: &Value) -> Value {
    json!({"enabled":true, "expected_revision":card["revision"],
        "expected_version":card["expected_version"], "expected_enabled":card["expected_enabled"],
        "reference":card["reference"], "review_id":card["artifact_id"]})
}

fn stamp(value: &Value) -> chrono::DateTime<Utc> {
    serde_json::from_value(value.clone()).unwrap()
}

fn find_aurora() -> ChatReply {
    tool_reply("find_voyages", json!({"vessel":"Aurora"}))
}

// No model-supplied prices. The server can check the buyer's message and
// apply a named revision only to a matching active approval.
fn review_aurora(watch: &Value) -> Vec<ChatReply> {
    vec![
        find_aurora(),
        tool_reply(
            "spread_monitor",
            json!({
                "watch_id":watch["watch_id"], "expected_revision":watch["revision"]
            }),
        ),
    ]
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_reminder_lookup_leaves_spread_review_to_the_model() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let thread = f.thread(f.buyer).await;
    let answer = "Aurora’s reminder hasn’t gone out yet.";
    let (status, turn) = f.turn(
        f.buyer, thread,
        json!({"mode":"type","text":"Let me know if Aurora’s reminder went out. We can discuss the spread later."}),
        vec![find_aurora(), text_reply(answer)],
    ).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(turn["artifacts"], json!([]), "{turn}");
    assert_eq!(turn["proposals"], json!([]));
    let content = &turn["assistant_event"]["content"];
    assert_eq!(content["tool_calls"], json!(["find_voyages"]));
    assert_eq!(content["reply"], answer);
    let found = voyage_tool_result(&f, "find_voyages");
    assert_eq!(found["total"], 1);
    let item = &found["watches"][0];
    assert_eq!(item["watch_id"], read(&f, &path).await["watch_id"]);
    assert_eq!(item.get("reminded_at"), Some(&Value::Null));
    assert_eq!(item["reminder_suppressed"], false);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_monitors").await,
        0
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_bid_lifetime_alone_carries_time_but_only_approved_prices() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let watch = read(&f, &path).await;
    let thread = f.thread(f.buyer).await;
    let say = |text: &str| json!({"mode":"type", "text":text});
    let (_, initial) = f
        .turn(
            f.buyer,
            thread,
            say("Monitor Aurora’s spread."),
            review_aurora(&watch),
        )
        .await;
    assert_eq!(
        initial["artifacts"][0]["expected_enabled"], false,
        "{initial}"
    );
    let calls = f.model.calls();
    let (status, first) = f
        .post_turn(f.buyer, thread, say("My bid is good for five minutes."))
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let limit = stamp(&first["user_event"]["created_at"]) + chrono::Duration::minutes(5);
    let prompt = &first["artifacts"][0];
    assert!(prompt.get("reference").is_none());
    assert_eq!(stamp(&prompt["review_until"]), limit);
    assert_eq!(prompt["watch_id"], initial["artifacts"][0]["watch_id"]);

    let (_, pending) = f
        .post_turn(
            f.buyer,
            thread,
            say("Swap bid $909, delivery $13, other fees $1."),
        )
        .await;
    let old = &pending["artifacts"][0];
    assert_eq!(old["reference"]["exit_bid_usd_per_mt"], "909", "{pending}");
    assert_eq!(stamp(&old["review_until"]), limit);

    // A locally dismissed or unanswered review isn't permission to copy
    // its prices. A second timing message cannot roll the first limit.
    let (_, reminder) = f
        .post_turn(f.buyer, thread, say("我的掉期买价有效十分钟。"))
        .await;
    let asked = &reminder["artifacts"][0];
    assert_eq!(asked["expected_enabled"], false, "{reminder}");
    assert!(asked.get("reference").is_none());
    assert_eq!(stamp(&asked["review_until"]), limit);
    assert_eq!(read(&f, &path).await["version"], 0);
    let (_, priced) = f
        .post_turn(f.buyer, thread, say("掉期买价900，配送费20，其他费用0。"))
        .await;
    let review = &priced["artifacts"][0];
    assert_eq!(review["reference"], consent()["reference"], "{priced}");
    assert_eq!(stamp(&review["review_until"]), limit);
    let (status, active) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(approve_review(review)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{active}");
    assert_eq!(stamp(&active["reference_until"]), limit);
    // This time the three rates are approved. Reuse exactly those rates
    // and leave the first deadline intact until a separate confirmation.
    let (_, shorter) = f
        .post_turn(
            f.buyer,
            thread,
            say("My swap bid is only valid for 90 seconds."),
        )
        .await;
    let update = &shorter["artifacts"][0];
    assert_eq!(update["reference"], active["reference"], "{shorter}");
    assert_eq!(update["expected_enabled"], true);
    assert_eq!(update["expected_version"], 1);
    let new_end = stamp(&shorter["user_event"]["created_at"]) + chrono::Duration::seconds(90);
    assert_eq!(stamp(&update["review_until"]), new_end);
    assert_eq!(stamp(&read(&f, &path).await["reference_until"]), limit);
    let (status, short) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(approve_review(update)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{short}");
    assert_eq!(stamp(&short["reference_until"]), new_end);
    let (_, last) = f
        .post_turn(f.buyer, thread, say("我的买价只剩30秒。"))
        .await;
    let final_card = &last["artifacts"][0];
    assert_eq!(final_card["reference"], short["reference"], "{last}");
    assert_eq!(
        stamp(&final_card["review_until"]) - stamp(&last["user_event"]["created_at"]),
        chrono::Duration::seconds(30)
    );
    assert_eq!(f.model.calls(), calls);
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_timed_review_binds_approval_to_the_original_bid_and_deadline() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let watch = read(&f, &path).await;
    let thread = f.thread(f.buyer).await;
    let input = json!({"mode":"type","client_turn_id":Uuid::new_v4(),
        "text":"Monitor Aurora’s spread. Swap bid $900 good for 5 minutes, delivery $20, other costs $0."});
    let (status, turn) = f
        .turn(f.buyer, thread, input.clone(), review_aurora(&watch))
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let card = &turn["artifacts"][0];
    assert_eq!(card["reference"], consent()["reference"], "{turn}");
    let deadline = stamp(&turn["user_event"]["created_at"]) + chrono::Duration::minutes(5);
    assert_eq!(stamp(&card["review_until"]), deadline);
    let (_, replay) = f.post_turn(f.buyer, thread, input).await;
    assert_eq!(replay["artifacts"], turn["artifacts"]);
    let mut approve = approve_review(card);
    for field in ["price", "review", "version"] {
        let mut other = approve.clone();
        match field {
            "price" => other["reference"]["exit_bid_usd_per_mt"] = json!("901"),
            "review" => other["review_id"] = json!(Uuid::new_v4()),
            _ => other["expected_version"] = json!(1),
        }
        let (status, refusal) = f
            .send(Method::POST, &path, Some(f.buyer), Some(other))
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    }
    assert_eq!(read(&f, &path).await["version"], 0);
    approve["reference"]["delivery_usd_per_mt"] = json!("20.00");
    for _ in 0..2 {
        let (status, active) = f
            .send(Method::POST, &path, Some(f.buyer), Some(approve.clone()))
            .await;
        assert_eq!(status, StatusCode::OK, "{active}");
        assert_eq!(active["version"], 1);
        assert_eq!(stamp(&active["reference_until"]), deadline);
    }
    // A duration by itself can shorten the current watch. Neither the
    // adjacent reply nor the named request can change it before approval.
    let calls = f.model.calls();
    let (status, adjacent) = f
        .post_turn(
            f.buyer,
            thread,
            json!({
                "mode":"type", "text":"Watch it for two minutes."
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{adjacent}");
    assert_eq!(f.model.calls(), calls);
    let (_, named) = f
        .turn(
            f.buyer,
            thread,
            json!({
                "mode":"type", "text":"Monitor Aurora’s spread for 2 minutes."
            }),
            review_aurora(&watch),
        )
        .await;
    for response in [adjacent, named] {
        let limit = &response["artifacts"][0];
        assert_eq!(limit["reference"], card["reference"], "{response}");
        assert_eq!(limit["expected_version"], 1);
        assert_eq!(
            stamp(&limit["review_until"]) - stamp(&response["user_event"]["created_at"]),
            chrono::Duration::minutes(2)
        );
    }
    // An otherwise identical bid can expire earlier. It must still have
    // its own approval, and a competing approval cannot change that clock.
    let (_, shorter) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type",
        "text":"Aurora’s swap bid is now $900, same costs, good for 90 seconds."}),
            review_aurora(&watch),
        )
        .await;
    let review = &shorter["artifacts"][0];
    let early = stamp(&shorter["user_event"]["created_at"]) + chrono::Duration::seconds(90);
    assert_eq!(review["reference"], card["reference"], "{shorter}");
    assert_eq!(stamp(&review["review_until"]), early);
    assert_eq!(stamp(&read(&f, &path).await["reference_until"]), deadline);
    for _ in 0..2 {
        let (status, active) = f
            .send(
                Method::POST,
                &path,
                Some(f.buyer),
                Some(approve_review(review)),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{active}");
        assert_eq!(active["version"], 2);
        assert_eq!(stamp(&active["reference_until"]), early);
    }
    let (status, _) = f
        .send(Method::POST, &path, Some(f.buyer), Some(approve))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, revised) = f
        .post_turn(
            f.buyer,
            thread,
            json!({"mode":"type",
        "text":"The barge is now $6,262.50 for the stem."}),
        )
        .await;
    let mut change = consent();
    change["expected_version"] = json!(2);
    change["expected_enabled"] = json!(true);
    change["reference"] = revised["artifacts"][0]["reference"].clone();
    assert_eq!(
        change["reference"]["delivery_usd_per_mt"], "25",
        "{revised}"
    );
    let (status, active) = f
        .send(Method::POST, &path, Some(f.buyer), Some(change))
        .await;
    assert_eq!(status, StatusCode::OK, "{active}");
    assert_eq!(stamp(&active["reference_until"]), early);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_timed_review_keeps_the_first_limit_across_price_replies_and_expiry() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let watch = read(&f, &path).await;
    let thread = f.thread(f.buyer).await;
    let (_, first) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"Monitor Aurora’s spread for five minutes."}),
            review_aurora(&watch),
        )
        .await;
    let ask = &first["artifacts"][0];
    assert!(ask.get("reference").is_none(), "{first}");
    let original = stamp(&first["user_event"]["created_at"]) + chrono::Duration::minutes(5);
    assert_eq!(stamp(&ask["review_until"]), original);
    let calls = f.model.calls();
    let (status, prices) = f
        .post_turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"掉期买价900有效十分钟，配送费20，其他费用0。"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{prices}");
    assert_eq!(f.model.calls(), calls);
    let card = &prices["artifacts"][0];
    assert_eq!(card["reference"], consent()["reference"], "{prices}");
    assert_eq!(stamp(&card["review_until"]), original);
    // Simulate a review left open past its deadline. Move only the
    // disposable server record. The client's copy still looks current.
    sqlx::query(
        "UPDATE public.desk_events SET artifacts=jsonb_set(artifacts,'{0,review_until}',
         to_jsonb(clock_timestamp()-interval '1 second')) WHERE id=$1",
    )
    .bind(
        prices["assistant_event"]["id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap(),
    )
    .execute(&f.admin)
    .await
    .unwrap();
    let (status, reply) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(approve_review(card)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(read(&f, &path).await["version"], 0);
    // Vela has asked for refreshed prices. A complete reply with a new
    // limit needs no model call and cannot revive the old quote.
    let (status, fresh) = f
        .post_turn(
            f.buyer,
            thread,
            json!({"mode":"type",
        "text":"掉期买价905有效五分钟，配送费20，其他费用0。"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    assert_eq!(f.model.calls(), calls);
    let new = &fresh["artifacts"][0];
    assert_eq!(new["reference"]["exit_bid_usd_per_mt"], "905", "{fresh}");
    assert!(stamp(&new["review_until"]) > original);
    let (status, active) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(approve_review(new)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{active}");
    assert_eq!(active["reference_until"], new["review_until"]);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_timed_model_review_cannot_override_validity_or_the_booking_cutoff() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 3).await;
    let watch = read(&f, &path).await;
    let thread = f.thread(f.buyer).await;
    let offer = || {
        tool_reply(
            "spread_monitor",
            json!({"watch_id":watch["watch_id"],
        "expected_revision":1,"reference":consent()["reference"]}),
        )
    };
    let (status, result) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type",
        "text":"For Aurora, swap bid 900 valid for 5 minutes, delivery 20, other costs 0."}),
            vec![find_aurora(), offer()],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let review = &result["artifacts"][0];
    assert_eq!(review["reference"], consent()["reference"], "{result}");
    assert_eq!(review["review_until"], watch["cutoff_at"]);
    let (status, active) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(approve_review(review)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{active}");
    assert_eq!(active["reference_until"], watch["cutoff_at"]);
    let (status, ambiguous) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type",
        "text":"For Aurora, swap bid 900 valid until noon, delivery 20, other costs 0."}),
            vec![offer(), text_reply("How many minutes are left on the bid?")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{ambiguous}");
    assert!(voyage_tool_result(&f, "spread_monitor")["error"].is_object());
    assert_eq!(ambiguous["artifacts"], json!([]));
    assert_eq!(read(&f, &path).await["version"], 1);
}

pub(super) async fn ask(f: &Fixture, price: &str) -> Uuid {
    let mut args = proposal_arguments_at(price);
    args["expires_in_hours"] = json!(1);
    let proposal = f.proposal(f.supplier, args).await;
    f.warm_confirm_connections().await;
    let (status, confirmed) = f.confirm(f.supplier, proposal).await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    confirmed["order"]["id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_reference_requires_owner_exact_lane_explicit_costs_and_expires_by_cutoff() {
    let f = Fixture::with_watches(true).await;
    for window in ["Friday", "2000-Q1", "0000-CAL", "２０９９-01"] {
        let unsupported = endpoint(&f, window, 120).await;
        assert_eq!(
            read(&f, &unsupported).await["book_supported"],
            false,
            "{window}"
        );
        let (status, _) = f
            .send(Method::POST, &unsupported, Some(f.buyer), Some(consent()))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{window}");
    }
    let path = endpoint(&f, "SPOT", 10).await;
    let before = read(&f, &path).await;
    assert_eq!(before["book_supported"], true);
    assert_eq!(before["state"], "off");
    let mut incomplete = consent();
    incomplete["reference"]
        .as_object_mut()
        .unwrap()
        .remove("other_costs_usd_per_mt");
    let (status, _) = f
        .send(Method::POST, &path, Some(f.buyer), Some(incomplete))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let view = enable(&f, &path).await;
    assert_eq!(view["reference_until"], view["cutoff_at"]);
    assert_eq!(view["state"], "waiting");
    assert_eq!(view["reason"], "no_offer");
    assert_eq!(view["reference"], consent()["reference"]);
    assert_eq!(
        enable(&f, &path).await["reference_until"],
        view["reference_until"]
    );
    for (method, body) in [(Method::GET, None), (Method::POST, Some(consent()))] {
        let (status, _) = f.send(method, &path, Some(f.other_buyer), body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

// Copy the supplier's declarations into otherwise plausible cheaper orders.
// Two 200 MT asks at the same price must never qualify as one 400 MT offer.
async fn ineligible(f: &Fixture, seed: Uuid) {
    // Only reserved seed identities may hold DEMO provenance.
    let demo = Uuid::parse_str("4da7b285-34ee-5443-9406-f96b4ed1a251").unwrap();
    sqlx::query(
        "INSERT INTO public.organizations (id,name,type,verification_status,provenance,created_at)
        VALUES ($1,'Test demo','FUEL_SUPPLIER','APPROVED','DEMO',now())",
    )
    .bind(demo)
    .execute(&f.admin)
    .await
    .unwrap();
    for org in [demo, f.buyer_organization] {
        sqlx::query(
            "INSERT INTO public.users (id,email,password_hash,role,status,email_verified,
            organization_id,kyc_status,kyc_organization_id)
            VALUES ($1,$2,'test','SUPPLIER','APPROVED',true,$3,'APPROVED',$3)",
        )
        .bind(Uuid::new_v4())
        .bind(format!("seller-{org}@example.test"))
        .bind(org)
        .execute(&f.admin)
        .await
        .unwrap();
    }
    let inserted = sqlx::query("WITH sellers AS (
            SELECT u.id,u.organization_id,g.provenance,
                CASE WHEN u.id=$2 THEN 200 ELSE 300 END AS size
            FROM public.users u JOIN public.organizations g ON g.id=u.organization_id
            CROSS JOIN generate_series(1,2) AS i
            WHERE u.role='SUPPLIER' AND (i=1 OR u.id=$2)
        )
        INSERT INTO public.orderbook_orders (
            organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,
            side,product_id,delivery_point_id,quantity_mt,remaining_quantity_mt,price_per_mt_usd,
            certification_declared,certification_scheme,specification_standard,msds_available,
            carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,expires_at)
        SELECT s.organization_id,s.id,s.id,'SELF_SERVICE',s.provenance,
            'ASK',o.product_id,o.delivery_point_id,s.size,s.size,900,
            o.certification_declared,o.certification_scheme,o.specification_standard,o.msds_available,
            o.carbon_intensity_gco2_mj,o.carbon_intensity_method,o.feedstock,o.origin,now()+interval '1 hour'
        FROM public.orderbook_orders o CROSS JOIN sellers s WHERE o.id=$1")
        .bind(seed).bind(f.supplier).execute(&f.admin).await.unwrap();
    assert_eq!(inserted.rows_affected(), 4);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_reference_needs_one_external_real_expiring_ask_with_enough_remaining() {
    let f = Fixture::with_watches(true).await;
    let seed = f.resting_ask().await.parse().unwrap(); // no expiry
    ineligible(&f, seed).await;
    let path = endpoint(&f, "SPOT", 120).await;
    assert_eq!(enable(&f, &path).await["reason"], "no_offer");
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);

    let id = ask(&f, "910").await;
    let view = read(&f, &path).await;
    assert_eq!(view["physical_ask_usd_per_mt"], "910", "{view}");
    assert_eq!(view["spread_usd_per_mt"], "30");
    assert_eq!(view["state"], "inside");
    for private in [id, f.supplier, f.supplier_organization] {
        assert!(!view.to_string().contains(&private.to_string()));
    }
    // The order command has a higher ceiling than the desk calculator.
    // Skip out-of-domain prices before arithmetic and never round them in.
    reprice(&f, id, "100000").await;
    assert_eq!(read(&f, &path).await["physical_ask_usd_per_mt"], "100000");
    reprice(&f, id, "100000.01").await;
    assert_eq!(read(&f, &path).await["reason"], "no_offer");
    reprice(&f, id, "910").await;
    for update in [
        "UPDATE public.orderbook_orders SET expires_at=now()-interval '1 second' WHERE id=$1",
        "UPDATE public.orderbook_orders SET expires_at=now()+interval '1 hour',off_spec=true WHERE id=$1",
    ] {
        sqlx::query(update)
            .bind(id)
            .execute(&f.admin)
            .await
            .unwrap();
        assert_eq!(read(&f, &path).await["reason"], "no_offer");
    }
    sqlx::query("UPDATE public.orderbook_orders SET off_spec=false,remaining_quantity_mt=250,
                 status='PARTIALLY_FILLED',version=version+1,updated_at=clock_timestamp() WHERE id=$1")
        .bind(id).execute(&f.admin).await.unwrap();
    let view = read(&f, &path).await;
    assert_eq!(view["reason"], "no_offer");
    assert!(view.get("physical_ask_usd_per_mt").is_none());
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_reference_skips_outdated_asks_before_ranking_and_respects_the_buyers_limit() {
    let mut f = Fixture::with_watches(true).await;
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    let cheap = ask(&f, "908").await;
    let fresh = ask(&f, "922").await;
    let age = |minutes: i32| {
        let pool = &f.admin;
        async move {
            sqlx::query(
                "UPDATE public.orderbook_orders
                SET created_at=now()-interval '1 hour', updated_at=now()-make_interval(mins=>$2)
                WHERE id=$1",
            )
            .bind(cheap)
            .bind(minutes)
            .execute(pool)
            .await
            .unwrap();
        }
    };
    age(25).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let first = enable(&f, &path).await;
    assert_eq!(first["physical_ask_usd_per_mt"], "922", "{first}");
    assert_eq!(first["spread_usd_per_mt"], "42");
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    age(2).await;
    assert_eq!(read(&f, &path).await["physical_ask_usd_per_mt"], "908");
    // The procurement pilot controls editing preferences, not whether an
    // already-approved book reference can still use them after rollback.
    let regular = f.router.clone();
    super::desk_procurement_profile::procurement_switch(&mut f, true);
    let (status, body) = f
        .send(
            Method::PUT,
            "/api/desk/profile",
            Some(f.buyer),
            Some(json!({"compliance_posture":{"procurement":{"max_quote_age_minutes":1}}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.router = regular;
    assert_eq!(read(&f, &path).await["physical_ask_usd_per_mt"], "922");
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    assert!(feed(&f, f.buyer).await.is_empty());
    // Ignoring an old cheap ask must not consume the next valid crossing.
    reprice(&f, fresh, "913").await;
    assert_eq!(read(&f, &path).await["spread_usd_per_mt"], "33");
    assert_eq!(book_pass(&f.state).await.unwrap(), 1);
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    assert_eq!(feed(&f, f.buyer).await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_reference_never_prices_a_stem_below_the_tradable_lot() {
    let f = Fixture::with_watches(true).await;
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    ask(&f, "908").await;
    let path = endpoint_for_size(&f, "SPOT", 120, "100").await;
    assert_eq!(enable(&f, &path).await["reason"], "no_offer");
    assert_eq!(read(&f, &path).await["state"], "waiting");
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    assert!(feed(&f, f.buyer).await.is_empty());
    // Whole-lot equality is valid.
    let exact = endpoint_for_size(&f, "SPOT", 120, "200").await;
    assert_eq!(enable(&f, &exact).await["state"], "inside");
    assert_eq!(book_pass(&f.state).await.unwrap(), 1);
}

pub(super) async fn reprice(f: &Fixture, id: Uuid, price: &str) {
    sqlx::query(
        "UPDATE public.orderbook_orders SET price_per_mt_usd=$2::text::numeric,
                 version=version+1,updated_at=clock_timestamp() WHERE id=$1",
    )
    .bind(id)
    .bind(price)
    .execute(&f.admin)
    .await
    .unwrap();
}

pub(super) async fn push_fixture(devices: &[&str]) -> (Fixture, Arc<RecordingSender>, Value) {
    let mut f = Fixture::with_watches(true).await;
    let sender = install_recording_push(&mut f.state);
    let runtime = DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: None,
    };
    f.router = user_routes(runtime.clone()).merge(admin_routes(runtime));
    let mut enrolled = Value::Null;
    for device in devices {
        let (status, body) = f
            .send(
                Method::POST,
                &format!("{DESK}/push/subscriptions"),
                Some(f.buyer),
                Some(subscription_body(device)),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        enrolled = body;
    }
    (f, sender, enrolled)
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn queued_book_crossing_rechecks_the_best_ask_before_another_device() {
    let (f, sender, _) = push_fixture(&[
        "https://push.example.test/send/old",
        "https://push.example.test/send/new",
    ])
    .await;
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    let id = ask(&f, "910").await;
    let path = endpoint(&f, "SPOT", 120).await;
    assert_eq!(enable(&f, &path).await["state"], "inside");
    let gate = sender.hold_next_response();
    assert_eq!(book_pass(&f.state).await.unwrap(), 1);
    sender.wait_for(1).await;
    // The next book poll has not run. The old episode is still latched.
    reprice(&f, id, "970").await;
    assert_eq!(read(&f, &path).await["state"], "outside");
    assert_eq!(feed(&f, f.buyer).await.len(), 1);
    gate.notify_one();
    drop(f);
    assert_eq!(sender.drained().await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_crossing_push_expires_with_the_quote_and_links_to_the_saved_event() {
    let phone = "https://push.example.test/send/book";
    let (f, sender, enrolled) = push_fixture(&[phone]).await;
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    ask(&f, "910").await;
    let path = endpoint(&f, "SPOT", 120).await;
    assert_eq!(enable(&f, &path).await["state"], "inside");
    assert_eq!(book_pass(&f.state).await.unwrap(), 1);
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    let sent = sender.wait_for(1).await;
    let (device, ttl, notice) = &sent[0];
    assert_eq!(device, phone);
    assert!((1..=15).contains(ttl));
    assert_eq!(notice["title"], "Vela");
    assert_eq!(notice["body"], "Check the latest spread.");
    assert_eq!(notice["body_zh"], "查看最新价差。");
    assert_eq!(
        notice["subscription_binding"],
        enrolled["subscription"]["subscription_binding"]
    );
    let id = notice["url"]
        .as_str()
        .unwrap()
        .strip_prefix("/m/desk?event=")
        .unwrap();
    assert_eq!(notice["tag"], format!("desk-event-{id}"));
    let page = read(&f, &format!("{DESK}/feed?event_id={id}")).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["id"], id);
    assert_eq!(page["items"][0]["artifacts"][0]["kind"], "book_crossing");
    assert_eq!(sender.recorded().len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_reference_crossings_deduplicate_rearm_only_outside_and_stop_after_expiry() {
    let f = Fixture::with_watches(true).await;
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    let id = ask(&f, "910").await;
    let path = endpoint(&f, "SPOT", 120).await;
    let first = enable(&f, &path).await;
    let time = |key: &str| {
        first[key]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<Utc>>()
            .unwrap()
    };
    let life = time("reference_until") - time("server_time");
    assert!(life <= chrono::Duration::minutes(15) && life > chrono::Duration::minutes(14));
    assert_eq!(first["state"], "inside", "{first}");
    assert!(feed(&f, f.buyer).await.is_empty());
    let (a, b) = tokio::join!(book_pass(&f.state), book_pass(&f.state));
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    // A changed barge rate can keep the comparison inside the same
    // opportunity. The new approval must not spend another alert.
    for (version, delivery) in [(1, "19"), (2, "20")] {
        let mut revision = consent();
        revision["expected_version"] = json!(version);
        revision["expected_enabled"] = json!(true);
        revision["reference"]["delivery_usd_per_mt"] = json!(delivery);
        let (status, repriced) = f
            .send(Method::POST, &path, Some(f.buyer), Some(revision))
            .await;
        assert_eq!(status, StatusCode::OK, "{repriced}");
        assert_eq!(repriced["state"], "inside");
        assert_eq!(repriced["reference_until"], first["reference_until"]);
        assert_eq!(
            book_pass(&f.state).await.unwrap(),
            0,
            "duplicate after delivery change"
        );
        assert_eq!(feed(&f, f.buyer).await.len(), 1);
    }
    // A more expensive backup must not rearm the alert when the cheaper
    // seller amends inside the target between clock capture and the query.
    // A future edit time reproduces that ordering without a timing race.
    ask(&f, "920").await;
    sqlx::query(
        "UPDATE orderbook_orders SET price_per_mt_usd=911, version=version+1,
         updated_at=clock_timestamp()+interval '1 hour' WHERE id=$1",
    )
    .bind(id)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(read(&f, &path).await["state"], "waiting");
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    reprice(&f, id, "911").await;
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    reprice(&f, id, "915").await; // $35 on a strict below-$35 target
    assert_eq!(read(&f, &path).await["state"], "outside");
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    reprice(&f, id, "914.99").await;
    assert_eq!(book_pass(&f.state).await.unwrap(), 1);
    let items = feed(&f, f.buyer).await;
    assert_eq!(items.len(), 2);
    for item in &items {
        assert_eq!(item["artifacts"][0]["kind"], "book_crossing");
        assert!(!item.to_string().contains("usd_per_mt"));
        assert!(!item.to_string().contains("914.99"));
    }
    assert!(feed(&f, f.other_buyer).await.is_empty());
    reprice(&f, id, "915").await;
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    sqlx::query("UPDATE public.desk_spread_monitors SET reference_until=now()-interval '1 second'")
        .execute(&f.admin)
        .await
        .unwrap();
    reprice(&f, id, "910").await;
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    let expired = read(&f, &path).await;
    assert_eq!(expired["state"], "off");
    assert_eq!(expired["enabled"], false);
    assert!(expired.get("reference").is_none());
    assert_eq!(feed(&f, f.buyer).await.len(), 2);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_repricing_is_an_explicit_versioned_choice_and_retries_never_extend_it() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let original = enable(&f, &path).await;
    let send = async |input: Value| {
        f.send(Method::POST, &path, Some(f.buyer), Some(input))
            .await
    };
    let mut update = consent();
    update["expected_version"] = json!(1);
    update["reference"]["exit_bid_usd_per_mt"] = json!("900.00");
    let (status, same) = send(update.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(same["version"], 1);
    assert_eq!(same["reference_until"], original["reference_until"]);
    update["reference"]["exit_bid_usd_per_mt"] = json!("905");
    assert_eq!(send(update.clone()).await.0, StatusCode::CONFLICT);
    update["expected_enabled"] = json!(true);
    let (status, changed) = send(update.clone()).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["version"], 2);
    assert_eq!(changed["reference"], update["reference"]);
    let (status, repeated) = send(update.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeated["version"], 2);
    assert_eq!(repeated["reference_until"], changed["reference_until"]);
    assert_eq!(send(consent()).await.0, StatusCode::CONFLICT);
    sqlx::query(
        "UPDATE desk_spread_monitors SET reference_until=clock_timestamp()-interval '1 second'",
    )
    .execute(&f.admin)
    .await
    .unwrap();
    update["expected_version"] = json!(2);
    update["reference"]["exit_bid_usd_per_mt"] = json!("910");
    assert_eq!(send(update).await.0, StatusCode::CONFLICT);
    assert_eq!(read(&f, &path).await["enabled"], false);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_chat_keeps_assumptions_bound_to_this_message_and_consent_to_the_buyer() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let id = read(&f, &path).await["watch_id"].clone();
    let thread = f.thread(f.buyer).await;
    let open = json!({"watch_id":id,"expected_revision":1});
    let mut proposed = open.clone();
    proposed["reference"] = consent()["reference"].clone();
    let question = json!({"mode":"type","client_turn_id":Uuid::new_v4(),
        "text":"Watch Aurora’s spread for 15 minutes. Assume a $900 swap bid, delivery $20 and no other costs."});
    let (status, turn) = f
        .turn(
            f.buyer,
            thread,
            question.clone(),
            vec![
                find_aurora(),
                tool_reply("spread_monitor", proposed.clone()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert!(f.model.last_tools().iter().any(|s| s == "spread_monitor"));
    assert_eq!(
        turn["assistant_event"]["content"]["tool_calls"],
        json!(["find_voyages", "spread_monitor"])
    );
    let wires = f.last_wire_messages();
    assert!(wires.iter().any(|m| {
        m["role"] == "system"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("no connected dealer"))
    }));
    let card = &turn["artifacts"][0];
    assert_eq!(card["artifact_type"], "spread_monitor", "{turn}");
    assert_eq!(card["expected_version"], 0);
    assert_eq!(card["expected_enabled"], false);
    assert_eq!(card["reference"], proposed["reference"]);
    assert_eq!(
        turn["assistant_event"]["content"]["reply"],
        "Do these assumptions look right?"
    );
    assert_eq!(turn["proposals"], json!([]));
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_monitors").await,
        0
    );
    enable(&f, &path).await;
    let calls = f.model.calls();
    let (_, replayed) = f.post_turn(f.buyer, thread, question).await;
    assert_eq!(replayed["artifacts"], turn["artifacts"]);
    assert_eq!(f.model.calls(), calls);
    // A subsequent request lacking a bid and costs cannot silently pull them
    // from the previous message. The model can recover with a status review.
    let (status, check) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"Is Aurora in range now?"}),
            vec![
                find_aurora(),
                tool_reply("spread_monitor", proposed),
                tool_reply("spread_monitor", open),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{check}");
    let wires = f.last_wire_messages();
    let refused = wires
        .iter()
        .rev()
        .filter(|m| m["role"] == "tool" && m["name"] == "spread_monitor")
        .nth(1)
        .unwrap();
    assert!(refused["content"].as_str().unwrap().contains("\"error\""));
    let now = &check["artifacts"][0];
    assert_eq!(now["expected_version"], 1);
    assert_eq!(now["expected_enabled"], true);
    assert!(now.get("reference").is_none());
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_monitors WHERE enabled")
            .await,
        1
    );
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_chat_short_update_is_bound_to_one_active_approval() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let watch = read(&f, &path).await;
    let thread = f.thread(f.buyer).await;
    let (_, flat) = f.turn(f.buyer, thread, json!({"mode":"type",
        "text":"Watch Aurora’s spread. Swap bid $900, barge $4,509 for the whole stem, other fees $2/MT."}),
        review_aurora(&watch)).await;
    assert_eq!(
        flat["artifacts"][0]["reference"],
        json!({
            "exit_bid_usd_per_mt":"900","delivery_usd_per_mt":"18","other_costs_usd_per_mt":"2"
        }),
        "{flat}"
    );
    let update = || json!({"mode":"type","text":"Aurora’s swap bid is now $905, same costs."});
    let (_, before) = f
        .turn(f.buyer, thread, update(), review_aurora(&watch))
        .await;
    assert_eq!(
        before["artifacts"][0]["expected_enabled"], false,
        "{before}"
    );
    assert!(before["artifacts"][0].get("reference").is_none());

    let original = enable(&f, &path).await;
    for text in [
        "Aurora’s swap bid is now $905, same costs.",
        "Aurora 的掉期买价改成每吨 905 美元，费用不变。",
    ] {
        let (status, result) = f
            .turn(
                f.buyer,
                thread,
                json!({"mode":"type","text":text}),
                review_aurora(&watch),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let card = &result["artifacts"][0];
        assert_eq!(card["watch_id"], original["watch_id"]);
        assert_eq!(card["expected_enabled"], true);
        assert_eq!(card["expected_version"], 1);
        assert_eq!(
            card["reference"],
            json!({
                "exit_bid_usd_per_mt":"905","delivery_usd_per_mt":"20","other_costs_usd_per_mt":"0"
            })
        );
        let actual = read(&f, &path).await;
        assert_eq!(actual["reference"], original["reference"]);
        assert_eq!(actual["reference_until"], original["reference_until"]);
        assert_eq!(actual["version"], 1);
    }
    // Even if the model supplies an ID and made-up charges, there is no
    // inheritance for a different vessel or two voyages with the same name.
    let open = || {
        tool_reply(
            "spread_monitor",
            json!({
                "watch_id": original["watch_id"], "expected_revision":1,
                "reference":{"exit_bid_usd_per_mt":"906","delivery_usd_per_mt":"99","other_costs_usd_per_mt":"15"}
            }),
        )
    };
    let (_, wrong) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"Orion swap bid 905, same costs."}),
            vec![find_aurora(), open()],
        )
        .await;
    assert_eq!(wrong["artifacts"][0]["expected_enabled"], true, "{wrong}");
    assert!(wrong["artifacts"][0].get("reference").is_none());

    let second = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let (_, ambiguous) = f
        .turn(f.buyer, thread, update(), vec![find_aurora(), open()])
        .await;
    assert_eq!(
        ambiguous["artifacts"][0]["expected_enabled"], true,
        "{ambiguous}"
    );
    assert!(ambiguous["artifacts"][0].get("reference").is_none());
    sqlx::query("UPDATE desk_spread_watches SET status='stopped' WHERE id=$1::text::uuid")
        .bind(second["watch_id"].as_str().unwrap())
        .execute(&f.admin)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE desk_spread_monitors SET reference_until=clock_timestamp()-interval '1 second'",
    )
    .execute(&f.admin)
    .await
    .unwrap();
    let (_, expired) = f
        .turn(f.buyer, thread, update(), vec![find_aurora(), open()])
        .await;
    assert_eq!(
        expired["artifacts"][0]["expected_enabled"], false,
        "{expired}"
    );
    assert!(expired["artifacts"][0].get("reference").is_none());
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_delivery_review_uses_only_the_approved_terms_and_never_extends_the_bid() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let watch = read(&f, &path).await;
    let thread = f.thread(f.buyer).await;
    let typed = |text: &str| json!({"mode":"type","text":text,"client_turn_id":Uuid::new_v4()});
    let (_, turn) = f
        .turn(
            f.buyer,
            thread,
            typed(
                "Watch Aurora’s spread. Assume a $900 swap bid, delivery $20 and no other costs.",
            ),
            review_aurora(&watch),
        )
        .await;
    assert_eq!(turn["artifacts"][0]["reference"], consent()["reference"]);
    let active = enable(&f, &path).await;
    let calls = f.model.calls();

    // Same delivery rate as the current approval. The UI has no change
    // to confirm, and a subsequent question should still be answerable.
    let (status, same) = f
        .post_turn(f.buyer, thread, typed("Set total delivery to $5,010."))
        .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["artifacts"][0]["reference"], active["reference"]);
    let (_, question) = f
        .post_turn(f.buyer, thread, typed("What if barging goes up?"))
        .await;
    assert_eq!(question["artifacts"][0]["question"]["kind"], "delivery");
    assert_eq!(f.model.calls(), calls);
    let request = typed("The barge is now $7,515 for the stem.");
    let (status, result) = f.post_turn(f.buyer, thread, request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let card = &result["artifacts"][0];
    assert_eq!(card["watch_id"], active["watch_id"]);
    assert_eq!(card["expected_enabled"], true);
    assert_eq!(card["expected_version"], active["version"]);
    assert_eq!(
        card["reference"],
        json!({
            "exit_bid_usd_per_mt":"900", "delivery_usd_per_mt":"30", "other_costs_usd_per_mt":"0"
        })
    );
    assert!(card.get("question").is_none());
    assert_eq!(result["proposals"], json!([]));
    let (_, replay) = f.post_turn(f.buyer, thread, request).await;
    assert_eq!(replay["artifacts"], result["artifacts"]);
    let unchanged = read(&f, &path).await;
    for field in ["reference", "version", "reference_until"] {
        assert_eq!(unchanged[field], active[field]);
    }
    let mut approval = consent();
    approval["expected_enabled"] = json!(true);
    approval["expected_version"] = active["version"].clone();
    approval["reference"] = card["reference"].clone();
    approval["reference"]["exit_bid_usd_per_mt"] = json!("900.00");
    for _ in 0..2 {
        let (status, updated) = f
            .send(Method::POST, &path, Some(f.buyer), Some(approval.clone()))
            .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(updated["version"], 2);
        assert_eq!(updated["reference"], card["reference"]);
        assert_eq!(updated["reference_until"], active["reference_until"]);
    }

    let (status, second) = f
        .post_turn(f.buyer, thread, typed("驳运费改为每吨 22 美元。"))
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(
        second["artifacts"][0]["reference"]["delivery_usd_per_mt"],
        "22"
    );
    assert_eq!(second["artifacts"][0]["expected_version"], 2);
    assert_eq!(f.model.calls(), calls);
    // No consent to this change. Even a later delivery message cannot
    // use numbers from an unapproved review.
    let (_, pending) = f
        .turn(
            f.buyer,
            thread,
            typed("Delivery is now $19/MT."),
            vec![text_reply("Which terms should I use?")],
        )
        .await;
    assert_eq!(pending["artifacts"], json!([]));
    let (_, named) = f
        .turn(
            f.buyer,
            thread,
            typed("Aurora’s barge is now $26/MT."),
            review_aurora(&watch),
        )
        .await;
    assert_eq!(
        named["artifacts"][0]["reference"]["delivery_usd_per_mt"],
        "26"
    );
    assert_eq!(named["artifacts"][0]["expected_version"], 2);
    let current = read(&f, &path).await;
    assert_eq!(current["reference"], card["reference"]);
    assert_eq!(current["reference_until"], active["reference_until"]);
    // The buyer approved a different bid in another tab. A matching
    // version alone must not carry this unseen bid into the next answer.
    approval["expected_version"] = json!(2);
    approval["reference"]["exit_bid_usd_per_mt"] = json!("912");
    let (status, competing) = f
        .send(Method::POST, &path, Some(f.buyer), Some(approval.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{competing}");
    assert_eq!(competing["version"], 3);
    let calls = f.model.calls();
    let (_, unsure) = f
        .turn(
            f.buyer,
            thread,
            typed("The barge is now $18/MT."),
            vec![text_reply("Which bid should I use?")],
        )
        .await;
    assert_eq!(unsure["artifacts"], json!([]));
    assert!(f.model.calls() > calls);
    let (_, fresh) = f
        .turn(
            f.buyer,
            thread,
            typed("For Aurora, delivery is now $26/MT."),
            review_aurora(&watch),
        )
        .await;
    assert_eq!(fresh["artifacts"][0]["expected_version"], 3);
    assert_eq!(
        fresh["artifacts"][0]["reference"]["exit_bid_usd_per_mt"],
        "912"
    );
    sqlx::query(
        "UPDATE desk_spread_monitors SET reference_until=clock_timestamp()-interval '1 second'",
    )
    .execute(&f.admin)
    .await
    .unwrap();
    approval["reference"] = fresh["artifacts"][0]["reference"].clone();
    approval["expected_version"] = json!(3);
    let (status, _) = f
        .send(Method::POST, &path, Some(f.buyer), Some(approval))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, expired) = f
        .turn(
            f.buyer,
            thread,
            typed("Aurora 的驳运费改为每吨 22 美元。"),
            review_aurora(&watch),
        )
        .await;
    assert_eq!(expired["artifacts"][0]["expected_enabled"], false);
    assert!(expired["artifacts"][0].get("reference").is_none());
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_worker_can_finish_a_slow_page_after_another_replica_reclaims_it() {
    let f = Fixture::with_watches(true).await;
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    ask(&f, "910").await;
    let path = endpoint(&f, "SPOT", 120).await;
    enable(&f, &path).await;

    // Hold the first check after it reserves the row, but before it can
    // lock the subscription. Simulate a second worker reserving the row
    // and crashing. No real-time delay or database clock shift is needed.
    let mut tx = f.admin.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(i64::from_be_bytes(*b"DESKCTRL"))
        .execute(&mut *tx)
        .await
        .unwrap();
    let reclaim = async {
        loop {
            let claimed = sqlx::query(
                "UPDATE desk_spread_monitors SET checked_at=clock_timestamp()
                 WHERE checked_at IS NOT NULL",
            )
            .execute(&mut *tx)
            .await
            .unwrap();
            if claimed.rows_affected() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tx.commit().await.unwrap();
    };
    let (result, reclaimed) = tokio::join!(
        book_pass(&f.state),
        tokio::time::timeout(Duration::from_secs(10), reclaim)
    );
    reclaimed.expect("first worker did not reserve the watch");
    assert_eq!(result.unwrap(), 1);
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    assert_eq!(feed(&f, f.buyer).await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_worker_skips_a_full_locked_page_and_rotates_failed_claims() {
    let f = Fixture::with_watches(true).await;
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    ask(&f, "910").await;
    let path = endpoint(&f, "SPOT", 120).await;
    enable(&f, &path).await;
    // Put the good watch behind 100 older due entries. Their malformed
    // references model per-item read errors, never a valid buyer request.
    // Schedule their reminders after today so they don't reserve the
    // buyer's daily allowance and suppress the healthy watch's alert.
    sqlx::query("UPDATE desk_spread_monitors SET checked_at=now()-interval '1 minute'")
        .execute(&f.admin)
        .await
        .unwrap();
    let created = sqlx::query(
        "WITH requirements AS (
            INSERT INTO desk_requirements(id, user_id, organization_id, terms)
            SELECT gen_random_uuid(), user_id, organization_id, terms
            FROM desk_requirements CROSS JOIN generate_series(1,100)
            RETURNING id, user_id, organization_id
        ), watches AS (
            INSERT INTO desk_spread_watches
                (id, requirement_id, user_id, organization_id, cutoff_at, reminder_at)
            SELECT gen_random_uuid(), id, user_id, organization_id,
                now()+interval '49 hours', now()+interval '48 hours' FROM requirements
            RETURNING id, user_id, organization_id
        )
        INSERT INTO desk_spread_monitors
            (watch_id, user_id, organization_id, subscription_id, watch_revision, enabled,
             mode, reference_terms, reference_until)
        SELECT id, user_id, organization_id, gen_random_uuid(), 1, true,
            'book','{}'::jsonb,now()+interval '10 minutes' FROM watches",
    )
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(created.rows_affected(), 100);
    let mut holder = f.admin.begin().await.unwrap();
    let locked: Vec<Uuid> = sqlx::query_scalar(
        "SELECT watch_id FROM desk_spread_monitors WHERE checked_at IS NULL FOR UPDATE",
    )
    .fetch_all(&mut *holder)
    .await
    .unwrap();
    assert_eq!(locked.len(), 100);
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), book_pass(&f.state))
        .await
        .expect("an unrelated locked page delayed the good watch");
    holder.rollback().await.unwrap();
    assert_eq!(result.unwrap(), 1);
    assert_eq!(feed(&f, f.buyer).await.len(), 1);
    assert!(book_pass(&f.state).await.is_err());
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_monitors WHERE checked_at IS NULL")
            .await,
        0
    );
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_monitors WHERE latched")
            .await,
        1
    );
    assert_eq!(feed(&f, f.buyer).await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_bid_reply_after_supplier_check_uses_one_matching_approval_without_the_model() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let watch = read(&f, &path).await;
    let thread = f.thread(f.buyer).await;
    let say = |text: &str| json!({"mode":"type","text":text,"client_turn_id":Uuid::new_v4()});
    let (_, open) = f
        .turn(
            f.buyer,
            thread,
            say("Watch Aurora’s spread. Assume a $900 swap bid, delivery $20 and no other costs."),
            review_aurora(&watch),
        )
        .await;
    assert_eq!(open["artifacts"][0]["reference"], consent()["reference"]);
    let active = enable(&f, &path).await;
    let calls = f.model.calls();
    let (_, check) = f
        .post_turn(f.buyer, thread, say("如果不含配送费每吨 914 美元呢？"))
        .await;
    assert_eq!(check["artifacts"][0]["question"]["kind"], "supplier_offer");
    let text = say("Aurora 的掉期买价改成每吨 905 美元，费用不变。");
    let (status, updated) = f.post_turn(f.buyer, thread, text.clone()).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let change = &updated["artifacts"][0];
    assert_eq!(change["watch_id"], active["watch_id"]);
    assert_eq!(change["expected_version"], 1);
    assert_eq!(change["expected_enabled"], true);
    assert_eq!(
        change["reference"],
        json!({"exit_bid_usd_per_mt":"905",
        "delivery_usd_per_mt":"20","other_costs_usd_per_mt":"0"})
    );
    let (_, replay) = f.post_turn(f.buyer, thread, text).await;
    assert_eq!(replay["artifacts"], updated["artifacts"]);
    let before = read(&f, &path).await;
    assert_eq!(before["reference"], active["reference"]);
    assert_eq!(before["reference_until"], active["reference_until"]);
    let mut approval = consent();
    approval["expected_version"] = json!(1);
    approval["expected_enabled"] = json!(true);
    approval["reference"] = change["reference"].clone();
    let (status, saved) = f
        .send(Method::POST, &path, Some(f.buyer), Some(approval))
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (_, reply) = f
        .post_turn(
            f.buyer,
            thread,
            say("My swap bid is now $910/MT, same costs, good for 90 seconds."),
        )
        .await;
    let proposal = &reply["artifacts"][0];
    assert_eq!(proposal["expected_version"], 2, "{reply}");
    assert_eq!(proposal["reference"]["exit_bid_usd_per_mt"], "910");
    assert_eq!(proposal["reference"]["delivery_usd_per_mt"], "20");
    assert_eq!(
        stamp(&proposal["review_until"]) - stamp(&reply["user_event"]["created_at"]),
        chrono::Duration::seconds(90)
    );
    assert_eq!(f.model.calls(), calls);

    // A changed price in another tab can share the next version. A short
    // follow-up cannot silently keep charges from that different review.
    let mut other = consent();
    other["expected_enabled"] = json!(true);
    other["expected_version"] = json!(2);
    other["reference"]["delivery_usd_per_mt"] = json!("25");
    let (status, _) = f
        .send(Method::POST, &path, Some(f.buyer), Some(other))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, stale) = f
        .turn(
            f.buyer,
            thread,
            say("Swap bid $920, same costs."),
            vec![text_reply("Which voyage and charges?")],
        )
        .await;
    assert!(f.model.calls() > calls);
    assert_eq!(stale["artifacts"], json!([]));
    assert_eq!(
        read(&f, &path).await["reference"]["delivery_usd_per_mt"],
        "25"
    );
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_chat_answers_followups_privately_only_for_one_current_approval() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let watch = read(&f, &path).await;
    let thread = f.thread(f.buyer).await;
    let request = json!({
        "mode":"type",
        "text":"Watch Aurora’s spread. Assume a $900 swap bid, delivery $20 and no other costs."
    });
    let (_, turn) = f
        .turn(f.buyer, thread, request, review_aurora(&watch))
        .await;
    assert_eq!(
        turn["artifacts"][0]["reference"],
        consent()["reference"],
        "{turn}"
    );
    let active = enable(&f, &path).await;
    let calls = f.model.calls();
    let typed = |text: &str| json!({"mode":"type","text":text,"client_turn_id":Uuid::new_v4()});
    for (text, expected) in [
        (
            "What’s the most I can pay for fuel?",
            json!({"kind":"offer"}),
        ),
        (
            "Would $2,086/MT delivered work?",
            json!({"kind":"supplier_offer","usd_per_mt":"2086","basis":"delivered"}),
        ),
        (
            "如果不含配送费每吨2,068美元呢？",
            json!({"kind":"supplier_offer","usd_per_mt":"2068","basis":"before_delivery"}),
        ),
        ("What changed?", json!({"kind":"movement"})),
        ("What if barging goes up?", json!({"kind":"delivery"})),
        (
            "如果配送费增加每吨 5 美元呢？",
            json!({"kind":"delivery_increase","usd_per_mt":"5"}),
        ),
        (
            "What if barging goes up by $1,753.50 for the whole stem?",
            json!({"kind":"delivery_total_increase","usd_total":"1753.5"}),
        ),
        (
            "如果整船驳运费增加 3,500 美元呢？",
            json!({"kind":"delivery_total_increase","usd_total":"3500"}),
        ),
        ("What swap bid do I need?", json!({"kind":"bid"})),
        ("燃料到船价最高多少？", json!({"kind":"offer"})),
        (
            "How much would that save across the whole stem?",
            json!({"kind":"margin"}),
        ),
    ] {
        let body = typed(text);
        let (status, result) = f.post_turn(f.buyer, thread, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let card = &result["artifacts"][0];
        assert_eq!(card["question"], expected, "{result}");
        assert_eq!(card["watch_id"], active["watch_id"]);
        assert_eq!(card["expected_enabled"], true);
        assert_eq!(card["expected_version"], active["version"]);
        assert!(card.get("reference").is_none());
        assert!(!card.to_string().contains("exit_bid"));
        assert_eq!(result["proposals"], json!([]));
        let (_, replay) = f.post_turn(f.buyer, thread, body).await;
        assert_eq!(replay["artifacts"], result["artifacts"]);
    }
    assert_eq!(f.model.calls(), calls);
    let after = read(&f, &path).await;
    for field in ["version", "reference", "reference_until"] {
        assert_eq!(after[field], active[field]);
    }
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
    let other = endpoint(&f, "SPOT", 180).await;
    enable(&f, &other).await;
    let (_, ambiguous) = f
        .turn(
            f.buyer,
            thread,
            typed("What if barging goes up?"),
            vec![text_reply("Which voyage?")],
        )
        .await;
    assert!(f.model.calls() > calls);
    assert_eq!(ambiguous["artifacts"], json!([]));
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn book_chat_answers_only_the_latest_price_prompt_without_an_extra_model_call() {
    let f = Fixture::with_watches(true).await;
    let path = endpoint(&f, "SPOT", 120).await;
    let watch = read(&f, &path).await;
    let thread = f.thread(f.buyer).await;
    let open = || json!({"mode":"type","text":"Keep an eye on Aurora’s spread."});
    let answer = || {
        json!({"mode":"type","client_turn_id":Uuid::new_v4(),
        "text":"Swap bid $900, barge $4,509 for the whole stem and $2/MT other fees."})
    };
    let (_, start) = f.turn(f.buyer, thread, open(), review_aurora(&watch)).await;
    let request = &start["artifacts"][0];
    assert_eq!(request["expected_enabled"], false, "{start}");
    assert!(request.get("reference").is_none());
    let calls = f.model.calls();
    let prices = answer();
    let (status, review) = f.post_turn(f.buyer, thread, prices.clone()).await;
    assert_eq!(status, StatusCode::OK, "{review}");
    let terms = &review["artifacts"][0];
    assert_eq!(terms["watch_id"], request["watch_id"]);
    assert_eq!(terms["expected_version"], 0);
    assert_eq!(terms["expected_enabled"], false);
    assert_eq!(
        terms["reference"],
        json!({
            "exit_bid_usd_per_mt":"900","delivery_usd_per_mt":"18","other_costs_usd_per_mt":"2"
        })
    );
    assert_eq!(review["proposals"], json!([]));
    let (_, replay) = f.post_turn(f.buyer, thread, prices).await;
    assert_eq!(replay["artifacts"], review["artifacts"]);
    assert_eq!(f.model.calls(), calls);
    assert_eq!(read(&f, &path).await["enabled"], false);
    f.turn(f.buyer, thread, open(), review_aurora(&watch)).await;
    let calls = f.model.calls();
    let (_, zh) = f
        .post_turn(
            f.buyer,
            thread,
            json!({"mode":"type",
        "text":"掉期买价每吨905美元，配送费18，其他费用2。"}),
        )
        .await;
    assert_eq!(
        zh["artifacts"][0]["reference"]["exit_bid_usd_per_mt"], "905",
        "{zh}"
    );
    assert_eq!(
        zh["assistant_event"]["content"]["reply"],
        "用这些条件可以吗？"
    );
    assert_eq!(f.model.calls(), calls);
    for cause in [
        "already answered",
        "elapsed",
        "intervening",
        "question",
        "different vessel",
        "changed approval",
    ] {
        if cause != "already answered" {
            f.turn(f.buyer, thread, open(), review_aurora(&watch)).await;
        }
        let mut input = answer();
        match cause {
            "elapsed" => {
                sqlx::query(
                    "UPDATE public.desk_events SET created_at=now()-interval '16 minutes'
                             WHERE thread_id=$1 AND kind='assistant_turn'",
                )
                .bind(thread)
                .execute(&f.admin)
                .await
                .unwrap();
            }
            "intervening" => {
                f.turn(
                    f.buyer,
                    thread,
                    json!({"mode":"type","text":"Thanks."}),
                    vec![text_reply("Welcome.")],
                )
                .await;
            }
            "question" => {
                input["text"] =
                    json!("What if the swap bid is $900, delivery $18 and other fees $2?")
            }
            "different vessel" => {
                input["text"] = json!("Orion swap bid $900, delivery $18 and other fees $2.")
            }
            "changed approval" => {
                enable(&f, &path).await;
            }
            _ => {}
        }
        let before = f.model.calls();
        let (status, message) = f
            .turn(f.buyer, thread, input, vec![text_reply("Which voyage?")])
            .await;
        assert_eq!(status, StatusCode::OK, "{cause} {message}");
        assert!(f.model.calls() > before, "{cause} {message}");
        assert_eq!(message["artifacts"], json!([]), "{cause}");
    }
    assert_eq!(
        read(&f, &path).await["reference"]["delivery_usd_per_mt"],
        "20"
    );
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}
