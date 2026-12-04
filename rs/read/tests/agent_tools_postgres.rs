//! Disposable PostgreSQL cases, selected by run_agent_tools.sh.
#![cfg(feature = "contract-tests")]
use serde_json::{Value, json};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use uuid::Uuid;
use verdaxis_read::{
    AppState,
    agent::{audit::verify_chain, tools::*},
};

struct Fixture {
    app: PgPool,
    admin: PgPool,
    state: AppState,
    user: Uuid,
    member: Uuid,
    foreign_user: Uuid,
    organization: Uuid,
    conversation: Uuid,
    foreign_conversation: Uuid,
    product: String,
    point: String,
    order: Uuid,
}
impl Fixture {
    async fn new() -> Self {
        let app_url = std::env::var("AGENT_TOOLS_APP_DATABASE_URL").expect("disposable app URL");
        let admin_url =
            std::env::var("AGENT_TOOLS_ADMIN_DATABASE_URL").expect("disposable admin URL");
        for url in [&app_url, &admin_url] {
            let url = url::Url::parse(url).unwrap();
            assert_eq!(url.host_str(), Some("127.0.0.1"));
            assert_eq!(url.path(), "/verdaxis_agent_tools_test");
        }
        let app = verdaxis_read::runtime::db::connect_contract_pool(
            app_url.parse().unwrap(),
            6,
            "UTC".into(),
        )
        .await
        .unwrap();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .unwrap();
        sqlx::raw_sql("TRUNCATE public.agent_audit_events RESTART IDENTITY; TRUNCATE public.agent_conversations,public.order_drafts,public.agent_messages,public.organizations,public.users CASCADE;").execute(&admin).await.unwrap();
        sqlx::raw_sql(include_str!("fixtures/phase8_effects.sql"))
            .execute(&admin)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("fixtures/phase8_cancel.sql"))
            .execute(&admin)
            .await
            .unwrap();
        let policy: verdaxis_read::MarketPolicy =
            serde_json::from_str(include_str!("../../../deploy/rust/market-policy.json")).unwrap();
        let product = policy
            .products
            .iter()
            .find(|p| p.qualification_profile == "scalar" && p.execution_mode == "ORDERBOOK")
            .unwrap();
        let catalog: Value =
            serde_json::from_str(include_str!("../../../deploy/rust/market-policy.json")).unwrap();
        let product_json = catalog["products"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == product.id.to_string())
            .unwrap();
        let point_id: Uuid = product_json["lanes"][0].as_str().unwrap().parse().unwrap();
        let point = policy
            .points
            .iter()
            .find(|point| point.id == point_id)
            .unwrap();
        let order = Uuid::new_v4();
        let user = Uuid::new_v4();
        let member = Uuid::new_v4();
        let foreign_user = Uuid::new_v4();
        let organization = Uuid::new_v4();
        let support = Uuid::new_v4();
        sqlx::query("SELECT cancel_fixture_seed($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
            .bind(order)
            .bind(user)
            .bind(member)
            .bind(foreign_user)
            .bind(organization)
            .bind(support)
            .bind(product.id)
            .bind(point_id)
            .bind(&product.code)
            .bind(
                product_json["specification_standard"]
                    .as_str()
                    .unwrap_or("ISO 8217"),
            )
            .execute(&admin)
            .await
            .unwrap();
        // The fixture drafts hold 10 mt; the minimum lot case sets its own minimum.
        sqlx::query("UPDATE public.products SET min_lot_size=1 WHERE id=$1")
            .bind(product.id)
            .execute(&admin)
            .await
            .unwrap();
        let product_code = product.code.clone();
        let point_name = point.name.clone();
        let conversation = Uuid::new_v4();
        let foreign_conversation = Uuid::new_v4();
        sqlx::query("INSERT INTO public.agent_conversations(id,user_id,organization_id) VALUES($1,$2,$3),($4,$5,$3)")
            .bind(conversation).bind(user).bind(organization).bind(foreign_conversation).bind(member).execute(&admin).await.unwrap();
        for (conversation, seq, role, text) in [
            (conversation, 1, "user", "Please prepare ten tonnes."),
            (conversation, 2, "assistant", "Assistant text"),
            (foreign_conversation, 3, "user", "Other person's request"),
        ] {
            sqlx::query("INSERT INTO public.agent_messages(id,conversation_id,seq,role,content) VALUES($1,$2,$3,$4,$5)").bind(Uuid::new_v4()).bind(conversation).bind(seq).bind(role).bind(json!(text)).execute(&admin).await.unwrap();
        }
        let config=serde_json::from_value(json!({"environment":"test","release_sha":verdaxis_read::compiled_sha(),"migration_revision":verdaxis_read::runtime::artifact::ALLOWED_REVISIONS[0],"database_url":app_url,"db_session_time_zone":"UTC","bind":"127.0.0.1:0","read_admission_slots":6,"pool_max":7,"python_budget":0,"configured_max_connections":100})).unwrap();
        let state = AppState::new(
            config,
            verdaxis_read::runtime::db::Pools {
                read: app.clone(),
                health: verdaxis_read::runtime::db::connect_contract_pool(
                    app_url.parse().unwrap(),
                    1,
                    "UTC".into(),
                )
                .await
                .unwrap(),
            },
            policy,
        )
        .unwrap();
        Self {
            app,
            admin,
            state,
            user,
            member,
            foreign_user,
            organization,
            conversation,
            foreign_conversation,
            product: product_code,
            point: point_name,
            order,
        }
    }
    fn context(&self) -> ToolContext {
        ToolContext {
            state: self.state.clone(),
            user_id: self.user,
            organization_id: Some(self.organization),
            conversation_id: self.conversation,
        }
    }
    fn draft(&self, seq: i32) -> AgentTool {
        serde_json::from_value(json!({"tool":"create_draft","arguments":{"side":"BID","market_product":self.product,"delivery_point":self.point,"availability_window":"SPOT","quantity_mt":"10.00","limit_price_usd":"100.00","source_message_seq":seq}})).unwrap()
    }
    async fn count(&self, table: &str) -> i64 {
        match table {
            "orders" => sqlx::query_scalar("SELECT count(*) FROM public.orderbook_orders")
                .fetch_one(&self.admin)
                .await
                .unwrap(),
            "drafts" => sqlx::query_scalar("SELECT count(*) FROM public.order_drafts")
                .fetch_one(&self.admin)
                .await
                .unwrap(),
            _ => panic!("unsupported table"),
        }
    }
}
fn call(name: &str, args: Value) -> AgentTool {
    serde_json::from_value(json!({"tool":name,"arguments":args})).unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn create_draft_uses_read_write_transactions_on_read_only_sessions() {
    let f = Fixture::new().await;
    let mut tx = f.app.begin().await.unwrap();
    let read_only: String = sqlx::query_scalar("SHOW transaction_read_only")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(read_only, "on");
    let error = sqlx::query("INSERT INTO public.agent_audit_events(kind,payload,prev_hash,hash) VALUES('draft_created','{}',$1,$1)")
        .bind(verdaxis_read::agent::audit::GENESIS_HASH)
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("25006")
    );
    tx.rollback().await.unwrap();

    let orders = f.count("orders").await;
    let result = execute(&f.context(), f.draft(1)).await;
    assert!(result.ok, "{:?}", result.content);
    assert_eq!(f.count("drafts").await, 1);
    assert_eq!(f.count("orders").await, orders);
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM public.agent_audit_events ORDER BY id")
            .fetch_all(&f.app)
            .await
            .unwrap();
    assert_eq!(
        kinds,
        ["tool_call_intent", "draft_created", "tool_call_receipt"]
    );
    let report = verify_chain(&f.app, None, None).await.unwrap();
    assert_eq!(report.checked, 3);
    assert_eq!(report.first_broken_id, None);
    let read_only: String = sqlx::query_scalar("SHOW default_transaction_read_only")
        .fetch_one(&f.app)
        .await
        .unwrap();
    assert_eq!(read_only, "on");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn draft_and_event_commit_without_an_order() {
    let f = Fixture::new().await;
    let before = f.count("orders").await;
    let result = execute(&f.context(), f.draft(1)).await;
    assert!(result.ok, "{:?}", result.content);
    assert_eq!(result.provenance, ToolProvenance::UserData);
    assert_eq!(f.count("orders").await, before);
    assert_eq!(f.count("drafts").await, 1);
    let row=sqlx::query("SELECT status,source_text,terms_digest,quantity_mt::text AS quantity FROM public.order_drafts").fetch_one(&f.admin).await.unwrap();
    assert_eq!(row.get::<String, _>("status"), "draft");
    assert_eq!(
        row.get::<String, _>("source_text"),
        "Please prepare ten tonnes."
    );
    assert_eq!(row.get::<String, _>("quantity"), "10");
    assert_eq!(
        result.content["terms_digest"],
        row.get::<String, _>("terms_digest")
    );
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM public.agent_audit_events ORDER BY id")
            .fetch_all(&f.app)
            .await
            .unwrap();
    assert_eq!(
        kinds,
        ["tool_call_intent", "draft_created", "tool_call_receipt"]
    );
    assert_eq!(verify_chain(&f.app, None, None).await.unwrap().checked, 3);
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn source_role_and_conversation_are_required() {
    let f = Fixture::new().await;
    for seq in [2, 3, 999] {
        let result = execute(&f.context(), f.draft(seq)).await;
        assert!(!result.ok);
        assert_eq!(result.content["error_code"], "INVALID_ARGUMENTS");
        assert_eq!(
            result.content["message"],
            "Use the source_message_seq of a user message in this conversation."
        );
    }
    assert_eq!(f.count("drafts").await, 0);
    let receipts:i64=sqlx::query_scalar("SELECT count(*) FROM public.agent_audit_events WHERE kind='tool_call_receipt' AND payload->'outcome'->>'ok'='false'").fetch_one(&f.app).await.unwrap();
    assert_eq!(receipts, 3);
    sqlx::query("UPDATE public.agent_conversations SET status='closed' WHERE id=$1")
        .bind(f.conversation)
        .execute(&f.admin)
        .await
        .unwrap();
    assert!(!execute(&f.context(), f.draft(1)).await.ok);
    sqlx::query("UPDATE public.agent_conversations SET status='open' WHERE id=$1")
        .bind(f.conversation)
        .execute(&f.admin)
        .await
        .unwrap();
    sqlx::query("UPDATE public.users SET organization_id=NULL WHERE id=$1")
        .bind(f.user)
        .execute(&f.admin)
        .await
        .unwrap();
    assert!(!execute(&f.context(), f.draft(1)).await.ok);
    assert_eq!(f.count("drafts").await, 0);
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn two_users_cannot_read_or_create_each_others_private_data() {
    let f = Fixture::new().await;
    assert!(execute(&f.context(), f.draft(1)).await.ok);
    let orders = execute(&f.context(), call("get_my_orders", json!({}))).await;
    assert!(orders.ok, "{:?}", orders.content);
    assert_eq!(orders.content["items"][0]["id"], f.order.to_string());
    let trades = execute(&f.context(), call("get_my_trades", json!({}))).await;
    assert!(trades.ok, "{:?}", trades.content);
    assert_eq!(trades.content["items"].as_array().unwrap().len(), 1);
    assert_eq!(trades.content["items"][0]["value_usd"], "400");
    assert_eq!(trades.content["total_value_usd"], "400");
    assert_eq!(trades.content["total_trade_count"], 1);
    let member = ToolContext {
        state: f.state.clone(),
        user_id: f.member,
        organization_id: Some(f.organization),
        conversation_id: f.foreign_conversation,
    };
    let orders = execute(&member, call("get_my_orders", json!({}))).await;
    assert!(orders.ok);
    assert_eq!(
        orders.content,
        json!({"items":[],"total_remaining_value_usd":"0","total_order_count":0})
    );
    let trades = execute(&member, call("get_my_trades", json!({}))).await;
    assert!(trades.ok);
    assert_eq!(
        trades.content,
        json!({"items":[],"total":0,"skip":0,"limit":20,"total_value_usd":"0","total_trade_count":0,
            "period_start":null,"period_end":null})
    );
    let forged = ToolContext {
        state: f.state.clone(),
        user_id: f.member,
        organization_id: Some(f.organization),
        conversation_id: f.conversation,
    };
    assert!(!execute(&forged, f.draft(1)).await.ok);
    assert!(!execute(&forged, call("get_my_orders", json!({}))).await.ok);
    let other_org: Uuid =
        sqlx::query_scalar("SELECT organization_id FROM public.users WHERE id=$1")
            .bind(f.foreign_user)
            .fetch_one(&f.admin)
            .await
            .unwrap();
    let foreign = ToolContext {
        state: f.state.clone(),
        user_id: f.foreign_user,
        organization_id: Some(other_org),
        conversation_id: f.conversation,
    };
    assert!(!execute(&foreign, f.draft(1)).await.ok);
    let owners: Vec<Uuid> = sqlx::query_scalar("SELECT user_id FROM public.order_drafts")
        .fetch_all(&f.admin)
        .await
        .unwrap();
    assert_eq!(owners, [f.user]);
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn every_tool_and_failed_execution_have_digest_only_receipts() {
    let f = Fixture::new().await;
    let request = json!({"vessel":{"speed_knots":"14","sea_consumption_mt_per_day":"20","compatible_fuels":["VLSFO"]},"legs":[{"from_port":"Singapore","to_port":"Rotterdam"}],"start_date":chrono::Utc::now().date_naive().to_string()});
    let tools = vec![
        call("list_markets", json!({})),
        call(
            "get_market_slice",
            json!({"market_product":f.product,"delivery_point":f.point,"availability_window":"SPOT"}),
        ),
        call("plan_voyage_fuel", json!({"request":request})),
        call("get_my_orders", json!({})),
        call("get_my_trades", json!({})),
        f.draft(1),
        call("ask_user", json!({"question":"Which port?"})),
        call("get_my_trades", json!({"limit":0})),
    ];
    let mut results = Vec::new();
    for tool in tools {
        results.push(execute(&f.context(), tool).await);
    }
    for result in &results[..7] {
        assert!(result.ok, "{:?}", result.content);
        assert!(result.content.to_string().chars().count() <= MAX_CONTENT_CHARS);
    }
    assert!(!results[7].ok);
    let rows:Vec<(String,Value)>=sqlx::query_as("SELECT kind,payload FROM public.agent_audit_events WHERE kind IN ('tool_call_intent','tool_call_receipt') ORDER BY id").fetch_all(&f.app).await.unwrap();
    assert_eq!(rows.len(), 16);
    for (index, pair) in rows.chunks_exact(2).enumerate() {
        assert_eq!(pair[0].0, "tool_call_intent");
        assert!(pair[0].1["tool"].is_string());
        assert!(pair[0].1["arguments"].is_object());
        assert_eq!(pair[1].0, "tool_call_receipt");
        let outcome = &pair[1].1["outcome"];
        assert_eq!(outcome["ok"], results[index].ok);
        assert_eq!(outcome["result_digest"].as_str().unwrap().len(), 64);
        assert!(outcome.get("content").is_none());
        assert!(outcome["chars"].as_u64().unwrap() <= 12000);
        assert_eq!(
            outcome["provenance"],
            serde_json::to_value(results[index].provenance).unwrap()
        );
    }
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn draft_audit_failure_rolls_back_and_failed_receipt_is_not_success() {
    let f = Fixture::new().await;
    sqlx::raw_sql("CREATE FUNCTION agent_tools_refuse_event() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.kind='draft_created' THEN RAISE EXCEPTION 'private diagnostic'; END IF; RETURN NEW; END $$; CREATE TRIGGER agent_tools_refuse_event BEFORE INSERT ON public.agent_audit_events FOR EACH ROW EXECUTE FUNCTION agent_tools_refuse_event();").execute(&f.admin).await.unwrap();
    let result = execute(&f.context(), f.draft(1)).await;
    assert!(!result.ok);
    assert!(!result.content.to_string().contains("private diagnostic"));
    assert_eq!(f.count("drafts").await, 0);
    sqlx::raw_sql("DROP TRIGGER agent_tools_refuse_event ON public.agent_audit_events; DROP FUNCTION agent_tools_refuse_event(); CREATE FUNCTION agent_tools_refuse_receipt() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.kind='tool_call_receipt' THEN RAISE EXCEPTION 'private diagnostic'; END IF; RETURN NEW; END $$; CREATE TRIGGER agent_tools_refuse_receipt BEFORE INSERT ON public.agent_audit_events FOR EACH ROW EXECUTE FUNCTION agent_tools_refuse_receipt();").execute(&f.admin).await.unwrap();
    let result = execute(&f.context(), call("ask_user", json!({"question":"Port?"}))).await;
    assert!(!result.ok);
    assert_eq!(result.content["error_code"], "AUDIT_UNAVAILABLE");
    sqlx::raw_sql("DROP TRIGGER agent_tools_refuse_receipt ON public.agent_audit_events; DROP FUNCTION agent_tools_refuse_receipt();").execute(&f.admin).await.unwrap();
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn agent_open_includes_partly_filled_while_filled_is_exact() {
    let f = Fixture::new().await;
    let mut tx = f.admin.begin_with("BEGIN READ WRITE").await.unwrap();
    for (status, remaining) in [("OPEN", 10), ("FILLED", 0), ("CANCELLED", 8)] {
        // Copy trading terms, not the order identity or its acceptance ordinal.
        sqlx::query("INSERT INTO public.orderbook_orders
            (id,organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,side,product_id,delivery_point_id,inventory_item_id,quantity_mt,remaining_quantity_mt,price_per_mt_usd,availability_window,status,off_spec,certification_declared,certification_scheme,specification_standard,msds_available,carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,created_at)
            SELECT gen_random_uuid(),organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,side,product_id,delivery_point_id,inventory_item_id,quantity_mt,$3::int,price_per_mt_usd,availability_window,$2::text,off_spec,certification_declared,certification_scheme,specification_standard,msds_available,carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,created_at + interval '1 second'
            FROM public.orderbook_orders WHERE id=$1")
            .bind(f.order).bind(status).bind(remaining).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    for (status, expected) in [
        ("OPEN", vec!["OPEN", "PARTIALLY_FILLED"]),
        ("FILLED", vec!["FILLED"]),
    ] {
        let result = execute(
            &f.context(),
            call("get_my_orders", json!({"status":status})),
        )
        .await;
        assert!(result.ok);
        let actual: Vec<_> = result.content["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["status"].as_str().unwrap())
            .collect();
        assert_eq!(actual, expected);
    }
    let orders = execute(&f.context(), call("get_my_orders", json!({}))).await;
    assert!(orders.ok);
    assert_eq!(orders.content["total_remaining_value_usd"], "1600");
    assert_eq!(orders.content["total_order_count"], 2);
    for row in orders.content["items"].as_array().unwrap() {
        let value = match row["status"].as_str().unwrap() {
            "OPEN" => "1000",
            "PARTIALLY_FILLED" => "600",
            "FILLED" => "0",
            "CANCELLED" => "800",
            _ => panic!("unexpected status"),
        };
        assert_eq!(row["remaining_value_usd"], value);
    }
}

/// Copy the fixture trade as a confirmed trade of `quantity_mt` at the fixture price
/// of 100 USD. The trade is created and confirmed at `confirmed_at`.
async fn insert_confirmed_trade(
    f: &Fixture,
    quantity_mt: i32,
    confirmed_at: chrono::DateTime<chrono::Utc>,
) {
    sqlx::query(
        "INSERT INTO public.trades(id,ask_order_id,buyer_id,seller_id,buyer_user_id,seller_user_id,
            initiator_org_id,initiated_by,quantity_mt,price_per_mt_usd,status,buyer_provenance,
            seller_provenance,product_id,product_name,fuel_type,fuel_grade,market_product,
            delivery_point_id,delivery_point_name,delivery_point_region,availability_window,
            market_snapshot_version,confirmed_at,created_at)
        SELECT gen_random_uuid(),ask_order_id,buyer_id,seller_id,buyer_user_id,seller_user_id,
            initiator_org_id,initiated_by,$2,price_per_mt_usd,'CONFIRMED',buyer_provenance,
            seller_provenance,product_id,product_name,fuel_type,fuel_grade,market_product,
            delivery_point_id,delivery_point_name,delivery_point_region,availability_window,
            market_snapshot_version,$3,$3
        FROM public.trades WHERE ask_order_id=$1 AND status='PENDING_CONFIRMATION'",
    )
    .bind(f.order)
    .bind(quantity_mt)
    .bind(confirmed_at)
    .execute(&f.admin)
    .await
    .unwrap();
}
fn trade_values_of(result: &ToolResult) -> Vec<&str> {
    result.content["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["value_usd"].as_str().unwrap())
        .collect()
}
fn rfc3339(time: chrono::DateTime<chrono::Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn trade_period_filters_confirmed_time_in_sql_before_the_limit() {
    let f = Fixture::new().await;
    let second = chrono::Duration::seconds(1);
    let last_week = TradePeriod::LastWeek.bounds(chrono::Utc::now());
    // Value 100 per tonne: the value of each trade names it.
    insert_confirmed_trade(&f, 1, last_week.start - second).await;
    insert_confirmed_trade(&f, 2, last_week.start).await;
    insert_confirmed_trade(&f, 3, last_week.end - second).await;
    insert_confirmed_trade(&f, 5, last_week.end).await;

    let all = execute(&f.context(), call("get_my_trades", json!({}))).await;
    assert!(all.ok, "{:?}", all.content);
    assert!(all.content["period_start"].is_null());
    assert!(all.content["period_end"].is_null());
    // The pending fixture trade is the newest one; then the confirmed trades, newest first.
    assert_eq!(trade_values_of(&all), ["400", "500", "300", "200", "100"]);

    let period = execute(
        &f.context(),
        call("get_my_trades", json!({"period":"last_week"})),
    )
    .await;
    assert!(period.ok, "{:?}", period.content);
    assert_eq!(trade_values_of(&period), ["300", "200"]);
    assert_eq!(period.content["total"], 2);
    assert_eq!(period.content["total_trade_count"], 2);
    assert_eq!(period.content["total_value_usd"], "500");
    assert_eq!(period.content["period_start"], rfc3339(last_week.start));
    assert_eq!(period.content["period_end"], rfc3339(last_week.end));

    // The limit applies after the period filter: newer trades outside the period
    // must not use up the limit.
    let arguments = json!({"period":"last_week","limit":1});
    let limited = execute(&f.context(), call("get_my_trades", arguments)).await;
    assert!(limited.ok, "{:?}", limited.content);
    assert_eq!(trade_values_of(&limited), ["300"]);
    assert_eq!(limited.content["total"], 2);

    // A trade that is not confirmed has no confirmed time and is in no period.
    let this_week = execute(
        &f.context(),
        call("get_my_trades", json!({"period":"this_week"})),
    )
    .await;
    assert!(this_week.ok, "{:?}", this_week.content);
    assert_eq!(trade_values_of(&this_week), ["500"]);
}

// The model reads this catalog in every turn, so each change to it must be deliberate.
// This case needs no database; it is here because run_agent_tools.sh runs in every CI run.
// To update the stored copy after a deliberate change (for example a new tool): run
// run_agent_tools.sh, copy the JSON after "actual catalog:" from the failure message,
// and save it in the fixture file with two-space indentation and the key order unchanged.
const STORED_CATALOG: &str = include_str!("fixtures/agent_tool_catalog.json");

#[test]
#[ignore = "run by run_agent_tools.sh with the other agent tool cases"]
fn catalog_matches_the_stored_copy() {
    let stored: Value = serde_json::from_str(STORED_CATALOG).expect("stored catalog is JSON");
    let actual = catalog().to_string();
    assert_eq!(actual, stored.to_string(), "actual catalog: {actual}");
}

// get_market_trades cases. Each trade is a confirmed copy of the fixture trade, so the
// product and delivery point snapshots stay valid. The fixture trade itself is pending
// and is not on the trade tape.

/// The buyer and the seller organizations of one market trade.
struct Parties {
    buyer: Uuid,
    seller: Uuid,
}

/// The fixture trade has the caller's organization as seller and a second organization
/// as buyer. This returns those two and a third organization that is not the caller's.
async fn trade_organizations(f: &Fixture) -> (Parties, Uuid) {
    let fixture_buyer: Uuid = sqlx::query_scalar(
        "SELECT buyer_id FROM public.trades WHERE ask_order_id=$1 AND status='PENDING_CONFIRMATION'",
    )
    .bind(f.order)
    .fetch_one(&f.admin)
    .await
    .unwrap();
    let third = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO public.organizations(id,name,type,verification_status,provenance) \
         VALUES($1,'Market trades fixture','FUEL_SUPPLIER','APPROVED','REAL')",
    )
    .bind(third)
    .execute(&f.admin)
    .await
    .unwrap();
    let caller_sells = Parties {
        buyer: fixture_buyer,
        seller: f.organization,
    };
    (caller_sells, third)
}

async fn confirmed_trade(
    f: &Fixture,
    parties: &Parties,
    quantity: &str,
    price: &str,
    confirmed_at: chrono::DateTime<chrono::Utc>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO public.trades(id,ask_order_id,buyer_id,seller_id,buyer_user_id,seller_user_id,\
         initiator_org_id,initiated_by,quantity_mt,price_per_mt_usd,status,confirmed_at,created_at,\
         buyer_provenance,seller_provenance,product_id,product_name,fuel_type,fuel_grade,market_product,\
         delivery_point_id,delivery_point_name,delivery_point_region,availability_window,market_snapshot_version) \
         SELECT $1,ask_order_id,$2,$3,buyer_user_id,seller_user_id,$2,'BUYER',$4::numeric,$5::numeric,\
         'CONFIRMED',$6,$6,buyer_provenance,seller_provenance,product_id,product_name,fuel_type,fuel_grade,\
         market_product,delivery_point_id,delivery_point_name,delivery_point_region,availability_window,1 \
         FROM public.trades WHERE ask_order_id=$7 AND status='PENDING_CONFIRMATION'",
    )
    .bind(id)
    .bind(parties.buyer)
    .bind(parties.seller)
    .bind(quantity)
    .bind(price)
    .bind(confirmed_at)
    .bind(f.order)
    .execute(&f.admin)
    .await
    .unwrap();
    id
}

fn hours_ago(hours: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::Duration::hours(hours)
}

fn market_trades(period: &str) -> AgentTool {
    call("get_market_trades", json!({"period": period}))
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn market_trades_of_last_sunday_are_in_last_7_days_and_not_in_this_week() {
    let f = Fixture::new().await;
    let (caller_sells, _) = trade_organizations(&f).await;
    // A trade one second before this week's Monday 00:00 UTC. It is in the last 7 days.
    let week_start = MarketTradePeriod::ThisWeek.bounds(chrono::Utc::now()).start;
    let last_sunday = week_start - chrono::Duration::seconds(1);
    confirmed_trade(&f, &caller_sells, "10", "905", last_sunday).await;
    confirmed_trade(&f, &caller_sells, "20", "910", week_start).await;

    let this_week = execute(&f.context(), market_trades("this_week")).await;
    assert!(this_week.ok, "{:?}", this_week.content);
    assert_eq!(this_week.provenance, ToolProvenance::Live);
    assert_eq!(this_week.content["trade_count"], 1);
    assert_eq!(this_week.content["trades"][0]["quantity_mt"], "20");
    assert_eq!(
        this_week.content["period_start"],
        week_start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );

    let last_7_days = execute(&f.context(), market_trades("last_7_days")).await;
    assert!(last_7_days.ok, "{:?}", last_7_days.content);
    assert_eq!(last_7_days.content["trade_count"], 2);
    let quantities: Vec<_> = last_7_days.content["trades"]
        .as_array()
        .unwrap()
        .iter()
        .map(|trade| trade["quantity_mt"].as_str().unwrap())
        .collect();
    assert_eq!(quantities, ["20", "10"], "newest first");
    assert_eq!(last_7_days.content["truncated"], false);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn market_trades_mark_yours_only_for_the_callers_organization() {
    let f = Fixture::new().await;
    let (caller_sells, third) = trade_organizations(&f).await;
    let caller_buys = Parties {
        buyer: f.organization,
        seller: third,
    };
    let others = Parties {
        buyer: caller_sells.buyer,
        seller: third,
    };
    confirmed_trade(&f, &caller_sells, "1", "100", hours_ago(3)).await;
    confirmed_trade(&f, &caller_buys, "2", "100", hours_ago(2)).await;
    confirmed_trade(&f, &others, "3", "100", hours_ago(1)).await;

    let result = execute(&f.context(), market_trades("last_7_days")).await;
    assert!(result.ok, "{:?}", result.content);
    let yours: Vec<(&str, bool)> = result.content["trades"]
        .as_array()
        .unwrap()
        .iter()
        .map(|trade| {
            let quantity = trade["quantity_mt"].as_str().unwrap();
            (quantity, trade["yours"].as_bool().unwrap())
        })
        .collect();
    assert_eq!(yours, [("3", false), ("2", true), ("1", true)]);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn market_trade_values_and_totals_are_exact_decimal_text() {
    let f = Fixture::new().await;
    let (caller_sells, _) = trade_organizations(&f).await;
    confirmed_trade(&f, &caller_sells, "0.03", "0.07", hours_ago(2)).await;
    confirmed_trade(&f, &caller_sells, "1000.01", "1102.55", hours_ago(1)).await;

    let args = json!({"period":"last_7_days","market_product":f.product,"delivery_point":f.point});
    let result = execute(&f.context(), call("get_market_trades", args)).await;
    assert!(result.ok, "{:?}", result.content);
    let trades = &result.content["trades"];
    assert_eq!(trades[0]["price_usd_per_mt"], "1102.55");
    assert_eq!(trades[0]["value_usd"], "1102561.0255");
    assert_eq!(trades[0]["market_product"], f.product);
    assert_eq!(trades[0]["delivery_point"], f.point);
    assert_eq!(trades[0]["availability_window"], "SPOT");
    assert_eq!(trades[1]["value_usd"], "0.0021");
    assert_eq!(
        result.content["by_product"],
        json!([{
            "market_product": f.product,
            "trade_count": 2,
            "total_quantity_mt": "1000.04",
            "total_value_usd": "1102561.0276"
        }])
    );
    assert_eq!(result.content["trade_count"], 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn market_trades_have_no_party_or_user_identity() {
    let f = Fixture::new().await;
    let (caller_sells, third) = trade_organizations(&f).await;
    let others = Parties {
        buyer: caller_sells.buyer,
        seller: third,
    };
    let older = confirmed_trade(&f, &caller_sells, "5", "900", hours_ago(2)).await;
    let newer = confirmed_trade(&f, &others, "6", "900", hours_ago(1)).await;

    let result = execute(&f.context(), market_trades("last_7_days")).await;
    assert!(result.ok, "{:?}", result.content);
    assert_eq!(result.content["trade_count"], 2);
    let text = result.content.to_string();
    for field in ["buyer_id", "seller_id", "user_id", "organization", "\"id\""] {
        assert!(!text.contains(field), "{field} in {text}");
    }
    let identities = [
        f.user,
        f.member,
        f.foreign_user,
        f.organization,
        third,
        caller_sells.buyer,
        older,
        newer,
    ];
    for identity in identities {
        assert!(!text.contains(&identity.to_string()));
        assert!(!text.contains(&identity.simple().to_string()[..8]));
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn market_trades_return_at_most_50_and_count_every_trade() {
    let f = Fixture::new().await;
    let (caller_sells, _) = trade_organizations(&f).await;
    let now = chrono::Utc::now();
    for minutes in 1..=51 {
        let confirmed_at = now - chrono::Duration::minutes(minutes);
        confirmed_trade(&f, &caller_sells, "1", "100", confirmed_at).await;
    }

    let result = execute(&f.context(), market_trades("last_7_days")).await;
    assert!(result.ok, "{:?}", result.content);
    assert!(!result.truncated, "the content fits without a summary");
    assert_eq!(result.content["trades"].as_array().unwrap().len(), 50);
    assert_eq!(result.content["truncated"], true);
    // The count and the totals cover every trade of the period, also the one not shown.
    assert_eq!(result.content["trade_count"], 51);
    assert_eq!(result.content["by_product"][0]["trade_count"], 51);
    assert_eq!(result.content["by_product"][0]["total_quantity_mt"], "51");
    assert_eq!(result.content["by_product"][0]["total_value_usd"], "5100");
}

#[path = "agent_question_tools/offers_postgres.rs"]
mod offers_postgres;

/// b minus a as normalized exact decimal text; null when one of them is absent.
fn expected_difference(a: &Value, b: &Value) -> Value {
    let (Some(a), Some(b)) = (a.as_str(), b.as_str()) else {
        return Value::Null;
    };
    let a = rust_decimal::Decimal::from_str_exact(a).unwrap();
    let b = rust_decimal::Decimal::from_str_exact(b).unwrap();
    json!((b - a).normalize().to_string())
}

/// The MCP slice keeps its fields: each one has the value of the agent tool slice,
/// and the fields that only the agent tool adds are not in it. The observed time
/// is the time of each read.
async fn assert_mcp_slice_is_unchanged(f: &Fixture, tool_slice: &Value) {
    let mcp_slice = verdaxis_read::mcp::prices::market_slice(
        &f.state,
        &f.product,
        &f.point,
        "SPOT",
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let fields = mcp_slice.as_object().unwrap();
    for (key, value) in fields {
        if key != "observed_at" {
            assert_eq!(&tool_slice[key], value, "{key}");
        }
    }
    for agent_only in [
        "best_real_bid_usd_per_mt",
        "best_real_ask_usd_per_mt",
        "bid_ask_spread_usd_per_mt",
    ] {
        assert!(!fields.contains_key(agent_only), "{agent_only}");
    }
}

/// Persona round nine (N1): the model must not calculate the difference between a
/// price that the buyer gave and the market. get_market_slice gives it.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn market_slice_gives_the_spread_and_the_differences_to_a_reference_price() {
    let f = Fixture::new().await;
    let slice =
        json!({"market_product":f.product,"delivery_point":f.point,"availability_window":"SPOT"});
    let mut with_reference = slice.clone();
    with_reference["reference_price_usd"] = json!("1098.50");
    let result = execute(&f.context(), call("get_market_slice", with_reference)).await;
    assert!(result.ok, "{:?}", result.content);
    let content = &result.content;
    assert_eq!(content["reference_price_usd"], "1098.5");
    let spread = expected_difference(
        &content["best_bid_usd_per_mt"],
        &content["best_ask_usd_per_mt"],
    );
    assert_eq!(content["bid_ask_spread_usd_per_mt"], spread);
    // The fixture slice holds one real ask and no bid: the best real levels are the
    // best levels.
    assert_eq!(content["demo_status"], "REAL_ONLY");
    assert!(content["best_ask_usd_per_mt"].is_string());
    assert_eq!(
        content["best_real_ask_usd_per_mt"],
        content["best_ask_usd_per_mt"]
    );
    assert!(content["best_bid_usd_per_mt"].is_null());
    assert!(content["best_real_bid_usd_per_mt"].is_null());
    assert!(content.get("best_real_bid_usd_per_mt").is_some());
    assert_mcp_slice_is_unchanged(&f, content).await;
    let reference = json!("1098.5");
    for (field, market) in [
        ("reference_vs_best_bid_usd_per_mt", "best_bid_usd_per_mt"),
        ("reference_vs_best_ask_usd_per_mt", "best_ask_usd_per_mt"),
        ("reference_vs_benchmark_usd_per_mt", "benchmark_usd_per_mt"),
    ] {
        assert!(content.get(field).is_some(), "{field}");
        assert_eq!(
            content[field],
            expected_difference(&content[market], &reference)
        );
    }
    let plain = execute(&f.context(), call("get_market_slice", slice.clone())).await;
    assert!(plain.ok, "{:?}", plain.content);
    assert_eq!(plain.content["bid_ask_spread_usd_per_mt"], spread);
    assert!(plain.content["reference_price_usd"].is_null());
    assert!(plain.content["reference_vs_benchmark_usd_per_mt"].is_null());
    for invalid in ["-5", "0", "100000.01", "not a price"] {
        let mut arguments = slice.clone();
        arguments["reference_price_usd"] = json!(invalid);
        let refused = execute(&f.context(), call("get_market_slice", arguments)).await;
        assert!(!refused.ok, "{invalid}");
        assert_eq!(
            refused.content["message"],
            "Use exact decimal text greater than zero and at most 100000 for reference_price_usd."
        );
    }
}

/// create_draft reads the minimum lot of the product where the order command reads
/// it, and refuses a smaller quantity with a message that states the minimum.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn create_draft_refuses_a_quantity_below_the_minimum_lot() {
    let f = Fixture::new().await;
    let product = f
        .state
        .policy
        .products
        .iter()
        .find(|product| product.code == f.product)
        .unwrap();
    sqlx::query("UPDATE public.products SET min_lot_size=200.00 WHERE id=$1")
        .bind(product.id)
        .execute(&f.admin)
        .await
        .unwrap();
    let refused = execute(&f.context(), f.draft(1)).await;
    assert!(!refused.ok, "{:?}", refused.content);
    assert_eq!(refused.content["error_code"], "INVALID_ARGUMENTS");
    assert_eq!(
        refused.content["message"],
        "quantity_mt is below the minimum lot of this product: the minimum lot is 200 metric tonnes. \
         Ask the buyer for a quantity of at least 200 metric tonnes."
    );
    assert_eq!(f.count("drafts").await, 0);
    let at_minimum = call(
        "create_draft",
        json!({
            "side": "BID", "market_product": f.product, "delivery_point": f.point,
            "availability_window": "SPOT", "quantity_mt": "200", "limit_price_usd": "100.00",
            "source_message_seq": 1
        }),
    );
    let saved = execute(&f.context(), at_minimum).await;
    assert!(saved.ok, "{:?}", saved.content);
    assert_eq!(f.count("drafts").await, 1);
}

// Supply templates and draft ladders.

/// A BID ladder of the fixture market from `first` to `last`, from 1000 USD in
/// steps of 100 USD, 500 mt for each step.
fn ladder_call(f: &Fixture, first: &str, last: &str) -> Value {
    json!({
        "side": "BID", "market_product": f.product, "delivery_point": f.point,
        "first_window": first, "last_window": last, "first_price_usd": "1000",
        "price_step_usd": "100", "quantity_mt": "500", "source_message_seq": 1
    })
}

/// A copy of the fixture ask order with `changes` (SQL assignments), made with
/// the triggers off as the fixture functions do. Returns its id.
async fn order_copy(f: &Fixture, changes: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("SELECT effect_fixture_insert_order($1,$2)")
        .bind(f.order)
        .bind(id)
        .execute(&f.admin)
        .await
        .unwrap();
    let sql = format!(
        "BEGIN; SET LOCAL session_replication_role=replica; \
         UPDATE public.orderbook_orders SET {changes} WHERE id='{id}'; COMMIT;"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&f.admin)
        .await
        .unwrap();
    id
}

/// A scalar order book product of the catalog other than the fixture product.
fn other_product(f: &Fixture) -> (Uuid, String) {
    let policy: verdaxis_read::MarketPolicy =
        serde_json::from_str(include_str!("../../../deploy/rust/market-policy.json")).unwrap();
    let product = policy
        .products
        .iter()
        .find(|p| {
            p.code != f.product
                && p.qualification_profile == "scalar"
                && p.execution_mode == "ORDERBOOK"
        })
        .unwrap();
    (product.id, product.code.clone())
}

/// The orders of the fixture organization and others that are not the caller's
/// supply templates: of another organization, of another member, without an
/// owner (a generated demo order that the demo prune can delete), without the
/// full supplier data, and a bid.
async fn orders_that_are_not_templates(f: &Fixture) -> Vec<(&'static str, Uuid)> {
    let foreign = format!(
        "organization_id=(SELECT organization_id FROM public.users WHERE id='{0}'),\
         owner_user_id='{0}',created_by_actor_user_id='{0}'",
        f.foreign_user
    );
    let member = format!(
        "owner_user_id='{0}',created_by_actor_user_id='{0}'",
        f.member
    );
    let ownerless = "owner_user_id=NULL,created_by_actor_user_id=NULL,\
        creation_method='LEGACY_UNKNOWN',provenance='DEMO',status='EXPIRED'";
    vec![
        ("foreign", order_copy(f, &foreign).await),
        ("member", order_copy(f, &member).await),
        ("ownerless demo", order_copy(f, ownerless).await),
        ("no feedstock", order_copy(f, "feedstock=NULL").await),
        (
            "no certification",
            order_copy(f, "certification_declared=false").await,
        ),
        ("bid", order_copy(f, "side='BID'").await),
    ]
}

fn ids_of(content: &Value, list: &str, field: &str) -> Vec<String> {
    content[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item[field].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn ladder_saves_each_step_in_one_transaction_with_one_ladder_id() {
    let f = Fixture::new().await;
    let orders = f.count("orders").await;
    let result = execute(
        &f.context(),
        call("create_draft_ladder", ladder_call(&f, "2028-Q1", "2031-Q3")),
    )
    .await;
    assert!(result.ok, "{:?}", result.content);
    assert_eq!(result.provenance, ToolProvenance::UserData);
    let content = &result.content;
    assert_eq!(content["draft_count"], 15);
    assert_eq!(content["side"], "BID");
    assert!(content["template_order_id"].is_null());
    assert_eq!(content["price_step_usd"], "100");
    assert_eq!(content["total_quantity_mt"], "7500");
    assert_eq!(content["total_value_usd"], "12750000");
    let rows = content["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 15);
    let first = json!([
        rows[0]["availability_window"],
        rows[0]["limit_price_usd"],
        rows[0]["value_usd"]
    ]);
    assert_eq!(first, json!(["2028-Q1", "1000", "500000"]));
    let last = json!([
        rows[14]["availability_window"],
        rows[14]["limit_price_usd"],
        rows[14]["quantity_mt"]
    ]);
    assert_eq!(last, json!(["2031-Q3", "2400", "500"]));
    assert!(rows.iter().all(|row| row["status"] == "draft"));
    assert_eq!(f.count("orders").await, orders);
    let ladder_id: Uuid = content["ladder_id"].as_str().unwrap().parse().unwrap();
    let stored: Vec<(Uuid, String, String, Option<Uuid>, String)> = sqlx::query_as(
        "SELECT id,availability_window,limit_price_usd::text,template_order_id,terms_digest \
         FROM public.order_drafts WHERE ladder_id=$1 ORDER BY limit_price_usd",
    )
    .bind(ladder_id)
    .fetch_all(&f.admin)
    .await
    .unwrap();
    assert_eq!(stored.len(), 15);
    assert_eq!(f.count("drafts").await, 15);
    let stored_ids: Vec<String> = stored.iter().map(|row| row.0.to_string()).collect();
    assert_eq!(stored_ids, ids_of(content, "rows", "draft_id"));
    assert!(stored.iter().all(|row| row.3.is_none()));
    assert_eq!(
        (stored[14].1.as_str(), stored[14].2.as_str()),
        ("2031-Q3", "2400")
    );
    // Each digest is the digest of the same draft saved by create_draft, which confirm checks.
    let draft = CreateDraftArguments {
        side: DraftSide::Bid,
        market_product: f.product.clone(),
        delivery_point: f.point.clone(),
        availability_window: "2028-Q1".into(),
        quantity_mt: "500".into(),
        limit_price_usd: Some("1000".into()),
        expires_at: None,
        source_message_seq: 1,
    };
    let terms = draft
        .canonical_terms(&f.state.policy, chrono::Utc::now())
        .unwrap();
    let digest = verdaxis_read::market::terms::digest_terms(&terms).unwrap();
    assert_eq!(stored[0].4, digest);
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.agent_audit_events WHERE kind='draft_created' AND payload->>'ladder_id'=$1",
    )
    .bind(ladder_id.to_string())
    .fetch_one(&f.app)
    .await
    .unwrap();
    assert_eq!(events, 15);
    let report = verify_chain(&f.app, None, None).await.unwrap();
    assert_eq!(report.checked, 17);
    assert_eq!(report.first_broken_id, None);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn ladder_above_the_step_limit_saves_nothing() {
    let f = Fixture::new().await;
    let result = execute(
        &f.context(),
        call("create_draft_ladder", ladder_call(&f, "2028-01", "2030-01")),
    )
    .await;
    assert!(!result.ok);
    assert_eq!(
        result.content,
        json!({"error_code": "INVALID_ARGUMENTS", "message": "Use at most 24 steps in one ladder."})
    );
    let mut falling = ladder_call(&f, "2028-Q1", "2031-Q3");
    falling["price_step_usd"] = json!("-100");
    let result = execute(&f.context(), call("create_draft_ladder", falling)).await;
    assert!(!result.ok);
    assert_eq!(f.count("drafts").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn supply_templates_are_the_callers_own_asks_with_full_supplier_data() {
    let f = Fixture::new().await;
    orders_that_are_not_templates(&f).await;
    // An own ask in each status can be a template, also a withdrawn one.
    let newer = order_copy(&f, "created_at=now()+interval '1 hour',status='CANCELLED'").await;
    let (other_id, other_code) = other_product(&f);
    let other_changes =
        format!("product_id='{other_id}',created_at=now()+interval '30 minutes',status='EXPIRED'");
    let other = order_copy(&f, &other_changes).await;
    let result = execute(&f.context(), call("list_my_supply_templates", json!({}))).await;
    assert!(result.ok, "{:?}", result.content);
    assert_eq!(result.provenance, ToolProvenance::UserData);
    let expected = [newer, other, f.order].map(|id| id.to_string());
    assert_eq!(
        ids_of(&result.content, "templates", "template_order_id"),
        expected
    );
    assert_eq!(result.content["template_count"], 3);
    let fixture_status: String =
        sqlx::query_scalar("SELECT status::text FROM public.orderbook_orders WHERE id=$1")
            .bind(f.order)
            .fetch_one(&f.admin)
            .await
            .unwrap();
    assert_eq!(
        ids_of(&result.content, "templates", "status"),
        ["CANCELLED", "EXPIRED", fixture_status.as_str()]
    );
    let fixture = &result.content["templates"][2];
    assert_eq!(fixture["market_product"], f.product);
    assert_eq!(fixture["delivery_point"], f.point);
    assert_eq!(fixture["certification_scheme"], "ISCC EU");
    assert_eq!(fixture["feedstock"], "residue");
    assert_eq!(fixture["origin"], "NL");
    assert!(fixture["created_at"].is_string());
    let filtered = execute(
        &f.context(),
        call(
            "list_my_supply_templates",
            json!({"market_product": other_code}),
        ),
    )
    .await;
    assert!(filtered.ok, "{:?}", filtered.content);
    assert_eq!(
        ids_of(&filtered.content, "templates", "template_order_id"),
        [other.to_string()]
    );
    assert_eq!(filtered.content["template_count"], 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn ask_ladder_needs_an_owned_template_of_its_product() {
    let f = Fixture::new().await;
    let mut ask = ladder_call(&f, "2028-Q1", "2028-Q3");
    ask["side"] = json!("ASK");
    let result = execute(&f.context(), call("create_draft_ladder", ask.clone())).await;
    assert_eq!(
        result.content["message"],
        "Choose a supply template first: call list_my_supply_templates."
    );
    let (other_id, _) = other_product(&f);
    let mut refused = orders_that_are_not_templates(&f).await;
    let other = order_copy(&f, &format!("product_id='{other_id}'")).await;
    refused.push(("other product", other));
    refused.push(("unknown", Uuid::new_v4()));
    for (name, template) in refused {
        let mut args = ask.clone();
        args["template_order_id"] = json!(template.to_string());
        let result = execute(&f.context(), call("create_draft_ladder", args)).await;
        assert!(!result.ok, "{name}");
        assert_eq!(
            result.content,
            json!({
                "error_code": "INVALID_ARGUMENTS",
                "message": "Use a template_order_id from list_my_supply_templates for this market_product."
            }),
            "{name}"
        );
    }
    assert_eq!(f.count("drafts").await, 0);
    let mut owned = ask;
    owned["template_order_id"] = json!(f.order.to_string());
    let result = execute(&f.context(), call("create_draft_ladder", owned)).await;
    assert!(result.ok, "{:?}", result.content);
    assert_eq!(result.content["draft_count"], 3);
    assert_eq!(result.content["template_order_id"], f.order.to_string());
    let stored: Vec<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT side,template_order_id FROM public.order_drafts")
            .fetch_all(&f.admin)
            .await
            .unwrap();
    assert_eq!(stored.len(), 3);
    assert!(
        stored
            .iter()
            .all(|row| row.0 == "ASK" && row.1 == Some(f.order))
    );
}
