//! Exact decimal parsing and text for desk numbers. No desk number passes
//! through a binary floating-point value.
use regex::Regex;
use rust_decimal::{Decimal, RoundingStrategy};
use std::sync::LazyLock;

/// The largest quantity of one proposal, in metric tonnes (the schema bound).
pub const MAX_QUANTITY_MT: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);
/// The largest limit price of one proposal, in USD per metric tonne.
pub const MAX_PRICE_USD: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);
/// Money and price text has two decimal places.
const MONEY_SCALE: u32 = 2;

/// Exact decimal text such as `"748.5"`. Exponents, spaces inside the number
/// and values that `Decimal` cannot hold exactly are refused.
pub fn parse_exact(text: &str) -> Option<Decimal> {
    let trimmed = text.trim();
    let plain = !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|character| character.is_ascii_digit() || matches!(character, '.' | '-'));
    if !plain {
        return None;
    }
    Decimal::from_str_exact(trimmed).ok()
}

/// Exact decimal text above `minimum_exclusive` and at most `maximum`.
pub fn parse_bounded(text: &str, minimum_exclusive: Decimal, maximum: Decimal) -> Option<Decimal> {
    parse_exact(text).filter(|value| *value > minimum_exclusive && *value <= maximum)
}

/// Complete numeric mentions in lowercased buyer text. A product code,
/// partial decimal, time or percentage is not an independent price.
pub(super) fn quoted_numbers(text: &str) -> impl Iterator<Item = Decimal> + '_ {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"[0-9]+:[0-9]+(?::[0-9]+)?|",
            r"(?:(?:[0-9]{1,3}(?:,[0-9]{3})+|[0-9]+)(?:\.[0-9]+)?|\.[0-9]+)(?:[Ee][+-]?[0-9]+)?"
        ))
        .unwrap()
    });
    NUMBER
        .find_iter(text)
        .filter(move |m| {
            let before = &text[..m.start()];
            let prefix = before.trim_end_matches('$').trim_end_matches("usd");
            !prefix.ends_with(['-', '−', '.'])
                && (prefix != before || !before.ends_with(|c: char| c.is_ascii_alphanumeric()))
                && !text[m.end()..].starts_with('%')
        })
        .filter_map(|m| parse_exact(&m.as_str().replace(',', "")))
}

/// A price on a different physical basis is neither a low USD/mt
/// observation nor an invitation to guess a conversion factor.
pub(super) fn other_unit(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:gallons?|lit(?:er|re)s?|barrels?|bbls?|gal|kgs?|kilograms?|(?:short|long|imperial)\s+tons?)\b|(?:每|/)\s*(?:升|桶|公斤|千克)").unwrap()
    });
    RE.is_match(text)
}

/// True when `value` has at most two decimal places after trailing zeros
/// are removed: `748.120` has cent scale and `748.125` has not.
pub fn has_cent_scale(value: Decimal) -> bool {
    value.normalize().scale() <= MONEY_SCALE
}

/// A value as its shortest exact text: `748.50` is `"748.5"`.
pub fn plain_text(value: Decimal) -> String {
    value.normalize().to_string()
}

/// A money or price value with exactly two decimal places: `748.5` is `"748.50"`.
/// Halves round away from zero.
pub fn money_text(value: Decimal) -> String {
    let mut rounded =
        value.round_dp_with_strategy(MONEY_SCALE, RoundingStrategy::MidpointAwayFromZero);
    rounded.rescale(MONEY_SCALE);
    // A zero result is never shown as "-0.00".
    if rounded.is_zero() {
        rounded.set_sign_positive(true);
    }
    rounded.to_string()
}

/// `left * right`, or `None` when the product leaves the decimal range.
pub fn product(left: Decimal, right: Decimal) -> Option<Decimal> {
    left.checked_mul(right)
}

/// The sum of `values`, or `None` when it leaves the decimal range.
pub fn sum(values: impl IntoIterator<Item = Decimal>) -> Option<Decimal> {
    values
        .into_iter()
        .try_fold(Decimal::ZERO, |total, value| total.checked_add(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decimal(text: &str) -> Decimal {
        Decimal::from_str_exact(text).unwrap()
    }

    #[test]
    fn exact_text_is_parsed_and_unsafe_spellings_are_refused() {
        assert_eq!(parse_exact(" 748.50 "), Some(decimal("748.50")));
        for refused in ["", "1e3", "12 3", "NaN", "+5", "0x10"] {
            assert_eq!(parse_exact(refused), None, "{refused}");
        }
        assert_eq!(
            parse_bounded("100000", Decimal::ZERO, MAX_QUANTITY_MT),
            Some(MAX_QUANTITY_MT)
        );
        assert_eq!(parse_bounded("0", Decimal::ZERO, MAX_QUANTITY_MT), None);
        assert_eq!(
            parse_bounded("100000.01", Decimal::ZERO, MAX_QUANTITY_MT),
            None
        );
    }

    #[test]
    fn money_text_has_two_places_and_rounds_halves_away_from_zero() {
        assert_eq!(money_text(decimal("748.5")), "748.50");
        assert_eq!(money_text(decimal("1.005")), "1.01");
        assert_eq!(money_text(decimal("-1.005")), "-1.01");
        assert_eq!(money_text(Decimal::ZERO), "0.00");
        assert_eq!(money_text(decimal("-0.001")), "0.00");
        assert_eq!(plain_text(decimal("748.500")), "748.5");
    }

    #[test]
    fn sums_and_products_are_checked() {
        assert_eq!(sum([decimal("0.1"), decimal("0.2")]), Some(decimal("0.3")));
        assert_eq!(product(Decimal::MAX, decimal("2")), None);
        assert_eq!(sum([Decimal::MAX, Decimal::ONE]), None);
    }
}
