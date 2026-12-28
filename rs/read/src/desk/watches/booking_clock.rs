//! A delivery date and a hedge price cannot supply a booking clock. Require
//! support for the proposed local hour and minute in the buyer's own words.
//! Calendar interpretation stays visible in the reviewed draft.
use chrono::{DateTime, FixedOffset, Timelike};
use regex::Regex;
use std::sync::LazyLock;

static CLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?ix)
    (?:(?:^|[^\d:+−-])(?:
        (?P<h>[01]?[0-9]|2[0-3]):(?P<m>[0-5][0-9])(?::00)?\s*(?:(?P<ampm>[ap]\.?m\.?)|z|utc)?
        |(?P<twelve>1[0-2]|0?[1-9]|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve)\s*(?P<ap>[ap]\.?m\.?)
        |(?P<compact>[01][0-9]|2[0-3])(?P<minutes>[0-5][0-9])\s*(?:hrs?|hours|h)
    )(?:$|[^a-z0-9:]))
    |\b(?P<word>noon|midnight)\b
    |(?P<period>上午|下午|晚上|今晚|明晚|夜里|半夜|午夜|中午|傍晚|凌晨|早上|清晨)?\s*
        (?P<zh>[01]?[0-9]|2[0-3]|二十[一二三]?|十[一二三四五六七八九]?|[零〇一二两三四五六七八九])\s*[点時时]
        (?:(?P<half>半)|(?P<quarter>[一三])刻|(?P<minute>[0-5]?[0-9]|[二三四五]?十[一二三四五六七八九]?|[零〇]?[一二三四五六七八九])分?)?
    |(?P<word_zh>正午|午夜)"
).expect("booking clock")
});

pub(in crate::desk) fn word_number(word: &str) -> Option<u32> {
    Some(match word {
        "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        "ten" => 10,
        "eleven" => 11,
        "twelve" => 12,
        _ => return None,
    })
}

/// A Chinese number below sixty, such as 五, 零五, 十二 or 四十五.
pub(in crate::desk) fn chinese_number(text: &str) -> Option<u32> {
    let digit = |text: &str| {
        Some(match text {
            "零" | "〇" => 0,
            "一" => 1,
            "二" | "两" => 2,
            "三" => 3,
            "四" => 4,
            "五" => 5,
            "六" => 6,
            "七" => 7,
            "八" => 8,
            "九" => 9,
            _ => return None,
        })
    };
    let Some((tens, ones)) = text.split_once('十') else {
        let plain = text.trim_start_matches(['零', '〇']);
        return digit(if plain.is_empty() { "零" } else { plain });
    };
    let tens = if tens.is_empty() { 1 } else { digit(tens)? };
    let ones = if ones.is_empty() { 0 } else { digit(ones)? };
    Some(tens * 10 + ones)
}

fn number(text: &str) -> Option<u32> {
    text.parse()
        .ok()
        .or_else(|| word_number(&text.to_ascii_lowercase()))
        .or_else(|| chinese_number(text))
}

/// The hour of the day that a Chinese period and hour name together. `None`
/// when the pair contradicts itself, so the buyer is asked again.
fn period_hour(period: &str, hour: u32) -> Option<u32> {
    match (period, hour) {
        ("", _) => Some(hour),
        ("凌晨" | "早上" | "清晨" | "上午", 0..=11) => Some(hour),
        ("凌晨", 12) => Some(0),
        ("中午", 11 | 12) => Some(hour),
        ("中午", 1 | 2) => Some(hour + 12),
        ("下午" | "傍晚", 12..=19) => Some(hour),
        ("下午" | "傍晚", 1..=11) => Some(hour + 12),
        ("晚上" | "今晚" | "明晚" | "夜里" | "半夜" | "午夜", 0 | 12) => Some(0),
        // 晚上两点 is after midnight.
        ("晚上" | "今晚" | "明晚" | "夜里" | "半夜" | "午夜", 1..=4 | 17..=23) => {
            Some(hour)
        }
        ("晚上" | "今晚" | "明晚" | "夜里" | "半夜" | "午夜", 5..=11) => {
            Some(hour + 12)
        }
        _ => None,
    }
}

// Accept unambiguous clock spellings only. A bare 2000 is usually a price.
fn clocks(text: &str) -> Vec<(u32, u32)> {
    let text = text.replace('：', ":");
    CLOCK
        .captures_iter(&text)
        .filter_map(|c| clock(&c))
        .collect()
}

fn clock(c: &regex::Captures<'_>) -> Option<(u32, u32)> {
    let field = |key| c.name(key).map_or("", |m| m.as_str());
    match field("word").to_ascii_lowercase().as_str() {
        "noon" => return Some((12, 0)),
        "midnight" => return Some((0, 0)),
        _ => {}
    }
    match field("word_zh") {
        "正午" => return Some((12, 0)),
        "午夜" => return Some((0, 0)),
        _ => {}
    }
    let hour = ["h", "twelve", "compact", "zh"]
        .into_iter()
        .find_map(|key| c.name(key))?
        .as_str();
    let hour = number(hour)?;
    let suffix = format!("{}{}", field("ampm"), field("ap")).to_ascii_lowercase();
    let hour = if suffix.is_empty() {
        period_hour(field("period"), hour)?
    } else if (1..=12).contains(&hour) {
        hour % 12 + if suffix.starts_with('p') { 12 } else { 0 }
    } else {
        return None;
    };
    let minute = if c.name("half").is_some() {
        30
    } else if let Some(quarters) = c.name("quarter") {
        number(quarters.as_str())? * 15
    } else {
        ["m", "minutes", "minute"]
            .into_iter()
            .find_map(|key| c.name(key))
            .map_or(Some(0), |m| number(m.as_str()))?
    };
    Some((hour, minute))
}

