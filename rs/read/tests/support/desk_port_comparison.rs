//! Two full-size SPOT asks plus the buyer's explicit incremental charges.
//! The comparison itself never writes a quote, order, alert or proposal.
use super::*;
use verdaxis_read::desk::{
    audit::ActorMode,
    tools::{ToolContext, ToolOutput, dispatch, tool_specs_for},
};

pub(super) fn terms() -> Value {
    json!({
        "market_product":PRODUCT,"quantity_mt":"3000",
        "planned_port":"Rotterdam","alternate_port":"Houston",
        "planned_delivery_usd_per_mt":"15","alternate_delivery_usd_per_mt":"12",
        "extra_fuel_usd":"210000","extra_port_fees_usd":"28000",
        "extra_hours":"380","hourly_cost_usd":"850","min_net_savings_usd":"25000"
    })
}

pub(super) fn question() -> String {
    "For 3,000 MT of Bio Methanol compare current Verdaxis SPOT offers at my planned call Rotterdam \
     and the alternative Houston. Delivery is $15/MT at Rotterdam and $12/MT at Houston. \
     Houston adds $210,000 extra fuel, $28,000 extra port fees and 380 extra hours at $850/hour. \
     I need at least $25,000 net savings.".into()
}

async fn ask(f: &Fixture, source: Uuid, point: &str, price: i32) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO public.orderbook_orders (
            organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,
            side,product_id,delivery_point_id,quantity_mt,remaining_quantity_mt,price_per_mt_usd,
            certification_declared,certification_scheme,specification_standard,msds_available,
            carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,availability_window,
            status,created_at,updated_at,expires_at)
         SELECT organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,
            'ASK',product_id,d.id,4000,3000,$3::int,certification_declared,certification_scheme,
            specification_standard,msds_available,carbon_intensity_gco2_mj,carbon_intensity_method,
            feedstock,origin,'SPOT','PARTIALLY_FILLED',now()-interval '1 day',now()-interval '10 seconds',
            now()+interval '2 hours'
          FROM public.orderbook_orders o JOIN public.delivery_points d ON d.name=$2
         WHERE o.id=$1 RETURNING id",
    ).bind(source).bind(point).bind(price).fetch_one(&f.admin).await.unwrap()
}

pub(super) async fn market() -> (Fixture, Uuid, Uuid) {
    let (mut f, spot) = desk_annual_brief::market().await;
    let runtime = DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: Some(VoiceRuntime::new(Arc::new(f.voice.clone()))),
    };
    f.router = user_routes(runtime.clone()).merge(admin_routes(runtime));
    let planned = ask(&f, spot, "Rotterdam", 1000).await;
    let alternate = ask(&f, spot, "Houston", 845).await;
    (f, planned, alternate)
}

pub(super) async fn quote(f: &Fixture, id: Uuid, price: i32) {
    let updated = sqlx::query(
        "UPDATE public.orderbook_orders SET price_per_mt_usd=$2::int,
        updated_at=now(),version=version+1 WHERE id=$1",
    )
    .bind(id)
    .bind(price)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);
}

pub(super) fn context(f: &Fixture, mode: ActorMode) -> ToolContext {
    ToolContext {
        app: f.state.clone(),
        actor: buyer_actor(f),
        thread_id: Uuid::new_v4(),
        user_event_id: Uuid::new_v4(),
        attempt_id: Uuid::new_v4(),
        source_text: question(),
        checked_voyage: false,
        recent_buyer_texts: vec![],
        voice: mode == ActorMode::Call,
        mode,
        untrusted_input: false,
        now: Utc::now(),
        write_deadline: None,
        write_cancel: None,
    }
}

