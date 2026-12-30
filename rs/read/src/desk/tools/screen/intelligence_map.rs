//! Small, source-separated sample of the public Intelligence Map.
//! Map circles include every delivery period. Only the two explicitly marked
//! spot fields on the compact projection represent spot orders.
use super::{ScreenView, ToolContext, ToolError};
use crate::{MarketPolicy, routes::orderbook_map::load_map};
use serde_json::{Value, json};
use std::{cmp::Reverse, collections::BTreeSet};

pub(super) async fn evidence(context: &ToolContext, view: &ScreenView) -> Result<Value, ToolError> {
    let snapshot = load_map(&context.app, true)
        .await?
        .ok_or_else(ToolError::unavailable)?;
    let rows = snapshot["markets"]
        .as_array()
        .ok_or_else(ToolError::unavailable)?;
    let (product, port) = match view {
        ScreenView::Map {
            market_product,
            delivery_point,
            ..
        } => (market_product.as_deref(), delivery_point.as_deref()),
        _ => (None, None),
    };
    summarize(&context.app.policy, rows, product, port).ok_or_else(ToolError::unavailable)
}

// Compact map quantities arrive as e.g. "231e3". Give the voice model
// plain decimal tonnes so an exponent cannot be mistaken for a second number.
fn tonnes(value: &Value) -> Option<String> {
    use rust_decimal::Decimal;
    let text = value.as_str()?;
    let amount = Decimal::from_str_exact(text)
        .or_else(|_| Decimal::from_scientific(text))
        .ok()?;
    Some(crate::desk::amounts::plain_text(amount))
}

fn summarize(
    policy: &MarketPolicy,
    rows: &[Value],
    product: Option<&str>,
    port: Option<&str>,
) -> Option<Value> {
    let mut markets = Vec::new();
    let mut real_ports = BTreeSet::new();
    let mut demo_ports = BTreeSet::new();
    for row in rows {
        let code = row["market_product"].as_str()?;
        let point = row["delivery_point_name"].as_str()?;
        if product.is_some_and(|p| p != code)
            || port.is_some_and(|p| p != point)
            || !super::has_market(policy, code, point)
        {
            continue;
        }
        let orders = row["bid_order_count"]
            .as_u64()?
            .checked_add(row["ask_order_count"].as_u64()?)?;
        if orders == 0 {
            continue;
        }
        let demo = match row["evidence_class"].as_str()? {
            "REAL" => {
                real_ports.insert(point);
                false
            }
            "DEMO" => {
                demo_ports.insert(point);
                true
            }
            _ => return None,
        };
        markets.push(((demo, Reverse(orders), point, code), row));
    }
    // Preserve real activity even when the simulated book is much deeper.
    markets.sort_unstable_by_key(|(key, _)| *key);
    let sample: Vec<_> = markets.iter().take(8).map(|(_, row)| json!({
        "delivery_point":row["delivery_point_name"], "market_product":row["market_product"],
        "source":row["evidence_class"], "observed_at":row["observed_at"],
        "all_periods":{"bid_orders":row["bid_order_count"],"ask_orders":row["ask_order_count"],
            "bid_mt":tonnes(&row["bid_total_quantity"]),"ask_mt":tonnes(&row["ask_total_quantity"])},
        "spot_bid_usd_per_mt":row["spot_best_bid"], "spot_ask_usd_per_mt":row["spot_best_ask"]
    })).collect();
    Some(json!({
        "ports_with_live_orders":real_ports.len(), "ports_with_demo_orders":demo_ports.len(),
        "truncated":markets.len()>sample.len(), "markets":sample,
        "basis":"Open orders across all periods, filtered to the requested map. Port counts may overlap. Sample sorted by live first then order count. Only explicit spot fields are spot. Demo rows are simulated. Neither trades nor physical supply. Do not combine sides across sources."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_separates_sources_filters_ports_and_never_promotes_a_forward_ask_to_spot() {
        let policy = serde_json::from_str(include_str!(
            "../../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap();
        let row = |port: &str, source: &str, count: u64| {
            json!({
                "market_product":"BIO_ETHANOL","delivery_point_name":port,"evidence_class":source,
                "ask_min_price":"1010.00", "spot_best_ask":null, "bid_order_count":0,
                "ask_order_count":count, "ask_total_quantity":"231e3","delivery_point_id":"internal"
            })
        };
        let rows = [
            row("Singapore", "DEMO", 200),
            row("Shanghai", "REAL", 20),
            row("Singapore", "REAL", 1),
        ];
        let map = summarize(&policy, &rows, None, Some("Singapore")).unwrap();
        assert_eq!(map["ports_with_live_orders"], 1);
        assert_eq!(map["ports_with_demo_orders"], 1);
        assert_eq!(map["markets"][0]["source"], "REAL");
        assert_eq!(map["markets"][0]["all_periods"]["ask_orders"], 1);
        assert_eq!(map["markets"][0]["all_periods"]["ask_mt"], "231000");
        assert!(map["markets"][0]["spot_ask_usd_per_mt"].is_null());
        assert_eq!(map["markets"][1]["source"], "DEMO");
        assert!(!map.to_string().contains("internal"));
        assert!(!map.to_string().contains("1010.00"));
        assert_eq!(
            summarize(&policy, &rows, Some("B100"), None).unwrap()["markets"],
            json!([])
        );
        assert!(summarize(&policy, &[row("Shanghai", "UNKNOWN", 1)], None, None).is_none());
    }
}
