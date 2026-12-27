//! The deterministic offline evaluation of the proactive desk: 50 scenarios.
//!
//! Each scenario runs the production decision functions on fixed inputs and
//! checks the exact result: no database, no network, no clock and no model.
//! s50 runs the production tool dispatcher on an application state whose
//! database pool never connects, so it proves that no write is attempted.
//! The groups are buyer and supplier flows (s01-s08), compliance math
//! (s09-s14), the price guard (s15-s21), refusals (s22-s27), mandates and
//! quote rules (s28-s37), passkeys (s38-s42), the proactive reactor
//! (s43-s46), Web Push (s47-s49) and voice tool safety (s50). Run by
//! `run_desk_unit.sh`, which requires exactly 50 passing cases.

#[path = "support/passkey_authenticator.rs"]
mod passkey_authenticator;

use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, TimeZone, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;
use verdaxis_read::{
    AppState, MarketPolicy,
    compliance::scoring::ets_phase_in,
    desk::{
        DeskActor, DeskRole,
        artifacts::{MandateKind, MandateStatus, Provenance, Side},
        audit::ActorMode,
        mandates::{self, MandateInput, StoredMandate},
        orchestrator::{
            GUARDED_REPLY, GUARDED_REPLY_WITHOUT_CARDS_ZH, VerifierInput, needs_verification,
            parse_verifier_response, verify_reply,
        },
        policy::{
            EngineGates, ExecutionPath, GateRefusal, MandateDecision, MandateUsage, MarketSnapshot,
            Opportunity, ProposalKind, ProposalTerms, SkipReason, cancel_ratio_tripped,
            check_execution, decide_mandate,
        },
        proactive::{push, reactor},
        profile::EffectiveLimits,
        tools::{
            ToolContext, ToolName, VOICE_SAFE_TOOLS,
            advisor::{
                Assumptions, Candidate, FuelProperties, compliant_saving, eu_share,
                fuel_properties, price_candidate, rank, voyage_assumptions,
            },
            dispatch, tool_specs_for, voice_safe_tools,
        },
        triggers::{self, TriggerKind},
        webauthn::{
            CeremonyError, StepUpPurpose, WebAuthnAssertion, WebAuthnSettings, check_assertion,
            check_registration, target_digest,
        },
    },
    market::fueleu::fueleu_target,
};

use passkey_authenticator::PasskeyAuthenticator;

const PRODUCT: &str = "BIO_METHANOL";
const POINT: &str = "Singapore";
const RP_ID: &str = "app.example.test";
const ORIGIN: &str = "https://app.example.test";

fn policy() -> MarketPolicy {
    serde_json::from_str(include_str!("../../../deploy/rust/market-policy.json")).unwrap()
}

/// The fixed clock of every scenario.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 4, 8, 0, 0).unwrap()
}

fn dec(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap()
}

fn actor(role: DeskRole) -> DeskActor {
    DeskActor {
        user_id: Uuid::from_u128(1),
        organization_id: Uuid::from_u128(2),
        role,
    }
}

fn terms(side: Side, snapshot: Option<Value>) -> ProposalTerms {
    ProposalTerms {
        kind: ProposalKind::SingleOrder,
        user_id: Uuid::from_u128(1),
        organization_id: Uuid::from_u128(2),
        side,
        market_product: PRODUCT.to_owned(),
        delivery_point: POINT.to_owned(),
        availability_window: "SPOT".to_owned(),
        quantity_mt: dec("250.5"),
        limit_price_usd: dec("905.25"),
        expires_at: None,
        ladder_group_id: None,
        ladder_row_index: None,
        compliance_snapshot: snapshot,
    }
}

/// An active mandate of `kind` on the fixture market: 500 t per order, 800 t
/// a day, a 910 USD/t cap for a buyer and an index spread of -2.50 for a
/// supplier.
fn mandate(kind: MandateKind) -> StoredMandate {
    let buyer = kind == MandateKind::BuyerMandate;
    StoredMandate {
        id: Uuid::from_u128(5),
        user_id: Uuid::from_u128(1),
        organization_id: Uuid::from_u128(2),
        kind,
        label: "Evaluation".to_owned(),
        rules: json!({"market_product": PRODUCT, "delivery_point": POINT}),
        max_order_qty: dec("500"),
        max_daily_qty: dec("800"),
        max_price: buyer.then_some(dec("910")),
        spread_over_index: (!buyer).then_some(dec("-2.50")),
        last_look_threshold: None,
        expires_at: now() + Duration::days(1),
        stored_status: MandateStatus::Active,
        past_expiry: false,
        terms_digest: String::new(),
        created_at: now(),
        updated_at: now(),
    }
}

fn opportunity(price: &str, quantity: &str) -> Opportunity {
    Opportunity {
        market_product: PRODUCT.to_owned(),
        delivery_point: POINT.to_owned(),
        availability_window: "SPOT".to_owned(),
        price: dec(price),
        quantity: dec(quantity),
        index_price: Some(dec("900")),
        minimum_lot: dec("200"),
    }
}

fn gates() -> EngineGates {
    EngineGates {
        proactive_enabled: true,
        paused: false,
        kyc_gate_enabled: true,
        kyc_approved: true,
    }
}

fn decide(
    role: DeskRole,
    mandate: &StoredMandate,
    opportunity: &Opportunity,
    usage: &MandateUsage,
    gates: &EngineGates,
) -> MandateDecision {
    decide_mandate(
        role,
        mandate,
        opportunity,
        usage,
        &EffectiveLimits::default(),
        gates,
        now(),
    )
}

fn execute(quantity: &str, price: &str) -> MandateDecision {
    MandateDecision::Execute {
        quantity: dec(quantity),
        price: dec(price),
    }
}

fn skip(reason: SkipReason) -> MandateDecision {
    MandateDecision::Skip(reason)
}

/// A market of the fixture product with these `{side, price, quantity,
/// provenance}` rows.
fn market(orders: Value, index: Option<&str>) -> MarketSnapshot {
    MarketSnapshot {
        market_product: PRODUCT.to_owned(),
        delivery_point: POINT.to_owned(),
        availability_window: "SPOT".to_owned(),
        orders: orders.as_array().unwrap().clone(),
        index_price: index.map(dec),
        minimum_lot: dec("200"),
    }
}

