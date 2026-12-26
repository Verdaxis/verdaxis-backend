//! A saved hedge describes one vessel and one wholly matched size. A buyer
//! correction can invalidate that assumption even when the model still
//! supplies the old ID, revision and four perfectly good unit prices.
use crate::desk::amounts::parse_exact;
use regex::Regex;
use rust_decimal::Decimal;
use std::sync::LazyLock;

const CHANGED: &str = "Ask how much fuel is still needed and how much of the matching swap is open for this delivery. The saved voyage is unchanged. Give no spread, target verdict or total for the old size.";
const DIFFERENT: &str = "The buyer excluded this vessel. Confirm the intended voyage before comparing quotes. Do not use this voyage's terms or earlier check.";

// No slash or 'per' before the unit. $900/MT, 900 per tonne and 每吨900
// are prices. Remove stated sizes and vessel numbers from price evidence.
static SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"([0-9]+(?:,[0-9]{3})*(?:\.[0-9]+)?)\s*[-‐‑]?\s*",
        r"(?:(?:mt|(?:metric\s+)?ton(?:ne)?s?|t)(?-u:\b)|公?[吨噸])"
    ))
    .unwrap()
});
static FILLED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:lifted|filled|exited|unwound|received|took|closed(?: out)?|sold|bought) (?:all |the |our |my )*$",
        r"|(?:平仓|平掉|加注|提货|提了|加了|成交)了? ?$"
    ))
    .unwrap()
});
static PARTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:partly|partially|half)[ -]+(?:closed|sold|filled|unwound|exited|lifted|hedged|delivered|booked)\b",
        r"|\b(?:closed|sold|filled|unwound|exited|lifted|bought|booked|delivered|took)(?: out)? (?:part|some|half|most|a portion|a fraction)\b",
        r"|\b(?:partial (?:fill|exit|unwind|lift)|under-?hedged|over-?hedged)\b",
        r"|(?:\b(?:no longer|not)|n['’]t) (?:(?:fully|completely|entirely|100(?:\.0+)? ?(?:%|per ?cent)) )?(?:matched|hedged|covered)\b",
        r"|(?:部分|一半)(?:平仓|提货|加注|交付|对冲|成交)|(?:平仓|加注|提货|交付|平掉|平了|成交)了?(?:一半|一部分|部分)",
        r"|(?:不再|并非|并未|没有|未)(?:全额|完全)(?:匹配|对冲|覆盖)"
    ))
    .unwrap()
});
static CONFIRMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:both|unchanged|no change|fully (?:open|covered|hedged)|matched|same (?:size|quantity))\b|不变|没变|全额(?:匹配|对冲)|均为|都是"
    )
    .unwrap()
});
static EXCLUDED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:\b(?:not|instead of|rather than|ignore)|n['’]t)(?: for)?(?: the)?(?: m[./]?[vt])? $|(?:不是|而非|不用|别用|不要用) ?$"
    )
    .unwrap()
});
static PERCENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([0-9]+(?:\.[0-9]+)?)\s*(?:[%％]|per ?cent\b)").unwrap());

