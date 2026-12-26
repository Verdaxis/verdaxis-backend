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
    |(?P<period>上午|下午|晚上|中午|凌晨|早上)?\s*(?P<zh>[01]?[0-9]|2[0-3]|十二|十一|十|[一二两三四五六七八九])\s*[点時时](?:(?P<half>半)|(?P<minute>[0-5]?[0-9])分?)?"
).expect("booking clock")
});

// Accept unambiguous clock spellings only. A bare 2000 is usually a price.
fn latest_clock(text: &str) -> Option<(u32, u32)> {
    let text = text.replace('：', ":");
    let c = CLOCK.captures_iter(&text).last()?;
    if let Some(word) = c.name("word") {
        return Some((
            if word.as_str().eq_ignore_ascii_case("noon") {
                12
            } else {
                0
            },
            0,
        ));
    }
    let field = |key| c.name(key).map(|m| m.as_str()).unwrap_or("");
    let hour = ["h", "twelve", "compact", "zh"]
        .into_iter()
        .find_map(|key| c.name(key))?
        .as_str();
    let mut hour = match hour.to_ascii_lowercase().as_str() {
        "one" | "一" => 1,
        "two" | "二" | "两" => 2,
        "three" | "三" => 3,
        "four" | "四" => 4,
        "five" | "五" => 5,
        "six" | "六" => 6,
        "seven" | "七" => 7,
        "eight" | "八" => 8,
        "nine" | "九" => 9,
        "ten" | "十" => 10,
        "eleven" | "十一" => 11,
        "twelve" | "十二" => 12,
        n => n.parse().ok()?,
    };
    let suffix = format!("{}{}", field("ampm"), field("ap")).to_ascii_lowercase();
    let period = field("period");
    if !suffix.is_empty() || !period.is_empty() {
        if hour == 0 || hour > 12 {
            return None;
        }
        let pm = suffix.starts_with('p') || matches!(period, "下午" | "晚上" | "中午");
        hour = hour % 12 + if pm { 12 } else { 0 };
    }
    let minute = if c.name("half").is_some() {
        30
    } else {
        ["m", "minutes", "minute"]
            .into_iter()
            .find_map(|key| field(key).parse().ok())
            .unwrap_or(0)
    };
    Some((hour, minute))
}

pub(super) fn supported(
    current: &str,
    recent: &[String],
    vessel: &str,
    proposed: DateTime<FixedOffset>,
) -> bool {
    if proposed.second() != 0 || proposed.nanosecond() != 0 {
        return false;
    }
    let clock = latest_clock(current).or_else(|| {
        // A subsequent answer may supply a different missing term. Only
        // consult recent user turns for this vessel, stopping at a new mention.
        let name = vessel.to_lowercase();
        let index = recent
            .iter()
            .rposition(|s| s.to_lowercase().contains(&name))?;
        if current.to_lowercase().contains(&name) {
            return None;
        }
        recent[index..].iter().rev().find_map(|s| latest_clock(s))
    });
    clock == Some((proposed.hour(), proposed.minute()))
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
            assert_eq!(latest_clock(s), None);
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
        ] {
            assert_eq!(latest_clock(s), Some(clock), "{s}");
        }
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
        assert_eq!(latest_clock("2027-01-08T14:30:45Z"), None);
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
