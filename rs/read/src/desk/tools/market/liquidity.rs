//! Historical context for a thin book. Never enters executable levels or cards.
use super::*;
use std::sync::LazyLock;

const DAYS: i64 = 5;
/// The answer waits no longer than this for the optional trade context.
const READ_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);
// Probe the snapshot aggregation index in sea-distance order, stopping
// after two prints. Keep only those two rows for the final deterministic sort.
// $7 is the ordered catalog lane list, $8 the code of product $4.
const LAST_PRINTS: &str = ", chosen AS (
    SELECT priority, p.*
    FROM unnest($7::uuid[]) WITH ORDINALITY AS ports(port_id, priority)
    CROSS JOIN LATERAL (
        SELECT delivery_point_name, confirmed_at, quantity_mt, price_per_mt_usd, id
        FROM eligible_trades
        WHERE buyer_provenance = 'REAL' AND seller_provenance = 'REAL'
          AND product_id = $4 AND market_product = $8 AND delivery_point_id = ports.port_id
          AND availability_window = $6 AND confirmed_at < $3
        ORDER BY confirmed_at DESC, id DESC LIMIT 2
    ) p ORDER BY ports.priority LIMIT 2
)
SELECT delivery_point_name, confirmed_at, quantity_mt, price_per_mt_usd
FROM chosen ORDER BY priority, confirmed_at DESC, id DESC";

#[derive(Deserialize)]
struct Route {
    from_port: String,
    to_port: String,
    distance_nm: String,
    route: String,
}

fn distance(a: &str, b: &str) -> Option<u32> {
    static ROUTES: LazyLock<Vec<Route>> = LazyLock::new(|| {
        #[derive(Deserialize)]
        struct Table {
            routes: Vec<Route>,
        }
        serde_json::from_str::<Table>(include_str!(
            "../../../../../../deploy/rust/sea-distances.json"
        ))
        .expect("checked sea distance table")
        .routes
    });
    if a == b {
        return Some(0);
    }
    ROUTES
        .iter()
        .find(|r| {
            r.route == "DEFAULT"
                && ((r.from_port == a && r.to_port == b) || (r.from_port == b && r.to_port == a))
        })?
        .distance_nm
        .parse()
        .ok()
}

struct Print {
    point: String,
    at: DateTime<Utc>,
    quantity: Decimal,
    price: Decimal,
}

impl Print {
    fn evidence(&self) -> Value {
        json!({"delivery_point":self.point, "confirmed_at":self.at,
            "quantity_mt":amounts::plain_text(self.quantity),
            "price_usd_per_mt":amounts::money_text(self.price)})
    }
}

fn summary(port: &str, now: DateTime<Utc>, prints: &[Print]) -> Value {
    let last = prints.first();
    // With only one local match, the second row can be an entirely different port.
    // A UUID tie-breaker is not evidence of which simultaneous fill came first.
    let previous = prints
        .get(1)
        .filter(|p| p.point == prints[0].point && p.at < prints[0].at);
    let mut facts = json!({
        "basis":"Historical confirmed non-demo trades for this product and delivery window. Not quotes.",
        "requested_port":port, "as_of":now, "lookback_days":DAYS,
        "recent_local_trade":last.is_some_and(|p| p.point == port && p.at >= now - Duration::days(DAYS)),
        "last_trade":last.map(Print::evidence),
    });
    if let Some(p) = last.filter(|p| p.point != port) {
        facts["distance_nm"] = json!(distance(port, &p.point));
        facts["basis"] = json!(
            "No local confirmed trade. Historical non-demo trades at the nearest catalog port with a known sea distance and a match for this product and window. Not local prices or quotes."
        );
    }
    if let (Some(last), Some(previous)) = (last, previous) {
        facts["previous_trade"] = previous.evidence();
        facts["change_usd_per_mt"] = json!(
            last.price
                .checked_sub(previous.price)
                .map(amounts::money_text)
        );
    }
    facts
}

