//! Matched manual quotes and follow-up bids from a buyer. These values
//! can price a hypothetical only. They never establish a market or an order.
mod terms;
use super::{
    DeskArtifact, DeskRole, HistoryEvent, LoopOutcome, ToolName, TurnInput, TurnMode, amounts,
    annual::grouped, contains_cjk, tools::hedge,
};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;
use terms::Terms;
use uuid::Uuid;

// Catch a malformed price too. Letting "bid's now €2040" fall through to
// the model would let it guess the currency or revive an earlier scenario.
static CHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^
    (?:(?P<own>my\s+bid)|(?:(?:my|the)\s+)?(?:swap\s+)?(?:exit\s+)?bid)(?:['’]s|\s+is)?\s+now\b\s*(?:at\s+)?
    |^(?:(?P<own_zh>我的买价)|(?:我的)?(?:掉期(?:平仓)?|平仓)?买价)\s*(?:现在是|改为|改成|变为|降到|涨到)\s*
",
    )
    .unwrap()
});
static RATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^
    (?:每公?吨\s*)?(?P<usd>\$|usd\s+)?\s*
    (?P<price>(?:[0-9]{1,3},[0-9]{3}|[0-9]{1,6})(?:\.[0-9]{1,6})?)
    \s*(?P<suffix>美元|usd)?\s*(?:/\s*(?:mt|公?吨|tonne)|per\s+(?:mt|tonne))?
    (?:[.。]?$|(?P<more>[\s,，。.;；:：、]+[^\d\s,，./](?s:.*)))",
    )
    .unwrap()
});

fn rate(text: &str, asked_in_usd: bool) -> Option<String> {
    let c = RATE.captures(text.trim())?;
    if c.name("more").is_some() {
        return None;
    }
    usd_price(&c, asked_in_usd)
}

fn usd_price(c: &regex::Captures<'_>, asked_in_usd: bool) -> Option<String> {
    (asked_in_usd || c.name("usd").is_some() || c.name("suffix").is_some())
        .then(|| c["price"].replace(',', ""))
}

pub(super) struct Update {
    pub(super) watch_prices: Option<super::spread_chat::PriceReply>,
    // A bid with additional text can continue a conversation. Only
    // a bare bid can directly reprice a standalone hedge.
    pub(super) revises_bid: bool,
    bid: Option<String>,
    zh: bool,
}

impl Update {
    pub(super) fn bid_only(&self, text: &str, vessel: &str) -> Option<String> {
        match self.watch_prices {
            Some(super::spread_chat::PriceReply::SameCharges) => {
                super::spread_chat::comparison_bid(text, vessel).map(amounts::plain_text)
            }
            Some(super::spread_chat::PriceReply::AllCharges) => None,
            None => self.bid.clone(),
        }
    }

