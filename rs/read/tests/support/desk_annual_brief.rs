//! A buyer's morning brief can compare private recorded deliveries with a
//! current calendar-window ask. A brief never drafts, reserves or trades.
use super::*;
use chrono::{DateTime, Timelike};

pub(super) async fn market() -> (Fixture, Uuid) {
    let mut f = Fixture::new().await;
    Arc::make_mut(&mut f.state.config)
        .phase2
        .desk
        .procurement_enabled = true;
    f.approve_kyc(f.buyer, f.buyer_organization).await;
    let spot = f.resting_ask().await.parse().unwrap();
    (f, spot)
}

pub(super) async fn opt_in(f: &Fixture, actor: Uuid, now: DateTime<Utc>) {
    let schedule = json!({
        "preferred_products":[PRODUCT],"preferred_hubs":[POINT],
        "brief_schedule":{"enabled":true,"hour_utc":now.hour(),"minute_utc":now.minute()}
    });
    let (status, response) = f
        .send(
            Method::PUT,
            "/api/desk/profile",
            Some(actor),
            Some(schedule),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let (status, response) = f
        .send(
            Method::POST,
            "/api/desk/triggers",
            Some(actor),
            Some(json!({"kind":"morning_brief","config":{}})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
}

// A separate order keeps the immutable spot slice intact. The remaining
// quantity differs deliberately from the original order quantity.
pub(super) async fn offer(f: &Fixture, spot: Uuid, owner: Uuid, year: i32) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO public.orderbook_orders (
            organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,
            side,product_id,delivery_point_id,quantity_mt,remaining_quantity_mt,price_per_mt_usd,
            certification_declared,certification_scheme,specification_standard,msds_available,
            carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,availability_window,
            status,created_at,updated_at,expires_at)
         SELECT u.organization_id,u.id,u.id,'SELF_SERVICE',g.provenance,'ASK',
            o.product_id,o.delivery_point_id,12000,10000.25,889.90,
            o.certification_declared,o.certification_scheme,o.specification_standard,o.msds_available,
            o.carbon_intensity_gco2_mj,o.carbon_intensity_method,o.feedstock,o.origin,$3,
            'PARTIALLY_FILLED',now()-interval '2 days',now()-interval '30 seconds',now()+interval '2 hours'
           FROM public.orderbook_orders o JOIN public.users u ON u.id=$2
           JOIN public.organizations g ON g.id=u.organization_id
          WHERE o.id=$1 RETURNING id",
    ).bind(spot).bind(owner).bind(format!("{year}-CAL")).fetch_one(&f.admin).await.unwrap()
}

// Each row is a formal snapshot, not a proposal, watch or market indication.
// Even the delivered trades have a larger original quantity than was recorded.
pub(super) async fn history(f: &Fixture, spot: Uuid, months_ago: &[i32], user: Uuid, status: &str) {
    let inserted = sqlx::query(
        "WITH dates AS (
             SELECT date_trunc('month',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
                    - make_interval(months => n) AS recorded
             FROM unnest($6::int[]) AS n
         )
         INSERT INTO public.trades
            (ask_order_id,buyer_id,seller_id,buyer_user_id,seller_user_id,initiator_org_id,initiated_by,
             quantity_mt,price_per_mt_usd,status,buyer_provenance,seller_provenance,
             product_id,product_name,fuel_type,fuel_grade,market_product,delivery_point_id,
             delivery_point_name,delivery_point_region,availability_window,created_at,confirmed_at,
             delivered_at,paid_at,final_quantity_mt,final_price_per_mt,final_total_usd)
         SELECT o.id,$2,$3,$4,$5,$2,'BUYER',1200,900,$7,'REAL','REAL',
             p.id,p.name,p.fuel_type,p.fuel_grade,'BIO_METHANOL',d.id,d.name,d.region,'SPOT',
             recorded-interval '2 days',recorded-interval '1 day',
             CASE WHEN $7<>'CONFIRMED' THEN recorded END,
             CASE WHEN $7='PAID' THEN recorded + interval '1 day' END,
             CASE WHEN $7<>'CONFIRMED' THEN 750.25 END,
             CASE WHEN $7<>'CONFIRMED' THEN 900 END,
             CASE WHEN $7<>'CONFIRMED' THEN 675225 END
           FROM public.orderbook_orders o JOIN public.products p ON p.id=o.product_id
           JOIN public.delivery_points d ON d.id=o.delivery_point_id
           CROSS JOIN dates WHERE o.id=$1",
    ).bind(spot).bind(f.buyer_organization).bind(f.supplier_organization)
        .bind(user).bind(f.supplier).bind(months_ago).bind(status)
        .execute(&f.admin).await.unwrap();
    assert_eq!(inserted.rows_affected(), months_ago.len() as u64);
}

async fn next(f: &Fixture, now: DateTime<Utc>) -> Value {
    // Simulate a later eligible brief without aging the independent quote.
    sqlx::query("UPDATE public.desk_proactive_triggers SET last_fired_at=NULL WHERE user_id=$1")
        .bind(f.buyer)
        .execute(&f.admin)
        .await
        .unwrap();
    let count = feed(f, f.buyer).await.len();
    reactor::scheduled_pass(&f.state, now).await;
    let events = feed(f, f.buyer).await;
    assert_eq!(events.len(), count + 1, "{events:?}");
    let card = &events[0]["artifacts"][0];
    assert_eq!(card["trigger_kind"], "morning_brief");
    assert!(card["morning_brief"].is_object());
    card.clone()
}

async fn demo_supplier(f: &Fixture) -> Uuid {
    let demo = Uuid::parse_str("4da7b285-34ee-5443-9406-f96b4ed1a251").unwrap();
    sqlx::query(
        "INSERT INTO public.organizations (id,name,type,verification_status,provenance,created_at)
        VALUES ($1,'Demo seller','FUEL_SUPPLIER','APPROVED','DEMO',now())",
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
    owner
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn annual_brief_compares_only_personal_recorded_tonnes_once_per_calendar_market() {
    let (f, spot) = market().await;
    let ask = offer(&f, spot, f.supplier, Utc::now().year() + 1).await;
    history(&f, spot, &[12, 5, 5], f.buyer, "DELIVERED").await;
    history(&f, spot, &[1], f.buyer, "PAID").await;
    history(&f, spot, &[0, 13], f.buyer, "DELIVERED").await;
    history(&f, spot, &[2, 3, 4], f.buyer, "CONFIRMED").await;
    history(&f, spot, &[2, 3], f.other_buyer, "DELIVERED").await;
    let now = Utc::now();
    opt_in(&f, f.buyer, now).await;
    opt_in(&f, f.other_buyer, now).await;
    let calls = f.model.calls();
    tokio::join!(
        reactor::scheduled_pass(&f.state, now),
        reactor::scheduled_pass(&f.state, now)
    );
    let items = feed(&f, f.buyer).await;
    assert_eq!(items.len(), 1, "{items:?}");
    let card = &items[0]["artifacts"][0];
    assert_eq!(
        card["morning_brief"],
        json!({
            "pending_proposals":0,"active_mandates":0,"mandate_orders_today":0,
            "markets":[{"market_product":PRODUCT,"delivery_point":POINT,
                "ask_usd_per_mt":PRICE,"bid_usd_per_mt":null}]
        })
    );
    assert_eq!(card["summary"], items[0]["content"]["text"]);
    assert!(!card["summary"].as_str().unwrap().contains("3001"));
    let annual = &card["annual_availability"];
    assert_eq!(annual["market_product"], PRODUCT, "{card}");
    assert_eq!(annual["delivery_point"], POINT);
    assert_eq!(
        annual["availability_window"],
        format!("{}-CAL", now.year() + 1)
    );
    assert_eq!(annual["remaining_mt"], "10000.25");
    assert_eq!(annual["recorded_mt"], "3001");
    assert_eq!(annual["delivery_months"], 3);
    let end = now
        .date_naive()
        .with_day(1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    assert_eq!(annual["period_start"], json!(end - Months::new(12)));
    assert_eq!(annual["period_end"], json!(end));
    assert_eq!(annual["observed_at"], json!(now));
    assert!(
        annual["expires_at"]
            .as_str()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap()
            > now
    );
    for private in [ask, spot, f.supplier, f.supplier_organization, f.buyer] {
        assert!(!card.to_string().contains(&private.to_string()));
    }
    assert!(card["recommended_proposal_id"].is_null());
    let teammate = feed(&f, f.other_buyer).await;
    assert_eq!(teammate.len(), 1);
    assert!(
        teammate[0]["artifacts"][0]
            .get("annual_availability")
            .is_none()
    );
    assert!(next(&f, now).await.get("annual_availability").is_none());
    assert_eq!(f.model.calls(), calls);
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
async fn annual_brief_requires_opt_in_current_interest_and_matching_buyer_preferences() {
    let (mut f, spot) = market().await;
    offer(&f, spot, f.supplier, Utc::now().year() + 1).await;
    let now = Utc::now();
    reactor::scheduled_pass(&f.state, now).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    opt_in(&f, f.buyer, now).await;
    opt_in(&f, f.supplier, now).await;
    assert!(next(&f, now).await.get("annual_availability").is_none());
    let supplier = feed(&f, f.supplier).await;
    assert!(supplier[0]["artifacts"][0]["morning_brief"].is_object());
    assert!(
        supplier[0]["artifacts"][0]
            .get("annual_availability")
            .is_none()
    );
    history(&f, spot, &[8, 7, 6], f.buyer, "DELIVERED").await;
    assert!(next(&f, now).await.get("annual_availability").is_none());
    history(&f, spot, &[1], f.buyer, "DELIVERED").await;
    Arc::make_mut(&mut f.state.config)
        .phase2
        .desk
        .procurement_enabled = false;
    assert!(next(&f, now).await.get("annual_availability").is_none());
    Arc::make_mut(&mut f.state.config)
        .phase2
        .desk
        .procurement_enabled = true;
    for (products, hubs) in [
        (vec![PRODUCT], vec!["Rotterdam"]),
        (vec!["B100"], vec![POINT]),
        (vec![PRODUCT], vec![]),
    ] {
        let (status, _) = f
            .send(
                Method::PUT,
                "/api/desk/profile",
                Some(f.buyer),
                Some(json!({"preferred_products":products,"preferred_hubs":hubs})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(next(&f, now).await.get("annual_availability").is_none());
    }
    let (status, _) = f
        .send(
            Method::PUT,
            "/api/desk/profile",
            Some(f.buyer),
            Some(json!({"preferred_products":[PRODUCT],"preferred_hubs":[POINT]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        next(&f, now).await["annual_availability"]["delivery_months"],
        4
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn annual_brief_ignores_demo_partial_year_stale_and_ineligible_volume() {
    let (f, spot) = market().await;
    history(&f, spot, &[1, 3, 4], f.buyer, "DELIVERED").await;
    let year = Utc::now().year() + 1;
    // The current year may be partly over. Another active calendar ask
    // belongs to a demo organization with otherwise valid credentials.
    offer(&f, spot, f.supplier, year - 1).await;
    let owner = demo_supplier(&f).await;
    offer(&f, spot, owner, year).await;
    let now = Utc::now();
    opt_in(&f, f.buyer, now).await;
    assert!(next(&f, now).await.get("annual_availability").is_none());
    let ask = offer(&f, spot, f.supplier, year).await;
    sqlx::query("UPDATE public.trader_desk_profiles SET compliance_posture=$1 WHERE user_id=$2")
        .bind(json!({"procurement":{"max_quote_age_minutes":15}}))
        .bind(f.buyer)
        .execute(&f.admin)
        .await
        .unwrap();
    for change in [
        "UPDATE public.orderbook_orders SET expires_at=NULL WHERE id=$1",
        "UPDATE public.orderbook_orders SET expires_at=now()-interval '1 second' WHERE id=$1",
        "UPDATE public.orderbook_orders SET expires_at=now()+interval '1 hour', off_spec=true WHERE id=$1",
        "UPDATE public.orderbook_orders SET off_spec=false, remaining_quantity_mt=1 WHERE id=$1",
        "UPDATE public.orderbook_orders SET remaining_quantity_mt=5000, delivery_window_start=current_date WHERE id=$1",
        "UPDATE public.orderbook_orders SET delivery_window_start=NULL, updated_at=now()-interval '1 hour' WHERE id=$1",
    ] {
        sqlx::query(change)
            .bind(ask)
            .execute(&f.admin)
            .await
            .unwrap();
        let card = next(&f, now).await;
        assert!(
            card.get("annual_availability").is_none(),
            "{change}: {card}"
        );
    }
    sqlx::query("UPDATE public.orderbook_orders SET updated_at=$2 WHERE id=$1")
        .bind(ask)
        .bind(now - chrono::Duration::minutes(1))
        .execute(&f.admin)
        .await
        .unwrap();
    let card = next(&f, now).await;
    let annual = &card["annual_availability"];
    assert_eq!(annual["remaining_mt"], "5000", "{card}");
    let deadline: DateTime<Utc> = annual["expires_at"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        deadline.timestamp(),
        (now + chrono::Duration::minutes(14)).timestamp()
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_blocked_history_read_preserves_the_brief_and_a_later_opportunity() {
    let (f, spot) = market().await;
    history(&f, spot, &[1, 2, 3], f.buyer, "PAID").await;
    offer(&f, spot, f.supplier, Utc::now().year() + 1).await;
    let now = Utc::now();
    opt_in(&f, f.buyer, now).await;
    let mut lock = f.admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE public.trade_freezes IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        reactor::scheduled_pass(&f.state, now),
    )
    .await
    .expect("optional history lookup stalled the ordinary morning brief");
    lock.rollback().await.unwrap();
    let first = feed(&f, f.buyer).await;
    assert_eq!(first.len(), 1);
    let card = &first[0]["artifacts"][0];
    assert!(card.get("annual_availability").is_none());
    assert_eq!(card["morning_brief"]["markets"][0]["ask_usd_per_mt"], PRICE);
    assert_eq!(
        next(&f, now).await["annual_availability"]["recorded_mt"],
        "2250.75"
    );
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn annual_follow_up_rechecks_the_calendar_book_and_keeps_net_demand_separate() {
    let (mut f, spot) = market().await;
    // market() enables procurement on the scheduler state. Use it on HTTP too.
    f.router = user_routes(DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: None,
    });
    let year = Utc::now().year() + 1;
    let window = format!("{year}-CAL");
    let ask = offer(&f, spot, f.supplier, year).await;
    history(&f, spot, &[1, 2, 3], f.buyer, "PAID").await;
    let now = Utc::now();
    opt_in(&f, f.buyer, now).await;
    sqlx::query("UPDATE public.trader_desk_profiles SET compliance_posture=$1 WHERE user_id=$2")
        .bind(json!({"procurement":{"max_quote_age_minutes":15}}))
        .bind(f.buyer)
        .execute(&f.admin)
        .await
        .unwrap();
    reactor::scheduled_pass(&f.state, now).await;
    let saved = feed(&f, f.buyer).await;
    let brief = &saved[0]["artifacts"][0];
    assert_eq!(brief["annual_availability"]["remaining_mt"], "10000.25");
    assert_eq!(
        brief["morning_brief"]["markets"][0]["ask_usd_per_mt"],
        PRICE
    );

    // The original order lost volume. Cheaper rows would each push it off a
    // one-row page if the annual screen ran after ranking or broadened the year.
    let deadline: DateTime<Utc> = sqlx::query_scalar(
        "UPDATE public.orderbook_orders SET remaining_quantity_mt=9000.25,
            updated_at=now()-interval '2 minutes', version=version+1 WHERE id=$1
         RETURNING updated_at + interval '15 minutes'",
    )
    .bind(ask)
    .fetch_one(&f.admin)
    .await
    .unwrap();
    let stale = offer(&f, spot, f.supplier, year).await;
    let dated = offer(&f, spot, f.supplier, year).await;
    let demo = offer(&f, spot, demo_supplier(&f).await, year).await;
    let other_year = offer(&f, spot, f.supplier, year - 1).await;
    sqlx::query(
        "UPDATE public.orderbook_orders
         SET price_per_mt_usd=850,
             updated_at=CASE WHEN id=$1 THEN now()-interval '20 minutes' ELSE updated_at END,
             delivery_window_start=CASE WHEN id=$2 THEN make_date($5,4,1) END,
             delivery_window_end=CASE WHEN id=$2 THEN make_date($5,4,5) END
         WHERE id IN ($1,$2,$3,$4)",
    )
    .bind(stale)
    .bind(dated)
    .bind(demo)
    .bind(other_year)
    .bind(year)
    .execute(&f.admin)
    .await
    .unwrap();

    let thread = f.thread(f.buyer).await;
    let query = |period: &str| {
        tool_reply(
            "find_offers",
            json!({
                "market_product":PRODUCT, "delivery_points":[POINT], "availability_window":period,
                "limit":1,
            }),
        )
    };
    let question = format!(
        "What Bio Methanol offers are still available in Singapore for {window}? Check the book and help me compare them with my uncommitted demand."
    );
    let (status, first) = f.turn(
        f.buyer, thread, json!({"mode":"type","text":question}),
        vec![
            query(&window),
            text_reply("I found a live Singapore offer for 9000.25 MT. How many tonnes are still uncovered?"),
        ],
    ).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["proposals"], json!([]));
    let card = &first["artifacts"][0];
    assert_eq!(card["artifact_type"], "offer_table");
    assert_eq!(card["availability_window"], window);
    assert_eq!(card["searched_points"], json!([POINT]));
    assert_eq!(card["rows"].as_array().unwrap().len(), 1);
    let row = &card["rows"][0];
    assert_eq!(row["provenance"], "LIVE");
    assert_eq!(row["quantity_mt"], "9000.25");
    assert_eq!(row["price_usd_per_mt"], "889.90");
    let screen = &card["annual_screen"];
    assert_eq!(screen["max_age_minutes"], 15);
    assert_eq!(screen["expires_at"], json!(deadline));
    let checked: DateTime<Utc> = serde_json::from_value(screen["as_of"].clone()).unwrap();
    assert!(checked >= now && checked < deadline);
    let payload = f.model.last_verifier_payload();
    let evidence = &payload["evidence"][0];
    assert_eq!(evidence["annual_screen"], *screen);
    assert_eq!(evidence["offers"], card["rows"]);
    assert_eq!(evidence["offer_count"], 1);
    assert_eq!(evidence["availability_window"], window);
    assert_eq!(payload["scenario_calculations"], json!([]));
    for id in [
        ask,
        spot,
        stale,
        dated,
        demo,
        other_year,
        f.supplier,
        f.supplier_organization,
    ] {
        assert!(!evidence.to_string().contains(&id.to_string()));
        assert!(!card.to_string().contains(&id.to_string()));
    }

    let (status, fit) = f.turn(
        f.buyer, thread, json!({"mode":"type","text":"我明年还有 8000 吨没落实。按最新的卖单，最多能覆盖多少？"}),
        vec![
            query(&window),
            tool_reply("check_annual_volume", json!({"uncovered_mt":"8000","offer_mt":"9000.25"})),
            text_reply("按你的需求和最新报价，最多可覆盖 8000 吨。还需确认分批交付时间。"),
        ],
    ).await;
    assert_eq!(status, StatusCode::OK, "{fit}");
    assert_eq!(fit["proposals"], json!([]));
    let payload = f.model.last_verifier_payload();
    assert_eq!(payload["evidence"].as_array().unwrap().len(), 1);
    assert_eq!(payload["evidence"][0]["offers"], card["rows"]);
    let calculation = &payload["scenario_calculations"][0];
    assert_eq!(calculation["potential_fit_mt"], "8000");
    assert_eq!(calculation["excess_offer_mt"], "1000.25");
    assert_eq!(calculation["executable"], false);
    assert!(calculation.get("eligible_calls").is_none());
    assert!(calculation.get("committed_mt").is_none());

    sqlx::query(
        "UPDATE public.orderbook_orders SET status='CANCELLED',version=version+1 WHERE id=$1",
    )
    .bind(ask)
    .execute(&f.admin)
    .await
    .unwrap();
    let (status, withdrawn) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"Is the offer for next year still there?"}),
            vec![
                query(&window),
                text_reply(&format!("I found no qualifying live offers for {window}.")),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{withdrawn}");
    let empty = &withdrawn["artifacts"][0];
    assert_eq!(empty["availability_window"], window);
    assert_eq!(empty["rows"], json!([]));
    assert_eq!(empty["annual_screen"]["max_age_minutes"], 15);
    assert_eq!(empty["annual_screen"].get("expires_at"), Some(&Value::Null));
    let current = f.model.last_verifier_payload();
    assert_eq!(current["evidence"][0]["offer_count"], 0);
    assert_eq!(current["evidence"][0]["offers"], json!([]));
    assert_eq!(
        current["evidence"][0]["annual_screen"],
        empty["annual_screen"]
    );
    assert_eq!(current["scenario_calculations"], json!([]));

    // Only a separate spot request should surface the spot price.
    let (status, separate) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"What about Singapore spot?"}),
            vec![
                query("SPOT"),
                text_reply("The live spot offer is 905.25 USD/MT."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{separate}");
    let spot_card = &separate["artifacts"][0];
    assert_eq!(spot_card["availability_window"], "SPOT");
    assert_eq!(spot_card["rows"][0]["price_usd_per_mt"], PRICE);
    assert!(spot_card.get("annual_screen").is_none());
    assert_eq!(feed(&f, f.buyer).await, saved);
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

// Direct replies are deterministic. Use a new, empty model for HTTP after
// seeding the supplier's proposal and (optionally) an older conversation.
fn reply_routes(f: &mut Fixture, procurement: bool, proactive: bool) {
    let config = &mut Arc::make_mut(&mut f.state.config).phase2.desk;
    config.procurement_enabled = procurement;
    config.proactive_enabled = proactive;
    f.router = user_routes(DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: None,
    });
}

struct BriefReply {
    f: Fixture,
    thread: Uuid,
    event: Uuid,
    ask: Uuid,
    spot: Uuid,
    year: i32,
}

async fn reply_fixture(existing: bool) -> BriefReply {
    let (mut f, spot) = market().await;
    let thread = f.thread(f.buyer).await;
    if existing {
        let (status, _) = f
            .turn(
                f.buyer,
                thread,
                json!({
                    "text":"Keep this supplier note for context.", "mode":"forwarded",
                    "attached_untrusted_text":"Quote 4444 tonnes of B30 in Rotterdam for $770."
                }),
                vec![text_reply("I have the note.")],
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let year = Utc::now().year() + 1;
    let ask = offer(&f, spot, f.supplier, year).await;
    history(&f, spot, &[1, 2, 3], f.buyer, "PAID").await;
    f.model = Arc::new(ScriptedModel::default());
    reply_routes(&mut f, true, true);
    let now = Utc::now();
    opt_in(&f, f.buyer, now).await;
    reactor::scheduled_pass(&f.state, now).await;
    let items = feed(&f, f.buyer).await;
    assert_eq!(items.len(), 1);
    let annual = &items[0]["artifacts"][0]["annual_availability"];
    assert_eq!(annual["remaining_mt"], "10000.25");
    assert_eq!(annual["recorded_mt"], "2250.75");
    let event = serde_json::from_value(items[0]["id"].clone()).unwrap();
    BriefReply {
        f,
        thread,
        event,
        ask,
        spot,
        year,
    }
}

fn volume_reply(event: Uuid, text: &str) -> Value {
    json!({"text":text,"mode":"type","client_turn_id":Uuid::new_v4(),"annual_brief_id":event})
}

async fn changed_brief(f: &Fixture, user: Uuid, thread: Uuid, body: Value) {
    let (status, conflict) = f.post_turn(user, thread, body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["detail"]["code"], "DESK_BRIEF_CHANGED");
}

async fn no_brief_writes(f: &Fixture, orders: i64) {
    assert_eq!(f.model.calls(), 0);
    assert!(f.model.verifier_messages.lock().unwrap().is_empty());
    assert_eq!(
        f.count("SELECT count(*) FROM public.orderbook_orders")
            .await,
        orders
    );
    assert_eq!(f.count("SELECT count(*) FROM public.trades").await, 3);
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_proactive_triggers")
            .await,
        1
    );
    for sql in [
        "SELECT count(*) FROM public.desk_proposals WHERE side='BID'",
        "SELECT count(*) FROM public.orderbook_orders WHERE side='BID'",
        "SELECT count(*) FROM public.desk_watch_commands",
        "SELECT count(*) FROM public.desk_spread_watches",
        "SELECT count(*) FROM public.desk_requirements",
        "SELECT count(*) FROM public.desk_mandates",
        "SELECT count(*) FROM public.desk_memory_items",
    ] {
        assert_eq!(f.count(sql).await, 0, "{sql}");
    }
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn direct_brief_reply_refreshes_one_covering_ask_and_replays_only_the_same_answer() {
    let BriefReply {
        f,
        thread,
        event,
        ask,
        spot,
        year,
    } = reply_fixture(false).await;
    let saved = feed(&f, f.buyer).await;
    let larger = offer(&f, spot, f.supplier, year).await;
    let cover = offer(&f, spot, f.supplier, year).await;
    // The former offer still leads on price but can no longer cover the need.
    sqlx::query(
        "UPDATE public.orderbook_orders SET
            remaining_quantity_mt=CASE WHEN id=$1 THEN 6400 WHEN id=$2 THEN 11000 ELSE 8500 END,
            price_per_mt_usd=CASE WHEN id=$1 THEN 780.50 WHEN id=$2 THEN 920.50 ELSE 910.50 END,
            updated_at=now(),version=version+1 WHERE id IN ($1,$2,$3)",
    )
    .bind(ask)
    .bind(larger)
    .bind(cover)
    .execute(&f.admin)
    .await
    .unwrap();
    let mut input = volume_reply(event, "I still need 8,000.25 MT.");
    input["expected_seq"] = json!(0);
    let (status, first) = f.post_turn(f.buyer, thread, input.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["replayed"], false);
    assert_eq!(first["proposals"], json!([]));
    assert_eq!(
        first["user_event"]["content"]["annual_brief_id"],
        json!(event)
    );
    assert_eq!(first["user_event"]["content"]["text"], input["text"]);
    let answer = &first["assistant_event"]["content"];
    assert_eq!(answer["reply_to"], first["user_event"]["id"]);
    assert_eq!(answer["guard"]["replaced"], false);
    assert_eq!(
        answer["tool_calls"],
        json!(["find_offers", "check_annual_volume"])
    );
    let text = answer["reply"].as_str().unwrap();
    for value in [
        "$910.50/MT",
        "8,500 MT",
        "8,000.25 MT",
        "Singapore",
        "Bio Methanol",
        "by volume",
        "lifting dates",
    ] {
        assert!(text.contains(value), "{text}");
    }
    for value in ["2,250.75", "10,000.25", "$780.50", "$920.50", "confirmed"] {
        assert!(!text.contains(value), "{text}");
    }
    let table = &first["artifacts"][0];
    assert_eq!(table["artifact_type"], "offer_table");
    assert_eq!(table["availability_window"], format!("{year}-CAL"));
    assert_eq!(table["searched_points"], json!([POINT]));
    assert_eq!(table["rows"].as_array().unwrap().len(), 3);
    assert_eq!(table["rows"][0]["quantity_mt"], "6400");
    assert_eq!(table["rows"][1]["price_usd_per_mt"], "910.50");
    assert_eq!(table["annual_screen"]["max_age_minutes"], 1440);
    // Only the book belongs in stored market evidence, not a scenario.
    let evidence = &answer["turn_evidence"];
    assert_eq!(evidence.as_array().unwrap().len(), 1);
    assert_eq!(evidence[0]["offers"], table["rows"]);
    assert_eq!(evidence[0]["annual_screen"], table["annual_screen"]);
    for id in [
        spot,
        ask,
        larger,
        cover,
        f.supplier,
        f.supplier_organization,
    ] {
        assert!(
            !first["assistant_event"]
                .to_string()
                .contains(&id.to_string())
        );
    }
    sqlx::query(
        "UPDATE public.orderbook_orders SET status='CANCELLED',version=version+1 WHERE id=$1",
    )
    .bind(cover)
    .execute(&f.admin)
    .await
    .unwrap();
    let state = price_check_state(&f).await;
    let (status, replay) = f.post_turn(f.buyer, thread, input.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["replayed"], true);
    for key in ["user_event", "assistant_event"] {
        assert_eq!(replay[key]["id"], first[key]["id"]);
        assert_eq!(replay[key]["content"], first[key]["content"]);
        assert_eq!(replay[key]["artifacts"], first[key]["artifacts"]);
    }
    let mut edited = input.clone();
    edited["text"] = json!("8001 MT");
    changed_brief(&f, f.buyer, thread, edited).await;
    let mut different = input.clone();
    different["annual_brief_id"] = json!(Uuid::new_v4());
    changed_brief(&f, f.buyer, thread, different).await;
    input.as_object_mut().unwrap().remove("annual_brief_id");
    changed_brief(&f, f.buyer, thread, input).await;
    // A new send in this conversation would answer an older question.
    changed_brief(&f, f.buyer, thread, volume_reply(event, "8001 MT")).await;
    assert_eq!(f.events(f.buyer, thread).await.as_array().unwrap().len(), 2);
    assert_eq!(price_check_state(&f).await, state);
    assert_eq!(feed(&f, f.buyer).await, saved);
    no_brief_writes(&f, 4).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn direct_brief_reply_in_an_older_chat_keeps_one_partial_offer_and_ignores_forwarded_terms() {
    let BriefReply {
        f,
        thread,
        event,
        ask,
        spot,
        year,
    } = reply_fixture(true).await;
    let second = offer(&f, spot, f.supplier, year).await;
    sqlx::query(
        "UPDATE public.orderbook_orders SET
            remaining_quantity_mt=CASE WHEN id=$1 THEN 4500.25 ELSE 3800.00 END,
            price_per_mt_usd=CASE WHEN id=$1 THEN 896.50 ELSE 860.50 END,
            updated_at=now(),version=version+1 WHERE id IN ($1,$2)",
    )
    .bind(ask)
    .bind(second)
    .execute(&f.admin)
    .await
    .unwrap();
    let input = volume_reply(event, "我还需要 8,000.25 公吨。");
    let (status, answer) = f.post_turn(f.buyer, thread, input).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let result = &answer["assistant_event"]["content"];
    assert_eq!(
        result["tool_calls"],
        json!(["find_offers", "check_annual_volume"])
    );
    let text = result["reply"].as_str().unwrap();
    // Together the offers exceed the need, but no combination is authorized.
    for value in [
        "Singapore",
        "Bio Methanol",
        "4,500.25 公吨",
        "896.50 美元",
        "还差 3,500 公吨",
        "日期",
    ] {
        assert!(text.contains(value), "{text}");
    }
    for value in ["Rotterdam", "B30", "4444", "4,444", "2,250.75", "8,300.25"] {
        assert!(!text.contains(value), "{text}");
    }
    assert_eq!(answer["artifacts"][0]["rows"].as_array().unwrap().len(), 2);
    assert_eq!(answer["proposals"], json!([]));
    let events = f.events(f.buyer, thread).await;
    assert_eq!(events.as_array().unwrap().len(), 4);
    assert_eq!(events[0]["kind"], "user_forwarded");
    assert_eq!(events[2]["content"]["annual_brief_id"], json!(event));
    assert_eq!(events[3]["id"], answer["assistant_event"]["id"]);
    no_brief_writes(&f, 3).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn direct_brief_reply_uses_no_old_amount_after_withdrawal_and_keeps_spot_separate() {
    let BriefReply {
        f,
        thread,
        event,
        ask,
        year,
        ..
    } = reply_fixture(false).await;
    sqlx::query(
        "UPDATE public.orderbook_orders SET status='CANCELLED',version=version+1 WHERE id=$1",
    )
    .bind(ask)
    .execute(&f.admin)
    .await
    .unwrap();
    let input = volume_reply(event, "8,000 tonnes");
    let (status, turn) = f.post_turn(f.buyer, thread, input.clone()).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let content = &turn["assistant_event"]["content"];
    assert_eq!(content["tool_calls"], json!(["find_offers"]));
    let reply = content["reply"].as_str().unwrap();
    assert!(
        reply.contains(&format!(
            "no matching {year} Bio Methanol offers in Singapore"
        )),
        "{reply}"
    );
    for value in [PRICE, "889.90", "10,000.25", "2,250.75", "8,000"] {
        assert!(!reply.contains(value), "{reply}");
    }
    let table = &turn["artifacts"][0];
    assert_eq!(table["rows"], json!([]));
    assert_eq!(table["availability_window"], format!("{year}-CAL"));
    assert_eq!(table["annual_screen"]["expires_at"], Value::Null);
    assert_eq!(content["turn_evidence"][0]["offer_count"], 0);
    assert_eq!(turn["proposals"], json!([]));
    assert_eq!(f.count("SELECT count(*) FROM public.orderbook_orders WHERE availability_window='SPOT' AND status='OPEN'").await,1);

    // An already accepted turn is still replayable after the next ordinary
    // brief arrives. A new blank conversation cannot bind the older event.
    let now = Utc::now();
    let newer = next(&f, now).await;
    assert!(newer.get("annual_availability").is_none());
    let latest = feed(&f, f.buyer).await;
    assert_eq!(latest.len(), 2);
    let other = f.thread(f.buyer).await;
    let before = price_check_state(&f).await;
    changed_brief(&f, f.buyer, other, volume_reply(event, "8000 MT")).await;
    let ordinary = serde_json::from_value(latest[0]["id"].clone()).unwrap();
    changed_brief(&f, f.buyer, other, volume_reply(ordinary, "8000 MT")).await;
    let (status, replay) = f.post_turn(f.buyer, thread, input).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["replayed"], true);
    assert_eq!(
        replay["assistant_event"]["id"],
        turn["assistant_event"]["id"]
    );
    assert_eq!(price_check_state(&f).await, before);
    assert_eq!(f.events(f.buyer, other).await, json!([]));
    no_brief_writes(&f, 2).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn direct_brief_replies_require_owner_scope_capabilities_and_one_explicit_typed_need() {
    let BriefReply {
        mut f,
        thread,
        event,
        ..
    } = reply_fixture(false).await;
    let route = "/api/desk/capabilities";
    let teammate = f.thread(f.other_buyer).await;
    let seller = f.thread(f.supplier).await;
    let valid = volume_reply(event, "8,000 MT");
    let initial = price_check_state(&f).await;
    let (status, caps) = f.send(Method::GET, route, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(caps["annual_brief_replies"], true);
    let (status, caps) = f.send(Method::GET, route, Some(f.supplier), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(caps.get("annual_brief_replies").is_none());
    for (user, chat) in [(f.other_buyer, teammate), (f.supplier, seller)] {
        changed_brief(&f, user, chat, valid.clone()).await;
    }
    changed_brief(&f, f.buyer, thread, volume_reply(Uuid::new_v4(), "8000 MT")).await;
    assert!(feed(&f, f.other_buyer).await.is_empty());
    for (procurement, proactive) in [(false, true), (true, false)] {
        reply_routes(&mut f, procurement, proactive);
        let (status, caps) = f.send(Method::GET, route, Some(f.buyer), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(caps.get("annual_brief_replies").is_none());
        changed_brief(&f, f.buyer, thread, valid.clone()).await;
    }
    reply_routes(&mut f, true, true);
    let path = format!("{DESK}/threads/{thread}/turns");
    let (status, _) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    for (field, value) in [
        ("annual_brief_id", Value::Null),
        ("annual_brief_id", json!(Uuid::nil())),
        ("annual_brief_id", json!("not-a-brief")),
        ("client_turn_id", Value::Null),
        ("mode", json!("forwarded")),
        ("mode", json!("dictate")),
        ("text", json!("8000")),
        ("text", json!("8,000 MT and bid $890")),
        ("text", json!("我需要 8000 公吨，已锁定 3000 公吨")),
        ("attached_untrusted_text", json!("supplier note")),
        ("review_plan_id", json!(Uuid::new_v4())),
        (
            "clarification",
            json!({"event_id":event,"artifact_id":Uuid::new_v4(),"option_index":0}),
        ),
    ] {
        let mut input = valid.clone();
        input[field] = value;
        let (status, denied) = f.post_turn(f.buyer, thread, input).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}: {denied}"
        );
    }
    let mut missing = valid.clone();
    missing.as_object_mut().unwrap().remove("client_turn_id");
    assert_eq!(
        f.post_turn(f.buyer, thread, missing).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Keep the offer current. The feed event itself is outside the reply window.
    sqlx::query("UPDATE public.desk_events SET created_at=now()-interval '25 hours' WHERE id=$1")
        .bind(event)
        .execute(&f.admin)
        .await
        .unwrap();
    changed_brief(&f, f.buyer, thread, valid).await;
    assert_eq!(f.events(f.buyer, thread).await, json!([]));
    assert_eq!(f.events(f.other_buyer, teammate).await, json!([]));
    assert_eq!(f.events(f.supplier, seller).await, json!([]));
    assert_eq!(price_check_state(&f).await, initial);
    no_brief_writes(&f, 2).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn direct_brief_reply_includes_a_single_fit_beyond_twenty_cheaper_partial_asks() {
    let BriefReply {
        f,
        thread,
        event,
        ask,
        spot,
        year,
    } = reply_fixture(false).await;
    let saved = feed(&f, f.buyer).await;
    sqlx::query("UPDATE public.trader_desk_profiles SET compliance_posture=$1 WHERE user_id=$2")
        .bind(json!({"procurement":{"max_quote_age_minutes":15}}))
        .bind(f.buyer)
        .execute(&f.admin)
        .await
        .unwrap();
    let mut partials = Vec::new();
    for _ in 0..21 {
        partials.push(offer(&f, spot, f.supplier, year).await);
    }
    sqlx::query(
        "UPDATE public.orderbook_orders o SET remaining_quantity_mt=8000.24,
            price_per_mt_usd=700.25+p.idx
         FROM unnest($1::uuid[]) WITH ORDINALITY AS p(id,idx) WHERE p.id=o.id",
    )
    .bind(&partials)
    .execute(&f.admin)
    .await
    .unwrap();
    // A new cheaper full-lot quote is too old for this buyer. The earlier
    // brief's ask still covers the need by exactly the stated quarter tonne.
    let stale = offer(&f, spot, f.supplier, year).await;
    let bigger = offer(&f, spot, f.supplier, year).await;
    sqlx::query(
        "UPDATE public.orderbook_orders SET
            remaining_quantity_mt=CASE WHEN id=$1 THEN 11999.25 ELSE 11000.25 END,
            price_per_mt_usd=CASE WHEN id=$1 THEN 810.50 ELSE 902.50 END,
            updated_at=CASE WHEN id=$1 THEN now()-interval '20 minutes' ELSE updated_at END
         WHERE id IN ($1,$2)",
    )
    .bind(stale)
    .bind(bigger)
    .execute(&f.admin)
    .await
    .unwrap();
    let until: DateTime<Utc> = sqlx::query_scalar(
        "UPDATE public.orderbook_orders SET remaining_quantity_mt=8000.25,
            updated_at=now()-interval '2 minutes', version=version+1
         WHERE id=$1 RETURNING updated_at + interval '15 minutes'",
    )
    .bind(ask)
    .fetch_one(&f.admin)
    .await
    .unwrap();

    let (status, first) = f
        .post_turn(f.buyer, thread, volume_reply(event, "8,000.25 MT"))
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let answer = &first["assistant_event"]["content"];
    let reply = answer["reply"].as_str().unwrap();
    assert!(
        reply.contains("$889.90/MT") && reply.contains("covers your 8,000.25 MT"),
        "{reply}"
    );
    assert!(!reply.contains("10,000.25"));
    let table = &first["artifacts"][0];
    assert_eq!(table["annual_screen"]["max_age_minutes"], 15);
    assert_eq!(table["annual_screen"]["expires_at"], json!(until));
    assert_eq!(
        answer["turn_evidence"][0]["annual_screen"],
        table["annual_screen"]
    );
    assert_eq!(answer["turn_evidence"][0]["offers"], table["rows"]);
    assert_eq!(answer["turn_evidence"][0]["offer_count"], 20);
    let rows = table["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 20);
    for (i, row) in rows[..19].iter().enumerate() {
        assert_eq!(row["quantity_mt"], "8000.24");
        assert_eq!(row["price_usd_per_mt"], format!("{}.25", 701 + i));
        assert_eq!(row["is_cheapest"], i == 0);
    }
    assert_eq!(rows[19]["quantity_mt"], "8000.25");
    assert_eq!(rows[19]["price_usd_per_mt"], "889.90");
    assert_eq!(rows[19]["is_cheapest"], false);
    for id in [
        ask,
        bigger,
        stale,
        partials[0],
        f.supplier,
        f.supplier_organization,
    ] {
        assert!(
            !first["assistant_event"]
                .to_string()
                .contains(&id.to_string())
        );
    }

    // No single ask can meet the second buyer-supplied size. The best
    // partial is beyond the price page too. Never combine the smaller asks.
    let another = f.thread(f.buyer).await;
    let (status, second) = f
        .post_turn(f.buyer, another, volume_reply(event, "12,000 MT"))
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let reply = second["assistant_event"]["content"]["reply"]
        .as_str()
        .unwrap();
    for term in ["11,000.25 MT", "$902.50/MT", "999.75 MT uncovered"] {
        assert!(reply.contains(term), "{reply}");
    }
    let rows = second["artifacts"][0]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 20);
    assert_eq!(rows[19]["quantity_mt"], "11000.25");
    assert_eq!(rows[19]["price_usd_per_mt"], "902.50");
    assert_eq!(feed(&f, f.buyer).await, saved);
    no_brief_writes(&f, 25).await;

    // An ordinary price search over the very same book still shows exactly
    // the twenty cheapest rows, with no remembered quantity preference.
    let normal = f.thread(f.buyer).await;
    let (status, page) = f
        .turn(
            f.buyer,
            normal,
            json!({"mode":"type","text":"Show the cheapest calendar offers."}),
            vec![
                tool_reply(
                    "find_offers",
                    json!({
                        "market_product":PRODUCT, "delivery_points":[POINT],
                        "availability_window":format!("{year}-CAL"), "limit":20
                    }),
                ),
                text_reply("Here are the calendar offers in price order."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let ordinary = page["artifacts"][0]["rows"].as_array().unwrap();
    assert_eq!(ordinary.len(), 20);
    assert!(ordinary.iter().all(|row| row["quantity_mt"] == "8000.24"));
    assert_eq!(ordinary[19]["price_usd_per_mt"], "720.25");
    f.assert_chain_valid().await;
}

// The one annual comparison is independent of the four displayed spot lines.
async fn check_annual_lane(products: &[&str], hubs: &[&str], check_limits: bool) {
    let (f, spot) = market().await;
    offer(&f, spot, f.supplier, Utc::now().year() + 1).await;
    history(&f, spot, &[1, 2, 3], f.buyer, "PAID").await;
    let now = Utc::now();
    opt_in(&f, f.buyer, now).await;
    let calls = f.model.calls();
    if check_limits {
        // An old profile can exceed the API limits. Push the only eligible
        // market into ninth place on each axis in turn. Neither can qualify.
        for (extra_product, extra_point) in [(true, false), (false, true)] {
            sqlx::query(
                "UPDATE public.trader_desk_profiles SET
                    preferred_products=CASE WHEN $4 THEN array_prepend('B30',$2::text[]) ELSE $2 END,
                    preferred_hubs=CASE WHEN $5 THEN array_prepend('Busan',$3::text[]) ELSE $3 END
                 WHERE user_id=$1",
            )
            .bind(f.buyer)
            .bind(products)
            .bind(hubs)
            .bind(extra_product)
            .bind(extra_point)
            .execute(&f.admin)
            .await
            .unwrap();
            assert!(next(&f, now).await.get("annual_availability").is_none());
        }
    }
    let (status, response) = f
        .send(
            Method::PUT,
            "/api/desk/profile",
            Some(f.buyer),
            Some(json!({"preferred_products":products,"preferred_hubs":hubs})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let card = next(&f, now).await;
    let lines = card["morning_brief"]["markets"].as_array().unwrap();
    assert_eq!(lines.len(), 4, "{card}");
    for (line, point) in lines.iter().zip(hubs) {
        assert_eq!(line["market_product"], products[0]);
        assert_eq!(line["delivery_point"], *point);
    }
    let annual = &card["annual_availability"];
    assert_eq!(annual["market_product"], PRODUCT, "{card}");
    assert_eq!(annual["delivery_point"], POINT);
    assert_eq!(annual["delivery_months"], 3);
    assert_eq!(annual["recorded_mt"], "2250.75");
    assert_eq!(annual["remaining_mt"], "10000.25");
    assert!(next(&f, now).await.get("annual_availability").is_none());
    assert_eq!(f.model.calls(), calls);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn annual_brief_finds_the_fifth_preference_without_a_fifth_spot_line() {
    check_annual_lane(
        &[PRODUCT],
        &["Busan", "Shanghai", "Rotterdam", "Houston", POINT],
        false,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn annual_brief_checks_eight_by_eight_preferences_and_no_more() {
    check_annual_lane(
        &[
            "B30",
            "B100",
            "BIO_LNG",
            "UCOME_B100",
            "E_METHANOL",
            "BIO_ETHANOL",
            "SYNTHETIC_ETHANOL",
            PRODUCT,
        ],
        &[
            "Busan",
            "Dalian",
            "Houston",
            "Los Angeles",
            "Rotterdam",
            "Santos",
            "Shanghai",
            POINT,
        ],
        true,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn annual_numeric_reply_keeps_its_original_language_and_exact_untranslated_request() {
    let BriefReply {
        f, thread, event, ..
    } = reply_fixture(false).await;
    let mut input = volume_reply(event, "8,000 MT");
    input["annual_brief_language"] = json!("zh");
    let (status, result) = f.post_turn(f.buyer, thread, input.clone()).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let text = result["assistant_event"]["content"]["reply"]
        .as_str()
        .unwrap();
    assert!(
        text.contains("公吨") && text.contains("8,000") && text.contains("Singapore"),
        "{text}"
    );
    assert_eq!(result["user_event"]["content"]["text"], "8,000 MT");
    assert_eq!(
        result["user_event"]["content"]["annual_brief_language"],
        "zh"
    );
    input["annual_brief_language"] = json!("en");
    changed_brief(&f, f.buyer, thread, input).await;
    no_brief_writes(&f, 2).await;
}
