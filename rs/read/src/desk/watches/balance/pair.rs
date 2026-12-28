//! A correction is about two current quantities, never a delta. Both labels
//! or an explicit "each" are required. Never subtract a fill, pair unrelated
//! numbers in a sentence, or read a price, a share or a lot as a quantity.
use crate::desk::amounts::{MAX_QUANTITY_MT, parse_exact, plain_text};
use regex::Regex;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::desk::watches) struct Pair {
    pub(super) fuel_needed_mt: String,
    pub(super) swap_open_mt: String,
}

const NUMBER: &str = r"(?P<n>(?:0|[1-9][0-9]{0,5}|[1-9][0-9]{0,2},[0-9]{3})(?:\.[0-9]{1,6})?)";
const UNIT: &str = r"(?:\s*(?:mt|metric ton(?:ne)?s?|tonnes?|公?吨))?";

fn patterns(parts: &[&str]) -> Vec<Regex> {
    parts
        .iter()
        .map(|template| {
            let quantity = format!("{NUMBER}{UNIT}");
            Regex::new(&format!("^(?:{})$", template.replace("<n>", &quantity))).unwrap()
        })
        .collect()
}

static BOTH: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    patterns(&[
        r"(?:still )?<n> (?:of each|each|of both)",
        r"(?:both|each)(?: are| is| at)?(?: still)? <n>(?: (?:each|left|open))?",
        r"(?:实货和掉期)?各(?:剩|有|还剩|还要|需要)? ?<n>",
        r"(?:两边|实货和掉期)?都(?:是|剩|有|还剩|还是)? ?<n>",
    ])
});
static FUEL: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    patterns(&[
        r"(?:i |we )?(?:still )?need <n>(?: (?:of )?fuel)?",
        r"<n> (?:needed|fuel(?: (?:needed|left))?)",
        r"(?:fuel|physical)(?: (?:needed|left))?[: ] ?<n>",
        r"实货 ?(?:还)?(?:需|需要|要|剩|剩下)? ?<n>",
    ])
});
static SWAP: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    patterns(&[
        r"(?:the )?swap(?: (?:still )?open)?[: ] ?<n>(?: (?:still )?open)?",
        r"<n> (?:of (?:the )?)?swap(?: (?:is )?(?:still )?open)?",
        r"<n> (?:still )?open on (?:the )?swap",
        r"掉期 ?(?:还)?(?:有|剩|剩下|未平仓)? ?<n>(?: ?未平仓)?",
    ])
});
// A grouping comma inside a number is deliberately not a separator.
static SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:, ?(?:and )?|，|、| and |和| / )").unwrap());

fn read(patterns: &[Regex], input: &str, limit: Decimal) -> Option<String> {
    let raw = patterns.iter().find_map(|re| re.captures(input))?;
    let n = parse_exact(&raw["n"].replace(',', ""))?;
    (n <= limit).then(|| plain_text(n))
}

fn normalized(input: &str) -> Option<String> {
    if input.len() > 300 || input.contains(['\n', '\r']) {
        return None;
    }
    let mut line = input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if line.ends_with(['.', '。']) {
        line.pop();
    }
    Some(line)
}

/// A short heading can name the vessel and product together. In a full
/// sentence the two are separate, so preserve that boundary when matching.
pub(super) struct Named {
    pub name: String,
    pub product: Option<String>,
    pub body: String,
}

impl Named {
    pub(super) fn parse(text: &str) -> Option<Self> {
        static REPORTS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
            patterns(&[
                r"(?:for )?(?P<v>[^:：,，]+?)(?:, ?| )(?:i|we) (?:still )?need (?P<f><n>) (?:of )?(?P<p>[^:：,，]+?)(?:,? and |, )(?:(?:i|we) )?have (?P<s>.+)",
                r"(?:(?:我|我们)?(?:给|为) ?)?(?P<v>[^:：,，]+?) ?[，,]? ?(?:我|我们)?还(?:需要|需|要) ?(?P<f>[0-9][0-9,.]* ?公?吨) ?的? ?(?P<p>[^:：,，]+?) ?[，,] ?(?P<s>掉期.+)",
            ])
        });
        if text.len() > 300 || text.contains(['\n', '\r']) {
            return None;
        }
        let line = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let report = if let Some(c) = REPORTS.iter().find_map(|p| p.captures(&line)) {
            Self {
                name: c["v"].trim().into(),
                product: Some(c["p"].trim().into()),
                body: format!("{} needed, {}", &c["f"], &c["s"]),
            }
        } else {
            let (label, reply) = line.split_once([':', '：', ',', '，'])?;
            if !label.trim().contains([' ', '的']) {
                return None;
            }
            Self {
                name: label.trim().into(),
                product: None,
                body: reply.trim().into(),
            }
        };
        // Validate units, number formats and both legs before any owner
        // lookup. The actual saved maximum is checked after disambiguation.
        Pair::parse(&report.body, &plain_text(MAX_QUANTITY_MT))?;
        Some(report)
    }
}

