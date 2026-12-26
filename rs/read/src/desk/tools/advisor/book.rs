//! Read one bounded book for a buyer's cost comparison and the proposed
//! allocation. Reuse the same query when the buyer asks to prepare a bid.
use super::{
    Assumptions, CompliantOptionsArguments, FuelProperties, MAX_OPTIONS, OfferSearch, PgConnection,
    PricedOption, PublicOrderFilters, ToolContext, ToolError, VisibilityClock, amounts,
    bind_order_query, candidate_from_row, order_query_sql,
    plan::{MAX_OFFERS, PlanOffer, PlanRequest, ProcurementPlan, build_plan, comparison_rows},
    price_candidate,
};
use crate::{
    ApiError, AppState,
    desk::{
        DeskActor, DeskRole, is_bounded_text,
        profile::{self, ProcurementPreferences},
    },
    market_matching::{DEMO_ACTIVITY_BUYER_ORG_ID, DEMO_ACTIVITY_SELLER_ORG_ID},
};
use chrono::{DateTime, NaiveDate, Utc};
use regex::Regex;
use rust_decimal::Decimal;
use sqlx::Row;
use std::sync::LazyLock;

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct Constraints {
    pub delivery_on: Option<NaiveDate>,
    pub specification: Option<String>,
    pub max_quote_age_minutes: Option<u32>,
    pub allow_split: Option<bool>,
    pub split_delivery_usd: Option<Decimal>,
    pub minimum_savings: Option<Decimal>,
}

fn cost(raw: Option<&str>) -> Result<Option<Decimal>, ToolError> {
    raw.map(|raw| {
        amounts::parse_exact(raw)
            .filter(|v| {
                !v.is_sign_negative()
                    && *v <= Decimal::from(1_000_000)
                    && amounts::has_cent_scale(*v)
            })
            .ok_or_else(|| {
                ToolError::invalid(
                    "Use a USD total from zero to 1000000 with up to two decimal places.",
                )
            })
    })
    .transpose()
}

// A missing fee is not a free second delivery. Only an explicit total
// attached to the split in this turn can make the comparison actionable.
// Match the UI's two refresh messages as well as common short replies.
// Reject per-tonne fees, ranges and competing totals.
static SPLIT_FEE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        (?: ^ | [.!?;，。！？；]\s* )
        (?:
          (?:(?:the|my|a)\s+)?
          (?:
            (?:extra\s+)?(?:(?:delivery|barge)\s+)?(?:charge|fee|cost)\s+for\s+(?:(?:this|the|a)\s+split|splitting)
            | (?:split(?:\s+(?:delivery|barge))?|second\s+(?:barge|delivery))(?:\s+(?:charge|fee|cost))?
            | if\s+we\s+split,\s*(?:the\s+)?(?:extra|additional)\s+(?:delivery|barge)\s+(?:charge|fee|cost)
            | splitting
          )\s*(?:[:=]|is|costs|adds|will\s+cost)\s*
          (?:an?\s+extra\s+)?(?:usd\s*\$?|\$)\s*
          (?P<en>[0-9]+(?:,[0-9]{3})*(?:\.[0-9]{1,2})?)
          (?:\s+(?:extra|total|in\s+total|for\s+the\s+(?:whole\s+)?(?:purchase|split|order)))?
          | (?:
              (?:此次)?(?:拆分|拆单)(?:的)?(?:额外)?(?:交付|配送)?费(?:用)?\s*(?:[:：=]|为|是)?
              | 分两单需额外支付
            )\s*(?P<zh>[0-9]+(?:,[0-9]{3})*(?:\.[0-9]{1,2})?)\s*美元(?:配送费)?
        )\s*(?:$|[.!;](?:\s+|$)|[。！；])
    ",
    )
    .unwrap()
});