    pub(super) fn from_input(role: DeskRole, input: &TurnInput) -> Option<Self> {
        if role != DeskRole::Buyer
            || input.review_plan_id.is_some()
            || input.annual_brief_id.is_some()
            || input.port_comparison_id.is_some()
            || input.clarification.is_some()
        {
            return None;
        }
        let mut update = Self::parse(&input.text)?;
        if input.mode != TurnMode::Type || input.is_untrusted() {
            update.bid = None;
            update.revises_bid = false;
            update.watch_prices = None;
        }
        Some(update)
    }

    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let change = CHANGE.captures(text)?;
        // “My bid” could be a price the buyer is offering for fuel. Only
        // a qualified swap/exit bid or the neutral shorthand can reprice.
        let own = change.name("own").is_some() || change.name("own_zh").is_some();
        let tail = &text[change.get(0)?.end()..];
        let quote = RATE.captures(tail);
        let more = quote.as_ref().and_then(|c| c.name("more"));
        let price = quote
            .as_ref()
            .filter(|_| !own)
            .and_then(|c| usd_price(c, false))
            .filter(|value| {
                amounts::parse_bounded(value, rust_decimal::Decimal::ZERO, amounts::MAX_PRICE_USD)
                    .is_some()
            });
        let watch_prices = if !own && (more.is_some() || price.is_none()) {
            super::spread_chat::price_reply(text)
        } else {
            None
        };
        // A second price makes this a new question, even if the bid comes
        // first. Leave the whole message to the agent and its calculators.
        if !own
            && watch_prices.is_none()
            && let Some(extra) = more
            && amounts::quoted_numbers(&extra.as_str().to_ascii_lowercase())
                .next()
                .is_some()
        {
            return None;
        }
        let revises_bid = match watch_prices {
            Some(super::spread_chat::PriceReply::AllCharges) => false,
            Some(super::spread_chat::PriceReply::SameCharges) => true,
            None => price.is_some(),
        };
        Some(Self {
            watch_prices,
            revises_bid,
            bid: price.filter(|_| more.is_none()),
            zh: contains_cjk(text),
        })
    }

    pub(super) fn answer(self, events: &[HistoryEvent], blocked: bool) -> (String, LoopOutcome) {
        if !blocked
            && let Some(bid) = &self.bid
            && events.last().is_some_and(|event| event.adjacent)
            && let Some((output, source)) = new_bid(events, bid)
            && let Some(reply) = (if source.previous_reply.is_some() {
                lead(&output.content, self.zh)
            } else {
                conclusion(&output.content, self.zh)
            })
        {
            let outcome = LoopOutcome {
                hedge_source: Some(source),
                tool_names: vec![ToolName::CheckHedge.as_str().to_owned()],
                evidence: vec![output.content],
                artifacts: output.artifacts,
                ..LoopOutcome::default()
            };
            return (reply, outcome);
        }
        (clarify(self.zh).to_owned(), LoopOutcome::default())
    }
}

pub(super) fn clarify(zh: bool) -> &'static str {
    if zh {
        "要算价差，请告诉我现货和掉期匹配的吨数，以及每吨的掉期开仓价、现货卖价、掉期平仓买价、配送费和其他费用（美元）。有目标价差也可以一起发来。"
    } else {
        "To check the spread, send the matched tonnage and your swap entry, fuel ask, swap exit bid, delivery and other fees in USD/MT. Include your target if you have one."
    }
}

pub(super) struct Origin {
    request: Uuid,
    distance: i32,
    pub(super) previous_reply: Option<Uuid>,
}

impl Origin {
    fn new(request: Uuid) -> Self {
        Self {
            request,
            distance: 0,
            previous_reply: None,
        }
    }

    pub(super) fn inherits(&self) -> bool {
        self.distance > 0
    }

    // Both the calculation and its editor hint expire from the oldest
    // buyer message. Never slide the deadline on retry or a new bid.
    pub(super) async fn deadline(
        &self,
        conn: &mut super::PgConnection,
        thread: Uuid,
        seq: i32,
    ) -> Result<Option<super::DateTime<super::Utc>>, super::ApiError> {
        sqlx::query_scalar(
            "WITH instant AS (SELECT clock_timestamp() AS at)
             SELECT e.created_at + interval '15 minutes' FROM public.desk_events e, instant i
             WHERE e.thread_id=$1 AND e.id=$2 AND e.seq=$3::integer-$4::integer
               AND (SELECT count(*) FROM public.desk_events t
                   WHERE t.thread_id=e.thread_id AND t.seq BETWEEN e.seq AND $3
                     AND t.mode='type' AND t.user_id=e.user_id AND t.organization_id=e.organization_id
                     AND t.created_at > i.at - interval '15 minutes' AND t.created_at <= i.at
                     AND CASE WHEN (t.seq-e.seq)%2=0
                         THEN t.kind='user_text' AND (SELECT a.status FROM public.desk_turn_attempts a
                             WHERE a.user_event_id=t.id AND a.thread_id=t.thread_id
                               AND a.user_id=t.user_id AND a.organization_id=t.organization_id
                             ORDER BY a.attempt DESC LIMIT 1)='completed'
                         ELSE t.kind='assistant_turn' END) = $4 + 1
               AND NOT EXISTS (SELECT FROM public.desk_events later WHERE later.thread_id=$1 AND later.seq>$3)"
        ).bind(thread).bind(self.request).bind(seq).bind(self.distance)
            .fetch_optional(conn).await.map_err(|_| super::ApiError::database())
    }
}