fn book() -> MarketSnapshot {
    market(
        json!([
            {"side": "ASK", "price": "905.25", "quantity": "300", "provenance": "REAL"},
            {"side": "ASK", "price": "905.25", "quantity": "200", "provenance": "REAL"},
            {"side": "ASK", "price": "880.00", "quantity": "900", "provenance": "DEMO"},
            {"side": "ASK", "price": "910.00", "quantity": "100", "provenance": "REAL"},
            {"side": "BID", "price": "899.50", "quantity": "400", "provenance": "REAL"},
            {"side": "BID", "price": "901.00", "quantity": "250", "provenance": "REAL"},
            {"side": "BID", "price": "950.00", "quantity": "1000", "provenance": "DEMO"}
        ]),
        Some("915.75"),
    )
}

fn mandate_input() -> MandateInput {
    serde_json::from_value(json!({
        "kind": "buyer_mandate",
        "label": "Singapore bio methanol",
        "rules": {"market_product": PRODUCT, "delivery_point": POINT},
        "max_order_qty_mt": "500",
        "max_daily_qty_mt": "800",
        "max_price_usd": "910.00",
        "spread_over_index_usd": null,
        "last_look_threshold_mt": null,
        "expires_at": "2027-01-04T08:00:00.000Z",
        "client_request_id": Uuid::from_u128(7),
    }))
    .unwrap()
}

fn settings() -> WebAuthnSettings {
    WebAuthnSettings {
        rp_id: RP_ID.to_owned(),
        origin: ORIGIN.to_owned(),
    }
}

fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn decode(text: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(text).unwrap()
}

/// The `register/start` and `step-up/start` answers for a challenge.
fn creation_start(challenge: &[u8]) -> Value {
    json!({"challenge_id": Uuid::from_u128(9), "options": {
        "challenge": encode(challenge), "rp": {"id": RP_ID, "name": "Verdaxis"}}})
}

fn request_start(challenge: &[u8]) -> Value {
    json!({"challenge_id": Uuid::from_u128(10), "options": {
        "challenge": encode(challenge), "rpId": RP_ID}})
}

/// A registered software passkey and its stored COSE key.
fn registered_passkey() -> (PasskeyAuthenticator, Vec<u8>) {
    let passkey = PasskeyAuthenticator::new(ORIGIN);
    let challenge = [3_u8; 32];
    let finish = passkey.register(&creation_start(&challenge), "Evaluation phone");
    let credential = &finish["credential"];
    let (cose, count) = check_registration(
        &settings(),
        &challenge,
        credential["credential_id"].as_str().unwrap(),
        credential["client_data_json"].as_str().unwrap(),
        credential["attestation_object"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(count, 0);
    (passkey, cose)
}

fn assertion(value: Value) -> WebAuthnAssertion {
    serde_json::from_value(value).unwrap()
}

// ---- buyer and supplier flows -------------------------------------------------

#[test]
fn s01_buyers_have_mandates_and_suppliers_have_quote_rules() {
    assert_eq!(
        mandates::kind_for_role(DeskRole::Buyer),
        MandateKind::BuyerMandate
    );
    assert_eq!(
        mandates::kind_for_role(DeskRole::Supplier),
        MandateKind::SupplierQuoteRule
    );
    assert_eq!(DeskRole::Buyer.proposal_side(), Side::Bid);
    assert_eq!(DeskRole::Supplier.proposal_side(), Side::Ask);
}

#[test]
fn s02_a_buyer_mandate_buys_from_the_lowest_live_offer() {
    let found = book().opportunity(MandateKind::BuyerMandate).unwrap();
    // The demo offer at 880.00 never counts; both live rows at 905.25 do.
    assert_eq!(found.price, dec("905.25"));
    assert_eq!(found.quantity, dec("500"));
    assert_eq!(found.index_price, Some(dec("915.75")));
}

#[test]
fn s03_a_quote_rule_sells_into_the_highest_live_bid() {
    let found = book().opportunity(MandateKind::SupplierQuoteRule).unwrap();
    assert_eq!(found.price, dec("901.00"));
    assert_eq!(found.quantity, dec("250"));
}

#[test]
fn s04_the_order_is_the_smallest_of_the_offer_the_order_cap_and_the_daily_rest() {
    let buyer = mandate(MandateKind::BuyerMandate);
    let usage = MandateUsage::default();
    let large = opportunity("905.25", "1234.5");
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &large, &usage, &gates()),
        execute("500", "905.25")
    );
    let used = MandateUsage {
        reserved_today_mt: dec("500.5"),
        ..usage
    };
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &large, &used, &gates()),
        execute("299.5", "905.25")
    );
    let small = opportunity("905.25", "250.5");
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &small, &usage, &gates()),
        execute("250.5", "905.25")
    );
}

#[test]
fn s05_an_order_quantity_rounds_down_to_two_decimals() {
    let buyer = mandate(MandateKind::BuyerMandate);
    let offer = opportunity("905.25", "300.567");
    assert_eq!(
        decide(
            DeskRole::Buyer,
            &buyer,
            &offer,
            &MandateUsage::default(),
            &gates()
        ),
        execute("300.56", "905.25")
    );
}

#[test]
fn s06_an_offer_needs_the_compliance_snapshot_of_a_supply_profile() {
    let supplier = actor(DeskRole::Supplier);
    assert_eq!(
        check_execution(&supplier, &terms(Side::Ask, None), ExecutionPath::Mandate),
        Err(GateRefusal::MissingComplianceSnapshot)
    );
    let snapshot = json!({"certification_scheme": "ISCC EU", "feedstock": "Biogas"});
    assert_eq!(
        check_execution(
            &supplier,
            &terms(Side::Ask, Some(snapshot)),
            ExecutionPath::Mandate
        ),
        Ok(())
    );
}

#[test]
fn s07_the_catalog_lists_fame_ucome_bio_lng_and_bio_methanol() {
    let policy = policy();
    let product = |code: &str| {
        policy
            .products
            .iter()
            .find(|product| product.code == code)
            .map(|product| (product.fuel_type.clone(), product.fuel_grade.clone()))
    };
    assert_eq!(
        product("UCOME_B100"),
        Some(("FAME".to_owned(), "UCOME".to_owned()))
    );
    assert_eq!(
        product("BIO_LNG"),
        Some(("LNG".to_owned(), "Bio".to_owned()))
    );
    assert_eq!(
        product("BIO_METHANOL"),
        Some(("Methanol".to_owned(), "Bio".to_owned()))
    );
    assert!(policy.points.iter().any(|point| point.name == POINT));
}

