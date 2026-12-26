//! Spoken trader shorthand can be transcribed as a price 100 times smaller.
//! Ask for the scale of the original pair. Never multiply by a guessed factor.
use regex::Regex;
use std::sync::LazyLock;

const PHYSICAL: &str =
    r"\b(?:delivered|physical|fuel\s+price|all[- ]in|ex[- ]wharf)\b|到船价|实货|现货价";
const PAPER: &str = r"\b(?:swaps?|exit[- ]bid|paper[- ]bid|unwind[- ]bid)\b|掉期|平仓买价";
// Don't count two small charges or limits as the two quotes. They can appear
// before, after or between the quoted prices in the same request.
const OTHER: &str = r"\b(?:barg(?:e|ing)|delivery|fees?|charges?|other\s+costs?|surcharges?|freight|commission|target|spread|premium|discount|margin|threshold)\b|驳船|驳运|运费|费用|手续费|目标|价差|差价|溢价";

static PAIR: LazyLock<(Regex, Regex)> = LazyLock::new(|| {
    (
        Regex::new(&format!("(?i){PHYSICAL}")).unwrap(),
        Regex::new(&format!("(?i){PAPER}")).unwrap(),
    )
});

// Read the whole amount, including thousands separators. A Unicode word
// boundary would miss the decimal in 到船价11.50美元/吨. The caller may also
// hear two spoken groups as words, such as "eleven fifty".
static AMOUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        [0-9]{1,3}(?:,[0-9]{3})+(?:\.[0-9]+)?|[0-9]+(?:\.[0-9]+)?
        |\b(?:one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|
             thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen)
        \s+(?:twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety)\b
    ",
    )
    .unwrap()
});
static LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)(?P<other>{OTHER}|\b(?:plus|extra|another)\b|另加)|(?:{PHYSICAL}|{PAPER})"
    ))
    .unwrap()
});
static AFTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)^\s*(?:(?:usd|dollars?)\s*)?(?:(?:/|(?:per|a)\s+)\s*(?:mt|tonne|ton)|美元(?:/吨|一吨)?)?\s*(?:(?P<other>(?:for\s+)?{OTHER})|{PHYSICAL}|{PAPER})")).unwrap()
});
static NOT_PRICE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:%|％|percent\b|mt\b|tonnes?\b|tons?\b|hours?\b|minutes?\b|[ap]\.?m\.?\b|points?\b|吨|点钟)").unwrap()
});
static OTHER_UNIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:gallons?|lit(?:er|re)s?|barrels?|bbl|gal|kg)\b|每[升桶]|/[升桶]").unwrap()
});

pub(in crate::desk) fn ambiguous(text: &str) -> bool {
    if !PAIR.0.is_match(text) || !PAIR.1.is_match(text) {
        return false;
    }
    // Exclude units where these levels can be ordinary prices.
    if OTHER_UNIT.is_match(text) {
        return false;
    }

    let mut previous = 0;
    for amount in AMOUNT.find_iter(text) {
        let before = &text[previous..amount.start()];
        let after = &text[amount.end()..];
        // Product codes and quantities don't consume a price label.
        if (before.ends_with(|c: char| c.is_ascii_alphabetic())
            && !before.to_ascii_lowercase().ends_with("usd"))
            || NOT_PRICE.is_match(after)
        {
            continue;
        }
        previous = amount.end();
        let rate = amount.as_str();
        if rate.starts_with(|c: char| c.is_ascii_digit()) {
            let Some((whole, fraction)) = rate.split_once('.') else {
                continue;
            };
            if whole.len() > 2 || whole.starts_with('0') || fraction.trim_end_matches('0').len() > 2
            {
                continue;
            }
        }
        // A single misheard side can invert the entire comparison. Associate
        // it with the nearest label since the previous amount, or a trailing
        // label in "$11.50 delivered" and "$8.25 barge fee".
        let preceding = LABEL.captures_iter(before).last();
        let following = AFTER.captures(after);
        if preceding.is_some() || following.is_some() {
            let is_other = |label: regex::Captures<'_>| label.name("other").is_some();
            if !preceding.is_some_and(is_other) && !following.is_some_and(is_other) {
                return true;
            }
        }
    }
    false
}

pub(in crate::desk) const REPEAT: &str =
    "Could you say the full delivered price and swap exit bid in dollars per tonne?";
pub(in crate::desk) const REPEAT_ZH: &str =
    "请用每吨美元的完整金额再说一次到船价和掉期平仓买价，好吗？";

