//! Read a buyer's own diversion assumptions. Only the last checked comparison
//! or its open question can lend terms to a follow-up. Never carry over asks.
use super::{HistoryEvent, LoopOutcome, annual::grouped, contains_cjk, port_voyage};
use crate::{
    ApiError, MarketPolicy,
    desk::{
        amounts, fuel_names,
        tools::{
            ToolContext, ToolName,
            port_comparison::{self, DetourChange, Evidence, Terms, Voyage},
        },
    },
};
use regex::Regex;
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
};

type Fields = BTreeMap<String, String>;

const PRODUCT: &str = "market_product";
const PLANNED: &str = "planned_port";
const ALT: &str = "alternate_port";
const MT: &str = "quantity_mt";
const PLANNED_FEE: &str = "planned_delivery_usd_per_mt";
const ALT_FEE: &str = "alternate_delivery_usd_per_mt";
const FUEL: &str = "extra_fuel_usd";
const PORT_FEES: &str = "extra_port_fees_usd";
const HOURS: &str = "extra_hours";
const RATE: &str = "hourly_cost_usd";
const FLOOR: &str = "min_net_savings_usd";

pub(super) fn changed() -> ApiError {
    crate::desk::conflict(
        "PORT_COMPARISON_CHANGED",
        "The conversation moved on. Recheck from the latest comparison.",
    )
}

/// Bind the short action to the exact checked artifact on screen. The caller
/// holds the thread lock. A stale tab therefore commits no new user event.
pub(super) async fn ensure_current(
    conn: &mut sqlx::PgConnection,
    actor: crate::desk::DeskActor,
    thread: uuid::Uuid,
    seq: i32,
    artifact: uuid::Uuid,
) -> Result<(), ApiError> {
    let current = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
             SELECT FROM public.desk_events e
             JOIN public.desk_events u ON u.id::text=e.content->>'reply_to'
                 AND u.thread_id=e.thread_id AND u.seq=e.seq-1
             JOIN public.desk_turn_attempts a ON a.user_event_id=u.id AND a.status='completed'
             WHERE e.thread_id=$1 AND e.user_id=$2 AND e.organization_id=$3 AND e.seq=$4-1
               AND e.kind='assistant_turn' AND e.mode IN ('type','dictate')
               AND e.created_at > clock_timestamp()-interval '15 minutes'
               AND e.content->>'stopped' IS NULL AND e.content->'guard'->'replaced'='false'::jsonb
               AND jsonb_array_length(e.artifacts)=1
               AND e.artifacts->0->>'artifact_type'='port_comparison'
               AND e.artifacts->0->>'artifact_id'=$5
               AND e.artifacts->0->'comparison'=e.content->'turn_evidence'->0->'port_comparison'
               AND u.user_id=e.user_id AND u.organization_id=e.organization_id
               AND u.mode=e.mode AND u.kind IN ('user_text','user_voice')
               AND NOT EXISTS (SELECT FROM public.desk_events n WHERE n.thread_id=e.thread_id AND n.seq>$4)
         )",
    ).bind(thread).bind(actor.user_id).bind(actor.organization_id).bind(seq).bind(artifact.to_string())
        .fetch_one(&mut *conn).await.map_err(|_|ApiError::database())?;
    if !current || super::untrusted_text_before(conn, &actor, thread, seq).await? {
        return Err(changed());
    }
    Ok(())
}

#[derive(Default, Clone)]
pub(in crate::desk) struct Prompt {
    fields: Fields,
    zh: bool,
    voyage: Option<port_voyage::Source>,
    // Only an adjacent, fully checked comparison can explain a cost edit.
    // Never copy prices into the terms, an open question or a new turn.
    reviewed: Option<Arc<Evidence>>,
}

impl Prompt {
    pub(in crate::desk) fn checked(terms: &Terms, zh: bool) -> Option<Self> {
        Some(Self {
            fields: serde_json::from_value(json!(terms)).ok()?,
            zh,
            voyage: None,
            reviewed: None,
        })
    }

    pub(super) fn from_event(event: &HistoryEvent) -> Option<Self> {
        if !event.adjacent
            || !event.recent
            || event.kind != "assistant_turn"
            || event.content["interrupted"] == true
            || event.content["guard"]["replaced"] != false
            || !event.content["stopped"].is_null()
        {
            return None;
        }
        let [tool] = event.evidence_tools.as_array()?.as_slice() else {
            return None;
        };
        let voyage = match tool.get("voyage_source") {
            Some(value) => Some(serde_json::from_value(value.clone()).ok()?),
            None => None,
        };
        let mut reviewed = None;
        let terms = match event.evidence_cards.as_array()?.as_slice() {
            [card]
                if card["artifact_type"] == "port_comparison"
                    && (card["voyage_linked"] == true) == voyage.is_some()
                    && card.get("voyage") == tool.get("voyage")
                    && (card.get("voyage").is_none() || voyage.is_some())
                    && card["comparison"].is_object()
                    && card["comparison"] == tool["port_comparison"] =>
            {
                if tool["input_source"] == "spot_book_with_buyer_costs"
                    && tool["executable"] == false
                    && event.content["guard"]["unverified"] == json!([])
                    && event.content["tool_calls"] == json!([ToolName::ComparePortOffers.as_str()])
                {
                    reviewed = serde_json::from_value(card["comparison"].clone())
                        .ok()
                        .map(Arc::new);
                }
                &card["comparison"]["terms"]
            }
            [] if tool["input_source"] == "buyer_port_terms" => &tool["port_terms"],
            _ => return None,
        };
        Some(Self {
            fields: serde_json::from_value(terms.clone()).ok()?,
            zh: contains_cjk(event.content["reply"].as_str()?),
            voyage,
            reviewed,
        })
    }