/// Rank the requested port first regardless of age. A nearby port is only a
/// fallback when the local slice has no evidence at all. No party data leaves SQL.
pub(in crate::desk::tools) async fn attach(
    context: &ToolContext,
    product: &str,
    port: &str,
    window: &str,
    content: &mut Value,
) {
    let policy = context.app.policy.clone();
    let Some(product) = policy.products.iter().find(|p| p.code == product) else {
        return;
    };
    let id = product.id;
    let code = product.code.clone();
    let mut points: Vec<_> = policy
        .points
        .iter()
        .filter(|p| product.lanes.contains(&p.id))
        .filter_map(|p| Some((distance(port, &p.name)?, p.id)))
        .collect();
    points.sort_unstable();
    if !matches!(points.first(), Some((0, _))) {
        return;
    }
    let ports: Vec<_> = points.into_iter().map(|(_, id)| id).collect();
    let window = window.to_owned();
    let now = context.now;
    let result = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            let sql = trade_query_sql(LAST_PRINTS);
            let filters = TradeEvidenceFilters {
                confirmed_before: Some(now),
                product_id: Some(id),
                availability_window: Some(&window),
                ..Default::default()
            };
            let rows = bind_trade_query(&sql, &policy, &filters)
                .map_err(|_| ApiError::internal())?
                .bind(ports)
                .bind(code)
                .fetch_all(conn)
                .await
                .map_err(|_| ApiError::database())?;
            rows.iter()
                .map(|r| {
                    Ok(Print {
                        point: r.try_get("delivery_point_name")?,
                        at: r.try_get("confirmed_at")?,
                        quantity: r.try_get("quantity_mt")?,
                        price: r.try_get("price_per_mt_usd")?,
                    })
                })
                .collect::<Result<Vec<_>, sqlx::Error>>()
                .map_err(|_| ApiError::internal())
        })
    });
    // A failed tape read is not evidence of inactivity. Preserve the book, and
    // log the failure, because the answer gives no sign of it.
    match tokio::time::timeout(READ_LIMIT, result).await {
        Ok(Ok(prints)) => content["trade_context"] = summary(port, now, &prints),
        Ok(Err(error)) => {
            tracing::warn!(
                status = error.status.as_u16(),
                "desk last-trade read failed"
            );
        }
        Err(_) => tracing::warn!("desk last-trade read timed out"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn trade(port: &str, days: i64, cents: i64) -> Print {
        Print {
            point: port.to_owned(),
            at: DateTime::from_timestamp(1800000000, 0).unwrap() - Duration::days(days),
            quantity: Decimal::new(12505, 1),
            price: Decimal::new(cents, 2),
        }
    }

    #[test]
    fn trade_context_keeps_dates_exact_changes_and_the_five_day_boundary() {
        let now = trade("Shanghai", 0, 0).at;
        let facts = summary(
            "Shanghai",
            now,
            &[trade("Shanghai", 5, 81001), trade("Shanghai", 8, 81200)],
        );
        assert_eq!(facts["recent_local_trade"], true);
        assert_eq!(facts["last_trade"]["quantity_mt"], "1250.5");
        assert_eq!(facts["last_trade"]["price_usd_per_mt"], "810.01");
        assert_eq!(facts["change_usd_per_mt"], "-1.99");
        assert_eq!(facts["previous_trade"]["price_usd_per_mt"], "812.00");
        let old = summary(
            "Shanghai",
            now,
            &[trade("Shanghai", 6, 90000), trade("Shanghai", 9, 89999)],
        );
        assert_eq!(old["recent_local_trade"], false);
        assert_eq!(old["change_usd_per_mt"], "0.01");
    }

    #[test]
    fn no_comparison_for_empty_simultaneous_or_cross_port_trades() {
        let now = trade("Shanghai", 0, 0).at;
        for rows in [
            vec![],
            vec![trade("Shanghai", 9, 80000), trade("Busan", 1, 70000)],
            vec![trade("Shanghai", 9, 80000), trade("Shanghai", 9, 70000)],
        ] {
            let facts = summary("Shanghai", now, &rows);
            assert_eq!(facts["recent_local_trade"], false);
            assert!(facts.get("change_usd_per_mt").is_none());
            assert_eq!(facts["last_trade"].is_null(), rows.is_empty());
        }
        let nearby = summary("Shanghai", now, &[trade("Busan", 1, 80000)]);
        assert_eq!(nearby["recent_local_trade"], false);
        assert_eq!(nearby["distance_nm"], 470);
        assert_eq!(nearby["last_trade"]["delivery_point"], "Busan");
        assert_eq!(distance("Shanghai", "Unknown"), None);
        assert_eq!(distance("Shanghai", "Shanghai"), Some(0));
    }
}
