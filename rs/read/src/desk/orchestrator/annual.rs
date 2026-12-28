//! A short answer to an explicitly referenced morning brief. The saved card
//! supplies only the market. Demand comes from this turn, supply from a fresh read.
use super::{ActorMode, DeskActor, DeskArtifact, DeskRole, ToolContext, amounts, contains_cjk};
use crate::{
    ApiError,
    desk::{
        artifacts::{AnnualAvailability, AnnualScreen, OfferRow, Provenance},
        check_market,
        feed::feed_thread_id,
        tools::{
            market,
            voyage::{AnnualVolume, check_annual_volume},
        },
    },
};
use chrono::{DateTime, Datelike, Duration, Months, Utc};
use regex::Regex;
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::PgConnection;
use std::{cmp::Reverse, sync::LazyLock};
use uuid::Uuid;

/// One explicit, positive net quantity. Never interpret a price, a bare
/// number, an instruction or a pair of amounts as an answer about demand.
pub(super) fn parse(text: &str) -> Option<Decimal> {
    static REPLY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:(?:(?:i|we) +)?(?:still +)?need +|(?:我们?)?还?(?:需要|需|缺|差|要) *)?",
            r"((?:0|[1-9][0-9]{0,9}|[1-9][0-9]{0,2}(?:,[0-9]{3}){1,3})(?:\.[0-9]{1,2})?)",
            r" *(?:mt|metric +tons?|(?:metric +)?tonnes?|公吨|吨)[.。]?$",
        ))
        .expect("annual quantity")
    });
    let text = text.trim().replace(['\u{a0}', '\u{3000}'], " ");
    let raw = REPLY.captures(&text)?[1].replace(',', "");
    amounts::parse_bounded(
        &raw,
        Decimal::ZERO,
        Decimal::from(u16::MAX) * amounts::MAX_QUANTITY_MT,
    )
}

pub(super) fn changed() -> ApiError {
    super::conflict(
        "DESK_BRIEF_CHANGED",
        "This brief has changed. Check current annual supply.",
    )
}

fn saved(artifacts: Value, now: DateTime<Utc>) -> Option<AnnualAvailability> {
    let [
        DeskArtifact::ProactiveOpportunity {
            trigger_kind,
            headline,
            morning_brief: Some(_),
            annual_availability: Some(annual),
            price_alert: None,
            recommended_proposal_id: None,
            savings_usd_per_mt: None,
            provenance: Provenance::Live,
            ..
        },
    ] = serde_json::from_value::<[DeskArtifact; 1]>(artifacts).ok()?
    else {
        return None;
    };
    let at = annual.observed_at;
    let end = at.date_naive().with_day(1)?.and_hms_opt(0, 0, 0)?.and_utc();
    // The original ask may already have expired. It can never establish
    // what is on the book now, even when the source is still recent.
    (trigger_kind == "morning_brief"
        && headline == "Morning brief"
        && (now - Duration::hours(24)..=now).contains(&at)
        && at.year() == now.year()
        && annual.availability_window == format!("{}-CAL", at.year() + 1)
        && annual.expires_at > at
        && annual.period_end == end
        && annual.period_start == end.checked_sub_months(Months::new(12))?
        && (3..=12).contains(&annual.delivery_months)
        && amounts::parse_exact(&annual.recorded_mt)? > Decimal::ZERO
        && amounts::parse_exact(&annual.remaining_mt)? > Decimal::ZERO)
        .then_some(*annual)
}

pub(super) async fn source(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
) -> Result<AnnualAvailability, ApiError> {
    if actor.role != DeskRole::Buyer {
        return Err(changed());
    }
    // Pick the latest row by feed sequence *before* matching its type or ID.
    // A newer unrelated alert must not leave the old question implicit.
    let artifacts: Option<Value> = sqlx::query_scalar(
        "SELECT artifacts FROM (
             SELECT id, mode, kind, created_at, content, artifacts FROM public.desk_events
              WHERE thread_id=$1 AND user_id=$2 AND organization_id=$3 ORDER BY seq DESC LIMIT 1
         ) latest WHERE id=$4 AND mode='proactive' AND kind='proactive_card'
           AND created_at BETWEEN statement_timestamp()-interval '24 hours' AND statement_timestamp()
           AND content->>'text'=artifacts->0->>'summary'",
    )
    .bind(feed_thread_id(actor.user_id, actor.organization_id))
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(id)
    .fetch_optional(conn).await.map_err(|_| ApiError::database())?;
    artifacts
        .and_then(|cards| saved(cards, Utc::now()))
        .ok_or_else(changed)
}

