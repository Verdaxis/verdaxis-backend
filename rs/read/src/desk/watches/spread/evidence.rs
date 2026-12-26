//! Verify a proposed book comparison against this message alone. Each role
//! needs its own adjacent amount, in either order. Anything unclear can
//! still open a review without prefilling assumptions.
use crate::desk::amounts::parse_exact;
use regex::Regex;
use rust_decimal::Decimal;
use std::sync::LazyLock;

// Only prices are allowed after lifetime::parse extracts a validity limit.
// A leftover duration can never become a charge or disappear as a qualifier.
// Keep unlabelled numbers and repeated roles visible to the matcher.
static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)",
        r"(?P<ambiguous>\b(?:not|never|ignore|old|previous|or|instead|either|except|excluding|eur|gbp|cny|sgd|cad|aud|jpy|hkd|krw|idr|myr|chf|inr|rmb|cents?)\b",
        // An unconsumed unit may change the basis of a number. In
        // particular a flat fee must never be treated as a rate.
        r"|\b(?:per|flat|total|lump[\s-]*sum|stems?|barrels?|bbls?|gallons?|kgs?|lit(?:re|er)s?|tons?|tonnes?|minimum)\b",
        r"|总价|总额|整船|全船|包干|一共|合计|总共|整单|全单|(?:每|一|单)(?:艘|船|航次|趟|次)|每桶|每升|每公斤|日元|英镑|新币|美分",
        r"|\b(?:physical|supplier|entry|initial)\s+bid\b|现货买价|开仓买价|入场买价",
        r"|n['’]t|不|未|或|原来|之前|忽略|人民币|欧元|[%％€£¥￥]|[-−–]\s*(?:usd\s*|\$\s*)?[0-9])",
        r"|(?P<time>[0-9]+\s*(?:min(?:ute)?s?\b|分钟))",
        r"|(?P<both>\b(?:both\s+zero|(?:all|delivery\s+and\s+other)\s+(?:costs|fees|charges)\s+(?:are\s+)?included)\b|全部费用已含|费用全包)",
        r"|(?P<bid>\b(?:swap\s+)?(?:exit\s+)?bid\b|(?:掉期|平仓)?买(?:入)?价)",
        r"|(?P<delivery>\b(?:delivery|barging|barge)(?:\s+(?:fee|cost|charge)s?)?\b|(?:配送|驳船|交付)费?|运费)",
        r"|(?P<other>\b(?:other|extra|additional)\s+(?:fee|cost|charge)s?\b|其[他它](?:费用?|成本)|额外费用?)",
        r"|(?P<zero>\b(?:no|without|zero|included|free|none)\b|没有|无|已?包含|已?含|免费|零)",
        r"|(?:usd\s*|\$\s*)?(?P<amount>(?:[0-9]{1,3}(?:,[0-9]{3})+|[0-9]+)(?:\.[0-9]+)?|\.[0-9]+)",
        r"(?:\s*(?:usd\b|美元))?(?:\s*(?:(?:/|per\s+)\s*(?:mt\b|metric\s+tons?\b|tonnes?\b|吨)",
        r"|(?P<stem>/\s*(?:stem\b|船)|(?:per\s+stem|flat|(?:in\s+)?total|lump[\s-]*sum|for\s+(?:the\s+)?(?:(?:whole|entire)\s+)?stem)\b|整船|全船|一船|包干)))?",
    )).unwrap()
});

// A reply without a vessel name may borrow only the immediately
// preceding question's watch ID. Leave any other words to the model.
// The ordinary fields() check still verifies every role and amount.
pub(super) fn prices_only(text: &str) -> bool {
    static JOINS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:[\s.,，。、:：;；=]|\b(?:and|is|are|at|of|for|now|already|in)\b|每吨|是|为|按|和|及|的)*$").unwrap()
    });
    // Check the entire structure before fetching a watch. Only the exact
    // per-tonne conversion needs to wait for the saved quantity.
    matches!(fields(text), Some([Some(_), Some(_), Some(_)]))
        && JOINS.is_match(&TOKENS.replace_all(text, " "))
}

