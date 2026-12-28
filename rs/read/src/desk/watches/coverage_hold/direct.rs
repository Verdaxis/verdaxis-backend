//! A temporary block on one price check is different from suspending a saved
//! comparison. Only one explicit, completed action can change durable state.
//! Keep the grammar anchored. In particular, a quote, question or second
//! clause cannot become a buyer declaration by containing a familiar phrase.
use crate::desk::amounts::parse_exact;
use regex::Regex;
use rust_decimal::Decimal;
use std::sync::LazyLock;

static ACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:",
        // <n> represents one validated quantity or share. <p> and <v> are
        // exact labels from the owned watch, never executable expressions.
        r"(?:i|we)(?: have|'ve)? (?:already |just )?(?:",
        r"(?:lifted|received|loaded|bought|booked|took delivery of) <n> (?:of )?<p> (?:for|on) <v>",
        r"|(?:closed(?: out)?|exited|unwound) <n> of (?:(?:the |my |our )?<p> swap (?:for|on) <v>|<v>'s <p> swap))",
        r"|<v>[:：,，] (?:i|we)(?: have|'ve)? (?:already |just )?(?:",
        r"(?:lifted|received|loaded|bought|booked|took delivery of) <n> (?:of )?<p>",
        r"|(?:closed(?: out)?|exited|unwound) <n> of (?:the |my |our )?<p> swap)",
        r"|我(?:们)?(?:已|已经)?(?:为|给) ?<v> ?(?:已|已经)?(?:加注|提货|买入)了? ?<n> ?<p>",
        r"|我(?:们)?(?:已|已经)?(?:平仓|平掉)了? ?<v> ?的? ?<p> ?掉期 ?(?:的)? ?<n>",
        r"|<v> ?的? ?<p> ?掉期 ?(?:我|我们)?(?:已|已经)(?:平仓|平掉)了? ?<n>",
        r")$"
    )).unwrap()
});
static REPORTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:lifted|received|loaded|bought|booked|took delivery of|closed|exited|unwound)\b|加注|提货|买入|平仓|平掉").unwrap()
});
static AMOUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([0-9]+(?:,[0-9]{3})*(?:\.[0-9]{1,6})?) *(mt|(?:metric )?ton(?:ne)?s?|公?[吨噸]|%|percent|per cent)").unwrap()
});

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('’', "'")
        .replace('％', "%")
}

pub(super) fn possible(text: &str) -> bool {
    text.len() <= 768 && !text.contains(['<', '>', '\n', '\r', '?', '？', '"', '“', '”']) && {
        let line = normalized(text);
        REPORTED.is_match(&line) && AMOUNT.is_match(&line)
    }
}

pub(super) fn reported(text: &str, vessel: &str, product: &str, quantity_mt: &str) -> bool {
    if !possible(text) {
        return false;
    }
    let text = normalized(text);
    let text = text.strip_suffix(['.', '。']).unwrap_or(&text);
    let vessel = normalized(vessel);
    let product = normalized(product);
    if vessel.is_empty()
        || product.is_empty()
        || vessel == product
        || text.matches(&vessel).count() != 1
        || text.matches(&product).count() != 1
    {
        return false;
    }
    let text = text.replace(&vessel, "<v>").replace(&product, "<p>");
    let Some(caps) = AMOUNT.captures(&text) else {
        return false;
    };
    let Some(size) = parse_exact(&caps[1].replace(',', "")) else {
        return false;
    };
    let Some(saved) = parse_exact(quantity_mt) else {
        return false;
    };
    let max = if matches!(&caps[2], "%" | "percent" | "per cent") {
        Decimal::from(100)
    } else {
        saved
    };
    size > Decimal::ZERO && size <= max && ACTION.is_match(&AMOUNT.replace(&text, "<n>"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn accepted(line: &str) -> bool {
        reported(line, "Aurora", "Bio Methanol", "500")
    }
    #[test]
    fn direct_buyer_corrections_need_exact_vessel_product_and_execution() {
        for line in [
            "I lifted 200 MT of Bio Methanol for Aurora.",
            "We have already bought 99.5 tonnes of Bio Methanol on Aurora",
            "I closed 40% of Aurora’s Bio Methanol swap.",
            "Aurora: I unwound 100 MT of the Bio Methanol swap.",
            "I’ve just exited 12.5 percent of my Bio Methanol swap on Aurora.",
            "我已经为Aurora加注了200吨Bio Methanol。",
            "我已平仓了Aurora的Bio Methanol掉期40％。",
            "Aurora 的 Bio Methanol 掉期已平仓 100 吨。",
        ] {
            assert!(accepted(line), "{line}");
        }
        assert!(reported(
            "I lifted 1,250.25 MT of B30 for Ocean 9.",
            "Ocean 9",
            "B30",
            "2500"
        ));
    }
    #[test]
    fn supplier_terms_hypotheticals_ambiguous_names_and_changed_units_do_not_suspend() {
        for line in [
            "I lifted 200 MT of Bio Methanol for Aurora 2.",
            "I lifted 200 MT of Bio Methanol for Aurora and Vega.",
            "I lifted 200 MT of Bio Methanol for Aurora. Only if she sails.",
            "I lifted 200 MT of Bio Methanol for Aurora?",
            "I lifted 200 MT of Bio Methanol for a different Aurora.",
            "I lifted 200 MT of Bio Methanol for Aurora but it was cancelled.",
            "What if I lifted 200 MT of Bio Methanol for Aurora?",
            "They offered 200 MT of Bio Methanol to Aurora.",
            "I did not lift 200 MT of Bio Methanol for Aurora.",
            "I lifted 0 MT of Bio Methanol for Aurora.",
            "I bought 500.000001 MT of Bio Methanol for Aurora.",
            "I lifted 20 barrels of Bio Methanol for Aurora.",
            "I lifted 200 MT for Aurora.",
            "I closed 40% of the swap.",
            "Aurora: I unwound 140% of the Bio Methanol swap.",
            "Aurora's Bio Methanol offer is $920/MT, ETS 40%.",
            "I lifted 100 MT of <p> for <v>.",
            "Forwarded: I lifted 200 MT of Bio Methanol for Aurora.",
            "Aurora 的 Bio Methanol 掉期如果平仓40%，还剩多少？",
        ] {
            assert!(!accepted(line), "{line}");
        }
    }
}