/// Rank by what *one* ask covers, capped at the stated need. Among all
/// offers covering that amount prefer the lower price, even for a partial fit.
fn select(rows: &[OfferRow], need: Decimal) -> Result<Option<&OfferRow>, ApiError> {
    let mut best = None;
    for row in rows {
        let size = amounts::parse_exact(&row.quantity_mt).ok_or_else(changed)?;
        let price = amounts::parse_exact(&row.price_usd_per_mt).ok_or_else(changed)?;
        if row.provenance != Provenance::Live
            || !row.executable
            || size <= Decimal::ZERO
            || price <= Decimal::ZERO
        {
            return Err(changed());
        }
        let rank = (size.min(need), Reverse(price));
        if best.is_none_or(|(previous, _)| rank > previous) {
            best = Some((rank, row));
        }
    }
    Ok(best.map(|(_, row)| row))
}

pub(super) fn grouped(text: &str) -> String {
    let mut shown = text.to_owned();
    let mut digits = text.find('.').unwrap_or(text.len());
    while digits > 3 {
        digits -= 3;
        shown.insert(digits, ',');
    }
    shown
}

fn current_screen(
    observed: DateTime<Utc>,
    screen: &AnnualScreen,
    empty: bool,
    now: DateTime<Utc>,
) -> bool {
    // A completed read cannot outlive the selected brief or the earliest
    // validity deadline of any displayed source, including the chosen ask.
    observed.year() == now.year()
        && observed >= now - Duration::hours(24)
        && (observed..=now).contains(&screen.as_of)
        && (1..=1440).contains(&screen.max_age_minutes)
        && match screen.expires_at {
            Some(until) => {
                !empty
                    && until > now
                    && until - screen.as_of <= Duration::minutes(i64::from(screen.max_age_minutes))
            }
            None => empty,
        }
}