async fn compare(request: &ToolContext, terms: Value) -> ToolOutput {
    dispatch(request, "compare_port_offers", &terms.to_string()).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_port_tool_rechecks_both_prices_and_recalculates_the_corrected_costs() {
    let (f, planned, alternate) = market().await;
    let calls = f.model.calls();
    let read = |mode| context(&f, mode);
    for mode in [ActorMode::Type, ActorMode::Dictate, ActorMode::Call] {
        let ctx = read(mode);
        assert!(
            tool_specs_for(&ctx)
                .iter()
                .any(|s| s.name == "compare_port_offers")
        );
        let out = compare(&ctx, terms()).await;
        assert!(!out.is_error(), "{out:?}");
        assert!(out.proposal_ids.is_empty());
        assert_eq!(out.content["executable"], false);
        assert_eq!(out.artifacts.len(), 1);
        let card = serde_json::to_value(&out.artifacts[0]).unwrap();
        assert_eq!(card["artifact_type"], "port_comparison");
        let e = &card["comparison"];
        assert_eq!(*e, out.content["port_comparison"]);
        assert_eq!(e["terms"], terms());
        assert_eq!(e["availability_window"], "SPOT");
        assert_eq!(e["max_age_minutes"], 15);
        assert_eq!(e["planned"]["ask_usd_per_mt"], "1000");
        assert_eq!(e["alternate"]["ask_usd_per_mt"], "845");
        assert_eq!(e["alternate"]["available_mt"], "3000");
        assert_eq!(e["result"]["max_alternate_ask_usd_per_mt"], "807.66");
        assert_eq!(e["result"]["net_savings_usd"], "-87000");
        assert_eq!(e["result"]["meets_target"], false);
        for secret in [
            planned,
            alternate,
            f.supplier,
            f.supplier_organization,
            f.buyer,
        ] {
            assert!(!format!("{out:?}").contains(&secret.to_string()));
        }
    }
    quote(&f, alternate, 800).await;
    let current = compare(&read(ActorMode::Type), terms()).await;
    assert_eq!(
        current.content["port_comparison"]["result"]["net_savings_usd"],
        "48000"
    );
    assert_eq!(
        current.content["port_comparison"]["result"]["meets_target"],
        true
    );
    let mut updated = terms();
    updated["extra_hours"] = json!("400");
    updated["extra_fuel_usd"] = json!("260000");
    let mut ctx = read(ActorMode::Call);
    ctx.recent_buyer_texts.push(ctx.source_text);
    ctx.source_text = "Actually 400 hours total and $260,000 extra fuel.".into();
    let changed = compare(&ctx, updated.clone()).await;
    assert_eq!(
        changed.content["port_comparison"]["result"]["net_savings_usd"],
        "-19000"
    );
    quote(&f, planned, 980).await;
    let changed = compare(&ctx, updated).await;
    assert_eq!(
        changed.content["port_comparison"]["result"]["net_savings_usd"],
        "-79000"
    );
    assert_eq!(f.model.calls(), calls);
    for query in [
        "SELECT count(*) FROM public.desk_proposals WHERE side='BID'",
        "SELECT count(*) FROM public.orderbook_orders WHERE side='BID'",
        "SELECT count(*) FROM public.desk_proactive_triggers",
    ] {
        assert_eq!(f.count(query).await, 0);
    }
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_port_tool_never_combines_partial_asks_or_relaxes_the_freshness_screen() {
    let (f, planned, alternate) = market().await;
    let ctx = context(&f, ActorMode::Type);
    let small = ask(&f, alternate, "Houston", 450).await;
    let smaller = ask(&f, alternate, "Houston", 425).await;
    sqlx::query(
        "UPDATE public.orderbook_orders SET remaining_quantity_mt=2000 WHERE id IN ($1,$2)",
    )
    .bind(small)
    .bind(smaller)
    .execute(&f.admin)
    .await
    .unwrap();
    let cheap = ask(&f, alternate, "Houston", 400).await;
    let annual = desk_annual_brief::offer(&f, alternate, f.supplier, Utc::now().year() + 1).await;
    quote(&f, annual, 200).await;
    for change in [
        "updated_at=now()-interval '16 minutes'",
        "expires_at=now()-interval '1 second'",
        "expires_at=NULL",
        "off_spec=true",
        "certification_declared=false",
        "delivery_window_start=current_date,delivery_window_end=current_date",
    ] {
        let sql = format!("UPDATE public.orderbook_orders SET {change} WHERE id=$1");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(cheap)
            .execute(&f.admin)
            .await
            .unwrap();
        let read = compare(&ctx, terms()).await;
        assert_eq!(
            read.content["port_comparison"]["alternate"]["ask_usd_per_mt"], "845",
            "{change}: {read:?}"
        );
        sqlx::query("UPDATE public.orderbook_orders SET updated_at=now(),expires_at=now()+interval '2 hours',
             off_spec=false,certification_declared=true,delivery_window_start=NULL,delivery_window_end=NULL
             WHERE id=$1").bind(cheap).execute(&f.admin).await.unwrap();
    }
    sqlx::query("UPDATE public.orderbook_orders SET updated_at=now()-interval '2 minutes' WHERE id IN ($1,$2)")
        .bind(cheap).bind(alternate).execute(&f.admin).await.unwrap();
    let (status, body) = f
        .send(
            Method::PUT,
            "/api/desk/profile",
            Some(f.buyer),
            Some(json!({
                "compliance_posture":{"procurement":{"max_quote_age_minutes":1}}
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    quote(&f, planned, 1000).await;
    let read = compare(&ctx, terms()).await;
    let pair = &read.content["port_comparison"];
    assert_eq!(pair["max_age_minutes"], 1, "{read:?}");
    assert_eq!(pair["planned"]["ask_usd_per_mt"], "1000");
    assert!(pair["alternate"].is_null() && pair["result"].is_null());
    quote(&f, alternate, 800).await;
    let read = compare(&ctx, terms()).await;
    assert_eq!(
        read.content["port_comparison"]["alternate"]["ask_usd_per_mt"],
        "800"
    );
    sqlx::query("UPDATE public.users SET kyc_status='PENDING' WHERE id=$1")
        .bind(f.supplier)
        .execute(&f.admin)
        .await
        .unwrap();
    let read = compare(&ctx, terms()).await;
    let pair = &read.content["port_comparison"];
    assert!(
        pair.is_object()
            && pair["planned"].is_null()
            && pair["alternate"].is_null()
            && pair["result"].is_null()
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_port_tool_enforces_buyer_identity_gate_and_whole_lot() {
    let (f, _, _) = market().await;
    let ctx = context(&f, ActorMode::Type);
    for (field, value) in [
        ("quantity_mt", "199.99"),
        ("alternate_port", "Rotterdam"),
        ("availability_window", "2030-CAL"),
        ("alternate_ask_usd_per_mt", "1"),
    ] {
        let mut input = terms();
        input[field] = json!(value);
        assert!(compare(&ctx, input).await.is_error(), "{field}");
    }
    let mut forwarded = ctx.clone();
    forwarded.untrusted_input = true;
    let mut vendor = ctx.clone();
    vendor.actor = DeskActor {
        user_id: f.supplier,
        organization_id: f.supplier_organization,
        role: DeskRole::Supplier,
    };
    let mut disabled = ctx.clone();
    Arc::make_mut(&mut disabled.app.config)
        .phase2
        .desk
        .procurement_enabled = false;
    for denied in [forwarded, vendor, disabled, context(&f, ActorMode::Mandate)] {
        assert!(
            !tool_specs_for(&denied)
                .iter()
                .any(|s| s.name == "compare_port_offers")
        );
        let result = compare(&denied, terms()).await;
        assert_eq!(result.content["error"]["code"], "not_allowed");
        assert!(result.artifacts.is_empty());
    }
    let mut moved = ctx.clone();
    moved.actor.organization_id = f.supplier_organization;
    assert!(compare(&moved, terms()).await.is_error());
    assert_eq!(f.control(true).await.0, StatusCode::OK);
    assert!(compare(&ctx, terms()).await.is_error());
}

const WORDS: &str = "Here is how the two ports compare.";

/// One buyer message that the model answers with the paired tool. The model
/// maps the words to the terms. The server reads both prices.
pub(super) async fn check(f: &Fixture, thread: Uuid, text: &str, proposed: Value) -> Value {
    let calls = f.model.calls();
    let checks = f.model.verifier_messages.lock().unwrap().len();
    let body = json!({"mode":"type","text":text,"client_turn_id":Uuid::new_v4()});
    let replies = vec![
        tool_reply("compare_port_offers", proposed),
        text_reply(WORDS),
    ];
    let (status, turn) = f.turn(f.buyer, thread, body, replies).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(f.model.calls(), calls + 2, "{text}");
    assert_eq!(
        f.model.verifier_messages.lock().unwrap().len(),
        checks + 1,
        "a verdict about the card is always checked"
    );
    assert_eq!(turn["replayed"], false);
    assert_eq!(turn["proposals"], json!([]));
    let answer = &turn["assistant_event"]["content"];
    assert_eq!(answer["reply"], WORDS);
    assert_eq!(answer["guard"]["replaced"], false);
    assert_eq!(answer["reply_to"], turn["user_event"]["id"]);
    assert_eq!(turn["artifacts"], turn["assistant_event"]["artifacts"]);
    turn
}

/// The exact outcome that the model reads before it writes its reply.
fn checked_summary(f: &Fixture) -> String {
    voyage_tool_result(f, "compare_port_offers")["checked_summary"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// A turn that the model answers in words alone.
async fn talk(f: &Fixture, thread: Uuid, text: &str, reply: &str) -> Value {
    let body = json!({"mode":"type","text":text,"client_turn_id":Uuid::new_v4()});
    let (status, turn) = f.turn(f.buyer, thread, body, vec![text_reply(reply)]).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(turn["assistant_event"]["content"]["reply"], reply);
    assert_eq!(turn["artifacts"], json!([]));
    assert_eq!(turn["proposals"], json!([]));
    turn
}

fn card(turn: &Value) -> &Value {
    let answer = &turn["assistant_event"]["content"];
    assert_eq!(answer["tool_calls"], json!(["compare_port_offers"]));
    assert_eq!(turn["artifacts"].as_array().unwrap().len(), 1);
    let card = &turn["artifacts"][0];
    assert_eq!(card["artifact_type"], "port_comparison");
    assert_eq!(
        answer["turn_evidence"][0]["port_comparison"],
        card["comparison"]
    );
    card
}

pub(super) async fn first_card(f: &Fixture, thread: Uuid) -> Value {
    card(&check(f, thread, &question(), terms()).await).clone()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_port_dialogue_reprices_then_changes_costs_without_rewriting_history() {
    let (f, _, alternate) = market().await;
    let thread = f.thread(f.buyer).await;
    let first = check(&f, thread, &question(), terms()).await;
    quote(&f, alternate, 800).await;
    let second = check(&f, thread, "Recheck both ports", terms()).await;
    assert!(!checked_summary(&f).contains("estimate"));
    let mut revised = terms();
    revised["extra_hours"] = json!("400");
    revised["extra_fuel_usd"] = json!("260000");
    let third = check(
        &f,
        thread,
        "Actually, make that 400 hours total and $260,000 extra fuel",
        revised,
    )
    .await;
    assert_eq!(
        checked_summary(&f),
        "Rotterdam is now $19,000 cheaper. Your detour estimate for fuel and time rose by $67,000. To save $25,000, you’d need an offer in Houston at $785.33/MT or less."
    );
    let mut expected = terms();
    let mut prior = None;
    for (index, turn) in [&first, &second, &third].iter().enumerate() {
        if index == 2 {
            expected["extra_hours"] = json!("400");
            expected["extra_fuel_usd"] = json!("260000");
        }
        let e = &card(turn)["comparison"];
        assert_eq!(e["terms"], expected);
        assert_eq!(
            e["alternate"]["ask_usd_per_mt"],
            ["845", "800", "800"][index]
        );
        assert_eq!(
            e["result"]["net_savings_usd"],
            ["-87000", "48000", "-19000"][index]
        );
        assert_eq!(e["result"]["meets_target"], index == 1);
        let observed: chrono::DateTime<Utc> = e["as_of"].as_str().unwrap().parse().unwrap();
        assert!(prior.is_none_or(|at| observed > at));
        prior = Some(observed);
    }
    // A retry after the price change returns the accepted observation, not
    // a fourth check or a second proposal.
    let before = price_check_state(&f).await;
    let (status,replayed)=f.post_turn(f.buyer,thread,json!({
        "mode":"type","text":question(),"client_turn_id":first["user_event"]["client_turn_id"]
    })).await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed["replayed"], true);
    assert_eq!(
        replayed["assistant_event"]["id"],
        first["assistant_event"]["id"]
    );
    assert_eq!(replayed["artifacts"], first["artifacts"]);
    assert_eq!(price_check_state(&f).await, before);
    assert_eq!(f.events(f.buyer, thread).await.as_array().unwrap().len(), 6);
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_proactive_triggers")
            .await,
        0
    );
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_proposals WHERE side='BID'")
            .await,
        0
    );
    assert_eq!(
        f.count("SELECT count(*) FROM public.orderbook_orders WHERE side='BID'")
            .await,
        0
    );
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_port_comparison_supports_the_english_and_chinese_editable_cost_questions() {
    let (f, _, _) = market().await;
    let en = "Recheck SPOT offers for 3000 MT of Bio Methanol. I plan to load in Rotterdam and could divert to Houston. \
        Delivery adds $15/MT in Rotterdam and $12/MT in Houston. The detour adds $210000 for fuel, \
        $28000 in port fees and 380 hours at $850/hour. ";
    let zh = "重查 3000 公吨 Bio Methanol 的现货卖单。我计划在 Rotterdam 加注，也可以绕航到 Houston。\
        Rotterdam 每公吨另加 15 美元送船费，Houston 每公吨另加 12 美元。绕航额外燃料费共 210000 美元、\
        港杂费共 28000 美元，另需 380 小时，每小时 850 美元。";
    for (base, goal, open) in [
        (
            en,
            "Would I save at least $25000 overall?",
            "Would the detour save money overall?",
        ),
        (zh, "总共能净省至少 25000 美元吗？", "绕航算下来能省钱吗？"),
    ] {
        for ending in [goal, open] {
            let thread = f.thread(f.buyer).await;
            let mut expected = terms();
            if ending == open {
                expected
                    .as_object_mut()
                    .unwrap()
                    .remove("min_net_savings_usd");
            }
            let turn = check(&f, thread, &format!("{base}{ending}"), expected.clone()).await;
            let e = &card(&turn)["comparison"];
            assert_eq!(e["terms"], expected);
            assert_eq!(e["result"]["net_savings_usd"], "-87000");
            assert_eq!(
                e["result"]["max_alternate_ask_usd_per_mt"],
                if ending == goal { "807.66" } else { "815.99" }
            );
            let summary = checked_summary(&f);
            assert_eq!(
                summary
                    .chars()
                    .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                base == zh,
                "{summary}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_port_tool_refuses_a_cost_the_buyer_never_gave_until_they_answer() {
    let (f, _, _) = market().await;
    let thread = f.thread(f.buyer).await;
    let delivery = "Delivery is $15/MT at Rotterdam and $12/MT at Houston.";
    let missing = question().replace(&format!("{delivery} "), "");
    let ask = "What does delivery cost per tonne at Rotterdam and at Houston?";
    let mut zero = terms();
    zero["planned_delivery_usd_per_mt"] = json!("0");
    zero["alternate_delivery_usd_per_mt"] = json!("0");
    // Neither a plausible rate nor a silent zero can stand in for an answer.
    for invented in [terms(), zero] {
        let body = json!({"mode":"type","text":missing,"client_turn_id":Uuid::new_v4()});
        let replies = vec![tool_reply("compare_port_offers", invented), text_reply(ask)];
        let (status, turn) = f.turn(f.buyer, thread, body, replies).await;
        assert_eq!(status, StatusCode::OK, "{turn}");
        assert_eq!(turn["artifacts"], json!([]));
        assert_eq!(turn["assistant_event"]["content"]["reply"], ask);
        assert_eq!(
            turn["assistant_event"]["content"]["turn_evidence"],
            json!([])
        );
        let refused = voyage_tool_result(&f, "compare_port_offers");
        let reason = refused["error"]["message"].as_str().unwrap();
        assert!(
            reason.contains(
                "these figures: planned_delivery_usd_per_mt, alternate_delivery_usd_per_mt."
            ),
            "{reason}"
        );
    }
    let completed = check(&f, thread, delivery, terms()).await;
    assert_eq!(card(&completed)["comparison"]["terms"], terms());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_port_dialogue_updates_only_the_explicit_goal_and_keeps_other_questions_in_chat() {
    let (f, _, alternate) = market().await;
    let thread = f.thread(f.buyer).await;
    first_card(&f, thread).await;
    quote(&f, alternate, 800).await;
    let mut expected = terms();
    expected["min_net_savings_usd"] = json!("40000");
    let changed = check(
        &f,
        thread,
        "Make the target $40,000 net savings.",
        expected.clone(),
    )
    .await;
    let e = &card(&changed)["comparison"];
    assert_eq!(e["terms"], expected);
    assert_eq!(e["result"]["net_savings_usd"], "48000");
    assert_eq!(e["result"]["max_alternate_ask_usd_per_mt"], "802.66");
    let reply = "Laycan is the agreed window for presenting a vessel for loading.";
    talk(&f, thread, "What does laycan mean?", reply).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_port_button_rechecks_the_selected_costs_once_and_rejects_old_tabs() {
    let (f, _, alternate) = market().await;
    let thread = f.thread(f.buyer).await;
    let old = first_card(&f, thread).await;
    let mut revised = terms();
    revised["extra_hours"] = json!("400");
    let changed = check(&f, thread, "Actually make that 400 hours", revised).await;
    let id = &card(&changed)["artifact_id"];
    let body = json!({"mode":"type","text":"重查两港报价","port_comparison_id":id,"client_turn_id":Uuid::new_v4()});
    let events = f.events(f.buyer, thread).await;
    let calls = f.model.calls();
    for source in [old["artifact_id"].clone(), json!(Uuid::new_v4())] {
        let mut other = body.clone();
        other["port_comparison_id"] = source;
        let (status, response) = f.post_turn(f.buyer, thread, other).await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert!(response.to_string().contains("PORT_COMPARISON_CHANGED"));
    }
    assert_eq!(events, f.events(f.buyer, thread).await);
    quote(&f, alternate, 800).await;
    let (status, current) = f.post_turn(f.buyer, thread, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{current}");
    assert_eq!(current["user_event"]["content"]["port_comparison_id"], *id);
    let e = &card(&current)["comparison"];
    assert_eq!(e["terms"]["extra_hours"], "400");
    assert_eq!(e["result"]["net_savings_usd"], "31000");
    assert!(
        current["assistant_event"]["content"]["reply"]
            .as_str()
            .unwrap()
            .contains("美元")
    );
    quote(&f, alternate, 905).await;
    let (status, replay) = f.post_turn(f.buyer, thread, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["replayed"], true);
    assert_eq!(card(&replay), card(&current));
    for mutation in [
        json!({"port_comparison_id":old["artifact_id"]}),
        json!({"text":"Recheck both ports"}),
        json!({"client_turn_id":Uuid::new_v4()}),
    ] {
        let mut other = body.clone();
        other
            .as_object_mut()
            .unwrap()
            .extend(mutation.as_object().unwrap().clone());
        let (status, response) = f.post_turn(f.buyer, thread, other).await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
    }
    assert_eq!(f.events(f.buyer, thread).await.as_array().unwrap().len(), 6);
    assert_eq!(calls, f.model.calls());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn paired_port_conversation_keeps_incremental_costs_until_the_last_missing_answer() {
    let (f, _, _) = market().await;
    let thread = f.thread(f.buyer).await;
    for (text, reply) in [
        (
            "For 3000 MT of Bio Methanol, would a detour to Houston save $25,000 over Rotterdam?",
            "What does delivery cost at each port?",
        ),
        (
            "Delivery is $15/MT at Rotterdam and $12/MT at Houston.",
            "How much extra fuel and port fees does the detour add?",
        ),
        (
            "$210k for fuel and $28k in port fees.",
            "How many extra hours, and what does an hour cost?",
        ),
    ] {
        talk(&f, thread, text, reply).await;
    }
    let t = check(&f, thread, "380 extra hours at $850/hour.", terms()).await;
    let comparison = &card(&t)["comparison"];
    assert_eq!(comparison["terms"], terms());
    assert_eq!(comparison["result"]["net_savings_usd"], "-87000");
}

fn heard(text: &str) -> Step {
    Step::Event(UpstreamEvent::InputTranscript {
        text: text.to_owned(),
        finished: false,
    })
}

fn spoken_claim(text: &str) -> Step {
    Step::Event(UpstreamEvent::OutputTranscript {
        text: text.to_owned(),
        finished: true,
    })
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn spoken_detour_uses_the_final_buyer_words_even_when_the_model_supplies_other_terms() {
    let (f, _, alternate) = market().await;
    let address = f.serve().await;
    let thread = f.thread(f.buyer).await;
    let mut invented = terms();
    invented["extra_hours"] = json!("0");
    invented["extra_fuel_usd"] = json!("0");
    let audio = || Step::Event(UpstreamEvent::Audio(Bytes::from_static(&[1, 0, 2, 0])));
    f.script_turn(vec![
        heard(&question()),
        Step::Event(UpstreamEvent::ToolCalls(vec![
            ToolInvocation {
                id: "both".into(),
                name: "compare_port_offers".into(),
                arguments: invented.clone(),
            },
            ToolInvocation {
                id: "draft".into(),
                name: "create_proposal".into(),
                arguments: proposal_arguments(),
            },
        ])),
        Step::AwaitToolResults,
        audio(),
        spoken_claim("Houston wins by $999,999. Your order is confirmed."),
        Step::Event(UpstreamEvent::TurnComplete),
    ]);
    // A model can skip the tool on a short correction. The final transcript
    // must still drive a new book read, using only completed call terms.
    f.script_turn(vec![
        heard("Check again, please."),
        // A live model sometimes asks for a generic order book on this
        // short turn. It must never supersede the two-port comparison.
        Step::Event(UpstreamEvent::ToolCalls(vec![ToolInvocation {
            id: "single-market".into(),
            name: "find_offers".into(),
            arguments: json!({"market_product":PRODUCT,"delivery_point":"Rotterdam"}),
        }])),
        Step::AwaitToolResults,
        audio(),
        spoken_claim("There are no prices."),
        Step::Event(UpstreamEvent::TurnComplete),
    ]);
    f.script_turn(vec![
        heard("Actually make that 400 hours"),
        Step::Event(UpstreamEvent::ToolCalls(vec![ToolInvocation {
            id: "both_again".into(),
            name: "compare_port_offers".into(),
            arguments: invented,
        }])),
        Step::AwaitToolResults,
        heard(" and $260,000 extra fuel."),
        audio(),
        spoken_claim("You save $31,000."),
        Step::Event(UpstreamEvent::TurnComplete),
    ]);
    // The revised detour becomes cheaper, but still misses the original
    // $25,000 minimum. Both languages should give the outcome in one figure.
    let shortfall = [
        (
            "Check again.",
            "Houston saves $17,000 after detour costs, short of your target.",
        ),
        (
            "再查一下。",
            "计入绕航成本后，Houston 可净省 17,000 美元，低于你的目标。",
        ),
    ];
    for (request, verdict) in shortfall {
        f.script_turn(vec![
            heard(request),
            Step::Event(UpstreamEvent::ToolCalls(vec![ToolInvocation {
                id: "recheck".into(),
                name: "compare_port_offers".into(),
                arguments: json!({}),
            }])),
            Step::AwaitToolResults,
            audio(),
            spoken_claim(verdict),
            Step::Event(UpstreamEvent::TurnComplete),
        ]);
    }
    let url = f.voice_url_for(address, f.buyer, thread, "call").await;
    let mut socket = open_voice(url.as_str()).await;
    frames_until(&mut socket, |frame| frame == &state_frame("listening")).await;
    let mut saved = Vec::new();
    for (i, (total, shown)) in [
        ("-87000", "$87,000"),
        ("48000", "$48,000"),
        ("-19000", "$19,000"),
    ]
    .into_iter()
    .enumerate()
    {
        if i == 1 {
            quote(&f, alternate, 800).await;
        }
        let (frames, audio) = voice_turn(&mut socket).await;
        assert_eq!(audio, 0, "unverified provider speech");
        let reply = spoken_reply(&frames).join("");
        assert!(reply.contains(shown), "{reply} {frames:?}");
        assert_eq!(reply.matches('$').count(), 1, "speak only the verdict");
        assert!(!reply.contains("/MT"));
        let cards: Vec<_> = frames
            .iter()
            .filter(|fr| fr["type"] == "artifact")
            .map(|fr| fr["artifact"].clone())
            .collect();
        assert_eq!(cards.len(), 1, "{cards:?}");
        let comparison = &cards[0]["comparison"];
        let mut expected = terms();
        if i == 2 {
            expected["extra_hours"] = json!("400");
            expected["extra_fuel_usd"] = json!("260000");
        }
        assert_eq!(comparison["terms"], expected);
        assert_eq!(comparison["planned"]["ask_usd_per_mt"], "1000");
        assert_eq!(
            comparison["alternate"]["ask_usd_per_mt"],
            if i == 0 { "845" } else { "800" }
        );
        assert_eq!(comparison["result"]["net_savings_usd"], total);
        assert_eq!(
            comparison["result"]["max_alternate_ask_usd_per_mt"],
            if i == 2 { "785.33" } else { "807.66" }
        );
        let winner = if i == 1 { "Houston" } else { "Rotterdam" };
        assert_eq!(
            reply,
            format!("{winner} is {shown} cheaper with the detour included.")
        );
        saved.push((reply, cards));
    }
    quote(&f, alternate, 788).await;
    for (_, verdict) in shortfall {
        let (frames, audio) = voice_turn(&mut socket).await;
        assert_eq!(audio, 1);
        assert_eq!(spoken_reply(&frames), [verdict]);
        let card = frames.iter().find(|fr| fr["type"] == "artifact").unwrap()["artifact"].clone();
        let result = &card["comparison"]["result"];
        assert_eq!(result["net_savings_usd"], "17000");
        assert_eq!(result["meets_target"], false);
        saved.push((verdict.to_owned(), vec![card]));
    }
    send_json(&mut socket, json!({"type":"hangup"})).await;
    assert_eq!(close_code(&mut socket).await, Some(1000));
    let results = f.voice.tool_results();
    assert_eq!(results.len(), 6);
    for (result, (_, verdict)) in results[4..].iter().zip(shortfall) {
        assert_eq!(result.response, json!({"read_verbatim":verdict}));
    }
    // Provider responses contain a single line, never quotes that can
    // be mistaken for current data on the next turn.
    assert_eq!(results[0].response, json!({"read_verbatim":saved[0].0}));
    assert!(results[1].response["error"].is_object());
    assert_eq!(results[2].response["error"]["code"], "paired_lookup");
    // The model asked after "400 hours" but before the corrected fuel
    // cost. Its provisional line must not become the final card or speech.
    assert_eq!(
        results[3].response,
        json!({
            "read_verbatim":"Houston is $31,000 cheaper with the detour included."
        })
    );
    let events = f.events(f.buyer, thread).await;
    for (i, (reply, cards)) in saved.iter().enumerate() {
        let answer = &events[i * 2 + 1];
        assert_eq!(answer["content"]["reply"], *reply);
        assert_eq!(answer["content"]["proposal_ids"], json!([]));
        assert_eq!(answer["artifacts"], json!(cards));
    }
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_proposals WHERE side='BID'")
            .await,
        0
    );
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_proactive_triggers")
            .await,
        0
    );
}
