use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use verdaxis_read::{MarketPolicy, agent::tools::*};

fn policy() -> MarketPolicy {
    serde_json::from_str(include_str!("../../../deploy/rust/market-policy.json")).unwrap()
}
fn now() -> DateTime<Utc> {
    "2026-11-11T12:00:00Z".parse().unwrap()
}
fn draft() -> Value {
    let p = policy();
    json!({"side":"BID","market_product":p.products[0].code,"delivery_point":p.points[0].name,"availability_window":"SPOT","quantity_mt":"10.00","limit_price_usd":"100.00","expires_at":"2026-11-12T12:00:00Z","source_message_seq":1})
}
/// A BID ladder of 15 quarters, 2028-Q1 to 2031-Q3, from 1000 USD in steps of 100 USD.
fn ladder() -> Value {
    let p = policy();
    json!({"side":"BID","market_product":p.products[0].code,"delivery_point":p.points[0].name,
        "first_window":"2028-Q1","last_window":"2031-Q3","first_price_usd":"1000",
        "price_step_usd":"100","quantity_mt":"500","source_message_seq":1})
}
/// The refusal message of a ladder call, or None when it is valid.
fn ladder_refusal(arguments: Value) -> Option<String> {
    let error = tool("create_draft_ladder", arguments)
        .validate(&policy(), now())
        .err()?;
    assert_eq!(error.code, "INVALID_ARGUMENTS");
    Some(error.message.into_owned())
}
fn tool(name: &str, arguments: Value) -> AgentTool {
    serde_json::from_value(json!({"tool":name,"arguments":arguments})).unwrap()
}
fn valid(name: &str, arguments: Value) -> bool {
    tool(name, arguments).validate(&policy(), now()).is_ok()
}
fn digest(arguments: Value) -> String {
    let args: CreateDraftArguments = serde_json::from_value(arguments).unwrap();
    verdaxis_read::market::terms::digest_terms(&args.canonical_terms(&policy(), now()).unwrap())
        .unwrap()
}

