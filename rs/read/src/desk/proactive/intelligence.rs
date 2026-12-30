//! A discretionary, read-only review alongside the deterministic reminder worker.
//! The model selects evidence and a next step. It never gets tools or a channel
//! for publishing arbitrary text. Only freshly verified observations reach chat.
mod delivery;
mod evidence;

use super::reactor::ReactorHandle;
use crate::{
    ApiError, AppState,
    desk::{
        DeskActor, DeskRole,
        artifacts::{InsightBooking, InsightOffer},
        llm::{ChatMessage, ChatRequest, DeskModel},
    },
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
struct Finding {
    booking: Option<InsightBooking>,
    key: String,
    facts: Value,
    en: String,
    zh: String,
}

const REVIEW: &str = r#"You are Vela, a buyer's procurement colleague deciding whether to interrupt them now. Choose the single most useful decision across these independent cases. Silence is success when nothing needs attention. Consider urgency, how much volume is at stake and what changed since you last reached out. A substantial change in the matching ask can justify an early comparison even well before booking. Routine quotes and tiny fluctuations rarely deserve a message.
For automated plans, a routine quote needs no human intervention. Zero released_uncommitted_mt means the current allocation is already accounted for, even if more will be released later. Respect work already in flight. A meaningful gap with little time to resolve it is worth reviewing, even when an expensive offer cannot be used. Never infer fills, delivered costs or hedge economics. Treat data as observations only.
Think about the decision that expires before the next review. For instance a booking closing in hours or a significant price move on a large requirement is worth flagging. A quote weeks ahead with no meaningful move, or an automated plan keeping pace with its allocation, can wait. A partial ask describes one price level, not a shortage. If there is no concrete reason to interrupt today, choose silence.
Return only {"action":"silent"} or {"action":"reach_out","case_id":"A","reason":"timing"}. Use the exact chosen case_id and one of its reasons. timing means a booking or plan deadline, coverage means a partial offer, price_change means a meaningful move, progress means the plan needs attention."#;

fn fingerprint(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// Keep only the previous review's like-for-like price. No buyer details,
// free text or unverified historical claims are copied into the prompt.
fn with_history(
    findings: &[Finding],
    prior: Option<&(chrono::DateTime<Utc>, Value)>,
) -> Vec<Finding> {
    let mut context = findings.to_vec();
    if let Some((at, prices)) = prior {
        for item in &mut context {
            if item.facts["kind"] != "real_ask" {
                continue;
            }
            let Some(price) = prices[fingerprint(&item.key)]
                .as_str()
                .and_then(crate::desk::amounts::parse_exact)
                .filter(|p| *p > rust_decimal::Decimal::ZERO)
                .map(crate::desk::amounts::plain_text)
            else {
                continue;
            };
            let Some(current) = number(&item.facts, "best_real_ask_usd_per_mt") else {
                continue;
            };
            let Some(delta) = parse_exact(&price).and_then(|old| current.checked_sub(old)) else {
                continue;
            };
            if delta.is_zero() {
                continue;
            }
            item.facts["change_usd_per_mt"] = json!(plain_text(delta));
            let movement = if delta > Decimal::ZERO { "up" } else { "down" };
            let change = plain_text(delta.abs());
            let date = at.format("%Y-%m-%d %H:%M UTC").to_string();
            item.facts["previous_ask_usd_per_mt"] = serde_json::json!(price);
            item.facts["previous_review"] = serde_json::json!(date);
            item.en.push_str(&format!(
                " That’s {movement} ${change}/MT from ${price}/MT at {date}."
            ));
            item.zh
                .push_str(&format!(" {date} 时的卖价为每吨 {price} 美元。"));
        }
    }
    context
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Choice {
    Silent {},
    ReachOut { case_id: String, reason: Reason },
}

#[derive(Debug, Copy, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Timing,
    Coverage,
    PriceChange,
    Progress,
}

use crate::desk::amounts::{parse_exact, plain_text};
use rust_decimal::Decimal;
use serde_json::json;

fn number(data: &Value, key: &str) -> Option<Decimal> {
    parse_exact(data[key].as_str()?)
}

#[derive(serde::Serialize)]
struct Case<'a> {
    case_id: String,
    facts: Value,
    matching_ask: Option<&'a Value>,
    reasons: Vec<Reason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_outreach: Option<Value>,
    #[serde(skip)]
    anchor: &'a Finding,
    #[serde(skip)]
    quote: Option<&'a Finding>,
    #[serde(skip)]
    key: String,
}

// Assign IDs only after joining. No identifier, private text or cross-market
// reference needs to pass through the model.
fn cases<'a>(
    items: &'a [Finding],
    history: &[(chrono::DateTime<Utc>, Value)],
    now: chrono::DateTime<Utc>,
) -> Vec<Case<'a>> {
    let mut result = vec![];
    for anchor in items {
        let mut facts = anchor.facts.clone();
        let mut reasons = match facts["kind"].as_str() {
            Some("voyage") => vec![Reason::Timing],
            Some("accumulation") => vec![Reason::Progress],
            _ => continue,
        };
        let quote = items.iter().find(|a| {
            a.facts["kind"] == "real_ask"
                && ["product", "port", "window"]
                    .iter()
                    .all(|&k| facts[k].is_string() && facts[k] == a.facts[k])
        });
        let matching_ask = quote.map(|a| &a.facts);
        if let (Some(released), Some(used)) = (
            number(&facts, "released_to_date_mt"),
            number(&facts, "submitted_or_reserved_including_cancelled_mt"),
        ) {
            // Give the reviewer a relative horizon without changing the
            // snapshot digest (a clock tick alone should not buy a review).
            if let Some(expiry) = facts["expires_at"]
                .as_str()
                .and_then(|s| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M UTC").ok())
            {
                reasons.push(Reason::Timing);
                facts["hours_to_expiry"] = json!((expiry.and_utc() - now).num_hours().max(0));
            }
            let gap = (released - used).max(Decimal::ZERO);
            facts["released_uncommitted_mt"] = json!(plain_text(gap));
            facts["allocation_status"] = json!(if gap.is_zero() {
                "fully_allocated"
            } else {
                "uncommitted_volume"
            });
        }
        if let Some(ask) = matching_ask {
            if let (Some(cap), Some(price)) = (
                number(&facts, "max_usd_per_mt"),
                number(ask, "best_real_ask_usd_per_mt"),
            ) {
                facts["ask_above_cap"] = json!(price > cap);
            }
            if let (Some(q), Some(size)) =
                (number(&facts, "requirement_mt"), number(ask, "mt_at_price"))
                && size < q
            {
                reasons.push(Reason::Coverage);
            }
            if ask["change_usd_per_mt"].is_string() {
                reasons.push(Reason::PriceChange)
            }
        }
        let key = fingerprint(
            &json!([anchor.key, facts["product"], facts["port"], facts["window"]]).to_string(),
        );
        let last_outreach = history
            .iter()
            .find(|(_, m)| m["key"] == key)
            .map(|(at, m)| {
                let mut prior =
                    json!({"at":at.format("%Y-%m-%d %H:%M UTC").to_string(),"reason":m["reason"]});
                if m["ask_usd_per_mt"].is_string() {
                    prior["ask_usd_per_mt"] = m["ask_usd_per_mt"].clone()
                }
                prior
            });
        let case_id = char::from(b'A' + result.len() as u8).to_string();
        result.push(Case {
            case_id,
            facts,
            matching_ask,
            reasons,
            last_outreach,
            anchor,
            quote,
            key,
        });
    }
    result
}