fn confirmed_split_fee(text: &str, requested: Decimal) -> bool {
    // One clearly attached total is enough, even at the beginning of a
    // message. A second split charge could conflict or be additive. Avoid
    // accepting a number from either clause in that case.
    static FEE_MENTION: LazyLock<Regex> = LazyLock::new(|| {
        // "Minimum net savings for a split: USD ..." is a savings floor.
        // Only a standalone label can name a fee without a cost noun.
        Regex::new(r"(?ix)
            (?:charge|fee|cost)\s+for\s+(?:(?:this|the|a)\s+split|splitting)
            | if\s+we\s+split,\s*(?:the\s+)?(?:extra|additional)\s+(?:delivery|barge)\s+(?:charge|fee|cost)
            | (?:split(?:ting)?|second\s+(?:barge|delivery))(?:\s+(?:delivery|barge))?\s+(?:fee|costs?|charge|adds)\b
            | (?:^|[.!?;，。！？；])\s*(?:(?:the|my|a)\s+)?(?:split(?:ting)?|second\s+(?:barge|delivery))
                (?:\s+(?:delivery|barge))?\s*(?:[:=]|is|will\s+cost)\s*(?:an?\s+extra\s+)?(?:usd|\$)
            | (?:拆分|拆单)(?:的)?(?:额外)?(?:交付|配送)?费 | 分两单需额外支付").unwrap()
    });
    let text = text.trim();
    let Some(captures) = SPLIT_FEE.captures(text) else {
        return false;
    };
    // A short comparison request may follow the fee. Only a quantity can
    // introduce another number. A new price, unit or correction needs a
    // fresh explicit total before the planner can use either figure.
    static REQUEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)^
            (?:
              (?:(?:can|could|would)\s+you\s+)?(?:please\s+)?(?:compare|check|find|show|which|what)\b
              | (?:请)?(?:帮我)?(?:比较|对比|查询|查一下|看看)
            )
            (?:[\p{L}\p{M}\s,'’-]|[0-9]+(?:,[0-9]{3})*(?:\.[0-9]+)?\s*(?:mt\b|tons?\b|tonnes?\b|公吨|吨))*
            [.!?。！？]?$").unwrap()
    });
    static CHANGED_TERMS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)\b(?:if|per|each|instead|change|double|halve|ignore|exclude|without|usd|dollars?)\b
            | 每吨|每公吨|按吨|改为|改成|取消|忽略|美元").unwrap()
    });
    let rest = text[captures.get(0).unwrap().end()..].trim_start();
    if (!rest.is_empty() && (!REQUEST.is_match(rest) || CHANGED_TERMS.is_match(rest)))
        || FEE_MENTION.find_iter(text).nth(1).is_some()
    {
        return false;
    }
    let Some(value) = captures.name("en").or_else(|| captures.name("zh")) else {
        return false;
    };
    amounts::parse_exact(&value.as_str().replace(',', "")) == Some(requested)
}

impl Constraints {
    pub fn from_args(
        context: &ToolContext,
        args: &CompliantOptionsArguments,
    ) -> Result<Option<Self>, ToolError> {
        let requested = Self {
            delivery_on: args.delivery_on,
            specification: args.specification.clone(),
            max_quote_age_minutes: args.max_quote_age_minutes,
            allow_split: args.allow_split,
            split_delivery_usd: cost(args.split_delivery_usd.as_deref())?.filter(|fee| {
                !context.untrusted_input && confirmed_split_fee(&context.source_text, *fee)
            }),
            minimum_savings: cost(args.min_net_savings_usd.as_deref())?,
        };
        if context.actor.role != DeskRole::Buyer
            || !context.app.config.phase2.desk.procurement_configured()
        {
            return if requested == Self::default() {
                Ok(None)
            } else {
                Err(ToolError::forbidden(
                    "Buying preferences are unavailable. Ask for an ordinary cost comparison.",
                ))
            };
        }
        if requested
            .max_quote_age_minutes
            .is_some_and(|n| !(1..=10080).contains(&n))
        {
            return Err(ToolError::invalid(
                "Quote age must be between 1 and 10080 minutes.",
            ));
        }
        if requested
            .specification
            .as_ref()
            .is_some_and(|s| !is_bounded_text(s, 120) || s.trim() != s)
        {
            return Err(ToolError::invalid(
                "Use the exact fuel specification, up to 120 characters.",
            ));
        }
        if requested
            .delivery_on
            .is_some_and(|day| day < context.now.date_naive())
        {
            return Err(ToolError::invalid(
                "Choose a current or future delivery date.",
            ));
        }
        Ok(Some(requested))
    }
}

