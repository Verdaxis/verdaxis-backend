//! A limit qualifies the buyer's original message, not the time at which
//! the review is opened. Leave every price and unrelated qualifier intact.
use chrono::Duration;
use regex::Regex;
use std::{borrow::Cow, sync::LazyLock};

static LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)",
        r"(?:^\s*|\b(?:(?:good|valid)\s+(?:for\s+)?|for\s+|expires?\s+in\s+)(?:the\s+next\s+|only\s+|just\s+)?)",
        r"(?P<en>[0-9]+\s*|(?:a|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|",
        r"[a-z]+teen|(?:twenty|thirty|forty|fifty|sixty)(?:[-\x20][a-z]+)?)\s+)",
        r"(?P<unit>minutes?|mins?|m|seconds?|secs?|s)\b",
        r"|(?:(?P<qualifier>有效期(?:为|是)?|仅?有效|接下来|限时)\s*)?",
        r"(?P<zh>[0-9]+|[零一二两三四五六七八九十]+)\s*(?P<cnunit>分钟|秒钟?)",
        r"(?:内有效|有效|后过期|后失效|内)?",
    )).unwrap()
});

// A recognized prefix can immediately follow a Chinese price (900有效5分钟).
// A bare number cannot be the tail of a fraction, a range or another price.
static BAD_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:[0-9.,–−+/$负半到至约近百千万-]|大概|差不多|超过|至少|最多|美元|配送费|买价)$",
    )
    .unwrap()
});
static BAD_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:[/／–+半多至到前后-]|[.,][0-9]|左右|之前|以前|(?:ago|and a half|or|from|after|before|since|earlier)\b)",
    )
    .unwrap()
});

// A second limit or any unparsed validity wording must not disappear
// into the ordinary price extractor, which ignores some time tokens.
static UNRESOLVED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)\b(?:good\s+(?:for|til|thru|through)|valid(?:ity)?|expires?|expir(?:y|ation|ed|ing)|",
        r"until|till|til|noon|midnight|yesterday|minutes?|mins|seconds|secs?|hours?|hrs?|",
        r"for\s+(?:a\s+(?:moment|while|bit)|a\s+few|now)|briefly|soon|shortly)\b",
        r"|[0-9][-\s]*(?:m|mins?|minutes?|s|secs?|seconds?|h|hrs?|hours?)\b|[0-9]:[0-9]",
        r"|\b(?:a|one|next|another|half|last)\s+(?:min|second)\b",
        r"|有效|过期|失效|截至|截止|到期|限时|分钟|分半|秒|小时|一刻钟|一会儿?|稍后|中午|今晚|昨天",
    )).unwrap()
});

fn number(raw: &str) -> Option<u32> {
    let word = raw.trim().to_ascii_lowercase();
    if word == "a" {
        return Some(1);
    }
    let digit = |s: &str| {
        Some(match s {
            "one" | "一" => 1,
            "two" | "二" | "两" => 2,
            "three" | "三" => 3,
            "four" | "四" => 4,
            "five" | "五" => 5,
            "six" | "六" => 6,
            "seven" | "七" => 7,
            "eight" | "八" => 8,
            "nine" | "九" => 9,
            _ => return None,
        })
    };
    if let Some((tens, ones)) = word.split_once('十') {
        let tens = if tens.is_empty() { 1 } else { digit(tens)? };
        let ones = if ones.is_empty() { 0 } else { digit(ones)? };
        return Some(tens * 10 + ones);
    }
    let (tens, ones) = word.split_once(['-', ' ']).unwrap_or((&word, ""));
    if let Some(i) = ["twenty", "thirty", "forty", "fifty", "sixty"]
        .iter()
        .position(|&n| n == tens)
    {
        let ones = if ones.is_empty() { 0 } else { digit(ones)? };
        return Some((i as u32 + 2) * 10 + ones);
    }
    match word.as_str() {
        "ten" => Some(10),
        "eleven" => Some(11),
        "twelve" => Some(12),
        "thirteen" => Some(13),
        "fourteen" => Some(14),
        "fifteen" => Some(15),
        "sixteen" => Some(16),
        "seventeen" => Some(17),
        "eighteen" => Some(18),
        "nineteen" => Some(19),
        _ => digit(&word).or_else(|| word.parse().ok()),
    }
}

