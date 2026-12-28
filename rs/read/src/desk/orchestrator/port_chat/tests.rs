use super::*;
use crate::desk::orchestrator::TurnBody;
use serde_json::Value;
use uuid::Uuid;

fn policy() -> &'static MarketPolicy {
    static POLICY: LazyLock<MarketPolicy> = LazyLock::new(|| {
        serde_json::from_str(include_str!(
            "../../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap()
    });
    &POLICY
}

const FIRST: &str =
    "For 3,000 MT of Bio Methanol, would a detour to Houston save $25,000 over Rotterdam?";

fn ask(text: &str, prev: Option<&Prompt>) -> Prompt {
    let Some(Request::Ask(prompt, _)) = resolve(policy(), text, prev) else {
        panic!("expected a question for {text}");
    };
    prompt
}

fn answer(text: &str, prev: &Prompt) -> Terms {
    let Some(Request::Check(terms, _)) = resolve(policy(), text, Some(prev)) else {
        panic!("expected a full comparison for {text}");
    };
    terms
}

fn complete() -> Prompt {
    let a = ask(FIRST, None);
    let b = ask("Rotterdam’s $15 a tonne. Houston’s $12.", Some(&a));
    for text in [
        "Delivery is $15 a ton in Rotterdam and $12 a ton in Houston.",
        "Delivery is $15 per metric tonne in Rotterdam and $12/MT in Houston.",
    ] {
        assert_eq!(ask(text, Some(&a)).fields, b.fields, "{text}");
    }
    let c = ask("$210k for fuel and $28k in port fees.", Some(&b));
    Prompt::checked(&answer("380 hours at $850 an hour.", &c), false).unwrap()
}

#[test]
fn named_port_units_and_shorthand_have_the_same_meaning_in_both_languages() {
    let a = ask(
        "计划在鹿特丹加注 3000 公吨生物甲醇，绕航到休斯顿能省钱吗？",
        None,
    );
    let b = ask("鹿特丹每吨 15 美元，休斯敦 12 美元。", Some(&a));
    let c = ask("燃料费 21 万美元，港杂费 2.8 万美元。", Some(&b));
    let d = answer("多花 380 小时，每小时 850 美元。", &c);
    assert_eq!(d.min_net_savings_usd, None);
    let checked = Prompt::checked(&d, true).unwrap();
    assert_eq!(
        answer("至少要省 2.5 万美元。", &checked),
        answer("Recheck both ports", &complete())
    );
    let next = answer("改成 400 小时，燃料费 26 万美元。", &checked);
    assert_eq!(next.extra_hours, "400");
    assert_eq!(next.extra_fuel_usd, "260000");
    assert_eq!(next.extra_port_fees_usd, "28000");
    assert_eq!(next.min_net_savings_usd, None);
}

#[test]
fn a_delivery_question_cannot_turn_raw_asks_or_incompatible_units_into_barging_costs() {
    let original = ask(FIRST, None);
    let together = answer(
        "Delivery is $15/MT at Rotterdam and $12/MT at Houston. $210,000 extra fuel and $28,000 extra port fees. 380 extra hours at $850/hour.",
        &original,
    );
    assert_eq!(together, answer("Recheck both ports", &complete()));
    for text in [
        "Rotterdam’s ask is $1,000/MT and Houston’s ask is $845/MT.",
        "The fuel is $1,000/MT Rotterdam and $845/MT Houston.",
        "Rotterdam $15 a tonne, Houston $12 a gallon.",
        "Delivery is $15 a short ton in Rotterdam and $12/MT in Houston.",
        "Rotterdam’s ask is $1,000 a ton and Houston is $845 a ton.",
        "Rotterdam $15 a ton and Houston $12 a US ton.",
        "$15/MT in Rotterdam and $12/kg in Houston",
        "Delivery is $.15/MT in Rotterdam and $12/MT in Houston",
        "Delivery is $15/MT in Rotterdam and the price is $845/MT in Houston.",
        "Rotterdam is €15/MT, Houston is $12/MT.",
        "鹿特丹每吨15美元，休斯敦按船收12美元。",
        "鹿特丹每吨15美元，休斯敦报价每吨845美元。",
        "$15/MT at Rotterdam and $12/MT at Rotterdam",
        "$15 or $12?",
        "15,12",
        "Delivery is $20/MT.",
    ] {
        let turn = resolve(policy(), text, Some(&original));
        if let Some(Request::Ask(p, _)) = turn {
            assert_eq!(p.fields, original.fields, "{text}");
        } else {
            assert!(turn.is_none(), "{text}");
        }
    }
    let included = ask("Both include delivery.", Some(&original));
    assert_eq!(included.fields[PLANNED_FEE], "0");
    assert_eq!(included.fields[ALT_FEE], "0");
}

#[test]
fn a_correction_is_atomic_and_does_not_hijack_an_unrelated_buyer_request() {
    let original = complete();
    for text in [
        "What does laycan mean?",
        "Which offers for 500 MT are still available?",
        "Buy 500 MT of Bio Methanol",
        "Watch my swap at 1125",
        "Remind me in 8 hours",
        "Show me the bid at 780",
        "Book a voyage in 6 hours",
    ] {
        assert!(resolve(policy(), text, Some(&original)).is_none(), "{text}");
    }
    for text in [
        "Actually, 400 hours and $-10 in port fees.",
        "400 hours and 450 hours",
        "Add $25,000 in port fees",
        "Make the target $25,00 net savings",
        "Increase the hourly cost by $10",
        "Make the target 10% lower",
        "Make it -4 hours",
        "Use $250k for fuel and 3 days instead",
        "Make that 4.5e3 hours",
        "Change delivery to $20/MT.",
        "Make it 200 hours or 300 hours",
        "Change the fuel to £210k",
    ] {
        let result = resolve(policy(), text, Some(&original));
        if let Some(Request::Ask(p, _)) = result {
            assert_eq!(p.fields, original.fields, "{text}");
        } else {
            assert!(result.is_none(), "{text}");
        }
    }
    assert!(resolve(policy(), "Recheck both ports", None).is_none());
}

#[test]
fn a_departure_port_never_silently_becomes_the_planned_stem() {
    let q = ask(
        "From Santos, would it be worth a detour to Houston for 3000 MT of Bio Methanol?",
        None,
    );
    assert!(!q.fields.contains_key(PLANNED));
    let q = ask(
        "From Santos I plan to load in Rotterdam. Would a detour to Houston save $25k for 3000 MT of Bio Methanol?",
        None,
    );
    assert_eq!(q.fields[PLANNED], "Rotterdam");
    assert_eq!(q.fields[ALT], "Houston");
    let q = ask(
        "Could I compare 500 MT of Bio Methanol and B30 at my planned port Rotterdam and alternative Houston?",
        None,
    );
    assert!(!q.fields.contains_key(PRODUCT));
}

#[test]
fn bound_rechecks_only_accept_the_original_two_languages_and_a_single_control() {
    let id = Uuid::new_v4();
    let mut body = json!({"text":"Recheck both ports","mode":"type","client_turn_id":Uuid::new_v4(),"port_comparison_id":id});
    let valid = |value: &Value| {
        serde_json::from_value::<TurnBody>(value.clone()).is_ok_and(|b| b.validate().is_ok())
    };
    assert!(valid(&body));
    body["text"] = json!("重查两港报价");
    assert!(valid(&body));
    for (name, value) in [
        ("text", json!("Recheck both ports and buy the cheapest")),
        ("mode", json!("dictate")),
        ("mode", json!("forwarded")),
        ("port_comparison_id", Value::Null),
        ("port_comparison_id", json!(Uuid::nil())),
        ("client_turn_id", Value::Null),
        ("expected_seq", json!(0)),
        ("annual_brief_id", json!(id)),
        ("review_plan_id", json!(id)),
        ("attached_untrusted_text", json!("a forwarded quote")),
    ] {
        let mut other = body.clone();
        other[name] = value;
        assert!(!valid(&other), "{name}");
    }
}

proptest::proptest! {
    #[test]
    fn independent_time_and_fuel_corrections_commute(
        h in 0..8784_u32, k in 0..1_000_000_u32,
    ) {
        let initial = complete();
        let time = format!("Actually make that {h} hours");
        let fuel = format!("Use ${k}k for fuel");
        let first = Prompt::checked(&answer(&time,&initial),false).unwrap();
        let second = Prompt::checked(&answer(&fuel,&initial),false).unwrap();
        let a = answer(&fuel,&first);
        let b = answer(&time,&second);
        proptest::prop_assert_eq!(a.extra_hours.as_str(),h.to_string());
        proptest::prop_assert_eq!(a.extra_fuel_usd.as_str(),(k*1_000).to_string());
        proptest::prop_assert_eq!(a,b);
    }
}

#[test]
fn only_the_adjacent_completed_pair_can_lend_an_explanation() {
    let terms = answer("Recheck both ports", &complete());
    let at = chrono::Utc::now();
    let ask = |price: &str| {
        json!({"ask_usd_per_mt":price,"available_mt":"3000",
        "updated_at":at, "expires_at":at+chrono::Duration::minutes(10)})
    };
    let prior: Evidence = serde_json::from_value(json!({
        "terms":terms,"availability_window":"SPOT","as_of":at,"max_age_minutes":15,
        "planned":ask("1000"),"alternate":ask("800"),
        "result":{"planned_delivered_usd_per_mt":"1015","alternate_delivered_usd_per_mt":"812",
             "planned_total_usd":"3045000","alternate_total_usd":"2997000","time_cost_usd":"323000",
             "deviation_cost_usd":"561000","net_savings_usd":"48000","meets_target":true,
             "max_alternate_ask_usd_per_mt":"807.66"}
    }))
    .unwrap();
    let output = prior.output();
    let event = HistoryEvent {
        adjacent: true,
        recent: true,
        id: Uuid::new_v4(),
        kind: "assistant_turn".into(),
        content: json!({"reply":"Houston is $48,000 cheaper with the detour included.","tool_calls":["compare_port_offers"],"guard":{"replaced":false,"unverified":[]}}),
        evidence_tools: json!([output.content]),
        evidence_cards: json!(output.artifacts),
        shown_cards: json!(output.artifacts),
    };
    let has_source = |e: &HistoryEvent| Prompt::from_event(e).is_some_and(|p| p.reviewed.is_some());
    assert!(has_source(&event));
    for edit in [
        |e: &mut HistoryEvent| e.adjacent = false,
        |e: &mut HistoryEvent| e.recent = false,
        |e: &mut HistoryEvent| e.content["guard"]["replaced"] = json!(true),
        |e: &mut HistoryEvent| e.content["guard"]["unverified"] = json!(["uncertain"]),
        |e: &mut HistoryEvent| e.content["stopped"] = json!("cancelled"),
        |e: &mut HistoryEvent| e.content["interrupted"] = json!(true),
        |e: &mut HistoryEvent| e.content["tool_calls"] = json!([]),
        |e: &mut HistoryEvent| {
            e.evidence_tools[0]["port_comparison"]["terms"]["extra_hours"] = json!("100")
        },
        |e: &mut HistoryEvent| e.evidence_cards[0]["voyage_linked"] = json!(true),
        |e: &mut HistoryEvent| e.evidence_cards = json!([]),
    ] {
        let mut changed = event.clone();
        edit(&mut changed);
        assert!(!has_source(&changed));
    }
}