#[derive(Clone, Debug)]
pub(super) struct Check {
    pub origin: String,
    pub search: OfferSearch,
    pub constraints: Constraints,
    pub quantity: Decimal,
    pub fuel: FuelProperties,
    pub assumptions: Assumptions,
}

// Public visibility (including the policy lane and book clock) is the
// starting point. A suggested purchase needs a real independent supplier.
// Date-specific or non-standard orders cannot be silently treated as a
// generic stem. Read one extra row to detect incomplete searches.
const PLAN_ROWS: &str = "
    SELECT o.id, o.version::bigint AS version, o.updated_at, o.expires_at,
           o.delivery_point_name, o.price_per_mt_usd::text AS price,
           o.remaining_quantity_mt::text AS quantity, o.provenance::text AS provenance,
           o.carbon_intensity_gco2_mj::text AS intensity, o.energy_density_mj_kg::text AS energy
      FROM eligible_orders o
      JOIN products p ON p.id=o.product_id AND p.unit='MT'
      JOIN organizations seller ON seller.id=o.organization_id
      JOIN users owner ON owner.id=o.owner_user_id
     WHERE o.delivery_point_id = ANY($14::uuid[])
       AND o.provenance='REAL' AND seller.provenance='REAL'
       AND seller.verification_status='APPROVED'
       AND o.organization_id<>ALL($15::uuid[]) AND o.owner_user_id<>$16
       AND owner.offboarded_at IS NULL
       AND owner.role='SUPPLIER' AND owner.organization_id=o.organization_id
       AND owner.kyc_status='APPROVED' AND owner.kyc_organization_id=o.organization_id
       AND NOT o.off_spec AND o.price_per_mt_usd BETWEEN 0.01 AND $17
       AND o.fame_terms IS NULL AND o.lng_terms IS NULL
       AND (o.expires_at IS NULL OR o.expires_at > clock_timestamp())
       AND (($18::date IS NULL AND o.delivery_window_start IS NULL AND o.delivery_window_end IS NULL)
         OR ($18::date BETWEEN o.delivery_window_start AND o.delivery_window_end))
       AND ($19::text IS NULL OR o.specification_standard = $19)
       AND ($20::timestamptz IS NULL OR o.updated_at > $20)
     ORDER BY o.price_per_mt_usd, o.acceptance_ordinal, o.id LIMIT $21";

impl Check {
    fn request(
        &self,
        now: DateTime<Utc>,
        lot: Option<Decimal>,
        preferences: ProcurementPreferences,
    ) -> PlanRequest {
        // A one-off request may narrow an account preference. The model
        // cannot authorize a split or widen the buyer's stated limits.
        let one_off = &self.constraints;
        PlanRequest {
            now,
            quantity_mt: self.quantity,
            min_lot_mt: lot,
            truncated: false,
            eu_share: self.assumptions.eu_share,
            origin: self.origin.clone(),
            searched_points: self
                .search
                .points
                .iter()
                .map(|(_, label)| label.clone())
                .collect(),
            delivery_on: one_off.delivery_on,
            specification: one_off.specification.clone(),
            max_quote_age_minutes: one_off
                .max_quote_age_minutes
                .into_iter()
                .chain(preferences.max_quote_age_minutes)
                .min(),
            allow_split: preferences.allow_split && one_off.allow_split != Some(false),
            split_delivery_usd: one_off.split_delivery_usd,
            min_net_savings_usd: one_off
                .minimum_savings
                .max(preferences.minimum_net_split_savings_usd)
                .unwrap_or_default(),
        }
    }