pub(super) fn parse(text: &str) -> Result<(Cow<'_, str>, Option<Duration>), ()> {
    if text.len() > 16_384 {
        return Err(());
    }
    let mut phrases = LIMIT.captures_iter(text);
    let Some(found) = phrases.next() else {
        return if UNRESOLVED.is_match(text) {
            Err(())
        } else {
            Ok((Cow::Borrowed(text), None))
        };
    };
    let span = found.get(0).ok_or(())?;
    let left = text[..span.start()].trim_end();
    let right = text[span.end()..].trim_start();
    if phrases.next().is_some()
        || UNRESOLVED.is_match(left)
        || UNRESOLVED.is_match(right)
        || BAD_END.is_match(right)
        || left.ends_with(['不', '未', '非'])
        || matches!(
            left.split_whitespace()
                .next_back()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("not" | "was" | "were" | "isn't" | "isn’t")
        )
    {
        return Err(());
    }
    let (count, minutes) = if let Some(en) = found.name("en") {
        (number(en.as_str()), found["unit"].starts_with(['m', 'M']))
    } else {
        if found.name("qualifier").is_none() && BAD_START.is_match(left) {
            return Err(());
        }
        (number(&found["zh"]), &found["cnunit"] == "分钟")
    };
    let n = count.filter(|&n| n > 0).ok_or(())?;
    let seconds = if minutes { n.min(15) * 60 } else { n.min(900) };
    let tight = right.is_empty()
        || right.starts_with([',', '.', ';', ':', '，', '。', '；', '：', '?', '？']);
    let left = if tight {
        left.trim_end_matches([',', '，']).trim_end()
    } else {
        left
    };
    let join = if left.is_empty() || tight { "" } else { " " };
    let cleaned = format!("{left}{join}{right}");
    Ok((
        Cow::Owned(cleaned),
        Some(Duration::seconds(i64::from(seconds))),
    ))
}

// Check the complete subject after the duration is removed. Require a
// validity cue in the original sentence as well. An order request like
// “my bid is for five minutes” leaves the same subject as a dealer quote.
pub(super) fn bid_only(original: &str, subject: &str) -> bool {
    static CUE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:good|valid|expires?)\b|有效|过期|失效|还剩|只剩|仅剩").unwrap()
    });
    static BID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?ix)^(?:(?:(?:my|the)\s+)?(?:(?:swap|exit)\s+)?bid(?:\s+is|['’]s)?(?:\s+only)?",
            r"|(?:我的)?(?:掉期)?买价(?:只|仅|还剩|只剩|仅剩)?)$",
        ))
        .unwrap()
    });
    !original.contains(['?', '？'])
        && CUE.is_match(original)
        && BID.is_match(
            subject
                .trim()
                .trim_end_matches(['.', '。', '!', '！'])
                .trim_end(),
        )
}

#[cfg(test)]
mod tests {
    use super::super::evidence;
    use super::*;
    use rust_decimal::Decimal;

    #[test]
    fn only_a_statement_about_the_bids_lifetime_can_reuse_approved_terms() {
        for message in [
            "My bid is good for five minutes.",
            "My swap bid is only valid for 90 seconds.",
            "My bid’s good for a minute!",
            "The exit bid expires in 45s.",
            "我的掉期买价有效五分钟。",
            "我的买价只剩30秒。",
            "掉期买价还剩三十秒",
        ] {
            let (subject, life) = parse(message).unwrap();
            assert!(life.is_some() && bid_only(message, &subject), "{message}");
        }
        for message in [
            "My bid is for five minutes.",
            "My bid's for 3 minutes.",
            "My bid is good for five minutes?",
            "What if my bid is good for five minutes?",
            "My fuel bid is good for five minutes.",
            "Orion's bid is good for five minutes.",
            "My swap bid is $900 good for five minutes.",
            "My bid is valid for 30s, delivery is $30.",
            "我的买价有效五分钟？",
            "我的现货买价只剩30秒。",
            "Orion的掉期买价有效五分钟",
        ] {
            if let Ok((subject, Some(_))) = parse(message) {
                assert!(!bid_only(message, &subject), "{message}");
            }
        }
    }

    #[test]
    fn bid_limits_leave_all_and_only_the_prices() {
        for message in [
            "Swap bid $900 good for 5 minutes, delivery $18, other costs $2",
            "Swap bid $900, delivery $18 and other costs $2, valid for five minutes.",
            "掉期买价900有效5分钟，配送费18，其他费用2。",
            "掉期买价900，配送费18，其他费用2，有效5分钟。",
            "掉期买价900美元，有效期为五分钟，配送费18，其他费用2。",
        ] {
            let (clean, limit) = parse(message).unwrap();
            assert_eq!(limit, Some(Duration::minutes(5)), "{message}");
            assert!(evidence::prices_only(&clean), "{clean}");
            assert_eq!(
                evidence::values(&clean, "500"),
                Some([900, 18, 2].map(Decimal::from)),
                "{clean}"
            );
        }
        for message in [
            "Aurora swap bid $905 good for thirty seconds, same costs.",
            "Aurora掉期买价905有效三十秒，费用不变。",
        ] {
            let (clean, limit) = parse(message).unwrap();
            assert_eq!(limit, Some(Duration::seconds(30)));
            assert_eq!(
                evidence::revised_bid(&clean),
                Some(Decimal::from(905)),
                "{clean}"
            );
        }
    }

