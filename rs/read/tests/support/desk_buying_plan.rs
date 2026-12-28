//! Buyer recommendations use a bounded, live book. The buyer's explicit
//! review starts a regular pending proposal and never places it.
use super::*;

const DRAFT_BIDS: &str = "SELECT count(*) FROM public.desk_proposals WHERE side='BID'";
const PLACED_BIDS: &str = "SELECT count(*) FROM public.orderbook_orders WHERE side='BID'";

fn enable(f: &mut Fixture, enabled: bool) {
    let desk = &mut Arc::make_mut(&mut f.state.config).phase2.desk;
    desk.enabled = true;
    desk.procurement_enabled = enabled;
    desk.proactive_enabled = false;
    let runtime = DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: None,
    };
    f.router = user_routes(runtime.clone()).merge(admin_routes(runtime));
}

// Start with a real, eligible ask created through the supplier path. The
// supplied intensity has no effect on the Singapore to Busan voyage.
async fn market() -> (Fixture, Uuid) {
    let mut f = Fixture::new().await;
    enable(&mut f, true);
    f.approve_kyc(f.buyer, f.buyer_organization).await;
    let id = f.resting_ask().await.parse().unwrap();
    (f, id)
}

async fn another_ask(f: &Fixture, size: &str, price: &str) -> Uuid {
    ask_at(f, POINT, size, price).await
}

async fn ask_at(f: &Fixture, point: &str, size: &str, price: &str) -> Uuid {
    let mut args = proposal_arguments_at(price);
    args["quantity_mt"] = json!(size);
    args["delivery_point"] = json!(point);
    let proposal = f.proposal(f.supplier, args).await;
    f.warm_confirm_connections().await;
    let (status, placed) = f.confirm(f.supplier, proposal).await;
    assert_eq!(status, StatusCode::OK, "{placed}");
    placed["order"]["id"].as_str().unwrap().parse().unwrap()
}

fn arguments(size: &str) -> Value {
    json!({
        "market_product": PRODUCT, "availability_window":"SPOT", "quantity_mt":size,
        "delivery_points":[POINT], "from_port": POINT, "to_port":"Busan",
        "ets_price_eur_per_tonne":"68", "eur_to_usd":"1.08",
    })
}

async fn compare(f: &Fixture, thread: Uuid, args: Value) -> Value {
    compare_with_reply(
        f,
        thread,
        args,
        "Here is the cost comparison for your review.",
    )
    .await
}

async fn compare_with_reply(f: &Fixture, thread: Uuid, args: Value, answer: &str) -> Value {
    let mut text = String::from("Compare compliant costs for the requested volume.");
    if let Some(fee) = args["split_delivery_usd"].as_str() {
        text.push_str(&format!(
            " Extra delivery charge for this split: USD {fee}."
        ));
    }
    let replies = vec![
        tool_reply("evaluate_compliant_options", args),
        text_reply(answer),
    ];
    let (status, turn) = f
        .turn(f.buyer, thread, json!({"mode":"type","text":text}), replies)
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(turn["proposals"], json!([]));
    let card = &turn["artifacts"][0];
    assert_eq!(card["artifact_type"], "compliant_cost_ranking", "{turn}");
    assert_eq!(turn["assistant_event"]["artifacts"][0], *card);
    card.clone()
}

fn review(card: &Value) -> Value {
    json!({
        "mode":"type", "text":"Prepare the suggested bid for review.",
        "review_plan_id":card["artifact_id"], "client_turn_id":Uuid::new_v4(),
    })
}

