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
        "Swap bid is now €1,120/mt, delivered $1,150/mt.",
        "Bid's now $2,040/bbl and delivery $30",
        "Bid’s now $2,040 /bbl and delivery $30",
        "Bid's now $2,040 for B30 at 13:00",
        "Bid's now $2040.9999999",
        "Bid now $0",
        "Bid's now $100001",
        "Bid's now $2,040 for Aurora",
        "Bid's now $2,040. Place my order.",
        "Bid's now $2,040, same costs, place my order.",
        "My bid is now $2040",
        "My   bid's now $2,040/MT",
        "我的买价改为2040美元",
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
        "Swap bid is now $1,120/mt and delivered is $1,150/mt. What's my spread?",
        "掉期买价改为1120美元/吨，到船价1150美元/吨，价差是多少？",
        "Swap bid is now $1,120/mt and\ndelivered is $1,150/mt.",
        "Bid's now $2,040 and delivery $30",
        "My swap exit bid is now USD 2040. Fuel 2060 plus 20 delivery, fees 9 USD.",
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
    let mut strict = card();
    strict["target_comparator"] = json!("lt");
    for text in [
        "What’s the spread? Long 500 MT at $2000, physical $2060 + $20 delivery + $0 other costs, swap bid $2050/MT. Target below $35/MT.",
        "掉期多头 500 吨，开仓价 2000，现货卖价 2060，交付费 20，其他费用 0，平仓买价 2050。每吨价差多少美元？目标价差低于35美元/吨。",
    ] {
        assert!(manual(text, &strict), "{text}");
        assert!(!manual(text, &card()), "{text}");
    }
    let mut discount = card();
    discount["target_usd_per_mt"] = json!("-35");
    discount["target_met"] = json!(false);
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
fn only_a_sole_bid_can_reuse_the_previous_delivery_and_fees() {
    let bid = |text: &str| Update::parse(text).and_then(|u| u.bid_only(text, "Aurora"));
    for request in [
        "Swap bid is now $2,054/MT.",
        "My swap bid is now $2,054/MT. Same costs.",
        "掉期买价改成每吨 2054 美元，费用不变",
    ] {
        assert_eq!(bid(request).as_deref(), Some("2054"), "{request}");
    }
    for request in [
        "Swap bid is now $2,054/MT for Vega, same costs.",
        "Swap bid is now 2054 NOK, same costs.",
        "Swap bid is now $78 per barrel. Same costs.",
        "Swap bid is now $78/bbl.",
        "Swap bid is now $2,054, free delivery.",
        "Swap bid is now $2,054/MT. Same costs. Am I inside?",
        "Swap bid is now $2,054/MT. Delivery $12. Fees $3.",
        "My bid is now $2,054.",
    ] {
        assert_eq!(bid(request), None, "{request}");
    }
}

#[test]
fn complete_watch_terms_stay_separate_from_manual_corrections() {
    for text in [
        "Swap bid is now $2,045/MT. Same costs.",
        "Swap bid is now $2,045/MT. Same costs. Am I still inside?",
        "掉期买价改成每吨 905 美元，其他不变，这样还行吗？",
        "掉期买价改成每吨 905 美元，费用不变",
    ] {
        let update = Update::parse(text).unwrap();
        assert!(update.revises_bid, "{text}");
        assert!(update.bid.is_none(), "{text}");
    }
    for text in [
        "Swap bid is now $0, delivery $18 and other costs $2",
        "Swap bid is now $905, delivery $18 and other costs $2",
        "Swap bid is now €905, same costs",
        "Swap bid is now $0/MT. Am I still inside?",
        "Swap bid is now $100001/MT. Same costs. Any good?",
        "Swap bid is now $905/bbl. Still inside?",
        "My bid is now $905, same costs",
    ] {
        assert!(!Update::parse(text).unwrap().revises_bid, "{text}");
    }
    for text in [
        "My swap bid is now $905/MT, same costs",
        "Swap bid is now $905/MT, same costs, valid for five minutes.",
        "掉期买价改成每吨 905 美元，费用不变",
        "Swap bid is now $905, delivery $18 and other costs $2",
    ] {
        let update = Update::parse(text).unwrap();
        assert!(update.watch_prices.is_some(), "{text}");
        unpriced(update.answer(&pair(LONG, card()), false));
    }
    for text in [
        CHANGE,
        "Bid’s now €2,040",
        "Swap bid is now $905, same costs, place my order",
    ] {
        assert!(
            Update::parse(text).unwrap().watch_prices.is_none(),
            "{text}"
        );
    }
}

