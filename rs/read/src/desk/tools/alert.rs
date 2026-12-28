//! Prepare an alert for review in chat. Only the authenticated trigger and
//! profile routes can enable it after the trader confirms.
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::LazyLock;
use uuid::Uuid;

use super::{ToolContext, ToolError, ToolName, ToolOutput, advisor};
use crate::MarketPolicy;
use crate::desk::{
    amounts,
    artifacts::DeskArtifact,
    proactive::reactor::voyage_ports,
    profile,
    triggers::{
        StoredTrigger, TriggerKind, brief_clock, owned_triggers, physical_offer, validate_config,
    },
};

pub(super) const DRAFT_ALERT: (&str, &str) = (
    "Draft only when the trader asks for an alert or a daily brief. For a price lookup, use market tools. Ask for missing terms, never guess. \
     Use list_markets for catalog names. Market alerts only watch live SPOT markets. If a future window, \
     expiry, strict inequality or certification condition is requested, explain the limitation first and ask \
     whether an inclusive spot alert would work. Never drop a condition. price_below watches live offers at or below the price, \
     price_above watches live bids at or above it. Both need product, delivery point and price. \
     bid_demand needs product, point and minimum total bid quantity. compliant_savings needs \
     product and minimum compliant cost saving vs index for the saved voyage. Use empty config \
     for match_approval (notify about matches needing confirmation) and morning_brief (daily at a fixed UTC time). \
     For briefs require an explicit time and zone from the trader. Convert to UTC and flag that \
     the clock stays fixed in UTC across DST changes. No spread, hedge or swap monitoring. \
     The confirmation shows the terms. Keep the reply short and never say the alert is active.",
    r#"{"type":"object","properties":{
        "availability_window":{"type":"string","description":"Requested delivery window if specified. Only SPOT can be watched. Never substitute SPOT for a later window."},
        "kind":{"type":"string","enum":["price_below","price_above","compliant_savings","bid_demand","match_approval","morning_brief"]},
        "config":{"type":"object","properties":{
            "market_product":{"type":"string","description":"Catalog product code."},
            "delivery_point":{"type":"string","description":"Catalog delivery point."},
            "threshold_usd_per_mt":{"type":"string","description":"Price in USD/mt, exact decimal text."},
            "min_savings_usd_per_mt":{"type":"string","description":"Minimum saving in USD/mt, exact decimal text."},
            "min_quantity_mt":{"type":"string","description":"Minimum bid quantity in mt, exact decimal text."}
        },"additionalProperties":false},
        "hour_utc":{"type":"integer","minimum":0,"maximum":23,"description":"Required for morning_brief only."},
        "minute_utc":{"type":"integer","minimum":0,"maximum":59,"description":"Required for morning_brief only."}
    },"required":["kind","config"],"additionalProperties":false}"#,
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DraftAlert {
    kind: TriggerKind,
    config: Value,
    availability_window: Option<String>,
    hour_utc: Option<u8>,
    minute_utc: Option<u8>,
}

pub(super) const DRAFT_OFFER_ALERT: (&str, &str) = (
    "Draft a one-time alert for one SPOT offer that covers a saved physical voyage in full before its booking cutoff. \
     Use it when the buyer wants the whole stem, a set quantity or a saved vessel at a target price. \
     Get watch_id from find_voyages. The saved voyage sets the fuel, port, tonnes and deadline. If the buyer states \
     different ones, ask before drafting. The target is an offer price before delivery costs, in USD/MT. Ask if it is missing. \
     Below or under is lt. At most, or at or below, is lte. The buyer turns it on from the card. Never say it is active.",
    r#"{"type":"object","properties":{
        "watch_id":{"type":"string","description":"An active physical voyage from find_voyages."},
        "comparator":{"type":"string","enum":["lt","lte"]},
        "target_usd_per_mt":{"type":"string","description":"The buyer's own target in USD/MT, exact decimal text."}
    },"required":["watch_id","comparator","target_usd_per_mt"],"additionalProperties":false}"#,
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DraftOfferAlert {
    watch_id: Uuid,
    comparator: String,
    target_usd_per_mt: String,
}

