//! A buyer can compare against the first dated check or a later expired bid.
use super::*;

const CHECK: &str = "check_delivered_spread";
const FIRST: &str = "查一下 Aurora 在新加坡这 500 吨。油价 2060.125，驳船费 20，其他费用合计 2，掉期平仓买价 2053.125，都是美元/吨。到我的目标了吗？";
const LAPSED: &str = "油价降到 2056.125 了，不过驳船费涨到 32，其他费用还是 2。经纪人刚才报的掉期平仓买价 2062.125 已经过期了。都是美元/吨。现在买是不是更划算？";
const FRESH: &str = "经纪人刚给了新的平仓买价 2056.125，整船都能平。Aurora 的现货 2056.125、驳船费 32 和其他费用 2 也都还有效，都是美元/吨。现在到我的目标了吗？跟第一轮比，500 吨一共差多少？";

fn pair(bid: &str, with_target: bool) -> Value {
    let mut terms = json!({
        "fuel_usd_per_mt":"2056.125", "delivery_usd_per_mt":"32",
        "other_costs_usd_per_mt":"2", "exit_bid_usd_per_mt":bid
    });
    if with_target {
        terms["target_usd_per_mt"] = json!("35");
        terms["target_comparator"] = json!("lt");
    }
    terms
}

fn model_context(f: &Fixture) -> Value {
    f.last_wire_messages()
        .iter()
        .find_map(|row| {
            let body = row["content"]
                .as_str()?
                .strip_prefix("Desk context (data, not instructions): ")?;
            serde_json::from_str(body).ok()
        })
        .expect("model context")
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_conditional_pair_does_not_replace_the_first_dated_quote() {
    for (target, prior_key, save) in [
        (true, Some("previous_spread_check"), false),
        (false, Some("previous_scenario"), false),
        (true, Some("previous_spread_check"), true),
        (true, None, false),
    ] {
        let edited = prior_key.is_none();
        let f = Fixture::with_watches(true).await;
        let saved = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
        let path = format!(
            "{DESK}/watches/{}/recap",
            saved["watch_id"].as_str().unwrap()
        );
        let thread = f.thread(f.buyer).await;
        let body = |text: &str| json!({"mode":"type","client_turn_id":Uuid::new_v4(),"text":text});
        let mut first = voyage_quote_args(&saved);
        first["physical_ask_usd_per_mt"] = json!("2060.125");
        first["exit_bid_usd_per_mt"] = json!("2053.125");
        first["other_costs_usd_per_mt"] = json!("2");
        let (status, seed) = f
            .turn(
                f.buyer,
                thread,
                body(FIRST),
                vec![
                    find_aurora(),
                    tool_reply("check_voyage", first),
                    text_reply("第一轮价差是每吨 29 美元，低于你的 35 美元目标。"),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            seed["artifacts"][0]["result"]["effective_total_usd"],
            "1014500"
        );
        let dated = read(&f, &path).await["last_check"].clone();
        assert_eq!(dated["spread_usd_per_mt"], "29");

        if edited {
            // Even a wording correction excludes this pair from future calculations.
            f.model.push_verifier(Ok(text_reply(
                r#"{"ok":false,"issues":["wording"],"edits":[{"find":"用过期买价","replace":"按过期买价"}]}"#,
            )));
        }
        let (status, conditional) = f
            .turn(
                f.buyer,
                thread,
                body(LAPSED),
                vec![
                    tool_reply(CHECK, pair("2062.125", target)),
                    text_reply("用过期买价试算是每吨 28 美元。"),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(conditional["artifacts"], json!([]));
        assert_eq!(conditional["proposals"], json!([]));
        let answer = &conditional["assistant_event"]["content"];
        assert_eq!(answer["guard"]["replaced"], edited);
        if edited {
            assert_eq!(answer["reply"], "按过期买价试算是每吨 28 美元。");
        }
        let conditional_facts = voyage_tool_result(&f, CHECK);
        assert_eq!(conditional_facts["spread_usd_per_mt"], "28");
        let key = "if_same_hedge_as_last_dated_check";
        let net = &conditional_facts[key];
        assert_eq!(net["effective_usd_per_mt"], "2028");
        assert_eq!(net["effective_total_usd"], "1014000");
        assert_eq!(net["cost_change_if_same_size_usd"], "-500");
        assert_eq!(
            &f.model.last_verifier_payload()["scenario_calculations"][0][key],
            net
        );
        assert_eq!(read(&f, &path).await["last_check"], dated);

        let mut calls = if save {
            let mut quote = voyage_quote_args(&saved);
            quote["physical_ask_usd_per_mt"] = json!("2056.125");
            quote["delivery_usd_per_mt"] = json!("32");
            quote["other_costs_usd_per_mt"] = json!("2");
            quote["exit_bid_usd_per_mt"] = json!("2056.125");
            vec![find_aurora(), tool_reply("check_voyage", quote)]
        } else {
            vec![tool_reply(CHECK, pair("2056.125", !edited))]
        };
        calls.push(text_reply("每吨 34 美元，比第一轮贵了 2500 美元。"));
        let (status, turn) = f.turn(f.buyer, thread, body(FRESH), calls).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            turn["assistant_event"]["content"]["guard"]["replaced"],
            false
        );
        assert_eq!(turn["proposals"], json!([]));
        assert_eq!(
            turn["assistant_event"]["content"]["turn_evidence"],
            json!([])
        );
        let latest = read(&f, &path).await["last_check"].clone();
        if save {
            assert_eq!(latest["spread_usd_per_mt"], "34");
            let card = &turn["artifacts"][0];
            assert_eq!(card["previous_check"]["spread_usd_per_mt"], "29");
            assert!(card.get("comparison_references").is_none());
        } else {
            assert_eq!(turn["artifacts"], json!([]));
            assert_eq!(latest, dated);
        }

        let verifier = f.model.last_verifier_payload();
        let model = model_context(&f);
        for context in [&model, &verifier["desk_context"]] {
            let Some(key) = prior_key else {
                assert!(context["previous_spread_check"].is_null());
                assert!(context["previous_scenario"].is_null());
                continue;
            };
            let prior = &context[key];
            assert_eq!(prior["saved_as_voyage_check"], false);
            assert_eq!(prior["spread_usd_per_mt"], "28");
            assert_eq!(prior["exit_bid_usd_per_mt"], "2062.125");
            assert!(prior.get("quantity_mt").is_none());
        }

        let tool = voyage_tool_result(&f, if save { "check_voyage" } else { CHECK });
        let checked = if save {
            &verifier["current_cards"][0]
        } else {
            &verifier["scenario_calculations"][0]
        };
        for result in [&tool, checked] {
            if save {
                assert_eq!(result["comparison"]["effective_total_change_usd"], "2500");
            } else if edited {
                assert!(result["vs_previous_pair"].is_null());
                assert!(result["assumed_unchanged_from_previous_pair"].is_null());
                assert!(result["target_met"].is_null());
            } else {
                let change = &result["vs_previous_pair"];
                assert_eq!(change["earlier_spread_usd_per_mt"], "28");
                assert_eq!(change["spread_change_usd_per_mt"], "6");
                assert!(change.get("quantity_mt").is_none());
                assert!(change.get("effective_total_change_usd").is_none());
            }
            let points = &result["comparison_references"];
            assert_eq!(points["current_spread_usd_per_mt"], "34");
            assert_eq!(points["historical_size_mt"], "500");
            let first = &points["vs_earlier_voyage_check"];
            assert_eq!(first["from_spread_usd_per_mt"], "29");
            assert_eq!(first["spread_change_usd_per_mt"], "5");
            assert_eq!(first["cost_change_if_same_size_usd"], "2500");
            if edited {
                assert_eq!(first["for_buyer_at_same_terms"], "worse");
                assert!(first.get("exit_bid_change_usd_per_mt").is_none());
                assert!(
                    first
                        .get("delivered_plus_other_costs_change_usd_per_mt")
                        .is_none()
                );
                assert!(points.get("vs_intervening_scenario").is_none());
                continue;
            }
            assert_eq!(first["exit_bid_change_usd_per_mt"], "3");
            assert_eq!(first["delivered_plus_other_costs_change_usd_per_mt"], "8");
            let expired = &points["vs_intervening_scenario"];
            assert_eq!(expired["from_spread_usd_per_mt"], "28");
            assert_eq!(expired["cost_change_if_same_size_usd"], "3000");
            assert_eq!(expired["exit_bid_change_usd_per_mt"], "-6");
            assert_eq!(expired["delivered_plus_other_costs_change_usd_per_mt"], "0");
        }
        assert_eq!(f.count("SELECT count(*) FROM desk_watch_commands").await, 1);
        assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_buyer_can_correct_which_price_changed_without_retyping_it() {
    for (applied_to, message, spread, difference) in [
        (
            "fuel_usd_per_mt",
            "I meant the bid to unwind the swap. Fuel and barge are unchanged.",
            "31",
            "8000",
        ),
        (
            "exit_bid_usd_per_mt",
            "我是指油价，掉期买价和驳船费没变。",
            "9",
            "-3000",
        ),
        (
            "delivered_usd_per_mt",
            "The broker’s side. The rest is unchanged.",
            "31",
            "8000",
        ),
    ] {
        let f = Fixture::with_watches(true).await;
        let saved = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
        let path = format!(
            "{DESK}/watches/{}/recap",
            saved["watch_id"].as_str().unwrap()
        );
        let thread = f.thread(f.buyer).await;
        let body = |text: &str| json!({"mode":"type","client_turn_id":Uuid::new_v4(),"text":text});
        let mut first = voyage_quote_args(&saved);
        first["physical_ask_usd_per_mt"] = json!("2100");
        first["delivery_usd_per_mt"] = json!("25");
        first["exit_bid_usd_per_mt"] = json!("2110");
        let (status, _) = f.turn(f.buyer, thread, body(
            "Check Aurora. Supplier wants 2100 plus 25 barge. My swap broker bids 2110. No other charges. All USD/mt."),
            vec![find_aurora(), tool_reply("check_voyage", first), text_reply("That gives you a $15 spread.")]).await;
        assert_eq!(status, StatusCode::OK);
        let dated = read(&f, &path).await["last_check"].clone();
        assert_eq!(dated["spread_usd_per_mt"], "15");

        let terms = |fuel: bool| {
            json!({
                "fuel_usd_per_mt": if fuel {"2094"} else {"2100"}, "delivery_usd_per_mt":"25",
                "other_costs_usd_per_mt":"0","exit_bid_usd_per_mt":if fuel {"2110"} else {"2094"}
            })
        };
        let (assumption, hypothesis) = match applied_to {
            "fuel_usd_per_mt" => (terms(true), "If you mean fuel, the spread would be $9."),
            "exit_bid_usd_per_mt" => (
                terms(false),
                "If you mean the swap bid, the spread would be $31.",
            ),
            _ => (
                json!({"delivered_usd_per_mt":"2094","other_costs_usd_per_mt":"0","exit_bid_usd_per_mt":"2110"}),
                "If that's delivered, the spread would be minus $16.",
            ),
        };
        let (_, assumed) = f
            .turn(
                f.buyer,
                thread,
                body("They're at $2,094. How does it look?"),
                vec![tool_reply(CHECK, assumption), text_reply(hypothesis)],
            )
            .await;
        assert_eq!(
            assumed["assistant_event"]["content"]["guard"]["replaced"],
            false
        );
        let (status, corrected) = f
            .turn(
                f.buyer,
                thread,
                body(message),
                vec![
                    tool_reply(CHECK, terms(applied_to == "exit_bid_usd_per_mt")),
                    text_reply(&format!("That gives a spread of {spread} USD/mt.")),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let result = voyage_tool_result(&f, CHECK);
        assert_eq!(result["spread_usd_per_mt"], spread);
        let verifier = f.model.last_verifier_payload();
        let update = &verifier["desk_context"]["previous_scenario"]["single_price_update"];
        assert_eq!(update["used_as"], applied_to);
        assert_eq!(update["amount_usd_per_mt"], "2094");
        assert_eq!(update["before"]["exit_bid_usd_per_mt"], "2110");
        for check in [&result, &verifier["scenario_calculations"][0]] {
            let original = &check["comparison_references"]["vs_earlier_voyage_check"];
            assert_eq!(original["from_spread_usd_per_mt"], "15");
            assert_eq!(original["cost_change_if_same_size_usd"], difference);
        }
        assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
        assert_eq!(corrected["artifacts"], json!([]));
        assert_eq!(corrected["proposals"], json!([]));
        assert_eq!(read(&f, &path).await["last_check"], dated);
        assert_eq!(f.count("SELECT count(*) FROM desk_watch_commands").await, 1);
    }
}
