//! Argument checks of find_offers and compare_slices. No database is needed.
//! Loaded from agent_tools.rs, so run_agent_tools_unit.sh selects these cases.
use super::{now, policy, tool};
use serde_json::{Value, json};
use std::borrow::Cow;
use verdaxis_read::agent::tools::{AgentTool, REGION_ALIASES, ToolError, catalog};

fn product() -> String {
    policy().products[0].code.clone()
}

/// The text of a fixed refusal. These argument checks never build their message.
fn fixed_message(error: ToolError) -> &'static str {
    match error.message {
        Cow::Borrowed(message) => message,
        Cow::Owned(message) => panic!("expected a fixed refusal, got: {message}"),
    }
}

/// The fixed refusal message of a find_offers call, or Ok.
fn check_offers(changes: Value) -> Result<(), &'static str> {
    let mut arguments = json!({"market_product": product(), "availability_window": "SPOT"});
    for (key, value) in changes.as_object().unwrap() {
        arguments[key] = value.clone();
    }
    tool("find_offers", arguments)
        .validate(&policy(), now())
        .map_err(fixed_message)
}

/// The fixed refusal message of a compare_slices call, or Ok.
fn check_compare(point_a: &str, point_b: &str) -> Result<(), &'static str> {
    let arguments = json!({
        "market_product": product(),
        "availability_window": "SPOT",
        "delivery_point_a": point_a,
        "delivery_point_b": point_b,
    });
    tool("compare_slices", arguments)
        .validate(&policy(), now())
        .map_err(fixed_message)
}

#[test]
fn find_offers_refuses_an_unknown_region() {
    for region in ["Tianjin", "Middle East", ""] {
        assert_eq!(
            check_offers(json!({"region": region})),
            Err("Use a region from the catalog: Asia, Europe, Americas, ARA."),
            "{region}"
        );
    }
}

#[test]
fn find_offers_refuses_both_delivery_points_and_region() {
    let both = json!({"delivery_points": ["Singapore"], "region": "Asia"});
    assert_eq!(
        check_offers(both),
        Err("Use delivery_points or region, not both.")
    );
}

#[test]
fn find_offers_checks_regions_points_product_window_and_limit() {
    let entry = catalog()
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "find_offers")
        .unwrap()
        .clone();
    let regions = &entry["input_schema"]["properties"]["region"]["anyOf"][0]["enum"];
    assert_eq!(regions, &json!(["Asia", "Europe", "Americas", "ARA"]));
    for region in regions.as_array().unwrap() {
        assert_eq!(check_offers(json!({"region": region})), Ok(()));
    }
    assert_eq!(check_offers(json!({})), Ok(()));
    let eight: Vec<_> = policy()
        .points
        .iter()
        .map(|point| point.name.clone())
        .collect();
    assert_eq!(eight.len(), 8);
    assert_eq!(check_offers(json!({"delivery_points": eight})), Ok(()));
    let points_message = Err("Use 1 to 8 delivery_points names from list_markets.");
    let mut nine = eight.clone();
    nine.push(eight[0].clone());
    for points in [json!([]), json!(nine), json!(["Atlantis"])] {
        assert_eq!(
            check_offers(json!({"delivery_points": points})),
            points_message
        );
    }
    for limit in [1, 20] {
        assert_eq!(check_offers(json!({"limit": limit})), Ok(()));
    }
    for limit in [0, 21] {
        assert_eq!(
            check_offers(json!({"limit": limit})),
            Err("Use a limit from 1 to 20.")
        );
    }
    assert_eq!(
        check_offers(json!({"market_product": "bad"})),
        Err("Use a market_product code from list_markets.")
    );
    assert_eq!(
        check_offers(json!({"availability_window": "bad"})),
        Err("Use SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL for availability_window.")
    );
}

#[test]
fn region_alias_points_are_in_the_market_policy() {
    let policy = policy();
    assert!(!REGION_ALIASES.is_empty());
    for (alias, points) in REGION_ALIASES {
        assert!(
            policy.points.iter().all(|point| point.region != *alias),
            "{alias} is a policy region"
        );
        assert!(!points.is_empty(), "{alias}");
        for name in *points {
            assert!(
                policy.points.iter().any(|point| point.name == *name),
                "{alias}: {name} is not a delivery point"
            );
        }
    }
}

#[test]
fn compare_slices_refuses_the_same_place_twice() {
    assert_eq!(check_compare("Singapore", "Rotterdam"), Ok(()));
    assert_eq!(
        check_compare("Singapore", "Singapore"),
        Err("Use two different delivery points for delivery_point_a and delivery_point_b.")
    );
    assert_eq!(
        check_compare("Singapore", "Atlantis"),
        Err("Use a delivery_point name from list_markets.")
    );
}

#[test]
fn question_tools_refuse_unknown_fields() {
    let offers = json!({"market_product": product(), "availability_window": "SPOT"});
    let compare = json!({
        "market_product": product(),
        "availability_window": "SPOT",
        "delivery_point_a": "Singapore",
        "delivery_point_b": "Rotterdam",
    });
    for (name, arguments) in [("find_offers", offers), ("compare_slices", compare)] {
        let parsed = json!({"tool": name, "arguments": arguments.clone()});
        assert!(
            serde_json::from_value::<AgentTool>(parsed).is_ok(),
            "{name}"
        );
        for field in ["user_id", "organization_id"] {
            let mut forged = arguments.clone();
            forged[field] = json!("untrusted");
            let parsed = json!({"tool": name, "arguments": forged});
            assert!(
                serde_json::from_value::<AgentTool>(parsed).is_err(),
                "{name} {field}"
            );
        }
    }
}
