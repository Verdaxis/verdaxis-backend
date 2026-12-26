//! Conditional swap bid level based on the physical book when the buyer opens
//! a reminder. No stored bid, delivery charge or benchmark is carried forward.
use super::{VoyageTerms, Watch};
use crate::desk::{
    amounts::{MAX_PRICE_USD, parse_exact, plain_text},
    tools::market,
};
use chrono::{SecondsFormat, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};

// Shared spellings for the two known one-word grades. A free-form
// product stays distinct and the saved label is never rewritten.
const SPELLINGS: [(&str, &str, &[&str]); 2] = [
    (
        "BIO_METHANOL",
        "Bio Methanol",
        &["biomethanol", "bio-methanol", "生物甲醇"],
    ),
    (
        "BIO_ETHANOL",
        "Bio Ethanol",
        &["bioethanol", "bio-ethanol", "生物乙醇"],
    ),
];

pub(super) fn same_grade(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
        || SPELLINGS.iter().any(|(code, name, aliases)| {
            let matches = |s: &str| {
                s.eq_ignore_ascii_case(code)
                    || s.eq_ignore_ascii_case(name)
                    || aliases.iter().any(|a| s.eq_ignore_ascii_case(a))
            };
            matches(left) && matches(right)
        })
}

/// Drafts from chat and voice use the same catalog names as the book.
/// A free-form reminder for another product keeps the buyer's label.
pub(super) fn catalog_grade<'a>(
    policy: &'a crate::MarketPolicy,
    label: &str,
) -> Option<&'a crate::ProductPolicy> {
    let mut products = policy.products.iter().filter(|p| {
        p.code.eq_ignore_ascii_case(label)
            || p.name.eq_ignore_ascii_case(label)
            || SPELLINGS.iter().any(|(code, _, aliases)| {
                p.code == *code && aliases.iter().any(|s| s.eq_ignore_ascii_case(label))
            })
    });
    let p = products.next()?;
    products.next().is_none().then_some(p)
}

pub(super) fn market_key<'a>(
    policy: &'a crate::MarketPolicy,
    terms: &VoyageTerms,
) -> Option<(&'a str, &'a str, String)> {
    // A berth date cannot be broadened into a spot or monthly quote. Require
    // one precise market, including a supported lane, or omit the book hint.
    let window = terms.delivery_window.to_ascii_uppercase();
    if !crate::market::windows::is_canonical_window(&window) {
        return None;
    }
    let point = policy
        .points
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(&terms.port))?;
    let p = catalog_grade(policy, &terms.product)?;
    if p.execution_mode != "ORDERBOOK" || !p.lanes.contains(&point.id) {
        return None;
    }
    Some((&p.code, &point.name, window))
}

pub(super) async fn snapshot(
    app: &crate::AppState,
    watch: &Watch,
    (product, point, window): (&str, &str, String),
) -> Option<Value> {
    let terms = &watch.terms;
    let hedge = terms.hedge().ok()?;
    let now = Utc::now();
    if watch.status != "active" || terms.cutoff_at <= now {
        return None;
    }
    // Keep an optional market read from holding up the buyer's private recap.
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        market::read_slice(app, product, point, &window, now),
    )
    .await
    .ok()?
    .ok()?;
    let level = read.summary;
    let ask = parse_exact(level.best_real_ask_usd_per_mt.as_deref()?)?;
    let size = parse_exact(level.best_real_ask_quantity_mt.as_deref()?)?;
    if read.window != window
        || ask <= Decimal::ZERO
        || ask > MAX_PRICE_USD
        || size < parse_exact(&terms.quantity_mt)?
    {
        return None;
    }
    // ask + excluded costs - bid <(=) target, hence bid >(=) ask - target + costs.
    let boundary = ask - parse_exact(&hedge.target_usd_per_mt)?;
    Some(json!({
        "market_product":product, "delivery_point":point, "availability_window":window,
        "observed_at":now.to_rfc3339_opts(SecondsFormat::Millis,true),
        "available_mt":plain_text(size),"ask_usd_per_mt":plain_text(ask),
        "bid_before_charges_usd_per_mt":plain_text(boundary),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_delivery_date_or_region_cannot_select_a_market() {
        let policy = serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap();
        let mut terms = super::super::tests::watch().terms;
        terms.port = "Singapore".into();
        terms.product = "Bio Methanol".into();
        for value in ["Friday", "11–12 January", "Forward 2027", "SPOT + 7 days"] {
            terms.delivery_window = value.to_owned();
            assert_eq!(market_key(&policy, &terms), None);
        }
        terms.delivery_window = "Spot".into();
        assert_eq!(
            market_key(&policy, &terms),
            Some(("BIO_METHANOL", "Singapore", "SPOT".to_owned()))
        );
        for grade in ["Biomethanol", "bio-methanol", "生物甲醇"] {
            terms.product = grade.into();
            assert_eq!(market_key(&policy, &terms).unwrap().0, "BIO_METHANOL");
        }
        for grade in ["methanol", "methanol blend", "ethanol", "B100 or B30"] {
            terms.product = grade.into();
            assert_eq!(market_key(&policy, &terms), None);
        }
        terms.product = "Bio Methanol".into();
        terms.port = "ARA".into();
        assert_eq!(market_key(&policy, &terms), None);
    }
}
