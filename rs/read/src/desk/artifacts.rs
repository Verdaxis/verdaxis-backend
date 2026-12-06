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
    },
    CompliantCostRanking {
        artifact_id: Uuid,
        market_product: String,
        availability_window: String,
        quantity_mt: String,
        assumptions: CostAssumptions,
        options: Vec<CompliantOption>,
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
        max_order_qty_mt: String,
        max_daily_qty_mt: String,
        max_price_usd: Option<String>,
        spread_over_index_usd: Option<String>,
        expires_at: String,
        status: MandateStatus,
    },
    ProactiveOpportunity {
        artifact_id: Uuid,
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
            Self::SpreadSnapshot { .. } => "spread_snapshot",
            Self::TradeDigest { .. } => "trade_digest",
            Self::OrderProposal { .. } => "order_proposal",
            Self::LadderProposal { .. } => "ladder_proposal",
            Self::Clarification { .. } => "clarification",
            Self::MandateProposal { .. } => "mandate_proposal",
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