/// Prepare the card only. The buyer's approval binds to these exact terms.
pub(super) async fn draft_offer_alert(
    context: &ToolContext,
    input: DraftOfferAlert,
) -> Result<ToolOutput, ToolError> {
    let own_words = std::iter::once(&context.source_text).chain(context.recent_buyer_texts.iter());
    let stated = amounts::parse_exact(&input.target_usd_per_mt).is_some_and(|target| {
        own_words
            .map(|text| text.to_lowercase())
            .any(|text| amounts::quoted_numbers(&text).any(|figure| figure == target))
    });
    if !stated {
        return Err(ToolError::invalid(
            "The buyer did not give this target. Ask for the offer price in USD per MT.",
        ));
    }
    let app = context.app.clone();
    let actor = context.actor;
    let terms = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            profile::ensure_not_paused(conn, &actor).await?;
            physical_offer::draft(
                conn,
                &app,
                actor,
                input.watch_id,
                &input.comparator,
                &input.target_usd_per_mt,
            )
            .await
        })
    })
    .await?;
    let mut content = json!({"physical_offer_draft":terms,"active":false});
    if let Some(terms) = content["physical_offer_draft"].as_object_mut() {
        terms.remove("watch_id");
        terms.remove("revision");
    }
    Ok(ToolOutput::with_artifact(
        content,
        DeskArtifact::PhysicalOfferDraft {
            artifact_id: Uuid::new_v4(),
            terms,
        },
    ))
}

// Recognize more restrictions than an alert can enforce. In particular,
// tons without "metric" and numbers in words still rule out a size-free
// alert. An ordinary quote such as "USD 950 per tonne" has no quantity.
static SHIPMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:(?:whole|full|entire) (?:lot|stem|amount|quantity|booking|requirement)|",
        r"booking (?:closes|deadline|cut[ -]?off)|saved voyage|enough for|cut[ -]?off|deadline|before|until|through|",
        r"by (?:today|tomorrow|next|mon|tue|wed|thu|fri|sat|sun)\w*|",
        r"(?:single|one) (?:spot )?(?:offer|ask|supplier|seller|lot)|",
        r"(?:[0-9,.]+|hundred|thousand)\s*[-‐‑–]?\s*(?:mt|t|(?:metric )?ton(?:ne)?s?))\b",
        r"|截止|整批|足量|单笔|一笔|(?:[0-9零一二三四五六七八九十百千万两])\s*(?:公?吨|mt)"
    ))
    .expect("shipment terms")
});

/// Generic price_below triggers are inclusive, indefinite, best-price
/// alerts. Never fall back to one when the buyer requested a specific lot.
fn size_or_deadline(text: &str) -> bool {
    SHIPMENT.is_match(text)
}

// The price-only trigger has neither a volume nor a deadline.
fn require_price_only(context: &ToolContext) -> Result<(), ToolError> {
    if !size_or_deadline(&context.source_text) {
        return Ok(());
    }
    Err(ToolError::invalid(
        if ToolName::DraftOfferAlert.available_for(context) {
            "A price-only alert cannot enforce a quantity or booking cutoff. Use find_voyages, then draft_offer_alert for a saved physical voyage. If none fits, ask which saved requirement to check."
        } else {
            "A price-only alert cannot enforce a quantity or booking cutoff. Ask which saved SPOT requirement to check."
        },
    ))
}

pub(super) async fn draft_alert(
    context: &ToolContext,
    input: DraftAlert,
) -> Result<ToolOutput, ToolError> {
    if input.kind == TriggerKind::PriceBelow {
        require_price_only(context)?;
    }
    // The savings reactor needs a saved route. Do not offer an alert that
    // would silently do nothing, or expose profile data in the model reply.
    let settings = if input.kind == TriggerKind::CompliantSavings {
        let actor = context.actor;
        crate::run_admitted(&context.app, move |conn| {
            Box::pin(async move { profile::read_profile(conn, &actor).await })
        })
        .await?
    } else {
        Value::Null
    };
    draft(&context.app.policy, input, &settings["fleet_defaults"])
}