enum Part {
    Role(usize),
    Amount(Charge),
}

#[derive(Clone, Copy)]
pub(super) struct Charge {
    pub(super) value: Decimal,
    pub(super) total: bool,
}

impl Charge {
    pub(super) fn per_tonne(self, tonnes: Decimal) -> Option<Decimal> {
        if !self.total {
            return Some(self.value);
        }
        // The exact six-place rate must reconstruct the whole invoice.
        let rate = self.value.checked_div(tonnes)?.normalize();
        (rate.scale() <= 6 && rate.checked_mul(tonnes)? == self.value).then_some(rate)
    }
}

pub(super) fn values(text: &str, quantity_mt: &str) -> Option<[Decimal; 3]> {
    let tonnes = parse_exact(quantity_mt).filter(|n| *n > Decimal::ZERO)?;
    let [bid, delivery, other] = fields(text)?;
    Some([
        bid?.value,
        delivery?.per_tonne(tonnes)?,
        other?.per_tonne(tonnes)?,
    ])
}

static KEEP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:same (?:costs|fees|charges)|(?:costs|fees|charges) (?:unchanged|stay the same))\b|(?:所有|全部)?费用不变").unwrap()
});

// A bid change must explicitly keep all costs. Never infer the bid
// or parse charges from history.
pub(super) fn revised_bid(text: &str) -> Option<Decimal> {
    static EXIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:swap (?:exit )?|exit )bid\b|(?:掉期|平仓)买(?:入)?价").unwrap()
    });
    static EXCLUDE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:stop|pause|cancel|withdraw|was|were|if|unless|maybe|except|including|plus|but|less|last|yesterday|another|different|ignore|buy|sell|execute|place|without|physical|supplier|entry)\b",
            // Do this before stripping KEEP. "Other fees unchanged"
            // says nothing about delivery, which can move separately.
            r"|\b(?:other|extra|additional|only|broker|port|handling|freight|insurance)\b",
            r"|\b(?:costs|fees|charges)(?: unchanged)?\s+(?:as|from|minus|excluding|apart|except|save)\b",
            r"|其[他它]|额外|仅|只有|经纪|港口|保险|参照|沿用",
            r#"|停止|取消|暂停|如果|假如|昨天|以外|另外|现货|开仓|下单|成交|["“”‘?？]"#,
        )).unwrap()
    });
    let mut keeps = KEEP.find_iter(text);
    let keep = keeps.next()?;
    if !EXIT.is_match(text) || EXCLUDE.is_match(text) || keeps.next().is_some() {
        return None;
    }
    // "Inspection fees unchanged" and "报关费用不变" qualify one charge,
    // so neither is evidence for carrying the full breakdown forward.
    if !keep.as_str().to_ascii_lowercase().starts_with("same ") {
        let before = text[..keep.start()].trim_end();
        let previous = before.rsplit(|c: char| !c.is_alphabetic()).next()?;
        if !matches!(
            previous.to_ascii_lowercase().as_str(),
            "" | "and"
                | "with"
                | "all"
                | "the"
                | "keep"
                | "leave"
                | "usd"
                | "mt"
                | "tonne"
                | "bid"
                | "美元"
                | "吨"
                | "且"
        ) {
            return None;
        }
    }
    let [Some(Charge { value: bid, .. }), None, None] = fields(&KEEP.replace(text, " "))? else {
        return None;
    };
    (bid > Decimal::ZERO && bid <= crate::desk::amounts::MAX_PRICE_USD).then_some(bid)
}

