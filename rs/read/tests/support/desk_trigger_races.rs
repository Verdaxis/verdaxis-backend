//! Force changes during the exact waits an alert can encounter. These use a
//! disposable booking, synthetic book and recording push provider only.
use super::desk_physical_booking::{physical, request, schedule};
use super::desk_port_comparison::{first_card, market, quote};
use super::*;
use crate::desk_push_postgres::{install_recording_push, subscription_body};

/// Observe the wait on this exact test lock; unrelated workers do not count.
pub(super) async fn blocked_on(holder: &mut PgConnection, relation: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='relation'
                    AND relation=$1::text::regclass AND NOT granted
                    AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .bind(relation)
            .fetch_one(&mut *holder)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the chosen alert statement must block");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_changed_but_still_qualifying_pair_rolls_back_the_held_claim_and_prices_again() {
    let (f, _, alt) = market().await;
    let card = first_card(&f, f.thread(f.buyer).await).await;
    let id = card["artifact_id"].as_str().unwrap();
    let path = format!("{DESK}/triggers/from-comparison/{id}");
    let deadline = (Utc::now() + chrono::Duration::hours(8))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let (status, body) = f
        .send(
            Method::POST,
            &path,
            Some(f.buyer),
            Some(json!({"expires_at":deadline})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["trigger"]["watch_status"], "active");
    quote(&f, alt, 800).await;
    // SELECTs can still proceed. Hold the audit append after the eligibility
    // read and feed INSERT, then improve the offer while both are uncommitted.
    let mut admin = admin_connection().await;
    let mut holder = admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE public.desk_audit_events IN SHARE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let amend = async {
        blocked_on(&mut holder, "public.desk_audit_events").await;
        quote(&f, alt, 790).await;
        holder.commit().await.unwrap();
    };
    tokio::join!(reactor::market_pass(&f.state, Utc::now()), amend);
    let audits = "SELECT count(*) FROM public.desk_audit_events WHERE kind='proactive_card_sent'
        AND payload->>'trigger_kind'='port_savings'";
    assert!(feed(&f, f.buyer).await.is_empty());
    assert_eq!(f.count(audits).await, 0);
    assert_eq!(
        f.count(
            "SELECT count(*) FROM public.desk_proactive_triggers WHERE kind='port_savings'
              AND enabled AND last_fired_at IS NULL"
        )
        .await,
        1
    );

    // The rejected $48k observation spent neither the alert nor its wake.
    reactor::market_pass(&f.state, Utc::now()).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    let events = feed(&f, f.buyer).await;
    assert_eq!(events.len(), 1);
    let notice = &events[0]["artifacts"][0]["port_savings"];
    assert_eq!(notice["trigger_id"], id);
    assert_eq!(notice["comparison"]["alternate"]["ask_usd_per_mt"], "790");
    assert_eq!(notice["comparison"]["result"]["net_savings_usd"], "78000");
    assert_eq!(f.count(audits).await, 1);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn pausing_a_voyage_during_the_second_devices_book_read_suppresses_its_push() {
    let (mut f, planned, _) = market().await;
    let sender = install_recording_push(&mut f.state);
    let (watch, id) = arm_physical(&mut f).await;
    for endpoint in [
        "https://push.example.test/send/tablet",
        "https://push.example.test/send/phone",
    ] {
        let (status, body) = f
            .send(
                Method::POST,
                &format!("{DESK}/push/subscriptions"),
                Some(f.buyer),
                Some(subscription_body(endpoint)),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let gate = sender.hold_next_response();
    quote(&f, planned, 945).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    let sent = sender.wait_for(1).await;
    let events = feed(&f, f.buyer).await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]["artifacts"][0]["physical_offer_alert"]["trigger_id"],
        id
    );
    assert_eq!(
        sent[0].2["url"],
        format!("/m/desk?event={}", events[0]["id"].as_str().unwrap())
    );
    assert_eq!(sent[0].2["body"], "Review the latest update.");
    assert_eq!(sent[0].2["body_zh"], "请查看最新消息。");

    // The second registration was live when its market read began. Pause
    // after that first authorization, without changing the qualifying price.
    let mut admin = admin_connection().await;
    let mut holder = admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE public.orderbook_orders IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    gate.notify_one();
    blocked_on(&mut holder, "public.orderbook_orders").await;
    let path = format!(
        "{DESK}/watches/{}/pause",
        watch["watch_id"].as_str().unwrap()
    );
    let command = json!({"command_id":Uuid::new_v4(),"expected_revision":watch["revision"]});
    let (status, paused) = tokio::time::timeout(
        Duration::from_secs(5),
        f.send(Method::POST, &path, Some(f.buyer), Some(command)),
    )
    .await
    .expect("the pending read cannot block the buyer's pause");
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["status"], "paused");
    holder.commit().await.unwrap();
    f.assert_chain_valid().await;
    drop(f);
    assert_eq!(sender.drained().await.len(), 1);
}

async fn arm_physical(f: &mut Fixture) -> (Value, String) {
    Arc::make_mut(&mut f.state.config)
        .phase2
        .desk
        .physical_offer_alerts_enabled = true;
    physical(f, true);
    let mut input = request(schedule());
    input["command_id"] = json!(Uuid::new_v4());
    input["delivery_window"] = json!("SPOT");
    let (status, watch) = f
        .send(
            Method::POST,
            &format!("{DESK}/watches"),
            Some(f.buyer),
            Some(input),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{watch}");
    let target = json!({"watch_id":watch["watch_id"],"comparator":"lte","target_usd_per_mt":"950"});
    let (status, answer) = f
        .turn(
            f.buyer,
            f.thread(f.buyer).await,
            json!({"mode":"type","client_turn_id":Uuid::new_v4(),
               "text":"Alert me once if one offer covers 500 MT for Aurora at $950 or less."}),
            vec![
                tool_reply("find_voyages", json!({"vessel":"Aurora"})),
                tool_reply("draft_offer_alert", target),
                text_reply("Please check the terms on the card."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let draft = &answer["artifacts"][0];
    assert_eq!(draft["artifact_type"], "physical_offer_draft");
    assert_eq!(draft["terms"]["watch_id"], watch["watch_id"]);
    let id = draft["artifact_id"].as_str().unwrap();
    let (status, body) = f
        .send(
            Method::POST,
            &format!("{DESK}/triggers/from-physical-offer/{id}"),
            Some(f.buyer),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["trigger"]["watch_status"], "active");

    (watch, id.to_owned())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn an_offer_just_outside_a_full_page_gets_the_last_wake_without_moving_the_cursor() {
    let (mut f, planned, _) = market().await;
    let (_, id) = arm_physical(&mut f).await;
    buyer_control(&f, json!({"max_daily_proactive_wakes":1})).await;
    let one_shot: Uuid = id.parse().unwrap();
    let ordinary = Uuid::new_v4();
    let threshold = |price: &str| json!({"market_product":PRODUCT,"delivery_point":POINT,"threshold_usd_per_mt":price});
    // Ten other buyers add 181 nonmatching rules. All buyers stay within
    // the 20-rule limit. The last recurring rule qualifies for this buyer
    // at row 200. The physical offer follows immediately at row 201.
    sqlx::query(
        "WITH buyers AS (
            INSERT INTO public.users(id,email,password_hash,role,status,email_verified,organization_id,kyc_status)
            SELECT gen_random_uuid(),gen_random_uuid()::text||'@example.test','test-hash',
                   'BUYER','APPROVED',true,$1,'PENDING' FROM generate_series(1,10)
            RETURNING id
         ), filler AS (
            SELECT id FROM buyers CROSS JOIN generate_series(1,19) LIMIT 181
         ), page AS (
            SELECT id,false AS matches FROM filler
            UNION ALL SELECT $2::uuid,n=19 FROM generate_series(1,19) n
         )
         INSERT INTO public.desk_proactive_triggers(id,user_id,organization_id,kind,config,created_at)
         SELECT CASE WHEN matches THEN $3 ELSE gen_random_uuid() END,page.id,$1,'price_below',
                CASE WHEN matches THEN $4::jsonb ELSE $5::jsonb END,
                t.created_at-CASE WHEN matches THEN interval '1 minute' ELSE interval '2 minutes' END
           FROM page CROSS JOIN public.desk_proactive_triggers t WHERE t.id=$6"
    )
    .bind(f.buyer_organization).bind(f.buyer).bind(ordinary).bind(threshold("910"))
    .bind(threshold("1")).bind(one_shot).execute(&f.admin).await.unwrap();
    // An older unspent but expired alert belongs neither to the live list
    // nor the page, and cannot displace the offer in the bounded precheck.
    sqlx::query(
        "INSERT INTO public.desk_proactive_triggers(id,user_id,organization_id,kind,config,created_at,expires_at)
         SELECT gen_random_uuid(),user_id,organization_id,kind,config,now()-interval '3 hours',now()-interval '1 second'
           FROM public.desk_proactive_triggers WHERE id=$1"
    ).bind(one_shot).execute(&f.admin).await.unwrap();
    let state = format!("{DESK}/triggers?physical_offer_id={id}");
    let read = || f.send(Method::GET, &state, Some(f.buyer), None);
    let (status, live) = read().await;
    assert_eq!(status, StatusCode::OK, "{live}");
    assert_eq!(live["decision"]["watch_status"], "active");
    assert_eq!(live["triggers"].as_array().unwrap().len(), 20);
    let (status, rejected) = f
        .send(
            Method::POST,
            &format!("{DESK}/triggers"),
            Some(f.buyer),
            Some(json!({
                "kind":"price_below","config":threshold("910")
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{rejected}");
    assert_eq!(rejected["detail"]["code"], "TRIGGER_LIMIT");

    quote(&f, planned, 945).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    let events = feed(&f, f.buyer).await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]["artifacts"][0]["physical_offer_alert"]["trigger_id"],
        id
    );
    assert_eq!(
        f.state
            .desk_scans
            .position(ScanLane::MarketTriggers)
            .unwrap()
            .id,
        ordinary
    );
    let (_, spent) = read().await;
    assert_eq!(spent["decision"]["watch_status"], "fired");
    assert_eq!(spent["triggers"].as_array().unwrap().len(), 19);

    // A stale settings tab can still cancel queued device notifications,
    // without erasing the outcome or making the draft reusable.
    let (status, removed) = f
        .send(
            Method::DELETE,
            &format!("{DESK}/triggers/{id}"),
            Some(f.buyer),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(removed["deleted"]["watch_status"], "fired");
    assert_eq!(read().await.1, spent);
    let (_, other) = f.send(Method::GET, &state, Some(f.other_buyer), None).await;
    assert!(other.get("decision").is_none());
    let (status, closed) = f
        .send(
            Method::POST,
            &format!("{DESK}/triggers/from-physical-offer/{id}"),
            Some(f.buyer),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{closed}");
    assert_eq!(closed["detail"]["code"], "TRIGGER_REMOVED");
    // Once another wake is available, the original recurring rule can fire.
    buyer_control(&f, json!({"max_daily_proactive_wakes":2})).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert_eq!(feed(&f, f.buyer).await.len(), 2);
    assert_eq!(f.count("SELECT count(*) FROM public.desk_proactive_triggers WHERE kind='price_below' AND last_fired_at IS NOT NULL").await,1);
    f.assert_chain_valid().await;
}