fn draft(
    policy: &MarketPolicy,
    input: DraftAlert,
    fleet_defaults: &Value,
) -> Result<ToolOutput, ToolError> {
    let kind = input.kind;
    if let Some(window) = input.availability_window
        && (window != crate::desk::policy::MANDATE_WINDOW
            || matches!(kind, TriggerKind::MatchApproval | TriggerKind::MorningBrief))
    {
        return Err(ToolError::invalid(
            "Only SPOT market alerts are available. Ask before changing the delivery window.",
        ));
    }
    let config = validate_config(kind, &input.config, policy)?;
    if kind == TriggerKind::CompliantSavings {
        if config["market_product"]
            .as_str()
            .and_then(advisor::fuel_properties)
            .is_none()
        {
            return Err(ToolError::invalid(
                "Choose a product that supports compliant costs.",
            ));
        }
        if voyage_ports(fleet_defaults, policy).is_none() {
            return Err(ToolError::invalid(
                "Save departure and arrival ports in fleet defaults before setting a compliant savings alert.",
            ));
        }
    }
    let brief_schedule = match (kind, input.hour_utc, input.minute_utc) {
        (TriggerKind::MorningBrief, Some(hour @ 0..=23), Some(minute @ 0..=59)) => {
            Some(json!({"enabled":true,"hour_utc":hour,"minute_utc":minute}))
        }
        (TriggerKind::MorningBrief, _, _) => {
            return Err(ToolError::invalid(
                "Ask what time and time zone to use for the daily brief.",
            ));
        }
        (_, None, None) => None,
        _ => return Err(ToolError::invalid("Only a morning brief takes a time.")),
    };
    let card = DeskArtifact::AlertDraft {
        artifact_id: Uuid::new_v4(),
        kind,
        config,
        brief_schedule,
    };
    Ok(ToolOutput::with_artifact(
        json!({"draft":card,"saved":false,"activation_required":true}),
        card,
    ))
}

pub(super) const LIST_ALERTS: (&str, &str) = (
    "Look up this trader's alerts, including paused alerts and the daily brief. Use id only as trigger_id in draft_alert_change. Never show IDs. Prices are user thresholds, not market quotes.",
    r#"{"type":"object","properties":{},"additionalProperties":false}"#,
);

pub(super) const DRAFT_ALERT_CHANGE: (&str, &str) = (
    "Prepare a requested change to one existing alert from list_alerts. Ask which one when ambiguous. \
     Supply only requested fields. Pause with enabled=false, resume with true. Use exact positive \
     threshold text in the existing units. Live market alerts remain inclusive and SPOT. For a \
     daily brief time change require an explicit time and zone, convert to a fixed UTC clock. \
     No product, port, expiry, cooldown or deletion changes. Nothing changes until confirmation.",
    r#"{"type":"object","properties":{
        "trigger_id":{"type":"string","description":"Exact id from list_alerts."},
        "threshold":{"type":"string","description":"Exact decimal text in USD/mt for price or savings, mt for bid demand."},
        "enabled":{"type":"boolean"},
        "hour_utc":{"type":"integer","minimum":0,"maximum":23},
        "minute_utc":{"type":"integer","minimum":0,"maximum":59}
    },"required":["trigger_id"],"additionalProperties":false}"#,
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListAlerts {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DraftAlertChange {
    trigger_id: Uuid,
    threshold: Option<String>,
    enabled: Option<bool>,
    hour_utc: Option<u8>,
    minute_utc: Option<u8>,
}

async fn alerts(context: &ToolContext) -> Result<(Vec<StoredTrigger>, Value), ToolError> {
    let actor = context.actor;
    crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            let alerts = owned_triggers(conn, &actor).await?;
            let clock = if alerts.iter().any(|a| a.kind == TriggerKind::MorningBrief) {
                brief_clock(conn, &actor).await?
            } else {
                Value::Null
            };
            Ok((alerts, clock))
        })
    })
    .await
    .map_err(ToolError::from)
}

