//! A booking request can be complete in one message or in a short exchange.
//! Resolve only unambiguous physical reminders here. Unstructured requests
//! still have the normal tool path, including the matched-hedge conversation.
use super::{HistoryEvent, LoopOutcome, contains_cjk, port_voyage};
use crate::{
    ApiError, MarketPolicy,
    desk::{
        amounts, fuel_names, is_bounded_text,
        tools::{ToolContext, ToolName},
        watches::chat,
    },
};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::LazyLock;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    vessel: String,
    port: String,
    product: String,
    delivery_window: String,
    quantity_mt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    heads_up_hours: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cutoff_at: Option<DateTime<FixedOffset>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
}

pub(super) struct Prompt {
    plan: Plan,
    draft_id: Option<Uuid>,
    zh: bool,
}

impl Prompt {
    pub(super) fn from_event(event: &HistoryEvent) -> Option<Self> {
        if !event.adjacent
            || event.kind != "assistant_turn"
            || event.content["guard"]["replaced"] != false
            || !event.content["stopped"].is_null()
            || event.content["interrupted"] == true
        {
            return None;
        }
        let zh = contains_cjk(event.content["reply"].as_str()?);
        match event.evidence_cards.as_array()?.as_slice() {
            [] => {
                let [proof] = event.evidence_tools.as_array()?.as_slice() else {
                    return None;
                };
                if proof["input_source"] != "buyer_booking_terms" {
                    return None;
                }
                let plan = serde_json::from_value(proof["booking_terms"].clone()).ok()?;
                Some(Self {
                    plan,
                    draft_id: None,
                    zh,
                })
            }
            [card]
                if card["artifact_type"] == "voyage_draft"
                    && card["terms"]["objective"] == "physical" =>
            {
                let mut terms = card["terms"].clone();
                terms.as_object_mut()?.remove("objective");
                let mut plan: Plan = serde_json::from_value(terms).ok()?;
                // Draft cards store an absolute instant; a correction preserves its local clock.
                let zone = plan.timezone.as_ref()?.parse::<Tz>().ok()?;
                plan.cutoff_at = Some(plan.cutoff_at?.with_timezone(&zone).fixed_offset());
                let draft_id = Some(Uuid::deserialize(&card["artifact_id"]).ok()?);
                Some(Self { plan, draft_id, zh })
            }
            _ => None,
        }
    }
}

static OPENING: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
    r"(?i)^(?:please )?(?:remind me to (?:book|stem|order)|set (?:a )?booking reminder for|save a reminder for) (?P<qty>[\d.,]+)\s*(?:mt|(?:metric )?tonnes?)(?: of)? (?P<product>.+?) for (?P<vessel>.+?) (?:in|at) (?P<port>.+?) (?:for|on|delivery|delivered on) (?P<delivery>.+)$",
    r"(?i)^(?:please )?(?:remind me to book|set (?:a )?booking reminder for) (?P<vessel>.+?)(?: needs|:|,)\s*(?P<qty>[\d.,]+)\s*(?:mt|(?:metric )?tonnes?)(?: of)? (?P<product>.+?) (?:in|at) (?P<port>.+?) (?:for|on|delivery) (?P<delivery>.+)$",
    r"^(?:请)?提醒我(?:为|给)\s*(?P<vessel>.+?)\s*在\s*(?P<port>.+?)\s*(?:预订|订购|加注)\s*(?P<qty>[\d.,]+)\s*(?:公吨|吨|MT)\s*(?P<product>.+?)\s*[,，]\s*(?:交付日期|交付|到货日期|供油日期)(?:为|是)?\s*(?P<delivery>.+)$",
].into_iter().map(|p|Regex::new(p).unwrap()).collect()
});

static LEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"(?i)^(?:(?:give me |with |remind me |make it |change (?:that|it) to )?(?P<n>[0-9]{1,3}|one|a|two|three|six|twelve|twenty[- ]four) ",
    r"(?P<unit>hours?|hrs?|days?)(?:[’']? notice| before(?: booking closes)?| early| in advance)",
    r"|(?:请)?提前\s*(?P<cn>\d{1,3}|一|两|二|三|六|十二)\s*(?P<cn_unit>小时|天)提醒(?:我)?)$"
)).unwrap()
});

static CLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"(?i)^(?:(?:actually,? |make (?:that|it) )?(?:(?:booking )?(?:closes?|deadline|cut-?off)(?: is)?(?: at| on)? |book by |",
    r"(?:预订|订舱|订油)?截止(?:时间)?(?:为|是)?\s*))?",
    r"(?P<date>\d{4}-\d{2}-\d{2}|\d{1,2} [a-z]+ \d{4}|[a-z]+ \d{1,2},? \d{4})",
    r"(?:t| (?:at )?)(?P<hour>\d{1,2})(?::(?P<minute>\d{2})(?::00)?)?\s*(?P<ampm>am|pm)?",
    r"\s*(?P<zone>z|utc|gmt|[a-z_]+/[a-z_/]+|[a-z ]+ time|[\p{Han}]{2,8}时间)$"
)).unwrap()
});
static UNRELATED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"(?i)\b(?:hedged?|swap|index|spread|bid|offer|quote|limit|sell|buy now|price|paper|contract|per tonne|per mt)\b",
    r"|[$€£]|套保|对冲|掉期|报价|价差|买单|卖单|价格"
)).unwrap()
});
static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.\s+|[;；。]\s*").unwrap());
static CHANGE_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)^(?:(?:actually,? )?(?:make (?:it|that) |change (?:that|it|the volume) to )|(?:改成|改为)\s*)([\d.,]+)\s*(?:mt|(?:metric )?tonnes?|公?吨)$"
).unwrap()
});

fn day(text: &str) -> Option<NaiveDate> {
    let normalized = text.replace(',', "");
    ["%Y-%m-%d", "%d %b %Y", "%d %B %Y", "%b %d %Y", "%B %d %Y"]
        .into_iter()
        .find_map(|f| NaiveDate::parse_from_str(&normalized, f).ok())
}

fn quantity(text: &str) -> Option<String> {
    static QUANTITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:0|[1-9][0-9]{0,5}|[1-9][0-9]{0,2},[0-9]{3})(?:\.[0-9]{1,6})?$").unwrap()
    });
    if !QUANTITY.is_match(text) {
        return None;
    }
    let parsed = amounts::parse_exact(&text.replace(',', ""))?;
    (parsed > rust_decimal::Decimal::ZERO && parsed <= amounts::MAX_QUANTITY_MT)
        .then(|| amounts::plain_text(parsed))
}

fn heads_up(text: &str) -> Option<u16> {
    let m = LEAD.captures(text)?;
    let count = m
        .name("n")
        .or_else(|| m.name("cn"))?
        .as_str()
        .to_lowercase();
    let n: u16 = match count.as_str() {
        "a" | "one" | "一" => 1,
        "two" | "二" | "两" => 2,
        "three" | "三" => 3,
        "six" | "六" => 6,
        "twelve" | "十二" => 12,
        "twenty-four" | "twenty four" => 24,
        d => d.parse().ok()?,
    };
    let unit = m
        .name("unit")
        .or_else(|| m.name("cn_unit"))?
        .as_str()
        .to_lowercase();
    let hours = if unit.starts_with("day") || unit == "天" {
        24 * n
    } else {
        n
    };
    (1..=168).contains(&hours).then_some(hours)
}

fn opening(policy: &MarketPolicy, text: &str) -> Option<Plan> {
    let m = OPENING.iter().find_map(|p| p.captures(text))?;
    let vessel = m["vessel"].trim();
    if !is_bounded_text(vessel, 120)
        || !vessel
            .chars()
            .all(|ch| ch.is_alphanumeric() || " .-'’".contains(ch))
    {
        return None;
    }
    // Resolve only literal grade and point names. No free text from a
    // model, supplier, profile, or earlier saved order supplies these.
    let point = policy.points.iter().find(|p| {
        p.name.eq_ignore_ascii_case(&m["port"])
            || port_voyage::aliases(&p.name).contains(&&m["port"])
    })?;
    let grade = m["product"].to_lowercase().replace([' ', '_', '-'], "");
    let product = policy.products.iter().find(|p| {
        p.name.to_lowercase().replace([' ', '-'], "") == grade
            || fuel_names::chinese(&p.code).is_some_and(|cn| cn == &m["product"])
    })?;
    let window = m["delivery"].trim().to_owned();
    let delivery_window = if let Some(date) = day(&window) {
        date.to_string()
    } else if crate::market::windows::is_canonical_window(&window.to_ascii_uppercase()) {
        window.to_ascii_uppercase()
    } else {
        return None;
    };
    Some(Plan {
        vessel: vessel.to_owned(),
        port: point.name.clone(),
        product: product.name.clone(),
        delivery_window,
        quantity_mt: quantity(&m["qty"])?,
        heads_up_hours: None,
        cutoff_at: None,
        timezone: None,
    })
}

