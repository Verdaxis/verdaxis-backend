//! Activate one accepted comparison, never a client-supplied price or a bid.
use super::desk_port_comparison::{check, first_card, market, quote, terms};
use super::*;

const RULES: &str = "/api/desk/triggers";

fn deadline() -> Value {
    json!({"expires_at":(Utc::now() + chrono::Duration::hours(8))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)})
}

pub(super) fn paths(card: &Value) -> (String, String) {
    let id = card["artifact_id"].as_str().unwrap();
    (
        format!("{RULES}/from-comparison/{id}"),
        format!("{RULES}/{id}"),
    )
}

pub(super) async fn rules(f: &Fixture, owner: Uuid) -> Vec<Value> {
    let (status, list) = f.send(Method::GET, RULES, Some(owner), None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list["triggers"].as_array().unwrap().clone()
}

/// A reload can ask about one comparison without fetching previous prices,
/// increasing the active count, or learning about another buyer's choices.
pub(super) async fn assert_decision(f: &Fixture, card: &Value, expected: Option<&str>) {
    let id = card["artifact_id"].as_str().unwrap();
    let query = format!("{RULES}?comparison_id={id}");
    for user in [f.buyer, f.other_buyer, f.supplier] {
        let (status, response) = f.send(Method::GET, &query, Some(user), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let mut list = json!({"triggers": rules(f, user).await});
        if user == f.buyer
            && let Some(state) = expected
        {
            list["decision"] = json!({"id":id,"watch_status":state});
        }
        assert_eq!(response, list);
    }
}

pub(super) async fn no_trade(f: &Fixture) {
    for query in [
        "SELECT count(*) FROM public.desk_proposals WHERE side='BID'",
        "SELECT count(*) FROM public.orderbook_orders WHERE side='BID'",
        "SELECT count(*) FROM public.trades",
    ] {
        assert_eq!(f.count(query).await, 0);
    }
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn port_watch_uses_only_the_latest_reviewed_terms_and_replays_one_owner_decision() {
    let (f, _, _) = market().await;
    for owner in [f.buyer, f.supplier] {
        let (status, flags) = f
            .send(
                Method::GET,
                &format!("{DESK}/capabilities"),
                Some(owner),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(flags["port_savings"] == true, owner == f.buyer);
    }
    let open = super::desk_port_comparison::question().replace(
        "I need at least $25,000 net savings.",
        "Would the detour save money overall?",
    );
    let mut no_target = terms();
    no_target
        .as_object_mut()
        .unwrap()
        .remove("min_net_savings_usd");
    let reply = check(&f, f.thread(f.buyer).await, &open, no_target).await;
    let (open_path, _) = paths(&reply["artifacts"][0]);
    let (status, reply) = f
        .send(Method::POST, &open_path, Some(f.buyer), Some(deadline()))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");

    let thread = f.thread(f.buyer).await;
    let card = first_card(&f, thread).await;
    let (path, item) = paths(&card);
    let body = deadline();
    assert!(rules(&f, f.buyer).await.is_empty());
    let calls = f.model.calls();
    assert_decision(&f, &card, None).await;
    for query in [
        format!("{RULES}?comparison_id=bad"),
        format!(
            "{RULES}?comparison_id={}&comparison_id={}",
            Uuid::new_v4(),
            Uuid::new_v4()
        ),
    ] {
        let (status, _) = f.send(Method::GET, &query, Some(f.buyer), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, reply) = f
        .send(Method::POST, &path, Some(f.other_buyer), Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
    let (status, reply) = f
        .send(Method::POST, &path, Some(f.supplier), Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["detail"]["code"], "PORT_SAVINGS_UNAVAILABLE");
    for (url, input) in [
        (RULES, json!({"kind":"port_savings","config":terms()})),
        (
            &path,
            json!({"expires_at":body["expires_at"],"terms":terms()}),
        ),
        (
            &path,
            json!({"expires_at":body["expires_at"],"last_fired_at":null}),
        ),
        (&path, json!({"expires_at":"2020-01-01T00:00:00Z"})),
        (&path, json!({"expires_at":"2099-01-01T00:00:00Z"})),
    ] {
        let (status, reply) = f.send(Method::POST, url, Some(f.buyer), Some(input)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    }
    // A tab may sit open for a while. Even one extra microsecond beyond the
    // original observation's 24-hour window needs a new comparison.
    let observed: chrono::DateTime<Utc> = card["comparison"]["as_of"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let end = chrono::DateTime::from_timestamp_micros(observed.timestamp_micros() + 1).unwrap()
        + chrono::Duration::hours(24);
    let (status, reply) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(json!({"expires_at":end})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["detail"]["code"], "PORT_COMPARISON_CHANGED");

    // Even the correct source ID cannot authorize an ambiguous response,
    // different evidence, or a comparison tied to a mutable voyage.
    let content: Value =
        sqlx::query_scalar("SELECT content FROM public.desk_events WHERE thread_id=$1 AND seq=2")
            .bind(thread)
            .fetch_one(&f.admin)
            .await
            .unwrap();
    let mut mismatch = content.clone();
    mismatch["turn_evidence"][0]["port_comparison"]["terms"]["extra_hours"] = json!("100");
    let mut voyage = content.clone();
    voyage["turn_evidence"][0]["voyage_source"] = json!({"id":Uuid::new_v4()});
    let mut uncertain = content.clone();
    uncertain["guard"]["replaced"] = json!("false");
    let mut linked = card.clone();
    linked["voyage_linked"] = json!(true);
    let mut another = card.clone();
    another["artifact_id"] = json!(Uuid::new_v4());
    let replace = async |answer: &Value, cards: Value| {
        sqlx::query(
            "UPDATE public.desk_events SET content=$2, artifacts=$3 WHERE thread_id=$1 AND seq=2",
        )
        .bind(thread)
        .bind(answer)
        .bind(cards)
        .execute(&f.admin)
        .await
        .unwrap();
    };
    for (answer, cards) in [
        (&mismatch, json!([card])),
        (&voyage, json!([card])),
        (&uncertain, json!([card])),
        (&content, json!([linked])),
        (&content, json!([card, another])),
    ] {
        replace(answer, cards).await;
        let (status, reply) = f
            .send(Method::POST, &path, Some(f.buyer), Some(body.clone()))
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{reply}");
        assert_eq!(reply["detail"]["code"], "PORT_COMPARISON_CHANGED");
    }
    replace(&content, json!([card])).await;
    assert!(rules(&f, f.buyer).await.is_empty());
    let save = || f.send(Method::POST, &path, Some(f.buyer), Some(body.clone()));
    let (first, retry) = tokio::join!(save(), save());
    assert_eq!(first, retry);
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    let saved = &first.1["trigger"];
    assert_eq!(saved["id"], card["artifact_id"]);
    assert_eq!(saved["config"], terms());
    assert_eq!(saved["watch_status"], "active");
    assert_eq!(saved["enabled"], true);
    assert!(first.1.get("comparison").is_none());
    assert_decision(&f, &card, Some("active")).await;
    assert_eq!(rules(&f, f.buyer).await, vec![saved.clone()]);
    assert!(rules(&f, f.other_buyer).await.is_empty());
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_audit_events WHERE kind='trigger_created'")
            .await,
        1
    );
    assert_eq!(
        f.send(
            Method::PATCH,
            &item,
            Some(f.buyer),
            Some(json!({"enabled":true}))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (status, reply) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(json!({"expires_at":"2099-01-01T00:00:00Z"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["detail"]["code"], "TRIGGER_CHANGED");
    assert_eq!(f.model.calls(), calls);
    let next = first_card(&f, f.thread(f.buyer).await).await;
    let (second, _) = paths(&next);
    let (status, reply) = f
        .send(Method::POST, &second, Some(f.buyer), Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["detail"]["code"], "TRIGGER_EXISTS");
    no_trade(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn port_watch_returns_a_fresh_qualifying_comparison_without_arming_even_after_a_lost_reply() {
    let (f, _, alt) = market().await;
    let original = first_card(&f, f.thread(f.buyer).await).await;
    let (path, _) = paths(&original);
    assert_eq!(original["comparison"]["result"]["meets_target"], false);
    let body = deadline();
    let save = || f.send(Method::POST, &path, Some(f.buyer), Some(body.clone()));
    quote(&f, alt, 800).await;
    let decision = save().await;
    assert_eq!(decision.0, StatusCode::OK, "{}", decision.1);
    let row = &decision.1["trigger"];
    assert_eq!(row["watch_status"], "already_met");
    assert_eq!(row["enabled"], false);
    assert!(row["last_fired_at"].is_null());
    assert_eq!(row["config"], terms());
    let evidence = &decision.1["comparison"];
    assert_eq!(evidence["terms"], terms());
    assert_eq!(evidence["result"]["net_savings_usd"], "48000");
    assert_eq!(evidence["result"]["meets_target"], true);
    assert_eq!(evidence["alternate"]["ask_usd_per_mt"], "800");
    assert!(
        evidence["as_of"]
            .as_str()
            .is_some_and(|stamp| !stamp.is_empty())
    );
    quote(&f, alt, 845).await;
    assert_eq!(save().await, decision);
    quote(&f, alt, 795).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert_eq!(save().await, decision);
    assert!(rules(&f, f.buyer).await.is_empty());
    assert!(feed(&f, f.buyer).await.is_empty());
    assert_eq!(f.count("SELECT count(*) FROM public.desk_audit_events WHERE kind='trigger_created' AND payload::text LIKE '%48000%'").await,0);
    assert_decision(&f, &original, Some("already_met")).await;
    no_trade(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn port_watch_rejects_a_superseded_card_and_cancellation_is_final_even_on_retry() {
    let (mut f, _, alt) = market().await;
    let thread = f.thread(f.buyer).await;
    let original = first_card(&f, thread).await;
    let (old, _) = paths(&original);
    let body = deadline();
    let mut costs = terms();
    costs["extra_hours"] = json!("400");
    costs["extra_fuel_usd"] = json!("260000");
    let text = "Actually, make that 400 hours total and $260,000 extra fuel";
    let reply = check(&f, thread, text, costs).await;
    let revised = reply["artifacts"][0].clone();
    assert_eq!(revised["comparison"]["terms"]["extra_hours"], "400");
    assert_eq!(revised["comparison"]["terms"]["extra_fuel_usd"], "260000");
    let (path, item) = paths(&revised);
    let (status, reply) = f
        .send(Method::POST, &old, Some(f.buyer), Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["detail"]["code"], "PORT_COMPARISON_CHANGED");
    assert_eq!(
        f.send(Method::POST, &path, Some(f.buyer), Some(body.clone()))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        f.send(Method::DELETE, &item, Some(f.other_buyer), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(rules(&f, f.buyer).await.len(), 1);
    let desk = &mut Arc::make_mut(&mut f.state.config).phase2.desk;
    desk.proactive_enabled = false;
    desk.procurement_enabled = false;
    let runtime = DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: None,
    };
    f.router = user_routes(runtime.clone()).merge(admin_routes(runtime));
    let (status, flags) = f
        .send(
            Method::GET,
            &format!("{DESK}/capabilities"),
            Some(f.buyer),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(flags.get("port_savings").is_none());
    assert_eq!(flags["manage_port_savings"], true);
    assert_eq!(rules(&f, f.buyer).await.len(), 1);
    let (status, reply) = f.send(Method::DELETE, &item, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["deleted"]["watch_status"], "inactive");
    assert_decision(&f, &revised, Some("inactive")).await;
    assert_eq!(reply["deleted"]["enabled"], false);
    let desk = &mut Arc::make_mut(&mut f.state.config).phase2.desk;
    desk.proactive_enabled = true;
    desk.procurement_enabled = true;
    let runtime = DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: None,
    };
    f.router = user_routes(runtime.clone()).merge(admin_routes(runtime));
    quote(&f, alt, 700).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    let (status, reply) = f
        .send(Method::POST, &path, Some(f.buyer), Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["detail"]["code"], "TRIGGER_REMOVED");
    assert!(rules(&f, f.buyer).await.is_empty());
    assert!(feed(&f, f.buyer).await.is_empty());
    no_trade(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn port_watch_reads_both_live_full_size_asks_and_two_reactors_can_fire_only_once() {
    let (f, planned, alt) = market().await;
    let original = first_card(&f, f.thread(f.buyer).await).await;
    let (path, item) = paths(&original);
    let body = deadline();
    let save = || f.send(Method::POST, &path, Some(f.buyer), Some(body.clone()));
    // The visible $845 ask has changed to $840 by the time the buyer
    // opts in. Only that later registration read may explain the alert.
    assert_eq!(original["comparison"]["alternate"]["ask_usd_per_mt"], "845");
    quote(&f, alt, 840).await;
    let (status, saved) = save().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["trigger"]["config"], terms());
    assert!(!saved.to_string().contains("baseline"));
    let calls = f.model.calls();
    quote(&f, alt, 800).await;
    // A change to the planned price can remove apparent savings.
    quote(&f, planned, 945).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    quote(&f, planned, 1000).await;
    // Neither a stale ask nor an insufficient one can consume the alert.
    sqlx::query(
        "UPDATE public.orderbook_orders SET updated_at=now()-interval '16 minutes' WHERE id=$1",
    )
    .bind(alt)
    .execute(&f.admin)
    .await
    .unwrap();
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    quote(&f, alt, 800).await;
    sqlx::query("UPDATE public.orderbook_orders SET remaining_quantity_mt=2999.99 WHERE id=$1")
        .bind(alt)
        .execute(&f.admin)
        .await
        .unwrap();
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    sqlx::query("UPDATE public.orderbook_orders SET remaining_quantity_mt=3000 WHERE id=$1")
        .bind(alt)
        .execute(&f.admin)
        .await
        .unwrap();
    let now = Utc::now();
    tokio::join!(
        reactor::market_pass(&f.state, now),
        reactor::market_pass(&f.state, now)
    );
    let messages = feed(&f, f.buyer).await;
    assert_eq!(messages.len(), 1);
    let card = &messages[0]["artifacts"][0];
    assert_eq!(card["artifact_type"], "proactive_opportunity");
    assert_eq!(card["trigger_kind"], "port_savings");
    assert_eq!(card["provenance"], "LIVE");
    assert!(card["recommended_proposal_id"].is_null());
    assert!(card["savings_usd_per_mt"].is_null());
    let notice = &card["port_savings"];
    assert_eq!(notice["trigger_id"], original["artifact_id"]);
    assert_ne!(card["artifact_id"], notice["trigger_id"]);
    assert_eq!(notice["comparison"]["terms"], terms());
    assert_eq!(notice["comparison"]["result"]["net_savings_usd"], "48000");
    assert_eq!(notice["comparison"]["result"]["meets_target"], true);
    let earlier = &notice["baseline"];
    let stamp = |v: &Value| {
        v.as_str()
            .unwrap()
            .parse::<chrono::DateTime<Utc>>()
            .unwrap()
    };
    assert!(stamp(&original["comparison"]["as_of"]) < stamp(&earlier["as_of"]));
    assert!(stamp(&earlier["as_of"]) < stamp(&notice["comparison"]["as_of"]));
    assert_eq!(
        earlier,
        &json!({
            "as_of":earlier["as_of"],
            "planned_ask_usd_per_mt":"1000",
            "alternate_ask_usd_per_mt":"840",
            "net_savings_usd":"-72000",
        })
    );
    assert!(card["summary"].as_str().unwrap().contains("48000"));
    for private in [planned, alt, f.supplier, f.supplier_organization] {
        assert!(!card.to_string().contains(&private.to_string()));
    }
    assert!(feed(&f, f.other_buyer).await.is_empty());
    let (status, replay) = save().await;
    assert_eq!(status, StatusCode::OK);
    assert_decision(&f, &original, Some("fired")).await;
    assert_eq!(replay["trigger"]["watch_status"], "fired");
    assert_eq!(replay["trigger"]["enabled"], false);
    assert!(replay["trigger"]["last_fired_at"].is_string());
    assert!(rules(&f, f.buyer).await.is_empty());
    assert_eq!(
        f.send(
            Method::PATCH,
            &item,
            Some(f.buyer),
            Some(json!({"enabled":true}))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    quote(&f, alt, 790).await;
    reactor::market_pass(&f.state, Utc::now() + chrono::Duration::minutes(3)).await;
    assert_eq!(feed(&f, f.buyer).await, messages);
    assert_eq!(f.count("SELECT count(*) FROM public.desk_audit_events WHERE kind='proactive_card_sent' AND payload->>'trigger_kind'='port_savings'").await,1);
    // A second intentional alert may start without coverage at Houston.
    // The first fresh full size offer is not a price drop from a stale ask.
    quote(&f, alt, 845).await;
    let next = first_card(&f, f.thread(f.buyer).await).await;
    let (second, _) = paths(&next);
    sqlx::query(
        "UPDATE public.orderbook_orders SET updated_at=now()-interval '16 minutes' WHERE id=$1",
    )
    .bind(alt)
    .execute(&f.admin)
    .await
    .unwrap();
    let (status, _) = f
        .send(Method::POST, &second, Some(f.buyer), Some(deadline()))
        .await;
    assert_eq!(status, StatusCode::OK);
    quote(&f, alt, 800).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    let all = feed(&f, f.buyer).await;
    assert_eq!(all.len(), 2);
    let fresh = all
        .iter()
        .map(|row| &row["artifacts"][0]["port_savings"])
        .find(|n| n["trigger_id"] == next["artifact_id"])
        .unwrap();
    let baseline = &fresh["baseline"];
    assert_eq!(
        baseline,
        &json!({
            "as_of":baseline["as_of"],
            "planned_ask_usd_per_mt":"1000",
            "alternate_ask_usd_per_mt":null,
            "net_savings_usd":null,
        })
    );
    assert_eq!(fresh["comparison"]["result"]["net_savings_usd"], "48000");
    // Only the second comparison used the model. Both alerts ran without it.
    assert_eq!(f.model.calls(), calls + 2);
    no_trade(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn port_watch_waits_for_an_available_wake_then_checks_new_prices_instead_of_replaying_old_savings()
 {
    let (f, _, alt) = market().await;
    let card = first_card(&f, f.thread(f.buyer).await).await;
    let (path, _) = paths(&card);
    assert_eq!(
        f.send(Method::POST, &path, Some(f.buyer), Some(deadline()))
            .await
            .0,
        StatusCode::OK
    );
    let ordinary = json!({"kind":"price_below","config":{"market_product":PRODUCT,"delivery_point":POINT,"threshold_usd_per_mt":"910"}});
    assert_eq!(
        f.send(Method::POST, RULES, Some(f.buyer), Some(ordinary))
            .await
            .0,
        StatusCode::CREATED
    );
    // A legacy row without the registration prices must still notify.
    sqlx::query("UPDATE public.desk_proactive_triggers SET config=config-'baseline' WHERE kind='port_savings'")
        .execute(&f.admin).await.unwrap();
    buyer_control(&f, json!({"max_daily_proactive_wakes":1})).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    let first = feed(&f, f.buyer).await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["artifacts"][0]["trigger_kind"], "price_below");
    quote(&f, alt, 800).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert_eq!(feed(&f, f.buyer).await, first);
    assert_eq!(rules(&f, f.buyer).await.len(), 2);
    quote(&f, alt, 850).await;
    buyer_control(&f, json!({"max_daily_proactive_wakes":2})).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert_eq!(feed(&f, f.buyer).await, first);
    quote(&f, alt, 795).await;
    assert_eq!(f.control(true).await.0, StatusCode::OK);
    reactor::market_pass(&f.state, Utc::now()).await;
    let (status, flags) = f
        .send(
            Method::GET,
            &format!("{DESK}/capabilities"),
            Some(f.buyer),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(flags.get("port_savings").is_none());
    assert!(flags.get("manage_port_savings").is_none());
    assert_eq!(
        f.send(Method::GET, RULES, Some(f.buyer), None).await.0,
        StatusCode::LOCKED
    );
    assert_eq!(f.control(false).await.0, StatusCode::OK);
    assert_eq!(feed(&f, f.buyer).await, first);
    // The scan wrapped to the one-shot while the recurring rule cooled
    // down. Make that rule due again, so it leads the original page. Only
    // the qualifying one-shot should take the last available wake.
    let cursor = f
        .state
        .desk_scans
        .position(ScanLane::MarketTriggers)
        .unwrap();
    assert_eq!(json!(cursor.id), card["artifact_id"]);
    sqlx::query(
        "UPDATE public.desk_proactive_triggers
                 SET last_fired_at=now()-interval '1 hour' WHERE kind='price_below'",
    )
    .execute(&f.admin)
    .await
    .unwrap();
    reactor::market_pass(&f.state, Utc::now()).await;
    assert_eq!(
        f.state.desk_scans.position(ScanLane::MarketTriggers),
        Some(cursor)
    );
    let feed = feed(&f, f.buyer).await;
    assert_eq!(feed.len(), 2);
    let card = feed
        .iter()
        .find(|e| e["artifacts"][0]["trigger_kind"] == "port_savings")
        .unwrap();
    assert_eq!(
        card["artifacts"][0]["port_savings"]["comparison"]["result"]["net_savings_usd"],
        "63000"
    );
    assert!(
        card["artifacts"][0]["port_savings"]
            .get("baseline")
            .is_none()
    );
    no_trade(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn port_watch_expires_before_a_late_quote_and_frees_its_slot_in_the_shared_limit() {
    let (f, _, alt) = market().await;
    // A comparison with one missing live ask can still be watched for both.
    sqlx::query(
        "UPDATE public.orderbook_orders SET updated_at=now()-interval '16 minutes' WHERE id=$1",
    )
    .bind(alt)
    .execute(&f.admin)
    .await
    .unwrap();
    let card = first_card(&f, f.thread(f.buyer).await).await;
    assert!(card["comparison"]["result"].is_null());
    let (path, _) = paths(&card);
    let body = deadline();
    assert_eq!(
        f.send(Method::POST, &path, Some(f.buyer), Some(body))
            .await
            .0,
        StatusCode::OK
    );
    sqlx::query(
        "INSERT INTO public.desk_proactive_triggers(id,user_id,organization_id,kind,config,enabled)
         SELECT gen_random_uuid(),$1,$2,'match_approval','{}',false FROM generate_series(1,19)",
    )
    .bind(f.buyer)
    .bind(f.buyer_organization)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(rules(&f, f.buyer).await.len(), 20);
    let ordinary = || {
        f.send(
            Method::POST,
            RULES,
            Some(f.buyer),
            Some(json!({"kind":"morning_brief","config":{}})),
        )
    };
    let (status, err) = ordinary().await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["detail"]["code"], "TRIGGER_LIMIT");
    let expired: chrono::DateTime<Utc> = sqlx::query_scalar(
        "UPDATE public.desk_proactive_triggers SET created_at=now()-interval '1 hour',
           expires_at=now()-interval '1 second' WHERE kind='port_savings' RETURNING expires_at",
    )
    .fetch_one(&f.admin)
    .await
    .unwrap();
    quote(&f, alt, 800).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    assert_eq!(rules(&f, f.buyer).await.len(), 19);
    assert_eq!(ordinary().await.0, StatusCode::CREATED);
    let (status, row) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(json!({"expires_at":expired})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_decision(&f, &card, Some("expired")).await;
    assert_eq!(row["trigger"]["watch_status"], "expired");
    assert_eq!(row["trigger"]["enabled"], false);
    no_trade(&f).await;
}