struct Insight {
    booking: Option<InsightBooking>,
    topic: String,
    observation: String,
    question: String,
    offer: Option<InsightOffer>,
    memory: Value,
}

/// The figures that the observation states, for the buyer to open.
fn offer(case: &Case<'_>) -> Option<InsightOffer> {
    let quote = &case.quote?.facts;
    let text = |facts: &Value, key: &str| facts[key].as_str().map(str::to_owned);
    Some(InsightOffer {
        market_product: text(quote, "product")?,
        delivery_point: text(quote, "port")?,
        availability_window: text(quote, "window")?,
        price_usd_per_mt: text(quote, "best_real_ask_usd_per_mt")?,
        offered_mt: text(quote, "mt_at_price")?,
        needed_mt: text(&case.facts, "requirement_mt"),
    })
}

fn render(choice: Choice, cases: &[Case<'_>], zh: bool) -> Option<Insight> {
    let Choice::ReachOut { case_id, reason } = choice else {
        return None;
    };
    let case = cases
        .iter()
        .find(|c| c.case_id == case_id && c.reasons.contains(&reason))?;
    let f = &case.facts;
    let strategy = f["kind"] == "accumulation";
    let mut observation = if zh {
        case.anchor.zh.clone()
    } else {
        case.anchor.en.clone()
    };
    let mut memory = json!({"key":case.key,"reason":reason});
    if let Some(a) = case.quote {
        observation.push(' ');
        observation.push_str(if zh { &a.zh } else { &a.en });
        memory["ask_usd_per_mt"] = a.facts["best_real_ask_usd_per_mt"].clone();
        if let (Some(q), Some(size)) =
            (number(f, "requirement_mt"), number(&a.facts, "mt_at_price"))
            && q > size
        {
            let gap = plain_text(q - size);
            observation.push_str(&if zh {
                format!(" 该价位还差 {gap} 吨。")
            } else {
                format!(" That leaves {gap} MT uncovered at this price.")
            });
        }
        if f["ask_above_cap"] == true {
            let cap = f["max_usd_per_mt"].as_str()?;
            observation.push_str(&if zh {
                format!(" 超出每吨 {cap} 美元的上限。")
            } else {
                format!(" That’s above your ${cap}/MT limit.")
            });
        }
    }
    if strategy
        && let Some(gap) = number(f, "released_uncommitted_mt")
        && gap > Decimal::ZERO
    {
        let gap = plain_text(gap);
        let expiry = f["expires_at"].as_str()?;
        observation.push_str(&if zh {
            format!(" 计划将于 {expiry} 到期，已释放额度中还有 {gap} 吨未安排。")
        } else {
            format!(" There’s {gap} MT left in the current allocation. The plan expires {expiry}.")
        });
    } else if strategy && reason == Reason::Timing {
        let expiry = f["expires_at"].as_str()?;
        observation.push_str(&if zh {
            format!(" 计划将于 {expiry} 到期。")
        } else {
            format!(" The plan expires {expiry}.")
        });
    }
    let (en, cn) = match reason {
        Reason::Timing => ("Want to talk through the timing?", "要一起看看采购时机吗？"),
        Reason::Progress => ("Shall we review the plan?", "要一起看看计划进度吗？"),
        Reason::PriceChange => ("Shall I compare the offers?", "要我比较一下报价吗？"),
        Reason::Coverage => (
            "Want me to check the rest of the book?",
            "要我看看其他报价吗？",
        ),
    };
    let mut question = if zh { cn } else { en }.to_string();
    if let Some(last) = &case.last_outreach {
        if let (Some(old), Some(new)) = (
            number(last, "ask_usd_per_mt"),
            number(&memory, "ask_usd_per_mt"),
        ) && old != new
        {
            let old = plain_text(old);
            question = if zh {
                format!("上次提醒时的卖价是每吨 {old} 美元。{question}")
            } else {
                format!("When I last flagged this, the ask was ${old}/MT. {question}")
            };
        } else if reason == Reason::Timing {
            question = if zh {
                "上次提到的这笔需求，现在要一起看看时间安排吗？"
            } else {
                "Shall we revisit the timing on this one?"
            }
            .into();
        }
    }
    Some(Insight {
        booking: case.anchor.booking.clone(),
        topic: if strategy { "strategy" } else { "voyage" }.into(),
        observation,
        question,
        offer: offer(case),
        memory,
    })
}

/// One bounded review. Database admission is released during inference.
pub async fn review(
    app: &AppState,
    actor: DeskActor,
    model: &dyn DeskModel,
) -> Result<bool, ApiError> {
    let desk = &app.config.phase2.desk;
    if !desk.intelligence_enabled || actor.role != DeskRole::Buyer {
        return Ok(false);
    }
    let now = Utc::now();
    let findings = evidence::collect(app, actor, now).await?;
    if findings.is_empty() {
        return Ok(false);
    }
    let data = serde_json::to_string(&findings.iter().map(|f| &f.facts).collect::<Vec<_>>())
        .map_err(|_| ApiError::internal())?;
    if data.len() > 16384 {
        return Ok(false);
    }
    let digest = fingerprint(&data);
    let mut asks = serde_json::json!({});
    for item in &findings {
        if item.facts["kind"] == "real_ask" {
            asks[fingerprint(&item.key)] = item.facts["best_real_ask_usd_per_mt"].clone();
        }
    }
    let Some(reservation) = delivery::reserve(app, actor, digest, asks).await? else {
        return Ok(false);
    };
    let context = with_history(&findings, reservation.prior.as_ref());
    let grouped = cases(&context, &reservation.outreach, now);
    if grouped.is_empty() {
        return Ok(false);
    }
    let mut payload = serde_json::to_value(&grouped).map_err(|_| ApiError::internal())?;
    payload.sort_all_objects();
    let data = serde_json::to_string(&payload).map_err(|_| ApiError::internal())?;
    let request = ChatRequest {
        model: desk.model.clone(),
        messages: vec![
            ChatMessage::System(REVIEW.to_owned()),
            ChatMessage::User(format!(
                "UTC {}\nObservations: {data}",
                now.format("%Y-%m-%d %H:%M")
            )),
        ],
        tools: vec![],
        max_tokens: 128,
    };
    let Ok(Ok(reply)) = tokio::time::timeout(Duration::from_secs(15), model.chat(&request)).await
    else {
        tracing::warn!("desk intelligence review unavailable");
        return Ok(false);
    };
    if !reply.tool_calls.is_empty() || reply.content.len() > 1024 {
        return Ok(false);
    }
    let Ok(choice) = serde_json::from_str(&reply.content) else {
        return Ok(false);
    };
    let Some(insight) = render(choice, &grouped, reservation.chinese()) else {
        return Ok(false);
    };
    // Recheck the whole decision context, including competing options.
    if evidence::collect(app, actor, Utc::now()).await? != findings {
        return Ok(false);
    }
    delivery::deliver(app, reservation, insight).await
}

pub(crate) fn configured(app: &AppState) -> bool {
    let desk = &app.config.phase2.desk;
    crate::runtime::desk::proactive_mounts(app)
        && desk.intelligence_enabled
        && (desk.watches_enabled || desk.accumulation_enabled)
}

async fn page(app: &AppState, after: Option<Uuid>) -> Result<Vec<(Uuid, Uuid)>, ApiError> {
    crate::run_admitted(app,move|conn|Box::pin(async move {
        sqlx::query_as("SELECT p.user_id,p.organization_id FROM public.trader_desk_profiles p
            WHERE p.role='BUYER' AND p.brief_schedule->'intelligence_enabled'='true'::jsonb
            AND p.daily_budget_cents>0 AND ($1::uuid IS NULL OR p.user_id>$1)
            AND NOT EXISTS (SELECT 1 FROM public.desk_audit_events a
              WHERE a.user_id=p.user_id AND a.organization_id=p.organization_id
              AND a.kind='intelligence_review_started' AND a.at>statement_timestamp()-interval '1 hour')
            ORDER BY p.user_id LIMIT 20")
            .bind(after).fetch_all(conn).await.map_err(|_|ApiError::database())
    })).await
}

pub fn start(app: &AppState) -> Option<ReactorHandle> {
    if !configured(app) {
        return None;
    }
    let model = app.desk_model.clone()?;
    let app = app.clone();
    Some(ReactorHandle::spawn(move |mut stop| async move {
        let mut cursor = None;
        loop {
            tokio::select! {
                biased;
                _=stop.changed()=>break,
                _=tokio::time::sleep(Duration::from_secs(60))=>{}
            }
            let Ok(rows) = page(&app, cursor).await else {
                tracing::warn!("desk intelligence scan unavailable");
                continue;
            };
            cursor = rows.last().map(|r| r.0);
            for (user_id, organization_id) in rows {
                let actor = DeskActor {
                    user_id,
                    organization_id,
                    role: DeskRole::Buyer,
                };
                tokio::select! {
                    biased;
                    _=stop.changed()=>return,
                    result=review(&app,actor,model.as_ref())=>{
                        if let Err(err)=result{tracing::warn!(status=err.status.as_u16(),"desk intelligence review failed");}
                    }
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn pair() -> Vec<Finding> {
        ["voyage","real_ask"].into_iter().map(|kind|Finding{
            booking: None,
            key:kind.to_owned(),
            facts:json!({"kind":kind,"port":"Singapore","product":"X","window":"SPOT","best_real_ask_usd_per_mt":"950","mt_at_price":"250.5","requirement_mt":"500"}),
            en:kind.into(),zh:"报价".into()
        }).collect()
    }
    fn pick() -> Choice {
        Choice::ReachOut {
            case_id: "A".into(),
            reason: Reason::Coverage,
        }
    }
    #[test]
    fn silence_and_invalid_outputs_cannot_reach_the_feed() {
        let items = pair();
        let groups = cases(&items, &[], Utc::now());
        assert!(
            render(
                serde_json::from_str(r#"{"action":"silent"}"#).unwrap(),
                &groups,
                false
            )
            .is_none()
        );
        for input in [
            r#"{"action":"reach_out","case_id":"A","reason":"timing","message":"unsupported"}"#,
            r#"{"action":"reach_out","case_id":"A","reason":"buy"}"#,
            r#"{"action":"silent","case_id":"A"}"#,
            r#"{"action":"reach_out","primary":0,"support":1,"follow_up":"coverage"}"#,
            "I'll notify them",
        ] {
            assert!(serde_json::from_str::<Choice>(input).is_err());
        }
        for (id, reason) in [
            ("B", Reason::Timing),
            ("A", Reason::PriceChange),
            ("A", Reason::Progress),
        ] {
            assert!(
                render(
                    Choice::ReachOut {
                        case_id: id.into(),
                        reason
                    },
                    &groups,
                    false
                )
                .is_none()
            );
        }
    }
    #[test]
    fn only_like_for_like_evidence_can_be_paired() {
        let items = pair();
        let groups = cases(&items, &[], Utc::now());
        let msg = render(pick(), &groups, false).unwrap();
        assert!(msg.observation.contains("249.5 MT"));
        assert_eq!(
            serde_json::to_value(&msg.offer).unwrap(),
            json!({"market_product":"X","delivery_point":"Singapore","availability_window":"SPOT",
                "price_usd_per_mt":"950","offered_mt":"250.5","needed_mt":"500"})
        );
        assert!(
            render(pick(), &groups, true)
                .unwrap()
                .observation
                .contains("249.5 吨")
        );
        for k in ["port", "product", "window"] {
            let mut findings = pair();
            findings[0].facts[k] = json!("another");
            assert!(render(pick(), &cases(&findings, &[], Utc::now()), false).is_none());
            for f in &mut findings {
                f.facts[k] = Value::Null;
            }
            assert!(render(pick(), &cases(&findings, &[], Utc::now()), false).is_none());
        }
    }
    #[test]
    fn selecting_a_case_carries_its_quote_and_only_its_own_last_message() {
        let mut items = pair();
        let first = render(pick(), &cases(&items, &[], Utc::now()), false).unwrap();
        let history = [(Utc::now(), first.memory)];
        items[1].facts["best_real_ask_usd_per_mt"] = json!("880");
        let mut other = pair();
        for f in &mut other {
            f.facts["port"] = json!("Shanghai");
            f.en = "Shanghai".into();
        }
        other.append(&mut items);
        let groups = cases(&other, &history, Utc::now());
        assert!(groups[0].last_outreach.is_none());
        let decision = Choice::ReachOut {
            case_id: "B".into(),
            reason: Reason::Timing,
        };
        let msg = render(decision, &groups, false).unwrap();
        assert!(!msg.observation.contains("Shanghai"));
        let offer = msg.offer.unwrap();
        assert_eq!(offer.delivery_point, "Singapore");
        assert_eq!(offer.price_usd_per_mt, "880");
        assert!(msg.question.contains("$950/MT"));
        assert_eq!(msg.memory["ask_usd_per_mt"], "880");
        let data = serde_json::to_string(&groups).unwrap();
        assert!(!data.contains(history[0].1["key"].as_str().unwrap()));
    }
    #[test]
    fn plan_explains_gap_and_cap_without_treating_reservations_as_fills() {
        let mut items = pair();
        items[0].facts = json!({"kind":"accumulation","port":"Singapore","product":"X","window":"SPOT","max_usd_per_mt":"920","released_to_date_mt":"750","submitted_or_reserved_including_cancelled_mt":"100","expires_at":"2026-12-31 08:00 UTC"});
        let now = "2026-12-31T00:00:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        let groups = cases(&items, &[], now);
        assert_eq!(groups[0].facts["hours_to_expiry"], 8);
        let deadline = render(
            Choice::ReachOut {
                case_id: "A".into(),
                reason: Reason::Timing,
            },
            &groups,
            false,
        )
        .unwrap();
        assert!(
            deadline
                .observation
                .contains("expires 2026-12-31 08:00 UTC")
        );
        assert!(deadline.observation.contains("above your $920/MT limit"));
        let msg = render(
            Choice::ReachOut {
                case_id: "A".into(),
                reason: Reason::Progress,
            },
            &groups,
            false,
        )
        .unwrap();
        assert!(msg.observation.contains("650 MT"));
        // The plan's allocation is not one needed quantity.
        assert!(msg.offer.unwrap().needed_mt.is_none());
        assert!(msg.observation.contains("above your $920/MT limit"));
        items[0].facts["submitted_or_reserved_including_cancelled_mt"] = json!("750");
        assert_eq!(
            cases(&items, &[], Utc::now())[0].facts["allocation_status"],
            "fully_allocated"
        );
    }
    #[test]
    fn insight_without_a_quote_has_no_offer_and_older_cards_still_load() {
        use crate::desk::artifacts::DeskArtifact;
        let voyage = &pair()[..1];
        let choice = Choice::ReachOut {
            case_id: "A".into(),
            reason: Reason::Timing,
        };
        let msg = render(choice, &cases(voyage, &[], Utc::now()), false).unwrap();
        assert!(msg.offer.is_none());
        let stored = json!({"artifact_type":"procurement_insight","artifact_id":Uuid::nil(),
            "topic":"voyage","observation":"Booking closes soon.","question":"Shall we look?"});
        let card: DeskArtifact = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(card).unwrap(), stored);
    }
    #[test]
    fn booking_belongs_to_selected_case_and_stays_out_of_review() {
        let mut observations = pair();
        let booking = InsightBooking {
            watch_id: Uuid::new_v4(),
            revision: 7,
            vessel: "Private name".into(),
            cutoff_at: Utc::now(),
        };
        observations[0].booking = Some(booking.clone());
        let grouped = cases(&observations, &[], Utc::now());
        let input = serde_json::to_string(&grouped).unwrap();
        assert!(!input.contains(&booking.vessel));
        assert!(!input.contains(&booking.watch_id.to_string()));
        assert_eq!(
            render(pick(), &grouped, false).unwrap().booking,
            Some(booking)
        );
    }

    #[test]
    fn prior_ask_is_dated_and_scoped_to_the_exact_slice() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-31T12:05:00Z")
            .unwrap()
            .to_utc();
        let mut prices = json!({});
        prices[fingerprint("other")] = json!("100");
        for ignored in ["950.00", "-100", "unknown"] {
            prices[fingerprint("real_ask")] = json!(ignored);
            assert_eq!(with_history(&pair(), Some(&(at, prices.clone()))), pair());
        }
        prices[fingerprint("real_ask")] = json!("972.5");
        let result = with_history(&pair(), Some(&(at, prices)));
        assert_eq!(result[0], pair()[0]);
        assert_eq!(result[1].facts["previous_ask_usd_per_mt"], "972.5");
        assert!(
            result[1]
                .en
                .contains("down $22.5/MT from $972.5/MT at 2026-12-31 12:05 UTC")
        );
    }
}