pub(super) async fn list_alerts(
    context: &ToolContext,
    _: ListAlerts,
) -> Result<ToolOutput, ToolError> {
    let (alerts, clock) = alerts(context).await?;
    let summaries: Vec<_> = alerts
        .iter()
        .map(|a| {
            if a.kind.one_shot() {
                // Pricing assumptions stay with the buyer. The model cannot change this rule.
                return json!({"id":a.id,"kind":a.kind,"enabled":a.enabled,"expires_at":a.expires_at});
            }
            let mut summary = json!({"id":a.id, "kind":a.kind, "config":a.config,
            "enabled":a.enabled, "cooldown_seconds":a.cooldown_seconds});
            if a.kind == TriggerKind::MorningBrief {
                summary["brief_schedule"] =
                    json!({"hour_utc":clock["hour_utc"],"minute_utc":clock["minute_utc"]});
            }
            summary
        })
        .collect();
    Ok(ToolOutput::content(json!({"alerts":summaries})))
}

pub(super) async fn draft_alert_change(
    context: &ToolContext,
    input: DraftAlertChange,
) -> Result<ToolOutput, ToolError> {
    let (alerts, clock) = alerts(context).await?;
    if (input.threshold.is_some() || input.enabled == Some(true))
        && alerts
            .iter()
            .any(|t| t.id == input.trigger_id && t.kind == TriggerKind::PriceBelow)
    {
        require_price_only(context)?;
    }
    change(&context.app.policy, input, &alerts, &clock)
}

