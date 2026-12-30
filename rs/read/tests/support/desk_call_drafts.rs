//! A call prepares the same drafts as a typed chat. The caller approves each
//! one on screen, never by voice.
use super::desk_delivered::{begin_call, hang_up, script_call};
use super::*;

/// One call turn that runs `tool`. Returns the one card that it stored.
async fn call_card(f: &Fixture, heard: &str, tool: &str, arguments: Value) -> Value {
    let said = "Please check the terms on the card.";
    let thread = f.thread(f.buyer).await;
    script_call(f, heard, tool, arguments, said);
    let mut socket = begin_call(f, f.buyer, thread).await;
    let (frames, _) = voice_turn(&mut socket).await;
    hang_up(socket).await;
    assert_eq!(spoken_reply(&frames), [said], "{frames:?}");
    let shown: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["type"] == "artifact")
        .map(|frame| &frame["artifact"])
        .collect();
    let events = f.events(f.buyer, thread).await;
    assert_eq!(events[1]["mode"], "call");
    assert_eq!(events[1]["artifacts"], json!(shown));
    let [card] = shown.as_slice() else {
        panic!("one card: {frames:?}");
    };
    (*card).clone()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_call_drafts_an_alert_that_only_a_tap_turns_on() {
    let f = Fixture::new().await;
    let card = call_card(
        &f,
        "Alert me when Singapore biomethanol offers reach 910 dollars or less.",
        "draft_alert",
        json!({"kind":"price_below","config":{"market_product":PRODUCT,"delivery_point":POINT,
            "threshold_usd_per_mt":"910"}}),
    )
    .await;
    assert_eq!(card["artifact_type"], "alert_draft");
    let saved = "SELECT count(*) FROM public.desk_proactive_triggers";
    assert_eq!(f.count(saved).await, 0);
    let path = format!(
        "{DESK}/triggers/from-chat/{}",
        card["artifact_id"].as_str().unwrap()
    );
    let (status, reply) = f
        .send(Method::POST, &path, Some(f.buyer), Some(json!({})))
        .await;
    assert!(status.is_success(), "{reply}");
    assert_eq!(f.count(saved).await, 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_call_drafts_a_pause_that_only_a_tap_applies() {
    let f = Fixture::new().await;
    let (status, created) = create_mandate(&f, f.buyer, mandate_body(Uuid::new_v4())).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let active = "SELECT count(*) FROM public.desk_mandates WHERE status = 'active'";
    let card = call_card(
        &f,
        "Pause my Singapore bio methanol mandate until I resume it myself.",
        "draft_mandate_pause",
        json!({"mandate_id": created["mandate"]["id"]}),
    )
    .await;
    assert_eq!(card["artifact_type"], "mandate_pause");
    assert_eq!(f.count(active).await, 1);
    let path = format!(
        "{DESK}/mandates/pause-from-chat/{}",
        card["artifact_id"].as_str().unwrap()
    );
    let (status, paused) = f
        .send(Method::POST, &path, Some(f.buyer), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["mandate"]["status"], "paused");
    assert_eq!(f.count(active).await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_call_prepares_a_ladder_and_places_no_order() {
    let f = Fixture::new().await;
    let orders = "SELECT count(*) FROM public.orders";
    let before = f.count(orders).await;
    let card = call_card(
        &f,
        "Yes, prepare that ladder for bio methanol.",
        "create_ladder_proposal",
        json!({"market_product": PRODUCT, "delivery_point": POINT, "windows": next_months(),
            "quantity_mt_per_step": QUANTITY, "start_price_usd": "900", "price_step_usd": "1.50"}),
    )
    .await;
    assert_eq!(card["artifact_type"], "ladder_proposal");
    let rows = card["rows"].as_array().unwrap();
    assert_eq!(rows.len(), next_months().len());
    assert!(rows.iter().all(|row| row["status"] == "pending"));
    let pending = f
        .count(
            "SELECT count(*) FROM public.desk_proposals p JOIN public.desk_turn_attempts a \
             ON a.id = p.attempt_id WHERE p.ladder_group_id IS NOT NULL \
             AND p.status = 'pending' AND p.event_id IS NOT NULL AND a.status = 'completed'",
        )
        .await;
    assert_eq!(usize::try_from(pending).unwrap(), rows.len());
    assert_eq!(f.count(orders).await, before);
}
