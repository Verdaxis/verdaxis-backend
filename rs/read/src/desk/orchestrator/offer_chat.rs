//! A request about filling a saved stem has stricter terms than a generic
//! market alert. Preserve the buyer's size, comparison and booking deadline.
use super::{DeskArtifact, HistoryEvent, LoopOutcome, annual::grouped, contains_cjk, port_voyage};
use crate::{
    ApiError, MarketPolicy,
    desk::{
        amounts, is_bounded_text, profile,
        tools::ToolContext,
        triggers::physical_offer::{self, Candidate, Terms},
    },
};
use regex::Regex;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::LazyLock;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    vessel: Option<String>,
    quantity_mt: Option<String>,
    fuel: Option<String>,
    port: Option<String>,
    comparator: String,
    target: String,
    zh: bool,
    #[serde(default)]
    check_size: bool,
}

pub(super) struct Prompt(Request);

impl Prompt {
    pub(super) fn from_event(e: &HistoryEvent) -> Option<Self> {
        if !e.adjacent
            || e.kind != "assistant_turn"
            || e.content["guard"]["replaced"] != false
            || e.content["interrupted"] == true
            || !e.content["stopped"].is_null()
            || !e.evidence_cards.as_array()?.is_empty()
        {
            return None;
        }
        let [proof] = e.evidence_tools.as_array()?.as_slice() else {
            return None;
        };
        if proof["input_source"] != "buyer_offer_request" {
            return None;
        }
        serde_json::from_value(proof["offer_request"].clone())
            .ok()
            .map(Self)
    }
}

static ASK: LazyLock<Regex> = LazyLock::new(|| {
    // Keep “remind me to book” and “remind me to order” on the booking path.
    Regex::new(concat!(
        r"^(?:(?:can|could|would) you )?(?:please )?(?:",
        r"remind me(?: once)? (?:if|when|as soon as) |",
        r"(?:let me know|give me a heads[ -]up|keep me posted|keep an eye out for|",
        r"ping me|alert me|notify me|tell me|watch|",
        r"set (?:a |an )?(?:one[- ]time )?(?:price |offer )?alert)",
        r"(?: once)? (?:(?:if|when|as soon as) )?)"
    ))
    .unwrap()
});

static ASK_LAST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:if|when|as soon as) (?P<terms>.+?),? (?:please )?",
        r"(?:let me know|ping me|notify me|tell me|alert me|give me a heads[ -]up)(?: once)?$"
    ))
    .unwrap()
});

static ZH_ASK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:的话|就|时)?[,，]?\s*(?:请|麻烦)?(?:提醒|通知|告诉)我(?:一次)?$").unwrap()
});

// Remove only complete supply phrases. Arbitrary remaining words must
// still match a saved vessel, its product or the named port exactly.
static COVER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:(?:i|we|you|anyone|someone|one seller|one supplier) can (?:get|buy|cover|supply)|you see|",
        r"(?:for )?(?:one|a single) (?:spot )?(?:offer|ask) (?:for|covers)|",
        r"(?:(?:there is|there['’]s) )?(?:an offer|a spot offer|the offer|the price|enough) for|for) "
    )).unwrap()
});

static LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?P<op>at or below|at or under|at most|no more than|less than|under|below|at|<=|≤|<|不高于|至多|不超过|低于|小于)",
        r"\s*(?:每公?吨\s*)?(?:usd\s*)?\$?\s*(?P<price>[0-9,.]+)\s*(?:usd|dollars?|美元)?",
        r"(?:\s*(?:/|per |a |每)\s*(?:mt|t|(?:metric )?tonne|metric ton|公?吨))?",
        r"(?P<inclusive> or (?:less|lower|below|better))?$"
    )).unwrap()
});

static SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:all of the |all |the full |a full |my full |the entire |one |a )?",
        r"(?P<size>[0-9.,]+)\s*[-‐‑–]?\s*(?:mt|t|(?:metric )?tonnes?|metric tons?)",
        r"(?: (?:spot )?(?:lot|offer|ask|stem))?(?: of (?P<fuel>.+?))?",
        r"(?: (?:in|at) (?P<port>.+?))?(?: (?:comes in )?for (?P<name>.+))?$"
    ))
    .unwrap()
});