fn deadline(policy: &MarketPolicy, text: &str) -> Option<(DateTime<FixedOffset>, String)> {
    let m = CLOCK.captures(text)?;
    let mut hour = m["hour"].parse::<u32>().ok()?;
    let minute = match m.name("minute") {
        Some(v) => v.as_str().parse::<u32>().ok()?,
        None if m.name("ampm").is_some() => 0,
        _ => return None,
    };
    if let Some(half) = m.name("ampm") {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12
            + if half.as_str().eq_ignore_ascii_case("pm") {
                12
            } else {
                0
            };
    }
    let clock = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let zone = m["zone"].trim();
    let timezone = match zone.to_ascii_lowercase().as_str() {
        "utc" | "gmt" | "z" => "UTC".to_owned(),
        z if z.ends_with(" time") || z.ends_with("时间") => {
            let name = z.trim_end_matches(" time").trim_end_matches("时间");
            policy
                .points
                .iter()
                .find(|p| {
                    p.name.eq_ignore_ascii_case(name)
                        || port_voyage::aliases(&p.name).contains(&name)
                })?
                .timezone
                .clone()
        }
        _ => zone.to_owned(),
    };
    let at = day(&m["date"])?.and_time(clock);
    let local = timezone
        .parse::<Tz>()
        .ok()?
        .from_local_datetime(&at)
        .single()?;
    Some((local.fixed_offset(), timezone))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missing {
    Clock,
    Future,
    BeforeDelivery,
    Lead,
}

impl Missing {
    fn ask(self, zh: bool) -> String {
        match (self,zh) {
            (Self::Clock,false)=>"When does booking close? Include the date, time and time zone.",
            (Self::Clock,true)=>"预订什么时候截止？请告诉我日期、时间和时区。",
            (Self::Future,false)=>"That booking deadline has passed. What’s the new date, time and time zone?",
            (Self::Future,true)=>"这个预订时间已过。新的截止日期、时间和时区是什么？",
            (Self::BeforeDelivery,false)=>"That’s after delivery. When does booking close? Include the date, time and time zone.",
            (Self::BeforeDelivery,true)=>"截止时间晚于交付日期。请核对预订截止日期、时间和时区。",
            (Self::Lead,false)=>"How much notice would you like? Pick 1 to 168 hours, or just the usual 30 minutes.",
            (Self::Lead,true)=>"想提前多久收到提醒？可选 1 到 168 小时，或只保留默认的提前 30 分钟提醒。",
        }.to_owned()
    }
}

impl Plan {
    fn question(mut self, zh: bool, missing: Missing) -> (String, LoopOutcome) {
        // Never retain a rejected instant for a later short correction.
        if missing != Missing::Lead {
            self.cutoff_at = None;
            self.timezone = None;
        }
        (
            missing.ask(zh),
            LoopOutcome {
                evidence: vec![json!({"input_source":"buyer_booking_terms","booking_terms":self})],
                ..LoopOutcome::default()
            },
        )
    }

    fn missing(&self, now: DateTime<Utc>) -> Option<Missing> {
        let Some(at) = self.cutoff_at else {
            return Some(Missing::Clock);
        };
        if at <= now {
            return Some(Missing::Future);
        }
        if day(&self.delivery_window).is_some_and(|d| at.date_naive() > d) {
            return Some(Missing::BeforeDelivery);
        }
        None
    }

    fn input(&self) -> Option<chat::DraftVoyage> {
        let mut terms = json!(self);
        terms["objective"] = json!("physical");
        terms["cutoff_at"] = json!(self.cutoff_at?.to_rfc3339_opts(SecondsFormat::Secs, true));
        serde_json::from_value(terms).ok()
    }
}

fn interpret(
    policy: &MarketPolicy,
    previous: Option<&Prompt>,
    text: &str,
) -> Option<(Prompt, Option<Missing>)> {
    if text.len() > 1000 || UNRELATED.is_match(text) {
        return None;
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.trim_end_matches(['.', '。', '!', '！']).trim_end();
    let mut parts = SEPARATOR.split(text).peekable();
    let first = parts.peek()?.trim();
    let mut prompt = if let Some(plan) = opening(policy, first) {
        parts.next();
        Prompt {
            plan,
            draft_id: None,
            zh: contains_cjk(first),
        }
    } else {
        let prior = previous?;
        Prompt {
            plan: prior.plan.clone(),
            draft_id: prior.draft_id,
            zh: prior.zh || contains_cjk(text),
        }
    };
    let mut lead = false;
    let mut size = false;
    let mut clock = false;
    let mut error = None;
    for part in parts {
        let part = part.trim();
        if let Some(m) = CHANGE_SIZE.captures(part) {
            if size {
                return None;
            }
            size = true;
            prompt.plan.quantity_mt = quantity(&m[1])?;
        } else if LEAD.is_match(part)
            || matches!(
                part.to_ascii_lowercase().as_str(),
                "just 30 minutes"
                    | "just the usual 30 minutes"
                    | "30 minutes"
                    | "只提前30分钟"
                    | "只提前 30 分钟"
            )
        {
            if lead {
                return None;
            }
            lead = true;
            prompt.plan.heads_up_hours = heads_up(part);
            if prompt.plan.heads_up_hours.is_none() && LEAD.is_match(part) {
                error = Some(Missing::Lead);
            }
        } else if let Some((at, zone)) = deadline(policy, part) {
            if clock {
                return None;
            }
            clock = true;
            prompt.plan.cutoff_at = Some(at);
            prompt.plan.timezone = Some(zone);
        } else if CLOCK.is_match(part) {
            if clock {
                return None;
            }
            clock = true;
            prompt.plan.cutoff_at = None;
            prompt.plan.timezone = None;
        } else {
            return None;
        }
    }
    Some((prompt, error))
}

pub(super) const REVIEW: (&str, &str) = ("Does this timing work for you?", "这样提醒你可以吗？");

async fn saved(ctx: &ToolContext, id: Uuid) -> Result<bool, ApiError> {
    let actor = ctx.actor;
    crate::run_admitted(&ctx.app, move |conn| {
        Box::pin(async move {
            sqlx::query_scalar(
                "SELECT EXISTS(
            SELECT FROM public.desk_watch_commands WHERE user_id=$1
              AND organization_id=$2 AND command_id=$3 AND operation='create'
        )",
            )
            .bind(actor.user_id)
            .bind(actor.organization_id)
            .bind(id)
            .fetch_one(conn)
            .await
            .map_err(|_| ApiError::database())
        })
    })
    .await
}

pub(super) async fn typed(
    ctx: &ToolContext,
    previous: Option<&Prompt>,
) -> Result<Option<(String, LoopOutcome)>, ApiError> {
    if !ctx.app.config.phase2.desk.physical_voyages_enabled
        || ctx.untrusted_input
        || !ToolName::DraftVoyage.available_for(ctx)
    {
        return Ok(None);
    }
    let Some((prompt, error)) = interpret(&ctx.app.policy, previous, &ctx.source_text) else {
        return Ok(None);
    };
    let Prompt { plan, zh, draft_id } = prompt;
    if let Some(id) = draft_id
        && saved(ctx, id).await?
    {
        return Ok(Some((if zh {
            "这个提醒已保存。要更改安排，请先打开原提醒。"
        } else {
            "You already saved this reminder. Open it to review the schedule before changing it."
        }.to_owned(),LoopOutcome::default())));
    }
    if let Some(missing) = error.or_else(|| plan.missing(ctx.now)) {
        return Ok(Some(plan.question(zh, missing)));
    }
    let Some(input) = plan.input() else {
        return Ok(None);
    };
    let Ok(output) = chat::draft_voyage(ctx, input).await else {
        return Ok(Some(plan.question(zh, Missing::Clock)));
    };
    Ok(Some((
        (if zh { REVIEW.1 } else { REVIEW.0 }).to_owned(),
        LoopOutcome {
            tool_names: vec![ToolName::DraftVoyage.as_str().to_owned()],
            artifacts: output.artifacts,
            ..LoopOutcome::default()
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn policy() -> MarketPolicy {
        serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap()
    }

    const STEM: &str =
        "Remind me to book 500 MT of Bio Methanol for Aurora in Rotterdam for 2027-03-31.";
    const CUTOFF: &str = "Booking closes at 2027-03-30 14:30 UTC.";
    fn now() -> DateTime<Utc> {
        "2027-03-20T12:30:00Z".parse().unwrap()
    }

    #[test]
    fn asks_for_one_booking_clock_then_keeps_a_correction_separate_from_the_hedge_path() {
        let policy = policy();
        let open = format!("{STEM} Give me 24 hours’ notice.");
        let (prompt, err) = interpret(&policy, None, &open).unwrap();
        assert_eq!(err, None);
        assert_eq!(prompt.plan.missing(now()), Some(Missing::Clock));
        assert_eq!(prompt.plan.heads_up_hours, Some(24));
        let (prompt, _) = interpret(&policy, Some(&prompt), CUTOFF).unwrap();
        assert!(prompt.plan.input().is_some());
        assert!(prompt.plan.missing(now()).is_none());
        assert_eq!(prompt.plan.delivery_window, "2027-03-31");
        for s in ["Actually, make that 1,234.5 MT.", "改成 1,234.50 吨。"] {
            let (change, _) = interpret(&policy, Some(&prompt), s).unwrap();
            assert_eq!(change.plan.quantity_mt, "1234.5");
            assert_eq!(change.plan.cutoff_at, prompt.plan.cutoff_at);
        }
        for text in [
            "make that 4,5 MT",
            "cancel",
            "yes",
            "save",
            "buy 500 MT",
            "make it 800 MT. Hedge at $900",
            "报价",
            "12.5",
            "SPOT",
        ] {
            assert!(interpret(&policy, Some(&prompt), text).is_none(), "{text}");
        }
        for tail in [
            " I’m hedged.",
            " Long swap at 2000.",
            " Give me the cheapest quote.",
            " Do this for another ship too.",
        ] {
            assert!(
                interpret(&policy, None, &format!("{open}{tail}")).is_none(),
                "{tail}"
            );
        }
    }

    #[test]
    fn booking_deadline_observes_the_named_zone_even_at_clock_changes() {
        let p = policy();
        for s in [
            "2027-03-28 02:15 Europe/Amsterdam",
            "2027-10-31 02:30 Rotterdam time",
            "2027-02-29 12:00 UTC",
            "2027-03-04 12 UTC",
            "2027-03-04 13:00 pm UTC",
            "2027-03-04 11:00 CST",
            "2027-03-04 11:00",
        ] {
            assert!(deadline(&p, s).is_none(), "{s}");
        }
        for (s, expected) in [
            ("2027-01-15 11:30 Rotterdam time", "2027-01-15T10:30:00Z"),
            (
                "30 March 2027 at 12am Rotterdam time",
                "2027-03-29T22:00:00Z",
            ),
            (
                "March 31, 2027 12 pm Singapore time",
                "2027-03-31T04:00:00Z",
            ),
            ("2027-03-30T14:30:00Z", "2027-03-30T14:30:00Z"),
        ] {
            let (at, _) = deadline(&p, s).unwrap_or_else(|| panic!("{s}"));
            assert_eq!(at.to_utc(), expected.parse::<DateTime<Utc>>().unwrap());
        }
        for (s, missing) in [
            ("2027-03-01 11:30 UTC", Missing::Future),
            ("2027-04-01 11:30 UTC", Missing::BeforeDelivery),
        ] {
            let (prompt, _) = interpret(&p, None, &format!("{STEM} {s}")).unwrap();
            assert_eq!(prompt.plan.missing(now()), Some(missing));
        }
    }

    #[test]
    fn physical_booking_has_no_implicit_target_cover_or_heads_up() {
        let p = policy();
        let (a, err) = interpret(&p, None, &format!("{STEM} {CUTOFF}")).unwrap();
        assert_eq!(err, None);
        let (b,err)=interpret(&p,None,"提醒我为 Aurora 在鹿特丹预订 500 吨生物甲醇，交付日期 2027-03-31。预订截止时间为 2027-03-30 14:30 UTC。").unwrap();
        assert_eq!(err, None);
        assert!(b.zh);
        assert_eq!(json!(a.plan), json!(b.plan));
        assert!(a.plan.input().is_some());
        assert_eq!(a.plan.heads_up_hours, None);
        for (notice, expect) in [
            ("one day before", 24),
            ("give me twenty-four hours' notice", 24),
            ("提前两天提醒我", 48),
            ("168 hours early", 168),
        ] {
            assert_eq!(heads_up(notice), Some(expect), "{notice}");
        }
        for s in ["0 hours early", "8 days before", "提前 169 小时提醒我"] {
            let (_, error) = interpret(&p, Some(&a), s).unwrap();
            assert_eq!(error, Some(Missing::Lead));
        }
    }
}
