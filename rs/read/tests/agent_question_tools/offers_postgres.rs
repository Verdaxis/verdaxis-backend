//! find_offers and compare_slices against the disposable database. Loaded from
//! agent_tools_postgres.rs, so run_agent_tools.sh selects these cases.
use super::{Fixture, call};
use serde_json::{Value, json};
use uuid::Uuid;
use verdaxis_read::agent::tools::{ToolProvenance, ToolResult, execute};

/// A month far from today, so the fixture's own SPOT ask is in no search here.
const WINDOW: &str = "2028-02";

/// A copy of the fixture's ask with new terms. The copy keeps the owner, the
/// organization and the quality declarations of the fixture ask.
const INSERT_ASK: &str = "INSERT INTO public.orderbook_orders
    (id,organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,side,product_id,
     delivery_point_id,inventory_item_id,quantity_mt,remaining_quantity_mt,price_per_mt_usd,availability_window,
     status,off_spec,certification_declared,certification_scheme,specification_standard,msds_available,
     carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,created_at)
    SELECT $2,organization_id,owner_user_id,created_by_actor_user_id,creation_method,provenance,side,product_id,
     $3,inventory_item_id,$6::numeric,$6::numeric,$5::numeric,$4,
     'OPEN',off_spec,certification_declared,$7::text,specification_standard,msds_available,
     carbon_intensity_gco2_mj,carbon_intensity_method,feedstock,origin,now()
    FROM public.orderbook_orders WHERE id=$1";

struct Ask {
    point: &'static str,
    price: &'static str,
    quantity: &'static str,
    scheme: Option<&'static str>,
}

const fn certified_ask(point: &'static str, price: &'static str, quantity: &'static str) -> Ask {
    Ask {
        point,
        price,
        quantity,
        scheme: Some("ISCC EU"),
    }
}

/// Insert the asks in one transaction and return their order IDs.
async fn insert_asks(f: &Fixture, asks: &[Ask]) -> Vec<Uuid> {
    let mut tx = f.admin.begin_with("BEGIN READ WRITE").await.unwrap();
    let mut ids = Vec::new();
    for ask in asks {
        let point_id = f
            .state
            .policy
            .points
            .iter()
            .find(|point| point.name == ask.point)
            .unwrap()
            .id;
        let id = Uuid::new_v4();
        sqlx::query(INSERT_ASK)
            .bind(f.order)
            .bind(id)
            .bind(point_id)
            .bind(WINDOW)
            .bind(ask.price)
            .bind(ask.quantity)
            .bind(ask.scheme)
            .execute(&mut *tx)
            .await
            .unwrap();
        ids.push(id);
    }
    tx.commit().await.unwrap();
    ids
}

async fn find_offers(f: &Fixture, search: Value) -> ToolResult {
    let mut arguments = json!({"market_product": f.product, "availability_window": WINDOW});
    for (key, value) in search.as_object().unwrap() {
        arguments[key] = value.clone();
    }
    let result = execute(&f.context(), call("find_offers", arguments)).await;
    assert!(result.ok, "{:?}", result.content);
    result
}

async fn compare(f: &Fixture, point_a: &str, point_b: &str) -> ToolResult {
    let arguments = json!({
        "market_product": f.product,
        "availability_window": WINDOW,
        "delivery_point_a": point_a,
        "delivery_point_b": point_b,
    });
    let result = execute(&f.context(), call("compare_slices", arguments)).await;
    assert!(result.ok, "{:?}", result.content);
    result
}

fn offer(point: &str, price: &str, quantity: &str) -> Value {
    json!({
        "delivery_point": point,
        "price_usd_per_mt": price,
        "quantity_mt": quantity,
        "certification_scheme": "ISCC EU",
        "certified": true,
        "data": "LIVE",
    })
}