static VESSEL_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?P<name>.+?)(?:['’]s(?: full)?| needs| can get| can buy| can cover) ",
        r"(?P<size>[0-9.,]+)\s*(?:mt|t|(?:metric )?tonnes?|metric tons?)(?: of (?P<fuel>.+?))?$"
    ))
    .unwrap()
});

static ZH_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:(?:为|给)?\s*(?P<name>.+?)(?:在(?P<port>.+?))?(?:所需)?的\s*)?",
        r"(?P<size>[0-9.,]+)\s*(?:公?吨|mt|t)(?:的)?(?P<fuel>.*?)$"
    ))
    .unwrap()
});

// Recognize more restrictions than we can safely parse. In particular,
// tons without “metric” and numbers in words still rule out a size-free
// alert. An ordinary quote such as “USD 950 per tonne” has no quantity.
static SHIPMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:(?:whole|full|entire) (?:lot|stem|amount|quantity|booking|requirement)|",
        r"booking (?:closes|deadline|cut[ -]?off)|saved voyage|enough for|cut[ -]?off|deadline|before|until|through|",
        r"by (?:today|tomorrow|next|mon|tue|wed|thu|fri|sat|sun)\w*|",
        r"(?:single|one) (?:spot )?(?:offer|ask|supplier|seller|lot)|",
        r"(?:[0-9,.]+|hundred|thousand)\s*[-‐‑–]?\s*(?:mt|t|(?:metric )?ton(?:ne)?s?))\b",
        r"|截止|整批|足量|单笔|一笔|(?:[0-9零一二三四五六七八九十百千万两])\s*(?:公?吨|mt)"
    )).unwrap()
});

/// Generic price_below triggers are inclusive, indefinite, best-price
/// alerts. Never fall back to one when the buyer requested a specific lot.
pub(in crate::desk) fn size_or_deadline(text: &str) -> bool {
    SHIPMENT.is_match(text)
}

fn decimal(value: &str, maximum: Decimal) -> Option<String> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:0|[1-9][0-9]{0,5}|[1-9][0-9]{0,2},[0-9]{3})(?:\.[0-9]{1,2})?$").unwrap()
    });
    NUMBER.is_match(value).then_some(())?;
    amounts::parse_bounded(&value.replace(',', ""), Decimal::ZERO, maximum).map(amounts::plain_text)
}

fn bounded(s: &str) -> Option<String> {
    let s = s.trim();
    (is_bounded_text(s, 120)
        && s.chars()
            .all(|c| c.is_alphanumeric() || " .-'’".contains(c)))
    .then(|| s.to_owned())
}

fn strip<'s>(s: &'s str, parts: &[&str], prefix: bool) -> &'s str {
    parts
        .iter()
        .find_map(|p| {
            if prefix {
                s.strip_prefix(p)
            } else {
                s.strip_suffix(p)
            }
        })
        .unwrap_or(s)
        .trim()
}

