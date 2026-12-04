//! The execution policy gate and the immutable terms of a proposal.
//!
//! In this release an order enters the order command only through a human
//! confirmation ([`ExecutionPath::HumanConfirm`]). Mandates and supplier
//! quote rules are stored by a later release; the gate refuses them now.
//!
//! The terms digest binds every economic term of a proposal: owner, side,
//! market, quantity, price, expiry, ladder position and the compliance
//! snapshot of an ASK. The confirm recomputes it from the locked row, so a
//! changed row is refused before any order exists.
use chrono::{DateTime, SecondsFormat, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{DeskActor, DeskRole, amounts, artifacts::Side};
use crate::ApiError;

/// How an order may enter the order command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionPath {
    /// The user clicked Confirm on this proposal.
    HumanConfirm,
    /// A mandate or quote rule; not available in this release.
    Mandate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposalKind {
    SingleOrder,
    OrderLadder,
}

impl ProposalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SingleOrder => "single_order",
            Self::OrderLadder => "order_ladder",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "single_order" => Some(Self::SingleOrder),
            "order_ladder" => Some(Self::OrderLadder),
            _ => None,
        }
    }
}

/// Every economic term of one proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalTerms {
    pub kind: ProposalKind,
    pub user_id: Uuid,
    pub organization_id: Uuid,
    pub side: Side,
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub quantity_mt: Decimal,
    pub limit_price_usd: Decimal,
    /// Whole seconds, so the stored value and the digest input agree.
    pub expires_at: Option<DateTime<Utc>>,
    pub ladder_group_id: Option<Uuid>,
    pub ladder_row_index: Option<i32>,
    /// The supply profile terms that an ASK copies; `None` for a BID.
    pub compliance_snapshot: Option<Value>,
}

impl ProposalTerms {
    /// The canonical terms: exact decimal text, UTC time text, sorted keys.
    pub fn canonical(&self) -> Value {
        json!({
            "kind": self.kind.as_str(),
            "user_id": self.user_id,
            "organization_id": self.organization_id,
            "side": self.side.as_str(),
            "market_product": self.market_product,
            "delivery_point": self.delivery_point,
            "availability_window": self.availability_window,
            "quantity_mt": amounts::plain_text(self.quantity_mt),
            "limit_price_usd": amounts::plain_text(self.limit_price_usd),
            "expires_at": self
                .expires_at
                .map(|time| time.to_rfc3339_opts(SecondsFormat::Secs, true)),
            "ladder_group_id": self.ladder_group_id,
            "ladder_row_index": self.ladder_row_index,
            "compliance_snapshot": self.compliance_snapshot,
        })
    }

    /// The lowercase hex SHA-256 digest of the canonical terms.
    pub fn digest(&self) -> Result<String, ApiError> {
        crate::market::terms::digest_terms(&self.canonical()).map_err(|_| ApiError::internal())
    }

    /// `quantity x price`, the value of the proposal in USD.
    pub fn total_value(&self) -> Option<Decimal> {
        amounts::product(self.quantity_mt, self.limit_price_usd)
    }
}

/// Why the gate refuses an execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateRefusal {
    /// The proposal belongs to another user or organization.
    NotOwner,
    /// A buyer may only bid and a supplier may only ask.
    WrongSide,
    /// An ASK needs the compliance snapshot of a supply profile.
    MissingComplianceSnapshot,
    /// Only a human confirmation can execute in this release.
    PathUnavailable,
}

impl GateRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotOwner => "PROPOSAL_NOT_FOUND",
            Self::WrongSide => "PROPOSAL_SIDE_NOT_ALLOWED",
            Self::MissingComplianceSnapshot => "PROPOSAL_COMPLIANCE_REQUIRED",
            Self::PathUnavailable => "EXECUTION_PATH_UNAVAILABLE",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::NotOwner => "The proposal was not found.",
            Self::WrongSide => "Buyers can only bid and suppliers can only offer.",
            Self::MissingComplianceSnapshot => "An offer needs a supply compliance profile.",
            Self::PathUnavailable => "Only a confirmation by the user can place this order.",
        }
    }
}