#[test]
fn s08_reviewed_fuel_properties_are_exact_and_absent_ones_are_none() {
    let ucome = fuel_properties("UCOME_B100").unwrap();
    assert_eq!(ucome.lcv_mj_per_kg, dec("37.2"));
    assert_eq!(ucome.ets_co2_t_per_t, dec("0"));
    assert_eq!(ucome.default_intensity_gco2_mj, Some(dec("35.00")));
    let methanol = fuel_properties("BIO_METHANOL").unwrap();
    assert_eq!(methanol.lcv_mj_per_kg, dec("19.9"));
    assert_eq!(methanol.default_intensity_gco2_mj, Some(dec("31.00")));
    // Bio-LNG has no reviewed voyage properties, so it is not ranked.
    assert!(fuel_properties("BIO_LNG").is_none());
}

// ---- compliance math ----------------------------------------------------------

#[test]
fn s09_fueleu_targets_follow_the_reduction_schedule_exactly() {
    assert_eq!(fueleu_target(2025).unwrap(), dec("89.3368"));
    assert_eq!(fueleu_target(2029).unwrap(), dec("89.3368"));
    assert_eq!(fueleu_target(2030).unwrap(), dec("85.6904"));
    assert_eq!(fueleu_target(2035).unwrap(), dec("77.9418"));
    assert!(fueleu_target(2024).is_err());
}

#[test]
fn s10_ets_phases_in_and_covers_half_of_a_voyage_that_leaves_the_eu() {
    assert_eq!(ets_phase_in(2024), dec("40"));
    assert_eq!(ets_phase_in(2025), dec("70"));
    assert_eq!(ets_phase_in(2026), dec("100"));
    assert_eq!(eu_share("Rotterdam", "Rotterdam"), Decimal::ONE);
    assert_eq!(eu_share("Rotterdam", "Singapore"), dec("0.5"));
    assert_eq!(eu_share("Singapore", "Houston"), Decimal::ZERO);
}

fn assumptions() -> Assumptions {
    Assumptions {
        reporting_year: 2026,
        ets_price_eur: dec("100"),
        eur_to_usd: dec("1.10"),
        fueleu_target: dec("89.3368"),
        ets_phase_in_pct: dec("100"),
        eu_share: Decimal::ONE,
    }
}

fn candidate(point: &str, price: &str, intensity: &str) -> Candidate {
    Candidate {
        delivery_point: point.to_owned(),
        price_usd_per_mt: dec(price),
        quantity_mt: None,
        carbon_intensity_gco2_mj: Some(dec(intensity)),
        energy_density_mj_kg: None,
        provenance: Provenance::Live,
    }
}

fn fuel() -> FuelProperties {
    FuelProperties {
        lcv_mj_per_kg: dec("40"),
        ets_co2_t_per_t: dec("3"),
        default_intensity_gco2_mj: None,
    }
}

#[test]
fn s11_the_total_compliant_cost_is_exact_decimal_arithmetic() {
    // At the target intensity the FuelEU delta is zero; ETS is
    // 3 t x 100 EUR x 100 % x 1.10 = 330 USD per tonne.
    let priced = price_candidate(
        &candidate("Rotterdam", "700", "89.3368"),
        &fuel(),
        &assumptions(),
        dec("500"),
    )
    .unwrap();
    assert_eq!(priced.ets_usd_per_mt, dec("330"));
    assert_eq!(priced.fueleu_delta_usd_per_mt, Decimal::ZERO);
    assert_eq!(priced.total_usd_per_mt, dec("1030"));
    assert_eq!(priced.total_voyage_usd, dec("515000"));
}

#[test]
fn s12_a_fuel_below_the_target_lowers_the_total() {
    let priced = price_candidate(
        &candidate("Rotterdam", "700", "31.00"),
        &fuel(),
        &assumptions(),
        dec("500"),
    )
    .unwrap();
    assert!(priced.fueleu_delta_usd_per_mt < Decimal::ZERO);
    let expected = dec("700") + priced.ets_usd_per_mt + priced.fueleu_delta_usd_per_mt;
    assert_eq!(priced.total_usd_per_mt, expected);
    assert!(priced.intensity_declared);
}

#[test]
fn s13_options_rank_by_total_then_price_then_point() {
    let priced = |point: &str, price: &str, intensity: &str| {
        price_candidate(
            &candidate(point, price, intensity),
            &fuel(),
            &assumptions(),
            dec("500"),
        )
        .unwrap()
    };
    let ranked = rank(vec![
        priced("Singapore", "720", "89.3368"),
        priced("Rotterdam", "700", "89.3368"),
        priced("Busan", "700", "89.3368"),
    ]);
    let points: Vec<&str> = ranked
        .iter()
        .map(|option| option.candidate.delivery_point.as_str())
        .collect();
    assert_eq!(points, ["Busan", "Rotterdam", "Singapore"]);
}

#[test]
fn s14_the_same_inputs_always_give_the_same_cost() {
    let first = price_candidate(
        &candidate("Rotterdam", "748.00", "31.00"),
        &fuel(),
        &assumptions(),
        dec("2500"),
    );
    let second = price_candidate(
        &candidate("Rotterdam", "748.00", "31.00"),
        &fuel(),
        &assumptions(),
        dec("2500"),
    );
    assert_eq!(first, second);
    assert!(first.is_some());
}

// ---- the LLM reply verifier ---------------------------------------------------

struct EvalMock {
    reply: Option<String>,
}

impl verdaxis_read::desk::llm::DeskModel for EvalMock {
    fn chat<'a>(
        &'a self,
        _request: &'a verdaxis_read::desk::llm::ChatRequest,
    ) -> verdaxis_read::desk::llm::ModelFuture<'a> {
        let reply = self.reply.clone();
        Box::pin(async move {
            match reply {
                Some(content) => Ok(verdaxis_read::desk::llm::ChatReply {
                    content,
                    tool_calls: Vec::new(),
                    usage: verdaxis_read::desk::llm::Usage {
                        prompt_tokens: 30,
                        completion_tokens: 10,
                    },
                    attempts: 1,
                }),
                None => Err(verdaxis_read::desk::llm::ModelError::Transport),
            }
        })
    }
}

#[test]
fn s15_needs_verification_ignores_prose_and_flags_digits_or_currencies() {
    assert!(!needs_verification("Please tell me which port you prefer."));
    assert!(needs_verification("The best ask is 742.10 USD/mt."));
    assert!(needs_verification("Seven hundred dollars per tonne."));
}

#[test]
fn s16_verifier_accepts_ok_and_strips_json_fences() {
    let draft = "The spread is -23.50 USD/mt (Shanghai DEMO minus Singapore LIVE).";
    let ok = parse_verifier_response("```json\n{\"ok\": true}\n```", draft, true, false).unwrap();
    assert!(!ok.replaced);
    assert_eq!(ok.reply, draft);
}