fn clean_exchange(user: &HistoryEvent, answer: &HistoryEvent) -> bool {
    user.recent
        && answer.recent
        && user.kind == "user_text"
        && answer.kind == "assistant_turn"
        && user.content["attached_untrusted_text"].is_null()
        && ![
            "clarification",
            "review_plan_id",
            "annual_brief_id",
            "port_comparison_id",
        ]
        .iter()
        .any(|key| user.content.get(*key).is_some())
        && answer.content["reply_to"] == json!(user.id)
        && answer.content["guard"]["replaced"] == false
        && answer.content["guard"]["unverified"] == json!([])
        && answer.content["interrupted"] != true
        && answer.content["stopped"].is_null()
        && answer.content["proposal_ids"] == json!([])
}

// The marker is written exclusively by the typed calculator. Parse each
// buyer message separately, never the assistant's question or any examples.
fn pending(events: &[HistoryEvent]) -> Option<(Terms, Origin)> {
    let [earlier @ .., user, answer] = events else {
        return None;
    };
    if !clean_exchange(user, answer)
        || answer.content["hedge_awaiting_quotes"] != true
        || answer.content["tool_calls"] != json!([])
        || answer.shown_cards != json!([])
        || answer.evidence_cards != json!([])
        || answer.evidence_tools != json!([])
    {
        return None;
    }
    let (terms, mut origin) = complete(earlier, user.content["text"].as_str()?, user.id)?;
    if terms.has_prices() {
        return None;
    }
    origin.distance += 2;
    Some((terms, origin))
}

// A verified, single-turn result may use a provider to interpret the
// question. The reply shortcut still needs an exact match to typed amounts.
pub(super) fn initial(
    input: &TurnInput,
    outcome: &LoopOutcome,
    checked: &super::GuardedReply,
) -> Option<Origin> {
    if input.mode != TurnMode::Type
        || input.port_comparison_id.is_some()
        || checked.replaced
        || !checked.unverified.is_empty()
        || outcome.stopped.is_some()
        || !outcome.proposal_ids.is_empty()
        || outcome.tool_names != [ToolName::CheckHedge.as_str()]
    {
        return None;
    }
    let [card] = outcome.artifacts.as_slice() else {
        return None;
    };
    let raw = serde_json::to_value(card).ok()?;
    manual(&input.text, &raw).then(|| Origin::new(input.event_id))
}

fn manual(text: &str, card: &Value) -> bool {
    let Some(output) = Terms::parse(text).and_then(|t| t.calculate()) else {
        return false;
    };
    let mut expected = output.content;
    expected["hedge"]["artifact_id"] = card["artifact_id"].clone();
    expected["hedge"] == *card
}

fn new_bid(events: &[HistoryEvent], bid: &str) -> Option<(super::tools::ToolOutput, Origin)> {
    if events.last()?.content["hedge_awaiting_quotes"] == true {
        let (mut terms, origin) = pending(events)?;
        terms.finish_bid(bid)?;
        return Some((terms.calculate()?, origin));
    }
    let (previous, origin) = scenario(events)?;
    Some((hedge::reprice(&previous, bid)?, origin))
}

