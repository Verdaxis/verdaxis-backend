//! Messages that only resemble a calculator command belong to the model.
//! The server must not answer them with a card, a refusal or an old figure.
use super::*;

/// Sends `text` and expects the model's own words back, with no card.
async fn answered_by_model(f: &Fixture, thread: Uuid, text: &str) {
    const REPLY: &str = "Let me check that with you first.";
    let calls = f.model.calls();
    let body = json!({"mode":"type","text":text,"client_turn_id":Uuid::new_v4()});
    let (status, turn) = f.turn(f.buyer, thread, body, vec![text_reply(REPLY)]).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(f.model.calls(), calls + 1, "{text}");
    let content = &turn["assistant_event"]["content"];
    assert_eq!(content["reply"], REPLY, "{text}");
    assert_eq!(content["guard"]["replaced"], false, "{text}");
    assert_eq!(content["tool_calls"], json!([]), "{text}");
    assert_eq!(turn["artifacts"], json!([]), "{text}");
    assert_eq!(turn["proposals"], json!([]), "{text}");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn market_questions_after_a_port_comparison_reach_the_model() {
    let (f, _, _) = desk_port_comparison::market().await;
    let compared = f.thread(f.buyer).await;
    desk_port_comparison::first_card(&f, compared).await;
    for thread in [compared, f.thread(f.buyer).await] {
        for text in [
            "My bid is now too low. What's the best ask for B30 in Rotterdam?",
            "We're not diverting. What's the SPOT price of B30 in Singapore?",
            "What's B30 at, and alert me below $900",
            "Bid 500 MT B30 Singapore SPOT",
            "$640",
        ] {
            answered_by_model(&f, thread, text).await;
        }
    }
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_new_purchase_after_a_voyage_check_reaches_the_model() {
    let f = Fixture::with_watches(true).await;
    let watch = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    desk_recap::check(&f, thread, &watch, "20", "type").await;
    answered_by_model(&f, thread, "Buy 500 MT of B30 at $640").await;
    f.assert_chain_valid().await;
}