/// Whether the buyer named the proposed local time. One message can hold
/// several times, such as a deadline and a wish for an early note. The
/// newest message that names any time replaces the earlier ones.
pub(super) fn supported(
    current: &str,
    recent: &[String],
    vessel: &str,
    proposed: DateTime<FixedOffset>,
) -> bool {
    if proposed.second() != 0 || proposed.nanosecond() != 0 {
        return false;
    }
    let named_now = clocks(current);
    let named = if named_now.is_empty() {
        // A subsequent answer may supply a different missing term. Only
        // consult recent user turns for this vessel, stopping at a new mention.
        let name = vessel.to_lowercase();
        if current.to_lowercase().contains(&name) {
            return false;
        }
        let Some(index) = recent
            .iter()
            .rposition(|s| s.to_lowercase().contains(&name))
        else {
            return false;
        };
        recent[index..]
            .iter()
            .rev()
            .map(|s| clocks(s))
            .find(|times| !times.is_empty())
            .unwrap_or_default()
    } else {
        named_now
    };
    named.contains(&(proposed.hour(), proposed.minute()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delivery_dates_and_prices_cannot_supply_the_clock() {
        for s in [
            "500 MT on Jan 11-12. Long at 2000, target 35.",
            "2027 年 1 月 11 到 12 日在鹿特丹交付 500 吨，开仓价每吨 2000 美元，目标低于 35 美元。",
        ] {
            assert!(clocks(s).is_empty(), "{s}");
        }
        for (s, clock) in [
            ("Friday 3 pm Rotterdam", (15, 0)),
            ("three p.m.", (15, 0)),
            ("下午三点半", (15, 30)),
            ("下午 3 点", (15, 0)),
            ("14：30", (14, 30)),
            ("2027-01-10T14:00:00+08:00 Asia/Singapore", (14, 0)),
            ("Booking 12:10 am", (0, 10)),
            ("1500 hrs", (15, 0)),
            ("noon", (12, 0)),
            ("晚上12点", (0, 0)),
            ("晚上十二点", (0, 0)),
            ("午夜12点", (0, 0)),
            ("午夜", (0, 0)),
            ("正午", (12, 0)),
            ("晚上8点", (20, 0)),
            ("晚上20点", (20, 0)),
            ("今晚九点半", (21, 30)),
            ("晚上两点", (2, 0)),
            ("凌晨12点半", (0, 30)),
            ("早上九点", (9, 0)),
            ("上午十点一刻", (10, 15)),
            ("中午11点半", (11, 30)),
            ("中午12点", (12, 0)),
            ("中午一点", (13, 0)),
            ("下午三点四十五分", (15, 45)),
            ("下午三点零五分", (15, 5)),
            ("下午3点45分", (15, 45)),
            ("二十点", (20, 0)),
            ("二十三点十分", (23, 10)),
            ("十五点", (15, 0)),
        ] {
            assert_eq!(clocks(s), [clock], "{s}");
        }
    }
    #[test]
    fn a_contradictory_period_is_not_a_clock() {
        for s in ["上午12点", "上午15点", "中午8点", "下午0点"] {
            assert!(clocks(s).is_empty(), "{s}");
        }
    }

    #[test]
    fn a_deadline_can_stand_beside_another_time_in_the_same_message() {
        let text = "Aurora closes at 3 pm. Send me a note at 9 am too.";
        let at = |clock: &str| format!("2027-01-08T{clock}:00Z").parse().unwrap();
        assert!(supported(text, &[], "Aurora", at("15:00")));
        assert!(!supported(text, &[], "Aurora", at("16:00")));
    }

    #[test]
    fn an_early_reminder_never_supplies_or_changes_an_explicit_booking_clock() {
        let cutoff = "2027-01-08T14:30:00Z".parse().unwrap();
        for clock in [
            "2027-01-08T14:30:00Z UTC",
            "2027-01-08T14:30Z",
            "2027-01-08 14:30 UTC",
            "14:30UTC",
        ] {
            for lead in ["Give me 24 hours’ notice.", "请提前 24 小时提醒我。"] {
                assert!(supported(
                    &format!("Aurora {clock}. {lead}"),
                    &[],
                    "Aurora",
                    cutoff
                ));
                assert!(!supported(lead, &[], "Aurora", cutoff));
            }
        }
        assert!(clocks("2027-01-08T14:30:45Z").is_empty());
    }

    #[test]
    fn corrections_override_earlier_times_and_other_vessels_do_not_supply_them() {
        let recent = vec!["Aurora closes at 3 PM".into()];
        let cutoff = "2027-01-08T15:00:00+01:00".parse().unwrap();
        assert!(supported("Index A", &recent, "Aurora", cutoff));
        assert!(!supported("Actually 4 pm", &recent, "Aurora", cutoff));
        assert!(!supported("Index A", &recent, "Lyra", cutoff));
        assert!(!supported(
            "New booking for Aurora",
            &recent,
            "Aurora",
            cutoff
        ));
    }
}