    #[test]
    fn relative_watch_limit_caps_at_fifteen_minutes() {
        let (prices, life) =
            parse("Watch Aurora’s spread for a min. Swap bid $900, delivery $20, other costs $0.")
                .unwrap();
        assert_eq!(life, Some(Duration::minutes(1)));
        assert_eq!(
            evidence::values(&prices, "500"),
            Some([900, 20, 0].map(Decimal::from))
        );
        for seconds in 1..=900 {
            let text = format!("Swap bid $900 good for {seconds}s, delivery $18, other fees $2");
            let (prices, life) = parse(&text).unwrap();
            assert_eq!(life, Some(Duration::seconds(seconds)));
            assert_eq!(prices, "Swap bid $900, delivery $18, other fees $2");
        }
        for (text, expected, seconds) in [
            (
                "Monitor Aurora’s spread for 5 minutes",
                "Monitor Aurora’s spread",
                300,
            ),
            (
                "Watch Aurora's spread for the next 45s.",
                "Watch Aurora's spread.",
                45,
            ),
            (
                "Monitor Aurora for forty-five seconds",
                "Monitor Aurora",
                45,
            ),
            ("Monitor Aurora for 20 mins", "Monitor Aurora", 900),
            ("Watch Aurora for 901 seconds", "Watch Aurora", 900),
            ("监测Aurora的价差五分钟。", "监测Aurora的价差。", 300),
            ("监测两分钟", "监测", 120),
            ("监测十五分钟", "监测", 900),
            ("监测三十分钟", "监测", 900),
            ("掉期买价900，30秒内有效。", "掉期买价900。", 30),
            (
                "Watch Aurora’s spread for 15 minutes using my $900/MT swap bid, $18 delivery and $2 other costs.",
                "Watch Aurora’s spread using my $900/MT swap bid, $18 delivery and $2 other costs.",
                900,
            ),
        ] {
            let (clean, limit) = parse(text).unwrap();
            assert_eq!(clean, expected, "{text}");
            assert_eq!(limit, Some(Duration::seconds(seconds)), "{text}");
        }
    }

    #[test]
    fn ordinary_numbers_vessels_and_questions_are_unchanged() {
        for text in [
            "Watch Second Wind’s spread for 500 MT.",
            "Monitor Min's spread in Rotterdam.",
            "Monitor Aurora II. Swap bid $900/MT, delivery $18, other costs $2",
            "Barging is now $5,010 for the whole stem.",
            "What if barging goes up by $5/MT?",
            "如果整船驳运费增加 3,500 美元呢？",
            "掉期买价每吨 2,060 美元，配送费 18 美元，其他费用 2 美元。",
            "  How far are we from target? ",
        ] {
            assert_eq!(parse(text), Ok((Cow::Borrowed(text), None)), "{text}");
        }
    }

    #[test]
    fn ambiguous_or_malformed_time_never_becomes_price_evidence() {
        for text in [
            "Bid 900 good until noon, delivery 18, other fees 2",
            "Bid 900 valid for a few minutes",
            "Monitor Aurora for the next min.",
            "Watch Aurora for half a min.",
            "valid for 1 hour",
            "expires at 14:30",
            "Monitor for 5 minutes and 20 seconds",
            "Monitor for 5 minutes, 10min",
            "Monitor for 0.5min",
            "good for 5m, valid for five minutes",
            "valid for 1.5 minutes",
            "for 0 seconds",
            "for -5 minutes",
            "for five minutes and a half",
            "for 1,500 minutes",
            "for 5 minutes ago",
            "not good for 5 minutes",
            "Bid $900 was good for 5 minutes",
            "for five to ten minutes",
            "good for 30s/MT",
            "Swap bid $900, delivery $18 minutes, other fees $2",
            "Swap bid $9 for 5 minutes.99, delivery $18, other fees $2",
            "监测0分钟",
            "监测0.5分钟",
            "监测5到10分钟",
            "监测半分钟",
            "五分钟左右",
            "有效期到中午",
            "报价有效五分钟，30秒后失效",
            "一小时",
            "监测五分钟半",
            "五分钟前的掉期买价是900",
            "掉期买价900，配送费$18分钟，其他费用2。",
            "掉期买价900有效5分钟，配送费18有效5分钟",
        ] {
            assert_eq!(parse(text), Err(()), "{text}");
        }
        let (clean, _) =
            parse("Bid 900 good for five minutes, delivery 18, not 2 other fees").unwrap();
        assert!(evidence::values(&clean, "500").is_none());
    }
}
