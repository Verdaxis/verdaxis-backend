//! Typed desk artifacts: the JSON contract of every card that the desk shows.
//!
//! Each artifact carries its numbers as exact decimal text (`"748.00"`), never
//! as JSON numbers, and each market number carries a provenance tag. The
//! orchestrator stores the artifacts of a turn in `desk_events.artifacts`.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Where a number comes from. `CALCULATED` numbers are computed in Rust from
/// tagged inputs; the model never computes a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Provenance {
    Live,
    Benchmark,
    Demo,
    Calculated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Side {
    Bid,
    Ask,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bid => "BID",
            Self::Ask => "ASK",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "BID" => Some(Self::Bid),
            "ASK" => Some(Self::Ask),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    Confirmed,
    Rejected,
    Expired,
    AutoExecuted,
}

impl ProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::AutoExecuted => "auto_executed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "pending" => Some(Self::Pending),
            "confirmed" => Some(Self::Confirmed),
            "rejected" => Some(Self::Rejected),
            "expired" => Some(Self::Expired),
            "auto_executed" => Some(Self::AutoExecuted),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferRow {
    pub delivery_point: String,
    pub price_usd_per_mt: String,
    pub quantity_mt: String,
    pub certification_scheme: Option<String>,
    pub provenance: Provenance,
    pub executable: bool,
    pub is_cheapest: bool,
}

/// The checked quote behind an insight. `offered_mt` is everything listed at
/// this price, which can be more than one order. The time of the message is
/// the time of the check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsightOffer {
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub price_usd_per_mt: String,
    pub offered_mt: String,
    /// The voyage's requirement. A buying plan has no single needed quantity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needed_mt: Option<String>,
}

/// Booking snapshot for the buyer. Never included in the model's review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsightBooking {
    pub watch_id: Uuid,
    pub revision: i32,
    pub vessel: String,
    pub cutoff_at: chrono::DateTime<chrono::Utc>,
}

