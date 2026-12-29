//! A bounded read of the same public table as the Forward Curve page.
//! No client-supplied price, chart text or private order detail enters the model.
use super::{ToolContext, ToolError};
use crate::desk::amounts::{money_text, parse_exact};
use crate::routes::curves_canonical::{curve_projection::default_windows, load_curve};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

/// The quarter that contains a `YYYY-MM` month, or `None` for another period.
pub(super) fn quarter_of(window: &str) -> Option<String> {
    let (year, month) = window.split_once('-')?;
    let month: u32 = month.parse().ok()?;
    Some(format!("{year}-Q{}", month.checked_sub(1)? / 3 + 1))
}

/// The curve column that shows a canonical period. The curve has spot, the
/// months left in this quarter and then whole quarters, so a later month is
/// read from its quarter.
pub(super) fn column(window: &str, now: DateTime<Utc>) -> Result<String, ToolError> {
    let columns = default_windows(now.date_naive(), false);
    if let Some(column) = [Some(window.to_owned()), quarter_of(window)]
        .into_iter()
        .flatten()
        .find(|period| columns.contains(period))
    {
        return Ok(column);
    }
    let last = columns.last().map_or("SPOT", String::as_str);
    Err(ToolError::invalid(format!(
        "The curve has no {window} column. It shows spot, the months left in this quarter and \
         quarters up to {last}. Ask which one to open."
    )))
}

/// Evidence for one curve column, as [`column`] returns it.
pub(super) async fn evidence(
    context: &ToolContext,
    product: &str,
    point: &str,
    window: &str,
) -> Result<Value, ToolError> {
    let point_id = context
        .app
        .policy
        .points
        .iter()
        .find(|p| p.name == point)
        .ok_or_else(|| ToolError::invalid("Unknown delivery point."))?
        .id
        .to_string();
    // Use the UTC horizon the workspace actually plots, including empty periods.
    let windows = default_windows(context.now.date_naive(), false);
    let query =
        json!({"shape":"table", "market_products":[product], "delivery_point_ids":[point_id]});
    let table = load_curve(&context.app, &query, context.now).await?;
    let row = table["rows"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|r| r["market_product"] == product && r["delivery_point_id"] == point_id)
        })
        .ok_or_else(ToolError::unavailable)?;
    summarize(row, &windows, window, &table["generated_at"]).ok_or_else(ToolError::unavailable)
}

fn mark(period: &str, cell: &Value) -> Value {
    json!({
        "availability_window":period,
        "mark_usd_per_mt":cell["primary_value"],
        "source_kind":cell["primary_source_kind"],
        "label":cell["public_source_label"],
        "demo_status":cell["demo_status"],
        "staleness_status":cell["staleness_status"],
        "observed_at":cell["observed_at"],
    })
}

// The public mark can come from a historical trade even when the visible
// quotes are demo-only. Book::selected chooses the real book first.
fn book_source(cell: &Value) -> &'static str {
    if cell["real_order_count"].as_i64().is_some_and(|n| n > 0) {
        "LIVE_ORDER"
    } else if cell["demo_order_count"].as_i64().is_some_and(|n| n > 0) {
        "DEMO_SEED"
    } else {
        "NO_DATA"
    }
}

fn difference(other: &Value, selected: &Value) -> Option<String> {
    if selected["staleness_status"] != "FRESH"
        || selected["observed_at"].is_null()
        || other["observed_at"].is_null()
        || !matches!(
            selected["primary_source_kind"].as_str(),
            Some("LIVE_ORDER" | "DEMO_SEED" | "BENCHMARK_REFERENCE" | "CONFIRMED_TRADE")
        )
        || [
            "primary_source_kind",
            "primary_signal_type",
            "demo_status",
            "staleness_status",
        ]
        .iter()
        .any(|k| selected[*k] != other[*k])
    {
        return None;
    }
    let price = |c: &Value| parse_exact(c["primary_value"].as_str()?);
    Some(money_text(price(other)?.checked_sub(price(selected)?)?))
}