    fn missing(&self) -> Option<String> {
        let has = |k: &str| self.fields.contains_key(k);
        let ask = |en: &str, zh: &str| Some(if self.zh { zh } else { en }.to_owned());
        if !has(PLANNED) || !has(ALT) {
            return ask(
                "Where do you plan to load, and which port would you divert to?",
                "原计划在哪个港口加注？考虑绕航到哪个港口？",
            );
        }
        if !has(PRODUCT) || !has(MT) {
            return match (has(PRODUCT), has(MT)) {
                (true, _) => ask("How many tonnes do you need?", "要加注多少公吨？"),
                (_, true) => ask("Which fuel grade do you need?", "要加注哪种燃料？"),
                _ => ask(
                    "Which fuel and how many tonnes?",
                    "哪种燃料？要加注多少公吨？",
                ),
            };
        }
        if !has(PLANNED_FEE) || !has(ALT_FEE) {
            let ports = [(PLANNED, PLANNED_FEE), (ALT, ALT_FEE)]
                .into_iter()
                .filter(|(_, key)| !has(key))
                .map(|(port, _)| self.fields[port].as_str())
                .collect::<Vec<_>>()
                .join(if self.zh { " 和 " } else { " and " });
            return ask(
                &format!(
                    "What’s delivery including barging in {ports}, in USD/MT? Use zero if it’s included."
                ),
                &format!("{ports} 的送船费（含驳船）每公吨多少美元？已含就说 0。"),
            );
        }
        if !has(FUEL) || !has(PORT_FEES) {
            return match (has(FUEL), has(PORT_FEES)) {
                (true, _) => ask(
                    "What will the extra port fees total in USD?",
                    "额外港杂费共多少美元？",
                ),
                (_, true) => ask(
                    "What will the extra fuel cost in USD?",
                    "额外燃料费共多少美元？",
                ),
                _ => ask(
                    "How much extra will you spend on fuel and on port fees, in USD?",
                    "额外燃料费和港杂费各是多少美元？",
                ),
            };
        }
        if !has(HOURS) || !has(RATE) {
            return match (has(HOURS), has(RATE)) {
                (true, _) => ask(
                    "What does an extra hour cost in USD?",
                    "每小时的时间成本是多少美元？",
                ),
                (_, true) => ask(
                    "How many extra hours, including time in port?",
                    "包括在港时间，绕航要多花几小时？",
                ),
                _ => ask(
                    "How many hours does the detour add, and what does an hour cost in USD?",
                    "绕航多花几小时？每小时多少美元？",
                ),
            };
        }
        None
    }

    fn question(self, reply: &str) -> Request {
        Request::Ask(self, reply.to_owned())
    }

    fn next(self, policy: &MarketPolicy) -> Request {
        if let Some(reply) = self.missing() {
            return self.question(&reply);
        }
        if let Ok(terms) = serde_json::from_value::<Terms>(json!(self.fields))
            && terms.validate(policy).is_ok()
        {
            return Request::Check(terms, self.zh);
        }
        let reply = if self.zh {
            "请核对燃料、港口和用量。只比较同一标准燃料在两个不同港口的现货卖单。"
        } else {
            "Check the grade, ports and amounts. I can compare one standard fuel at two different SPOT markets."
        };
        self.question(reply)
    }
}

pub(in crate::desk) enum Request {
    Check(Terms, bool),
    Ask(Prompt, String),
}

pub(in crate::desk) fn clarify(text: &str) -> &'static str {
    if contains_cjk(text) {
        "原计划在哪个港口加注，考虑绕航到哪？请给出燃料、吨数和两港的送船费。"
    } else {
        "Where would you load as planned, and where would you divert? Include the fuel, tonnage and delivery cost at each port."
    }
}

// Mark catalog names before reading figures, including grades like B100.
// Match whole labels, longest first, so a longer grade is not read as B100.
fn mark(text: &mut String, label: &str, marker: &str) -> bool {
    let mut offset = 0;
    let mut found = false;
    while let Some(start) = text[offset..].find(label) {
        let start = start + offset;
        let end = start + label.len();
        let joins = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
        if text[..start].ends_with(joins) || text[end..].starts_with(joins) {
            offset = end;
            continue;
        }
        text.replace_range(start..end, marker);
        offset = start + marker.len();
        found = true;
    }
    found
}