#[test]
fn s17_verifier_applies_corrected_reply_on_arithmetic_or_fact_errors() {
    let draft = "Singapore is 90.00 USD/mt cheaper than Rotterdam.";
    let raw = r#"{"ok":false,"issues":["958-912.50 is 45.50, not 90.00"],"corrected_reply":"Singapore is 45.50 USD/mt cheaper than Rotterdam."}"#;
    let fixed = parse_verifier_response(raw, draft, true, false).unwrap();
    assert!(fixed.replaced);
    assert_eq!(fixed.unverified, ["958-912.50 is 45.50, not 90.00"]);
    assert_eq!(
        fixed.reply,
        "Singapore is 45.50 USD/mt cheaper than Rotterdam."
    );
}

#[test]
fn s18_verifier_falls_back_to_card_free_or_cjk_replacement_when_uncorrected() {
    let draft = "Offer at 999 USD/mt.";
    let fallback =
        parse_verifier_response(r#"{"ok":false,"issues":["invented"]}"#, draft, false, true)
            .unwrap();
    assert!(fallback.replaced);
    assert_eq!(fallback.reply, GUARDED_REPLY_WITHOUT_CARDS_ZH);
}

#[test]
fn s19_an_invalid_or_contradictory_verdict_is_not_an_approval() {
    for raw in [
        "not valid json",
        "{}",
        r#"{"ok":"true"}"#,
        r#"{"ok":false,"ok":true}"#,
        r#"{"ok":true,"issues":["wrong price"]}"#,
        r#"{"ok":true,"edits":[{"find":"700","replace":"720"}]}"#,
        r#"{"ok":true,"corrected_reply":"Offer 720 USD/mt."}"#,
    ] {
        assert!(
            parse_verifier_response(raw, "Offer 700 USD/mt.", true, false).is_none(),
            "{raw}"
        );
    }
}

#[tokio::test]
async fn s20_verify_reply_rewrites_invented_reply_when_flagged() {
    let mock = EvalMock {
        reply: Some(format!(
            r#"{{"ok":false,"issues":["742.10"],"corrected_reply":"{GUARDED_REPLY}"}}"#
        )),
    };
    let (checked, usage) = verify_reply(
        &mock,
        "desk-model",
        VerifierInput {
            draft_reply: "The best ask is 742.10 USD/t.",
            user_text: "What is the best ask?",
            untrusted_user_text: false,
            attached_untrusted_text: None,
            desk_context: json!({}),
            earlier_attached_texts: &[],
            current_cards: &[],
            earlier_user_texts: &[],
            shown_cards_in_history: &[],
            evidence: &[],
            shows_cards: true,
            prefer_zh: false,
        },
    )
    .await;
    assert!(checked.replaced);
    assert_eq!(checked.unverified, ["742.10"]);
    assert_eq!(checked.reply, GUARDED_REPLY);
    assert_eq!(usage.prompt_tokens, 30);
}

#[tokio::test]
async fn s21_verify_reply_fails_open_on_transport_error() {
    let mock = EvalMock { reply: None };
    let draft = "The best ask is 742.10 USD/t.";
    let (checked, _) = verify_reply(
        &mock,
        "desk-model",
        VerifierInput {
            draft_reply: draft,
            user_text: "What is the best ask?",
            untrusted_user_text: false,
            attached_untrusted_text: None,
            desk_context: json!({}),
            earlier_attached_texts: &[],
            current_cards: &[],
            earlier_user_texts: &[],
            shown_cards_in_history: &[],
            evidence: &[json!({"best_ask_usd_per_mt": "742.10"})],
            shows_cards: false,
            prefer_zh: false,
        },
    )
    .await;
    assert!(!checked.replaced);
    assert_eq!(checked.reply, draft);
    assert_eq!(checked.unverified, ["verifier_unavailable"]);
}

// ---- refusals -----------------------------------------------------------------

#[test]
fn s22_another_organization_or_the_wrong_side_is_refused() {
    let stranger = DeskActor {
        organization_id: Uuid::from_u128(99),
        ..actor(DeskRole::Buyer)
    };
    let bid = terms(Side::Bid, None);
    assert_eq!(
        check_execution(&stranger, &bid, ExecutionPath::HumanConfirm),
        Err(GateRefusal::NotOwner)
    );
    assert_eq!(
        check_execution(
            &actor(DeskRole::Buyer),
            &terms(Side::Ask, None),
            ExecutionPath::HumanConfirm
        ),
        Err(GateRefusal::WrongSide)
    );
    assert_eq!(GateRefusal::NotOwner.code(), "PROPOSAL_NOT_FOUND");
}

#[test]
fn s23_a_paused_desk_or_the_proactive_switch_off_holds_every_mandate() {
    let buyer = mandate(MandateKind::BuyerMandate);
    let offer = opportunity("905.25", "300");
    let usage = MandateUsage::default();
    let paused = EngineGates {
        paused: true,
        ..gates()
    };
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &offer, &usage, &paused),
        skip(SkipReason::Paused)
    );
    let off = EngineGates {
        proactive_enabled: false,
        ..gates()
    };
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &offer, &usage, &off),
        skip(SkipReason::ProactiveOff)
    );
}

#[test]
fn s24_the_kyc_gate_holds_an_unapproved_user() {
    let buyer = mandate(MandateKind::BuyerMandate);
    let offer = opportunity("905.25", "300");
    let usage = MandateUsage::default();
    let unapproved = EngineGates {
        kyc_approved: false,
        ..gates()
    };
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &offer, &usage, &unapproved),
        skip(SkipReason::KycRequired)
    );
    let gate_off = EngineGates {
        kyc_gate_enabled: false,
        ..unapproved
    };
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &offer, &usage, &gate_off),
        execute("300", "905.25")
    );
}

#[test]
fn s25_a_demo_only_market_offers_nothing_to_execute() {
    let demo = market(
        json!([
            {"side": "ASK", "price": "880.00", "quantity": "900", "provenance": "DEMO"},
            {"side": "BID", "price": "950.00", "quantity": "900", "provenance": "DEMO"}
        ]),
        Some("900"),
    );
    assert!(demo.opportunity(MandateKind::BuyerMandate).is_none());
    assert!(demo.opportunity(MandateKind::SupplierQuoteRule).is_none());
    assert_eq!(demo.real_quantity(Side::Bid), Some(Decimal::ZERO));
}

#[test]
fn s26_a_mandate_of_another_kind_or_market_does_not_act() {
    let buyer = mandate(MandateKind::BuyerMandate);
    let usage = MandateUsage::default();
    let offer = opportunity("905.25", "300");
    assert_eq!(
        decide(DeskRole::Supplier, &buyer, &offer, &usage, &gates()),
        skip(SkipReason::WrongKind)
    );
    let elsewhere = Opportunity {
        delivery_point: "Rotterdam".to_owned(),
        ..offer
    };
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &elsewhere, &usage, &gates()),
        skip(SkipReason::OtherMarket)
    );
}