// Called only after revised_bid has verified the price and charge basis.
// Match the whole instruction. "Aurora II" cannot inherit Aurora's costs.
// Only a direct reply to one approved watch may omit the vessel entirely.
pub(super) fn bid_subject(text: &str, vessel: &str, adjacent: bool) -> bool {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)^(?:(?:(?:use\s+(?:the\s+)?)?same\s+(?:costs|fees|charges)\s+)?for(?:\s+(?:the\s+)?vessel)?|给|用于)?$").unwrap()
    });
    static BETWEEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)^(?:(?:is\s+)?now(?:\s+at)?|is|to|at|changed\s+to|改成|改为|现在是|为|是|[:：=])?\s*(?:每吨)?$").unwrap()
    });
    let vessel = vessel.trim().to_lowercase();
    if vessel.is_empty() {
        return false;
    }
    let text = text.trim().to_lowercase();
    let (body, named) = match text.split_once(&vessel) {
        Some((prefix, body)) if PREFIX.is_match(prefix.trim()) => (body, true),
        None if adjacent => (text.as_str(), false),
        _ => return false,
    };
    let body = KEEP.replace(body, " ");
    let mut tokens = TOKENS.captures_iter(&body);
    let Some(label) = tokens.next().and_then(|t| t.name("bid")) else {
        return false;
    };
    let Some(amount) = tokens
        .next()
        .filter(|t| t.name("amount").is_some())
        .and_then(|t| t.get(0))
    else {
        return false;
    };
    let trim = |c: char| c.is_whitespace() || ".,，。、:：;；!！".contains(c);
    let subject = body[..label.start()].trim_matches(trim);
    let exact = if named {
        matches!(subject, "" | "'s" | "’s" | "的")
    } else {
        matches!(subject, "" | "my" | "the" | "我的")
    };
    exact
        && BETWEEN.is_match(body[label.end()..amount.start()].trim())
        && matches!(
            body[amount.end()..].trim_matches(trim),
            "" | "with" | "with all" | "and" | "all" | "且"
        )
}

