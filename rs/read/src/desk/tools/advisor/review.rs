//! A review click refers to one immutable, server-produced ranking.
//! The model never supplies the order fields for this path. Re-price the
//! recommendation under the same transaction that stores the pending bid.
use axum::http::StatusCode;
use chrono::Utc;
use regex::Regex;
use serde_json::{Value, json};
use sqlx::PgConnection;
use std::sync::LazyLock;
use uuid::Uuid;

use super::{
    OfferSearch, ToolContext, ToolOutput, amounts,
    book::{Check, Constraints},
    fuel_properties,
    plan::{PlanAction, ProcurementPlan},
    voyage_assumptions,
};
use crate::{
    ApiError, AppState,
    desk::{
        DeskActor, DeskRole,
        artifacts::DeskArtifact,
        check_order_market, profile, refusal,
        tools::proposals::{self, CreateProposalArguments},
    },
};

/// True for a card that recommends or compares purchases.
pub(in crate::desk) fn compares_purchases(card: &DeskArtifact) -> bool {
    matches!(
        card,
        DeskArtifact::CompliantCostRanking {
            recommendation: Some(_),
            ..
        } | DeskArtifact::PortComparison { .. }
    )
}

/// The refusal of a bid that only repeats a comparison.
pub(in crate::desk) fn review_required() -> Value {
    json!({"error":{"code":"review_required","message":"Use the current comparison to prepare a suggested bid, or ask the buyer for their own quantity and limit. No bid has been drafted."}})
}

/// A model cannot turn "yes" or "draft it" into an ordinary bid copied
/// from a ranking. A separate order with a fresh size and limit is still
/// possible. Those user terms must appear as complete, distinct amounts.
/// A buyer can give them across a few messages, but the current message must
/// supply at least one of them. "Yes" alone never completes a bid.
pub(in crate::desk) fn independent_bid(current: &str, earlier: &[String], arguments: &str) -> bool {
    const EARLIER_MESSAGES: usize = 4;
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"-?(?:[0-9]{1,3}(?:,[0-9]{3})+|[0-9]+)(?:\.[0-9]+)?").unwrap()
    });
    static BID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:bid|buy|ladder|order)\b|买单|买入|出价|阶梯").unwrap()
    });
    let amounts_in = |text: &str| {
        NUMBER
            .find_iter(text)
            .filter_map(|m| {
                // A product code (B30) or delivery year is not an order quantity.
                let previous = text[..m.start()].chars().next_back();
                let next = text[m.end()..].chars().next();
                if previous.is_some_and(|c| c.is_ascii_alphabetic() || c == '-')
                    || next == Some('-')
                {
                    return None;
                }
                amounts::parse_exact(&m.as_str().replace(',', ""))
            })
            .collect::<Vec<_>>()
    };
    let recent = &earlier[earlier.len().saturating_sub(EARLIER_MESSAGES)..];
    if !BID.is_match(current) && !recent.iter().any(|text| BID.is_match(text)) {
        return false;
    }
    let Ok(args) = serde_json::from_str::<Value>(arguments) else {
        return false;
    };
    let mut new_terms = amounts_in(current);
    let mut old_terms: Vec<_> = recent.iter().flat_map(|text| amounts_in(text)).collect();
    let mut from_current = false;
    let pair = if args.get("windows").is_some() {
        ["quantity_mt_per_step", "start_price_usd"]
    } else {
        ["quantity_mt", "limit_price_usd"]
    };
    for key in pair {
        let Some(value) = args[key].as_str().and_then(amounts::parse_exact) else {
            return false;
        };
        if let Some(index) = new_terms.iter().position(|n| *n == value) {
            new_terms.swap_remove(index);
            from_current = true;
        } else if let Some(index) = old_terms.iter().position(|n| *n == value) {
            old_terms.swap_remove(index);
        } else {
            return false;
        }
    }
    from_current
}

pub(in crate::desk) fn unavailable() -> ApiError {
    refusal(
        StatusCode::CONFLICT,
        "DESK_REVIEW_UNAVAILABLE",
        "I can't prepare a standard bid for these terms. Check the current offers.",
    )
}

fn missing() -> ApiError {
    refusal(
        StatusCode::NOT_FOUND,
        "DESK_PLAN_NOT_FOUND",
        "This recommendation is no longer available. Check prices again.",
    )
}

fn changed() -> ApiError {
    refusal(
        StatusCode::CONFLICT,
        "DESK_PLAN_CHANGED",
        "The market check is out of date. Check current offers before preparing a bid.",
    )
}