#[test]
fn typed_dispatch_refuses_unknown_tools_and_fields() {
    for name in [
        "place_order",
        "amend_order",
        "cancel_order",
        "withdraw_order",
        "get_drafts",
    ] {
        assert!(serde_json::from_value::<AgentTool>(json!({"tool":name,"arguments":{}})).is_err());
    }
    for (name, mut args) in [
        ("list_markets", json!({})),
        (
            "get_market_slice",
            json!({"market_product":"x","delivery_point":"x","availability_window":"SPOT"}),
        ),
        ("plan_voyage_fuel", json!({"request":{}})),
        ("get_my_orders", json!({})),
        ("get_my_trades", json!({})),
        ("create_draft", draft()),
        ("ask_user", json!({"question":"Which port?"})),
        ("list_my_supply_templates", json!({})),
        ("create_draft_ladder", ladder()),
    ] {
        args["user_id"] = json!("untrusted");
        assert!(
            serde_json::from_value::<AgentTool>(json!({"tool":name,"arguments":args})).is_err(),
            "{name}"
        );
    }
    assert!(
        serde_json::from_value::<AgentTool>(
            json!({"tool":"list_markets","arguments":{},"extra":true})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<AgentTool>(
            json!({"tool":"get_my_orders","arguments":{"status":"OTHER"}})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<AgentTool>(
            json!({"tool":"get_my_trades","arguments":{"limit":-1}})
        )
        .is_err()
    );
}
#[test]
fn trade_limit_has_bounded_default_and_endpoints() {
    for value in [json!({}), json!({"limit":1}), json!({"limit":50})] {
        assert!(valid("get_my_trades", value));
    }
    for limit in [0, 51, u32::MAX] {
        assert!(!valid("get_my_trades", json!({"limit":limit})));
    }
}
#[test]
fn trade_period_accepts_only_the_four_period_names() {
    for period in ["this_week", "last_week", "last_7_days", "last_30_days"] {
        assert!(valid("get_my_trades", json!({"period":period})), "{period}");
        assert!(
            valid("get_my_trades", json!({"period":period,"limit":50})),
            "{period}"
        );
    }
    for period in [
        "last7_days",
        "this-week",
        "ThisWeek",
        "last_month",
        "today",
        "",
    ] {
        let call = json!({"tool":"get_my_trades","arguments":{"period":period}});
        assert!(
            serde_json::from_value::<AgentTool>(call).is_err(),
            "{period}"
        );
    }
    let period: TradePeriod = serde_json::from_value(json!("last_7_days")).unwrap();
    assert_eq!(period, TradePeriod::Last7Days);
}
#[test]
fn draft_decimal_bounds_are_exact() {
    for field in ["quantity_mt", "limit_price_usd"] {
        for value in [
            "0",
            "-1",
            "100000.0000000000000000000001",
            "NaN",
            "Infinity",
            "not decimal",
            "0.00000000000000000000000000001",
        ] {
            let mut args = draft();
            args[field] = json!(value);
            assert!(!valid("create_draft", args), "{field}: {value}");
        }
        for value in ["0.0000000000000000000000000001", "100000"] {
            let mut args = draft();
            args[field] = json!(value);
            assert!(valid("create_draft", args), "{field}: {value}");
        }
    }
    let mut args = draft();
    args["limit_price_usd"] = Value::Null;
    assert!(valid("create_draft", args));
    let mut args = draft();
    args["quantity_mt"] = json!(10);
    assert!(serde_json::from_value::<CreateDraftArguments>(args).is_err());
}
#[test]
fn draft_expiry_and_source_sequence_are_bounded() {
    for expires in [
        now() - Duration::seconds(1),
        now(),
        now() + Duration::days(90) + Duration::microseconds(1),
    ] {
        let mut args = draft();
        args["expires_at"] = json!(expires.to_rfc3339());
        assert!(!valid("create_draft", args));
    }
    for expires in [
        now() + Duration::microseconds(1),
        now() + Duration::days(90),
    ] {
        let mut args = draft();
        args["expires_at"] = json!(expires.to_rfc3339());
        assert!(valid("create_draft", args));
    }
    for expires in [
        json!(null),
        json!("bad timestamp"),
        json!("2026-11-12T12:00:00.000000001Z"),
    ] {
        let mut args = draft();
        args["expires_at"] = expires.clone();
        assert_eq!(
            valid("create_draft", args),
            expires.is_null() || expires == "2026-11-12T12:00:00.000000001Z"
        );
    }
    for seq in [0, -1] {
        let mut args = draft();
        args["source_message_seq"] = json!(seq);
        assert!(!valid("create_draft", args));
    }
    let mut args = draft();
    args["side"] = json!("BUY");
    assert!(serde_json::from_value::<CreateDraftArguments>(args).is_err());
}
#[test]
fn questions_and_options_count_unicode_characters() {
    for length in [1, 500] {
        assert!(valid("ask_user", json!({"question":"é".repeat(length)})));
    }
    for length in [0, 501] {
        assert!(!valid("ask_user", json!({"question":"é".repeat(length)})));
    }
    for length in [1, 80] {
        assert!(valid(
            "ask_user",
            json!({"question":"Port?","options":vec!["é".repeat(length);6]})
        ));
    }
    for length in [0, 81] {
        assert!(!valid(
            "ask_user",
            json!({"question":"Port?","options":["é".repeat(length)]})
        ));
    }
    assert!(!valid(
        "ask_user",
        json!({"question":"Port?","options":vec!["a";7]})
    ));
    assert!(valid("ask_user", json!({"question":"Port?","options":[]})));
}
#[test]
fn market_and_voyage_validation_use_existing_rules() {
    let p = policy();
    let slice = json!({"market_product":p.products[0].code,"delivery_point":p.points[0].name,"availability_window":"SPOT"});
    assert!(valid("get_market_slice", slice.clone()));
    for (field, value) in [
        ("market_product", "unknown"),
        ("delivery_point", "unknown"),
        ("availability_window", "not a window"),
    ] {
        let mut args = slice.clone();
        args[field] = json!(value);
        assert!(!valid("get_market_slice", args));
        let mut args = draft();
        args[field] = json!(value);
        assert!(!valid("create_draft", args));
    }
    assert!(!valid("plan_voyage_fuel", json!({"request":{}})));
    let request = json!({"vessel":{"speed_knots":"14","sea_consumption_mt_per_day":"20","compatible_fuels":["VLSFO"]},"legs":[{"from_port":"Singapore","to_port":"Rotterdam"}],"start_date":"2026-11-11"});
    assert!(valid(
        "plan_voyage_fuel",
        json!({"request":request.clone()})
    ));
    let mut bad = request;
    bad["vessel"]["speed_knots"] = json!("0.5");
    assert!(!valid("plan_voyage_fuel", json!({"request":bad})));
}
#[test]
fn catalog_and_typed_dispatch_have_exact_parity() {
    let args = [
        json!({}),
        json!({"market_product":"x","delivery_point":"x","availability_window":"SPOT"}),
        json!({"request":{}}),
        json!({}),
        json!({}),
        draft(),
        json!({"question":"Port?"}),
        json!({"market_product":"x","availability_window":"SPOT"}),
        json!({"market_product":"x","availability_window":"SPOT","delivery_point_a":"x","delivery_point_b":"y"}),
        json!({"period":"this_week"}),
        json!({}),
        ladder(),
    ];
    let catalog = catalog();
    let entries = catalog.as_array().unwrap();
    assert_eq!(entries.len(), 12);
    let schema = serde_json::to_value(rmcp::schemars::schema_for!(AgentTool)).unwrap();
    let dispatch_names: std::collections::BTreeSet<_> = schema["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|variant| {
            variant["properties"]["tool"]["const"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let catalog_names: std::collections::BTreeSet<_> = entries
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(dispatch_names, catalog_names);
    let names = [
        "list_markets",
        "get_market_slice",
        "plan_voyage_fuel",
        "get_my_orders",
        "get_my_trades",
        "create_draft",
        "ask_user",
        "find_offers",
        "compare_slices",
        "get_market_trades",
        "list_my_supply_templates",
        "create_draft_ladder",
    ];
    for ((entry, name), args) in entries.iter().zip(names).zip(args) {
        assert_eq!(entry["name"], name);
        assert_eq!(tool(name, args).name(), name);
        assert_eq!(entry["input_schema"]["additionalProperties"], false);
        assert!(!entry["description"].as_str().unwrap().contains('\n'));
    }
}
const LADDER_WINDOWS: &str = "Use first_window and last_window of the same kind: \
    both YYYY-MM or both YYYY-Qn, and the last window not before the first.";

#[test]
fn ladder_windows_are_months_or_quarters_of_one_kind_in_sequence() {
    assert_eq!(ladder_refusal(ladder()), None);
    let mut one_step = ladder();
    one_step["last_window"] = json!("2028-Q1");
    assert_eq!(ladder_refusal(one_step), None);
    let mut months = ladder();
    months["first_window"] = json!("2027-11");
    months["last_window"] = json!("2028-02");
    assert_eq!(ladder_refusal(months), None);
    let refused = [
        ("2028-Q1", "2028-06"),
        ("2028-03", "2028-Q4"),
        ("2028-Q3", "2028-Q2"),
        ("2028-05", "2028-04"),
        ("SPOT", "2028-Q2"),
        ("2028-CAL", "2029-CAL"),
        ("2028-Q1", "not a window"),
        ("2028-13", "2029-01"),
    ];
    for (first, last) in refused {
        let mut args = ladder();
        args["first_window"] = json!(first);
        args["last_window"] = json!(last);
        let refusal = ladder_refusal(args);
        assert_eq!(
            refusal.as_deref(),
            Some(LADDER_WINDOWS),
            "{first} to {last}"
        );
    }
}

#[test]
fn ladder_steps_and_prices_stay_within_the_limits() {
    let mut twenty_four = ladder();
    twenty_four["first_window"] = json!("2028-01");
    twenty_four["last_window"] = json!("2029-12");
    assert_eq!(ladder_refusal(twenty_four), None);
    let mut twenty_five = ladder();
    twenty_five["first_window"] = json!("2028-01");
    twenty_five["last_window"] = json!("2030-01");
    let refusal = ladder_refusal(twenty_five);
    assert_eq!(
        refusal.as_deref(),
        Some("Use at most 24 steps in one ladder.")
    );
    for step in ["0", "-50", "-66.6", "0.25"] {
        let mut args = ladder();
        args["price_step_usd"] = json!(step);
        assert_eq!(ladder_refusal(args), None, "step {step}");
    }
    // The 15th price would be 1000 - 14 * 71.5 = -1, or 1000 + 14 * 7200 = 101800.
    for step in ["-71.5", "-100", "7200"] {
        let mut args = ladder();
        args["price_step_usd"] = json!(step);
        let refusal = ladder_refusal(args).unwrap_or_default();
        assert!(
            refusal.contains("a step price is zero or less, or above 100000 USD"),
            "{step}"
        );
    }
    for step in ["1e2", "", "one hundred", "100,0"] {
        let mut args = ladder();
        args["price_step_usd"] = json!(step);
        let refusal = ladder_refusal(args);
        assert_eq!(
            refusal.as_deref(),
            Some("Use exact decimal text for price_step_usd, such as 100, 0 or -25."),
            "{step}"
        );
    }
    for price in ["0", "-1", "100000.01", "abc"] {
        let mut args = ladder();
        args["first_price_usd"] = json!(price);
        let refusal = ladder_refusal(args).unwrap_or_default();
        assert!(refusal.contains("first_price_usd"), "{price}");
    }
    for quantity in ["0", "100001"] {
        let mut args = ladder();
        args["quantity_mt"] = json!(quantity);
        assert!(
            ladder_refusal(args)
                .unwrap_or_default()
                .contains("quantity_mt")
        );
    }
    let mut args = ladder();
    args["source_message_seq"] = json!(0);
    assert!(ladder_refusal(args).is_some());
}

#[test]
fn ask_ladder_needs_a_template_and_bid_ladder_takes_none() {
    let mut ask = ladder();
    ask["side"] = json!("ASK");
    assert_eq!(
        ladder_refusal(ask.clone()).as_deref(),
        Some("Choose a supply template first: call list_my_supply_templates.")
    );
    let unknown = "Use a template_order_id from list_my_supply_templates for this market_product.";
    let mut not_an_id = ask.clone();
    not_an_id["template_order_id"] = json!("the latest ask");
    assert_eq!(ladder_refusal(not_an_id).as_deref(), Some(unknown));
    let mut named = ask;
    named["template_order_id"] = json!(uuid::Uuid::new_v4().to_string());
    assert_eq!(ladder_refusal(named), None);
    let mut bid_with_template = ladder();
    bid_with_template["template_order_id"] = json!(uuid::Uuid::new_v4().to_string());
    assert_eq!(
        ladder_refusal(bid_with_template).as_deref(),
        Some("Use template_order_id only for an ASK ladder.")
    );
    assert!(valid(
        "list_my_supply_templates",
        json!({"market_product": policy().products[0].code})
    ));
    assert!(!valid(
        "list_my_supply_templates",
        json!({"market_product": "unknown"})
    ));
}

#[test]
fn canonical_draft_digest_covers_each_field_and_normalizes_values() {
    let original = draft();
    let expected = digest(original.clone());
    let mut equal = original.clone();
    equal["quantity_mt"] = json!("10");
    equal["limit_price_usd"] = json!("100.0");
    equal["expires_at"] = json!("2026-11-12T20:00:00+08:00");
    assert_eq!(digest(equal), expected);
    let p = policy();
    for (field, value) in [
        ("side", json!("ASK")),
        ("market_product", json!(p.products[1].code)),
        ("delivery_point", json!(p.points[1].name)),
        ("availability_window", json!("2026-12")),
        ("quantity_mt", json!("11")),
        ("limit_price_usd", Value::Null),
        ("expires_at", Value::Null),
        ("source_message_seq", json!(2)),
    ] {
        let mut changed = original.clone();
        changed[field] = value;
        assert_ne!(digest(changed), expected, "{field}");
    }
}

#[test]
fn catalog_explains_market_fields_and_open_orders() {
    for entry in catalog().as_array().unwrap() {
        let props = &entry["input_schema"]["properties"];
        match entry["name"].as_str().unwrap() {
            "get_market_slice" | "create_draft" => {
                assert!(
                    props["availability_window"]["description"]
                        .as_str()
                        .unwrap()
                        .contains("SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL")
                );
                for field in ["market_product", "delivery_point"] {
                    assert!(
                        props[field]["description"]
                            .as_str()
                            .unwrap()
                            .contains("list_markets")
                    );
                }
            }
            "get_my_orders" => assert!(
                props["status"]["description"]
                    .as_str()
                    .unwrap()
                    .contains("OPEN returns open and partly filled orders")
            ),
            _ => {}
        }
    }
}

#[test]
fn catalog_market_choices_match_the_list_markets_source() {
    let source: Value =
        serde_json::from_str(include_str!("../../../deploy/rust/mcp-catalog.json")).unwrap();
    let products: Vec<_> = source["products"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            format!(
                "{} ({})",
                p["code"].as_str().unwrap(),
                p["name"].as_str().unwrap()
            )
        })
        .collect();
    let points: Vec<_> = source["delivery_points"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    let catalog = catalog();
    let serialized = catalog.to_string();
    println!(
        "System message tool catalog: {} characters",
        serialized.chars().count()
    );
    assert!(!serialized.contains("for example BIO_METHANOL"));
    for tool in ["get_market_slice", "create_draft"] {
        let entry = catalog
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == tool)
            .unwrap();
        let fields = &entry["input_schema"]["properties"];
        let product = fields["market_product"]["description"].as_str().unwrap();
        assert!(product.contains("E_METHANOL (e-Methanol)"));
        assert_eq!(
            product.split_once("Choices: ").unwrap().1,
            products.join(", ")
        );
        assert_eq!(
            fields["delivery_point"]["description"]
                .as_str()
                .unwrap()
                .split_once("Choices: ")
                .unwrap()
                .1,
            points.join(", ")
        );
    }
}

#[test]
fn invalid_draft_fields_return_fixed_guidance() {
    for (field, bad, expected) in [
        (
            "availability_window",
            json!("bad"),
            "Use SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL for availability_window.",
        ),
        (
            "market_product",
            json!("bad"),
            "Use a market_product code from list_markets.",
        ),
        (
            "delivery_point",
            json!("bad"),
            "Use a delivery_point name from list_markets.",
        ),
        (
            "quantity_mt",
            json!("bad"),
            "Use exact decimal text greater than zero and at most 100000 for quantity_mt.",
        ),
        (
            "limit_price_usd",
            json!("bad"),
            "Use exact decimal text greater than zero and at most 100000 for limit_price_usd.",
        ),
        (
            "expires_at",
            json!("bad"),
            "Use a future RFC3339 timestamp within 90 days for expires_at.",
        ),
        (
            "source_message_seq",
            json!(0),
            "Use the source_message_seq of a user message in this conversation.",
        ),
    ] {
        let mut args = draft();
        args[field] = bad;
        let err = tool("create_draft", args)
            .validate(&policy(), now())
            .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENTS");
        assert_eq!(err.message, expected);
    }
}

// get_market_trades: the periods and the argument checks. The clock is fixed:
// now() is Wednesday 2026-11-11 12:00 UTC.
#[test]
fn market_trade_periods_start_on_monday_or_seven_days_before() {
    let at = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
    let start = |period: MarketTradePeriod, now: DateTime<Utc>| period.bounds(now).start;
    assert_eq!(
        start(MarketTradePeriod::ThisWeek, now()),
        at("2026-11-09T00:00:00Z")
    );
    assert_eq!(
        start(MarketTradePeriod::Last7Days, now()),
        at("2026-11-04T12:00:00Z")
    );
    assert_eq!(MarketTradePeriod::ThisWeek.bounds(now()).end, now());
    let monday_midnight = at("2026-11-09T00:00:00Z");
    assert_eq!(
        start(MarketTradePeriod::ThisWeek, monday_midnight),
        monday_midnight
    );
    let last_sunday = at("2026-11-08T23:00:00Z");
    assert!(last_sunday < start(MarketTradePeriod::ThisWeek, now()));
    assert!(last_sunday >= start(MarketTradePeriod::Last7Days, now()));
}

#[test]
fn market_trade_arguments_use_catalog_names_and_known_periods() {
    let p = policy();
    let product = p.products[0].code.clone();
    let point = p.points[0].name.clone();
    assert!(valid("get_market_trades", json!({"period":"this_week"})));
    assert!(valid(
        "get_market_trades",
        json!({"period":"last_7_days","market_product":product,"delivery_point":point})
    ));
    for (args, expected) in [
        (
            json!({"period":"this_week","market_product":"x"}),
            "Use a market_product code from list_markets.",
        ),
        (
            json!({"period":"this_week","delivery_point":"x"}),
            "Use a delivery_point name from list_markets.",
        ),
    ] {
        let err = tool("get_market_trades", args)
            .validate(&policy(), now())
            .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENTS");
        assert_eq!(err.message, expected);
    }
    for args in [
        json!({}),
        json!({"period":"last_week"}),
        json!({"period":"this_week","organization_id":"x"}),
    ] {
        let parsed = serde_json::from_value::<AgentTool>(
            json!({"tool":"get_market_trades","arguments":args}),
        );
        assert!(parsed.is_err());
    }
}

#[test]
fn catalog_names_the_tool_for_each_question() {
    let catalog = catalog();
    let description = |name: &str| {
        let entry = catalog
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap();
        entry["description"].as_str().unwrap().to_owned()
    };
    let questions = [
        ("find_offers", "\"cheapest\""),
        ("compare_slices", "a spread or a difference"),
        ("get_market_trades", "\"what has matched this week\""),
        (
            "get_my_trades",
            "\"what did I trade last week\" with period last_week",
        ),
    ];
    for (name, question) in questions {
        assert!(description(name).contains(question), "{name}: {question}");
    }
}

#[path = "agent_question_tools/offers_unit.rs"]
mod offers_unit;

fn catalog_description(name: &str) -> String {
    let catalog = catalog();
    let entry = catalog
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap();
    entry["description"].as_str().unwrap().to_owned()
}

/// Persona round nine (N5): the model said that it cannot read volume, and it asked
/// for a second delivery point to give the spread of one place.
#[test]
fn catalog_names_the_volume_and_the_spread_of_one_place() {
    let slice = catalog_description("get_market_slice");
    for phrase in [
        "bid and ask quantity (volume): bid_quantity_mt and ask_quantity_mt",
        "bid_ask_spread_usd_per_mt",
        "reference_price_usd",
    ] {
        assert!(slice.contains(phrase), "get_market_slice: {phrase}");
    }
    let compare = catalog_description("compare_slices");
    for phrase in [
        "It needs two different delivery points.",
        "For the spread between bid and ask at one place, use get_market_slice.",
    ] {
        assert!(compare.contains(phrase), "compare_slices: {phrase}");
    }
}

/// Persona round nine (N9): the question card for 250000 mt did not state the limit.
/// The refusal of a draft amount above the limit states it.
#[test]
fn draft_amounts_above_the_limit_state_the_limit() {
    for (field, expected) in [
        (
            "quantity_mt",
            "quantity_mt is above the limit: one draft holds at most 100000 metric tonnes. \
             Ask the buyer for a quantity of at most 100000 metric tonnes.",
        ),
        (
            "limit_price_usd",
            "limit_price_usd is above the limit: a draft price is at most 100000 USD per metric tonne. \
             Ask the buyer for a price of at most 100000 USD per metric tonne.",
        ),
    ] {
        let mut args = draft();
        args[field] = json!("250000");
        let err = tool("create_draft", args)
            .validate(&policy(), now())
            .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENTS");
        assert_eq!(err.message, expected, "{field}");
    }
}