fn summarize(row: &Value, windows: &[String], window: &str, as_of: &Value) -> Option<Value> {
    let i = windows.iter().position(|w| w == window)?;
    let cells = row.get("cells")?;
    let cell = cells.get(window)?;
    let mut selected = mark(window, cell);
    selected["book_source"] = json!(book_source(cell));
    selected["best_bid_usd_per_mt"] = cell["best_bid"].clone();
    selected["best_ask_usd_per_mt"] = cell["best_ask"].clone();
    selected["spread_usd_per_mt"] = cell["spread"].clone();

    // Sample spot, neighbors, the next quarter and the last marked period.
    // Do not interpolate a gap or treat a delivery premium as a historical move.
    let next_quarter = windows
        .iter()
        .enumerate()
        .skip(i + 1)
        .find(|(_, w)| w.contains("-Q"))
        .map(|(j, _)| j);
    let last_mark = windows
        .iter()
        .rposition(|w| cells[w.as_str()]["primary_value"].is_string());
    let mut comparisons = Vec::new();
    for (j, period) in windows.iter().enumerate() {
        if j == i
            || !(j == 0 || j.abs_diff(i) == 1 || Some(j) == next_quarter || Some(j) == last_mark)
        {
            continue;
        }
        let other = cells.get(period.as_str())?;
        let mut comparison = mark(period, other);
        comparison["vs_selected_usd_per_mt"] = json!(difference(other, cell));
        comparisons.push(comparison);
    }
    Some(json!({
        "market_product":row["market_product"],
        "delivery_point":row["delivery_point_name"],
        "availability_window":window,
        "as_of":as_of,
        "selected":selected,
        "comparison_periods":comparisons,
        "basis":"Sampled delivery periods at one snapshot, not a forecast. A mark is not a firm offer. Compare only supplied differences (other mark minus selected)."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curve_explains_spot_without_mixing_trade_and_quote_sources() {
        let cell = json!({"primary_value":"1105.00","primary_source_kind":"CONFIRMED_TRADE",
            "primary_signal_type":"CONFIRMED_TRADE","observed_at":"2026-12-05T00:00:00Z",
            "demo_status":"REAL_ONLY","staleness_status":"FRESH","demo_order_count":2,
            "best_bid":"1095.00","best_ask":"1115.00","spread":"20.00"});
        let mut later = cell.clone();
        later["primary_value"] = json!("1103.25");
        let row = json!({"market_product":"B30","delivery_point_name":"Dalian",
            "cells":{"SPOT":cell,"2026-12":later,"2027-Q1":{"primary_value":null}}});
        let windows = ["SPOT", "2026-12", "2027-Q1"].map(str::to_owned);
        let result = summarize(&row, &windows, "SPOT", &json!("2026-12-06T00:00:00Z")).unwrap();
        assert_eq!(result["selected"]["source_kind"], "CONFIRMED_TRADE");
        assert_eq!(result["selected"]["book_source"], "DEMO_SEED");
        assert_eq!(result["selected"]["best_bid_usd_per_mt"], "1095.00");
        assert_eq!(
            result["comparison_periods"][0]["vs_selected_usd_per_mt"],
            "-1.75"
        );
        assert!(result["comparison_periods"][1]["vs_selected_usd_per_mt"].is_null());
        assert!(summarize(&row, &windows, "2027-CAL", &Value::Null).is_none());
    }

    #[test]
    fn stale_or_differently_sourced_marks_do_not_get_a_delta() {
        let selected = json!({"primary_value":"1050.02","primary_source_kind":"DEMO_SEED",
            "primary_signal_type":"ORDERBOOK_BID","observed_at":"2026-12-05T00:00:00Z",
            "demo_status":"DEMO_ONLY","staleness_status":"FRESH"});
        for (field, value) in [
            ("staleness_status", "STALE"),
            ("primary_source_kind", "LIVE_ORDER"),
            ("primary_signal_type", "CONFIRMED_TRADE"),
            ("demo_status", "REAL_ONLY"),
        ] {
            let mut other = selected.clone();
            other[field] = json!(value);
            assert_eq!(difference(&other, &selected), None);
        }
    }
}
