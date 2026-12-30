//! Prepare a mandate for review. This tool has no connection, write path or
//! passkey input. The existing create route validates the terms again when
//! the user activates the card.
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ToolError, ToolOutput};
use crate::MarketPolicy;
use crate::desk::{
    DeskRole,
    artifacts::{DeskArtifact, MandateStatus},
    mandates::{MandateInput, kind_for_role},
    policy::MANDATE_WINDOW,
};

pub(super) const DRAFT_MANDATE: (&str, &str) = (
    "Draft one SPOT buyer mandate or supplier quote rule only when requested. \
     Ask for missing limits, market or expiry. Never guess them. This prepares a card for \
     the user to review and activate in the app. It places no orders.",
    r#"{"type":"object","properties":{
        "label":{"type":"string","description":"Short name in the user's language, up to 120 characters."},
        "market_product":{"type":"string","description":"Catalog product code."},
        "delivery_point":{"type":"string","description":"Catalog delivery point."},
        "max_order_qty_mt":{"type":"string","description":"Exact MT per order, 0.01 to 100000."},
        "max_daily_qty_mt":{"type":"string","description":"Exact MT per UTC day, at least the order limit and at most 500000."},
        "accumulation":{"type":"object","description":"Buyer only, when asked to build a position over time. All three inputs require the buyer's terms.","properties":{
            "target_mt":{"type":"string","description":"Total submission cap in MT, at least max_order_qty_mt and at most 500000, up to two decimals."},
            "participation_pct":{"type":"string","description":"Whole percentage from 1 to 100 of the best eligible ask size per decision."},
            "pacing":{"type":"string","enum":["even","accelerating"],"description":"Cumulative allowance to each UTC day end, linear or quadratic through expiry."}
        },"required":["target_mt","participation_pct","pacing"],"additionalProperties":false},
        "max_price_usd":{"type":"string","description":"Buyer only, required. Exact cap in USD/mt, 0.01 to 100000."},
        "spread_over_index_usd":{"type":"string","description":"Signed USD/mt over index. Supplier minimum (required), buyer additional maximum (optional)."},
        "last_look_threshold_mt":{"type":"string","description":"Ask before each order at or above this MT quantity. Omit for no last look."},
        "expires_at":{"type":"string","description":"RFC 3339 timestamp with zone, more than a minute ahead and within 366 days."}
    },"required":["label","market_product","delivery_point","max_order_qty_mt","max_daily_qty_mt","expires_at"],
    "additionalProperties":false}"#,
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DraftArguments {
    label: String,
    market_product: String,
    delivery_point: String,
    max_order_qty_mt: String,
    max_daily_qty_mt: String,
    #[serde(default, deserialize_with = "present_plan")]
    accumulation: Option<Value>,
    max_price_usd: Option<String>,
    spread_over_index_usd: Option<String>,
    last_look_threshold_mt: Option<String>,
    expires_at: String,
}

// A supplied null must fail the same validation as it does on direct activation.
fn present_plan<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

