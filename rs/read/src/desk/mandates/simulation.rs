//! Read-only evaluation. No reservations, proposal writes or order calls.
use super::*;
use crate::desk::{
    confirm::UNRESOLVED_RESERVATION,
    policy::{self, EngineGates, MandateDecision, MandateUsage, Opportunity},
    profile::{self, EffectiveLimits},
    routes,
};
use crate::market::visibility::{TradeEvidenceFilters, bind_trade_query, trade_query_sql};
use std::collections::{HashMap, VecDeque};

pub(super) const PATH: &str = "/api/desk/mandates/simulate";

// Count commitments, not fills. Cancelled submissions do not restore authority.
// As in policy::read_usage, a crashed worker's open reservation remains held.
pub(super) async fn attach_progress(
    conn: &mut PgConnection,
    actor: &DeskActor,
    rows: &[StoredMandate],
    values: &mut [Value],
) -> Result<(), ApiError> {
    let ids: Vec<_> = rows
        .iter()
        .filter(|m| m.rules.get("accumulation").is_some())
        .map(|m| m.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "SELECT p.executed_by_mandate_id, sum(p.quantity_mt) FROM public.desk_proposals p
        WHERE p.user_id=$1 AND p.organization_id=$2 AND p.executed_by_mandate_id=ANY($3)
        AND (p.status IN ('confirmed','auto_executed') OR p.order_id IS NOT NULL
          OR (p.status='pending' AND (p.expires_at IS NULL OR p.expires_at>clock_timestamp()))
          OR (p.status='pending' AND EXISTS (SELECT 1 FROM public.orderbook_orders k
           WHERE k.idempotency_operation='order.create' AND k.idempotency_key='desk-proposal-' || p.id::text
           AND k.organization_id=p.organization_id AND k.owner_user_id=p.user_id AND k.created_by_actor_user_id=p.user_id))
          OR {UNRESOLVED_RESERVATION}) GROUP BY p.executed_by_mandate_id"
    );
    let totals: HashMap<Uuid, Decimal> =
        sqlx::query_as::<_, (Uuid, Decimal)>(sqlx::AssertSqlSafe(sql))
            .bind(actor.user_id)
            .bind(actor.organization_id)
            .bind(&ids)
            .fetch_all(conn)
            .await
            .map_err(|_| ApiError::database())?
            .into_iter()
            .collect();
    for (row, value) in rows.iter().zip(values) {
        if row.rules.get("accumulation").is_some() {
            value["committed_qty_mt"] = json!(amounts::plain_text(
                totals.get(&row.id).copied().unwrap_or_default()
            ));
        }
    }
    Ok(())
}

struct Sample {
    at: DateTime<Utc>,
    price: Decimal,
    quantity: Decimal,
}
struct Scenario {
    mandate: StoredMandate,
    plan: Accumulation,
    limits: EffectiveLimits,
    history: Vec<Sample>,
    shift: Duration,
}

