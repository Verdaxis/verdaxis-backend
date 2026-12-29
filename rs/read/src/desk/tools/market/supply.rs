//! Aggregate the whole eligible ask book, before price pagination. A declaration
//! belongs to an offer, never to a fuel in general.
use super::*;

const SUPPLY: &str = r#", scoped AS (
    SELECT market_product, provenance::text AS source, remaining_quantity_mt,
           COALESCE((fame_terms->>'ci_gco2e_mj')::numeric, carbon_intensity_gco2_mj) AS ci
      FROM eligible_orders
     WHERE product_id = ANY($14::uuid[]) AND delivery_point_id = ANY($15::uuid[])
       AND (NOT $16::boolean OR (certification_declared AND length(btrim(certification_scheme)) > 0))
)
SELECT market_product, source, count(*) AS asks, sum(remaining_quantity_mt) AS tonnes,
       count(ci) AS declared, min(ci) AS low, max(ci) AS high
FROM scoped GROUP BY market_product, source"#;

struct Supply {
    product: String,
    source: String,
    asks: i64,
    tonnes: Decimal,
    declared: i64,
    low: Option<Decimal>,
    high: Option<Decimal>,
}

fn summary(products: &[String], source: &str, rows: &[Supply]) -> Value {
    let matched = |product: &String| {
        rows.iter()
            .find(|r| r.source == source && r.product == *product)
    };
    let totals: Vec<_> = products
        .iter()
        .map(|product| {
            let row = matched(product);
            json!({
                "product":product,
                "asks":row.map_or(0, |r| r.asks),
                "listed_mt":amounts::plain_text(row.map_or(Decimal::ZERO, |r| r.tonnes)),
                "asks_with_declared_ci":row.map_or(0, |r| r.declared),
                "min_ci":row.and_then(|r| r.low).map(amounts::plain_text),
                "max_ci":row.and_then(|r| r.high).map(amounts::plain_text),
            })
        })
        .collect();
    let difference = match products {
        [a, b] => matched(a)
            .and_then(|r| r.low)
            .zip(matched(b).and_then(|r| r.low))
            .and_then(|(x, y)| x.checked_sub(y))
            .map(amounts::plain_text),
        _ => None,
    };
    json!({"totals":totals,"first_minus_second_min_ci":difference})
}

pub(super) async fn read(
    context: &ToolContext,
    args: FindOffersArguments,
) -> Result<ToolOutput, ToolError> {
    if args.limit.is_some() {
        return Err(ToolError::invalid(
            "Omit limit for whole-book supply or CI totals.",
        ));
    }
    let search = args.search(&context.app.policy, context.now)?;
    let mut products = vec![args.market_product.clone()];
    let mut ids = vec![search.product_id];
    if let Some(code) = args.compare_ci_with.clone() {
        if code == args.market_product || args.delivery_points.as_ref().map(Vec::len) != Some(1) {
            return Err(ToolError::invalid(
                "Compare two different products at one named port.",
            ));
        }
        let second = FindOffersArguments {
            market_product: code.clone(),
            ..args
        }
        .search(&context.app.policy, context.now)?;
        if second.points.is_empty() {
            return Err(ToolError::invalid(
                "Second product unavailable at that port.",
            ));
        }
        products.push(code);
        ids.push(second.product_id);
    }
    if search.points.is_empty() {
        return Err(ToolError::invalid("No catalog lanes match that scope."));
    }
    let points: Vec<_> = search.points.iter().map(|(id, _)| *id).collect();
    let certified = search.certified_only;
    let window = search.window.clone();
    let now = context.now;
    let app = context.app.clone();
    let rows = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            let sql = order_query_sql(SUPPLY);
            let filters = PublicOrderFilters {
                side: Some("ASK"),
                availability_window: Some(&window),
                ..Default::default()
            };
            let rows = bind_order_query(
                &sql,
                &app.policy,
                &VisibilityClock::at(now),
                &app.config,
                &filters,
            )
            .map_err(|_| ApiError::internal())?
            .bind(ids)
            .bind(points)
            .bind(certified)
            .fetch_all(conn)
            .await
            .map_err(|_| ApiError::database())?;
            rows.iter()
                .map(|r| {
                    Ok(Supply {
                        product: r.try_get("market_product")?,
                        source: r.try_get("source")?,
                        asks: r.try_get("asks")?,
                        tonnes: r.try_get("tonnes")?,
                        declared: r.try_get("declared")?,
                        low: r.try_get("low")?,
                        high: r.try_get("high")?,
                    })
                })
                .collect::<Result<Vec<_>, sqlx::Error>>()
                .map_err(|_| ApiError::internal())
        })
    })
    .await?;
    Ok(ToolOutput::content(json!({"supply_summary":{
        "as_of":now,"availability_window":search.window,"certified_only":certified,
        "ports":search.points.iter().map(|(_,name)| name).collect::<Vec<_>>(),
        "live":summary(&products,"REAL",&rows),
        "simulated":summary(&products,"DEMO",&rows),
        "basis":"Remaining tonnes on public asks, not guaranteed capacity. CI in gCO2e/MJ as declared, not verified. Compare only supplied differences of minimum declarations. Missing CI is unknown."
    }})))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(product: &str, source: &str, ci: Option<i64>) -> Supply {
        Supply {
            product: product.into(),
            source: source.into(),
            asks: 1,
            tonnes: Decimal::from(300),
            declared: i64::from(ci.is_some()),
            low: ci.map(Decimal::from),
            high: ci.map(Decimal::from),
        }
    }
    #[test]
    fn never_fill_missing_real_ci_with_demo_or_zero() {
        let products = ["a".into(), "b".into()];
        let rows = [
            row("a", "REAL", Some(20)),
            row("b", "REAL", None),
            row("b", "DEMO", Some(9)),
        ];
        let live = summary(&products, "REAL", &rows);
        assert!(live["first_minus_second_min_ci"].is_null());
        assert_eq!(live["totals"][1]["listed_mt"], "300");
        assert_eq!(live["totals"][1]["asks_with_declared_ci"], 0);
        assert_eq!(
            summary(&products, "DEMO", &rows)["totals"][0]["listed_mt"],
            "0"
        );
    }
    #[test]
    fn ci_difference_follows_request_order() {
        let rows = [row("a", "REAL", Some(14)), row("b", "REAL", Some(21))];
        for (a, b, gap) in [("a", "b", "-7"), ("b", "a", "7")] {
            assert_eq!(
                summary(&[a.into(), b.into()], "REAL", &rows)["first_minus_second_min_ci"],
                gap
            );
        }
    }
}