fn fields(text: &str) -> Option<[Option<Charge>; 3]> {
    // Keep this local to the number. E.g. “万” in a vessel name does not
    // change the unit, whereas “1 万美元” is not a one-dollar charge.
    static UNSUPPORTED_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^\s*(?:[/／]|千|万|亿|元|吨|艘|分钟|小时|泰铢|港币|加元|澳元|新元|新加坡元",
            r"|\b(?:for|across)\s+(?:the\s+)?(?:(?:whole|entire)\s+)?(?:vessel|ship|voyage|load|cargo|shipment|trip)\b",
            r"|\b(?:mt|k|thousands?|millions?|billions?|grand|overall|mins?|minutes?|hours?|days?)\b)"
        ))
        .unwrap()
    });
    let zero = Charge {
        value: Decimal::ZERO,
        total: false,
    };
    let mut seen = [None; 3];
    let mut pending = None;
    for token in TOKENS.captures_iter(text) {
        if token.name("ambiguous").is_some() || token.name("time").is_some() {
            return None;
        }
        if token.name("both").is_some() {
            if pending.is_some() || seen[1].is_some() || seen[2].is_some() {
                return None;
            }
            seen[1..].fill(Some(zero));
            continue;
        }
        let matched = token.get(0).unwrap();
        let part = if let Some(n) = token.name("amount") {
            // Do not take the digits of a vessel name or an abbreviated
            // amount ("18k") as a literal USD/MT price.
            if text[..matched.start()].ends_with(|c: char| c.is_ascii_alphabetic())
                || text[matched.end()..].starts_with(|c: char| c.is_ascii_alphabetic())
                || UNSUPPORTED_SUFFIX.is_match(&text[matched.end()..])
            {
                return None;
            }
            let Some(value) = parse_exact(&n.as_str().replace(',', "")) else {
                return None;
            };
            Part::Amount(Charge {
                value,
                total: token.name("stem").is_some(),
            })
        } else if token.name("zero").is_some() {
            Part::Amount(zero)
        } else if token.name("bid").is_some() {
            Part::Role(0)
        } else if token.name("delivery").is_some() {
            Part::Role(1)
        } else {
            Part::Role(2)
        };
        let Some((prior, end)) = pending.take() else {
            pending = Some((part, matched.end()));
            continue;
        };
        let (role, charge) = match (prior, part) {
            (Part::Role(i), Part::Amount(c)) | (Part::Amount(c), Part::Role(i)) => (i, c),
            _ => return None,
        };
        let gap = text[end..matched.start()].trim().to_ascii_lowercase();
        if charge.total && (role == 0 || gap.contains("每吨")) {
            return None;
        }
        if !matches!(
            gap.as_str(),
            "" | ":"
                | "："
                | "="
                | "of"
                | "at"
                | "is"
                | "is now"
                | "now"
                | "to"
                | "are"
                | "already"
                | "is already"
                | "for"
                | "in"
                | "为"
                | "是"
                | "按"
                | "每吨"
                | "为每吨"
                | "改为"
                | "改成"
                | "改成每吨"
                | "改为每吨"
                | "现在是"
                | "现在是每吨"
                | "的"
        ) || seen[role].replace(charge).is_some()
        {
            return None;
        }
    }
    if pending.is_some() {
        return None;
    }
    Some(seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supports(text: &str, bid: &str, delivery: &str, other: &str) -> bool {
        super::super::lifetime::parse(text)
            .ok()
            .and_then(|(prices, _)| values(&prices, "500"))
            .is_some_and(|values| values.map(Some) == [bid, delivery, other].map(parse_exact))
    }

    #[test]
    fn converts_only_explicit_whole_stem_charges_at_the_saved_tonnage() {
        for text in [
            "Swap bid $900, barge $4,509 flat, other fees $2/MT.",
            "$900 per tonne swap bid, $4,509 for the whole stem in delivery, $501 total other fees.",
            "Swap bid USD 900/MT, delivery $4,509/stem and other charges $2 per metric ton.",
            "掉期买价每吨900美元，驳船费4509美元/船，其他费用501美元整船。",
        ] {
            assert_eq!(
                values(text, "250.5"),
                Some([900, 18, 2].map(Decimal::from)),
                "{text}"
            );
        }
        for text in [
            "Swap bid $900 flat, delivery $2 and other fees $0",
            "Swap bid $900, delivery $2.01 per barrel and other fees $0",
            "Swap bid $900, delivery $1 per stem and other fees $0",
            "Swap bid $900, delivery $45/MT total and other fees $0",
            "Swap bid $900, delivery $45/bbl and other fees $0",
            "Swap bid $900, delivery $45 CAD and other fees $0",
            "掉期买价900，配送费每吨4509美元/船，其他费用2美元。",
        ] {
            assert!(values(text, "250.5").is_none(), "{text}");
        }
        assert!(values("Bid 900, delivery 500 flat, other charges 2", "0").is_none());
        assert!(revised_bid("Swap bid $900 total, same costs").is_none());
    }

    #[test]
    fn whole_stem_and_unit_prices_use_the_same_basis_on_a_follow_up() {
        for answer in [
            "Swap bid $900, delivery $4,509 for the entire stem, other fees $2/MT.",
            "Swap bid $900, $4,509 for the whole stem in delivery, $501 for entire stem in other charges.",
            "掉期买价900美元，配送费4509美元一船，其他费用2美元/吨。",
            "掉期买价每吨900美元，配送费18美元/吨，其他费用501美元整船。",
        ] {
            assert!(prices_only(answer), "{answer}");
            let rates = Some([900, 18, 2].map(Decimal::from));
            assert_eq!(values(answer, "250.5"), rates, "{answer}");
            let request = format!("Watch Aurora’s spread. {answer}");
            assert_eq!(values(&request, "250.5"), rates);
            assert!(!prices_only(&request));
        }
    }

    #[test]
    fn never_defaults_an_unrecognised_charge_basis_to_per_tonne() {
        for amount in [
            "$4,509 for the voyage",
            "$4,509 across both stems",
            "$4.509 thousand",
            "$4.509 k",
            "$18 minutes",
            "18 MT",
            "$4,509 (whole stem)",
        ] {
            let answer = format!("Swap bid 900, delivery {amount}, other fees 2.");
            assert!(values(&answer, "250.5").is_none(), "{answer}");
            assert!(!prices_only(&answer), "{answer}");
        }
        for amount in [
            "1万美元",
            "1 万美元",
            "4.509千美元",
            "4509元",
            "18吨",
            "4509美元每艘",
            "4509美元一趟",
            "4509美元/航次",
            "每吨4509美元一船",
        ] {
            let answer = format!("掉期买价900美元，配送费{amount}，其他费用2美元。");
            assert!(values(&answer, "250.5").is_none(), "{answer}");
            assert!(!prices_only(&answer), "{answer}");
        }
        assert!(!prices_only("Bid 900, delivery 18."));
        assert!(!prices_only(
            "Bid 900, delivery 18, delivery 20, other fees 2."
        ));
        assert!(!prices_only(
            "Swap bid $900 for the entire stem, delivery 18, other fees 2."
        ));
    }

    #[test]
    fn a_short_update_requires_one_new_swap_bid_and_explicitly_unchanged_costs() {
        for text in [
            "Aurora’s swap bid is now $905, same costs.",
            "Use the same charges for Aurora. Exit bid $905/MT.",
            "Aurora swap bid to USD 905.00, fees unchanged.",
            "Aurora 的掉期买价改成每吨 905 美元，费用不变。",
            "Aurora swap bid $905/MT with all fees unchanged.",
            "Aurora掉期买价905美元费用不变。",
        ] {
            assert_eq!(revised_bid(text), Some(Decimal::from(905)), "{text}");
            assert!(bid_subject(text, "Aurora", false), "{text}");
            assert!(bid_subject(text, "Aurora", true), "{text}");
            assert!(!bid_subject(text, "Orion", true), "{text}");
            assert!(values(text, "500").is_none());
        }
        for text in [
            "Aurora bid 905, same costs.",
            "Aurora swap bid 905.",
            "Aurora swap bid 905, delivery 19, same costs.",
            "Aurora swap bid 905, same costs except barging.",
            "Aurora swap bid 905, other costs unchanged.",
            "Aurora swap bid 905, additional charges stay the same.",
            "Aurora swap bid 905, broker fees unchanged.",
            "Aurora swap bid 905, inspection fees unchanged.",
            "Aurora swap bid 905, fuel costs stay the same.",
            "Aurora swap bid 905, same costs apart from transport.",
            "Aurora swap bid 905 for the entire stem, same costs.",
            "Aurora掉期买价905，报关费用不变。",
            "Aurora掉期买价905万，费用不变。",
            "Aurora swap bid 905, same fees as Orion.",
            "Aurora swap bid 905, same charges from Singapore.",
            "Aurora掉期买价905，其他费用不变。",
            "Aurora掉期买价905，只有经纪费用不变。",
            "Aurora swap bid 905, same costs, same fees.",
            "Aurora swap bid 905, not the same fees.",
            "Aurora swap bid 905 or 906, same charges.",
            "Aurora swap bid 905 EUR, same costs.",
            "Aurora swap bid was 905, same costs.",
            "If Aurora swap bid 905, same costs?",
            "Cancel Aurora, swap bid 905, same costs.",
            "Aurora swap bid 0, same costs.",
            "Aurora掉期买价905，费用不变，配送费20。",
            "停止监测 Aurora，掉期买价905，费用不变。",
        ] {
            assert_eq!(revised_bid(text), None, "{text}");
        }
    }

    #[test]
    fn a_direct_swap_update_cannot_borrow_charges_from_another_voyage() {
        for text in [
            "My swap bid is now $905/MT, same costs.",
            "Exit bid USD 905, charges unchanged.",
            "掉期买价改成每吨 905 美元，费用不变。",
        ] {
            assert_eq!(revised_bid(text), Some(Decimal::from(905)));
            assert!(bid_subject(text, "Aurora", true), "{text}");
            assert!(!bid_subject(text, "Aurora", false), "{text}");
        }
        for text in [
            "Aurora II’s swap bid is now $905, same costs.",
            "AuroraWest swap bid $905, same costs.",
            "Aurora and Orion swap bid $905, same costs.",
            "For Orion and Aurora. Swap bid $905, same fees.",
            "Aurora’s swap bid is $905, same fees for Orion.",
            "Aurora swap bid $905, same costs tomorrow.",
            "My swap bid is $905, same costs, book it.",
            "Aurora二号的掉期买价改成每吨905美元，费用不变。",
            "Aurora和Orion掉期买价905美元费用不变。",
            "掉期买价905美元，费用不变，用于Orion。",
        ] {
            assert!(!bid_subject(text, "Aurora", true), "{text}");
        }
    }

    #[test]
    fn detects_plain_answers_without_intercepting_other_conversation() {
        for text in [
            "Swap bid $900, barge $4,509 for the whole stem and $2/MT other fees.",
            "$900 swap bid, delivery included and no other fees.",
            "掉期买价每吨 905 美元，配送费 18 美元，其他费用 2 美元。",
        ] {
            assert!(prices_only(text), "{text}");
            assert!(values(text, "250.5").is_some(), "{text}");
        }
        for prefix in [
            "Orion ",
            "If ",
            "Sell ",
            "Stop ",
            "For 10 minutes ",
            "不是",
            "之前",
        ] {
            assert!(!prices_only(&format!(
                "{prefix}bid 905, delivery 18, other fees 2."
            )));
        }
        assert!(!prices_only("Swap bid 900, delivery 18, other fees 2?"));
        assert!(!prices_only("掉期买价905，配送费18，其他费用2，能成交吗？"));
    }

    #[test]
    fn recognizes_the_mobile_prompts_and_reordered_prices() {
        assert!(supports(
            "Watch Aurora’s spread for 15 minutes using my $900/MT swap bid, $18 delivery and $2 other costs.",
            "900",
            "18",
            "2"
        ));
        for text in [
            "Swap bid $2,060/MT, delivery $18, other costs $2.",
            "掉期买价每吨 2,060 美元，配送费 18 美元，其他费用 2 美元。",
            "Other charges are USD 2.00, use a swap exit bid of 2060 and $18 for barging.",
            "监测15分钟。运费18美元，其他费用为2美元，掉期买价2060美元/吨。",
        ] {
            assert!(supports(text, "2060", "18.00", "2"), "{text}");
            assert!(!supports(text, "2060", "2", "18"), "{text}");
            assert!(!supports(text, "18", "2060", "2"), "{text}");
        }
    }

    #[test]
    fn binds_explicit_zero_charges_to_their_own_roles() {
        for text in [
            "Assume a 900 bid, delivery 18 and no other costs.",
            "买价900，配送费18，无其他费用。",
        ] {
            assert!(supports(text, "900", "18", "0"));
            assert!(!supports(text, "900", "0", "18"));
        }
        for text in [
            "Bid 900, delivery included, other fees zero",
            "900 swap bid, all fees included",
            "买价900，已含配送费，其他费用为零",
        ] {
            assert!(supports(text, "900", "0", "0"), "{text}");
        }
    }

    #[test]
    fn declines_ambiguous_missing_or_unrelated_figures() {
        for text in [
            "900, 18, 2",
            "Physical bid 900, delivery 18, other costs 2",
            "Bid 900, delivery 18k, other costs 2",
            "Bid 900, delivery 18",
            "Bid 900; 18 and 2 for charges",
            "Bid 900 or 901, delivery 18, other costs 2",
            "Bid 900, delivery 18, other costs 2. Actually, delivery 19.",
            "Bid 900, delivery -18, other costs 2",
            "Bid 900, delivery 18%, other costs 2",
            "Bid 900, delivery 18 minutes, other costs 2",
            "Bid 900, delivery 18 EUR, other costs 2",
            "Bid 900, delivery 18, other costs 2e1",
            "买价900，配送费和其他费用18、2",
            "买价不是900，运费18，其他费用2",
        ] {
            assert!(!supports(text, "900", "18", "2"), "{text}");
        }
        assert!(!supports(
            "Bid 900, delivery is not included, no other costs",
            "900",
            "0",
            "0"
        ));
        assert!(!supports(
            "掉期买价900，不含配送费，无其他费用",
            "900",
            "0",
            "0"
        ));
    }
}
