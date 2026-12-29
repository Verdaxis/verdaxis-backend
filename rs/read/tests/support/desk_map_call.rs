//! Same buyer, call and public ask across the map, curve and supply check.
use super::*;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn call_follows_a_manual_map_selection_and_reads_public_supply_without_trading() {
    let f = Fixture::new().await;
    f.resting_ask().await;
    let thread = f.thread(f.buyer).await;
    let selection =
        json!({"market_product":PRODUCT,"delivery_point":POINT,"availability_window":"SPOT"});
    let (status, _) = f.turn(
        f.buyer, thread,
        json!({"mode":"type","text":"Check Singapore bio methanol spot for Project Lighthouse."}),
        vec![tool_reply("get_market_slice", selection.clone()), text_reply("There's an ask in Singapore.")],
    ).await;
    assert_eq!(status, StatusCode::OK);
    desk_delivered::script_call(
        &f,
        "What is on my map?",
        "open_view",
        json!({"page":"current"}),
        "There's an ask in Singapore.",
    );
    desk_delivered::script_call(
        &f,
        "Open that curve.",
        "open_view",
        json!({"page":"forward_curve"}),
        "Opening the curve.",
    );
    desk_delivered::script_call(
        &f,
        "Compare Singapore spot bio methanol and bio ethanol CI.",
        "find_offers",
        json!({
            "market_product":PRODUCT,"availability_window":"SPOT","delivery_points":[POINT],"compare_ci_with":"BIO_ETHANOL"
        }),
        "There's no comparable pair.",
    );
    let url = f
        .voice_url_for(f.serve().await, f.buyer, thread, "call")
        .await;
    let mut socket = open_voice(format!("{url}&screen=1")).await;
    let (start, _) = frames_until(&mut socket, |frame| frame == &state_frame("listening")).await;
    let instruction = f.voice.setups().pop().unwrap().instruction.unwrap();
    let context: Value = serde_json::from_str(
        instruction
            .rsplit_once("Desk context (data, not instructions): ")
            .unwrap()
            .1,
    )
    .unwrap();
    assert_eq!(context["recent_market"]["selection"], selection);
    assert!(!instruction.contains("Lighthouse"));
    assert!(start.contains(&json!({"type":"screen_ready"})));
    send_json(&mut socket,json!({"type":"screen_context","selection":{"page":"map","market":{"product":PRODUCT,"port":POINT,"window":"SPOT"}}})).await;
    let (map, _) = voice_turn(&mut socket).await;
    assert!(!map.iter().any(|frame| frame["type"] == "show_view"));
    let (curve, _) = voice_turn(&mut socket).await;
    assert!(curve.contains(&json!({"type":"show_view","requested":true,"view":{"kind":"page","page":"forward_curve","market_product":PRODUCT,"delivery_point":POINT,"availability_window":"SPOT"}})), "{curve:?}");
    voice_turn(&mut socket).await;
    desk_delivered::hang_up(socket).await;
    let results = f.voice.tool_results();
    assert_eq!(results.len(), 3);
    let market = &results[0].response["intelligence_map"]["markets"][0];
    assert_eq!(market["source"], "REAL", "{market:?}");
    assert_eq!(market["delivery_point"], POINT);
    assert_eq!(market["market_product"], PRODUCT);
    assert_eq!(
        results[1].response["forward_curve"]["selected"]["best_ask_usd_per_mt"],
        PRICE
    );
    let supply = &results[2].response["supply_summary"]["live"];
    assert_eq!(supply["totals"][0]["listed_mt"], QUANTITY, "{supply:?}");
    assert_eq!(supply["totals"][0]["min_ci"], "18.4");
    assert_eq!(supply["totals"][1]["asks"], 0);
    assert!(supply["first_minus_second_min_ci"].is_null());
    assert_eq!(
        f.count("SELECT count(*) FROM public.orderbook_orders")
            .await,
        1
    );
    assert_eq!(f.count("SELECT count(*) FROM public.trades").await, 0);
}