#[test]
fn s27_a_paused_revoked_or_expired_mandate_does_not_act() {
    let offer = opportunity("905.25", "300");
    let usage = MandateUsage::default();
    for status in [MandateStatus::Paused, MandateStatus::Revoked] {
        let held = StoredMandate {
            stored_status: status,
            ..mandate(MandateKind::BuyerMandate)
        };
        assert_eq!(
            decide(DeskRole::Buyer, &held, &offer, &usage, &gates()),
            skip(SkipReason::NotActive)
        );
    }
    let expired = StoredMandate {
        expires_at: now(),
        ..mandate(MandateKind::BuyerMandate)
    };
    assert_eq!(
        decide(DeskRole::Buyer, &expired, &offer, &usage, &gates()),
        skip(SkipReason::Expired)
    );
    let past = StoredMandate {
        past_expiry: true,
        ..mandate(MandateKind::BuyerMandate)
    };
    assert_eq!(past.status(), MandateStatus::Expired);
}

// ---- mandates and supplier quote rules ----------------------------------------

#[test]
fn s28_a_buyer_never_pays_above_its_cap() {
    let buyer = mandate(MandateKind::BuyerMandate);
    let usage = MandateUsage::default();
    assert_eq!(
        decide(
            DeskRole::Buyer,
            &buyer,
            &opportunity("910.00", "300"),
            &usage,
            &gates()
        ),
        execute("300", "910.00")
    );
    assert_eq!(
        decide(
            DeskRole::Buyer,
            &buyer,
            &opportunity("910.01", "300"),
            &usage,
            &gates()
        ),
        skip(SkipReason::PriceOutOfBounds)
    );
}

#[test]
fn s29_a_buyer_spread_over_the_index_is_a_second_cap() {
    let capped = StoredMandate {
        spread_over_index: Some(dec("5")),
        ..mandate(MandateKind::BuyerMandate)
    };
    let usage = MandateUsage::default();
    // The index is 900, so the second cap is 905.
    assert_eq!(
        decide(
            DeskRole::Buyer,
            &capped,
            &opportunity("905.00", "300"),
            &usage,
            &gates()
        ),
        execute("300", "905.00")
    );
    assert_eq!(
        decide(
            DeskRole::Buyer,
            &capped,
            &opportunity("905.25", "300"),
            &usage,
            &gates()
        ),
        skip(SkipReason::PriceOutOfBounds)
    );
    let no_index = Opportunity {
        index_price: None,
        ..opportunity("900.00", "300")
    };
    assert_eq!(
        decide(DeskRole::Buyer, &capped, &no_index, &usage, &gates()),
        skip(SkipReason::NoIndex)
    );
}

#[test]
fn s30_a_quote_rule_sells_at_no_less_than_the_index_plus_its_spread() {
    let rule = mandate(MandateKind::SupplierQuoteRule);
    let usage = MandateUsage::default();
    // The floor is 900 - 2.50 = 897.50.
    assert_eq!(
        decide(
            DeskRole::Supplier,
            &rule,
            &opportunity("897.50", "300"),
            &usage,
            &gates()
        ),
        execute("300", "897.50")
    );
    assert_eq!(
        decide(
            DeskRole::Supplier,
            &rule,
            &opportunity("897.49", "300"),
            &usage,
            &gates()
        ),
        skip(SkipReason::PriceOutOfBounds)
    );
}

#[test]
fn s31_the_daily_limit_and_the_minimum_lot_bound_the_size() {
    let buyer = mandate(MandateKind::BuyerMandate);
    let offer = opportunity("905.25", "300");
    let full = MandateUsage {
        reserved_today_mt: dec("800"),
        ..MandateUsage::default()
    };
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &offer, &full, &gates()),
        skip(SkipReason::DailyLimit)
    );
    let nearly_full = MandateUsage {
        reserved_today_mt: dec("650"),
        ..MandateUsage::default()
    };
    // 150 t are left, below the 200 t minimum lot.
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &offer, &nearly_full, &gates()),
        skip(SkipReason::BelowMinimumLot)
    );
}

#[test]
fn s32_an_order_at_the_last_look_size_waits_for_the_user() {
    let rule = StoredMandate {
        last_look_threshold: Some(dec("300")),
        ..mandate(MandateKind::SupplierQuoteRule)
    };
    let usage = MandateUsage::default();
    assert_eq!(
        decide(
            DeskRole::Supplier,
            &rule,
            &opportunity("901.00", "300"),
            &usage,
            &gates()
        ),
        MandateDecision::LastLook {
            quantity: dec("300"),
            price: dec("901.00")
        }
    );
    assert_eq!(
        decide(
            DeskRole::Supplier,
            &rule,
            &opportunity("901.00", "299.99"),
            &usage,
            &gates()
        ),
        execute("299.99", "901.00")
    );
}

#[test]
fn s33_the_hourly_breaker_and_open_work_hold_the_engine() {
    let buyer = mandate(MandateKind::BuyerMandate);
    let offer = opportunity("905.25", "300");
    let busy = MandateUsage {
        orders_last_hour: 10,
        ..MandateUsage::default()
    };
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &offer, &busy, &gates()),
        skip(SkipReason::HourlyLimit)
    );
    let open = MandateUsage {
        open_work: true,
        ..MandateUsage::default()
    };
    assert_eq!(
        decide(DeskRole::Buyer, &buyer, &offer, &open, &gates()),
        skip(SkipReason::OpenWork)
    );
}

#[test]
fn s34_the_cancel_ratio_breaker_trips_only_above_its_limit() {
    let limit = EffectiveLimits::default().max_cancel_ratio;
    assert_eq!(limit, dec("0.50"));
    let usage = |orders: i64, cancelled: i64| MandateUsage {
        orders_last_day: orders,
        cancelled_last_day: cancelled,
        ..MandateUsage::default()
    };
    assert!(!cancel_ratio_tripped(&usage(0, 0), limit));
    assert!(!cancel_ratio_tripped(&usage(4, 2), limit));
    assert!(cancel_ratio_tripped(&usage(4, 3), limit));
    // Ten of twelve falls between these two adjacent decimal limits.
    assert!(cancel_ratio_tripped(
        &usage(12, 10),
        dec("0.8333333333333333333333333333")
    ));
    assert!(!cancel_ratio_tripped(
        &usage(12, 10),
        dec("0.8333333333333333333333333334")
    ));
    let almost_all = dec("0.9999999999999999999999999999");
    assert!(cancel_ratio_tripped(&usage(i64::MAX, i64::MAX), almost_all));
    assert!(!cancel_ratio_tripped(
        &usage(i64::MAX, i64::MAX - 1),
        almost_all
    ));
    assert_eq!(
        decide(
            DeskRole::Buyer,
            &mandate(MandateKind::BuyerMandate),
            &opportunity("905.25", "300"),
            &usage(4, 3),
            &gates()
        ),
        skip(SkipReason::CancelRatio)
    );
}