pub(in crate::desk) struct BidReview {
    check: Check,
    expected: Box<ProcurementPlan>,
}

impl BidReview {
    /// A change to the winning offer, even if it improves the price, deserves
    /// a fresh comparison. Nothing on the book is reserved by this check.
    pub(in crate::desk) async fn verify(
        &self,
        conn: &mut PgConnection,
        app: &AppState,
        actor: DeskActor,
        thread: Uuid,
        user_event: Uuid,
    ) -> Result<(), ApiError> {
        if actor.role != DeskRole::Buyer || !app.config.phase2.desk.procurement_configured() {
            return Err(unavailable());
        }
        profile::ensure_not_paused(&mut *conn, &actor).await?;
        let newest: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM public.desk_events WHERE thread_id=$1 AND user_id=$2
              AND organization_id=$3 ORDER BY seq DESC LIMIT 1",
        )
        .bind(thread)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
        if newest != Some(user_event) || self.expected.review_by <= Utc::now() {
            return Err(changed());
        }
        let Some(leg) = self.expected.legs.first() else {
            return Err(unavailable());
        };
        // Wait for an in-progress edit of this exact offer. A cancellation,
        // partial fill, changed version or expiry invalidates the snapshot.
        let current: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM public.orderbook_orders
              WHERE id=$1 AND version::bigint=$2 AND updated_at=$3 AND side='ASK'
                AND status IN ('OPEN','PARTIALLY_FILLED')
                AND (expires_at IS NULL OR expires_at > clock_timestamp())
              FOR SHARE",
        )
        .bind(leg.offer_id)
        .bind(leg.offer_version)
        .bind(leg.offer_updated_at)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
        if current.is_none() {
            return Err(changed());
        }
        let (_, mut actual) = self.check.read(conn, app, actor, Utc::now()).await?;
        // A refresh never extends the original decision deadline.
        if self.expected.review_by.min(actual.review_by) <= Utc::now() {
            return Err(changed());
        }
        actual.observed_at = self.expected.observed_at;
        actual.review_by = self.expected.review_by;
        if actual != *self.expected {
            return Err(changed());
        }
        Ok(())
    }
}

async fn saved(context: &ToolContext, id: Uuid) -> Result<DeskArtifact, ApiError> {
    let actor = context.actor;
    let thread = context.thread_id;
    let event = context.user_event_id;
    crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            // A review belongs to the previous answer in this conversation.
            // A repeated client turn replays the stored result upstream. A
            // second new turn cannot consume the same recommendation again.
            let card: Option<serde_json::Value> = sqlx::query_scalar(
                "SELECT c.card FROM public.desk_events e
              JOIN public.desk_events request ON request.thread_id=e.thread_id
               AND request.seq=e.seq+1 AND request.id=$2
              CROSS JOIN LATERAL jsonb_array_elements(e.artifacts) c(card)
             WHERE e.thread_id=$1 AND e.user_id=$3 AND e.organization_id=$4
               AND e.kind='assistant_turn' AND e.mode IN ('type','dictate')
               AND e.content->>'stopped' IS NULL
               AND e.content->'guard'->>'replaced'='false'
               AND c.card->>'artifact_type'='compliant_cost_ranking'
               AND c.card->>'artifact_id'=$5 AND request.content->>'review_plan_id'=$5
               AND EXISTS(SELECT 1 FROM public.desk_turn_attempts a
                 WHERE a.user_event_id::text=e.content->>'reply_to'
                   AND a.thread_id=e.thread_id AND a.status='completed')
             LIMIT 1",
            )
            .bind(thread)
            .bind(event)
            .bind(actor.user_id)
            .bind(actor.organization_id)
            .bind(id.to_string())
            .fetch_optional(conn)
            .await
            .map_err(|_| ApiError::database())?;
            serde_json::from_value(card.ok_or_else(missing)?).map_err(|_| unavailable())
        })
    })
    .await
}

