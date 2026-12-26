//! Recheck the market of one saved price alert. The client supplies only
//! the event ID. The order book may change, and so may the user's rules.
use axum::{
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, header},
    response::Response,
};
use chrono::Utc;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

use super::{
    amounts,
    artifacts::{DeskArtifact, PriceAlert, Provenance, Side},
    check_market,
    feed::feed_thread_id,
    not_found,
    orchestrator::DeskRuntime,
    policy::MANDATE_WINDOW,
    routes::{Gate, authenticated, desk_actor, respond},
};
use crate::{
    ApiError, AppState,
    auth::AuthenticatedTransaction,
    market::visibility::{PublicOrderFilters, VisibilityClock, bind_order_query, order_query_sql},
};

pub(super) const PATH: &str = "/api/desk/feed/{event_id}/price";

/// A threshold may lie between two cents. Preserve that distinction in
/// both the original alert and its structured evidence.
pub(super) fn price_text(value: Decimal) -> String {
    if amounts::has_cent_scale(value) {
        amounts::money_text(value)
    } else {
        amounts::plain_text(value)
    }
}

pub(super) fn meets(side: Side, price: Decimal, threshold: Decimal) -> bool {
    match side {
        Side::Ask => price <= threshold,
        Side::Bid => price >= threshold,
    }
}

pub(super) async fn check(
    State(runtime): State<DeskRuntime>,
    Path(event_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let app = runtime.app.clone();
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        PATH,
        Gate::ActiveTrader,
        move |tx| Box::pin(read_price(tx, app, event_id)),
    )
    .await;
    let mut response = respond(result);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn unavailable() -> ApiError {
    not_found("PRICE_ALERT_NOT_FOUND", "This price alert is unavailable.")
}

fn positive(text: &str) -> Option<Decimal> {
    amounts::parse_exact(text).filter(|n| *n > Decimal::ZERO)
}

/// An opportunity with no evidence, a last-look order, or an unrelated
/// notification must never be interpreted as a price request.
fn saved_alert(artifacts: Value) -> Option<(Uuid, Box<PriceAlert>, Decimal)> {
    let [
        DeskArtifact::ProactiveOpportunity {
            artifact_id,
            trigger_kind,
            price_alert: Some(alert),
            provenance: Provenance::Live,
            recommended_proposal_id: None,
            savings_usd_per_mt: None,
            ..
        },
    ] = serde_json::from_value::<[DeskArtifact; 1]>(artifacts).ok()?
    else {
        return None;
    };
    let side = match trigger_kind.as_str() {
        "price_below" => Side::Ask,
        "price_above" => Side::Bid,
        _ => return None,
    };
    let threshold = positive(&alert.threshold_usd_per_mt)?;
    positive(&alert.quantity_mt)?;
    let price = positive(&alert.price_usd_per_mt)?;
    (alert.availability_window == MANDATE_WINDOW
        && alert.side == side
        && meets(side, price, threshold))
    .then_some((artifact_id, alert, threshold))
}

async fn read_price(
    tx: &mut AuthenticatedTransaction<'_>,
    app: AppState,
    event_id: Uuid,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let stored: Option<Value> = sqlx::query_scalar(
        "SELECT artifacts FROM public.desk_events WHERE id = $1 AND thread_id = $2 \
         AND user_id = $3 AND organization_id = $4 AND mode = 'proactive' AND kind = 'proactive_card'",
    )
    .bind(event_id)
    .bind(feed_thread_id(actor.user_id, actor.organization_id))
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_optional(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    let (artifact_id, alert, threshold) = stored.and_then(saved_alert).ok_or_else(unavailable)?;
    let product = check_market(&app.policy, &alert.market_product, &alert.delivery_point)
        .map_err(|_| unavailable())?;
    let point = app
        .policy
        .points
        .iter()
        .find(|p| p.name == alert.delivery_point)
        .ok_or_else(unavailable)?;
    let filters = PublicOrderFilters {
        product_id: Some(product.id),
        delivery_point_id: Some(point.id),
        availability_window: Some(MANDATE_WINDOW),
        side: Some(alert.side.as_str()),
        ..Default::default()
    };

    // Same visibility and exact, real-only level as the trigger. Aggregate
    // in SQL on this transaction's connection. No second permit, depth cap,
    // demo fallback, reference index, or individual seller data.
    let query = order_query_sql(
        "SELECT price_per_mt_usd::text AS price, sum(remaining_quantity_mt)::text AS quantity \
         FROM eligible_orders WHERE provenance::text = 'REAL' GROUP BY price_per_mt_usd \
         ORDER BY CASE WHEN $7::text = 'ASK' THEN price_per_mt_usd ELSE -price_per_mt_usd END LIMIT 1",
    );
    let now = Utc::now();
    let level = bind_order_query(
        &query,
        &app.policy,
        &VisibilityClock::at(now),
        &app.config,
        &filters,
    )
    .map_err(|_| ApiError::internal())?
    .fetch_optional(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    let current = if let Some(row) = level {
        let read = |key: &str| {
            let text: String = row.try_get(key).map_err(|_| ApiError::database())?;
            positive(&text).ok_or_else(ApiError::internal)
        };
        let price = read("price")?;
        json!({
            "price_usd_per_mt": price_text(price),
            "quantity_mt": amounts::plain_text(read("quantity")?),
            "meets_threshold": meets(alert.side, price, threshold),
        })
    } else {
        Value::Null
    };
    Ok(json!({
        "event_id": event_id,
        "artifact_id": artifact_id,
        "price_alert": alert,
        "checked_at": now,
        "current": current,
    }))
}
