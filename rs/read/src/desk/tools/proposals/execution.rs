//! Read-only evidence for a buyer looking at a single confirmed bid.
//! The proposal records its limit. Only the order's own trades establish fills.
use super::StoredProposal;
use crate::{
    MarketPolicy,
    desk::amounts,
    market_matching::{DEMO_ACTIVITY_BUYER_ORG_ID, DEMO_ACTIVITY_SELLER_ORG_ID},
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

pub(super) const DEMO_ORGS: [Uuid; 2] = [DEMO_ACTIVITY_BUYER_ORG_ID, DEMO_ACTIVITY_SELLER_ORG_ID];

// One statement snapshot with the owned proposal. A direct take reserves
// volume immediately, even setting the order to FILLED before confirmation.
// Never use that state, the proposal receipt, or the last page of trades to
// compute executed volume. Delivery and payment can have different final terms.
pub(super) const READ: &str = r#"
    LEFT JOIN LATERAL (
        SELECT o.id AS execution_id, o.product_id, o.delivery_point_id, o.version AS order_version,
               statement_timestamp() AS as_of, o.remaining_quantity_mt,
               CASE WHEN o.status IN ('OPEN','PARTIALLY_FILLED') AND o.expires_at <= statement_timestamp()
                    THEN 'EXPIRED' ELSE o.status::text END AS order_status,
               count(t.id) FILTER (WHERE t.status <> 'PENDING_CONFIRMATION') AS trade_count,
               coalesce(sum(t.quantity_mt) FILTER (WHERE t.status = 'PENDING_CONFIRMATION'), 0) AS pending_mt,
               coalesce(sum(t.quantity_mt) FILTER (WHERE t.status <> 'PENDING_CONFIRMATION'), 0) AS matched_mt,
               coalesce(sum(t.quantity_mt * t.price_per_mt_usd)
                   FILTER (WHERE t.status <> 'PENDING_CONFIRMATION'), 0) AS matched_usd
          FROM public.orderbook_orders o
          JOIN public.users u ON u.id=p.user_id AND u.organization_id=p.organization_id
               AND u.role='BUYER' AND u.status='APPROVED' AND u.offboarded_at IS NULL
          JOIN public.organizations g ON g.id=u.organization_id AND g.provenance='REAL'
               AND g.verification_status='APPROVED' AND g.id<>ALL($4::uuid[])
          LEFT JOIN public.trades t ON t.bid_order_id=o.id
               AND t.buyer_user_id=p.user_id AND t.buyer_id=p.organization_id
               AND t.buyer_provenance='REAL' AND t.seller_provenance='REAL' AND t.seller_id<>ALL($4::uuid[])
               AND t.status IN ('PENDING_CONFIRMATION','CONFIRMED','DELIVERED','PAID')
               AND t.market_snapshot_version=1 AND t.product_id=o.product_id AND t.market_product=p.market_product
               AND t.delivery_point_id=o.delivery_point_id AND t.availability_window=o.availability_window
               AND t.price_per_mt_usd<=o.price_per_mt_usd
         WHERE p.status='confirmed' AND p.kind='single_order' AND p.side='BID' AND p.event_id IS NOT NULL
           AND p.ladder_group_id IS NULL AND p.ladder_row_index IS NULL AND p.executed_by_mandate_id IS NULL
           AND o.id=p.order_id AND o.organization_id=p.organization_id AND o.owner_user_id=p.user_id
           AND o.created_by_actor_user_id=p.user_id AND o.creation_method='SELF_SERVICE' AND o.provenance='REAL'
           AND o.idempotency_operation='order.create' AND o.idempotency_key=$5
           AND o.side='BID' AND o.quantity_mt=p.quantity_mt AND o.price_per_mt_usd=p.limit_price_usd
           AND o.availability_window=p.availability_window
           AND o.delivery_window_start IS NULL AND o.delivery_window_end IS NULL
         GROUP BY o.id
    ) fills ON true"#;

pub(super) fn from_row(
    row: &PgRow,
    proposal: &StoredProposal,
    policy: &MarketPolicy,
) -> Option<Value> {
    let order_id: Uuid = row.try_get("execution_id").ok()?;
    let product_id: Uuid = row.try_get("product_id").ok()?;
    let point_id: Uuid = row.try_get("delivery_point_id").ok()?;
    let terms = &proposal.terms;
    if proposal.order_id != Some(order_id)
        || terms.digest().ok()? != proposal.terms_digest
        || !policy
            .products
            .iter()
            .any(|p| p.id == product_id && p.code == terms.market_product)
        || !policy
            .points
            .iter()
            .any(|p| p.id == point_id && p.name == terms.delivery_point)
    {
        return None;
    }
    let figures = Figures {
        count: row.try_get("trade_count").ok()?,
        matched: row.try_get("matched_mt").ok()?,
        value: row.try_get("matched_usd").ok()?,
        pending: row.try_get("pending_mt").ok()?,
        remaining: row.try_get("remaining_quantity_mt").ok()?,
    };
    let mut summary = figures.summary(terms.quantity_mt, terms.limit_price_usd)?;
    summary["order_id"] = json!(order_id);
    summary["order_status"] = json!(row.try_get::<String, _>("order_status").ok()?);
    summary["order_version"] = json!(row.try_get::<i32, _>("order_version").ok()?);
    summary["as_of"] = json!(row.try_get::<DateTime<Utc>, _>("as_of").ok()?);
    Some(summary)
}

// Quantity and unit price can both carry cents, so an exact product can
// need four decimal places. Only the displayed weighted average is rounded.
fn exact_usd(value: Decimal) -> String {
    if amounts::has_cent_scale(value) {
        amounts::money_text(value)
    } else {
        amounts::plain_text(value)
    }
}

struct Figures {
    count: i64,
    matched: Decimal,
    value: Decimal,
    pending: Decimal,
    remaining: Decimal,
}

impl Figures {
    fn summary(&self, size: Decimal, limit: Decimal) -> Option<Value> {
        // A missing, foreign or inconsistent fill must never look like a
        // cheaper execution. Withhold only the optional evidence.
        if self.count < 0
            || [self.matched, self.value, self.pending, self.remaining]
                .iter()
                .any(|v| *v < Decimal::ZERO)
            || amounts::sum([self.matched, self.pending, self.remaining])? != size
            || (self.count == 0) != self.matched.is_zero()
            || self.matched.is_zero() != self.value.is_zero()
        {
            return None;
        }
        let difference = amounts::product(self.matched, limit)?.checked_sub(self.value)?;
        if difference < Decimal::ZERO {
            return None;
        }
        let average = if self.matched.is_zero() {
            None
        } else {
            Some(amounts::money_text(self.value.checked_div(self.matched)?))
        };
        Some(json!({
            "trade_count": self.count,
            "matched_quantity_mt": amounts::plain_text(self.matched),
            "matched_value_usd": exact_usd(self.value),
            "average_price_usd_per_mt": average,
            "below_limit_usd": (difference > Decimal::ZERO).then(|| exact_usd(difference)),
            "pending_quantity_mt": amounts::plain_text(self.pending),
            "remaining_quantity_mt": amounts::plain_text(self.remaining),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reserved_order_has_no_matched_price_or_improvement() {
        let totals = Figures {
            count: 0,
            matched: Decimal::ZERO,
            value: Decimal::ZERO,
            pending: Decimal::new(2505, 1),
            remaining: Decimal::ZERO,
        };
        let summary = totals
            .summary(totals.pending, Decimal::new(90525, 2))
            .unwrap();
        assert_eq!(summary["pending_quantity_mt"], "250.5");
        assert_eq!(summary["remaining_quantity_mt"], "0");
        assert_eq!(summary["matched_quantity_mt"], "0");
        assert_eq!(summary["matched_value_usd"], "0.00");
        assert!(summary["average_price_usd_per_mt"].is_null());
        assert!(summary["below_limit_usd"].is_null());
    }

    #[test]
    fn subcent_improvement_survives_even_when_the_average_rounds_up_to_the_limit() {
        // Two 0.01 MT fills, at 1.00 and 1.01. The exact average is 1.005.
        let totals = Figures {
            count: 2,
            matched: Decimal::new(2, 2),
            value: Decimal::new(201, 4),
            pending: Decimal::new(48, 2),
            remaining: Decimal::from(250),
        };
        let summary = totals
            .summary(Decimal::new(2505, 1), Decimal::new(101, 2))
            .unwrap();
        assert_eq!(summary["matched_value_usd"], "0.0201");
        assert_eq!(summary["average_price_usd_per_mt"], "1.01");
        assert_eq!(summary["below_limit_usd"], "0.0001");
    }

    #[test]
    fn the_limit_only_applies_to_confirmed_volume() {
        let totals = Figures {
            count: 1,
            matched: Decimal::from(200),
            value: Decimal::from(180000),
            pending: Decimal::from(20),
            remaining: Decimal::from(30),
        };
        let summary = totals
            .summary(Decimal::from(250), Decimal::from(900))
            .unwrap();
        assert_eq!(summary["matched_value_usd"], "180000.00");
        assert_eq!(summary["average_price_usd_per_mt"], "900.00");
        assert!(summary["below_limit_usd"].is_null());
        let better = totals
            .summary(Decimal::from(250), Decimal::from(901))
            .unwrap();
        assert_eq!(better["below_limit_usd"], "200.00");
    }

    #[test]
    fn inconsistent_volume_count_or_value_cannot_show_a_saving() {
        let mut totals = Figures {
            count: 1,
            matched: Decimal::from(200),
            value: Decimal::from(180000),
            pending: Decimal::ZERO,
            remaining: Decimal::from(50),
        };
        let limit = Decimal::from(900);
        let size = Decimal::from(250);
        assert!(totals.summary(size + Decimal::ONE, limit).is_none());
        assert!(totals.summary(size, limit - Decimal::ONE).is_none());
        totals.count = 0;
        assert!(totals.summary(size, limit).is_none());
    }
}