const SETUP: &str = "500 MT of biomethanol in Rotterdam. I’m long a matched swap at $2,000/MT. Are we inside my $35 spread?";
const PRICES: &str =
    "$2,060 physical, $20 delivery and a $2,050 swap bid per tonne. No other fees.";

fn question(text: &str) -> [HistoryEvent; 2] {
    let [user, mut response] = pair(text, card());
    response.shown_cards = json!([]);
    response.evidence_cards = json!([]);
    response.content["tool_calls"] = json!([]);
    response.content["hedge_awaiting_quotes"] = json!(true);
    // Neither these prices nor the example costs may enter the result.
    response.content["reply"] = json!("Use $999 for the ask and $100 delivery.");
    [user, response]
}

fn fragment(text: &str) -> Fragment {
    Fragment {
        text: text.to_owned(),
        request: Uuid::new_v4(),
    }
}

#[test]
fn the_quote_uses_each_buyer_price_once_across_turns() {
    for (basis, prices) in [
        (SETUP, PRICES),
        (
            SETUP,
            "Fuel is $2060, delivery is $20 and the swap bid is $2050. No other costs.",
        ),
        (
            "I'm long a matched 500 MT swap at $2,000/MT. Target $35.",
            "Fuel is $2060 plus $20 delivery and a $2050 swap bid. No other fees.",
        ),
        (
            "我有 500 吨匹配的多头掉期，建仓价每吨 2,000 美元。价差到 35 美元了吗？",
            "现货卖价 2,060 美元，配送 20 美元/吨。掉期买价 2,050，没有其他费用。",
        ),
    ] {
        let (prompt, pending) = fragment(basis).answer(&[]).unwrap();
        assert!(
            prompt.contains("swap exit bid") || prompt.contains("掉期平仓买价"),
            "{prompt}"
        );
        assert!(pending.artifacts.is_empty() && pending.tool_names.is_empty());
        let mut events = question(basis).to_vec();
        let (_, checked) = fragment(prices).answer(&events).unwrap();
        assert_eq!(checked.evidence[0]["hedge"]["spread_usd_per_mt"], "30");
        let start = checked.hedge_source.unwrap();
        assert_eq!(start.request, events[0].id);
        assert_eq!(start.distance, 2);
        assert!(start.previous_reply.is_none());
        events.extend(pair(prices, checked.evidence[0]["hedge"].clone()));
        let (reply, changed) = Update::parse(CHANGE).unwrap().answer(&events, false);
        assert!(reply.contains("$5,000 more"), "{reply}");
        let source = changed.hedge_source.unwrap();
        assert_eq!(source.request, events[0].id);
        assert_eq!(source.distance, 4);
        assert_eq!(source.previous_reply, Some(events[3].id));
    }
}

#[test]
fn a_revised_bid_keeps_the_strict_spread_limit_across_messages() {
    for (setup, prices, bid, condition) in [
        (
            "Long 500 MT at $2000. Target below $35/MT.",
            PRICES,
            "Bid’s now $2045",
            "above $2,045",
        ),
        (
            "我有500吨多头掉期，开仓价2000美元。",
            "目标价差低于35美元/吨。现货2060美元，配送费20美元，掉期买价2050美元，没有其他费用。",
            "掉期买价改为2045美元",
            "高于 2,045",
        ),
    ] {
        let mut events = question(setup).to_vec();
        let (_, checked) = fragment(prices).answer(&events).unwrap();
        let initial = &checked.evidence[0]["hedge"];
        assert_eq!(initial["target_comparator"], "lt");
        assert_eq!(initial["target_met"], true);
        events.extend(pair(prices, initial.clone()));
        let (reply, next) = Update::parse(bid).unwrap().answer(&events, false);
        let facts = &next.evidence[0];
        assert_eq!(facts["hedge"]["target_comparator"], "lt");
        assert_eq!(facts["hedge"]["spread_usd_per_mt"], "35");
        assert_eq!(facts["hedge"]["target_met"], false);
        assert_eq!(facts["comparison"]["effective_total_change_usd"], "2500");
        assert!(reply.contains(condition), "{reply}");
        events[3].evidence_cards[0]
            .as_object_mut()
            .unwrap()
            .remove("target_comparator");
        unpriced(Update::parse(bid).unwrap().answer(&events, false));
    }
}