fn request(raw: &str, zh: bool) -> Option<Request> {
    let raw = strip(
        raw,
        &[
            "before booking closes",
            "until booking closes",
            "until the booking deadline",
            "before the booking deadline",
            "until the booking cutoff",
            "before the booking cutoff",
            "until booking cutoff",
            "before booking cutoff",
            "excluding delivery costs",
            "before delivery costs",
            "预订截止前",
        ],
        false,
    )
    .trim_end_matches([',', '，'])
    .trim_end();
    let cap = LIMIT.captures(raw)?;
    let mut before = raw[..cap.get(0)?.start()].trim_end();
    if !zh && !raw[..cap.get(0)?.start()].ends_with(' ') {
        return None;
    }
    let comparator = match (&cap["op"], cap.name("inclusive").is_some()) {
        ("at", true)
        | (
            "at or below" | "at or under" | "at most" | "no more than" | "<=" | "≤" | "不高于"
            | "至多" | "不超过",
            false,
        ) => "lte",
        ("<" | "under" | "below" | "less than" | "小于" | "低于", false) => "lt",
        _ => return None,
    };
    let target = decimal(&cap["price"], amounts::MAX_PRICE_USD)?;
    if comparator == "lt" && target == "0.01" {
        return None;
    }
    // Price qualifiers can precede the comparison in either language.
    // Keep them separate from the vessel, product and delivery point.
    before = strip(before, &[" for", "每公吨", "每吨"], false);
    if !zh && let Some(prefix) = COVER.find(before) {
        before = &before[prefix.end()..];
    }
    before = strip(
        before,
        &[
            " comes in",
            " gets",
            " drops",
            " falls",
            " goes",
            "’s price",
            "'s price",
            " is",
            "的现货价格",
            "现货价格",
            "的现货报价",
            "的报价",
            "现货报价",
            "的单价",
            "的价格",
            "报价",
            "单价",
            "价格",
        ],
        false,
    );
    let mut request = Request {
        vessel: None,
        port: None,
        fuel: None,
        quantity_mt: None,
        comparator: comparator.into(),
        target,
        zh,
        check_size: false,
    };
    if !zh {
        (before, request.port) = with_port(before)?;
    }
    if let Some(caps) = if zh {
        ZH_SIZE.captures(before)
    } else {
        SIZE.captures(before)
            .or_else(|| VESSEL_SIZE.captures(before))
    } {
        request.quantity_mt = Some(decimal(&caps["size"], amounts::MAX_QUANTITY_MT)?);
        if let Some(port) = caps.name("port") {
            if request.port.is_some() {
                return None;
            }
            request.port = Some(bounded(port.as_str())?);
        }
        if let Some(grade) = caps
            .name("fuel")
            .map(|v| v.as_str().trim())
            .filter(|s| !s.is_empty())
        {
            request.fuel = Some(bounded(grade)?);
        }
        if let Some(name) = caps.name("name") {
            request.vessel = Some(bounded(name.as_str())?)
        }
    } else {
        let name = strip(
            before,
            &[
                "the full stem for ",
                "the whole stem for ",
                "the whole lot for ",
                "the full lot for ",
                "the full quantity for ",
                "the full amount for ",
                "my saved voyage for ",
            ],
            true,
        );
        if size_or_deadline(name) {
            return None;
        }
        request.vessel = Some(bounded(name)?);
    }
    Some(request)
}

fn with_port(subject: &str) -> Option<(&str, Option<String>)> {
    if let Some((name, port)) = subject
        .rsplit_once(" in ")
        .or_else(|| subject.rsplit_once(" at "))
        && !port.starts_with("for ")
        && !port.contains(" for ")
    {
        return Some((name.trim(), Some(bounded(port)?)));
    }
    Some((subject, None))
}