// A share filled or exited reduces the open position, even at 100%.
// A coverage ratio has the opposite meaning. Leave ETS, fuel blends and
// ordinary price changes alone unless the percentage describes the hedge.
fn changed_share(text: &str) -> bool {
    static BEFORE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\b(?:hedged|matched|hedge ratio|swap covers|swap now covers) (?:is |at |only |now )*$",
            r"|(?:对冲|对冲比例|套保比例|掉期覆盖)(?:了|为|只有|剩|至)? ?$"
        )).unwrap()
    });
    static POSITION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^of\s+(?:(?:[’']s|the|our|my|planned|original|matching|physical)\s+)*",
            r"(?:swap|hedge|position|exposure|quantity|fuel|paper|physical|stem|cargo|volume)\b",
            r"|^的?(?:掉期|实货|头寸)"
        ))
        .unwrap()
    });
    static AFTER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:(?:is|are|still|now|remains?|fully)\s+)*(?:covered|hedged|matched)\b",
            r"|^的?(?:已|仍)?(?:对冲|匹配|覆盖)"
        ))
        .unwrap()
    });
    PERCENT.captures_iter(text).any(|capture| {
        let share = capture.get(0).unwrap();
        let before = &text[..share.start()];
        let after = text[share.end()..].trim_start();
        let position = POSITION.find(after);
        let refers_to_position = position.is_some()
            || after.is_empty()
            || after.starts_with(['.', ',', ';', '!', '?', '。', '，', '；', '！', '？']);
        if refers_to_position && FILLED.is_match(before) {
            return parse_exact(&capture[1]) != Some(Decimal::ZERO);
        }
        let after = position.map_or(after, |m| after[m.end()..].trim_start());
        ((refers_to_position && BEFORE.is_match(before)) || AFTER.is_match(after))
            && parse_exact(&capture[1]) != Some(Decimal::from(100))
    })
}

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

// A prior question about a prospective delivery or a supplier's clip is
// not a report about the buyer's open balance. Do not let it block a later
// fresh quote. A conflicting amount in the *current* pricing request still
// needs clarification before using the whole saved size.
static CONDITIONAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"\b(?:if|suppose|supposing|hypothetically|imagine|considering|might|would|could|plan to|intend to)\b",
    r"|\b(?:did not|didn['’]t|have not|haven['’]t|never) (?:lift|take|buy|bought|exit|close|unwind|sell|sold)",
    r"|如果|假设|假如|考虑|尚未(?:加注|平仓)|没有(?:加注|平仓)"
)).unwrap()
});
static SUPPLIER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:offer(?:s|ed)?|quotes?|suppliers?|sellers?|clip|lot)\b|报价|卖方|供应商")
        .unwrap()
});
static COMPLETED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:lifted|closed|received|bought|sold|unwound|exited|filled)\b|已(?:经)?(?:加注|提货|平仓|成交)").unwrap()
});
static SHIP_NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ [0-9]{1,3}(?: |$)").unwrap());