#[test]
fn a_short_bid_can_supply_the_last_missing_leg_then_be_repriced() {
    let mut events = question(SETUP).to_vec();
    let physical = "Physical $2060, delivery $20, no other costs.";
    let (reply, _) = fragment(physical).answer(&events).unwrap();
    assert!(
        reply.contains("exit bid") && !reply.contains("delivery"),
        "{reply}"
    );
    events.extend(question(physical));
    for reply in [
        "2050",
        "Bid 2050",
        "Bid $2050.",
        "The swap bid is $2050.",
        "买价2050美元。",
    ] {
        let (_, priced) = fragment(reply).answer(&events).unwrap();
        assert_eq!(priced.evidence[0]["hedge"]["spread_usd_per_mt"], "30");
    }
    for invalid in [
        "Bid 2050 EUR",
        "Bid $2050/kg",
        "Bid €2050",
        "Bid $2050 and book it",
    ] {
        unpriced(fragment(invalid).answer(&events).unwrap());
    }
    let (_, first) = Update::parse("Bid’s now $2050")
        .unwrap()
        .answer(&events, false);
    assert_eq!(first.evidence[0]["hedge"]["spread_usd_per_mt"], "30");
    assert!(first.hedge_source.unwrap().previous_reply.is_none());
    events.extend(pair("Bid’s now $2050", first.evidence[0]["hedge"].clone()));
    let (_, next) = Update::parse(CHANGE).unwrap().answer(&events, false);
    assert_eq!(
        next.evidence[0]["comparison"]["effective_total_change_usd"],
        "5000"
    );
    assert_eq!(next.hedge_source.unwrap().distance, 6);
    unpriced(
        Update::parse(CHANGE)
            .unwrap()
            .answer(&question(SETUP), false),
    );
}

#[test]
fn a_number_or_none_answers_only_a_single_charge_question_in_usd_per_tonne() {
    let mut events = question("Long 500 MT at $2000.").to_vec();
    events.extend(question("Fuel $2060 plus $20 delivery. Swap bid $2050."));
    for (text, other, expected) in [
        ("None.", "0", "30"),
        ("没有。", "0", "30"),
        ("$0.25", "0.25", "30.25"),
        ("$20", "20", "50"),
        ("20", "20", "50"),
        ("1.50", "1.5", "31.5"),
    ] {
        let (reply, priced) = fragment(text).answer(&events).unwrap();
        assert!(reply.contains(expected), "{reply}");
        assert_eq!(priced.evidence[0]["hedge"]["other_costs_usd_per_mt"], other);
        assert_eq!(priced.evidence[0]["hedge"]["spread_usd_per_mt"], expected);
    }
    for text in [
        "20 total",
        "€20",
        "20 EUR",
        "20 MT",
        "$20/kg",
        "$100001",
        "$0.1234567",
    ] {
        unpriced(fragment(text).answer(&events).unwrap());
    }
    for text in ["No.", "Included", "$0", "$20", "20", "Bid 2050"] {
        unpriced(fragment(text).answer(&question(SETUP)).unwrap());
    }
    assert!(fragment("Show my open orders").answer(&events).is_none());
}

#[test]
fn ask_for_the_per_tonne_barging_rate_before_using_a_flat_quote() {
    for (basis, prices, rate) in [
        (
            "Long 500 MT at $2,000. $10,000 barging. Target $35.",
            "Fuel $2060. Swap bid $2050. No other fees.",
            "$20/MT",
        ),
        (
            "我有500吨匹配的多头掉期，开仓价每吨2000美元，驳船费10000美元，目标价差不超过35美元。",
            "现货卖价2060美元，掉期平仓买价2050美元，没有其他费用。",
            "驳船费每吨20美元",
        ),
    ] {
        let first = fragment(basis).answer(&[]).unwrap();
        unpriced(first);
        let mut pending = question(basis).to_vec();
        let second = fragment(prices).answer(&pending).unwrap();
        assert!(second.0.contains("barging per tonne") || second.0.contains("驳船费折合每吨"));
        unpriced(second);
        pending.extend(question(prices));
        let (_, priced) = fragment(rate).answer(&pending).unwrap();
        assert_eq!(priced.evidence[0]["hedge"]["spread_usd_per_mt"], "30");
    }
    let (_, priced) = fragment("Fuel $2060, $20/MT barging, swap bid $2050. No other fees.")
        .answer(&question(SETUP))
        .unwrap();
    assert_eq!(priced.evidence[0]["hedge"]["spread_usd_per_mt"], "30");
}

