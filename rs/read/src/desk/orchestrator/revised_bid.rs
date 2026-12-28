//! A buyer can change only the swap exit bid of the last checked pair.
//! Read that bid from their own words, so the calculator can keep the
//! delivery and fees when the model repeats only part of the pair. The
//! model still answers the message.
use super::{DeskRole, TurnInput, TurnMode, amounts, spread_chat};
use regex::Regex;
use std::sync::LazyLock;

// "My bid" can be the price that the buyer offers for fuel. It never
// revises a swap bid.
static CHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^
    (?:(?P<own>my\s+bid)|(?:(?:my|the)\s+)?(?:swap\s+)?(?:exit\s+)?bid)(?:['’]s|\s+is)?\s+now\b\s*(?:at\s+)?
    |^(?:(?P<own_zh>我的买价)|(?:我的)?(?:掉期(?:平仓)?|平仓)?买价)\s*(?:现在是|改为|改成|变为|降到|涨到)\s*
",
    )
    .expect("revised bid")
});
static USD_RATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^
    (?:每公?吨\s*)?(?P<usd>\$|usd\s+)?\s*
    (?P<price>(?:[0-9]{1,3},[0-9]{3}|[0-9]{1,6})(?:\.[0-9]{1,6})?)
    \s*(?P<suffix>美元|usd)?\s*(?:/\s*(?:mt|公?吨|tonne)|per\s+(?:mt|tonne))?
    [.。]?$",
    )
    .expect("USD rate")
});

/// The new exit bid when the whole message revises only that bid.
/// `open_review` is true when the message follows a spread watch review,
/// whose own reply rules read a bid with "same costs".
pub(super) fn read(
    role: DeskRole,
    input: &TurnInput,
    vessel: &str,
    open_review: bool,
) -> Option<String> {
    if role != DeskRole::Buyer
        || input.mode != TurnMode::Type
        || input.is_untrusted()
        || input.clarification.is_some()
    {
        return None;
    }
    parse(&input.text, vessel, open_review)
}

fn parse(text: &str, vessel: &str, open_review: bool) -> Option<String> {
    let text = text.trim();
    let change = CHANGE.captures(text)?;
    if change.name("own").is_some() || change.name("own_zh").is_some() {
        return None;
    }
    if let Some(bid) = usd_rate(&text[change.get(0)?.end()..]) {
        return Some(bid);
    }
    let same_costs = matches!(
        spread_chat::price_reply(text),
        Some(spread_chat::PriceReply::SameCharges)
    );
    if open_review || !same_costs {
        return None;
    }
    spread_chat::comparison_bid(text, vessel).map(amounts::plain_text)
}

fn usd_rate(text: &str) -> Option<String> {
    let rate = USD_RATE.captures(text.trim())?;
    if rate.name("usd").is_none() && rate.name("suffix").is_none() {
        return None;
    }
    let price = rate["price"].replace(',', "");
    amounts::parse_bounded(&price, rust_decimal::Decimal::ZERO, amounts::MAX_PRICE_USD)?;
    Some(price)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_sole_bid_can_reuse_the_previous_delivery_and_fees() {
        for request in [
            "Swap bid is now $2,054/MT.",
            "My swap bid is now $2,054/MT. Same costs.",
            "掉期买价改成每吨 2054 美元，费用不变",
        ] {
            assert_eq!(
                parse(request, "Aurora", false).as_deref(),
                Some("2054"),
                "{request}"
            );
        }
        for request in [
            "Swap bid is now $2,054/MT for Vega, same costs.",
            "Swap bid is now 2054 NOK, same costs.",
            "Swap bid is now $78 per barrel. Same costs.",
            "Swap bid is now $78/bbl.",
            "Swap bid is now $2,054, free delivery.",
            "Swap bid is now $2,054/MT. Same costs. Am I inside?",
            "Swap bid is now $2,054/MT. Delivery $12. Fees $3.",
            "My bid is now $2,054.",
            "My bid is now too low. What's the best ask for B30 in Rotterdam?",
            "The bid is now too low.",
            "Bid's now €2,040",
            "Bid now $0",
            "Bid's now $100001",
            "我的买价改为2040美元",
        ] {
            assert_eq!(parse(request, "Aurora", false), None, "{request}");
        }
    }

    #[test]
    fn a_bid_with_costs_after_a_watch_review_belongs_to_that_review() {
        let same_costs = "Swap bid is now $2,054/MT. Same costs.";
        assert_eq!(parse(same_costs, "Aurora", true), None);
        assert_eq!(
            parse("Swap bid is now $2,054/MT.", "Aurora", true).as_deref(),
            Some("2054")
        );
    }
}