    pub async fn read(
        &self,
        conn: &mut PgConnection,
        app: &AppState,
        actor: DeskActor,
        now: DateTime<Utc>,
    ) -> Result<(Vec<PricedOption>, ProcurementPlan), ApiError> {
        let profile = profile::read_profile(&mut *conn, &actor).await?;
        let preferences = profile::procurement_preferences(&profile)?;
        let lot = crate::market_create::product_minimum_lot(&mut *conn, self.search.product_id)
            .await
            .map_err(|_| ApiError::database())?;
        let mut request = self.request(now, lot, preferences);
        let query = order_query_sql(PLAN_ROWS);
        let filters = PublicOrderFilters {
            side: Some("ASK"),
            product_id: Some(self.search.product_id),
            availability_window: Some(&self.search.window),
            ..Default::default()
        };
        let points: Vec<_> = self.search.points.iter().map(|(id, _)| *id).collect();
        let fresh_after = request
            .max_quote_age_minutes
            .map(|minutes| now - chrono::Duration::minutes(i64::from(minutes)));
        let rows = bind_order_query(
            &query,
            &app.policy,
            &VisibilityClock::at(now),
            &app.config,
            &filters,
        )
        .map_err(|_| ApiError::internal())?
        .bind(points)
        .bind(vec![
            actor.organization_id,
            DEMO_ACTIVITY_BUYER_ORG_ID,
            DEMO_ACTIVITY_SELLER_ORG_ID,
        ])
        .bind(actor.user_id)
        .bind(amounts::MAX_PRICE_USD)
        .bind(request.delivery_on)
        .bind(request.specification.as_deref())
        .bind(fresh_after)
        .bind((MAX_OFFERS + 1) as i64)
        .fetch_all(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
        request.truncated = rows.len() > MAX_OFFERS;
        let mut offers = Vec::new();
        let bad = |_| ApiError::internal();
        for row in rows.iter().take(MAX_OFFERS) {
            let candidate = candidate_from_row(row)?;
            let updated_at = row.try_get("updated_at").map_err(bad)?;
            if updated_at > now {
                // The book moved after we captured its clock. Do not claim
                // that a deeper, more expensive price is the best choice.
                request.truncated = true;
                continue;
            }
            let Some(priced) =
                price_candidate(&candidate, &self.fuel, &self.assumptions, self.quantity)
            else {
                request.truncated = true;
                continue;
            };
            offers.push(PlanOffer {
                id: row.try_get("id").map_err(bad)?,
                version: row.try_get("version").map_err(bad)?,
                updated_at,
                expires_at: row.try_get("expires_at").map_err(bad)?,
                priced,
            });
        }
        let plan = build_plan(&request, &offers);
        let options = comparison_rows(&request, &plan, offers, MAX_OPTIONS as usize);
        Ok((options, plan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn a_split_only_counts_a_buyer_supplied_total_not_per_tonne_or_ambient_numbers() {
        for (text, dollars) in [
            (
                "Compare 500 MT. Extra delivery charge for this split: USD 150.00.",
                150,
            ),
            (
                "Compare 500 MT. Split delivery costs $1,200 in total.",
                1200,
            ),
            ("Second barge fee is $0", 0),
            (
                "Consider splitting the purchase at a single port. Minimum net savings for a split: USD 450.00. Extra delivery charge for this split: USD 50.00.",
                50,
            ),
            (
                "可以考虑在同一港口拆分采购。 拆分采购要求的最低净节省：450.00 美元。 此次拆分的额外交付费用：50.00 美元。",
                50,
            ),
            ("Split fee is $50. Compare 500 MT of methanol.", 50),
            ("Split fee is $50. Please compare 500 MT of methanol.", 50),
            ("The extra fee for splitting is $50 total.", 50),
            ("The extra barge fee for splitting is $50 total.", 50),
            ("If we split, the extra delivery charge is $50.", 50),
            ("A second delivery costs $50 total.", 50),
            ("拆分费用是50美元。请比较。", 50),
            ("分两单需额外支付50美元配送费。", 50),
            (
                "拆分至少节省 500 美元。 此次拆分的额外交付费用：120 美元。",
                120,
            ),
        ] {
            assert!(confirmed_split_fee(text, Decimal::from(dollars)), "{text}");
            assert!(!confirmed_split_fee(text, Decimal::from(dollars + 1)));
        }
        for text in [
            "Compare 500 MT and save $50 on any split.",
            "Split costs $50 per mt",
            "Split costs $50/mt",
            "Split fee is $50 to $70.",
            "Split fee is $70. Split fee is $50.",
            "Split: $70. Split: $50.",
            "Minimum net savings for a split: USD 50.00.",
            "Second barge fee is $70; Split fee is $50.",
            "Split fee is $50. Per tonne, not total.",
            "Split fee is $50. What if that is per tonne?",
            "Split fee is $50. Compare again with $75 instead.",
            "Split fee is $50. Compare with 75.",
            "Split fee is $50. Compare at $50/MT.",
            "Split fee is $50. Please compare using that per tonne.",
            "A second delivery costs $70. Split fee is $50.",
            "拆分费用是50美元。请改为75美元。",
            "拆分费用是50美元。请按每吨计算。",
            "拆分费用是50美元。请比较每吨另加费用。",
            "拆分费用：70 美元。拆分费用：50 美元。",
            "Split fee is EUR 50",
            "Split fee is $50.75.",
            "Split fee is $50.0001.",
            "I doubt the split fee is $50",
            "If the split fee is $50, would it work?",
            "此次拆分的额外交付费用：50 美元/吨。",
        ] {
            assert!(!confirmed_split_fee(text, Decimal::from(50)), "{text}");
        }
    }

    #[test]
    fn session_constraints_can_only_narrow_the_saved_buying_preferences() {
        let prefs = ProcurementPreferences {
            allow_split: false,
            max_quote_age_minutes: Some(10),
            minimum_net_split_savings_usd: Some(Decimal::from(500)),
        };
        let constraints = Constraints {
            allow_split: Some(true),
            max_quote_age_minutes: Some(30),
            minimum_savings: Some(Decimal::from(100)),
            ..Default::default()
        };
        let book = OfferSearch {
            product_id: Uuid::new_v4(),
            window: "SPOT".into(),
            points: vec![],
            region_alias: None,
            certified_only: false,
            limit: 10,
        };
        let mut check = Check {
            origin: "Singapore".to_owned(),
            search: book,
            constraints,
            quantity: Decimal::from(100),
            fuel: super::super::fuel_properties(&super::super::compliant_cost_products()[0])
                .unwrap(),
            assumptions: super::super::voyage_assumptions(
                2027,
                Decimal::from(70),
                None,
                "Singapore",
                "Busan",
            )
            .unwrap(),
        };
        let result = check.request(Utc::now(), None, prefs);
        assert_eq!(result.origin, "Singapore");
        assert!(!result.allow_split);
        assert_eq!(result.max_quote_age_minutes, Some(10));
        assert_eq!(result.min_net_savings_usd, Decimal::from(500));
        let strict = Constraints {
            allow_split: Some(false),
            max_quote_age_minutes: Some(5),
            minimum_savings: Some(Decimal::from(700)),
            ..Default::default()
        };
        check.constraints = strict;
        let result = check.request(
            Utc::now(),
            None,
            ProcurementPreferences {
                allow_split: true,
                ..prefs
            },
        );
        assert!(!result.allow_split);
        assert_eq!(result.max_quote_age_minutes, Some(5));
        assert_eq!(result.min_net_savings_usd, Decimal::from(700));
        assert_eq!(cost(None).unwrap(), None);
        assert_eq!(cost(Some("0")).unwrap(), Some(Decimal::ZERO));
        assert!(cost(Some("1.001")).is_err());
        assert!(cost(Some("-2")).is_err());
    }
}
