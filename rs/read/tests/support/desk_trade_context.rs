//! The last confirmed trade that a thin book reports: the requested port first,
//! then the nearest port, and never a quote or a party.
use super::*;
use verdaxis_read::desk::{audit::ActorMode, tools::dispatch};

/// Records a confirmed trade of 1,200 MT between the fixture organizations.
async fn trade(f: &Fixture, ask: Uuid, point: &str, window: &str, hours_ago: i32, price: &str) {
    let inserted = sqlx::query(
        "INSERT INTO public.trades
            (ask_order_id,buyer_id,seller_id,buyer_user_id,seller_user_id,initiator_org_id,initiated_by,
             quantity_mt,price_per_mt_usd,status,buyer_provenance,seller_provenance,
             product_id,product_name,fuel_type,fuel_grade,market_product,delivery_point_id,
             delivery_point_name,delivery_point_region,availability_window,created_at,confirmed_at)
         SELECT o.id,$2,$3,$4,$5,$2,'BUYER',1200,$6::numeric,'CONFIRMED','REAL','REAL',
             p.id,p.name,p.fuel_type,p.fuel_grade,$7,d.id,d.name,d.region,$8,
             now()-make_interval(hours => $9),now()-make_interval(hours => $9)
           FROM public.orderbook_orders o JOIN public.products p ON p.id=o.product_id
           JOIN public.delivery_points d ON d.name=$10
          WHERE o.id=$1",
    )
    .bind(ask)
    .bind(f.buyer_organization)
    .bind(f.supplier_organization)
    .bind(f.buyer)
    .bind(f.supplier)
    .bind(price)
    .bind(PRODUCT)
    .bind(window)
    .bind(hours_ago)
    .bind(point)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(inserted.rows_affected(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_thin_book_reports_the_last_local_trade_before_a_nearby_one() {
    // One live ask and no live bid, so each read asks for the last trade.
    let (f, ask) = desk_annual_brief::market().await;
    let read = async || {
        let context = desk_port_comparison::context(&f, ActorMode::Type);
        let slice = json!({"market_product":PRODUCT,"delivery_point":POINT,
            "availability_window":"SPOT"});
        let out = dispatch(&context, "get_market_slice", &slice.to_string()).await;
        assert!(!out.is_error(), "{out:?}");
        for party in [f.buyer_organization, f.supplier_organization, f.buyer] {
            assert!(!format!("{out:?}").contains(&party.to_string()));
        }
        out.content["trade_context"].clone()
    };

    let none = read().await;
    assert_eq!(none["requested_port"], POINT, "the read must succeed");
    assert_eq!(none["last_trade"], Value::Null);

    // Rotterdam traded later, but Shanghai is nearer to Singapore.
    trade(&f, ask, "Rotterdam", "SPOT", 1, "700").await;
    trade(&f, ask, "Shanghai", "SPOT", 24, "870").await;
    // Another period of the requested port is not comparable.
    trade(&f, ask, POINT, "2099-Q1", 2, "950").await;
    let nearby = read().await;
    assert_eq!(nearby["last_trade"]["delivery_point"], "Shanghai");
    assert_eq!(nearby["last_trade"]["price_usd_per_mt"], "870.00");
    assert_eq!(nearby["recent_local_trade"], false);
    assert!(nearby["distance_nm"].is_number());

    // A local trade comes first, even when it is older than the nearby one.
    trade(&f, ask, POINT, "SPOT", 24 * 8, "890").await;
    trade(&f, ask, POINT, "SPOT", 24 * 6, "900.10").await;
    let local = read().await;
    assert_eq!(local["last_trade"]["delivery_point"], POINT);
    assert_eq!(local["last_trade"]["quantity_mt"], "1200");
    assert_eq!(local["change_usd_per_mt"], "10.10");
    assert_eq!(local["recent_local_trade"], false);

    trade(&f, ask, POINT, "SPOT", 3, "895").await;
    let recent = read().await;
    assert_eq!(recent["recent_local_trade"], true);
    assert_eq!(recent["change_usd_per_mt"], "-5.10");
}