#[test]
fn a_negative_delivery_answer_only_follows_a_question_about_extra_charges() {
    let quotes = "Fuel $2060. Swap bid $2050. No other fees.";
    let mut pending = question(SETUP).to_vec();
    let (question_text, _) = fragment(quotes).answer(&pending).unwrap();
    assert!(question_text.starts_with("Is delivery extra?"));
    pending.extend(question(quotes));
    for reply in ["No.", "None", "Included", "没有。", "已含"] {
        let (_, priced) = fragment(reply).answer(&pending).unwrap();
        assert_eq!(priced.evidence[0]["hedge"]["delivery_usd_per_mt"], "0");
    }
    unpriced(fragment("Bid $20").answer(&pending).unwrap());
}

#[test]
fn a_question_or_delivery_time_is_not_a_quote() {
    for (prices, expected, answer) in [
        (
            "Fuel $2060. Swap bid $2050. Delivery included? No other fees.",
            "Is delivery extra",
            "20",
        ),
        (
            "Fuel $2060. Swap bid $2050. Delivery at 0930. No other fees.",
            "Is delivery extra",
            "20",
        ),
        (
            "Fuel $2060. Swap bid $2050. Delivery $20. No other fees?",
            "Any other fees",
            "None.",
        ),
        (
            "现货卖价2060美元，掉期买价2050美元，已含配送费？没有其他费用。",
            "配送费",
            "20",
        ),
        (
            "Fuel $2060. Swap bid $2050. All fees included?",
            "delivery and other fees",
            "$20 delivery. No other fees.",
        ),
    ] {
        let mut events = question(SETUP).to_vec();
        let result = fragment(prices).answer(&events).unwrap();
        assert!(result.0.contains(expected), "{prices}: {}", result.0);
        unpriced(result);
        events.extend(question(prices));
        let (_, priced) = fragment(answer).answer(&events).unwrap();
        assert_eq!(priced.evidence[0]["hedge"]["spread_usd_per_mt"], "30");
    }
    let basis = "Long 500 MT, swap bid $2,050 at 1400.";
    let quotes = "Fuel $2060, delivery $20, no other fees.";
    let mut events = question(basis).to_vec();
    let result = fragment(quotes).answer(&events).unwrap();
    assert!(result.0.contains("swap entry"), "{}", result.0);
    unpriced(result);
    events.extend(question(quotes));
    let (_, priced) = fragment("2000").answer(&events).unwrap();
    assert_eq!(priced.evidence[0]["hedge"]["effective_usd_per_mt"], "2030");
}

#[test]
fn charge_basis_survives_a_non_answer_and_either_quote_order() {
    for (basis, prices, prompt) in [
        (
            "Long 500 MT at $2000. $10,000 barging.",
            "Fuel $2060. Swap bid $2050. No other fees.",
            "barging",
        ),
        (
            "Long 500 MT at $2000. Delivery $10,000.",
            "Fuel $2060. Swap bid $2050. No other fees.",
            "delivery",
        ),
        (
            SETUP,
            "Fuel $2060. Delivery $10,000. Swap bid $2050. No other fees.",
            "delivery",
        ),
        (
            "Long 500 MT at $2000. Other fees $10,000.",
            "Fuel $2060. Swap bid $2050. No delivery.",
            "fees",
        ),
        (
            "我有500吨多头掉期，开仓价2000美元，配送费10000美元。",
            "现货卖价2060美元，掉期买价2050美元，没有其他费用。",
            "配送费",
        ),
    ] {
        let mut events = question(basis).to_vec();
        let result = fragment(prices).answer(&events).unwrap();
        assert!(result.0.contains(prompt), "{}", result.0);
        unpriced(result);
        events.extend(question(prices));
        for reply in ["No.", "没有。"] {
            let repeated = fragment(reply).answer(&events).unwrap();
            assert!(repeated.1.hedge_source.is_some());
            unpriced(repeated);
        }
        events.extend(question("No."));
        let (_, priced) = fragment("20").answer(&events).unwrap();
        assert_eq!(priced.evidence[0]["hedge"]["spread_usd_per_mt"], "30");
        events.extend(pair("20", priced.evidence[0]["hedge"].clone()));
        let (_, changed) = Update::parse(CHANGE).unwrap().answer(&events, false);
        assert_eq!(changed.evidence[0]["hedge"]["spread_usd_per_mt"], "40");
    }
    let mut events = question(SETUP).to_vec();
    events.extend(question("$10,000 delivery. Swap bid $2050. No other fees."));
    let result = fragment("2060").answer(&events).unwrap();
    assert!(result.0.contains("delivery per tonne"), "{}", result.0);
    unpriced(result);
}