fn product(text: &mut String, policy: &MarketPolicy) -> Result<Option<String>, ()> {
    let mut names = policy
        .products
        .iter()
        .flat_map(|prod| {
            let name = prod.name.to_lowercase();
            [
                name.replace([' ', '-'], ""),
                name.replace('-', " "),
                name.replace(' ', "-"),
                name,
                prod.code.to_lowercase(),
                fuel_names::chinese(&prod.code)
                    .unwrap_or_default()
                    .to_owned(),
            ]
            .into_iter()
            .map(move |name| (name, &prod.code))
        })
        .collect::<Vec<_>>();
    names.sort_unstable_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    let mut selected = None;
    for (name, code) in names {
        if !name.is_empty()
            && mark(text, &name, "@grade@")
            && selected
                .replace(code.to_owned())
                .is_some_and(|old| old != *code)
        {
            return Err(());
        }
    }
    Ok(selected)
}

const A: &str = "@planned@";
const B: &str = "@alternate@";
static ROLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?:on (?:the|our|my) way to|instead of(?: (?:loading|bunkering|calling))?|planned(?: call| port| stop)?|plan to (?:load|bunker|stem)|normally (?:load|bunker)|loading|as planned|原计划|计划|原定)(?: (?:at|in|is)|在|去)?\s*$"
).unwrap()
});
static DETOUR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?:alternative|alternate|divert|detour|reroute|instead (?:in|at)|绕航|备选|改靠)(?: port)?(?: to| via| through| is|去|到|至)?\s*$"
).unwrap()
});

fn ports(text: &mut String, policy: &MarketPolicy, fields: &mut Fields) -> Result<bool, ()> {
    let mut found = Vec::new();
    for point in &policy.points {
        let name = point.name.to_lowercase();
        let marker = format!("@{}@", found.len());
        let mut matched = !name.is_empty() && mark(text, &name, &marker);
        for alias in port_voyage::aliases(&point.name) {
            matched |= mark(text, alias, &marker);
        }
        if matched {
            found.push((marker, &point.name));
        }
    }
    let mut role = [None, None];
    let mut origin = None;
    for (marker, name) in &found {
        for (pos, _) in text.match_indices(marker) {
            if text[..pos].ends_with("from ") || text[..pos].ends_with('从') {
                origin = Some(*name);
            }
            for (slot, re) in [&*ROLE, &*DETOUR].into_iter().enumerate() {
                if re.is_match(&text[..pos])
                    && role[slot].replace(*name).is_some_and(|v| v != *name)
                {
                    return Err(());
                }
            }
        }
    }
    if found.len() == 2 && origin.is_none() && (role[0].is_some() != role[1].is_some()) {
        let missing = usize::from(role[0].is_some());
        role[missing] = found
            .iter()
            .map(|(_, n)| *n)
            .find(|n| Some(*n) != role[1 - missing]);
    }
    let fresh = role.iter().all(Option::is_some);
    if fresh && role[0] == role[1] {
        return Err(());
    }
    if fresh && (fields.contains_key(PLANNED) || fields.contains_key(ALT)) {
        fields.clear();
    }
    for (key, selected) in [PLANNED, ALT].into_iter().zip(role) {
        if let Some(name) = selected {
            if fields.get(key).is_some_and(|old| old != name) {
                return Err(());
            }
            fields.insert(key.to_owned(), name.to_owned());
        }
    }
    for (marker, name) in found {
        let key = if fields.get(PLANNED) == Some(name) {
            A
        } else if fields.get(ALT) == Some(name) {
            B
        } else if fresh
            && text
                .split_once(&marker)
                .is_some_and(|(s, _)| s.ends_with("from ") || s.ends_with('从'))
        {
            "@origin@"
        } else {
            return Err(());
        };
        *text = text.replace(&marker, key);
    }
    Ok(fresh)
}

static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+(?:[.,][0-9]+)*").unwrap());
static DECIMAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:0|[1-9][0-9]*|[1-9][0-9]{0,2}(?:,[0-9]{3})+)(?:\.[0-9]+)?$").unwrap()
});
static COST_AFTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:usd\s*)?(?:(?:for|in|of)\s+)?(?:extra |added |additional |total )?",
        r"(?:(?P<rate>(?:/|per |an )\s*(?:h|hr|hour)\b)|",
        r"(?P<hours>(?:h|hrs?|hours?)\b|小时)|(?P<mt>(?:mt|metric ton(?:ne)?s?|tonnes?)\b|公吨)|",
        r"(?P<delivery>(?:/|per |a )\s*(?:mt|(?:metric )?ton(?:ne)?)\b)|",
        r"(?P<fuel>fuel\b)|(?P<ports>port (?:fees?|charges?|costs?)\b)|",
        r"(?P<goal>(?:minimum |net )*(?:savings?|saving target)\b))"
    ))
    .unwrap()
});
static COST_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:(?P<rate>hourly (?:cost|rate)|每小时)|(?P<fuel>fuel(?: cost)?|燃料费共?)|",
        r"(?P<ports>port (?:fees?|costs?)|港杂费共?)|",
        r"(?P<goal>save(?: at least)?|target|(?:minimum|min) (?:net )?savings|净省至少|至少(?:要)?(?:净)?省|目标)|",
        r"(?P<delivery>每(?:公)?吨(?:另加)?))\s*(?:(?:to|is|are|of|at|共|为|:|=)\s*)?(?:usd\s*)?\$?\s*$"
    ))
    .unwrap()
});
static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"[%€£¥￥]|(?:人民币|欧元|英镑|不要|取消|掉期|实际报价|按船收|每船|按船|每公斤|每升|每加仑)|",
        r"\b(?:(?:short|long|imperial|us|u\.s\.) tons?|kg|kilograms?|gallons?|litres?|liters?|barrels?|bbl|lb|pounds?|million|thousand|lump sum|per stem)\b|",
        r"\b(?:eur|gbp|cny|sgd|cad|aud|percent|per day|ton miles|days?|knots?|not|don.t|cancel|",
        r"swap|hedge|minus|reduce by|increase by|add another|lower by|higher by|more than|less than|double|halve|",
        r"tomorrow|forward|futures|limit bid|place (?:an?|the) (?:order|bid))\b"
    ))
    .unwrap()
});