fn normalize(text: &str) -> String {
    text.trim()
        .trim_end_matches(['.', '?', '。', '！', '!', '？'])
        .trim_end()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[derive(Debug)]
enum Intent {
    Review(Request),
    Clarify,
}

/// Choose the grammar from how the buyer asks, not from the vessel name.
fn requested_terms(text: &str) -> Option<(&str, bool)> {
    if let Some(prefix) = ASK.find(text) {
        return Some((&text[prefix.end()..], false));
    }
    if let Some(terms) = ASK_LAST.captures(text) {
        return Some((terms.name("terms")?.as_str(), false));
    }
    let suffix = ZH_ASK.find(text)?;
    let base = strip(
        text[..suffix.start()].trim(),
        &[
            "在预订截止前，",
            "预订截止前，",
            "在预订截止前",
            "预订截止前",
        ],
        true,
    );
    Some((strip(base, &["如果", "当"], true), true))
}

fn intent(text: &str, previous: Option<&Prompt>) -> Option<Intent> {
    if text.len() > 800 {
        return None;
    }
    let question = text.trim_end().ends_with(['?', '？']);
    let text = normalize(text);
    if let Some((rest, zh)) = requested_terms(&text) {
        let priced = rest.contains('$')
            || rest.contains("usd")
            || rest.contains("美元")
            || LIMIT.is_match(rest);
        if !priced {
            return None;
        }
        if let Some(plan) = request(rest, zh) {
            return Some(Intent::Review(plan));
        }
        if size_or_deadline(rest) {
            return Some(Intent::Clarify);
        }
        return None;
    }
    let mut plan = previous?.0.clone();
    // One short answer may identify a vessel or a port. Never fold a
    // changed amount, command or new question into the old target.
    static END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:no(?: thanks)?|yes|cancel(?: that)?|stop(?: please)?|save|book it|never ?mind|",
            r"不用了?|取消|保存|停一下|怎么取消|算了)$"
        ))
        .unwrap()
    });
    if plan.check_size && !question {
        // A reply to a size mismatch can restate the exact amount only.
        // Never interpret confirmation words as permission to resize.
        let caps = SIZE.captures(&text).or_else(|| ZH_SIZE.captures(&text))?;
        if ["name", "port", "fuel"]
            .into_iter()
            .any(|k| caps.name(k).is_some_and(|m| !m.as_str().is_empty()))
        {
            return None;
        }
        plan.quantity_mt = Some(decimal(&caps["size"], amounts::MAX_QUANTITY_MT)?);
        plan.check_size = false;
        return Some(Intent::Review(plan));
    }
    if question || size_or_deadline(&text) || END.is_match(&text) {
        return None;
    }
    if plan.vessel.is_none() {
        let subject = strip(&text, &["for ", "it's ", "it’s ", "是"], true);
        let (vessel, port) = with_port(subject)?;
        plan.vessel = Some(bounded(vessel)?);
        if let Some(port) = port {
            if plan.port.as_ref().is_some_and(|prior| prior != &port) {
                return Some(Intent::Clarify);
            }
            plan.port = Some(port);
        }
    } else if plan.port.is_none() {
        plan.port = Some(bounded(strip(&text, &["in ", "at ", "在"], true))?);
    } else {
        return None;
    }
    Some(Intent::Review(plan))
}

fn same_port(policy: &MarketPolicy, value: &str, candidate: &str) -> bool {
    value.eq_ignore_ascii_case(candidate)
        || policy.points.iter().any(|p| {
            p.name.eq_ignore_ascii_case(candidate) && port_voyage::aliases(&p.name).contains(&value)
        })
}

fn label(policy: &MarketPolicy, code: &str, zh: bool) -> String {
    if zh && let Some(name) = port_voyage::fuel_zh(code) {
        return name.into();
    }
    policy
        .products
        .iter()
        .find(|p| p.code == code)
        .map(|p| p.name.as_str())
        .unwrap_or(code)
        .to_owned()
}

fn question(policy: &MarketPolicy, t: &Terms, zh: bool) -> String {
    let quantity = grouped(&t.quantity_mt);
    let amount = grouped(&t.target_usd_per_mt);
    let vessel = &t.vessel;
    let grade = label(policy, &t.market_product, zh);
    let port = &t.delivery_point;
    if zh {
        let port = port_voyage::label(port).unwrap_or(port);
        let op = if t.comparator == "lt" {
            "低于"
        } else {
            "不高于"
        };
        format!(
            "如果{port}一笔{grade}现货卖单可满足 {vessel} 所需的 {quantity} 公吨，且单价{op} {amount} 美元/公吨（不含送船费），要提醒你一次吗？"
        )
    } else {
        let limit = if t.comparator == "lt" {
            format!("below ${amount}/MT")
        } else {
            format!("at ${amount}/MT or less")
        };
        format!(
            "Should I ping you once if a {port} SPOT offer covers all {quantity} MT of {grade} for {vessel} {limit}? That excludes delivery."
        )
    }
}

type Answer = (String, LoopOutcome);

