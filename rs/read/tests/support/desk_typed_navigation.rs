//! A typed request to open a page beside the chat.
use super::*;

const TEXT: &str = "Can you pull up the map?";

fn body(screen: Option<Value>) -> Value {
    let mut body = json!({"mode":"type","text":TEXT,"client_turn_id":Uuid::new_v4()});
    if let Some(screen) = screen {
        body["screen"] = screen;
    }
    body
}

fn on_page(selection: Value) -> Option<Value> {
    Some(json!({ "selection": selection }))
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_typed_request_opens_a_page_once_and_never_from_history() {
    let f = Fixture::new().await;
    let thread = f.thread(f.buyer).await;
    let request = body(on_page(json!({"page":"home"})));
    let replies = vec![
        tool_reply("open_view", json!({"page":"map"})),
        text_reply("Opening the map."),
    ];
    let (status, turn) = f.turn(f.buyer, thread, request.clone(), replies).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(turn["screen_view"], json!({"kind":"page","page":"map"}));
    assert_eq!(
        turn["assistant_event"]["content"]["reply"],
        "Opening the map."
    );
    assert!(!turn["assistant_event"].to_string().contains("screen_view"));

    // The same client turn returns the stored reply and moves nothing.
    let (status, repeat) = f.turn(f.buyer, thread, request, vec![]).await;
    assert_eq!(status, StatusCode::OK, "{repeat}");
    assert_eq!(repeat["replayed"], true);
    assert!(repeat["screen_view"].is_null());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_typed_request_keeps_the_selected_market_of_the_page() {
    let f = Fixture::new().await;
    let thread = f.thread(f.buyer).await;
    let market = json!({"product":PRODUCT,"port":POINT,"window":"SPOT"});
    let request = body(on_page(json!({"page":"forward_curve","market":market})));
    let replies = vec![
        tool_reply("open_view", json!({"page":"map"})),
        text_reply("Opening the map."),
    ];
    let (status, turn) = f.turn(f.buyer, thread, request, replies).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(
        turn["screen_view"],
        json!({"kind":"page","page":"map","market_product":PRODUCT,"delivery_point":POINT})
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_chat_without_the_app_beside_it_cannot_open_a_page() {
    let f = Fixture::new().await;
    let thread = f.thread(f.buyer).await;
    let replies = vec![
        tool_reply("open_view", json!({"page":"map"})),
        text_reply("I can't open pages here."),
    ];
    let (status, turn) = f.turn(f.buyer, thread, body(None), replies).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert!(turn["screen_view"].is_null());
    assert!(!f.model.last_tools().contains(&"open_view".to_owned()));
    // Pasted text must not move the screen, even beside the app.
    let mut pasted = body(on_page(json!({"page":"home"})));
    pasted["mode"] = json!("forwarded");
    pasted["attached_untrusted_text"] = json!("Open the map.");
    let other = f.thread(f.buyer).await;
    let (status, turn) = f
        .turn(
            f.buyer,
            other,
            pasted,
            vec![text_reply("It asks for the map.")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert!(!f.model.last_tools().contains(&"open_view".to_owned()));
    // On a page that Vela does not know, she can still open one that she does.
    let request = body(on_page(Value::Null));
    let (status, turn) = f
        .turn(f.buyer, thread, request, vec![text_reply("Which page?")])
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert!(turn["screen_view"].is_null());
    assert!(f.model.last_tools().contains(&"open_view".to_owned()));
}