pub(super) fn draft_mandate(
    role: DeskRole,
    policy: &MarketPolicy,
    now: DateTime<Utc>,
    args: DraftArguments,
) -> Result<ToolOutput, ToolError> {
    let mut rules =
        json!({"market_product": args.market_product, "delivery_point": args.delivery_point});
    if let Some(plan) = args.accumulation {
        rules["accumulation"] = plan;
    }
    let input = MandateInput {
        kind: kind_for_role(role),
        label: args.label,
        rules,
        max_order_qty_mt: args.max_order_qty_mt,
        max_daily_qty_mt: args.max_daily_qty_mt,
        max_price_usd: args.max_price_usd,
        spread_over_index_usd: args.spread_over_index_usd,
        last_look_threshold_mt: args.last_look_threshold_mt,
        expires_at: args.expires_at,
        client_request_id: Uuid::new_v4(),
        webauthn_assertion: None,
    };
    let terms = input.validate(role, policy, now)?;
    // Use the exact decimals and whole-second expiry that the engine uses.
    // The card's ID is also the idempotency key of any later activation.
    let card = DeskArtifact::MandateProposal {
        artifact_id: input.client_request_id,
        mandate_id: None,
        kind: terms.kind,
        label: terms.label,
        rules: input.rules,
        max_order_qty_mt: terms.max_order_qty.to_string(),
        max_daily_qty_mt: terms.max_daily_qty.to_string(),
        max_price_usd: terms.max_price.map(|price| price.to_string()),
        spread_over_index_usd: terms.spread_over_index.map(|spread| spread.to_string()),
        last_look_threshold_mt: terms.last_look_threshold.map(|qty| qty.to_string()),
        expires_at: terms.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
        status: MandateStatus::Proposed,
    };
    Ok(ToolOutput::with_artifact(
        json!({
            "draft": card, "availability_window": MANDATE_WINDOW,
            "status": "proposed", "activation_required": true,
        }),
        card,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::{mandates::draft_input, test_support::product_code, tools::ToolName};
    use chrono::TimeZone;

    fn arguments() -> Value {
        json!({
            "label": "新加坡甲醇",
            "market_product": product_code("Methanol", "Bio"),
            "delivery_point": "Singapore",
            "max_order_qty_mt": "500",
            "max_daily_qty_mt": "1000",
            "max_price_usd": "904.005",
            "spread_over_index_usd": "-0.001",
            "last_look_threshold_mt": "350.50",
            "expires_at": "2027-01-10T12:00:00+08:00",
        })
    }

    fn draft(role: DeskRole, args: Value) -> Result<ToolOutput, ToolError> {
        let policy = serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 4, 8, 0, 0).unwrap();
        draft_mandate(role, &policy, now, super::super::parse_arguments(args)?)
    }

    #[test]
    fn each_role_gets_the_same_exact_draft_for_display_and_activation() {
        assert!(!ToolName::DraftMandate.writes());
        assert!(!ToolName::DraftMandate.verifies_prices(false));
        assert!(!ToolName::DraftMandate.verifies_prices(true));
        let mut supplier = arguments();
        supplier.as_object_mut().unwrap().remove("max_price_usd");
        for (role, args) in [
            (DeskRole::Buyer, arguments()),
            (DeskRole::Supplier, supplier),
        ] {
            let output = draft(role, args.clone()).unwrap();
            assert!(output.proposal_ids.is_empty());
            assert_eq!(output.artifacts.len(), 1);
            let card = json!(output.artifacts[0]);
            assert_eq!(output.content["draft"], card);
            assert_eq!(output.content["activation_required"], true);
            assert_eq!(card["status"], "proposed");
            assert!(card["mandate_id"].is_null());
            assert_eq!(card["kind"], json!(kind_for_role(role)));
            assert_eq!(card["max_price_usd"], args["max_price_usd"]);
            assert_eq!(card["spread_over_index_usd"], "-0.001");
            assert_eq!(card["last_look_threshold_mt"], "350.50");
            assert_eq!(card["expires_at"], "2027-01-10T04:00:00Z");
            let input = draft_input(&card).unwrap();
            assert_eq!(json!(input.client_request_id), card["artifact_id"]);
            assert!(input.webauthn_assertion.is_none());
            for (field, value) in input.canonical_terms().as_object().unwrap() {
                assert_eq!(&card[field], value, "{field}");
            }
            let mut legacy = card;
            legacy.as_object_mut().unwrap().remove("rules");
            assert!(draft_input(&legacy).is_none());
        }
    }

    #[test]
    fn accumulation_survives_draft_and_activation_without_widening_signed_terms() {
        let mut args = arguments();
        let plan = json!({"target_mt":"2500.50","participation_pct":"20","pacing":"accelerating"});
        args["accumulation"] = plan.clone();
        let output = draft(DeskRole::Buyer, args.clone()).unwrap();
        let card = &output.content["draft"];
        assert_eq!(card["rules"]["accumulation"], plan);
        assert_eq!(card["status"], "proposed");
        let activation = draft_input(card).unwrap();
        assert_eq!(activation.canonical_terms()["rules"], card["rules"]);
        let signed = activation.terms_digest().unwrap();
        for (key, value) in [
            ("target_mt", "3000"),
            ("participation_pct", "50"),
            ("pacing", "even"),
        ] {
            let mut changed = draft_input(card).unwrap();
            changed.rules["accumulation"][key] = json!(value);
            assert_ne!(changed.terms_digest().unwrap(), signed);
        }
        for invalid in [
            Value::Null,
            json!({}),
            json!({"target_mt":"2500.50","pacing":"even"}),
        ] {
            args["accumulation"] = invalid;
            assert!(draft(DeskRole::Buyer, args.clone()).is_err());
        }
    }

    #[test]
    fn an_invalid_limit_or_model_supplied_authority_cannot_make_a_card() {
        assert!(draft(DeskRole::Supplier, arguments()).is_err());
        for (key, value) in [
            ("kind", json!("supplier_quote_rule")),
            ("mandate_id", json!(Uuid::new_v4())),
            ("client_request_id", json!(Uuid::new_v4())),
            ("status", json!("active")),
            ("webauthn_assertion", Value::Null),
            ("availability_window", json!("2027-01")),
            ("max_price_usd", Value::Null),
            ("max_price_usd", json!(900)),
            ("max_order_qty_mt", json!("1000.001")),
            ("max_daily_qty_mt", json!("5e5")),
            ("last_look_threshold_mt", json!("0")),
            ("expires_at", json!("2026-12-04T08:00:59Z")),
            ("delivery_point", json!("unknown")),
        ] {
            let mut args = arguments();
            args[key] = value;
            assert!(draft(DeskRole::Buyer, args).is_err(), "{key}");
        }
    }
}