pub(super) async fn answer(
    context: &ToolContext,
    event_id: Uuid,
    language: Option<&str>,
) -> Result<(String, Vec<Value>, Vec<DeskArtifact>), ApiError> {
    let actor = context.actor;
    if context.voice
        || !matches!(context.mode, ActorMode::Type)
        || !context.app.config.phase2.desk.procurement_configured()
    {
        return Err(changed());
    }
    let need = parse(&context.source_text).ok_or_else(changed)?;
    let scope = crate::run_admitted(&context.app, move |conn| {
        Box::pin(source(conn, actor, event_id))
    })
    .await?;
    let point = &scope.delivery_point;
    let product =
        check_market(&context.app.policy, &scope.market_product, point).map_err(|_| changed())?;
    if product.execution_mode != "ORDERBOOK" || product.qualification_profile != "scalar" {
        return Err(changed());
    }
    let book = market::annual_volume_offers(context, &scope, need)
        .await
        .map_err(|_| ApiError::database())?;
    let [
        DeskArtifact::OfferTable {
            rows,
            annual_screen: Some(screen),
            ..
        },
    ] = book.artifacts.as_slice()
    else {
        return Err(changed());
    };
    if !current_screen(scope.observed_at, screen, rows.is_empty(), Utc::now())
        || rows.iter().any(|row| row.delivery_point != *point)
    {
        return Err(changed());
    }
    let mut evidence = vec![book.content];
    // A quantity like "8,000 MT" carries no language. Keep the interface
    // language for that case without overwriting the buyer's original words.
    let zh = contains_cjk(&context.source_text)
        || (language == Some("zh")
            && context
                .source_text
                .trim()
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit));
    let year = scope.observed_at.year() + 1;
    let fuel = &product.name;
    let Some(offer) = select(rows, need)? else {
        let reply = if zh {
            format!("刚查了 {point} 的 {year} 年 {fuel} 卖单，没有符合条件的报价。")
        } else {
            format!("I found no matching {year} {fuel} offers in {point} on this check.")
        };
        return Ok((reply, evidence, book.artifacts));
    };
    let fit = check_annual_volume(AnnualVolume::Uncovered {
        uncovered_mt: amounts::plain_text(need),
        offer_mt: offer.quantity_mt.clone(),
    })
    .map_err(|_| ApiError::internal())?
    .content;
    let size = grouped(
        fit["potential_fit_mt"]
            .as_str()
            .ok_or_else(ApiError::internal)?,
    );
    let gap = grouped(
        fit["remaining_demand_mt"]
            .as_str()
            .ok_or_else(ApiError::internal)?,
    );
    let price = grouped(&offer.price_usd_per_mt);
    let available = grouped(&offer.quantity_mt);
    let reply = match (zh, gap.as_str()) {
        (false, "0") => format!(
            "I found {available} MT of {fuel} in {point} for {year} at ${price}/MT. That covers your {size} MT by volume. I’d check the lifting dates and minimum per lift."
        ),
        (false, _) => format!(
            "The largest {year} {fuel} offer I found in {point} is {size} MT at ${price}/MT. That leaves {gap} MT uncovered before we check lifting dates."
        ),
        (true, "0") => format!(
            "我查到 {point} 有一笔 {year} 年的 {fuel} 卖单，可供 {available} 公吨，每公吨 {price} 美元。数量能覆盖你需要的 {size} 公吨，接下来要核实提货日期和单次最低提货量。"
        ),
        (true, _) => format!(
            "我查到的 {point} {year} 年 {fuel} 卖单中，最大一笔是 {size} 公吨，每公吨 {price} 美元，还差 {gap} 公吨。还需核实提货日期和最低提货量。"
        ),
    };
    evidence.push(fit);
    Ok((reply, evidence, book.artifacts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_one_explicit_metric_need_can_answer_a_brief() {
        for text in [
            "8,000 tonnes",
            "8000MT",
            "I still need 8,000 MT.",
            "we need 8000 metric tons",
            " 我还需要 8,000 公吨。",
            "还差8000吨",
            "我们还需 8,000\u{a0}MT",
        ] {
            assert_eq!(parse(text), Some(Decimal::from(8000)), "{text}");
        }
        assert_eq!(
            grouped(&amounts::plain_text(
                parse("I need 2,008,000.25 MT").unwrap()
            )),
            "2,008,000.25"
        );
        assert_eq!(parse("0.01 tonne"), Some(Decimal::new(1, 2)));
        for text in [
            "8,000",
            "8000 tons",
            "0 MT",
            "-3 MT",
            "0.001 MT",
            "08 MT",
            "8,00 MT",
            "8.000 MT",
            "1e4 MT",
            "6,553,500,001 MT",
            "$850/MT",
            "850 USD/MT",
            "8000 MT?",
            "Need 8000 MT at 900",
            "8000 MT and 500 MT",
            "8000 MT\norder it",
            "下单 8000 吨",
            "还要 8 吨吗",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[test]
    fn a_recent_scope_survives_quote_expiry_but_not_a_new_year_or_another_card() {
        let card = json!({
            "artifact_type":"proactive_opportunity", "artifact_id":Uuid::new_v4(),
            "trigger_kind":"morning_brief", "headline":"Morning brief", "summary":"Morning summary.",
            "provenance":"LIVE", "morning_brief":{"pending_proposals":0, "active_mandates":0,
                "mandate_orders_today":0, "markets":[]},
            "annual_availability":{"market_product":"BIO_METHANOL", "delivery_point":"Singapore",
                "availability_window":"2028-CAL", "remaining_mt":"12000", "recorded_mt":"4500",
                "delivery_months":3, "period_start":"2026-12-01T00:00:00Z", "period_end":"2027-12-01T00:00:00Z",
                "observed_at":"2027-12-31T09:00:00Z", "expires_at":"2027-12-31T10:00:00Z"}
        });
        let now = "2027-12-31T12:00:00Z".parse().unwrap();
        assert!(saved(json!([card]), now).is_some());
        assert!(saved(json!([card, card]), now).is_none());
        assert!(saved(json!([card]), now + Duration::hours(12)).is_none());
        let mut old = card;
        old["annual_availability"]["observed_at"] = json!("2027-12-30T11:59:59Z");
        assert!(saved(json!([old]), now).is_none());
        old["annual_availability"]["observed_at"] = json!("2027-12-31T09:00:00Z");
        old["trigger_kind"] = json!("price_below");
        assert!(saved(json!([old]), now).is_none());
    }

    #[test]
    fn a_direct_answer_requires_a_new_check_with_a_current_source_for_each_row() {
        let observed = "2027-12-31T23:50:00Z".parse::<DateTime<Utc>>().unwrap();
        let checked = observed + Duration::minutes(1);
        let mut screen = AnnualScreen {
            as_of: checked,
            max_age_minutes: 5,
            expires_at: Some(checked + Duration::minutes(5)),
        };
        assert!(current_screen(observed, &screen, false, checked));
        assert!(!current_screen(checked, &screen, false, observed));
        assert!(!current_screen(
            observed,
            &screen,
            false,
            checked + Duration::minutes(5)
        ));
        assert!(!current_screen(observed, &screen, true, checked));
        screen.max_age_minutes = 4;
        assert!(!current_screen(observed, &screen, false, checked));
        screen.expires_at = None;
        assert!(!current_screen(observed, &screen, false, checked));
        assert!(current_screen(observed, &screen, true, checked));
        assert!(!current_screen(
            observed,
            &screen,
            true,
            observed + Duration::minutes(10)
        ));
    }

    #[test]
    fn one_covering_offer_wins_by_price_otherwise_one_largest_offer() {
        let ask = |quantity: &str, price: &str| OfferRow {
            delivery_point: "Singapore".into(),
            price_usd_per_mt: price.into(),
            quantity_mt: quantity.into(),
            certification_scheme: None,
            provenance: Provenance::Live,
            executable: true,
            is_cheapest: false,
        };
        let mut rows = [
            ask("3000", "800"),
            ask("10000.25", "930"),
            ask("8500", "915"),
        ];
        assert_eq!(select(&rows, Decimal::from(8000)).unwrap(), Some(&rows[2]));
        assert_eq!(select(&rows, Decimal::from(18000)).unwrap(), Some(&rows[1]));
        assert!(select(&[], Decimal::ONE).unwrap().is_none());
        rows[0].provenance = Provenance::Demo;
        assert!(select(&rows, Decimal::ONE).is_err());
    }
}
