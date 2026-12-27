//! Manual pricing stays conditional, including when the answer is spread across several buyer turns.
use super::*;
use serde::Deserialize;

const SETUP: &str = "500 MT of biomethanol in Rotterdam. I’m long a matched swap at $2,000/MT. Are we inside my $35 spread?";
const QUOTES: &str =
    "$2,060 physical, $20 delivery and a $2,050 swap bid per tonne. No other fees.";

async fn ask(f: &Fixture, thread: Uuid, text: &str) -> Value {
    let body = json!({"text":text, "mode":"type","client_turn_id":Uuid::new_v4()});
    let (status, turn) = f.post_turn(f.buyer, thread, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let (status, replay) = f.post_turn(f.buyer, thread, body).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(turn["assistant_event"], replay["assistant_event"]);
    assert_eq!(turn["proposals"], json!([]));
    assert_eq!(
        turn["assistant_event"]["content"]["turn_evidence"],
        json!([])
    );
    turn
}

fn unpriced(turn: &Value) {
    assert_eq!(turn["artifacts"], json!([]));
    let content = &turn["assistant_event"]["content"];
    assert_eq!(content["tool_calls"], json!([]));
    assert!(content.get("hedge_reply_until").is_none());
    assert!(content.get("hedge_reprices").is_none());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn an_immediate_reply_keeps_the_original_quote_clock_through_replay_and_new_bids() {
    let f = Fixture::new().await;
    let thread = f.thread(f.buyer).await;
    let opening = ask(&f, thread, SETUP).await;
    unpriced(&opening);
    let question = &opening["assistant_event"]["content"];
    assert_eq!(question["hedge_awaiting_quotes"], true);
    assert!(
        question["reply"]
            .as_str()
            .unwrap()
            .contains("swap exit bid")
    );
    let priced = ask(&f, thread, QUOTES).await;
    assert_eq!(priced["artifacts"][0]["spread_usd_per_mt"], "30");
    let initial = &priced["assistant_event"]["content"];
    assert!(initial.get("hedge_reprices").is_none());
    let until = &initial["hedge_reply_until"];
    let at = |v: &Value| chrono::DateTime::parse_from_rfc3339(v.as_str().unwrap()).unwrap();
    assert_eq!(
        at(until),
        at(&opening["user_event"]["created_at"]) + chrono::Duration::minutes(15)
    );
    let first = ask(&f, thread, "Bid’s now $2,040").await;
    let second = ask(&f, thread, "掉期买价改为2045美元/公吨").await;
    for (before, after, spread) in [(&priced, &first, "40"), (&first, &second, "35")] {
        let content = &after["assistant_event"]["content"];
        assert_eq!(content["tool_calls"], json!(["check_hedge"]));
        assert_eq!(&content["hedge_reply_until"], until);
        assert_eq!(content["hedge_reprices"], before["assistant_event"]["id"]);
        assert_eq!(after["artifacts"][0]["spread_usd_per_mt"], spread);
    }
    assert_eq!(second["artifacts"][0]["target_met"], true);
    assert!(second["artifacts"][0].get("target_comparator").is_none());

    // Same numbers on a separate stem, but the buyer excludes equality.
    let strict = f.thread(f.buyer).await;
    let setup = ask(&f, strict, "Long 500 MT at $2000. Target below $35/MT.").await;
    unpriced(&setup);
    let check = ask(&f, strict, QUOTES).await;
    assert_eq!(check["artifacts"][0]["target_comparator"], "lt");
    assert_eq!(check["artifacts"][0]["target_met"], true);
    let tie = ask(&f, strict, "Bid’s now $2,045").await;
    assert_eq!(tie["artifacts"][0]["spread_usd_per_mt"], "35");
    assert_eq!(tie["artifacts"][0]["target_comparator"], "lt");
    assert_eq!(tie["artifacts"][0]["target_met"], false);
    let reply = &tie["assistant_event"]["content"];
    assert_eq!(reply["hedge_reprices"], check["assistant_event"]["id"]);
    assert_eq!(
        reply["hedge_reply_until"],
        check["assistant_event"]["content"]["hedge_reply_until"]
    );
    assert!(reply["reply"].as_str().unwrap().contains("above $2,045"));
    let inside = ask(&f, strict, "Bid’s now $2,045.000001").await;
    assert_eq!(inside["artifacts"][0]["target_comparator"], "lt");
    assert_eq!(inside["artifacts"][0]["target_met"], true);
    assert_eq!(f.model.calls(), 0);
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_proposals").await,
        0
    );
    assert_eq!(
        f.count("SELECT count(*) FROM public.orderbook_orders")
            .await,
        0
    );
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_lone_missing_fee_needs_explicit_input_and_conflicting_prices_never_reuse_the_setup() {
    let f = Fixture::new().await;
    let thread = f.thread(f.buyer).await;
    let setup = "我有500吨匹配的多头掉期，开仓价每吨2000美元，目标价差不超过35美元。";
    unpriced(&ask(&f, thread, setup).await);
    let fees = ask(
        &f,
        thread,
        "现货卖价2060美元，配送费20美元，掉期平仓买价2050美元。",
    )
    .await;
    unpriced(&fees);
    let question = fees["assistant_event"]["content"]["reply"]
        .as_str()
        .unwrap();
    assert!(question.contains("其他费用") && !question.contains("买价"));
    let priced = ask(&f, thread, "没有。").await;
    assert_eq!(priced["artifacts"][0]["other_costs_usd_per_mt"], "0");
    assert_eq!(priced["artifacts"][0]["spread_usd_per_mt"], "30");
    assert_eq!(
        ask(&f, thread, "Bid’s now $2040").await["artifacts"][0]["spread_usd_per_mt"],
        "40"
    );
    unpriced(&ask(&f, thread, SETUP).await);
    let broken = ask(
        &f,
        thread,
        "Physical $2060.12345620 delivery, no other costs. Swap bid 2050.",
    )
    .await;
    unpriced(&broken);
    assert!(
        broken["assistant_event"]["content"]
            .get("hedge_awaiting_quotes")
            .is_none()
    );
    unpriced(&ask(&f, thread, "Bid’s now $2050").await);
    assert_eq!(f.model.calls(), 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_number_answers_one_usd_question_in_the_same_language() {
    let f = Fixture::new().await;
    let thread = f.thread(f.buyer).await;
    let opening = ask(
        &f,
        thread,
        "我有500吨匹配的多头掉期，开仓价每吨2000美元，目标价差不超过35美元。",
    )
    .await;
    unpriced(&opening);
    let fees = ask(
        &f,
        thread,
        "现货卖价2060美元，配送费20美元，掉期平仓买价2050美元。",
    )
    .await;
    unpriced(&fees);
    assert!(
        fees["assistant_event"]["content"]["reply"]
            .as_str()
            .unwrap()
            .contains("每吨多少美元")
    );
    let priced = ask(&f, thread, "1.50").await;
    assert_eq!(priced["artifacts"][0]["other_costs_usd_per_mt"], "1.5");
    assert_eq!(priced["artifacts"][0]["spread_usd_per_mt"], "31.5");
    assert!(
        priced["assistant_event"]["content"]["reply"]
            .as_str()
            .unwrap()
            .contains("价差")
    );
    let next = ask(&f, thread, "掉期买价改为2045美元/公吨").await;
    assert_eq!(next["artifacts"][0]["spread_usd_per_mt"], "36.5");
    assert_eq!(next["artifacts"][0]["target_met"], false);
    unpriced(&ask(&f, thread, SETUP).await);
    unpriced(&ask(&f, thread, "1.50").await);
    assert_eq!(f.model.calls(), 0);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn clock_times_questions_and_unknown_charge_units_need_a_buyer_answer() {
    let f = Fixture::new().await;
    let thread = f.thread(f.buyer).await;
    for (start, quote, missing, answer) in [
        (
            SETUP,
            "Fuel $2060. Delivery included? Swap bid $2050. No other fees.",
            "delivery",
            "20",
        ),
        (
            SETUP,
            "Fuel $2060. Delivery at 0930. Swap bid $2050. No other fees.",
            "delivery",
            "20",
        ),
        (
            "Long 500 MT, swap bid $2050 at 1400.",
            "Fuel $2060. Delivery $20. No other fees.",
            "swap entry",
            "2000",
        ),
        (
            "Long 500 MT at $2000. $10,000 barging.",
            "Fuel $2060. Swap bid $2050. No other fees.",
            "barging",
            "20",
        ),
    ] {
        unpriced(&ask(&f, thread, start).await);
        let prompt = ask(&f, thread, quote).await;
        unpriced(&prompt);
        assert!(
            prompt["assistant_event"]["content"]["reply"]
                .as_str()
                .unwrap()
                .contains(missing)
        );
        if missing == "barging" {
            let repeated = ask(&f, thread, "No.").await;
            unpriced(&repeated);
            assert_eq!(
                repeated["assistant_event"]["content"]["hedge_awaiting_quotes"],
                true
            );
        }
        let result = ask(&f, thread, answer).await;
        assert_eq!(result["artifacts"][0]["spread_usd_per_mt"], "30");
        let next = ask(&f, thread, "Bid’s now $2040").await;
        assert_eq!(next["artifacts"][0]["spread_usd_per_mt"], "40");
    }
    assert_eq!(f.model.calls(), 0);
    assert_eq!(
        f.count("SELECT count(*) FROM public.orderbook_orders")
            .await,
        0
    );
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn neither_an_aged_first_message_nor_a_future_answer_can_lend_its_prices() {
    let f = Fixture::new().await;
    let thread = f.thread(f.buyer).await;
    let old = ask(&f, thread, SETUP).await;
    sqlx::query("UPDATE public.desk_events SET created_at=clock_timestamp()-interval '16 minutes' WHERE id=$1")
        .bind(Uuid::deserialize(&old["user_event"]["id"]).unwrap()).execute(&f.admin).await.unwrap();
    unpriced(&ask(&f, thread, QUOTES).await);
    let fresh = ask(&f, thread, SETUP).await;
    let priced = ask(&f, thread, QUOTES).await;
    assert_eq!(priced["artifacts"][0]["spread_usd_per_mt"], "30");
    sqlx::query(
        "UPDATE public.desk_events SET created_at=clock_timestamp()+interval '1 hour' WHERE id=$1",
    )
    .bind(Uuid::deserialize(&fresh["assistant_event"]["id"]).unwrap())
    .execute(&f.admin)
    .await
    .unwrap();
    let refused = ask(&f, thread, "Bid’s now $2040").await;
    unpriced(&refused);
    assert!(
        !refused["assistant_event"]["content"]["reply"]
            .as_str()
            .unwrap()
            .chars()
            .any(|c| c.is_ascii_digit())
    );
    assert_eq!(f.model.calls(), 0);
}
