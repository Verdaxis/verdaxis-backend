//! Desk v2: a role-scoped trading desk for buyers and suppliers.
//!
//! The desk is greenfield code with no dependency on `crate::agent`. Its parts:
//!
//! * [`artifacts`]: the typed cards that carry every number and its provenance;
//! * [`amounts`]: exact decimal parsing and text for every desk number;
//! * [`tools`]: deterministic market, account, advisor and proposal tools;
//! * [`llm`] and [`orchestrator`]: the native tool-calling turn loop;
//! * [`policy`] and [`confirm`]: the human execution gate and order placement;
//! * [`profile`]: desk profiles, supply compliance profiles, memory and controls;
//! * [`audit`]: the append-only evidence chain;
//! * [`routes`]: the `/api/desk/*` and `/api/auth/admin/desk/*` routers;
//! * [`voice`]: the server-side live voice gateway;
//! * [`webauthn`]: passkey registration and the step-up of confirmations and
//!   mandate changes;
//! * [`mandates`]: buyer mandates and supplier quote rules;
//! * [`triggers`]: the user's proactive triggers;
//! * [`feed`]: the proactive feed, its live stream and the per-user feed hub;
//! * [`proactive`]: the proactive reactor and Web Push.
//!
//! The model has no order-placement tool. An order enters
//! `crate::market_create` only from [`confirm`], after the user's click, or
//! from the mandate engine in [`policy`], inside an active mandate that the
//! user signed.
mod alert_price;
pub mod amounts;
pub mod artifacts;
pub mod audit;
pub mod confirm;
pub mod feed;
mod fuel_names;
pub mod llm;
pub mod mandates;
pub mod orchestrator;
pub mod policy;
pub mod proactive;
pub mod profile;
pub mod routes;
pub mod tools;
pub mod triggers;
pub mod voice;
mod watches;
pub mod webauthn;

use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

use crate::{ApiError, ApiErrorKind, auth::CurrentActor};

/// The trading role of a desk user. Administrators have no desk role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeskRole {
    Buyer,
    Supplier,
}

impl DeskRole {
    pub fn from_user_role(role: Option<&str>) -> Option<Self> {
        match role {
            Some("BUYER") => Some(Self::Buyer),
            Some("SUPPLIER") => Some(Self::Supplier),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Buyer => "BUYER",
            Self::Supplier => "SUPPLIER",
        }
    }

    /// The order side that this role may propose: buyers bid, suppliers ask.
    pub fn proposal_side(self) -> artifacts::Side {
        match self {
            Self::Buyer => artifacts::Side::Bid,
            Self::Supplier => artifacts::Side::Ask,
        }
    }
}

/// A signed-in desk user with an organization and a trading role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeskActor {
    pub user_id: Uuid,
    pub organization_id: Uuid,
    pub role: DeskRole,
}

impl DeskActor {
    /// The desk actor of `actor`, or the refusal for a user without a trading
    /// role or without an organization.
    pub fn from_current(actor: &CurrentActor) -> Result<Self, ApiError> {
        let role = DeskRole::from_user_role(actor.role.as_deref()).ok_or_else(|| {
            refusal(
                StatusCode::FORBIDDEN,
                "TRADER_REQUIRED",
                "Buyer or supplier access is required.",
            )
        })?;
        let organization_id = actor.organization_id.ok_or_else(|| {
            refusal(
                StatusCode::FORBIDDEN,
                "ORGANIZATION_REQUIRED",
                "An organization is required to use the desk.",
            )
        })?;
        Ok(Self {
            user_id: actor.id,
            organization_id,
            role,
        })
    }
}

/// An expected refusal with a stable code and a short message.
/// Take a transaction advisory lock of one user in one organization in the
/// key space `$1` (an `i32`); bind the user id as `$2` and the organization
/// id as `$3`. The SQL text is its own: sqlx caches a prepared statement by
/// its text, and another statement that binds a different type for `$2`
/// must not share it.
pub(crate) const USER_ORGANIZATION_LOCK: &str =
    "SELECT pg_advisory_xact_lock($1, hashtext($2::uuid::text || ':' || $3::uuid::text))";

pub fn refusal(status: StatusCode, code: &str, message: &str) -> ApiError {
    ApiError {
        kind: ApiErrorKind::Expected,
        status,
        detail: json!({"code": code, "message": message}),
        retry_after: None,
    }
}