// Even a server-issued shortcut doesn't authorize an unverified quote.
// Replay the full scenario, including every correction in its original role.
fn scenario(events: &[HistoryEvent]) -> Option<(DeskArtifact, Origin)> {
    let [earlier @ .., user, answer] = events else {
        return None;
    };
    if !clean_exchange(user, answer) || answer.content["tool_calls"] != json!(["check_hedge"]) {
        return None;
    }
    let [raw] = answer.evidence_cards.as_array()?.as_slice() else {
        return None;
    };
    let card: DeskArtifact = serde_json::from_value(raw.clone()).ok()?;
    let text = user.content["text"].as_str()?;
    let (mut expected, mut origin) = if let Some(change) = Update::parse(text) {
        new_bid(earlier, &change.bid?)?
    } else {
        let (terms, origin) = complete(earlier, text, user.id)?;
        (terms.calculate()?, origin)
    };
    origin.distance += 2;
    origin.previous_reply = Some(answer.id);
    let replay = &mut expected.content["hedge"];
    replay["artifact_id"] = raw["artifact_id"].clone();
    (*replay == *raw).then_some((card, origin))
}

fn complete(events: &[HistoryEvent], text: &str, user: Uuid) -> Option<(Terms, Origin)> {
    match Terms::parse(text) {
        Some(fragment) if fragment.starts_position() => Some((fragment, Origin::new(user))),
        fragment => {
            let (mut terms, origin) = pending(events)?;
            if let Some(extra) = fragment {
                terms.append(extra)?;
            } else {
                terms.finish_one(text)?;
            }
            Some((terms, origin))
        }
    }
}

pub(super) struct Fragment {
    request: Uuid,
    text: String,
}

impl Fragment {
    pub(super) fn from_input(role: DeskRole, input: &TurnInput) -> Option<Self> {
        if role != DeskRole::Buyer
            || input.mode != TurnMode::Type
            || input.is_untrusted()
            || input.review_plan_id.is_some()
            || input.annual_brief_id.is_some()
            || input.port_comparison_id.is_some()
            || input.clarification.is_some()
        {
            return None;
        }
        Some(Self {
            request: input.event_id,
            text: input.text.clone(),
        })
    }

    pub(super) fn answer(self, events: &[HistoryEvent]) -> Option<(String, LoopOutcome)> {
        let asking = events
            .last()
            .is_some_and(|event| event.content["hedge_awaiting_quotes"] == true);
        // Ordinary requests should not have to run through the price grammar.
        if !asking
            && !self.text.to_ascii_lowercase().contains("long")
            && !self.text.contains("多头")
        {
            return None;
        }
        // A number alone should keep the language of the question.
        let zh = contains_cjk(&self.text)
            || (asking
                && !self.text.chars().any(char::is_alphabetic)
                && events
                    .last()
                    .and_then(|e| e.content["reply"].as_str())
                    .is_some_and(contains_cjk));
        let repeat = || (clarify(zh).to_owned(), LoopOutcome::default());
        let Some((terms, origin)) = complete(events, &self.text, self.request) else {
            return (asking && terms::quote_like(&self.text)).then(repeat);
        };
        if origin.inherits() && !events.last()?.adjacent {
            return Some(repeat());
        }
        // A complete, independent request keeps the usual verified turn.
        if !origin.inherits() && terms.has_prices() {
            return None;
        }
        if !terms.has_prices() {
            return Some((
                terms.question(zh),
                LoopOutcome {
                    hedge_source: Some(origin),
                    ..LoopOutcome::default()
                },
            ));
        }
        let Some(output) = terms.calculate() else {
            return Some(repeat());
        };
        let reply = conclusion(&output.content, zh)?;
        Some((
            reply,
            LoopOutcome {
                hedge_source: Some(origin),
                tool_names: vec![ToolName::CheckHedge.as_str().to_owned()],
                evidence: vec![output.content],
                artifacts: output.artifacts,
                ..LoopOutcome::default()
            },
        ))
    }
}

