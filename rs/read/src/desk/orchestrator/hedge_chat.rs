//! One typed bid correction after a standalone calculation. These values
//! can price a hypothetical only. They never establish a market or an order.
use super::{
    DeskArtifact, DeskRole, HistoryEvent, LoopOutcome, ToolName, TurnInput, TurnMode, amounts,
    annual::grouped, contains_cjk, tools::hedge,
};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;
use uuid::Uuid;

// Catch a malformed price too. Letting "bid's now €2040" fall through to
// the model would let it guess the currency or revive an earlier scenario.
static CHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^
    (?:(?:my|the)\s+)?(?:swap\s+)?(?:exit\s+)?bid(?:['’]s|\s+is)?\s+now\b\s*(?:at\s+)?
    |^(?:我的)?(?:掉期(?:平仓)?|平仓)?买价\s*(?:现在是|改为|改成|变为|降到|涨到)\s*
",
    )
    .unwrap()
});
static RATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^
    (?:每公?吨\s*)?(?P<usd>\$|usd\s+)?\s*
    (?P<price>(?:[0-9]{1,3},[0-9]{3}|[0-9]{1,6})(?:\.[0-9]{1,6})?)
    \s*(?P<suffix>美元|usd)?\s*(?:/\s*(?:mt|公?吨|tonne)|per\s+(?:mt|tonne))?[.。]?$",
    )
    .unwrap()
});

pub(super) struct Update {
    pub(super) watch_prices: bool,
    bid: Option<String>,
    zh: bool,
}

impl Update {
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
            update.watch_prices = false;
        }
        Some(update)
    }

    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let rest = &text[CHANGE.find(text)?.end()..];
        let bid = RATE.captures(rest).and_then(|c| {
            (c.name("usd").is_some() || c.name("suffix").is_some())
                .then(|| c["price"].replace(',', ""))
        });
        Some(Self {
            watch_prices: bid.is_none() && super::spread_chat::price_reply(text),
            bid,
            zh: contains_cjk(text),
        })
    }

    pub(super) fn answer(self, events: &[HistoryEvent], blocked: bool) -> (String, LoopOutcome) {
        if !blocked
            && let Some(bid) = &self.bid
            && events.last().is_some_and(|event| event.adjacent)
            && let Some((card, source)) = scenario(events)
            && let Some(output) = hedge::reprice(&card, bid)
            && let Some(reply) = lead(&output.content, self.zh)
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
}

impl Origin {
    pub(super) async fn current(
        self,
        conn: &mut super::PgConnection,
        thread: Uuid,
        seq: i32,
    ) -> Result<bool, super::ApiError> {
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM public.desk_events e
                WHERE e.thread_id=$1 AND e.id=$2 AND e.seq=$3::integer-$4::integer
                  AND e.created_at > clock_timestamp()-interval '15 minutes'
                  AND NOT EXISTS (SELECT FROM public.desk_events later WHERE later.thread_id=$1 AND later.seq>$3)
            )"
        ).bind(thread).bind(self.request).bind(seq).bind(self.distance)
            .fetch_one(conn).await.map_err(|_| super::ApiError::database())
    }
}

// Repeated corrections must trace to the same recent matched long. The
// history window bounds recursion. Never inspect the assistant's prose.
fn scenario(events: &[HistoryEvent]) -> Option<(DeskArtifact, Origin)> {
    let [earlier @ .., user, answer] = events else {
        return None;
    };
    if !user.recent
        || !answer.recent
        || user.kind != "user_text"
        || answer.kind != "assistant_turn"
        || !user.content["attached_untrusted_text"].is_null()
        || [
            "clarification",
            "review_plan_id",
            "annual_brief_id",
            "port_comparison_id",
        ]
        .iter()
        .any(|key| user.content.get(*key).is_some())
        || answer.content["reply_to"] != json!(user.id)
        || answer.content["guard"]["replaced"] != false
        || answer.content["guard"]["unverified"] != json!([])
        || answer.content["interrupted"] == true
        || !answer.content["stopped"].is_null()
        || answer.content["tool_calls"] != json!(["check_hedge"])
        || answer.content["proposal_ids"] != json!([])
    {
        return None;
    }
    let [raw] = answer.evidence_cards.as_array()?.as_slice() else {
        return None;
    };
    let card: DeskArtifact = serde_json::from_value(raw.clone()).ok()?;
    let text = user.content["text"].as_str()?;
    // Verify the old card with the same exact calculator as the new one.
    let (mut expected, origin) = if let Some(change) = Update::parse(text) {
        let (previous, mut origin) = scenario(earlier)?;
        origin.distance += 2;
        (hedge::reprice(&previous, &change.bid?)?, origin)
    } else {
        if !manual(text, raw) {
            return None;
        }
        let old_bid = raw["exit_bid_usd_per_mt"].as_str()?;
        (
            hedge::reprice(&card, old_bid)?,
            Origin {
                request: user.id,
                distance: 2,
            },
        )
    };
    let replay = &mut expected.content["hedge"];
    replay["artifact_id"] = raw["artifact_id"].clone();
    (*replay == *raw).then_some((card, origin))
}

