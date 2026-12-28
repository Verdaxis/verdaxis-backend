use super::*;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn recap_quotes_only_a_real_full_size_physical_level_in_the_right_market() {
    let f = Fixture::with_watches(true).await;
    let mut terms = voyage_arguments();
    terms["product"] = json!(PRODUCT);
    terms["delivery_window"] = json!("SPOT");
    terms["quantity_mt"] = json!(QUANTITY);
    terms["target_usd_per_mt"] = json!("-0.000001");
    let w = save_voyage(&f, terms.clone(), &json!(Uuid::new_v4())).await;
    let recap = async |watch: &Value| {
        let url = format!(
            "{DESK}/watches/{}/recap",
            watch["watch_id"].as_str().unwrap()
        );
        let (status, result) = f.send(Method::GET, &url, Some(f.buyer), None).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result
    };
    assert!(recap(&w).await.get("physical_book").is_none());
    f.resting_ask().await;
    let page = recap(&w).await;
    assert!(page["last_check"].is_null());
    let book = &page["physical_book"];
    assert_eq!(book["market_product"], PRODUCT, "{page}");
    assert_eq!(book["availability_window"], "SPOT");
    assert_eq!(book["ask_usd_per_mt"], PRICE);
    assert_eq!(book["available_mt"], QUANTITY);
    assert_eq!(book["bid_before_charges_usd_per_mt"], "905.250001");
    assert!(book.get("target_met").is_none());
    assert!(book.get("exit_bid_usd_per_mt").is_none());
    terms["quantity_mt"] = json!("250.500001");
    let bigger = save_voyage(&f, terms.clone(), &json!(Uuid::new_v4())).await;
    assert!(recap(&bigger).await.get("physical_book").is_none());
    terms["quantity_mt"] = json!(QUANTITY);
    terms["delivery_window"] = json!("11–12 January");
    let berth = save_voyage(&f, terms, &json!(Uuid::new_v4())).await;
    assert!(recap(&berth).await.get("physical_book").is_none());
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn pausing_during_a_book_lookup_withholds_the_entire_private_recap() {
    let f = Fixture::with_watches(true).await;
    let mut terms = voyage_arguments();
    terms["product"] = json!(PRODUCT);
    terms["delivery_window"] = json!("SPOT");
    terms["quantity_mt"] = json!(QUANTITY);
    let w = save_voyage(&f, terms, &json!(Uuid::new_v4())).await;
    f.resting_ask().await;
    let path = format!("{DESK}/watches/{}", w["watch_id"].as_str().unwrap());
    let url = format!("{path}/recap");

    // Pause on another device after the first access check. Hold the book
    // until the pause commits, so the test does not depend on a timed sleep.
    let mut holder = f.admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE public.orderbook_orders IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let mut monitor = admin_connection().await;
    let pause = async {
        wait_for_lock_waiters(&mut monitor, 1).await;
        let command = json!({"command_id":Uuid::new_v4(),"expected_revision":w["revision"]});
        let (status, body) = f
            .send(
                Method::POST,
                &format!("{path}/pause"),
                Some(f.buyer),
                Some(command),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        holder.commit().await.unwrap();
    };
    let ((status, body), ()) = tokio::join!(f.send(Method::GET, &url, Some(f.buyer), None), pause);
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    for field in ["physical_book", "last_check", "target_usd_per_mt"] {
        assert!(body.get(field).is_none(), "{body}");
    }
}