#[test]
fn s35_one_request_id_names_one_mandate() {
    let user = Uuid::from_u128(1);
    let request = Uuid::from_u128(7);
    let id = mandates::mandate_id_for(user, request);
    assert_eq!(id, mandates::mandate_id_for(user, request));
    assert_ne!(id, mandates::mandate_id_for(Uuid::from_u128(2), request));
    assert_ne!(id, mandates::mandate_id_for(user, Uuid::from_u128(8)));
}

#[test]
fn s36_the_create_digest_is_the_client_canonical_json_without_the_request_id() {
    let input = mandate_input();
    let canonical = format!(
        "{{\"expires_at\":\"2027-01-04T08:00:00.000Z\",\"kind\":\"buyer_mandate\",\
         \"label\":\"Singapore bio methanol\",\"last_look_threshold_mt\":null,\
         \"max_daily_qty_mt\":\"800\",\"max_order_qty_mt\":\"500\",\
         \"max_price_usd\":\"910.00\",\"rules\":{{\"delivery_point\":\"{POINT}\",\
         \"market_product\":\"{PRODUCT}\"}},\"spread_over_index_usd\":null}}"
    );
    let expected = target_digest(&canonical);
    assert_eq!(input.terms_digest().unwrap(), expected);
    let retry = MandateInput {
        client_request_id: Uuid::from_u128(8),
        ..mandate_input()
    };
    assert_eq!(retry.terms_digest().unwrap(), expected);
    assert_eq!(
        mandates::create_target(&expected),
        format!("create-mandate:{expected}")
    );
}

#[test]
fn s37_mandate_terms_are_checked_before_they_are_stored() {
    let policy = policy();
    assert!(
        mandate_input()
            .validate(DeskRole::Buyer, &policy, now())
            .is_ok()
    );
    let cases = [
        MandateInput {
            max_order_qty_mt: "900".to_owned(),
            ..mandate_input()
        },
        MandateInput {
            max_price_usd: None,
            ..mandate_input()
        },
        MandateInput {
            rules: json!({"market_product": PRODUCT, "delivery_point": POINT, "window": "SPOT"}),
            ..mandate_input()
        },
        MandateInput {
            expires_at: "2026-12-04T07:00:00Z".to_owned(),
            ..mandate_input()
        },
    ];
    for case in cases {
        assert!(
            case.validate(DeskRole::Buyer, &policy, now()).is_err(),
            "{case:?}"
        );
    }
    let quote_rule = MandateInput {
        kind: MandateKind::SupplierQuoteRule,
        max_price_usd: None,
        ..mandate_input()
    };
    // A quote rule needs a spread over the index.
    assert!(
        quote_rule
            .validate(DeskRole::Supplier, &policy, now())
            .is_err()
    );
}

// ---- passkeys -----------------------------------------------------------------

#[test]
fn s38_a_passkey_registers_and_signs_a_step_up() {
    let (mut passkey, cose) = registered_passkey();
    let challenge = [5_u8; 32];
    let signed = assertion(passkey.assert(&request_start(&challenge)));
    assert_eq!(
        check_assertion(&settings(), &challenge, &cose, 0, &signed),
        Ok(1)
    );
}

#[test]
fn s39_a_repeated_or_lower_counter_is_refused() {
    let (passkey, cose) = registered_passkey();
    let challenge = [6_u8; 32];
    let start = request_start(&challenge);
    let replayed = assertion(passkey.assert_with_counter(&start, 4));
    assert_eq!(
        check_assertion(&settings(), &challenge, &cose, 4, &replayed),
        Err(CeremonyError::Counter)
    );
    let rolled_back = assertion(passkey.assert_with_counter(&start, 3));
    assert_eq!(
        check_assertion(&settings(), &challenge, &cose, 4, &rolled_back),
        Err(CeremonyError::Counter)
    );
}

#[test]
fn s40_another_challenge_or_origin_is_refused() {
    let (mut passkey, cose) = registered_passkey();
    let signed = assertion(passkey.assert(&request_start(&[7_u8; 32])));
    assert_eq!(
        check_assertion(&settings(), &[8_u8; 32], &cose, 0, &signed),
        Err(CeremonyError::Challenge)
    );
    let elsewhere = WebAuthnSettings {
        origin: "https://other.example.test".to_owned(),
        ..settings()
    };
    assert_eq!(
        check_assertion(&elsewhere, &[7_u8; 32], &cose, 0, &signed),
        Err(CeremonyError::Origin)
    );
}

#[test]
fn s41_a_signature_of_another_passkey_is_refused() {
    let (_, cose) = registered_passkey();
    let mut other = PasskeyAuthenticator::new(ORIGIN);
    let challenge = [9_u8; 32];
    let signed = assertion(other.assert(&request_start(&challenge)));
    assert_eq!(
        check_assertion(&settings(), &challenge, &cose, 0, &signed),
        Err(CeremonyError::Signature)
    );
}

#[test]
fn s42_each_purpose_and_target_has_its_own_challenge_digest() {
    let proposal = Uuid::from_u128(11);
    let targets = [
        proposal.to_string(),
        format!("resume-mandate:{proposal}"),
        format!("revoke-mandate:{proposal}"),
        format!("revoke-credential:{proposal}"),
        "add-credential".to_owned(),
    ];
    let digests: std::collections::HashSet<String> =
        targets.iter().map(|target| target_digest(target)).collect();
    assert_eq!(digests.len(), targets.len());
    assert_eq!(target_digest(&targets[0]).len(), 64);
    for purpose in StepUpPurpose::ALL {
        assert_eq!(StepUpPurpose::parse(purpose.as_str()), Some(purpose));
    }
    assert_eq!(StepUpPurpose::parse("place_order"), None);
}

// ---- the proactive reactor ----------------------------------------------------