// Only allow the clarification itself to proceed to the normal verifier.
// Speech transcription can change casing, spacing, spelling and punctuation.
pub(super) fn asks_for_prices(reply: &str) -> bool {
    let clean = reply.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean = clean.trim_end_matches(['?', '？', '.', '。']);
    clean.eq_ignore_ascii_case(REPEAT.trim_end_matches('?'))
        || clean.eq_ignore_ascii_case(
            "Could you say the full delivered price and swap exit bid in dollars per ton",
        )
        || clean.replace(['，', ',', ' '], "") == REPEAT_ZH.replace(['，', '？'], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguish_misheard_quotes_from_actual_charges() {
        for text in [
            "My delivered price is 11.50 per ton and the swap exit bid is 11.20. What's my spread?",
            "Swap bid $9.95. Physical $10.20, no delivery. How close am I?",
            "Physical 11.5, exit bid 11.2 and add $8/mt barge",
            "到船价 11.50 美元一吨，掉期 11.20。",
        ] {
            assert!(ambiguous(text), "{text}");
        }
        for text in [
            "My delivered price is 1,150.50 per tonne and the swap exit bid is 1,120.25.",
            "Physical is 1120.30 and the swap bid is 1110.25 plus 11.50 for delivery.",
            "The barge moved from 11.20 to 11.50",
            "The fuel price was 11.20 per gallon vs the swap 11.50",
            "Show me Singapore B30 at 11.30",
        ] {
            assert!(!ambiguous(text), "{text}");
        }
    }

    #[test]
    fn one_misheard_side_is_enough_to_require_clarification() {
        for text in [
            "My delivered price is 11.50 per ton. My swap exit bid is 1,120. What's my spread?",
            "My delivered price is $1,150 per ton. My swap exit bid is $11.20. What's my spread?",
            "到船价11.50美元/吨，掉期平仓买价11.20美元/吨，价差是多少？",
            "到船价1150美元/吨，掉期买价11.2美元/吨，价差是多少？",
            "到船价11.5美元/吨，掉期买价1120美元/吨，价差是多少？",
            "Physical B30 at USD11.50 per tonne vs the swap bid of USD1120.",
            "If my delivered fuel costs $11.50/mt and my swap exit bid is $1,120/mt, what is my spread?",
            "Physical 11.50 per tonne plus $8/mt barge vs a swap exit bid of $1,120.",
            "My delivered price is eleven fifty per tonne and the swap bid is eleven twenty.",
            "$11.50 delivered against the swap at $1,120.",
            "$11.50 per tonne delivered against the swap at $1,120.",
        ] {
            assert!(ambiguous(text), "{text}");
        }
    }

    #[test]
    fn small_fees_targets_and_non_price_figures_do_not_block_the_quotes() {
        for text in [
            "Delivered $1,150, swap $1,120, plus $11.50 for barging. My target is $12.50.",
            "Barge fee $11.50, target $11.20. Delivered is $1,150 and the swap exit bid is $1,120.",
            "Physical $1150 plus a $9.20 fee against a swap bid of $1120 and a target of $8.50.",
            "My delivered price is 1,150.50 per tonne. Swap exit bid 1,120.25. Target 11.50 per tonne.",
            "到船价1150美元/吨，驳船费另加11.5美元/吨，掉期买价1120美元/吨，目标价差8.5美元。",
            "My delivered costs rose 11.5 percent while the swap fell 12.5%.",
            "Physical 11.50 MT against a swap of 11.20 tonnes.",
            "My physical supplier can swap shifts at 11.50 AM or 12.30 PM.",
            "Swap premium $11.50, physical discount $11.20.",
            "Swap at $1,120.25 versus $1,150.30 delivered with $11.50 for delivery.",
            "Physical $11.50/bbl and swap $11.20/bbl.",
            "Physical is $1150, swap is $1120. Add $11.50 barge and a $12.25 fee.",
        ] {
            assert!(!ambiguous(text), "{text}");
        }
    }

    #[test]
    fn only_the_spoken_clarification_can_retain_its_audio() {
        for reply in [
            REPEAT,
            REPEAT_ZH,
            "could you say the full delivered price and swap exit bid in dollars per ton.",
            "Could you say the full delivered price and swap exit bid in dollars per tonne",
            "请用每吨美元的完整金额再说一次到船价和掉期平仓买价好吗?",
        ] {
            assert!(asks_for_prices(reply), "{reply}");
        }
        for reply in [
            "Your spread is $0.30.",
            &format!("The spread is thirty cents. {REPEAT}"),
            &format!("{REPEAT} I assumed $1150."),
            &format!("价差为0.30美元。{REPEAT_ZH}"),
        ] {
            assert!(!asks_for_prices(reply), "{reply}");
        }
    }
}