fn ask(zh: bool, en: &str, cn: &str) -> Answer {
    (
        (if zh { cn } else { en }).to_owned(),
        LoopOutcome::default(),
    )
}

fn follow_up(plan: Request, en: &str, cn: &str) -> Answer {
    let (reply, mut result) = ask(plan.zh, en, cn);
    result
        .evidence
        .push(json!({"input_source":"buyer_offer_request","offer_request":plan}));
    (reply, result)
}

fn named<'a>(
    policy: &MarketPolicy,
    choices: &'a [Candidate],
    name: &str,
    port: Option<&str>,
) -> Vec<&'a Candidate> {
    choices
        .iter()
        .filter(|c| {
            c.vessel.trim().to_lowercase() == name
                && port.is_none_or(|p| same_port(policy, p, &c.port))
        })
        .collect()
}

fn requested_fuel(policy: &MarketPolicy, t: &Terms, s: &str) -> bool {
    let norm = |v: &str| v.to_lowercase().replace([' ', '_', '-'], "");
    [
        label(policy, &t.market_product, true),
        label(policy, &t.market_product, false),
        t.market_product.clone(),
    ]
    .into_iter()
    .any(|n| norm(s) == norm(&n))
}

pub(super) async fn typed(
    ctx: &ToolContext,
    previous: Option<&Prompt>,
) -> Result<Option<Answer>, ApiError> {
    if ctx.untrusted_input || !physical_offer::eligible(&ctx.app.config.phase2.desk, ctx.actor) {
        return Ok(None);
    }
    let Some(next) = intent(&ctx.source_text, previous) else {
        return Ok(None);
    };
    let Intent::Review(plan) = next else {
        return Ok(Some(ask(
            contains_cjk(&ctx.source_text),
            "I can watch a single SPOT offer until booking closes. Try “Alert me if one offer covers 500 MT for Aurora below $950 before booking closes.”",
            "我可以在预订截止前关注足量的现货卖单。比如：“如果 Aurora 的 500 公吨现货报价低于每吨 950 美元，提醒我一次。”",
        )));
    };
    let zh = plan.zh;
    if plan.vessel.is_none() {
        return Ok(Some(follow_up(
            plan,
            "Which vessel is this for?",
            "是哪艘船？",
        )));
    }
    let actor = ctx.actor;
    let app = ctx.app.clone();
    let specific =
        plan.quantity_mt.is_some() || size_or_deadline(&ctx.source_text) || previous.is_some();
    let from_question =
        previous.is_some() && requested_terms(&normalize(&ctx.source_text)).is_none();
    crate::run_admitted(&ctx.app, move |conn| {
        Box::pin(async move {
            profile::ensure_not_paused(&mut *conn, &actor).await?;
            let rows = physical_offer::candidates(conn, actor).await?;
            let watch = match select(&app.policy, &rows, &plan, specific, from_question) {
                Selection::Matched(watch) => watch,
                Selection::Question(answer) => return Ok(Some(*answer)),
                Selection::Other => return Ok(None),
            };
            let terms = match physical_offer::draft(
                conn,
                &app,
                actor,
                watch.id,
                &plan.comparator,
                &plan.target,
            )
            .await
            {
                Ok(t)
                    if t.revision == watch.revision
                        && t.expires_at == watch.cutoff_at
                        && t.timezone == watch.timezone
                        && requested_fuel(&app.policy, &t, &watch.product) =>
                {
                    t
                }
                Ok(_) => {
                    return Ok(Some(ask(
                        zh,
                        "That booking changed. Check the saved terms first.",
                        "预订已变更。请先核对已存条款。",
                    )));
                }
                Err(e) if e.status.is_client_error() => {
                    return Ok(Some(ask(
                        zh,
                        "I couldn’t check the booking and market together. Try again in a moment.",
                        "暂时无法同时核对预订和市场，请稍后再试。",
                    )));
                }
                Err(e) => return Err(e),
            };
            if plan
                .fuel
                .as_deref()
                .is_some_and(|fuel| !requested_fuel(&app.policy, &terms, fuel))
            {
                let mut retry = plan;
                retry.vessel = None;
                return Ok(Some(follow_up(
                    retry,
                    "That fuel doesn’t match the booking. Which saved vessel did you mean?",
                    "燃料与已存需求不符。你指的是哪艘船？",
                )));
            }
            let reply = question(&app.policy, &terms, zh);
            let outcome = LoopOutcome {
                evidence: vec![json!({"physical_offer":terms})],
                artifacts: vec![DeskArtifact::PhysicalOfferDraft {
                    artifact_id: Uuid::new_v4(),
                    terms,
                }],
                ..LoopOutcome::default()
            };
            Ok(Some((reply, outcome)))
        })
    })
    .await
}