pub(super) fn named_report(text: &str) -> bool {
    Named::parse(text).is_some()
}

/// Only a message that is an amount report as a whole can skip the model. A
/// tonnage inside another request, such as a search, is not a report.
pub(super) fn understood(text: &str) -> bool {
    named_report(text)
        || one_amount(text)
        || Pair::parse(text, &plain_text(MAX_QUANTITY_MT)).is_some()
}

/// Keep the named context for a lone amount, never for a possible change
/// of vessel or terms. Even a valid single leg cannot supply the other.
pub(super) fn one_amount(input: &str) -> bool {
    static SINGLE: LazyLock<Vec<Regex>> = LazyLock::new(|| patterns(&["<n>"]));
    let Some(text) = normalized(input) else {
        return false;
    };
    [&SINGLE, &FUEL, &SWAP]
        .iter()
        .any(|patterns| read(patterns, &text, MAX_QUANTITY_MT).is_some())
}

impl Pair {
    pub(super) fn parse(input: &str, maximum: &str) -> Option<Self> {
        let limit = parse_exact(maximum).filter(|n| *n > Decimal::ZERO && *n <= MAX_QUANTITY_MT)?;
        let line = normalized(input)?;
        let text = line.as_str();
        if let Some(amount) = read(&BOTH, text, limit) {
            return Some(Self {
                fuel_needed_mt: amount.clone(),
                swap_open_mt: amount,
            });
        }
        for separator in SEPARATOR.find_iter(text) {
            let left = text[..separator.start()].trim();
            let right = text[separator.end()..].trim();
            for (fuel, swap) in [(left, right), (right, left)] {
                if let (Some(fuel_needed_mt), Some(swap_open_mt)) =
                    (read(&FUEL, fuel, limit), read(&SWAP, swap, limit))
                {
                    return Some(Self {
                        fuel_needed_mt,
                        swap_open_mt,
                    });
                }
            }
        }
        None
    }

    /// These are amounts the buyer just supplied. The sign identifies
    /// which side is larger, without estimating a fill or a new price.
    pub(super) fn gap(&self) -> Option<(bool, String)> {
        let fuel = parse_exact(&self.fuel_needed_mt)?;
        let swap = parse_exact(&self.swap_open_mt)?;
        let difference = swap.checked_sub(fuel)?;
        Some((difference > Decimal::ZERO, plain_text(difference.abs())))
    }

    pub(super) fn equal(&self) -> bool {
        self.fuel_needed_mt == self.swap_open_mt
    }

    pub(super) fn zero(&self) -> bool {
        self.equal() && self.fuel_needed_mt == "0"
    }

    pub(super) fn original(&self, saved: &str) -> bool {
        self.equal() && parse_exact(&self.fuel_needed_mt) == parse_exact(saved)
    }
}