// A delivery answer may omit its second "per tonne", but may not supply
// market asks, a different unit, or an extra unlabelled cost in their place.
static DELIVERY_REPLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:@planned@|@alternate@|[0-9$.,，。:：\s]|['’]s|at\b|in\b|is\b|and\b|usd\b|美元|",
        r"(?:/\s*|per |a )(?:mt|(?:metric )?ton(?:ne)?)\b|每公?吨)+$"
    ))
    .unwrap()
});
static QUOTED_PRICE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:ask|quoted|quote|price|offers? at|fuel is|fuel costs?)\b(?:\s+(?:is|of|at|was|in|@planned@|@alternate@)){0,3}",
        r"\s*[:=]?\s*(?:usd\s*)?\$?\s*[0-9]+(?:[,.][0-9]+)*\s*(?:/|per |a )\s*(?:mt|(?:metric )?ton(?:ne)?)\b|",
        r"报价(?:为|是)?\s*(?:每公?吨)?\s*[0-9]"
    )).unwrap()
});

fn delivery(before: &str, after: &str) -> Option<&'static str> {
    let follows = after.split_once('@').and_then(|(start, _)| {
        if start
            .split_whitespace()
            .any(|word| matches!(word, "and" | "but"))
            || start.contains(['.', ',', '，', '。'])
        {
            return None;
        }
        after.get(start.len()..)
    });
    let owner = follows.or_else(|| {
        // Only the local clause may bind a delivery adder preceding its port.
        let last = before.rsplit(['.', ',', '。', '，']).next()?;
        let (a, b) = (last.contains(A), last.contains(B));
        match (a, b) {
            (true, false) => Some(A),
            (false, true) => Some(B),
            _ => None,
        }
    })?;
    if owner.starts_with(A) {
        Some(PLANNED_FEE)
    } else if owner.starts_with(B) {
        Some(ALT_FEE)
    } else {
        None
    }
}

fn classify(before: &str, after: &str, has_delivery: bool) -> Result<&'static str, Issue> {
    let tag = COST_AFTER
        .captures(after)
        .or_else(|| COST_BEFORE.captures(before))
        .ok_or(Issue::Figure)?;
    for (label, key) in [
        ("rate", RATE),
        ("hours", HOURS),
        ("mt", MT),
        ("fuel", FUEL),
        ("ports", PORT_FEES),
        ("goal", FLOOR),
    ] {
        if tag.name(label).is_some() {
            return Ok(key);
        }
    }
    if !has_delivery {
        return Err(Issue::Figure);
    }
    delivery(before, after).ok_or(Issue::Which)
}

#[derive(Debug)]
enum Issue {
    Figure,
    Which,
    Market,
}