/// A snapshot of annual asks that met the same criteria as a morning brief.
/// The first quote to age out ends the validity of the comparison as a whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnualScreen {
    pub as_of: chrono::DateTime<chrono::Utc>,
    pub max_age_minutes: i32,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostAssumptions {
    pub vessel_name: Option<String>,
    pub from_port: String,
    pub to_port: String,
    pub reporting_year: i32,
    pub ets_price_eur_per_tonne: String,
    pub eur_to_usd: String,
    pub fueleu_target_gco2_mj: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompliantOption {
    pub rank: u32,
    pub delivery_point: String,
    pub fuel_price_usd_per_mt: String,
    pub ets_cost_usd_per_mt: String,
    pub fueleu_delta_usd_per_mt: String,
    pub total_compliant_usd_per_mt: String,
    pub total_voyage_compliant_usd: String,
    pub provenance: Provenance,
    pub executable: bool,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_quantity_mt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covers_requested_quantity: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DemoStatus {
    RealOnly,
    Mixed,
    DemoOnly,
    Empty,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceLevelSummary {
    pub demo_status: DemoStatus,
    pub best_bid_usd_per_mt: Option<String>,
    pub best_ask_usd_per_mt: Option<String>,
    pub best_real_bid_usd_per_mt: Option<String>,
    pub best_real_ask_usd_per_mt: Option<String>,
    pub benchmark_usd_per_mt: Option<String>,
    pub bid_ask_spread_usd_per_mt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub real_bid_ask_spread_usd_per_mt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_real_bid_quantity_mt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_real_ask_quantity_mt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_real_bid_quantity_mt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_real_ask_quantity_mt: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeRow {
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub price_usd_per_mt: String,
    pub quantity_mt: String,
    pub value_usd: String,
    pub traded_at: String,
    pub is_yours: bool,
    /// Older digests and trades with unknown origin omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LadderRow {
    pub proposal_id: Uuid,
    pub availability_window: String,
    pub quantity_mt: String,
    pub limit_price_usd: String,
    pub value_usd: String,
    pub status: ProposalStatus,
    pub order_id: Option<Uuid>,
    pub error_message: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MandateKind {
    BuyerMandate,
    SupplierQuoteRule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MandateStatus {
    Proposed,
    Active,
    Paused,
    Revoked,
    Expired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutedVia {
    HumanConfirm,
    PasskeyConfirm,
    BuyerMandate,
    SupplierQuoteRule,
}

/// Immutable evidence for rechecking the same spot market. A trigger can
/// be edited or deleted after its card has reached the feed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceAlert {
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub side: Side,
    pub threshold_usd_per_mt: String,
    pub price_usd_per_mt: String,
    pub quantity_mt: String,
}

/// A point-in-time brief. A missing side is null, never a zero price.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MorningBriefMarket {
    pub market_product: String,
    pub delivery_point: String,
    pub ask_usd_per_mt: Option<String>,
    pub bid_usd_per_mt: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MorningBrief {
    pub pending_proposals: i64,
    pub active_mandates: i64,
    pub mandate_orders_today: i64,
    pub markets: Vec<MorningBriefMarket>,
}

/// A single, expiring calendar-window ask alongside the buyer's recorded
/// deliveries. It contains no seller or trade identifiers and grants no
/// authority to reserve volume. The historical period is [start, end).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnualAvailability {
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub remaining_mt: String,
    pub recorded_mt: String,
    pub delivery_months: u8,
    pub period_start: chrono::DateTime<chrono::Utc>,
    pub period_end: chrono::DateTime<chrono::Utc>,
    pub observed_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// A physical ask observed for a scenario. No swap data comes from this book.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HedgeBookSnapshot {
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub observed_at: String,
    pub available_mt: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetComparator {
    Lt,
    Lte,
}

/// One card. The JSON field `artifact_type` names the variant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "artifact_type", rename_all = "snake_case")]
pub enum DeskArtifact {
    OfferTable {
        artifact_id: Uuid,
        market_product: String,
        availability_window: String,
        searched_points: Vec<String>,
        region_alias_used: Option<String>,
        certified_only: bool,
        rows: Vec<OfferRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annual_screen: Option<AnnualScreen>,
    },
    CompliantCostRanking {
        artifact_id: Uuid,
        market_product: String,
        availability_window: String,
        quantity_mt: String,
        assumptions: CostAssumptions,
        options: Vec<CompliantOption>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recommendation: Option<Box<super::tools::advisor::plan::ProcurementPlan>>,
    },
    PhysicalOfferDraft {
        artifact_id: Uuid,
        terms: super::triggers::physical_offer::Terms,
    },
    PortComparison {
        artifact_id: Uuid,
        comparison: Box<super::tools::port_comparison::Evidence>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voyage_linked: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voyage: Option<super::tools::port_comparison::Voyage>,
    },
    HedgeCheck {
        artifact_id: Uuid,
        provenance: Provenance,
        quantity_mt: String,
        entry_usd_per_mt: String,
        exit_bid_usd_per_mt: String,
        physical_ask_usd_per_mt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        physical_book: Option<Box<HedgeBookSnapshot>>,
        delivery_usd_per_mt: String,
        other_costs_usd_per_mt: String,
        delivered_usd_per_mt: String,
        spread_usd_per_mt: String,
        swap_gain_usd_per_mt: String,
        effective_usd_per_mt: String,
        target_usd_per_mt: Option<String>,
        // Legacy hedge cards use an inclusive target.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_comparator: Option<TargetComparator>,
        target_met: Option<bool>,
    },
    SpreadSnapshot {
        artifact_id: Uuid,
        market_product: String,
        point_a: String,
        window_a: String,
        point_b: String,
        window_b: String,
        // Boxed: two inline summaries would make every artifact much larger.
        slice_a: Box<SliceLevelSummary>,
        slice_b: Box<SliceLevelSummary>,
        best_bid_diff_usd: Option<String>,
        best_ask_diff_usd: Option<String>,
        benchmark_diff_usd: Option<String>,
        missing_side: Option<String>,
    },
    TradeDigest {
        artifact_id: Uuid,
        period: String,
        period_start: String,
        period_end: String,
        trade_count: u32,
        total_quantity_mt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_value_usd: Option<String>,
        /// Covers the entire period, including trades beyond the displayed page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        includes_demo_trades: Option<bool>,
        trades: Vec<TradeRow>,
    },
    OrderProposal {
        artifact_id: Uuid,
        proposal_id: Uuid,
        side: Side,
        market_product: String,
        delivery_point: String,
        availability_window: String,
        quantity_mt: String,
        limit_price_usd: Option<String>,
        total_value_usd: Option<String>,
        expires_at: Option<String>,
        compliance_profile_label: Option<String>,
        status: ProposalStatus,
        order_id: Option<Uuid>,
        /// True only when real orders rest in the slice now (`REAL_ONLY` or
        /// `MIXED`): the card can claim live executable liquidity.
        executable_market: bool,
        /// True when the slice read succeeded and is not demo-only, so a
        /// confirmed order can rest in a real market, also in an empty book.
        accepts_orders: bool,
        source_text: String,
    },
    LadderProposal {
        artifact_id: Uuid,
        ladder_group_id: Uuid,
        side: Side,
        market_product: String,
        delivery_point: String,
        price_step_usd: String,
        draft_count: u32,
        total_quantity_mt: String,
        total_value_usd: String,
        compliance_profile_label: Option<String>,
        rows: Vec<LadderRow>,
    },
    Clarification {
        artifact_id: Uuid,
        question: String,
        options: Vec<String>,
    },
    MandateProposal {
        artifact_id: Uuid,
        mandate_id: Option<Uuid>,
        kind: MandateKind,
        label: String,
        /// A draft for activation always names one product and delivery point.
        /// Older cards without a market are display-only.
        #[serde(default)]
        rules: serde_json::Value,
        max_order_qty_mt: String,
        max_daily_qty_mt: String,
        max_price_usd: Option<String>,
        spread_over_index_usd: Option<String>,
        last_look_threshold_mt: Option<String>,
        expires_at: String,
        status: MandateStatus,
    },
    AlertChange {
        artifact_id: Uuid,
        before: serde_json::Value,
        after: serde_json::Value,
    },
    MandatePause {
        artifact_id: Uuid,
        mandate: serde_json::Value,
        resume_at: Option<String>,
    },
    VoyageAttention {
        artifact_id: Uuid,
        summary: serde_json::Value,
    },
    /// An inactive proposal. Only its owner can enable it from the saved turn.
    AlertDraft {
        artifact_id: Uuid,
        kind: super::triggers::TriggerKind,
        config: serde_json::Value,
        brief_schedule: Option<serde_json::Value>,
    },
    /// The buyer reviews these terms before confirming the match and saving.
    VoyageDraft {
        artifact_id: Uuid,
        terms: serde_json::Value,
    },
    /// The saved pair needs an explicit check. This is never evidence of a fill.
    VoyageCoverage {
        artifact_id: Uuid,
        watch_id: Uuid,
        revision: i32,
        coverage_hold_id: Uuid,
        vessel: String,
        port: String,
        quantity_mt: String,
        cutoff_at: chrono::DateTime<chrono::Utc>,
        timezone: String,
    },
    /// A buyer's report of the two outstanding quantities. A separate
    /// owner approval is required to change a saved requirement.
    VoyageBalance {
        artifact_id: Uuid,
        watch_id: Uuid,
        revision: i32,
        coverage_hold_id: Uuid,
        vessel: String,
        port: String,
        quantity_mt: String,
        cutoff_at: chrono::DateTime<chrono::Utc>,
        timezone: String,
        fuel_needed_mt: String,
        swap_open_mt: String,
    },
    /// A one-off calculation. No market feed or order is implied.
    VoyageQuote {
        artifact_id: Uuid,
        watch: serde_json::Value,
        quote: serde_json::Value,
        result: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_check: Option<serde_json::Value>,
    },
    /// Only the private monitor route can supply the current pair.
    SpreadMonitor {
        /// A request for an in-app calculation, with no observed prices.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_version: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_enabled: Option<bool>,
        /// Buyer-specified validity, measured from the original message.
        /// An approval can only use the time that is still left.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review_until: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reference: Option<serde_json::Value>,
        artifact_id: Uuid,
        watch_id: Uuid,
        revision: i32,
        kind: String,
        vessel: String,
        port: String,
        cutoff_at: String,
        timezone: String,
    },
    /// A private deadline, independent of price and execution alerts.
    BookingReminder {
        artifact_id: Uuid,
        watch_id: Uuid,
        revision: i32,
        cutoff_at: String,
        vessel: String,
        port: String,
        timezone: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heads_up_hours: Option<u16>,
    },
    ProcurementInsight {
        artifact_id: Uuid,
        topic: String,
        observation: String,
        question: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offer: Option<InsightOffer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        booking: Option<InsightBooking>,
    },
    ProactiveOpportunity {
        artifact_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        morning_brief: Option<Box<MorningBrief>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port_savings: Option<Box<super::triggers::port_savings::Notice>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        physical_offer_alert: Option<Box<super::triggers::physical_offer::Notice>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annual_availability: Option<Box<AnnualAvailability>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        price_alert: Option<Box<PriceAlert>>,
        trigger_kind: String,
        headline: String,
        summary: String,
        recommended_proposal_id: Option<Uuid>,
        savings_usd_per_mt: Option<String>,
        provenance: Provenance,
    },
    ExecutionReceipt {
        artifact_id: Uuid,
        order_id: Uuid,
        /// Source of an automatic feed receipt. Older receipts and human
        /// confirmations, including Last Look, have no such reference.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mandate_id: Option<Uuid>,
        side: Side,
        market_product: String,
        delivery_point: String,
        availability_window: String,
        quantity_mt: String,
        price_usd_per_mt: String,
        executed_via: ExecutedVia,
    },
}

impl DeskArtifact {
    /// The value of the JSON field `artifact_type`.
    pub fn artifact_type(&self) -> &'static str {
        match self {
            Self::OfferTable { .. } => "offer_table",
            Self::CompliantCostRanking { .. } => "compliant_cost_ranking",
            Self::PhysicalOfferDraft { .. } => "physical_offer_draft",
            Self::PortComparison { .. } => "port_comparison",
            Self::HedgeCheck { .. } => "hedge_check",
            Self::SpreadSnapshot { .. } => "spread_snapshot",
            Self::TradeDigest { .. } => "trade_digest",
            Self::OrderProposal { .. } => "order_proposal",
            Self::LadderProposal { .. } => "ladder_proposal",
            Self::Clarification { .. } => "clarification",
            Self::MandateProposal { .. } => "mandate_proposal",
            Self::AlertChange { .. } => "alert_change",
            Self::MandatePause { .. } => "mandate_pause",
            Self::VoyageAttention { .. } => "voyage_attention",
            Self::AlertDraft { .. } => "alert_draft",
            Self::VoyageDraft { .. } => "voyage_draft",
            Self::VoyageQuote { .. } => "voyage_quote",
            Self::VoyageCoverage { .. } => "voyage_coverage",
            Self::VoyageBalance { .. } => "voyage_balance",
            Self::SpreadMonitor { .. } => "spread_monitor",
            Self::BookingReminder { .. } => "booking_reminder",
            Self::ProcurementInsight { .. } => "procurement_insight",
            Self::ProactiveOpportunity { .. } => "proactive_opportunity",
            Self::ExecutionReceipt { .. } => "execution_receipt",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn artifacts_serialize_with_their_type_tag_and_exact_decimal_text() {
        let id = Uuid::nil();
        let artifact = DeskArtifact::OfferTable {
            artifact_id: id,
            market_product: "B100".to_owned(),
            availability_window: "SPOT".to_owned(),
            searched_points: vec!["Rotterdam".to_owned()],
            region_alias_used: Some("ARA".to_owned()),
            certified_only: false,
            annual_screen: None,
            rows: vec![OfferRow {
                delivery_point: "Rotterdam".to_owned(),
                price_usd_per_mt: "748.00".to_owned(),
                quantity_mt: "500".to_owned(),
                certification_scheme: None,
                provenance: Provenance::Live,
                executable: true,
                is_cheapest: true,
            }],
        };
        let value = serde_json::to_value(&artifact).unwrap();
        assert_eq!(value["artifact_type"], "offer_table");
        assert!(value.get("annual_screen").is_none());
        assert_eq!(value["rows"][0]["price_usd_per_mt"], "748.00");
        assert_eq!(value["rows"][0]["provenance"], "LIVE");
        assert_eq!(artifact.artifact_type(), "offer_table");
        let back: DeskArtifact = serde_json::from_value(value).unwrap();
        assert_eq!(back, artifact);
    }

    #[test]
    fn proposal_status_and_side_use_the_contract_spelling() {
        let receipt = DeskArtifact::ExecutionReceipt {
            artifact_id: Uuid::nil(),
            order_id: Uuid::nil(),
            mandate_id: None,
            side: Side::Ask,
            market_product: "B100".to_owned(),
            delivery_point: "Singapore".to_owned(),
            availability_window: "SPOT".to_owned(),
            quantity_mt: "250".to_owned(),
            price_usd_per_mt: "905.25".to_owned(),
            executed_via: ExecutedVia::HumanConfirm,
        };
        let value = serde_json::to_value(&receipt).unwrap();
        assert_eq!(value["side"], "ASK");
        assert_eq!(value["executed_via"], "human_confirm");
        assert!(value.get("mandate_id").is_none());
        assert_eq!(
            serde_json::from_value::<DeskArtifact>(value).unwrap(),
            receipt
        );
        assert_eq!(
            serde_json::to_value(ProposalStatus::AutoExecuted).unwrap(),
            json!("auto_executed")
        );
        assert_eq!(
            ProposalStatus::parse("expired"),
            Some(ProposalStatus::Expired)
        );
        assert_eq!(Side::parse("BID"), Some(Side::Bid));
        assert_eq!(Side::parse("bid"), None);
    }
}