// Match each amount to its own label. A bag of numbers would also match
// a card with the ask and exit reversed. Unmatched words can name another
// voyage, book, unit or a strict target that this card cannot represent.
fn manual(text: &str, card: &Value) -> bool {
    const NUMBER: &str = r"(?:[0-9]{1,3},[0-9]{3}|[0-9]{1,6})(?:\.[0-9]{1,6})?";
    static FIELDS: LazyLock<Regex> = LazyLock::new(|| {
        let unit = r"\s*(?:usd|美元)?(?:\s*(?:/\s*(?:mt|公?吨|tonne)|per\s+(?:mt|tonne)))?";
        let rate = format!(r"(?:\$|usd|每公?吨)?\s*{NUMBER}{unit}");
        let target = format!(r"(?:(?:\$|usd|每公?吨)\s*-?|-\s*\$?)?\s*{NUMBER}{unit}");
        Regex::new(&format!(r"(?ix)
            (?P<quantity_mt>
                (?:(?:i['’]m|i\s+am)\s+)?(?:matched\s+)?long(?:\s+swap)?(?:\s+for)?\s*{NUMBER}\s*(?:mt|tonnes?)
                |(?:掉期)?多头\s*{NUMBER}\s*公?吨)
          | (?P<entry_usd_per_mt>(?:at|@|entry|开仓价|建仓价)\s*{rate})
          | (?P<physical_ask_usd_per_mt>(?:physical(?:\s+ask)?|fuel\s+ask|现货(?:卖价|价)?)\s*{rate}|{rate}\s+physical)
          | (?P<exit_bid_usd_per_mt>(?:(?:swap\s+(?:exit\s+)?|exit\s+)bid|(?:掉期(?:平仓)?|平仓)买价)\s*{rate}|{rate}\s+swap\s+bid)
          | (?P<delivery_usd_per_mt>
                (?:delivery|barging|交付费|配送费|驳船费)\s*{rate}
                |(?:{rate}|no|zero)\s+(?:delivery|barging)
                |(?:delivery|barging)\s+(?:is\s+)?included|(?:没有|无|已含)(?:配送|交付|驳船)费)
          | (?P<other_costs_usd_per_mt>
                (?:other\s+(?:costs|fees|charges)|其[他它](?:费用|成本))\s*{rate}
                |(?:{rate}|no|zero)\s+(?:other|extra|additional)\s+(?:fees|costs|charges)
                |(?:没有|无)其[他它](?:费用|成本))
          | (?P<included>all\s+(?:fees|costs|charges)\s+included|全部费用已含|费用全包)
          | (?P<target_usd_per_mt>
                (?:(?:am\s+i\s+)?inside|(?:spread\s+)?target(?:\s+is)?|目标(?:价差)?(?:不超过)?)\s*{target}
                |is\s+my\s+{target}\s*spread\s+target\s+met|在\s*{target}的目标内吗)
        ")).unwrap()
    });
    static JOIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:[\s.,，。;；?？+]|and\b|what['’]s the spread|每吨价差多少美元)*$")
            .unwrap()
    });
    static VALUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(NUMBER).unwrap());
    let mut seen = std::collections::HashSet::new();
    let mut end = 0;
    for part in FIELDS.captures_iter(text) {
        let whole = part.get(0).unwrap();
        let gap = &text[end..whole.start()];
        if !JOIN.is_match(gap)
            || (gap.ends_with('.') && whole.as_str().starts_with(|c: char| c.is_ascii_digit()))
        {
            return false;
        }
        end = whole.end();
        // Only explicit zero or included charges can match without digits.
        let number = VALUE
            .find(whole.as_str())
            .map_or("0", |v| v.as_str())
            .replace(',', "");
        let Some(amount) = amounts::parse_exact(&number) else {
            return false;
        };
        // Only the target pattern permits a minus sign.
        let amount = if whole.as_str().contains('-') {
            -amount
        } else {
            amount
        };
        for key in [
            "quantity_mt",
            "entry_usd_per_mt",
            "physical_ask_usd_per_mt",
            "exit_bid_usd_per_mt",
            "delivery_usd_per_mt",
            "other_costs_usd_per_mt",
            "target_usd_per_mt",
        ] {
            let both = matches!(key, "delivery_usd_per_mt" | "other_costs_usd_per_mt")
                && part.name("included").is_some();
            if (both || part.name(key).is_some())
                && (!seen.insert(key)
                    || card[key].as_str().and_then(amounts::parse_exact) != Some(amount))
            {
                return false;
            }
        }
    }
    JOIN.is_match(&text[end..])
        && seen.len()
            == if card["target_usd_per_mt"].is_null() {
                6
            } else {
                7
            }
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
    let result = if let Some(gap) = facts["distance_to_target_usd_per_mt"].as_str() {
        let gap = grouped(gap);
        if gap == "0" {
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
                format!("价差比目标高 {gap} 美元/吨。掉期平仓买价至少要达到 {minimum} 美元/吨。")
            } else {
                format!(
                    "That puts you ${gap}/MT over target. A ${minimum}/MT swap bid would get you there."
                )
            }
        }
    } else {
        String::new()
    };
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
mod tests {
    use super::*;

    const LONG: &str = "Long 500 MT at $2,000. Physical $2,060, delivery $20, no other costs. Swap bid $2,050. Am I inside $35/MT?";
    const CHANGE: &str = "Bid’s now $2,040";

    fn pair(text: &str, card: Value) -> [HistoryEvent; 2] {
        let user = HistoryEvent {
            id: Uuid::new_v4(),
            kind: "user_text".to_owned(),
            content: json!({"text":text}),
            evidence_cards: json!([]),
            shown_cards: json!([]),
            evidence_tools: json!([]),
            recent: true,
            adjacent: false,
        };
        let answer = HistoryEvent {
            id: Uuid::new_v4(),
            kind: "assistant_turn".to_owned(),
            content: json!({"guard":{"replaced":false,"unverified":[]}, "tool_calls":["check_hedge"],
                "proposal_ids":[], "reply_to":user.id}),
            evidence_cards: json!([card]),
            shown_cards: json!([card]),
            adjacent: true,
            ..user.clone()
        };
        [user, answer]
    }

    fn card() -> Value {
        json!({"artifact_type":"hedge_check", "artifact_id":Uuid::new_v4(), "provenance":"CALCULATED",
            "quantity_mt":"500","entry_usd_per_mt":"2000","exit_bid_usd_per_mt":"2050",
            "physical_ask_usd_per_mt":"2060","delivery_usd_per_mt":"20","other_costs_usd_per_mt":"0",
            "delivered_usd_per_mt":"2080","spread_usd_per_mt":"30","swap_gain_usd_per_mt":"50",
            "effective_usd_per_mt":"2030","target_usd_per_mt":"35","target_met":true})
    }

    fn unpriced(answer: (String, LoopOutcome)) {
        let (text, out) = answer;
        assert!(!text.chars().any(|c| c.is_ascii_digit()), "{text}");
        assert!(out.artifacts.is_empty() && out.evidence.is_empty() && out.tool_names.is_empty());
        assert!(out.proposal_ids.is_empty());
    }

    #[test]
    fn corrections_compare_with_the_last_pair_without_changing_the_basis() {
        let mut events = pair(LONG, card()).to_vec();
        let (reply, first) = Update::parse(CHANGE).unwrap().answer(&events, false);
        for part in [
            "500 MT",
            "$5,000 more",
            "$5/MT over target",
            "$2,045/MT",
            "$2,060/MT",
            "$20/MT",
            "no other fees",
        ] {
            assert!(reply.contains(part), "{reply}");
        }
        let facts = &first.evidence[0];
        assert_eq!(facts["hedge"]["spread_usd_per_mt"], "40");
        assert_eq!(facts["hedge"]["effective_usd_per_mt"], "2040");
        assert_eq!(facts["comparison"]["effective_total_change_usd"], "5000");
        assert_eq!(facts["hedge"]["target_met"], false);
        assert_eq!(facts["executable"], false);
        events[1].adjacent = false;
        events.extend(pair(CHANGE, json!(first.artifacts[0])));
        let update = || Update::parse("掉期买价现在是每吨 2,045 美元。").unwrap();
        let (reply, second) = update().answer(&events, false);
        assert!(
            reply.contains("刚好达到目标") && reply.contains("减少 2,500 美元"),
            "{reply}"
        );
        let (same, _) = Update::parse(CHANGE).unwrap().answer(&events, false);
        assert!(
            same.contains("stays the same") && same.contains("$5/MT over target"),
            "{same}"
        );
        assert_eq!(
            second.evidence[0]["comparison"]["earlier_bid_usd_per_mt"],
            "2040"
        );
        assert_eq!(
            second.evidence[0]["comparison"]["effective_total_change_usd"],
            "-2500"
        );
        assert_eq!(second.evidence[0]["hedge"]["target_met"], true);
        let source = second.hedge_source.unwrap();
        assert_eq!(source.request, events[0].id);
        assert_eq!(source.distance, 4);
        events[0].recent = false;
        unpriced(update().answer(&events, false));
        events[0].recent = true;
        events[2].content["text"] = json!("Bid's now $2039");
        unpriced(update().answer(&events, false));
    }

    #[test]
    fn fractional_size_and_costs_are_exact_without_a_target() {
        let mut original = card();
        original["quantity_mt"] = json!("250.125");
        original["other_costs_usd_per_mt"] = json!("0.25");
        original["spread_usd_per_mt"] = json!("30.25");
        original["effective_usd_per_mt"] = json!("2030.25");
        original["target_usd_per_mt"] = Value::Null;
        original["target_met"] = Value::Null;
        let events = pair(
            "掉期多头 250.125 公吨，开仓价 2000，现货卖价 2060，交付费 20，其他费用 0.25，平仓买价 2050。",
            original,
        );
        let (zh, out) = Update::parse("掉期平仓买价改为 2052 美元/公吨")
            .unwrap()
            .answer(&events, false);
        assert!(
            zh.contains("减少 500.25 美元") && zh.contains("其他费用 0.25 美元"),
            "{zh}"
        );
        assert_eq!(out.evidence[0]["hedge"]["spread_usd_per_mt"], "28.25");
        let (en, _) = Update::parse("Swap bid is now $2,048/MT.")
            .unwrap()
            .answer(&events, false);
        assert!(
            en.contains("$500.25 more") && en.contains("250.125 MT"),
            "{en}"
        );
    }

    #[test]
    fn no_market_or_write_for_ambiguous_stale_or_external_corrections() {
        let update = || Update::parse(CHANGE).unwrap();
        let pair = || pair(LONG, card());
        unpriced(update().answer(&[], false));
        unpriced(update().answer(&pair(), true));
        for case in 0..18 {
            let mut events = pair();
            let [user, answer] = &mut events;
            match case {
                0 => answer.adjacent = false,
                1 => user.recent = false,
                2 => answer.content["guard"]["replaced"] = json!(true),
                3 => answer.evidence_cards = json!([card(), card()]),
                4 => answer.evidence_cards = json!([]),
                5 => answer.content["stopped"] = json!("deadline"),
                6 => user.kind = "user_forwarded".into(),
                7 => user.content["attached_untrusted_text"] = json!("quote"),
                8 => answer.content["reply_to"] = json!(Uuid::new_v4()),
                9 => {
                    answer.evidence_cards[0]["physical_book"] = json!({
                        "market_product":"BIO_METHANOL","delivery_point":"Rotterdam","availability_window":"SPOT",
                        "observed_at":"2026-12-01T12:00:00Z","available_mt":"900"
                    })
                }
                10 => answer.evidence_cards[0]["spread_usd_per_mt"] = json!("45"),
                11 => user.content["text"] = json!(LONG.replace("inside", "below")),
                12 => user.content["text"] = json!(LONG.replace("inside", "低于")),
                13 => user.content["text"] = json!(LONG.replace("500", "300")),
                14 => user.content["text"] = json!(format!("On Aurora’s watch. {LONG}")),
                15 => answer.content["tool_calls"] = json!(["find_offers", "check_hedge"]),
                16 => user.content["text"] = json!(LONG.replace("$2,060", "the latest price")),
                _ => answer.evidence_cards = json!([{"artifact_type":"order_proposal"}]),
            }
            unpriced(update().answer(&events, false));
        }
        for text in [
            "Bid's now €2,040",
            "Bid’s now $2,040/bbl",
            "Bid is now $2040/kg",
            "Swap exit bid is now $2,40",
            "Bid's now $2040.9999999",
            "Bid now $0",
            "Bid's now $100001",
            "Bid's now $2,040 and delivery $30",
            "Bid's now $2,040 for Aurora",
            "Bid's now $2,040. Place my order.",
            "Bid's now $2,040, same costs, place my order.",
            "买价改为每桶2040美元",
            "掉期买价改为2040元",
        ] {
            unpriced(Update::parse(text).unwrap().answer(&pair(), false));
        }
    }

    #[test]
    fn only_typed_buyer_prices_can_reuse_the_previous_terms() {
        let mut input = TurnInput::from_event(
            &json!({"id":Uuid::new_v4(),"kind":"user_text","seq":4,"content":{"text":CHANGE}}),
        )
        .unwrap();
        assert!(Update::from_input(DeskRole::Supplier, &input).is_none());
        input.attached_untrusted_text = Some("bid".into());
        let events = pair(LONG, card());
        unpriced(
            Update::from_input(DeskRole::Buyer, &input)
                .unwrap()
                .answer(&events, false),
        );
        input.attached_untrusted_text = None;
        input.mode = TurnMode::Dictate;
        unpriced(
            Update::from_input(DeskRole::Buyer, &input)
                .unwrap()
                .answer(&events, false),
        );
        for text in [
            "Aurora’s swap bid is now $900",
            "Supplier bid is now $900",
            "Change my order bid to $2,040",
            "Buy 500 MT at $2,040",
        ] {
            assert!(Update::parse(text).is_none(), "{text}");
        }
    }

    #[test]
    fn bind_each_amount_to_its_original_role_before_reusing_any_prices() {
        for text in [
            LONG,
            "Matched long swap for 500 MT at 2000. Exit bid 2050, physical ask 2060, delivery 20, no other costs. Is my 35 USD/MT spread target met?",
            "What’s the spread? Long 500 MT at $2000, physical $2060 + $20 delivery + $0 other costs, swap bid $2050/MT. Inside $35/MT?",
            "掉期多头 500 吨，开仓价 2000，现货卖价 2060，交付费 20，其他费用 0，平仓买价 2050。每吨价差多少美元？在每吨 35 美元的目标内吗？",
        ] {
            assert!(manual(text, &card()), "{text}");
        }
        let mut discount = card();
        discount["target_usd_per_mt"] = json!("-35");
        assert!(manual(&LONG.replace("$35/MT", "-$35/MT"), &discount));
        assert!(!manual(LONG, &discount));
        for text in [
            LONG.replace("2,060", "2,050").replace("bid $2,050", "bid $2,060"),
            LONG.replace("delivery $20", "delivery $35").replace("inside $35", "inside $20"),
            LONG.replace("500 MT at $2,000", "2000 MT at $500"),
            LONG.replace("delivery $20, no other costs", "no delivery, $20 other fees"),
            LONG.replace("Physical", "Latest offer"),
            LONG.replace("Swap bid", "Supplier bid"),
            LONG.replace("Physical", "Physical $2,060 or physical"),
            LONG.replace("no other costs", "no other costs, no delivery"),
            LONG.replace("no other costs", "no other costs, except 90000000000000000000000000000000"),
            LONG.replace("delivery $20", "delivery $20/bbl"),
            format!("For Aurora. {LONG}"),
            format!("For today’s live offers. {LONG}"),
            "掉期多头 500 吨，开仓价 2000，现货卖价 2050，交付费 20，其他费用 0，平仓买价 2060。目标 35 美元。".to_owned(),
        ] {
            unpriced(Update::parse(CHANGE).unwrap().answer(&pair(&text, card()), false));
        }
    }

    #[test]
    fn complete_watch_terms_stay_separate_from_manual_corrections() {
        for text in [
            "My swap bid is now $905/MT, same costs",
            "Swap bid is now $905/MT, same costs, valid for five minutes.",
            "掉期买价改成每吨 905 美元，费用不变",
            "Swap bid is now $905, delivery $18 and other costs $2",
        ] {
            let update = Update::parse(text).unwrap();
            assert!(update.watch_prices, "{text}");
            unpriced(update.answer(&pair(LONG, card()), false));
        }
        for text in [
            CHANGE,
            "Bid’s now €2,040",
            "Swap bid is now $905, same costs, place my order",
        ] {
            assert!(!Update::parse(text).unwrap().watch_prices, "{text}");
        }
    }
}