#[test]
fn malformed_currency_and_digit_boundaries_cannot_create_another_role() {
    for word in ["EUR", "USD", "人民币", "bbl", "Aurora", "January"] {
        assert!(
            Terms::parse(&SETUP.replace("Rotterdam", word)).is_none(),
            "{word}"
        );
    }
    for ask in [
        "2,060.12345620",
        "2060.123456789",
        "2060.1234560",
        "1000001",
        "20600,20",
        "2,0600",
        "2060,50",
    ] {
        let text = format!("Physical {ask} delivery, swap bid 2050, no other costs.");
        unpriced(fragment(&text).answer(&question(SETUP)).unwrap());
    }
    for text in [
        "Physical $2060, delivery €20, no other fees. Swap bid $2050.",
        "Physical $2060, delivery $20, delivery $5, no other fees. Swap bid $2050.",
        "Physical $2060, delivery $20, no other costs. Swap bid $2050. Place an order.",
        "For Aurora. Physical $2060, delivery $20, no other costs. Swap bid $2050.",
        "掉期买价2050元，现货2060美元，配送费20美元，没有其他费用。",
    ] {
        unpriced(fragment(text).answer(&question(SETUP)).unwrap());
    }
}

#[test]
fn a_mixed_incomplete_or_stale_quote_prompt_cannot_lend_its_terms() {
    for change in 0..10 {
        let mut events = question(SETUP);
        let [user, answer] = &mut events;
        match change {
            0 => answer.adjacent = false,
            1 => answer.content["tool_calls"] = json!(["find_offers"]),
            2 => answer.shown_cards = json!([card()]),
            3 => answer.content["guard"]["replaced"] = json!(true),
            4 => answer.content["reply_to"] = json!(Uuid::new_v4()),
            5 => user.content["attached_untrusted_text"] = json!("offer"),
            6 => user.kind = "user_voice".to_owned(),
            7 => user.recent = false,
            8 => user.content["text"] = json!(SETUP.replace("inside", "below")),
            _ => answer.content["interrupted"] = json!(true),
        }
        unpriced(fragment(PRICES).answer(&events).unwrap());
    }
    let mut unrelated = question(SETUP);
    unrelated[1].content["hedge_awaiting_quotes"] = Value::Null;
    assert!(fragment(PRICES).answer(&unrelated).is_none());
}

proptest::proptest! {
    #[test]
    fn split_quotes_keep_the_full_cost_and_exact_signed_change(
        size in 1..=100_000_i64, ask in 1..=100_000_i64, bid in 1..=100_000_i64,
        delivery in 0..=100_000_i64, extra in 0..=100_000_i64, next in 1..=100_000_i64
    ) {
        let mut events = question(&format!("Matched long swap for {size} MT at $2000.")).to_vec();
        let text = format!("Physical {ask}, delivery {delivery}/MT, other fees {extra}/MT, swap bid {bid}");
        // The same numbers without charge units are also common in replies.
        // Large charges need their units confirmed before pricing.
        let implicit = text.replace("/MT", "");
        let (_, short) = fragment(&implicit).answer(&events).unwrap();
        if delivery >= ask || extra >= ask {
            proptest::prop_assert!(short.evidence.is_empty() && short.hedge_source.is_some());
        } else {
            proptest::prop_assert_eq!(&short.evidence[0]["hedge"]["spread_usd_per_mt"],&json!((ask + delivery + extra - bid).to_string()));
        }
        let (_, first) = fragment(&text).answer(&events).unwrap();
        let evidence = &first.evidence[0];
        let spread = ask + delivery + extra - bid;
        proptest::prop_assert_eq!(&evidence["hedge"]["spread_usd_per_mt"],&json!(spread.to_string()));
        proptest::prop_assert_eq!(&evidence["effective_total_usd"],&json!(((2000+spread)*size).to_string()));
        events.extend(pair(&text,evidence["hedge"].clone()));
        let (_, corrected) = Update::parse(&format!("Bid's now $ {next}")).unwrap().answer(&events,false);
        proptest::prop_assert_eq!(&corrected.evidence[0]["comparison"]["effective_total_change_usd"],&json!(((bid-next)*size).to_string()));
    }
}