async fn scenario(
    tx: &mut AuthenticatedTransaction<'_>,
    input: Result<MandateInput, ApiError>,
    policy: Arc<MarketPolicy>,
    enabled: bool,
) -> Result<Scenario, ApiError> {
    let actor = desk_actor(tx)?;
    require_proactive(enabled)?;
    let conn = tx.connection();
    profile::ensure_not_paused(conn, &actor).await?;
    let input = input?;
    let now = Utc::now();
    let terms = input.validate(actor.role, &policy, now)?;
    let plan = accumulation(&input.rules)?
        .ok_or_else(|| invalid_request("Supply a buyer accumulation plan."))?;
    let limits = profile::effective_limits(conn, actor.user_id, actor.organization_id).await?;
    // Translate the preceding interval by whole days so UTC resets align.
    let shift = Duration::days((terms.expires_at.date_naive() - now.date_naive()).num_days() + 1);
    let filters = TradeEvidenceFilters {
        confirmed_since: Some(now - shift),
        confirmed_before: Some(terms.expires_at - shift),
        product_id: Some(
            policy
                .products
                .iter()
                .find(|p| p.code == terms.market_product)
                .ok_or_else(ApiError::internal)?
                .id,
        ),
        delivery_point_id: Some(
            policy
                .points
                .iter()
                .find(|p| p.name == terms.delivery_point)
                .ok_or_else(ApiError::internal)?
                .id,
        ),
        availability_window: Some(policy::MANDATE_WINDOW),
        ..Default::default()
    };
    let sql = trade_query_sql(
        "SELECT confirmed_at, price_per_mt_usd, quantity_mt FROM eligible_trades
        WHERE buyer_provenance='REAL' AND seller_provenance='REAL' AND market_product=$7
        AND product_id=$4 AND delivery_point_id=$5 AND availability_window=$6
        AND confirmed_at >= $2 AND confirmed_at < $3 ORDER BY confirmed_at,id LIMIT 501",
    );
    let history = bind_trade_query(&sql, &policy, &filters)
        .map_err(|_| ApiError::internal())?
        .bind(&terms.market_product)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::database())?
        .iter()
        .map(|row| {
            Ok(Sample {
                at: row.try_get("confirmed_at")?,
                price: row.try_get("price_per_mt_usd")?,
                quantity: row.try_get("quantity_mt")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(|_| ApiError::internal())?;
    let mandate = StoredMandate {
        id: Uuid::nil(),
        user_id: actor.user_id,
        organization_id: actor.organization_id,
        kind: terms.kind,
        label: terms.label,
        rules: input.rules,
        max_order_qty: terms.max_order_qty,
        max_daily_qty: terms.max_daily_qty,
        max_price: terms.max_price,
        spread_over_index: terms.spread_over_index,
        last_look_threshold: terms.last_look_threshold,
        expires_at: terms.expires_at,
        stored_status: MandateStatus::Active,
        past_expiry: false,
        terms_digest: String::new(),
        created_at: now,
        updated_at: now,
    };
    Ok(Scenario {
        mandate,
        plan,
        limits,
        history,
        shift,
    })
}

impl Scenario {
    // Simulate clean account gates. The execution path always checks actual gates.
    fn evaluate(
        &self,
        op: &Opportunity,
        usage: &MandateUsage,
        at: DateTime<Utc>,
    ) -> MandateDecision {
        policy::decide_mandate(
            DeskRole::Buyer,
            &self.mandate,
            op,
            usage,
            &self.limits,
            &EngineGates {
                proactive_enabled: true,
                paused: false,
                kyc_gate_enabled: false,
                kyc_approved: false,
            },
            at,
        )
    }
    fn preview(&self, book: policy::MarketSnapshot) -> Value {
        let m = &self.mandate;
        let now = m.created_at;
        let current = book
            .opportunity(m.kind)
            .map(|op| self.evaluate(&op, &MandateUsage::default(), now));
        let (action, quantity, reason) = match current {
            Some(MandateDecision::Execute { quantity, .. }) => ("execute", quantity, None),
            Some(MandateDecision::LastLook { quantity, .. }) => ("last_look", quantity, None),
            Some(MandateDecision::Skip(reason)) => ("skip", Decimal::ZERO, Some(reason.as_str())),
            None => ("skip", Decimal::ZERO, Some("no_real_ask")),
        };
        let mut usage = MandateUsage::default();
        let mut hour = VecDeque::new();
        let mut date = now.date_naive();
        let mut orders = 0;
        let mut reviews = 0;
        for sample in self.history.iter().take(500) {
            let at = sample.at + self.shift;
            if at.date_naive() != date {
                date = at.date_naive();
                usage.reserved_today_mt = Decimal::ZERO;
            }
            while hour.front().is_some_and(|t| *t <= at - Duration::hours(1)) {
                hour.pop_front();
            }
            usage.orders_last_hour = hour.len() as i64;
            let op = Opportunity {
                market_product: book.market_product.clone(),
                delivery_point: book.delivery_point.clone(),
                availability_window: book.availability_window.clone(),
                price: sample.price,
                quantity: sample.quantity,
                index_price: book.index_price,
                minimum_lot: book.minimum_lot,
            };
            let size = match self.evaluate(&op, &usage, at) {
                MandateDecision::Skip(_) => continue,
                MandateDecision::LastLook { quantity, .. } => {
                    reviews += 1;
                    quantity
                }
                MandateDecision::Execute { quantity, .. } => quantity,
            };
            orders += 1;
            hour.push_back(at);
            usage.committed_mt += size;
            usage.reserved_today_mt += size;
        }
        json!({"action":action,"quantity_mt":amounts::plain_text(quantity),"reason":reason,
            "as_of":now,"minimum_lot_mt":amounts::plain_text(book.minimum_lot),
            "released_mt":amounts::plain_text(policy::allocation(&self.plan,now,m.expires_at,now)),
            "index_usd":book.index_price.map(amounts::plain_text),
            "replay":{"samples":self.history.len().min(500),"truncated":self.history.len()>500,
                "from":now-self.shift,"until":m.expires_at-self.shift,
                "orders":orders,"reviews":reviews,"quantity_mt":amounts::plain_text(usage.committed_mt)}})
    }
}

pub(super) async fn preview(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let input = routes::body::<MandateInput>(request).await;
    let policy = runtime.app.policy.clone();
    let enabled = runtime.app.config.phase2.desk.proactive_enabled
        && runtime.app.config.phase2.desk.accumulation_enabled;
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        PATH,
        Gate::ActiveTrader,
        move |tx| Box::pin(scenario(tx, input, policy, enabled)),
    )
    .await;
    let scenario = match result {
        Ok(s) => s,
        Err(error) => return error,
    };
    let m = &scenario.mandate;
    let result = policy::read_market(
        &runtime.app,
        m.market_product(),
        m.delivery_point(),
        m.created_at,
    )
    .await
    .map(|book| scenario.preview(book))
    .map_err(routes::api_response);
    let mut response = routes::respond(result);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_uses_the_same_limits_and_never_counts_a_demo_offer() {
        let now = "2027-01-01T01:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let shift = Duration::days(2);
        let rules = json!({"market_product":"BIO_METHANOL","delivery_point":"Singapore",
            "accumulation":{"target_mt":"1000","participation_pct":"20","pacing":"even"}});
        let scenario = Scenario {
            plan: accumulation(&rules).unwrap().unwrap(),
            shift,
            limits: EffectiveLimits::default(),
            mandate: StoredMandate {
                id: Uuid::nil(),
                user_id: Uuid::nil(),
                organization_id: Uuid::nil(),
                kind: MandateKind::BuyerMandate,
                label: "Check".into(),
                rules,
                max_order_qty: Decimal::from(500),
                max_daily_qty: Decimal::from(500),
                max_price: Some(Decimal::from(900)),
                spread_over_index: Some(Decimal::from(5)),
                last_look_threshold: Some(Decimal::from(200)),
                expires_at: now + Duration::hours(46),
                stored_status: MandateStatus::Active,
                past_expiry: false,
                terms_digest: String::new(),
                created_at: now,
                updated_at: now,
            },
            history: [
                (0, 901),
                (1, 899),
                (2, 895),
                (3, 895),
                (25, 895),
                (26, 895),
                (27, 895),
            ]
            .into_iter()
            .map(|(h, p)| Sample {
                at: now - shift + Duration::hours(h),
                price: Decimal::from(p),
                quantity: Decimal::from(1250),
            })
            .collect(),
        };
        let mut book = policy::MarketSnapshot {
            market_product: "BIO_METHANOL".into(),
            delivery_point: "Singapore".into(),
            availability_window: "SPOT".into(),
            minimum_lot: Decimal::from(200),
            index_price: Some(Decimal::from(890)),
            orders: vec![json!({"side":"ASK","price":"888","quantity":"5000","provenance":"DEMO"})],
        };
        let result = scenario.preview(book.clone());
        assert_eq!(result["reason"], "no_real_ask");
        assert_eq!(result["replay"]["orders"], 4);
        assert_eq!(result["replay"]["reviews"], 4);
        assert_eq!(result["replay"]["quantity_mt"], "1000");
        book.index_price = None;
        assert_eq!(scenario.preview(book)["replay"]["orders"], 0);
    }
}