// One labelled amount per field. Never accept a valid-looking prefix of a
// range, negative or malformed grouping. Apply changes as one unit.
fn figures(text: &str, awaiting_delivery: bool) -> Result<Fields, Issue> {
    let numbers = NUMBER.find_iter(text).collect::<Vec<_>>();
    if numbers.len() > 8 {
        return Err(Issue::Figure);
    }
    let mut fields = Fields::new();
    if QUOTED_PRICE.is_match(text) {
        return Err(Issue::Figure);
    }
    let abbreviated = awaiting_delivery
        && DELIVERY_REPLY.is_match(text)
        && mentions(
            text,
            &[
                "a ton",
                "a metric ton",
                "/mt",
                "/ton",
                "per mt",
                "per ton",
                "per metric ton",
                "每公吨",
                "每吨",
            ],
        );
    let has_delivery =
        abbreviated || mentions(text, &["delivery", "barging", "送船", "驳船", "每公吨另加"]);
    for (i, m) in numbers.iter().enumerate() {
        let start = if i == 0 { 0 } else { numbers[i - 1].end() };
        let end = numbers.get(i + 1).map_or(text.len(), |m| m.start());
        let before = text[start..m.start()].trim_end();
        let after = text[m.end()..end].trim_start();
        let prev = before.trim_end_matches([' ', '$']);
        if !DECIMAL.is_match(m.as_str())
            || prev.ends_with(['-', '+', '−', '–', '~', '<', '>', '/'])
            // A decimal missing its leading zero is different from a
            // sentence boundary followed by another labelled amount.
            || text[..m.start()].ends_with('.')
            || after.starts_with(['-', '+', '−', '–', '%', '~'])
            || after.starts_with("to ")
            || after.starts_with("more ")
            || after.starts_with("less ")
            || prev.ends_with(" by")
            || prev.ends_with("add")
            || prev.ends_with("plus")
            || prev.ends_with("another")
        {
            return Err(Issue::Figure);
        }
        let mut raw = m.as_str().replace(',', "");
        if raw.len() > 18 {
            return Err(Issue::Figure);
        }
        let scaled = after
            .strip_prefix('k')
            .filter(|s| !s.starts_with(char::is_alphabetic))
            .map(|s| (1000, s))
            .or_else(|| {
                after
                    .strip_prefix('万')
                    .filter(|s| s.trim_start().starts_with("美元"))
                    .map(|s| (10_000, s))
            });
        let suffix = if let Some((factor, s)) = scaled {
            raw = amounts::plain_text(
                amounts::parse_exact(&raw)
                    .and_then(|n| n.checked_mul(factor.into()))
                    .ok_or(Issue::Figure)?,
            );
            s.trim_start()
        } else {
            after
        };
        let key = match classify(before, suffix, has_delivery) {
            Ok(key) => key,
            // A direct answer to "delivery at each port in USD/MT" may
            // give the unit only once. Both values must name their port.
            Err(Issue::Figure)
                if abbreviated && (before.ends_with('$') || suffix.starts_with("美元")) =>
            {
                delivery(before, suffix).ok_or(Issue::Which)?
            }
            Err(issue) => return Err(issue),
        };
        if fields.insert(key.to_owned(), raw).is_some() {
            return Err(Issue::Figure);
        }
    }
    if mentions(
        text,
        &[
            "delivery included at both",
            "delivery is included at both",
            "both include delivery",
            "两港均含送船费",
        ],
    ) {
        for key in [PLANNED_FEE, ALT_FEE] {
            if fields.insert(key.to_owned(), "0".to_owned()).is_some() {
                return Err(Issue::Figure);
            }
        }
    }
    Ok(fields)
}

fn mentions(text: &str, terms: &[&str]) -> bool {
    terms.iter().any(|s| text.contains(s))
}

fn initial(text: &str) -> bool {
    let detour = mentions(
        text,
        &[
            "divert",
            "detour",
            "diversion",
            "reroute",
            "绕航",
            "改靠",
            "alternative",
            "alternate port",
            "instead of",
        ],
    );
    let planned = mentions(
        text,
        &[
            "plan to",
            "planned",
            "compare",
            "would it",
            "would a detour",
            "by diverting",
            "worth",
            "instead",
            "计划",
            "比较",
        ],
    );
    let book = mentions(
        text,
        &["spot", "verdaxis", "order book", "orderbook", "现货"],
    );
    (detour
        && (book || (planned && !mentions(text, &["quote at", "quoted", "my prices", "报价为"]))))
        || (book && mentions(text, &["both ports", "two ports", "两港"]))
}

fn recheck(text: &str) -> bool {
    let request = text.trim_end_matches(['?', '.', '!', '。', '？', '！']);
    let request = request
        .strip_suffix(" please")
        .unwrap_or(request)
        .trim_end_matches(',');
    let request = request.strip_prefix("please ").unwrap_or(request);
    matches!(
        request,
        "recheck"
            | "recheck both"
            | "check both again"
            | "recheck both ports"
            | "check both ports again"
            | "check again"
            | "run it again"
            | "refresh both offers"
            | "recheck prices"
            | "recheck the offers"
            | "重查"
            | "重新比较"
            | "重查两港报价"
            | "再查一下"
    )
}

fn apply(prompt: &mut Prompt, policy: &MarketPolicy, text: &mut String) -> Result<bool, Issue> {
    let grade = product(text, policy).map_err(|_| Issue::Market)?;
    let fresh = ports(text, policy, &mut prompt.fields).map_err(|_| Issue::Market)?;
    if BLOCK.is_match(text) {
        return Err(Issue::Figure);
    }
    let waiting = !fresh
        && [PLANNED, ALT, PRODUCT, MT]
            .iter()
            .all(|key| prompt.fields.contains_key(*key))
        && (!prompt.fields.contains_key(PLANNED_FEE) || !prompt.fields.contains_key(ALT_FEE));
    let mut changes = figures(text, waiting)?;
    let edited = !changes.is_empty() || grade.is_some();
    if let Some(grade) = grade {
        if prompt.fields.get(PRODUCT).is_some_and(|p| p != &grade) {
            return Err(Issue::Market);
        }
        changes.insert(PRODUCT.to_owned(), grade);
    }
    prompt.fields.extend(changes);
    Ok(fresh || edited)
}