async fn rejected(f: &Fixture, buyer: Uuid, thread: Uuid, card: &Value, code: &str) {
    let expected = if code == "DESK_PLAN_NOT_FOUND" {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::CONFLICT
    };
    let before = f.model.calls();
    let (status, body) = f.post_turn(buyer, thread, review(card)).await;
    assert_eq!(status, expected, "{body}");
    assert_eq!(body["detail"]["code"], code, "{body}");
    assert_eq!(f.model.calls(), before);
    assert_eq!(f.count(DRAFT_BIDS).await, 0);
    assert_eq!(f.count(PLACED_BIDS).await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_uses_full_volume_and_replays_one_unplaced_review_without_a_model() {
    let (f, ask) = market().await;
    another_ask(&f, "200", "880.00").await;
    let thread = f.thread(f.buyer).await;
    let mut request = arguments(QUANTITY);
    request.as_object_mut().unwrap().remove("delivery_points");
    // A numeric claim reaches the verifier. Plain introductory prose does not.
    let card = compare_with_reply(
        &f,
        thread,
        request,
        "The cheaper offer covers only 200 MT of the requested 250.5 MT.",
    )
    .await;
    assert_eq!(card["recommendation"]["searched_points"], json!([POINT]));
    assert!(
        f.model
            .last_messages()
            .contains("voyage origin as the loading port")
    );
    assert_eq!(card["options"][0]["covers_requested_quantity"], false);
    assert_eq!(card["options"][0]["available_quantity_mt"], "200");
    // Historical rankings retain a hypothetical voyage total. It is
    // not a price at which this partial offer can supply all 250.5 MT.
    let impossible = card["options"][0]["total_voyage_compliant_usd"]
        .as_str()
        .unwrap();
    let messages = f.model.last_messages();
    assert!(!messages.contains(impossible));
    assert!(messages.contains("covers_requested_quantity"));
    let verification = f.model.last_verifier_payload();
    let checked = &verification["current_cards"][0]["options"][0];
    assert_eq!(checked["available_quantity_mt"], "200");
    assert_eq!(checked["covers_requested_quantity"], false);
    assert!(!verification.to_string().contains(impossible));
    let plan = &card["recommendation"];
    assert_eq!(plan["action"], "review_bid", "{card}");
    assert_eq!(plan["can_prepare_bid"], true);
    assert_eq!(plan["reason"], "full_coverage");
    assert_eq!(plan["max_covered_mt"], QUANTITY);
    assert_eq!(plan["legs"][0]["offer_id"], ask.to_string());
    assert_eq!(plan["limit_usd_per_mt"], PRICE);
    assert_eq!(
        plan["estimated_total_compliant_usd"],
        plan["estimated_total_fuel_usd"]
    );
    assert!(!f.model.last_messages().contains(&ask.to_string()));
    assert_eq!(f.count(DRAFT_BIDS).await, 0);
    assert_eq!(
        f.events(f.buyer, thread).await[1]["artifacts"][0]["recommendation"],
        *plan
    );

    let request = review(&card);
    let calls = f.model.calls();
    let verifier_calls = f.model.verifier_messages.lock().unwrap().len();
    let (status, drafted) = f.post_turn(f.buyer, thread, request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{drafted}");
    assert_eq!(drafted["replayed"], false);
    assert_eq!(
        drafted["user_event"]["content"]["review_plan_id"],
        card["artifact_id"]
    );
    let bid = &drafted["proposals"][0];
    assert_eq!(bid["status"], "pending");
    assert_eq!(bid["side"], "BID");
    assert_eq!(bid["market_product"], PRODUCT);
    assert_eq!(bid["delivery_point"], POINT);
    assert_eq!(bid["availability_window"], "SPOT");
    assert_eq!(bid["quantity_mt"], QUANTITY);
    assert_eq!(bid["limit_price_usd"], PRICE);
    assert_eq!(drafted["artifacts"][0]["proposal_id"], bid["id"]);
    for plan in [None, Some(Uuid::new_v4())] {
        let mut wrong = request.clone();
        if let Some(plan) = plan {
            wrong["review_plan_id"] = json!(plan);
        } else {
            wrong.as_object_mut().unwrap().remove("review_plan_id");
        }
        let (status, refused) = f.post_turn(f.buyer, thread, wrong).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["detail"]["code"], "DESK_PLAN_CHANGED");
        assert!(refused["proposals"].is_null());
    }
    let (status, replayed) = f.post_turn(f.buyer, thread, request).await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed["replayed"], true);
    assert_eq!(
        replayed["assistant_event"]["id"],
        drafted["assistant_event"]["id"]
    );
    assert_eq!(replayed["proposals"][0]["id"], bid["id"]);
    assert_eq!(f.model.calls(), calls);
    assert_eq!(
        f.model.verifier_messages.lock().unwrap().len(),
        verifier_calls
    );
    assert_eq!(f.events(f.buyer, thread).await.as_array().unwrap().len(), 4);
    assert_eq!(f.count(DRAFT_BIDS).await, 1);
    assert_eq!(f.count(PLACED_BIDS).await, 0);
    assert_eq!(f.count("SELECT count(*) FROM public.trades").await, 0);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_reprices_both_full_volume_ports_beyond_the_display_limit() {
    let (f, origin) = market().await;
    let other = ask_at(&f, "Shanghai", QUANTITY, "895.25").await;
    // Eleven real, lower-priced partials would use the entire ranking if
    // its display limit were applied before considering full coverage.
    sqlx::query(
        "INSERT INTO public.orderbook_orders (
        organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,
        side,product_id,delivery_point_id,quantity_mt,remaining_quantity_mt,price_per_mt_usd,
        certification_declared,certification_scheme,specification_standard,msds_available,
        carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,expires_at)
        SELECT organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,
            side,product_id,delivery_point_id,200,200,850+i,
            certification_declared,certification_scheme,specification_standard,msds_available,
            carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,now()+interval '1 hour'
        FROM public.orderbook_orders CROSS JOIN generate_series(1,11) AS s(i) WHERE id=$1",
    )
    .bind(origin)
    .execute(&f.admin)
    .await
    .unwrap();
    let mut request = arguments(QUANTITY);
    request["delivery_points"] = json!([POINT, "Shanghai"]);
    let thread = f.thread(f.buyer).await;
    let card = compare(&f, thread, request.clone()).await;
    let rows = card["options"].as_array().unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0]["fuel_price_usd_per_mt"], "851.00");
    assert_eq!(rows[0]["covers_requested_quantity"], false);
    for (point, price) in [(POINT, PRICE), ("Shanghai", "895.25")] {
        assert!(
            rows.iter().any(|row| row["delivery_point"] == point
                && row["fuel_price_usd_per_mt"] == price
                && row["covers_requested_quantity"] == true),
            "{card}"
        );
    }
    let plan = &card["recommendation"];
    assert_eq!(plan["legs"][0]["delivery_point"], "Shanghai");
    assert_eq!(plan["legs"][0]["offer_id"], other.to_string());
    assert_eq!(plan["limit_usd_per_mt"], "895.25");
    assert_eq!(plan["estimated_total_compliant_usd"], "224260.13");
    assert_eq!(plan["can_prepare_bid"], true);
    let budget = &plan["port_comparison"];
    assert_eq!(budget["origin"], POINT);
    assert_eq!(budget["origin_total_usd"], "226765.13");
    assert_eq!(budget["break_even_usd"], "2505.00");
    assert_eq!(budget["max_extra_usd"], "2504.99");

    // The chosen offer is identical, but the cost boundary at which it
    // makes sense to load elsewhere has changed. Review must catch this.
    sqlx::query(
        "UPDATE public.orderbook_orders SET price_per_mt_usd=price_per_mt_usd+1 WHERE id=$1",
    )
    .bind(origin)
    .execute(&f.admin)
    .await
    .unwrap();
    rejected(&f, f.buyer, thread, &card, "DESK_PLAN_CHANGED").await;
    let fresh_thread = f.thread(f.buyer).await;
    let fresh_card = compare(&f, fresh_thread, request).await;
    let updated = &fresh_card["recommendation"];
    assert_eq!(updated["legs"], plan["legs"]);
    assert_eq!(updated["port_comparison"]["origin_total_usd"], "227015.63");
    assert_eq!(updated["port_comparison"]["break_even_usd"], "2755.50");
    assert_eq!(updated["port_comparison"]["max_extra_usd"], "2755.49");
    let (status, result) = f
        .post_turn(f.buyer, fresh_thread, review(&fresh_card))
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let bid = &result["proposals"][0];
    assert_eq!(bid["status"], "pending");
    assert_eq!(bid["delivery_point"], "Shanghai");
    assert_eq!(bid["limit_price_usd"], "895.25");
    assert_eq!(f.count(PLACED_BIDS).await, 0);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_prices_typed_fame_terms_but_never_prepares_an_ordinary_bid() {
    let (f, seed) = market().await;
    let product = f
        .state
        .policy
        .products
        .iter()
        .find(|product| product.qualification_profile == "fame_v1")
        .unwrap();
    let day = Utc::now().date_naive() + chrono::Duration::days(5);
    let terms = json!({
        "schema_version":1, "side":"ASK", "neat_fame":true, "uco_mass_pct":100,
        "standard":"EN_14214", "standard_edition":"2012+A2:2019",
        "sustainability_scheme":"ISCC_EU", "certificate_reference":"fixture-certificate",
        "certificate_holder":"fixture-supplier", "certificate_valid_until":day,
        "evidence_status":"PENDING", "evidence_due":"BEFORE_LOADING",
        "ci_gco2e_mj":"40.00", "ci_methodology":"RED II", "ci_boundary":"well to wake",
        "ci_basis":"ACTUAL", "lhv_mj_kg":"40.00",
    });
    // Only i=0 qualifies. Each cheaper alternative violates one explicit
    // constraint (delivery date, standard, quote age or full quantity).
    // The scalar carbon and energy columns are deliberately left blank.
    sqlx::query(
        "INSERT INTO public.orderbook_orders (
        organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,
        side,product_id,delivery_point_id,quantity_mt,remaining_quantity_mt,price_per_mt_usd,
        certification_declared,certification_scheme,specification_standard,msds_available,
        feedstock,origin,expires_at,delivery_window_start,delivery_window_end,
        created_at,updated_at,fame_terms)
        SELECT organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,
            side,$2,delivery_point_id,CASE WHEN i=4 THEN 200 ELSE 300 END,
            CASE WHEN i=4 THEN 200 ELSE 300 END,900-i,true,'ISCC_EU',
            CASE WHEN i=2 THEN 'EN_14214 2012' ELSE 'EN_14214 2012+A2:2019' END,true,
            'UCO',origin,now()+interval '1 hour',
            $3::date-(i=1)::int,$3::date-(i=1)::int,
            now()-interval '2 hours',now()-(i=3)::int*interval '2 hours',
            CASE WHEN i=2 THEN jsonb_set($4::jsonb,'{standard_edition}',to_jsonb('2012'::text))
                 ELSE $4::jsonb END
        FROM public.orderbook_orders CROSS JOIN generate_series(0,4) AS s(i) WHERE id=$1",
    )
    .bind(seed)
    .bind(product.id)
    .bind(day)
    .bind(&terms)
    .execute(&f.admin)
    .await
    .unwrap();
    let mut request = arguments("250");
    request["market_product"] = json!(product.code);
    request["to_port"] = json!("Rotterdam");
    request["reporting_year"] = json!(2026);
    request["delivery_on"] = json!(day);
    request["specification"] = json!("EN_14214 2012+A2:2019");
    request["max_quote_age_minutes"] = json!(60);
    request["allow_split"] = json!(false);
    let thread = f.thread(f.buyer).await;
    let card = compare(&f, thread, request).await;
    assert!(card["recommendation"].is_null(), "{card}");
    assert_eq!(card["options"].as_array().unwrap().len(), 1, "{card}");
    let row = &card["options"][0];
    assert_eq!(row["provenance"], "LIVE");
    assert_eq!(row["executable"], false);
    assert_eq!(row["available_quantity_mt"], "300");
    assert_eq!(row["fuel_price_usd_per_mt"], "900.00");
    // At 50% EU share the declared 40 g/MJ and 40 MJ/kg imply a
    // -684.30198... USD/MT FuelEU illustration (before rounding).
    assert_eq!(row["fueleu_delta_usd_per_mt"], "-684.30");
    assert_eq!(row["total_voyage_compliant_usd"], "53924.50");
    let reason = row["reason"].as_str().unwrap();
    assert!(reason.contains("intensity 40") && reason.contains("Specialist terms"));
    let messages = f.model.last_messages();
    assert!(messages.contains("specialist_terms"));
    assert!(!messages.contains("fixture-certificate"));
    rejected(&f, f.buyer, thread, &card, "DESK_REVIEW_UNAVAILABLE").await;
    f.assert_chain_valid().await;
}