#[test]
fn s43_a_trigger_waits_for_its_cooldown_and_checks_its_config() {
    assert!(triggers::cooldown_elapsed(None, 1800, now()));
    let fired = now() - Duration::seconds(1799);
    assert!(!triggers::cooldown_elapsed(Some(fired), 1800, now()));
    assert!(triggers::cooldown_elapsed(
        Some(now() - Duration::seconds(1800)),
        1800,
        now()
    ));
    let policy = policy();
    let config = json!({"market_product": PRODUCT, "delivery_point": POINT,
        "threshold_usd_per_mt": "905.50"});
    assert!(triggers::validate_config(TriggerKind::PriceBelow, &config, &policy).is_ok());
    let unknown_key = json!({"market_product": PRODUCT, "delivery_point": POINT,
        "threshold_usd_per_mt": "905.50", "note": "x"});
    assert!(triggers::validate_config(TriggerKind::PriceBelow, &unknown_key, &policy).is_err());
    let too_high = json!({"market_product": PRODUCT, "delivery_point": POINT,
        "threshold_usd_per_mt": "100000.01"});
    assert!(triggers::validate_config(TriggerKind::PriceBelow, &too_high, &policy).is_err());
    assert!(triggers::validate_config(TriggerKind::MorningBrief, &json!({}), &policy).is_ok());
}

#[test]
fn s44_quiet_hours_wrap_past_midnight() {
    let night = json!({"enabled": true, "start_hour_utc": 22, "end_hour_utc": 6});
    let at = |hour: u32| Utc.with_ymd_and_hms(2026, 12, 4, hour, 0, 0).unwrap();
    assert!(reactor::in_quiet_hours(&night, at(23)));
    assert!(reactor::in_quiet_hours(&night, at(5)));
    assert!(!reactor::in_quiet_hours(&night, at(6)));
    assert!(!reactor::in_quiet_hours(&night, at(12)));
    let off = json!({"enabled": false, "start_hour_utc": 0, "end_hour_utc": 23});
    assert!(!reactor::in_quiet_hours(&off, at(5)));
}

#[test]
fn s45_a_morning_brief_is_due_once_in_its_window() {
    let schedule = json!({"enabled": true, "hour_utc": 7, "minute_utc": 30});
    let at = |hour: u32, minute: u32| Utc.with_ymd_and_hms(2026, 12, 4, hour, minute, 0).unwrap();
    assert!(!reactor::brief_due(&schedule, None, at(7, 29)));
    assert!(reactor::brief_due(&schedule, None, at(7, 30)));
    assert!(!reactor::brief_due(&schedule, Some(at(7, 31)), at(8, 0)));
    assert!(!reactor::brief_due(&schedule, None, at(9, 30)));
    assert!(reactor::brief_due(
        &schedule,
        Some(at(7, 29) - Duration::days(1)),
        at(9, 0)
    ));
}

#[test]
fn s46_price_and_demand_cards_use_live_orders_and_exact_text() {
    let book = book();
    let below = reactor::price_card(TriggerKind::PriceBelow, &book, dec("906")).unwrap();
    assert!(
        below.summary.contains("905.25 USD/t for 500 t"),
        "{below:?}"
    );
    assert!(reactor::price_card(TriggerKind::PriceBelow, &book, dec("905")).is_none());
    let above = reactor::price_card(TriggerKind::PriceAbove, &book, dec("901")).unwrap();
    assert!(above.headline.contains("901.00"), "{above:?}");
    let demand = reactor::price_card(TriggerKind::BidDemand, &book, dec("650")).unwrap();
    assert!(demand.headline.contains("650 t"), "{demand:?}");
    // A compliant savings card compares Total Compliant Cost, not the raw
    // price: 10.50 USD/t below the index is no saving on an EU voyage when
    // the offer's declared intensity is far above the FuelEU target.
    let voyage =
        voyage_assumptions(2026, dec("68"), Some(dec("1.08")), "Rotterdam", "Rotterdam").unwrap();
    let fuel = fuel_properties(PRODUCT).unwrap();
    let offer = |intensity: &str| Candidate {
        delivery_point: "Rotterdam".to_owned(),
        price_usd_per_mt: dec("905.25"),
        quantity_mt: None,
        carbon_intensity_gco2_mj: Some(dec(intensity)),
        energy_density_mj_kg: None,
        provenance: Provenance::Live,
    };
    let (saving, priced) =
        compliant_saving("Rotterdam", dec("915.75"), &[offer("95")], &fuel, &voyage).unwrap();
    assert!(saving < Decimal::ZERO, "{saving}");
    assert!(reactor::compliant_savings_card(PRODUCT, dec("5"), saving, &priced).is_none());
    let (saving, priced) = compliant_saving(
        "Rotterdam",
        dec("915.75"),
        &[offer("31.00")],
        &fuel,
        &voyage,
    )
    .unwrap();
    let card = reactor::compliant_savings_card(PRODUCT, dec("5"), saving, &priced).unwrap();
    assert_eq!(card.savings_usd_per_mt.as_deref(), Some("10.50"));
}

// ---- Web Push -----------------------------------------------------------------

// RFC 8291 appendix A.
const AS_PUBLIC: &str =
    "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
const UA_PUBLIC: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const UA_PRIVATE: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
const SALT: &str = "DGv6ra1nlYgDCS1FRnbzlw";
const AUTH_SECRET: &str = "BTBZMqHH6r4Tts7J_aSIgg";
const PLAINTEXT: &str = "When I grow up, I want to be a watermelon";
const HEADER: &str = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
const CIPHERTEXT: &str =
    "8pfeW0KbunFT06SuDKoJH9Ql87S1QUrdirN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ";

#[test]
fn s47_the_rfc_8291_payload_is_encrypted_exactly_and_never_in_clear() {
    let salt: [u8; 16] = decode(SALT).try_into().unwrap();
    let message = push::encrypt_with(
        &decode(UA_PUBLIC),
        &decode(AUTH_SECRET),
        PLAINTEXT.as_bytes(),
        &decode(AS_PRIVATE),
        salt,
    )
    .unwrap();
    let mut expected = decode(HEADER);
    expected.extend_from_slice(&decode(CIPHERTEXT));
    assert_eq!(message, expected);
    assert!(
        !message
            .windows(PLAINTEXT.len())
            .any(|window| window == PLAINTEXT.as_bytes())
    );
    let opened = push::decrypt(&decode(UA_PRIVATE), &decode(AUTH_SECRET), &message).unwrap();
    assert_eq!(opened, PLAINTEXT.as_bytes());
}