pub(in crate::desk) async fn prepare(
    context: &ToolContext,
    id: Uuid,
) -> Result<ToolOutput, ApiError> {
    if context.actor.role != DeskRole::Buyer
        || !context.app.config.phase2.desk.procurement_configured()
        || context.untrusted_input
    {
        return Err(unavailable());
    }
    let DeskArtifact::CompliantCostRanking {
        market_product,
        availability_window,
        quantity_mt,
        assumptions,
        recommendation: Some(plan),
        ..
    } = saved(context, id).await?
    else {
        return Err(unavailable());
    };
    let [leg] = plan.legs.as_slice() else {
        return Err(unavailable());
    };
    let Some(limit) = plan.limit_usd_per_mt.as_ref() else {
        return Err(unavailable());
    };
    if !plan.can_prepare_bid
        || plan.action != PlanAction::ReviewBid
        || plan.specification.is_some()
        || plan.delivery_on.is_some()
    {
        return Err(unavailable());
    }
    if plan.observed_at > Utc::now() || plan.review_by <= Utc::now() {
        return Err(changed());
    }
    let parse = |s: &str| amounts::parse_exact(s).ok_or_else(unavailable);
    let quantity = parse(&quantity_mt)?;
    if parse(&leg.ask_usd_per_mt)? != parse(limit)?
        || parse(&leg.size_mt)? != quantity
        || !plan.searched_points.contains(&leg.delivery_point)
    {
        return Err(unavailable());
    }
    let policy = &context.app.policy;
    check_order_market(policy, &market_product, &leg.delivery_point).map_err(|_| unavailable())?;
    let product = policy
        .products
        .iter()
        .find(|p| p.code == market_product)
        .ok_or_else(changed)?;
    let points: Vec<_> = policy
        .points
        .iter()
        .filter(|p| plan.searched_points.contains(&p.name) && product.lanes.contains(&p.id))
        .map(|p| (p.id, p.name.clone()))
        .collect();
    if points.len() != plan.searched_points.len() {
        return Err(changed());
    }
    let check = Check {
        origin: assumptions.from_port.clone(),
        search: OfferSearch {
            product_id: product.id,
            window: availability_window.clone(),
            points,
            region_alias: None,
            certified_only: false,
            limit: super::MAX_OPTIONS.into(),
        },
        constraints: Constraints {
            allow_split: Some(plan.allow_split),
            max_quote_age_minutes: plan.max_quote_age_minutes,
            minimum_savings: Some(parse(&plan.min_net_savings_usd)?),
            split_delivery_usd: plan.split_delivery_usd.as_deref().map(parse).transpose()?,
            ..Default::default()
        },
        quantity,
        fuel: fuel_properties(&market_product).ok_or_else(changed)?,
        assumptions: voyage_assumptions(
            assumptions.reporting_year,
            parse(&assumptions.ets_price_eur_per_tonne)?,
            Some(parse(&assumptions.eur_to_usd)?),
            &assumptions.from_port,
            &assumptions.to_port,
        )
        .ok_or_else(changed)?,
    };
    let arguments = CreateProposalArguments {
        market_product,
        delivery_point: leg.delivery_point.clone(),
        availability_window,
        quantity_mt,
        limit_price_usd: limit.clone(),
        expires_in_hours: None,
        supply_profile_id: None,
    };
    proposals::prepare_single(
        context,
        arguments,
        Some(BidReview {
            check,
            expected: plan,
        }),
    )
    .await
    .map_err(|e| match e.code {
        "invalid_arguments" | "turn_expired" => changed(),
        _ => unavailable(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_bid_needs_its_own_terms_after_a_recommendation() {
        let args = r#"{"quantity_mt":"30","limit_price_usd":"900.50"}"#;
        for text in [
            "Yes",
            "Draft that bid for review",
            "Bid for B30 at 900.50",
            "Buy 30 MT at $1900.50",
            "Compare 30 at 900.50",
        ] {
            assert!(!independent_bid(text, &[], args), "{text}");
        }
        for text in [
            "Buy 30 mt at $900.50",
            "Bid 30.00 MT at 900.5",
            "买入30吨，出价900.50美元",
        ] {
            assert!(independent_bid(text, &[], args), "{text}");
        }
        let args = r#"{"quantity_mt":"900","limit_price_usd":"900.00"}"#;
        assert!(!independent_bid("Bid 900", &[], args));
        assert!(independent_bid("Bid 900 MT at 900", &[], args));
    }

    #[test]
    fn a_bid_can_arrive_in_two_messages_but_consent_never_completes_it() {
        let args = r#"{"quantity_mt":"500","limit_price_usd":"640"}"#;
        let earlier = ["Bid 500 MT B30 Singapore SPOT".to_owned()];
        assert!(independent_bid("$640", &earlier, args));
        assert!(independent_bid("make it 640 then", &earlier, args));
        for text in ["Yes", "Draft that", "$650", "B640"] {
            assert!(!independent_bid(text, &earlier, args), "{text}");
        }
        let both = ["Bid 500 MT at $640".to_owned()];
        assert!(!independent_bid("Yes", &both, args));
        let no_bid = ["I need 500 MT of B30".to_owned()];
        assert!(!independent_bid("$640", &no_bid, args));
    }
}