fn normalized(input: &str) -> String {
    input
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(in crate::desk) fn resolve(
    policy: &MarketPolicy,
    input: &str,
    previous: Option<&Prompt>,
) -> Option<Request> {
    let mut text = normalized(input);
    if text.contains('@') || text.is_empty() {
        return None;
    }
    let start = initial(&text);
    let mut prompt = if start {
        Prompt::default()
    } else {
        previous?.clone()
    };
    if contains_cjk(input) || text.contains(|c: char| c.is_ascii_alphabetic()) {
        prompt.zh = contains_cjk(input);
    }
    if !start {
        if recheck(&text) {
            return Some(prompt.next(policy));
        }
        // Keep other buying, hedging and reminder requests in the main chat.
        if mentions(
            &text,
            &[
                "bid ",
                "buy ",
                "order ",
                "swap",
                "hedge",
                "watch",
                "alert",
                "notify",
                "remind",
                "quote for",
                "offers for",
                "offer for",
                "show me",
                "find ",
                "book ",
                "下单",
                "提醒",
                "买入",
                "卖出",
            ],
        ) {
            return None;
        }
        let open = prompt.missing().is_some();
        let labelled = mentions(
            &text,
            &[
                "hour",
                "hrs",
                "fuel",
                "port fee",
                "delivery",
                "barging",
                "target",
                "savings",
                "save at least",
                "至少要省",
                "至少净省",
                "/h",
                "per h",
                "小时",
                "燃料",
                "送船",
                "港杂",
                "净省",
                "目标",
            ],
        );
        let correction = mentions(
            &text,
            &[
                "actually", "change", "instead", "make", "recheck", "what if", "same", "correct",
                "switch", "改", "换", "重查",
            ],
        );
        let numeric = NUMBER.is_match(&text);
        if !(open || labelled && numeric || correction && (labelled || numeric)) {
            return None;
        }
        let relevant = numeric
            || correction
            || mentions(&text, &["included", "include delivery", "均含送船"])
            || (open
                && policy
                    .products
                    .iter()
                    .any(|p| text == p.name.to_lowercase()))
            || mentions(
                &text,
                &[
                    "plan to",
                    "planned",
                    "divert",
                    "instead of",
                    "alternative",
                    "绕航",
                    "计划",
                ],
            );
        if !relevant {
            return None;
        }
    }
    let original = prompt.clone();
    let edit = apply(&mut prompt, policy, &mut text);
    Some(match edit {
        Ok(true) => prompt.next(policy),
        Ok(false) if start => prompt.next(policy),
        Ok(false) => return None,
        Err(Issue::Which) => {
            let ask = if prompt.zh {
                "要改哪个港口的送船费？请把港口和每公吨费用一起告诉我。"
            } else {
                "Which port’s delivery charge should I use? Send the port and the amount per MT."
            };
            original.question(ask)
        }
        Err(Issue::Figure) => {
            let ask = if prompt.zh {
                "请标明每笔费用的用途和单位。送船费按港口分别给出，燃料费和港杂费用美元总额。"
            } else {
                "Which cost is each figure for? Give delivery per MT at each port, then fuel and port fees as separate USD totals."
            };
            original.question(ask)
        }
        Err(Issue::Market) => original.question(clarify(input)),
    })
}

/// A buyer who just gave a savings target already heard the cost difference.
/// Answer with the actionable ceiling, computed from this turn's fresh pair.
/// Never use the old price, or guess at a ceiling when a leg is missing.
pub(in crate::desk) fn spoken_reply(e: &Evidence, zh: bool, previous: Option<&Prompt>) -> String {
    if let Some(previous) = previous
        && let Some(result) = &e.result
        && let Some(goal) = &e.terms.min_net_savings_usd
        && amounts::parse_exact(goal)
            .is_some_and(|amount| amount.is_sign_positive() && !amount.is_zero())
        && let Ok(mut before) = serde_json::from_value::<Terms>(json!(previous.fields))
        && before.min_net_savings_usd.as_ref() != Some(goal)
    {
        before.min_net_savings_usd = Some(goal.clone());
        if before == e.terms {
            let port = &e.terms.alternate_port;
            return match (
                &result.max_alternate_ask_usd_per_mt,
                zh,
                result.meets_target,
            ) {
                (Some(limit), false, true) => {
                    format!("That works. {port} can go up to ${limit} a tonne.")
                }
                (Some(limit), false, false) => {
                    format!("For that saving, you’d need {port} at ${limit} a tonne or less.")
                }
                (Some(limit), true, true) => {
                    format!("可以达到目标。{port} 的报价上限是每吨 {limit} 美元。")
                }
                (Some(limit), true, false) => {
                    format!("要省下这笔钱，{port} 的报价不能超过每吨 {limit} 美元。")
                }
                (None, false, _) => {
                    format!("Even at one cent a tonne, {port} wouldn’t meet that target.")
                }
                (None, true, _) => format!("即使 {port} 的报价低至每吨一美分，也达不到这个目标。"),
            };
        }
    }
    spoken_lead(e, zh)
}

/// On a call, read the outcome first. The accompanying comparison keeps
/// the price ceiling, target and cost inputs available without a second
/// burst of figures competing with the buyer's next correction.
pub(in crate::desk) fn spoken_lead(e: &Evidence, zh: bool) -> String {
    // Positive savings can still miss the buyer's minimum. Use the
    // calculator's verdict so the spoken comparison keeps its exact boundary.
    if let Some(result) = &e.result
        && !result.meets_target
        && amounts::parse_exact(&result.net_savings_usd)
            .is_some_and(|saving| saving.is_sign_positive() && !saving.is_zero())
    {
        let port = &e.terms.alternate_port;
        let saving = grouped(&result.net_savings_usd);
        return if zh {
            format!("计入绕航成本后，{port} 可净省 {saving} 美元，低于你的目标。")
        } else {
            format!("{port} saves ${saving} after detour costs, short of your target.")
        };
    }
    decision(e, zh, false)
}

fn decision(e: &Evidence, zh: bool, revised: bool) -> String {
    let t = &e.terms;
    let p = &t.planned_port;
    let a = &t.alternate_port;
    let Some(result) = &e.result else {
        let ports = [(p, &e.planned), (a, &e.alternate)]
            .into_iter()
            .filter(|(_, ask)| ask.is_none())
            .map(|(port, _)| port.as_str())
            .collect::<Vec<_>>()
            .join(if zh { " 和 " } else { " and " });
        return if zh {
            format!("{ports} 暂无单笔足量的近期卖单，暂时无法比较总成本。")
        } else {
            format!(
                "I couldn’t compare totals. No fresh offer in {ports} covers the full quantity."
            )
        };
    };
    let saving = &result.net_savings_usd;
    let winner = if saving.starts_with('-') { p } else { a };
    let difference = grouped(saving.trim_start_matches('-'));
    match (saving == "0", zh) {
        (true, true) => format!("{p} 和 {a} 的总成本相同。"),
        (true, false) => format!("{p} and {a} cost the same."),
        (_, true) if revised => format!(
            "{}现在便宜 {difference} 美元。",
            port_voyage::label(winner).unwrap_or(winner)
        ),
        (_, false) if revised => format!("{winner} is now ${difference} cheaper."),
        (_, true) => format!("计入绕航成本后，{winner} 便宜 {difference} 美元。"),
        (_, false) => format!("{winner} is ${difference} cheaper with the detour included."),
    }
}

// Name only the revised charges. Either offer may have moved as well.
fn attribution(change: &DetourChange, zh: bool) -> String {
    let (en, cn) = match (change.fuel, change.fees, change.time) {
        (true, false, false) => ("fuel", "燃料费"),
        (false, true, false) => ("port fees", "港杂费"),
        (false, false, true) => ("time", "时间成本"),
        (true, true, false) => ("fuel and port fees", "燃料费和港杂费合计"),
        (true, false, true) => ("fuel and time", "燃料费和时间成本合计"),
        (false, true, true) => ("port fees and time", "港杂费和时间成本合计"),
        (true, true, true) => ("fuel, port fees and time", "燃料费、港杂费和时间成本合计"),
        _ => return String::new(),
    };
    let amount = grouped(&amounts::plain_text(change.amount.abs()));
    match (zh, change.amount.is_sign_positive()) {
        (true, true) => format!("绕航{cn}增加了 {amount} 美元。"),
        (true, false) => format!("绕航{cn}减少了 {amount} 美元。"),
        (false, true) => format!("Your detour estimate for {en} rose by ${amount}."),
        (false, false) => format!("Your detour estimate for {en} fell by ${amount}."),
    }
}

pub(in crate::desk) fn lead(e: &Evidence, zh: bool, change: Option<DetourChange>) -> String {
    let revised = change.is_some();
    let mut decision = decision(e, zh, revised);
    if let Some(change) = change {
        if !zh {
            decision.push(' ');
        }
        decision.push_str(&attribution(&change, zh));
    }
    let Some(result) = &e.result else {
        return decision;
    };
    let t = &e.terms;
    let a = &t.alternate_port;
    let quote = || match port_voyage::label(a) {
        Some(name) if revised => format!("{name}的报价"),
        _ => format!("{a} 的报价"),
    };
    let floor = t
        .min_net_savings_usd
        .as_deref()
        .filter(|s| amounts::parse_exact(s).is_some_and(|v| v.is_sign_positive() && !v.is_zero()))
        .map(grouped);
    let next = match (zh, floor, &result.max_alternate_ask_usd_per_mt) {
        (true, _, None) => format!("{}即使低至每公吨 0.01 美元也达不到目标。", quote()),
        (false, _, None) => format!("Even at $0.01/MT, {a} wouldn’t clear the target."),
        (true, Some(goal), Some(limit)) if result.meets_target => {
            format!(
                "已达到净省 {goal} 美元的目标。{}上限为每公吨 {limit} 美元。",
                quote()
            )
        }
        (false, Some(goal), Some(limit)) if result.meets_target => {
            format!("You’d meet your ${goal} target at up to ${limit}/MT in {a}.")
        }
        (true, Some(goal), Some(limit)) => {
            format!(
                "要净省 {goal} 美元，{}不能高于每公吨 {limit} 美元。",
                quote()
            )
        }
        (false, Some(goal), Some(limit)) => {
            format!("To save ${goal}, you’d need an offer in {a} at ${limit}/MT or less.")
        }
        (true, None, Some(limit)) => format!("要绕航 {a} 省钱，报价不能高于每公吨 {limit} 美元。"),
        (false, None, Some(limit)) => {
            format!("The detour saves money at ${limit}/MT or less in {a}.")
        }
    };
    format!("{decision}{}{next}", if zh { "" } else { " " })
}

/// Start with one named saved voyage, or continue a question about the last
/// comparison. A fresh, fully specified question has its own physical terms.
pub(super) async fn typed(
    context: &ToolContext,
    previous: Option<&Prompt>,
    bound: bool,
) -> Result<Option<(String, LoopOutcome)>, ApiError> {
    if !bound && let Some(resolved) = port_voyage::resolve(context).await? {
        return match resolved {
            port_voyage::Resolution::Ask(reply) => Ok(Some((reply, LoopOutcome::default()))),
            port_voyage::Resolution::Seed(seed, voyage) => {
                let prompt = Prompt {
                    fields: seed.fields(),
                    zh: seed.zh,
                    voyage: Some(seed.source),
                    reviewed: None,
                };
                let question = prompt.missing().ok_or_else(ApiError::internal)?;
                let reply = format!(
                    "{}{}{question}",
                    seed.intro(),
                    if seed.zh { "" } else { " " }
                );
                answer(
                    context,
                    prompt.question(&reply),
                    Some((seed.source, voyage)),
                    None,
                )
                .await
                .map(Some)
            }
        };
    }
    let Some(request) = resolve(&context.app.policy, &context.source_text, previous) else {
        return Ok(None);
    };
    if bound && !matches!(request, Request::Check(..)) {
        return Err(changed());
    }
    let previous = previous.filter(|_| !initial(&normalized(&context.source_text)));
    let source = previous.and_then(|p| p.voyage);
    let link = if let Some(source) = source {
        let (fields, zh) = match &request {
            Request::Ask(p, _) => (p.fields.clone(), p.zh),
            Request::Check(terms, zh) => (
                serde_json::from_value(json!(terms)).map_err(|_| ApiError::internal())?,
                *zh,
            ),
        };
        let Some(voyage) = port_voyage::current(context, &source, &fields).await? else {
            if bound {
                return Err(changed());
            }
            let reply = if zh {
                "航次已变更或已停用。请确认最新加注计划后再比较。"
            } else {
                "The voyage has changed or is no longer active. Check the current stem before comparing again."
            };
            return Ok(Some((reply.to_owned(), LoopOutcome::default())));
        };
        Some((source, voyage))
    } else {
        None
    };
    let prior = previous
        .filter(|_| {
            !bound
                && context.mode == crate::desk::audit::ActorMode::Type
                && !context.untrusted_input
        })
        .and_then(|p| p.reviewed.as_deref());
    answer(context, request, link, prior).await.map(Some)
}

async fn answer(
    context: &ToolContext,
    request: Request,
    source: Option<(port_voyage::Source, Voyage)>,
    prior: Option<&Evidence>,
) -> Result<(String, LoopOutcome), ApiError> {
    let (reply, mut outcome) = match request {
        Request::Ask(prompt, question) => (
            question,
            LoopOutcome {
                evidence: vec![
                    json!({"input_source":"buyer_port_terms","port_terms":prompt.fields}),
                ],
                ..Default::default()
            },
        ),
        Request::Check(terms, zh) => {
            let app = context.app.clone();
            let actor = context.actor;
            let evidence = crate::run_admitted(&context.app, move |conn| {
                Box::pin(async move {
                    port_comparison::read(conn, &app, actor, chrono::Utc::now(), terms).await
                })
            })
            .await?;
            let change = prior.and_then(|before| {
                evidence.detour_change(before, &context.app.policy, chrono::Utc::now())
            });
            let reply = lead(&evidence, zh, change);
            let output = evidence.output();
            (
                reply,
                LoopOutcome {
                    artifacts: output.artifacts,
                    evidence: vec![output.content],
                    tool_names: vec![ToolName::ComparePortOffers.as_str().to_owned()],
                    ..Default::default()
                },
            )
        }
    };
    if let Some((link, display)) = source {
        outcome.evidence[0]["voyage_source"] = json!(link);
        for card in &mut outcome.artifacts {
            if let crate::desk::artifacts::DeskArtifact::PortComparison {
                voyage_linked,
                voyage,
                ..
            } = card
            {
                *voyage_linked = Some(true);
                if context
                    .app
                    .config
                    .phase2
                    .desk
                    .port_voyage_savings_configured()
                {
                    outcome.evidence[0]["voyage"] = json!(display);
                    *voyage = Some(display.clone());
                }
            }
        }
    }
    Ok((reply, outcome))
}

#[cfg(test)]
mod tests;