/// The unified execution gate: may `actor` execute `terms` by `path`?
pub fn check_execution(
    actor: &DeskActor,
    terms: &ProposalTerms,
    path: ExecutionPath,
) -> Result<(), GateRefusal> {
    if path != ExecutionPath::HumanConfirm {
        return Err(GateRefusal::PathUnavailable);
    }
    if terms.user_id != actor.user_id || terms.organization_id != actor.organization_id {
        return Err(GateRefusal::NotOwner);
    }
    check_side(actor.role, terms.side)?;
    if terms.side == Side::Ask && terms.compliance_snapshot.is_none() {
        return Err(GateRefusal::MissingComplianceSnapshot);
    }
    Ok(())
}

/// Buyers bid and suppliers ask.
pub fn check_side(role: DeskRole, side: Side) -> Result<(), GateRefusal> {
    if role.proposal_side() != side {
        return Err(GateRefusal::WrongSide);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor(role: DeskRole) -> DeskActor {
        DeskActor {
            user_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
            role,
        }
    }

    fn terms(side: Side) -> ProposalTerms {
        ProposalTerms {
            kind: ProposalKind::SingleOrder,
            user_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
            side,
            market_product: "BIO_METHANOL".to_owned(),
            delivery_point: "Singapore".to_owned(),
            availability_window: "SPOT".to_owned(),
            quantity_mt: Decimal::new(2505, 1),
            limit_price_usd: Decimal::new(90525, 2),
            expires_at: None,
            ladder_group_id: None,
            ladder_row_index: None,
            compliance_snapshot: None,
        }
    }

    #[test]
    fn digest_is_stable_and_binds_every_term() {
        let base = terms(Side::Bid);
        let digest = base.digest().unwrap();
        assert_eq!(digest.len(), 64);
        let same_value = ProposalTerms {
            quantity_mt: Decimal::new(25050, 2),
            ..base.clone()
        };
        assert_eq!(same_value.digest().unwrap(), digest);
        let other_price = ProposalTerms {
            limit_price_usd: Decimal::new(90526, 2),
            ..base.clone()
        };
        assert_ne!(other_price.digest().unwrap(), digest);
        let with_snapshot = ProposalTerms {
            compliance_snapshot: Some(json!({"feedstock": "Biogas"})),
            ..base.clone()
        };
        assert_ne!(with_snapshot.digest().unwrap(), digest);
        assert_eq!(base.total_value(), Some(Decimal::new(226_765_125, 3)));
    }

    #[test]
    fn the_gate_allows_only_the_owner_on_the_side_of_the_role() {
        let buyer = actor(DeskRole::Buyer);
        let supplier = actor(DeskRole::Supplier);
        let bid = terms(Side::Bid);
        assert_eq!(
            check_execution(&buyer, &bid, ExecutionPath::HumanConfirm),
            Ok(())
        );
        assert_eq!(
            check_execution(&supplier, &bid, ExecutionPath::HumanConfirm),
            Err(GateRefusal::WrongSide)
        );
        assert_eq!(
            check_execution(&buyer, &bid, ExecutionPath::Mandate),
            Err(GateRefusal::PathUnavailable)
        );
        let ask = terms(Side::Ask);
        assert_eq!(
            check_execution(&supplier, &ask, ExecutionPath::HumanConfirm),
            Err(GateRefusal::MissingComplianceSnapshot)
        );
        let other_user = DeskActor {
            user_id: Uuid::from_u128(9),
            ..buyer
        };
        assert_eq!(
            check_execution(&other_user, &bid, ExecutionPath::HumanConfirm),
            Err(GateRefusal::NotOwner)
        );
    }
}