enum Selection<'a> {
    Matched(&'a Candidate),
    Question(Box<Answer>),
    Other,
}

/// Never silently reduce the buyer's size, carry a different delivery month
/// into SPOT, or select between two active bookings by recency.
fn select<'a>(
    policy: &MarketPolicy,
    rows: &'a [Candidate],
    plan: &Request,
    specific: bool,
    from_question: bool,
) -> Selection<'a> {
    let zh = plan.zh;
    let name = plan.vessel.as_deref().unwrap_or_default();
    let selected = named(policy, rows, name, plan.port.as_deref());
    let question = |answer| Selection::Question(Box::new(answer));
    let [watch] = selected.as_slice() else {
        if selected.is_empty() {
            if !specific {
                return Selection::Other;
            }
            let mut retry = plan.clone();
            if plan.port.is_some() && !named(policy, rows, name, None).is_empty() {
                retry.port = None;
                return question(follow_up(
                    retry,
                    "I have that vessel at another port. Which port should I check?",
                    "这艘船在其他港口有预订。要查看哪个港口？",
                ));
            }
            // Don't mistake unrelated conversation for a vessel name.
            if from_question && name.split_whitespace().count() > 3 {
                return Selection::Other;
            }
            if !rows
                .iter()
                .any(|r| r.delivery_window.eq_ignore_ascii_case("SPOT"))
            {
                return question(ask(
                    zh,
                    "There’s no active SPOT requirement to watch yet. Tell me the vessel, fuel, amount and booking deadline to get started.",
                    "目前没有有效的现货需求。请告诉我船名、燃料、数量和预订截止时间。",
                ));
            }
            retry.vessel = None;
            return question(follow_up(
                retry,
                "I couldn’t match that to an active booking. Which saved vessel should I watch?",
                "没有找到对应的有效预订。要关注哪艘船？",
            ));
        }
        if plan.port.is_none() {
            return question(follow_up(
                plan.clone(),
                "I found more than one booking for that vessel. Which port?",
                "这艘船有多个预订。要关注哪个港口？",
            ));
        }
        return question(ask(
            zh,
            "I found multiple bookings for that vessel at the same port. Check the saved voyages first.",
            "这艘船在该港口有多个有效预订，请先查看已存的航次。",
        ));
    };
    if !watch.delivery_window.eq_ignore_ascii_case("SPOT") {
        return question(ask(
            zh,
            "This booking has a different delivery window. I can only watch full-size SPOT offers.",
            "这个预订的交付期不是现货。目前只能关注足量的现货报价。",
        ));
    }
    if plan
        .quantity_mt
        .as_deref()
        .is_some_and(|s| amounts::parse_exact(s) != amounts::parse_exact(&watch.quantity_mt))
    {
        let qty = grouped(&watch.quantity_mt);
        let mut retry = plan.clone();
        retry.check_size = true;
        return question(follow_up(
            retry,
            &format!(
                "I have {qty} MT saved. If that’s still right, reply “{qty} MT”. For a different amount, replace the booking first."
            ),
            &format!(
                "已存数量为 {qty} 公吨。若仍然适用，请回复“{qty} 公吨”。如有变动，请先更新预订。"
            ),
        ));
    }
    Selection::Matched(watch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(s: &str) -> Request {
        let Some(Intent::Review(p)) = intent(s, None) else {
            panic!("{s}")
        };
        p
    }

    #[test]
    fn one_full_size_offer_distinguishes_strict_from_inclusive_targets() {
        let plan = parsed(
            "Let me know if I can get all 500 MT for Aurora below $950 before booking closes.",
        );
        assert_eq!(plan.vessel.as_deref(), Some("aurora"));
        assert_eq!(plan.quantity_mt.as_deref(), Some("500"));
        assert_eq!(plan.target, "950");
        assert_eq!(plan.comparator, "lt");
        for text in [
            "Alert me once if one offer covers 500 MT for Aurora at $950 or less.",
            "Tell me if the full 500 MT for Aurora comes in at or below $950.00/MT until booking closes.",
            "Ping me when 500 metric tons for Aurora is no more than USD 950 per tonne.",
            "Could you let me know if Aurora’s 500 MT is at most $950?",
            "Ping me when Aurora can get 500 MT at $950 or less.",
            "预订截止前，如果 Aurora 的 500 MT 价格不高于每吨 950 美元，提醒我一次。",
            "预订截止前，如果 Aurora 的 500 公吨现货报价不高于每吨 950 美元，提醒我一次。",
        ] {
            let p = parsed(text);
            assert_eq!(p.quantity_mt, plan.quantity_mt, "{text}");
            assert_eq!(p.vessel, plan.vessel, "{text}");
            assert_eq!(p.target, plan.target);
            assert_eq!(p.comparator, "lte");
        }
        for message in [
            "Remind me if I can get 500t for Aurora for under $950/t.",
            "Let me know as soon as Aurora can get 500 tonnes below USD 950 per metric ton.",
            "If a 500-tonne offer comes in for Aurora below $950, let me know.",
            "如果 Aurora 的 500 吨现货价格每吨低于 950 美元就提醒我。",
            "如果 Aurora 的 500 吨现货报价低于每吨 950 美元，请通知我。",
        ] {
            let p = parsed(message);
            assert_eq!(p.vessel, plan.vessel, "{message}");
            assert_eq!(p.quantity_mt, plan.quantity_mt, "{message}");
            assert_eq!(p.comparator, "lt", "{message}");
            assert_eq!(p.target, "950", "{message}");
            assert_eq!(p.fuel, None, "{message}");
        }
        let p = parsed(
            "Let me know if 500 MT of Bio Methanol in Rotterdam for Aurora is at $950 or better.",
        );
        assert_eq!(p.vessel, plan.vessel);
        assert_eq!(p.port.as_deref(), Some("rotterdam"));
        assert_eq!(p.fuel.as_deref(), Some("bio methanol"));
        assert_eq!(p.comparator, "lte");
        let p = parsed("如果 Aurora 在鹿特丹的500吨生物甲醇报价不超过950美元/吨时提醒我。");
        assert_eq!(p.vessel, plan.vessel);
        assert_eq!(p.port.as_deref(), Some("鹿特丹"));
        assert_eq!(p.fuel.as_deref(), Some("生物甲醇"));
        assert_eq!(p.comparator, "lte");
        let mixed = parsed("Ping me when 500 MT for 北极星号 is below $950.");
        assert_eq!(mixed.vessel.as_deref(), Some("北极星号"));
        assert!(!mixed.zh);
        let q =
            parsed("Alert me when the full stem for Aurora in Rotterdam drops below $1,015.30.");
        assert_eq!(q.target, "1015.3");
        assert_eq!(q.port.as_deref(), Some("rotterdam"));
        let p = parsed("Tell me if I can get 1,500.25 MT of Bio Methanol for Aurora under $950.");
        assert_eq!(p.fuel.as_deref(), Some("bio methanol"));
        assert_eq!(p.quantity_mt.as_deref(), Some("1500.25"));
    }

    #[test]
    fn a_size_restriction_cannot_become_an_unlimited_best_price_alert() {
        for text in [
            "Let me know if I can get all 500 MT for Aurora below $950 after delivery.",
            "Let me know if I can get all 500 MT for Aurora below $95.009.",
            "Tell me if one offer covers 500 MT for Aurora below 950 EUR.",
            "Alert me for all 500 MT for Aurora below $950 or less.",
            "Watch 500 MT for Aurora below $0.01.",
            "Watch 500 MT for Aurora below $950 and buy it.",
            "Set a price alert if I can get all 50,0 MT for Aurora below $950.",
            "Notify me once if 500 MT for Aurora is below $950 until Friday.",
            "如果 Aurora 的 500 公吨现货报价低于 950 欧元，提醒我。",
            "Let me know when 500t for Aurora is under $950 delivered.",
            "Watch a 500-tonne offer for Aurora below $950 until Friday.",
            "Alert me for a single ask under $950 before the cutoff.",
            "Watch 500 tons for Aurora under $950.",
            "Watch 500 MT in Houston for Aurora in Rotterdam under $950.",
            "Watch five hundred tonnes for Aurora below $950.",
            "Notify me if 500 MT for Aurora is less than EUR 950.",
            "如果 Aurora 的五百吨现货报价低于每吨 950 美元，提醒我。",
            "如果 Aurora 的500吨报价低于950.005美元就通知我。",
        ] {
            assert!(size_or_deadline(text), "{text}");
            assert!(
                !matches!(intent(text, None), Some(Intent::Review(_))),
                "{text}"
            );
        }
        for text in [
            "What is $950 below?",
            "Compare my last two quotes.",
            "Tell me about 500 MT for Aurora.",
            "Remind me to book 500 MT of Bio Methanol for Aurora in Rotterdam.",
            "提醒我为 Aurora 在鹿特丹预订500吨生物甲醇。",
            "Watch the spread on Aurora.",
            "yes",
            "Notify me about trades.",
        ] {
            assert!(intent(text, None).is_none(), "{text}");
        }
        assert!(!size_or_deadline(
            "Alert me when Bio Methanol in Rotterdam is at or below $950/MT."
        ));
    }

    #[test]
    fn one_clarification_carries_the_full_target_but_never_saves_or_switches_size() {
        let first = parsed("Alert me if one offer covers all 500 MT under $920 per tonne.");
        assert_eq!(first.vessel, None);
        let prompt = Prompt(first.clone());
        for interrupt in [
            "save",
            "Never mind",
            "What is the price in Rotterdam?",
            "No thanks",
            "Actually 600 MT",
            "不用了",
            "怎么取消？",
        ] {
            assert!(intent(interrupt, Some(&prompt)).is_none(), "{interrupt}");
        }
        let fixed = Prompt(parsed("Watch 500 MT in Rotterdam below $950."));
        assert_eq!(fixed.0.port.as_deref(), Some("rotterdam"));
        let Some(Intent::Review(kept)) = intent("Aurora", Some(&fixed)) else {
            panic!()
        };
        assert_eq!(kept.port, fixed.0.port);
        assert!(matches!(
            intent("Aurora in Houston", Some(&fixed)),
            Some(Intent::Clarify)
        ));
        let Some(Intent::Review(both)) = intent("For Aurora in Rotterdam.", Some(&prompt)) else {
            panic!()
        };
        assert_eq!(both.vessel.as_deref(), Some("aurora"));
        assert_eq!(both.port, fixed.0.port);
        let Some(Intent::Review(named)) = intent("Aurora.", Some(&prompt)) else {
            panic!()
        };
        assert_eq!(named.vessel.as_deref(), Some("aurora"));
        assert_eq!(named.quantity_mt, first.quantity_mt);
        let Some(Intent::Review(at)) = intent("At Rotterdam.", Some(&Prompt(named))) else {
            panic!()
        };
        assert_eq!(at.port.as_deref(), Some("rotterdam"));
        assert_eq!(at.target, first.target);
        assert_eq!(at.comparator, first.comparator);
        assert!(intent("Houston", Some(&Prompt(at))).is_none());
    }
}