pub(super) async fn add_demo_ask(f: &Fixture, ask: Uuid) {
    // Order provenance is immutable. Add a cheaper, full-volume DEMO ask
    // with matching declarations and a verified owner in a reserved seed org.
    let demo = Uuid::parse_str("4da7b285-34ee-5443-9406-f96b4ed1a251").unwrap();
    sqlx::query(
        "INSERT INTO public.organizations(id,name,type,verification_status,provenance,created_at)
        VALUES ($1,'Test demo','FUEL_SUPPLIER','APPROVED','DEMO',now())",
    )
    .bind(demo)
    .execute(&f.admin)
    .await
    .unwrap();
    let owner = Uuid::new_v4();
    sqlx::query("INSERT INTO public.users (id,email,password_hash,role,status,email_verified,
        organization_id,kyc_status,kyc_organization_id)
        VALUES ($1,'demo-supplier@example.test','test','SUPPLIER','APPROVED',true,$2,'APPROVED',$2)")
        .bind(owner).bind(demo).execute(&f.admin).await.unwrap();
    sqlx::query(
        "INSERT INTO public.orderbook_orders (
        organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,
        side,product_id,delivery_point_id,quantity_mt,remaining_quantity_mt,price_per_mt_usd,
        certification_declared,certification_scheme,specification_standard,msds_available,
        carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,expires_at)
        SELECT $2,$3,$3,'SELF_SERVICE','DEMO','ASK',product_id,delivery_point_id,quantity_mt,
            remaining_quantity_mt,880,certification_declared,certification_scheme,
            specification_standard,msds_available,carbon_intensity_gco2_mj,carbon_intensity_method,
            feedstock,origin,now()+interval '1 hour'
        FROM public.orderbook_orders WHERE id=$1",
    )
    .bind(ask)
    .bind(demo)
    .bind(owner)
    .execute(&f.admin)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_rechecks_exact_price_revision_and_expiry_before_proposing() {
    let (mut f, ask) = market().await;
    add_demo_ask(&f, ask).await;
    // Change one fact at a time, starting each case from a fresh comparison.
    for sql in [
        "UPDATE public.orderbook_orders SET price_per_mt_usd=price_per_mt_usd+0.01 WHERE id=$1",
        "UPDATE public.orderbook_orders SET version=version+1 WHERE id=$1",
        "UPDATE public.orderbook_orders SET expires_at=now()-interval '1 second' WHERE id=$1",
    ] {
        let thread = f.thread(f.buyer).await;
        let card = compare(&f, thread, arguments(QUANTITY)).await;
        assert_eq!(card["recommendation"]["can_prepare_bid"], true, "{card}");
        assert_eq!(
            card["recommendation"]["legs"][0]["offer_id"],
            ask.to_string()
        );
        assert_eq!(card["options"].as_array().unwrap().len(), 1);
        assert_eq!(card["options"][0]["provenance"], "LIVE");
        sqlx::query(sql).bind(ask).execute(&f.admin).await.unwrap();
        rejected(&f, f.buyer, thread, &card, "DESK_PLAN_CHANGED").await;
    }
    let after = compare(&f, f.thread(f.buyer).await, arguments(QUANTITY)).await;
    assert_eq!(after["recommendation"]["reason"], "no_eligible_volume");
    assert_eq!(after["options"], json!([]));
    // Verify the exact same ask is visible through the public policy.
    enable(&mut f, false);
    let preview = compare(&f, f.thread(f.buyer).await, arguments(QUANTITY)).await;
    assert_eq!(preview["options"][0]["provenance"], "DEMO");
    assert_eq!(preview["options"][0]["executable"], false);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_is_private_to_its_thread_and_the_switch_is_checked_again_at_review() {
    let (mut f, _) = market().await;
    let thread = f.thread(f.buyer).await;
    // Singapore is the only stocked port. An implicit search for a voyage
    // departing Busan cannot silently recommend bunkering in Singapore.
    let mut implicit = arguments(QUANTITY);
    implicit.as_object_mut().unwrap().remove("delivery_points");
    implicit["from_port"] = json!("Busan");
    implicit["to_port"] = json!("Shanghai");
    let local = compare(&f, thread, implicit.clone()).await;
    assert_eq!(local["recommendation"]["searched_points"], json!(["Busan"]));
    assert_eq!(local["recommendation"]["reason"], "no_eligible_volume");
    assert_eq!(local["options"], json!([]));
    let mut alternative = implicit.clone();
    alternative["delivery_points"] = json!([POINT]);
    let card = compare(&f, thread, alternative).await;
    assert_eq!(card["recommendation"]["searched_points"], json!([POINT]));
    assert_eq!(card["recommendation"]["can_prepare_bid"], true);
    assert!(
        f.model
            .last_messages()
            .contains("Never claim the lowest delivered cost")
    );
    f.approve_kyc(f.other_buyer, f.buyer_organization).await;
    for user in [f.other_buyer, f.buyer] {
        let other = f.thread(user).await;
        rejected(&f, user, other, &card, "DESK_PLAN_NOT_FOUND").await;
    }
    enable(&mut f, false);
    rejected(&f, f.buyer, thread, &card, "DESK_REVIEW_UNAVAILABLE").await;
    // Non-procurement comparisons retain their unrestricted market search.
    let basic = compare(&f, f.thread(f.buyer).await, implicit).await;
    assert!(basic["recommendation"].is_null());
    assert_eq!(basic["options"][0]["delivery_point"], POINT);
    assert_eq!(basic["options"][0]["covers_requested_quantity"], true);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_requires_saved_split_permission_known_fees_and_net_savings() {
    let (f, _) = market().await;
    another_ask(&f, QUANTITY, PRICE).await;
    let mut args = arguments("500");
    args["allow_split"] = json!(true);
    args["max_quote_age_minutes"] = json!(120);
    args["min_net_savings_usd"] = json!("0");
    let thread = f.thread(f.buyer).await;
    let first = compare(&f, thread, args.clone()).await;
    assert_eq!(first["recommendation"]["allow_split"], false);
    assert_eq!(first["recommendation"]["reason"], "insufficient_volume");
    assert_eq!(first["recommendation"]["max_covered_mt"], QUANTITY);

    let preferences = json!({"compliance_posture":{"procurement":{
        "allow_split":true,"max_quote_age_minutes":15,"minimum_net_split_savings_usd":"450.00"
    }}});
    let (status, saved) = f
        .send(
            Method::PUT,
            "/api/desk/profile",
            Some(f.buyer),
            Some(preferences),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let unknown = compare(&f, thread, args.clone()).await;
    assert_eq!(unknown["recommendation"]["reason"], "split_charges_unknown");
    assert_eq!(unknown["recommendation"]["max_quote_age_minutes"], 15);
    assert_eq!(unknown["recommendation"]["min_net_savings_usd"], "450.00");
    rejected(&f, f.buyer, thread, &unknown, "DESK_REVIEW_UNAVAILABLE").await;

    // 500 MT at $1 less per tonne leaves $50 for incremental delivery.
    another_ask(&f, "500", "906.25").await;
    let thread = f.thread(f.buyer).await;
    let ceiling = compare(&f, thread, args.clone()).await;
    assert_eq!(
        ceiling["recommendation"]["max_split_delivery_for_savings_usd"],
        "50.00"
    );
    args["split_delivery_usd"] = json!("50.01");
    let over = compare(&f, thread, args.clone()).await;
    assert_eq!(over["recommendation"]["action"], "review_bid");
    assert_eq!(
        over["recommendation"]["considered_split_net_savings_usd"],
        "449.99"
    );
    args["split_delivery_usd"] = json!("50.00");
    let split = compare(&f, thread, args.clone()).await;
    let plan = &split["recommendation"];
    assert_eq!(plan["action"], "review_split");
    assert_eq!(plan["reason"], "lower_cost_split");
    assert_eq!(plan["can_prepare_bid"], false);
    assert_eq!(plan["legs"].as_array().unwrap().len(), 2);
    assert_ne!(plan["legs"][0]["offer_id"], plan["legs"][1]["offer_id"]);
    assert_eq!(plan["estimated_total_compliant_usd"], "452675.00");
    assert_eq!(plan["estimated_total_fuel_usd"], "452625.00");
    assert_eq!(plan["considered_split_net_savings_usd"], "450.00");
    rejected(&f, f.buyer, thread, &split, "DESK_REVIEW_UNAVAILABLE").await;

    args["allow_split"] = json!(false);
    let single = compare(&f, f.thread(f.buyer).await, args).await;
    assert_eq!(single["recommendation"]["allow_split"], false);
    assert_eq!(single["recommendation"]["reason"], "full_coverage");
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_excludes_stale_or_date_specific_volume_and_keeps_conditions_manual() {
    let (f, ask) = market().await;
    let thread = f.thread(f.buyer).await;
    let mut args = arguments(QUANTITY);
    args["to_port"] = json!("Rotterdam");
    let eu = compare(&f, thread, args.clone()).await;
    let estimate = &eu["recommendation"];
    assert_eq!(estimate["reason"], "full_coverage");
    assert_ne!(
        estimate["estimated_total_compliant_usd"],
        estimate["estimated_total_fuel_usd"]
    );
    assert_eq!(estimate["can_prepare_bid"], false);
    rejected(&f, f.buyer, thread, &eu, "DESK_REVIEW_UNAVAILABLE").await;

    let thread = f.thread(f.buyer).await;
    let day = Utc::now().date_naive() + chrono::Duration::days(2);
    sqlx::query(
        "UPDATE public.orderbook_orders SET delivery_window_start=$2, delivery_window_end=$2,
        updated_at=now()-interval '1 hour', version=version+1 WHERE id=$1",
    )
    .bind(ask)
    .bind(day)
    .execute(&f.admin)
    .await
    .unwrap();
    let mut args = arguments(QUANTITY);
    for _ in 0..3 {
        let card = compare(&f, thread, args.clone()).await;
        assert_eq!(
            card["recommendation"]["reason"], "no_eligible_volume",
            "{card}"
        );
        assert_eq!(card["recommendation"]["legs"], json!([]));
        if args.get("delivery_on").is_none() {
            args["delivery_on"] = json!(day);
            args["specification"] = json!("Not the offered specification");
        } else {
            args["specification"] = json!("IMPCA");
            args["max_quote_age_minutes"] = json!(30);
        }
    }
    args["max_quote_age_minutes"] = json!(120);
    let card = compare(&f, thread, args).await;
    let plan = &card["recommendation"];
    assert_eq!(plan["delivery_on"], json!(day));
    assert_eq!(plan["specification"], "IMPCA");
    assert_eq!(plan["reason"], "full_coverage");
    assert_eq!(plan["can_prepare_bid"], false);
    rejected(&f, f.buyer, thread, &card, "DESK_REVIEW_UNAVAILABLE").await;
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_cannot_be_converted_to_an_order_with_a_model_only_limit() {
    let (f, ask) = market().await;
    let thread = f.thread(f.buyer).await;
    let mut args = arguments(QUANTITY);
    args["ets_price_eur_per_tonne"] = json!("68.157");
    let mut ungrounded = args.clone();
    ungrounded["split_delivery_usd"] = json!("0");
    let (status, turn) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"How much to cover the whole 250.5 MT?"}),
            vec![
                tool_reply("evaluate_compliant_options", ungrounded),
                tool_reply("create_proposal", proposal_arguments()),
                text_reply("One offer covers 250.5 MT."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let card = &turn["artifacts"][0];
    assert_eq!(card["assumptions"]["ets_price_eur_per_tonne"], "68.157");
    assert!(card["recommendation"]["split_delivery_usd"].is_null());
    assert_eq!(
        card["recommendation"]["legs"][0]["offer_id"],
        ask.to_string()
    );
    assert_eq!(turn["proposals"], json!([]));
    let verified = f.model.last_verifier_payload();
    assert_eq!(
        verified["current_cards"][0]["recommendation"]["legs"][0]["ask_usd_per_mt"],
        PRICE
    );
    assert!(!verified.to_string().contains(&ask.to_string()));
    assert!(f.model.last_messages().contains("review_required"));
    let (status, answer) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"Yes"}),
            vec![
                tool_reply("create_proposal", proposal_arguments()),
                text_reply("Check those 250.5 MT again."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["proposals"], json!([]));
    assert_eq!(f.count(DRAFT_BIDS).await, 0);
    assert!(
        !f.model
            .last_verifier_payload()
            .to_string()
            .contains(&ask.to_string())
    );
    // A buyer can still make a separate proposal with their own terms.
    let (status, fresh) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"Bid 250.5 MT Bio Methanol Singapore SPOT at $899.50"}),
            vec![
                tool_reply("create_proposal", proposal_arguments_at("899.50")),
                text_reply("Review the bid."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    assert_eq!(
        fresh["proposals"][0]["limit_price_usd"], "899.50",
        "{fresh}"
    );
    assert_eq!(f.count(DRAFT_BIDS).await, 1);
    assert_eq!(f.count(PLACED_BIDS).await, 0);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_rechecks_supplier_eligibility_and_competing_full_coverage() {
    let (f, _) = market().await;
    let thread = f.thread(f.buyer).await;
    let first = compare(&f, thread, arguments(QUANTITY)).await;
    another_ask(&f, QUANTITY, "900.00").await;
    rejected(&f, f.buyer, thread, &first, "DESK_PLAN_CHANGED").await;
    let latest = compare(&f, thread, arguments(QUANTITY)).await;
    assert_eq!(latest["recommendation"]["limit_usd_per_mt"], "900.00");
    sqlx::query(
        "UPDATE public.users SET kyc_status='PENDING', kyc_organization_id=NULL WHERE id=$1",
    )
    .bind(f.supplier)
    .execute(&f.admin)
    .await
    .unwrap();
    rejected(&f, f.buyer, thread, &latest, "DESK_PLAN_CHANGED").await;
    let after = compare(&f, thread, arguments(QUANTITY)).await;
    assert_eq!(after["recommendation"]["reason"], "no_eligible_volume");
    assert_eq!(after["options"], json!([]));
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn buying_plan_confirmation_keeps_limit_separate_from_partial_fill_prices() {
    let mut f = Fixture::new().await;
    enable(&mut f, true);
    f.approve_kyc(f.buyer, f.buyer_organization).await;
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    let partial = another_ask(&f, "200", "880.00").await;
    let whole = another_ask(&f, "500", PRICE).await;
    let thread = f.thread(f.buyer).await;
    let card = compare(&f, thread, arguments("500")).await;
    let plan = &card["recommendation"];
    assert_eq!(plan["allow_split"], false);
    assert_eq!(plan["legs"][0]["offer_id"], whole.to_string());
    assert_eq!(plan["estimated_total_fuel_usd"], "452625.00");
    let (status, draft) = f.post_turn(f.buyer, thread, review(&card)).await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    let proposal: Uuid = draft["proposals"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(f.count(PLACED_BIDS).await, 0);
    assert_eq!(f.count("SELECT count(*) FROM public.trades").await, 0);

    // A separately confirmed ordinary limit bid has price priority. It
    // does not reserve the single ask used to estimate full coverage.
    f.warm_confirm_connections().await;
    let (status, confirmed) = f.confirm(f.buyer, proposal).await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(confirmed["order"]["status"], "FILLED");
    assert_eq!(confirmed["receipt"]["price_usd_per_mt"], PRICE);
    assert_eq!(confirmed["receipt"]["quantity_mt"], "500");
    let bid: Uuid = confirmed["order"]["id"].as_str().unwrap().parse().unwrap();
    let actual: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.trades WHERE bid_order_id=$1
            AND status='CONFIRMED' AND buyer_provenance='REAL' AND seller_provenance='REAL'
            AND ((ask_order_id=$2 AND quantity_mt=200 AND price_per_mt_usd=880)
                OR (ask_order_id=$3 AND quantity_mt=300 AND price_per_mt_usd=905.25))",
    )
    .bind(bid)
    .bind(partial)
    .bind(whole)
    .fetch_one(&f.admin)
    .await
    .unwrap();
    assert_eq!(actual, 2);
    let (status, digest) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"Show my trades."}),
            vec![
                tool_reply("get_my_trades", json!({})),
                text_reply("Here are the fills."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{digest}");
    let trades = &digest["artifacts"][0];
    assert_eq!(trades["artifact_type"], "trade_digest");
    assert_eq!(trades["trade_count"], 2);
    assert_eq!(trades["includes_demo_trades"], false);
    assert_eq!(trades["total_quantity_mt"], "500");
    assert_eq!(trades["total_value_usd"], "447575.00");
    let rows = trades["trades"].as_array().unwrap();
    for (quantity, price) in [("200", "880.00"), ("300", PRICE)] {
        assert!(
            rows.iter()
                .any(|row| row["quantity_mt"] == quantity && row["price_usd_per_mt"] == price)
        );
    }
    f.assert_chain_valid().await;
}

async fn read_placed_bid(f: &Fixture, proposal: Uuid) -> Value {
    let path = format!("{DESK}/proposals/{proposal}");
    let (status, body) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["proposal"]["id"], proposal.to_string());
    body["proposal"].clone()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn execution_detail_tracks_partial_then_later_matched_volume_without_repricing_the_receipt() {
    let mut f = Fixture::new().await;
    enable(&mut f, true);
    f.approve_kyc(f.buyer, f.buyer_organization).await;
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    another_ask(&f, "200", "880.00").await;
    let mut args = proposal_arguments();
    args["quantity_mt"] = json!("500");
    let proposal = f.proposal(f.buyer, args).await;
    assert!(
        read_placed_bid(&f, proposal)
            .await
            .get("execution")
            .is_none()
    );
    f.warm_confirm_connections().await;
    let (status, placed) = f.confirm(f.buyer, proposal).await;
    assert_eq!(status, StatusCode::OK, "{placed}");
    assert_eq!(placed["receipt"]["price_usd_per_mt"], PRICE);
    assert!(placed["proposal"].get("execution").is_none());
    let id = placed["order"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let first = read_placed_bid(&f, proposal).await;
    let partial = &first["execution"];
    assert_eq!(partial["order_id"], id.to_string(), "{first}");
    assert_eq!(partial["order_status"], "PARTIALLY_FILLED");
    assert_eq!(partial["trade_count"], 1);
    assert_eq!(partial["matched_quantity_mt"], "200");
    assert_eq!(partial["matched_value_usd"], "176000.00");
    assert_eq!(partial["average_price_usd_per_mt"], "880.00");
    assert_eq!(partial["below_limit_usd"], "5050.00");
    assert_eq!(partial["pending_quantity_mt"], "0");
    assert_eq!(partial["remaining_quantity_mt"], "300");
    let checked: chrono::DateTime<Utc> = serde_json::from_value(partial["as_of"].clone()).unwrap();
    assert!(checked <= Utc::now());

    // The second match trades at the resting bid. A later read sees both
    // fills, including the original lower-priced trade, on this one order.
    another_ask(&f, "300", "900.00").await;
    let complete = read_placed_bid(&f, proposal).await;
    assert_eq!(complete["quantity_mt"], "500");
    assert_eq!(complete["limit_price_usd"], PRICE);
    assert_eq!(complete["total_value_usd"], "452625.00");
    let filled = &complete["execution"];
    assert_eq!(filled["order_id"], id.to_string());
    assert_eq!(filled["order_status"], "FILLED");
    assert!(filled["order_version"].as_i64().unwrap() > partial["order_version"].as_i64().unwrap());
    assert_eq!(filled["trade_count"], 2);
    assert_eq!(filled["matched_quantity_mt"], "500");
    assert_eq!(filled["matched_value_usd"], "447575.00");
    assert_eq!(filled["average_price_usd_per_mt"], "895.15");
    assert_eq!(filled["below_limit_usd"], "5050.00");
    assert_eq!(filled["pending_quantity_mt"], "0");
    assert_eq!(filled["remaining_quantity_mt"], "0");
    // Final delivery quantities and invoice prices do not rewrite matches.
    sqlx::query(
        "UPDATE public.trades SET status=CASE WHEN quantity_mt=200 THEN 'PAID' ELSE 'DELIVERED' END,
          delivered_at=now(), paid_at=CASE WHEN quantity_mt=200 THEN now() END,
          final_quantity_mt=quantity_mt-1, final_price_per_mt=price_per_mt_usd+1,
          final_total_usd=(quantity_mt-1)*(price_per_mt_usd+1) WHERE bid_order_id=$1",
    )
    .bind(id)
    .execute(&f.admin)
    .await
    .unwrap();
    let later = read_placed_bid(&f, proposal).await;
    assert_eq!(later["execution"]["trade_count"], 2);
    assert_eq!(later["execution"]["matched_value_usd"], "447575.00");
    assert_eq!(later["execution"]["below_limit_usd"], "5050.00");
    assert!(later["execution"].get("final_total_usd").is_none());
    let (_, page) = f
        .send(
            Method::GET,
            &format!("{DESK}/proposals"),
            Some(f.buyer),
            None,
        )
        .await;
    assert_eq!(page["proposals"][0]["order_id"], id.to_string());
    assert!(page["proposals"][0].get("execution").is_none());
    for hidden in [
        f.buyer,
        f.buyer_organization,
        f.supplier,
        f.supplier_organization,
    ] {
        assert!(!filled.to_string().contains(&hidden.to_string()));
    }
    assert_eq!(f.count(PLACED_BIDS).await, 1);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn execution_detail_keeps_pending_takes_declines_and_cancelled_remainders_distinct() {
    let f = Fixture::new().await;
    f.approve_kyc(f.buyer, f.buyer_organization).await;
    let proposal = f.proposal(f.buyer, proposal_arguments()).await;
    f.warm_confirm_connections().await;
    let (status, placed) = f.confirm(f.buyer, proposal).await;
    assert_eq!(status, StatusCode::OK, "{placed}");
    let id = placed["order"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let open = read_placed_bid(&f, proposal).await;
    assert_eq!(open["execution"]["order_status"], "OPEN", "{open}");
    assert_eq!(open["execution"]["remaining_quantity_mt"], QUANTITY);
    // A pending direct take consumes the entire order before confirmation.
    sqlx::query(
        "INSERT INTO public.trades
            (bid_order_id,buyer_id,seller_id,buyer_user_id,seller_user_id,initiator_org_id,initiated_by,
             quantity_mt,price_per_mt_usd,status,buyer_provenance,seller_provenance,
             product_id,product_name,fuel_type,fuel_grade,market_product,delivery_point_id,
             delivery_point_name,delivery_point_region,availability_window)
         SELECT o.id,o.organization_id,$2,o.owner_user_id,$3,$2,'SELLER',
               o.quantity_mt,o.price_per_mt_usd,'PENDING_CONFIRMATION','REAL','REAL',
               p.id,p.name,p.fuel_type,p.fuel_grade,$4,d.id,d.name,d.region,o.availability_window
         FROM public.orderbook_orders o JOIN public.products p ON p.id=o.product_id
         JOIN public.delivery_points d ON d.id=o.delivery_point_id WHERE o.id=$1",
    )
    .bind(id).bind(f.supplier_organization).bind(f.supplier).bind(PRODUCT)
    .execute(&f.admin).await.unwrap();
    sqlx::query("UPDATE public.orderbook_orders SET remaining_quantity_mt=0,status='FILLED',version=version+1 WHERE id=$1")
        .bind(id).execute(&f.admin).await.unwrap();
    let reserved = read_placed_bid(&f, proposal).await;
    let check = &reserved["execution"];
    assert_eq!(check["order_status"], "FILLED", "{reserved}");
    assert_eq!(check["pending_quantity_mt"], QUANTITY);
    assert_eq!(check["matched_quantity_mt"], "0");
    assert_eq!(check["trade_count"], 0);
    assert_eq!(check["matched_value_usd"], "0.00");
    assert_eq!(check["remaining_quantity_mt"], "0");
    assert_eq!(check.get("average_price_usd_per_mt"), Some(&Value::Null));
    assert_eq!(check.get("below_limit_usd"), Some(&Value::Null));
    sqlx::query("UPDATE public.trades SET status='DECLINED' WHERE bid_order_id=$1")
        .bind(id)
        .execute(&f.admin)
        .await
        .unwrap();
    // Do not fabricate a fill if the volumes cannot be reconciled.
    assert!(
        read_placed_bid(&f, proposal)
            .await
            .get("execution")
            .is_none()
    );
    sqlx::query("UPDATE public.orderbook_orders SET remaining_quantity_mt=quantity_mt,status='OPEN',version=version+1 WHERE id=$1")
        .bind(id).execute(&f.admin).await.unwrap();
    let restored = read_placed_bid(&f, proposal).await;
    assert_eq!(restored["execution"]["order_status"], "OPEN");
    assert_eq!(restored["execution"]["remaining_quantity_mt"], QUANTITY);
    assert_eq!(restored["execution"]["pending_quantity_mt"], "0");
    sqlx::query(
        "UPDATE public.orderbook_orders SET status='CANCELLED',version=version+1 WHERE id=$1",
    )
    .bind(id)
    .execute(&f.admin)
    .await
    .unwrap();
    let cancelled = read_placed_bid(&f, proposal).await;
    assert_eq!(cancelled["status"], "confirmed");
    assert_eq!(cancelled["execution"]["order_status"], "CANCELLED");
    assert_eq!(cancelled["execution"]["remaining_quantity_mt"], QUANTITY);
    assert_eq!(cancelled["execution"]["matched_quantity_mt"], "0");
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn execution_detail_requires_exact_owner_order_key_market_and_terms() {
    let (f, ask) = market().await;
    let proposal = f.proposal(f.buyer, proposal_arguments()).await;
    f.warm_confirm_connections().await;
    let (status, placed) = f.confirm(f.buyer, proposal).await;
    assert_eq!(status, StatusCode::OK, "{placed}");
    let id = placed["order"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let own = read_placed_bid(&f, proposal).await;
    assert_eq!(own["execution"]["matched_quantity_mt"], QUANTITY, "{own}");
    assert_eq!(own["execution"].get("below_limit_usd"), Some(&Value::Null));
    let path = format!("{DESK}/proposals/{proposal}");
    for other in [f.other_buyer, f.supplier] {
        let (status, body) = f.send(Method::GET, &path, Some(other), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(!body.to_string().contains(&id.to_string()));
    }
    let seller: Uuid = sqlx::query_scalar("SELECT id FROM public.desk_proposals WHERE order_id=$1")
        .bind(ask)
        .fetch_one(&f.admin)
        .await
        .unwrap();
    let (status, side) = f
        .send(
            Method::GET,
            &format!("{DESK}/proposals/{seller}"),
            Some(f.supplier),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(side["proposal"].get("execution").is_none());
    sqlx::query("UPDATE public.trades SET buyer_user_id=$2 WHERE bid_order_id=$1")
        .bind(id)
        .bind(f.other_buyer)
        .execute(&f.admin)
        .await
        .unwrap();
    assert!(
        read_placed_bid(&f, proposal)
            .await
            .get("execution")
            .is_none()
    );
    sqlx::query("UPDATE public.trades SET buyer_user_id=$2 WHERE bid_order_id=$1")
        .bind(id)
        .bind(f.buyer)
        .execute(&f.admin)
        .await
        .unwrap();
    for (statement, target, visible) in [
        (
            "UPDATE public.orderbook_orders SET price_per_mt_usd=906 WHERE id=$1",
            id,
            false,
        ),
        (
            "UPDATE public.orderbook_orders SET price_per_mt_usd=905.25 WHERE id=$1",
            id,
            true,
        ),
        (
            "UPDATE public.desk_proposals SET availability_window='2027-CAL' WHERE id=$1",
            proposal,
            false,
        ),
        (
            "UPDATE public.desk_proposals SET availability_window='SPOT' WHERE id=$1",
            proposal,
            true,
        ),
    ] {
        sqlx::query(statement)
            .bind(target)
            .execute(&f.admin)
            .await
            .unwrap();
        let view = read_placed_bid(&f, proposal).await;
        assert_eq!(view["order_id"], id.to_string());
        assert_eq!(view.get("execution").is_some(), visible, "{view}");
    }
    sqlx::query("UPDATE public.orderbook_orders SET idempotency_key='another-order' WHERE id=$1")
        .bind(id)
        .execute(&f.admin)
        .await
        .unwrap();
    assert!(
        read_placed_bid(&f, proposal)
            .await
            .get("execution")
            .is_none()
    );
    f.assert_chain_valid().await;
}