/// Every trade, mandate and price alert must name a supported product and delivery point together.
fn check_market<'a>(
    policy: &'a crate::MarketPolicy,
    product: &str,
    point: &str,
) -> Result<&'a crate::ProductPolicy, ApiError> {
    let product = policy
        .products
        .iter()
        .find(|item| item.code == product)
        .ok_or_else(|| invalid_request("Choose a product from the market catalog."))?;
    let point = policy
        .points
        .iter()
        .find(|item| item.name == point)
        .ok_or_else(|| invalid_request("Choose a delivery point from the market catalog."))?;
    if !product.lanes.contains(&point.id) {
        return Err(invalid_request(
            "The product is not traded at that delivery point.",
        ));
    }
    Ok(product)
}

/// Desk order bodies carry scalar terms only. A market that requires
/// additional product terms is still available for price alerts and reads.
fn check_order_market(
    policy: &crate::MarketPolicy,
    product: &str,
    point: &str,
) -> Result<(), ApiError> {
    let product = check_market(policy, product, point)?;
    if product.qualification_profile != "scalar" {
        return Err(invalid_request(
            "This product requires extra terms. Use the full order form.",
        ));
    }
    Ok(())
}

/// The refusal of a request body or query that the desk does not accept.
pub fn invalid_request(message: &str) -> ApiError {
    refusal(
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_DESK_REQUEST",
        message,
    )
}

pub fn not_found(code: &str, message: &str) -> ApiError {
    refusal(StatusCode::NOT_FOUND, code, message)
}

pub fn conflict(code: &str, message: &str) -> ApiError {
    refusal(StatusCode::CONFLICT, code, message)
}

/// The evidence chain could not record an event, so the change is not kept.
pub fn audit_unavailable() -> ApiError {
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "DESK_AUDIT_UNAVAILABLE",
        "The desk evidence could not be saved.",
    )
}

/// True when `text` has 1 to `max_chars` characters after trimming and no
/// control character.
pub fn is_bounded_text(text: &str, max_chars: usize) -> bool {
    let trimmed = text.trim();
    let length = trimmed.chars().count();
    (1..=max_chars).contains(&length) && !text.chars().any(char::is_control)
}

/// Test helpers. Product identities stay out of the sources: a test finds a
/// product code in the release catalog by its fuel type and grade.
#[cfg(test)]
pub(crate) mod test_support {
    pub(crate) fn product_code(fuel_type: &str, fuel_grade: &str) -> String {
        let policy: crate::MarketPolicy =
            serde_json::from_str(include_str!("../../../../deploy/rust/market-policy.json"))
                .expect("release market policy");
        policy
            .products
            .iter()
            .find(|product| product.fuel_type == fuel_type && product.fuel_grade == fuel_grade)
            .map(|product| product.code.clone())
            .expect("a catalog product of this fuel type and grade")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_trading_roles_with_an_organization_are_desk_actors() {
        let supplier = CurrentActor {
            id: Uuid::nil(),
            organization_id: Some(Uuid::nil()),
            role: Some("SUPPLIER".to_owned()),
            email_verified: true,
        };
        let desk = DeskActor::from_current(&supplier).unwrap();
        assert_eq!(desk.role, DeskRole::Supplier);
        assert_eq!(desk.role.proposal_side(), artifacts::Side::Ask);
        let administrator = CurrentActor {
            role: Some("ADMIN".to_owned()),
            ..supplier.clone()
        };
        let refused = DeskActor::from_current(&administrator).unwrap_err();
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.detail["code"], "TRADER_REQUIRED");
        let buyer_without_organization = CurrentActor {
            id: Uuid::nil(),
            organization_id: None,
            role: Some("BUYER".to_owned()),
            email_verified: true,
        };
        let refused = DeskActor::from_current(&buyer_without_organization).unwrap_err();
        assert_eq!(refused.detail["code"], "ORGANIZATION_REQUIRED");
    }

    #[test]
    fn bounded_text_trims_and_refuses_control_characters() {
        assert!(is_bounded_text(" label ", 5));
        assert!(!is_bounded_text("   ", 5));
        assert!(!is_bounded_text("toolong", 5));
        assert!(!is_bounded_text("a\u{0}", 5));
    }
}