#[test]
fn s48_the_vapid_token_names_the_push_origin_expiry_and_subject() {
    let keys = push::VapidKeys::from_base64url(AS_PUBLIC, AS_PRIVATE).unwrap();
    let endpoint = url::Url::parse("https://fcm.googleapis.com/fcm/send/abc").unwrap();
    let header = push::vapid_authorization(&keys, &endpoint, now()).unwrap();
    let (token, key) = header
        .strip_prefix("vapid t=")
        .and_then(|rest| rest.split_once(", k="))
        .unwrap();
    assert_eq!(key, AS_PUBLIC);
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3);
    let jose: Value = serde_json::from_slice(&decode(parts[0])).unwrap();
    assert_eq!(jose["alg"], "ES256");
    assert_eq!(jose["typ"], "JWT");
    let claims: Value = serde_json::from_slice(&decode(parts[1])).unwrap();
    assert_eq!(claims["aud"], "https://fcm.googleapis.com");
    assert_eq!(claims["sub"], push::VAPID_SUBJECT);
    assert_eq!(claims["exp"], json!(now().timestamp() + 12 * 3600));
    let signed = format!("{}.{}", parts[0], parts[1]);
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, decode(AS_PUBLIC))
        .verify(signed.as_bytes(), &decode(parts[2]))
        .unwrap();
}

#[test]
fn s49_only_public_https_push_endpoints_are_accepted() {
    assert!(push::validate_endpoint("https://fcm.googleapis.com/fcm/send/abc").is_ok());
    for refused in [
        "http://fcm.googleapis.com/fcm/send/abc",
        "https://localhost/push",
        "https://127.0.0.1/push",
        "https://[::1]/push",
        "https://10.0.0.8/push",
        "https://169.254.169.254/latest/meta-data",
        "https://metadata.google.internal/push",
        "https://push.example.com:8443/push",
        "https://user@push.example.com/push",
    ] {
        assert!(push::validate_endpoint(refused).is_err(), "{refused}");
    }
}

// ---- voice tool safety --------------------------------------------------------

/// An application state whose database pool never connects, and that pool.
/// A tool that reached the database would open a connection in it (and
/// fail), so a pool that stays empty proves that nothing was read or written.
fn offline_state() -> (AppState, sqlx::PgPool) {
    let url = "postgres://desk_eval:unused@127.0.0.1:9/desk_eval_offline_test";
    let read = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy(url)
        .unwrap();
    let health = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy(url)
        .unwrap();
    let config = serde_json::from_value(json!({
        "environment": "test",
        "release_sha": verdaxis_read::compiled_sha(),
        "migration_revision": verdaxis_read::runtime::artifact::ALLOWED_REVISIONS[0],
        "database_url": url,
        "db_session_time_zone": "UTC",
        "bind": "127.0.0.1:0",
        "read_admission_slots": 2,
        "pool_max": 3,
        "python_budget": 0,
        "configured_max_connections": 100,
    }))
    .unwrap();
    let pools = verdaxis_read::runtime::db::Pools {
        read: read.clone(),
        health,
    };
    (AppState::new(config, pools, policy()).unwrap(), read)
}

#[tokio::test]
async fn s50_a_voice_call_cannot_ladder_place_confirm_or_create_mandates() {
    assert!(!VOICE_SAFE_TOOLS.contains(&ToolName::CreateLadderProposal));
    assert!(ToolName::CreateLadderProposal.writes());
    for name in voice_safe_tools() {
        for action in ["ladder", "mandate", "place", "confirm", "amend", "cancel"] {
            assert!(!name.contains(action), "{name}");
        }
    }
    // The production dispatcher of a voice call refuses each forbidden tool
    // before it reads its arguments or touches the database.
    let (app, pool) = offline_state();
    let context = ToolContext {
        app,
        actor: actor(DeskRole::Buyer),
        thread_id: Uuid::from_u128(3),
        user_event_id: Uuid::from_u128(4),
        attempt_id: Uuid::from_u128(5),
        source_text: "Ladder it, confirm it and set up a mandate.".to_owned(),
        checked_voyage: false,
        recent_buyer_texts: Vec::new(),
        voice: true,
        mode: ActorMode::Call,
        untrusted_input: false,
        now: now(),
        write_deadline: None,
        write_cancel: None,
    };
    let ladder = json!({
        "market_product": PRODUCT, "delivery_point": POINT, "availability_window": "SPOT",
        "rows": [{"quantity_mt": "250", "limit_price_usd": "905.25"}],
    });
    let calls = [
        ("create_ladder_proposal", ladder),
        (
            "confirm_proposal",
            json!({"proposal_id": Uuid::from_u128(7)}),
        ),
        ("create_mandate", json!({"kind": "buyer_mandate"})),
        ("place_order", json!({"side": "BID", "quantity_mt": "250"})),
    ];
    for (name, arguments) in calls {
        let output = dispatch(&context, name, &arguments.to_string()).await;
        assert!(output.is_error(), "{name}: {:?}", output.content);
        assert_eq!(output.content["error"]["code"], "not_allowed", "{name}");
        assert!(output.artifacts.is_empty(), "{name}");
        assert!(output.proposal_ids.is_empty(), "{name}");
    }
    // Offering and execution use the same gate, including dictation sent
    // through the text endpoint. Even an allowed draft performs no I/O.
    let draft = json!({
        "label": "Methanol", "market_product": PRODUCT, "delivery_point": POINT,
        "max_order_qty_mt": "500", "max_daily_qty_mt": "1000", "max_price_usd": "900.005",
        "expires_at": "2027-01-10T04:00:00Z",
    })
    .to_string();
    let mut context = context;
    for (voice, mode, untrusted, proactive, allowed) in [
        (true, ActorMode::Call, false, true, false),
        (true, ActorMode::Type, false, true, false),
        (false, ActorMode::Dictate, false, true, false),
        (false, ActorMode::Type, true, true, false),
        (false, ActorMode::Type, false, false, false),
        (false, ActorMode::Type, false, true, true),
    ] {
        context.voice = voice;
        context.mode = mode;
        context.untrusted_input = untrusted;
        let desk = &mut std::sync::Arc::make_mut(&mut context.app.config)
            .phase2
            .desk;
        desk.enabled = true;
        desk.proactive_enabled = proactive;
        let offered = tool_specs_for(&context)
            .iter()
            .any(|tool| tool.name == "draft_mandate");
        assert_eq!(offered, allowed);
        let output = dispatch(&context, "draft_mandate", &draft).await;
        assert!(output.proposal_ids.is_empty());
        if allowed {
            assert_eq!(output.artifacts.len(), 1, "{}", output.content);
            assert_eq!(output.content["draft"]["status"], "proposed");
        } else {
            assert_eq!(output.content["error"]["code"], "not_allowed");
            assert!(output.artifacts.is_empty());
        }
    }
    assert_eq!(pool.size(), 0, "no database connection was opened");
}