fn change(
    policy: &MarketPolicy,
    input: DraftAlertChange,
    alerts: &[StoredTrigger],
    clock: &Value,
) -> Result<ToolOutput, ToolError> {
    let stored = alerts
        .iter()
        .find(|a| a.id == input.trigger_id)
        .ok_or_else(|| ToolError::invalid("Check the trader's alerts again with list_alerts."))?;
    let time = match (input.hour_utc, input.minute_utc) {
        (Some(hour), Some(minute)) => Some((hour, minute)),
        (None, None) => None,
        _ => {
            return Err(ToolError::invalid(
                "Specify both the UTC hour and minute for the daily brief.",
            ));
        }
    };
    let after = stored.changed_review(
        clock,
        input.enabled,
        input.threshold.as_deref(),
        time,
        policy,
    )?;
    let card = DeskArtifact::AlertChange {
        artifact_id: Uuid::new_v4(),
        before: stored.review(clock),
        after,
    };
    Ok(ToolOutput::with_artifact(
        json!({"draft":card,"saved":false,"confirmation_required":true}),
        card,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::{
        test_support::product_code,
        tools::{ToolName, parse_arguments},
    };

    fn policy() -> MarketPolicy {
        serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap()
    }

    fn prepare(args: Value) -> Result<ToolOutput, ToolError> {
        draft(
            &policy(),
            parse_arguments(args)?,
            &json!({"from_port":"Singapore","to_port":"Rotterdam"}),
        )
    }

    fn price() -> Value {
        json!({"kind":"price_below","config":{
            "market_product":product_code("Methanol","Bio"),"delivery_point":" Singapore ",
            "threshold_usd_per_mt":"748.0050"
        }})
    }

    #[test]
    fn a_price_only_alert_cannot_drop_a_quantity_or_a_deadline() {
        for text in [
            "Watch 500 MT for Aurora below $950 and buy it.",
            "Notify me once if 500 MT for Aurora is below $950 until Friday.",
            "Let me know when 500t for Aurora is under $950 delivered.",
            "Watch a 500-tonne offer for Aurora below $950 until Friday.",
            "Alert me for a single ask under $950 before the cutoff.",
            "Watch five hundred tonnes for Aurora below $950.",
            "如果 Aurora 的五百吨现货报价低于每吨 950 美元，提醒我。",
        ] {
            assert!(size_or_deadline(text), "{text}");
        }
        for text in [
            "Alert me when Bio Methanol in Rotterdam is at or below $950/MT.",
            "What's B30 at, and alert me below $900",
        ] {
            assert!(!size_or_deadline(text), "{text}");
        }
    }

    #[test]
    fn price_drafts_are_unverified_terms_for_confirmation_only() {
        assert!(!ToolName::DraftAlert.writes());
        assert!(!ToolName::DraftAlert.verifies_prices(false));
        assert!(!ToolName::DraftAlert.verifies_prices(true));
        for kind in ["price_below", "price_above"] {
            let mut args = price();
            args["kind"] = json!(kind);
            let out = prepare(args).unwrap();
            assert!(out.proposal_ids.is_empty());
            assert_eq!(out.artifacts.len(), 1);
            let card = json!(out.artifacts[0]);
            assert_eq!(card["artifact_type"], "alert_draft");
            assert_eq!(card["kind"], kind);
            assert_eq!(card["config"]["threshold_usd_per_mt"], "748.005");
            assert_eq!(card["config"]["delivery_point"], "Singapore");
            assert!(card["brief_schedule"].is_null());
            assert_eq!(
                out.content,
                json!({"draft":card,"saved":false,"activation_required":true})
            );
        }
    }

    #[test]
    fn no_model_authority_unknown_market_or_inexact_threshold() {
        for key in [
            "enabled",
            "artifact_id",
            "cooldown_seconds",
            "brief_schedule",
        ] {
            let mut args = price();
            args[key] = Value::Null;
            assert!(prepare(args).is_err());
        }
        let mut dated = price();
        dated["availability_window"] = json!("2027-07");
        assert!(prepare(dated.clone()).is_err());
        dated["availability_window"] = json!("SPOT");
        assert!(prepare(dated).is_ok());
        for (key, value) in [
            ("delivery_point", json!("Atlantis")),
            ("market_product", json!("Unknown")),
            ("threshold_usd_per_mt", json!(748)),
            ("threshold_usd_per_mt", json!("0")),
            ("threshold_usd_per_mt", json!("100000.01")),
            ("threshold_usd_per_mt", Value::Null),
            ("min_quantity_mt", json!("500")),
        ] {
            let mut args = price();
            args["config"][key] = value;
            assert!(prepare(args).is_err());
        }
    }

    #[test]
    fn only_briefs_take_an_explicit_complete_utc_clock() {
        let brief = json!({"kind":"morning_brief","config":{}});
        assert!(prepare(brief.clone()).is_err());
        for (hour, minute) in [(0, 0), (23, 59)] {
            let mut args = brief.clone();
            args["hour_utc"] = json!(hour);
            assert!(prepare(args.clone()).is_err());
            args["minute_utc"] = json!(minute);
            let out = prepare(args.clone()).unwrap();
            assert_eq!(
                out.content["draft"]["brief_schedule"],
                json!({"enabled":true,"hour_utc":hour,"minute_utc":minute})
            );
            args["kind"] = json!("match_approval");
            assert!(prepare(args).is_err());
        }
        for (hour, minute) in [(24, 0), (0, 60), (-1, 0)] {
            assert!(
                prepare(
                    json!({"kind":"morning_brief","config":{},"hour_utc":hour,"minute_utc":minute})
                )
                .is_err()
            );
        }
    }

    #[test]
    fn demand_savings_and_match_use_the_existing_trigger_shapes() {
        let product = product_code("Methanol", "Bio");
        let savings = json!({"kind":"compliant_savings","config":{"market_product":product,"min_savings_usd_per_mt":"4.5"}});
        assert!(
            draft(
                &policy(),
                parse_arguments(savings.clone()).unwrap(),
                &json!({})
            )
            .is_err()
        );
        for args in [
            savings,
            json!({"kind":"bid_demand","config":{"market_product":product,"delivery_point":"Singapore","min_quantity_mt":"500"}}),
            json!({"kind":"match_approval","config":{}}),
        ] {
            let card = prepare(args.clone()).unwrap().content["draft"].clone();
            assert_eq!(card["kind"], args["kind"]);
            assert_eq!(card["config"], args["config"]);
            assert!(card["brief_schedule"].is_null());
        }
    }
    fn existing(kind: TriggerKind) -> StoredTrigger {
        let now = chrono::Utc::now();
        StoredTrigger {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            organization_id: Uuid::new_v4(),
            kind,
            enabled: true,
            cooldown_seconds: 1800,
            last_fired_at: None,
            expires_at: None,
            created_at: now,
            updated_at: now,
            config: if kind == TriggerKind::PriceBelow {
                json!({"market_product":product_code("Methanol","Bio"),"delivery_point":"Singapore","threshold_usd_per_mt":"900"})
            } else {
                json!({})
            },
        }
    }

    fn review_edit(stored: &StoredTrigger, mut args: Value) -> Result<Value, ToolError> {
        args["trigger_id"] = json!(stored.id);
        let output = change(
            &policy(),
            parse_arguments(args)?,
            std::slice::from_ref(stored),
            &json!({"enabled":false,"hour_utc":7,"minute_utc":30}),
        )?;
        assert!(output.proposal_ids.is_empty());
        assert_eq!(output.content["saved"], false);
        assert_eq!(output.content["draft"], json!(output.artifacts[0]));
        Ok(output.content["draft"].clone())
    }

    #[test]
    fn alert_change_preserves_market_identity_and_revision() {
        let stored = existing(TriggerKind::PriceBelow);
        let draft = review_edit(&stored, json!({"threshold":"850.0050","enabled":false})).unwrap();
        assert_eq!(draft["before"], stored.to_json());
        let mut expected = stored.to_json();
        expected["enabled"] = json!(false);
        expected["config"]["threshold_usd_per_mt"] = json!("850.005");
        assert_eq!(draft["after"], expected);
        assert_ne!(draft["artifact_id"], draft["before"]["id"]);
        for tool in [ToolName::ListAlerts, ToolName::DraftAlertChange] {
            assert!(!tool.writes());
            assert!(!tool.verifies_prices(false));
        }
    }

    #[test]
    fn alert_change_rejects_unsupported_or_unchanged_terms() {
        let price = existing(TriggerKind::PriceBelow);
        for args in [
            json!({}),
            json!({"threshold":"900.00"}),
            json!({"enabled":true}),
            json!({"threshold":"0"}),
            json!({"threshold":805}),
            json!({"cooldown_seconds":80}),
            json!({"hour_utc":0,"minute_utc":1}),
            json!({"enabled":false,"delivery_point":"Rotterdam"}),
        ] {
            assert!(review_edit(&price, args).is_err());
        }
        let matches = existing(TriggerKind::MatchApproval);
        assert!(review_edit(&matches, json!({"threshold":"20"})).is_err());
        assert!(review_edit(&matches, json!({"enabled":false})).is_ok());
    }

    #[test]
    fn alert_change_clock_preserves_the_legacy_flag_and_requires_both_parts() {
        let brief = existing(TriggerKind::MorningBrief);
        let edit = review_edit(&brief, json!({"hour_utc":0,"minute_utc":5})).unwrap();
        assert_eq!(
            edit["after"]["brief_schedule"],
            json!({"enabled":false,"hour_utc":0,"minute_utc":5})
        );
        assert_eq!(edit["after"]["enabled"], true);
        for args in [
            json!({"hour_utc":8}),
            json!({"minute_utc":1}),
            json!({"hour_utc":24,"minute_utc":0}),
            json!({"hour_utc":12,"minute_utc":60}),
            json!({"threshold":"35"}),
        ] {
            assert!(review_edit(&brief, args).is_err());
        }
    }
}