pub(super) fn prices(
    vessel: &str,
    quantity: &str,
    source: &str,
    recent: &[String],
) -> Result<String, &'static str> {
    let name = normalized(vessel);
    let size = parse_exact(quantity).ok_or(CHANGED)?;
    // Consider earlier corrections only for this vessel. A name is plain
    // buyer text, never a regular expression. Ignore a bare substring in
    // another ship's name. Labels can themselves contain prices or sizes.
    let inspect = |line: &str, current: bool| {
        let text = normalized(line);
        let mut masked = String::new();
        let mut start = 0;
        for (at, label) in text.match_indices(&name) {
            let end = at + label.len();
            let word = |c: char| c.is_ascii_alphanumeric();
            if text[..at].ends_with(word) || text[end..].starts_with(word) {
                continue;
            }
            if !current
                && SHIP_NUMBER.is_match(&text[end..])
                && !SIZE.find(&text[end..]).is_some_and(|m| m.start() == 1)
            {
                continue;
            }
            if EXCLUDED.is_match(&text[..at]) {
                if current {
                    return Err(DIFFERENT);
                }
                continue;
            }
            masked.push_str(&text[start..at]);
            masked.push(' ');
            start = end;
        }
        if !current && start == 0 {
            return Ok((masked, false));
        }
        masked.push_str(&text[start..]);
        let mut explicit = false;
        for cap in SIZE.captures_iter(&masked) {
            if FILLED.is_match(&masked[..cap.get(0).unwrap().start()])
                || parse_exact(&cap[1].replace(',', "")) != Some(size)
            {
                return Err(CHANGED);
            }
            explicit = true;
        }
        let masked = SIZE.replace_all(&masked, " ");
        if changed_share(&masked)
            || PARTIAL.find_iter(&masked).any(|m| {
                let prefix = masked[..m.start()].trim_end();
                !prefix.ends_with(" no")
                    && !prefix.ends_with(" not")
                    && !matches!(prefix, "no" | "not")
            })
        {
            return Err(CHANGED);
        }
        let confirmed = explicit && CONFIRMED.is_match(&masked);
        Ok((masked.into_owned(), confirmed))
    };
    let (prices, confirmed) = inspect(source, true)?;
    // Earlier words can only block an inconsistent comparison or confirm
    // the original size. Never reuse their numbers in a price check.
    if !confirmed {
        'history: for line in recent.iter().rev().take(4) {
            // Sentence boundaries, not decimal points, separate other ships.
            let clauses = line.replace(['。', '！', '？', '!', '?'], ". ");
            for clause in clauses.split(". ").collect::<Vec<_>>().into_iter().rev() {
                let clause = normalized(clause);
                if CONDITIONAL.is_match(&clause)
                    || (SUPPLIER.is_match(&clause) && !COMPLETED.is_match(&clause))
                {
                    continue;
                }
                if inspect(&clause, false)?.1 {
                    break 'history;
                }
            }
        }
    }
    Ok(PERCENT.replace_all(&prices, " ").into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_the_original_whole_stem_and_never_reuse_a_measurement_as_a_quote() {
        let check = |text| prices("Aurora", "500.0", text, &[]);
        for text in [
            "I lifted 300 MT of Aurora's 500 MT. Only 200 MT left.",
            "I closed 300 tonnes of the swap, still need all 500 MT on Aurora.",
            "I partly unwound Aurora’s swap.",
            "I closed all 500 MT of paper for Aurora.",
            "Aurora: my 500 MT swap is not fully hedged.",
            "The swap isn’t fully matched to the 500 MT anymore.",
            "I closed 40% of the swap for Aurora.",
            "I closed 40% of Aurora’s 500 MT swap.",
            "The Aurora fuel is not 100 percent matched.",
            "I unwound 100 percent of my swap.",
            "Only 60% of Aurora’s planned position is hedged.",
            "My swap covers only 90.25 %.",
            "I'm 99.999999 percent hedged.",
            "Aurora 的掉期已平仓40%，实货仍需500吨。",
            "Aurora 实货仍需500吨，掉期对冲比例为60％。",
            "我并未全额对冲 500 吨。",
            "The open swap only covers a 200-tonne stem.",
            "We bought part of the fuel.",
            "Partially hedged now.",
            "I've booked half, is my spread in range?",
            "Only 499.999999MT left on the original.",
            "Aurora 已经加了 300 吨，现在只差 200 吨。",
            "Aurora 的掉期已经平仓 300 吨，实货仍需 500 吨。",
            "我已经部分平仓了。",
        ] {
            assert_eq!(check(text), Err(CHANGED), "{text}");
        }
        for text in [
            "M/T Aurora is still fully covered. No change to 500 MT.",
            "No partial exit. The 500-MT swap remains open.",
            "The spread has closed on 500.00 tonnes. My bid to close is $2052/MT.",
            "Quote $2,060/Mt plus $20 per mt. Exit $2,052/mt.",
            "Aurora 500 metric tons, the exit bid fell $2/tonne. No other fees.",
            "现货每吨 2,060 美元，配送 20，掉期平仓买价 2,052，无其他费用。",
            "For Aurora, not Vega. Both 500 MT.",
            "Aurora is 100.00% covered. I closed 0% of the original swap.",
            "For 2027-01-22, still fully matched at 500 MT. ETS 40% and a 2% price drop.",
            "I bought 40% of the ETS allowances. Our 500 MT swap is fully hedged.",
            "We hedged 40% of our ETS allowances. The 500 MT fuel swap remains matched.",
            "2027-01-22T15:00Z. The exit bid fell 5%. Quote $2,060/MT, delivery $20 per tonne.",
            "The spread closed 40% tighter. Both sides are still 500 MT.",
            "Aurora 在 2027-01-22 交付 500 吨，掉期对冲比例为 100%，欧盟排放费占 40%。",
        ] {
            assert!(check(text).is_ok(), "{text}");
        }
        assert_eq!(check("Vega, not Aurora."), Err(DIFFERENT));
        let text = check("Aurora is 100 % hedged. 40 percent ETS. Ask $2060/MT.").unwrap();
        assert!(text.contains("$2060/mt") && !text.contains("100") && !text.contains("40"));
        assert_eq!(check("我说的是 Vega，不是 Aurora。"), Err(DIFFERENT));
        assert!(check("Vega, not Auroral.").is_ok());
        let clean = prices(
            "M/T Aurora 20",
            "500",
            "M/T Aurora 20, full 500 MT, $2052/MT bid",
            &[],
        )
        .unwrap();
        assert!(clean.contains("$2052/mt") && !clean.contains("500") && !clean.contains(" 20"));
        assert_eq!(
            prices("Blue Star 2", "500", "Not Blue Star 2. Use Vega.", &[]),
            Err(DIFFERENT)
        );
    }

    #[test]
    fn an_offer_or_hypothetical_is_not_a_reported_change_of_position() {
        let question = "Aurora: physical $2060, delivery $20, exit $2052, no other charges.";
        for line in [
            "For Aurora, the supplier could offer 200 MT. Is it enough?",
            "Aurora: one offer is 300 MT but I still need 500 MT. Any alternatives?",
            "Aurora still needs all 500 MT. I bought 200 MT on Vega.",
            "Aurora 2 is down to 300 MT.",
            "Aurora is unchanged. If I lifted 300 MT, what would happen?",
            "I did not lift 300 MT on Aurora. I still need all 500 MT.",
            "I sold 200 MT of a different hedge. Aurora has not changed.",
            "Aurora 的掉期如果平仓40%，还剩多少？",
        ] {
            assert!(
                prices("Aurora", "500", question, &[line.into()]).is_ok(),
                "{line}"
            );
        }
        for line in [
            "I lifted 300.5 MT on Aurora. What if I get another offer?",
            "I closed 40% of Aurora's swap. Would another supplier help?",
            "I bought 200 MT for Aurora from that supplier. How much is open?",
        ] {
            assert_eq!(
                prices("Aurora", "500", question, &[line.into()]),
                Err(CHANGED)
            );
        }
    }

    #[test]
    fn a_recent_vessel_correction_needs_fresh_confirmation_before_pricing_again() {
        let correction = "I lifted 300 MT for Aurora and only need 200 MT now.".to_owned();
        let confirmed = "Both sides of Aurora are still fully open for 500 MT.".to_owned();
        let question = "Physical $2060 plus 20, swap bid $2052, nothing else.";
        let recent = vec![correction.clone(), "What about that now?".into()];
        assert_eq!(
            prices("Aurora", "500", "I still need all 500 MT of fuel.", &recent),
            Err(CHANGED)
        );
        assert_eq!(prices("Aurora", "500", question, &recent), Err(CHANGED));
        for conflict in [
            "Aurora is not fully hedged for 500 MT.",
            "I exited 20% of Aurora's swap.",
            "Aurora 的掉期已平仓 40%。",
        ] {
            assert_eq!(prices("Aurora", "500", conflict, &recent), Err(CHANGED));
            assert_eq!(
                prices("Aurora", "500", question, &[conflict.to_owned()]),
                Err(CHANGED)
            );
        }
        assert!(prices("Aurora", "500", &format!("{confirmed} {question}"), &recent).is_ok());
        assert!(prices("Aurora", "500", question, &[correction, confirmed]).is_ok());
        assert!(prices("Vega", "500", question, &recent).is_ok());
        assert!(
            prices(
                "Aurora",
                "500",
                question,
                &["Check Vega instead of Aurora for 200 MT.".into()]
            )
            .is_ok()
        );
    }
}