/// Only clarify an apparent response to our request for amounts. Unrelated
/// questions, such as "What time is booking?" retain the normal chat path.
pub(super) fn partial(text: &str) -> bool {
    static PARTIAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:^\s*\d|\b(?:mt|swap|each|both|fuel|need|needed|tonnes?)\b|实货|掉期|吨|各剩)",
        )
        .unwrap()
    });
    // A rate has units too. In “$2,060/MT” the MT is a denominator,
    // not a quantity report. After the buyer approves a new match, route
    // the next price check to that match instead of the old review.
    static PRICE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)[$€£¥￥]|\b(?:usd|eur|cny|rmb|price|prices|pricing|quote|quotes|ask|bid|spread|delivery|barging|fees?|costs?|per\s+(?:mt|tonne))\b|/\s*(?:mt\b|tonne\b|公?吨)|美元|元/|每公?吨|报价|买价|卖价|价差|费用|配送费|驳船费|交付费").unwrap()
    });
    text.len() <= 300
        && text.bytes().any(|b| b.is_ascii_digit())
        && PARTIAL.is_match(text)
        && !PRICE.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_two_exact_current_amounts_or_explicit_each_are_balances() {
        for text in [
            "300 MT of each",
            "still 300 of both",
            "Both are still 300 MT",
            "300 mt each.",
            "Both 300.000 MT",
            "各剩 300 公吨",
            "实货和掉期都是300吨。",
        ] {
            let pair = Pair::parse(text, "500").unwrap_or_else(|| panic!("{text}"));
            assert!(pair.equal() && pair.fuel_needed_mt == "300", "{text}");
        }
        for text in [
            "300 needed, 500 swap",
            "300 MT fuel, 500 MT swap open",
            "500 MT of the swap still open and I still need 300 MT",
            "实货还要 300 吨，掉期还有 500 吨",
            "掉期还剩500吨未平仓，实货需要300吨。",
        ] {
            let pair = Pair::parse(text, "500").unwrap_or_else(|| panic!("{text}"));
            assert_eq!(
                (pair.fuel_needed_mt.as_str(), pair.swap_open_mt.as_str()),
                ("300", "500"),
                "{text}"
            );
        }
    }

    #[test]
    fn keep_precision_and_zero_legs_without_rounding_or_extrapolation() {
        let pair = Pair::parse("1,250.123456 needed, 0 swap", "2000").unwrap();
        assert_eq!(pair.fuel_needed_mt, "1250.123456");
        assert_eq!(pair.swap_open_mt, "0");
        assert!(!pair.zero());
        assert!(Pair::parse("0 MT of each", "500").unwrap().zero());
        assert!(
            Pair::parse("500 mt each", "500.000")
                .unwrap()
                .original("500.00")
        );
        assert!(Pair::parse("100,000 needed, 0.000001 swap", "100000").is_some());
    }

    #[test]
    fn never_disambiguate_prices_deltas_hypotheticals_or_mixed_terms_as_a_review() {
        for text in [
            "300",
            "300 MT",
            "300 MT, 500 MT",
            "300/500",
            "300 needed",
            "300 needed, 300 needed",
            "300 MT on each ship",
            "300 MT each?",
            "300 metric tonnes each at $950/MT",
            "300 MT each except the fuel",
            "I did not need 300 MT, 500 swap",
            "what if 300 MT of each",
            "300 barrels each",
            "$300 each",
            "300 MT of each for Vega",
            "300 fuel, 400 swap, 500 lifted",
            "300 needed,500 swap pending",
            "I closed 300 MT of each",
            "300 MT filled, 500 swap",
            "40% each",
            "3e2 needed, 500 swap",
            "-1 each",
            "500.000001 each",
            "500.0000000 each",
            "0.0000001 each",
            "300\nMT each",
            "实货还要 300 吨，掉期还有 501 吨",
            "如果各剩 300 吨呢？",
            "实货 300 吨，掉期 500 美元",
        ] {
            assert!(Pair::parse(text, "500").is_none(), "{text}");
        }
        for text in [
            "300 MT",
            "300 of each",
            "Aurora Bio Methanol: still 500 of both",
        ] {
            assert!(understood(text), "{text}");
        }
        for text in [
            "Find me 300 MT of Bio Methanol in Rotterdam",
            "What happens to the 300 MT if the swap closes?",
        ] {
            assert!(!understood(text), "{text}");
        }
        assert!(partial("300 MT"));
        assert!(partial("300 needed"));
        assert!(!partial("Is booking at 14:00 tomorrow?"));
    }

    #[test]
    fn a_price_after_review_does_not_reopen_the_quantity_question() {
        for text in [
            "Check Aurora for me at 2060 physical, 20 delivery, 2052 exit bid, zero other costs in USD/MT.",
            "Recheck Aurora. Physical $2060/MT plus $20 delivery, exit bid $2052/MT. No other costs.",
            "2052 swap bid, physical 2060 plus 20 barging",
            "Swap bid 2052 per tonne",
            "再算一下 Aurora，实货每公吨 2060 美元，运费 20，掉期买价 2052。",
            "实货 2060 美元/吨，掉期平仓买价 2052",
        ] {
            assert!(!partial(text), "{text}");
        }
        for text in [
            "300 MT",
            "300 needed, 500 swap",
            "各剩 300 公吨",
            "300 tonnes of each",
        ] {
            assert!(partial(text), "{text}");
        }
        assert!(named_report("Aurora Bio Methanol: still 500 of both"));
        assert!(!named_report("Book 500 MT for Aurora at 14:00 UTC."));
        assert!(!named_report("Swap exit bid: $950/MT"));
        assert!(one_amount("300 MT."));
        assert!(one_amount("实货还要 300 吨"));
        assert!(!one_amount("300 MT for Vega"));
        assert!(!one_amount("300 MT if the swap closes"));
    }
}