fn target_result(facts: &Value, zh: bool) -> Option<String> {
    let card = &facts["hedge"];
    Some(
        if let Some(gap) = facts["distance_to_target_usd_per_mt"].as_str() {
            let gap = grouped(gap);
            if card["target_met"] == false && facts["exit_bid_condition"] == "above" {
                let boundary = grouped(facts["exit_bid_boundary_usd_per_mt"].as_str()?);
                if zh {
                    format!("还没达标。掉期平仓买价要高于 {boundary} 美元/吨。")
                } else {
                    format!("That misses your target. You need a swap bid above ${boundary}/MT.")
                }
            } else if gap == "0" {
                if zh {
                    "价差刚好达到目标。".to_owned()
                } else {
                    "You’d be right on target.".to_owned()
                }
            } else if card["target_met"].as_bool()? {
                if zh {
                    format!("价差比目标低 {gap} 美元/吨。")
                } else {
                    format!("You’d be ${gap}/MT inside target.")
                }
            } else {
                let minimum = grouped(facts["minimum_exit_bid_usd_per_mt"].as_str()?);
                if zh {
                    format!(
                        "价差比目标高 {gap} 美元/吨。掉期平仓买价至少要达到 {minimum} 美元/吨。"
                    )
                } else {
                    format!(
                        "That puts you ${gap}/MT over target. A ${minimum}/MT swap bid would get you there."
                    )
                }
            }
        } else {
            String::new()
        },
    )
}

fn conclusion(facts: &Value, zh: bool) -> Option<String> {
    let target = target_result(facts, zh)?;
    if !target.is_empty() {
        return Some(target);
    }
    let spread = facts["hedge"]["spread_usd_per_mt"].as_str()?;
    let amount = grouped(spread.trim_start_matches('-'));
    let relation = if spread.starts_with('-') {
        if zh { "低" } else { "below" }
    } else if spread == "0" {
        return Some(if zh {
            "算上费用后，买入现货和平仓掉期的价格正好抵消。".into()
        } else {
            "After charges, the fuel price matches your swap exit bid.".into()
        });
    } else if zh {
        "高"
    } else {
        "above"
    };
    Some(if zh {
        format!("算上所有费用，现货比掉期平仓买价每吨{relation} {amount} 美元。")
    } else {
        format!("After charges, fuel is ${amount}/MT {relation} your swap exit bid.")
    })
}

fn lead(facts: &Value, zh: bool) -> Option<String> {
    let card = &facts["hedge"];
    let ask = grouped(card["physical_ask_usd_per_mt"].as_str()?);
    let delivery = grouped(card["delivery_usd_per_mt"].as_str()?);
    let other = grouped(card["other_costs_usd_per_mt"].as_str()?);
    let assumption = if zh {
        format!("按每吨现货 {ask} 美元、配送费 {delivery} 美元、其他费用 {other} 美元试算。")
    } else {
        let fees = if other == "0" {
            "no other fees".to_owned()
        } else {
            format!("${other}/MT in other fees")
        };
        format!("Still using ${ask}/MT for fuel, ${delivery}/MT for delivery and {fees}.")
    };
    let result = target_result(facts, zh)?;
    let impact = {
        let change = facts["comparison"]["effective_total_change_usd"].as_str()?;
        let size = grouped(card["quantity_mt"].as_str()?);
        let value = grouped(change.trim_start_matches('-'));
        let lower = change.starts_with('-');
        if change == "0" {
            if zh {
                "总成本不变。".to_owned()
            } else {
                "Your total cost stays the same.".to_owned()
            }
        } else if zh {
            format!(
                "{size} 吨的总成本将{} {value} 美元。",
                if lower { "减少" } else { "增加" }
            )
        } else {
            format!(
                "For {size} MT, you’d pay ${value} {}.",
                if lower { "less" } else { "more" }
            )
        }
    };
    let separator = if zh { "" } else { " " };
    Some(
        [impact, result, assumption]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(separator),
    )
}

#[cfg(test)]
mod tests;