fn missing(result: &ToolResult) -> Vec<&str> {
    result.content["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn find_offers_sorts_asks_marks_the_cheapest_and_hides_owners() {
    let f = Fixture::new().await;
    let ids = insert_asks(
        &f,
        &[
            certified_ask("Singapore", "1102.50", "300"),
            certified_ask("Rotterdam", "1098.00", "500"),
            certified_ask("Singapore", "1098.00", "200"),
            certified_ask("Houston", "900.00", "100"),
        ],
    )
    .await;
    let result = find_offers(&f, json!({"delivery_points": ["Rotterdam", "Singapore"]})).await;
    let offers = [
        offer("Singapore", "1098", "200"),
        offer("Rotterdam", "1098", "500"),
        offer("Singapore", "1102.5", "300"),
    ];
    assert_eq!(
        result.content,
        json!({
            "market_product": f.product,
            "availability_window": WINDOW,
            "searched_delivery_points": ["Singapore", "Rotterdam"],
            "region_alias": null,
            "offers": offers,
            "cheapest": offers[0],
            "offer_count": 3,
            "truncated": false,
        })
    );
    assert_eq!(result.provenance, ToolProvenance::Live);
    let text = result.content.to_string();
    for private in ids.iter().chain([&f.order, &f.organization, &f.user]) {
        assert!(!text.contains(&private.to_string()));
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn find_offers_certified_only_drops_an_ask_without_a_scheme() {
    let f = Fixture::new().await;
    let unnamed_scheme = Ask {
        point: "Singapore",
        price: "900.00",
        quantity: "100",
        scheme: None,
    };
    insert_asks(
        &f,
        &[unnamed_scheme, certified_ask("Singapore", "1000.00", "100")],
    )
    .await;
    let certified = json!([offer("Singapore", "1000", "100")]);
    let search = json!({"delivery_points": ["Singapore"], "certified_only": true});
    let result = find_offers(&f, search).await;
    assert_eq!(result.content["offers"], certified);
    assert_eq!(result.content["offer_count"], 1);
    // The public order book hides an ask without a scheme, so find_offers never shows it.
    let every_ask = find_offers(&f, json!({"delivery_points": ["Singapore"]})).await;
    assert_eq!(every_ask.content["offers"], certified);
    assert_eq!(every_ask.content["offer_count"], 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn find_offers_counts_every_match_and_returns_at_most_limit() {
    let f = Fixture::new().await;
    insert_asks(
        &f,
        &[
            certified_ask("Singapore", "1002.00", "100"),
            certified_ask("Singapore", "1001.00", "100"),
            certified_ask("Singapore", "1003.00", "100"),
        ],
    )
    .await;
    let limited = find_offers(&f, json!({"delivery_points": ["Singapore"], "limit": 2})).await;
    let cheapest = offer("Singapore", "1001", "100");
    assert_eq!(
        limited.content["offers"],
        json!([cheapest, offer("Singapore", "1002", "100")])
    );
    assert_eq!(limited.content["cheapest"], cheapest);
    assert_eq!(limited.content["offer_count"], 3);
    assert_eq!(limited.content["truncated"], true);
    let all = find_offers(&f, json!({"delivery_points": ["Singapore"]})).await;
    assert_eq!(all.content["offers"].as_array().unwrap().len(), 3);
    assert_eq!(all.content["offer_count"], 3);
    assert_eq!(all.content["truncated"], false);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn find_offers_region_ara_searches_rotterdam() {
    let f = Fixture::new().await;
    insert_asks(
        &f,
        &[
            certified_ask("Rotterdam", "1098.00", "500"),
            certified_ask("Singapore", "1000.00", "100"),
        ],
    )
    .await;
    let ara = find_offers(&f, json!({"region": "ARA"})).await;
    let rotterdam = offer("Rotterdam", "1098", "500");
    assert_eq!(
        ara.content,
        json!({
            "market_product": f.product,
            "availability_window": WINDOW,
            "searched_delivery_points": ["Rotterdam"],
            "region_alias": "ARA",
            "offers": [rotterdam],
            "cheapest": rotterdam,
            "offer_count": 1,
            "truncated": false,
        })
    );
    let asia = find_offers(&f, json!({"region": "Asia"})).await;
    assert_eq!(
        asia.content["searched_delivery_points"],
        json!(["Dalian", "Busan", "Shanghai", "Singapore"])
    );
    assert!(asia.content["region_alias"].is_null());
    assert_eq!(
        asia.content["offers"],
        json!([offer("Singapore", "1000", "100")])
    );
    let empty = find_offers(&f, json!({"delivery_points": ["Santos"]})).await;
    assert_eq!(empty.content["offers"], json!([]));
    assert!(empty.content["cheapest"].is_null());
    assert_eq!(empty.content["offer_count"], 0);
    assert_eq!(empty.content["truncated"], false);
    assert_eq!(empty.provenance, ToolProvenance::Calculated);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL runner"]
async fn compare_slices_gives_exact_differences_and_lists_missing_prices() {
    let f = Fixture::new().await;
    insert_asks(
        &f,
        &[
            certified_ask("Singapore", "1102.50", "100"),
            certified_ask("Rotterdam", "1098.00", "100"),
        ],
    )
    .await;
    let both = compare(&f, "Singapore", "Rotterdam").await;
    let difference = &both.content["difference_b_minus_a_usd_per_mt"];
    assert_eq!(difference["best_ask"], "-4.5");
    assert!(difference["best_bid"].is_null());
    assert_eq!(both.content["a"]["delivery_point"], "Singapore");
    assert_eq!(both.content["b"]["delivery_point"], "Rotterdam");
    assert_eq!(both.provenance, ToolProvenance::Live);
    let names = missing(&both);
    assert!(names.contains(&"a.best_bid") && names.contains(&"b.best_bid"));
    assert!(!names.contains(&"a.best_ask") && !names.contains(&"b.best_ask"));
    assert_benchmark_rule(&both);

    let one_empty = compare(&f, "Singapore", "Houston").await;
    let difference = &one_empty.content["difference_b_minus_a_usd_per_mt"];
    assert!(difference["best_ask"].is_null());
    assert!(difference["best_bid"].is_null());
    let names = missing(&one_empty);
    for name in ["a.best_bid", "b.best_bid", "b.best_ask"] {
        assert!(names.contains(&name), "{name}");
    }
    assert!(!names.contains(&"a.best_ask"));
    assert_benchmark_rule(&one_empty);
}

/// A benchmark difference is null exactly when one of the two benchmarks is missing.
fn assert_benchmark_rule(result: &ToolResult) {
    let names = missing(result);
    let one_missing = names.contains(&"a.benchmark") || names.contains(&"b.benchmark");
    let difference = &result.content["difference_b_minus_a_usd_per_mt"]["benchmark"];
    assert_eq!(difference.is_null(), one_missing, "{:?}", result.content);
}
