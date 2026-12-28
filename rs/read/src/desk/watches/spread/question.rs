//! Narrow shortcuts for a follow-up to one spread calculation. Match the
//! complete turn. Anything with additional context stays in normal chat.
use super::evidence::Charge;
use crate::desk::amounts::{MAX_PRICE_USD, parse_exact, plain_text};
use regex::Regex;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::sync::LazyLock;

static DELIVERY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)^(?:",
        r"how\s+much\s+(?:room|headroom)\s+(?:is\s+there|do\s+i\s+have)\s+for\s+",
        r"(?:delivery|barging|barge)(?:\s+(?:fees?|costs?|charges?))?",
        r"|how\s+much\s+(?:more\s+)?can\s+(?:barging|delivery)\s+(?:go\s+up|rise|increase)",
        r"|(?:驳运费|驳船费|配送费|运费)(?:还能涨多少|还有多少(?:上涨)?空间)",
        r")$",
    ))
    .unwrap()
});

static BID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)^(?:",
        r"what\s+(?:minimum\s+)?(?:swap(?:\s+exit)?|exit)\s+bid\s+(?:do|would)\s+(?:i|we)\s+need",
        r"|what(?:['’]s|\s+is)\s+(?:the|my)\s+minimum\s+swap\s+bid",
        r"|(?:我)?需要(?:什么(?:样)?|多少|多高)(?:的)?(?:掉期|平仓)买(?:入)?价",
        r"|(?:掉期|平仓)买(?:入)?价(?:至少)?(?:需要|要|得)?多少(?:才行)?",
        r")$",
    ))
    .unwrap()
});

// The buyer's ceiling for delivered fuel is distinct from the delivery
// charge alone, the swap bid and a particular supplier's current quote.
static OFFER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)^(?:",
        r"what(?:['’]s|\s+is)\s+(?:",
        r"the\s+most\s+(?:i|we)\s+can\s+pay\s+(?:delivered|for\s+(?:(?:the\s+)?(?:delivered\s+)?fuel|the\s+physical))",
        r"|(?:my|our)\s+delivered\s+(?:fuel\s+)?price\s+limit",
        r"|(?:my|our|the)\s+max(?:imum)?\s+delivered\s+(?:fuel\s+)?price",
        r"|the\s+highest\s+delivered\s+(?:fuel\s+)?price\s+(?:i|we)\s+can\s+pay",
        r"|the\s+highest\s+delivered\s+(?:supplier\s+)?(?:quote|offer)\s+(?:i|we)\s+can\s+accept)",
        r"|how\s+much\s+can\s+(?:i|we)\s+pay\s+delivered",
        r"|(?:燃料|燃油|船燃)?到船价最高(?:是|能到)?多少",
        r"|(?:我|我们)最多能付多少(?:油价|到船价)",
        r"|含配送费[，,]?\s*我(?:们)?最多能出多少",
        r")$",
    ))
    .unwrap()
});

static MARGIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)^(?:",
        r"how\s+much\s+(?:(?:would|does)\s+(?:that|this)|would\s+i)\s+save\s+",
        r"(?:across|on|for)\s+the\s+(?:whole|entire)\s+stem",
        r"|how\s+(?:far|much)\s+(?:below|above|under)\s+(?:my|the)\s+target\s+is\s+(?:that|this|it)",
        r"|how\s+far\s+are\s+we\s+from\s+(?:(?:our|the)\s+)?target",
        r"|(?:这样|那)?整船(?:一共|总共)?(?:能|可以)?省多少(?:钱|美元)?",
        r"|(?:这|那)?比(?:我的)?目标(?:价差)?(?:低|高)多少",
        r"|(?:离|距离)(?:我的)?目标(?:价差)?还差多少",
        r")$",
    )).unwrap()
});

// Keep the optional amount separate from the verb. "Up to" names the
// resulting price, whereas "up by" names the increment.
static RISE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)^(?:",
        r"what\s+if\s+(?P<total>total\s+)?(?:barging|delivery|barge)(?:\s+(?:fees?|costs?|charges?))?\s+",
        r"(?:go(?:es)?\s+up|rises?|increases?)(?:\s+(?:by\s+)?(?P<en>.+))?",
        r"|(?P<condition>如果|要是|假如)?(?P<whole>整船|全船|整个航次)?(?:驳运费|驳船费|配送费|运费)\s*",
        r"(?:(?P<before>每公?吨)|(?P<sum>总额|总共|合计))?\s*",
        r"(?:上涨|涨|上调|增加)(?:了)?\s*(?P<zh>.*?)\s*(?P<how>呢|怎么办|会怎样|会怎么样)?",
        r")$",
    ))
    .unwrap()
});

// A rate or total needs exactly one unit and one USD label. A delivery
// update or increase may state its unit before the verb (每吨涨...).
fn amount(raw: &str, frame: Option<&regex::Captures<'_>>) -> Option<Charge> {
    static AMOUNT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?ix)^(?:(?P<per>每公?吨)|(?P<whole>整船|全船|整个航次))?\s*",
            r"(?P<currency>us\$|\$|usd|美元)?\s*",
            r"(?P<number>(?:[0-9]{1,11}|[0-9]{1,3}(?:,[0-9]{3}){1,3})(?:\.[0-9]{1,6})?)",
            r"\s*(?P<usd>usd|美元)?\s*",
            r"(?:(?P<unit>每公?吨|/\s*公?吨|(?:/|per\s+)\s*(?:mt|tonne|metric\s+ton))",
            r"|(?P<total>(?:in\s+)?total|(?:for|across)\s+the\s+(?:(?:whole|entire)\s+)?(?:stem|voyage)|整船|全船|整个航次))?$",
        )).unwrap()
    });
    let parts = AMOUNT.captures(raw)?;
    if parts.name("currency").is_some() == parts.name("usd").is_some() {
        return None;
    }
    let prefix = |name: &str| frame.and_then(|r| r.name(name));
    let rates = [prefix("before"), parts.name("per"), parts.name("unit")]
        .into_iter()
        .flatten()
        .count();
    let totals = [
        prefix("total"),
        prefix("command_total"),
        prefix("whole"),
        prefix("sum"),
        parts.name("whole"),
        parts.name("total"),
    ]
    .into_iter()
    .flatten()
    .count();
    let number = parts["number"].replace(',', "");
    let digits = number.split('.').next()?.len();
    let limit = match (rates, totals) {
        (1, 0) if digits <= 6 => MAX_PRICE_USD,
        (0, 1) if digits <= 11 => Decimal::from(10_000_000_000_u64),
        _ => return None,
    };
    let value = parse_exact(&number)?;
    // Delivery may be revised down to zero. Supplier offers and hypothetical
    // increases must remain strictly positive.
    (value <= limit && (value > Decimal::ZERO || prefix("revision").is_some())).then_some(Charge {
        value,
        total: totals == 1,
    })
}

// Match an absolute delivery amount, never a delta or a hypothetical.
// “Up by $7/MT” and “now $7/MT” describe different prices.
pub(super) fn delivery_update(text: &str) -> Option<Charge> {
    static UPDATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?ix)^(?P<revision>",
            r"(?:the\s+)?(?P<total>total\s+)?(?:barge|barging|delivery)(?:\s+(?:cost|fee|charge)s?)?\s+",
            r"(?:is\s+now|are\s+now|now|(?:has\s+)?changed\s+to)\s+",
            r"|(?:please\s+)?(?:change|update|set)\s+(?:the\s+)?(?P<command_total>total\s+)?(?:barge|barging|delivery)",
            r"(?:\s+(?:cost|fee|charge)s?)?\s+to\s+",
            r"|(?:把|将)?(?P<whole>整船|全船|整个航次)?(?:驳运费|驳船费|配送费|运费)",
            r"(?:(?P<before>每公?吨)|(?P<sum>总额|合计))?(?:改成|改为|更新为|调到|现在是|现在为)",
            r")\s*(?P<amount>.+)$",
        )).unwrap()
    });
    let text = text.trim();
    if text.len() > 240 || text.contains(['\n', '\r']) {
        return None;
    }
    let text = text.strip_suffix(['.', '。']).unwrap_or(text);
    let frame = UPDATE.captures(text)?;
    amount(frame.name("amount")?.as_str().trim(), Some(&frame))
}

// Strip only a complete hypothetical question and one explicit delivery
// basis. The remainder must be one exact USD/MT price, with no caveats.
fn supplier_offer(question: &str) -> Option<Value> {
    static FRAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?ix)^(?:would\s+(?P<would>.+)\s+work",
            r"|what\s+if\s+(?:(?:the\s+)?supplier\s+(?:quotes|offers)\s+|it(?:['’]s|\s+is)\s+)?(?P<what>.+)",
            r"|(?:如果|要是|假如)?(?:供应商报(?:价)?)?(?P<zh>.+?)(?:可以吗|行吗|合适吗|能达标吗|呢))$",
        )).unwrap()
    });
    static TERMS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?ix)^(?:",
            r"(?:到船价[为是]?|含配送费|(?:the\s+)?delivered\s+price\s+is)\s*(?P<included>.+)",
            r"|(?:不含配送费|(?:the\s+)?price\s+before\s+delivery\s+is)\s*(?P<excluded>.+)",
            r"|(?P<before>.+?)(?:\s+before\s+delivery|\s*[,，]?\s*不含配送费)",
            r"|(?P<delivered>.+?)(?:\s+delivered|\s*[,，]?\s*含配送费)",
            r")$",
        ))
        .unwrap()
    });
    let frame = FRAME.captures(question)?;
    let terms = frame
        .name("would")
        .or_else(|| frame.name("what"))
        .or_else(|| frame.name("zh"))?;
    let offer = TERMS.captures(terms.as_str().trim())?;
    let (basis, raw) = if let Some(rate) = offer.name("excluded").or_else(|| offer.name("before")) {
        ("before_delivery", rate)
    } else {
        (
            "delivered",
            offer.name("included").or_else(|| offer.name("delivered"))?,
        )
    };
    let Charge {
        value: price,
        total: false,
    } = amount(raw.as_str().trim(), None)?
    else {
        return None;
    };
    Some(json!({"kind":"supplier_offer", "usd_per_mt":plain_text(price), "basis":basis}))
}

pub(super) fn parse(text: &str) -> Option<Value> {
    let text = text.trim();
    if text.len() > 240 || text.contains(['\n', '\r']) {
        return None;
    }
    let question = text
        .strip_suffix(['?', '？', '.', '。'])
        .unwrap_or(text)
        .trim_end();
    if matches!(
        question.to_ascii_lowercase().as_str(),
        "what changed"
            | "what moved"
            | "what changed on the spread"
            | "why did the spread move"
            | "how did the spread change"
            | "有什么变化"
            | "哪里变了"
            | "价差怎么变了"
            | "价差有什么变化"
    ) {
        return Some(json!({"kind": "movement"}));
    }
    for (kind, pattern) in [
        ("delivery", &DELIVERY),
        ("bid", &BID),
        ("offer", &OFFER),
        ("margin", &MARGIN),
    ] {
        if pattern.is_match(question) {
            return Some(json!({"kind": kind}));
        }
    }
    let Some(rise) = RISE.captures(question) else {
        return supplier_offer(question);
    };
    // A price report such as “驳运费涨了” is not a hypothetical.
    if rise.name("zh").is_some()
        && rise.name("how").is_none()
        && !(rise.name("condition").is_some() && text.ends_with(['?', '？']))
    {
        return None;
    }
    let raw = rise
        .name("en")
        .or_else(|| rise.name("zh"))
        .map_or("", |m| m.as_str())
        .trim();
    if raw.is_empty() {
        return ["before", "total", "whole", "sum"]
            .iter()
            .all(|name| rise.name(name).is_none())
            .then(|| json!({"kind": "delivery"}));
    }
    let change = amount(raw, Some(&rise))?;
    Some(if change.total {
        json!({"kind":"delivery_total_increase","usd_total":plain_text(change.value)})
    } else {
        json!({"kind":"delivery_increase","usd_per_mt":plain_text(change.value)})
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_complete_bilingual_questions() {
        for (text, kind) in [
            ("What changed?", "movement"),
            ("价差怎么变了？", "movement"),
            ("What if barging goes up?", "delivery"),
            ("How much can barging rise?", "delivery"),
            ("驳运费还能涨多少？", "delivery"),
            ("How much room is there for delivery?", "delivery"),
            ("How much headroom do I have for barge fees?", "delivery"),
            ("如果驳运费涨了呢？", "delivery"),
            ("配送费还能涨多少？", "delivery"),
            ("What swap bid do I need?", "bid"),
            ("  What exit bid would I need  ", "bid"),
            ("我需要什么样的掉期买价？", "bid"),
            ("掉期买价至少要多少？", "bid"),
            ("掉期买价要多少才行？", "bid"),
            ("What’s the most I can pay for fuel?", "offer"),
            ("What’s the most I can pay delivered?", "offer"),
            ("What's the max delivered fuel price?", "offer"),
            ("How much can I pay delivered?", "offer"),
            ("What's my delivered price limit?", "offer"),
            ("What's the highest delivered price I can pay?", "offer"),
            ("What's the most I can pay for the physical?", "offer"),
            (
                "What is the highest delivered supplier quote we can accept?",
                "offer",
            ),
            ("燃料到船价最高多少？", "offer"),
            ("我最多能付多少油价？", "offer"),
            ("含配送费我最多能出多少？", "offer"),
            ("How much would that save across the whole stem?", "margin"),
            ("How far below my target is that?", "margin"),
            ("How far are we from target?", "margin"),
            ("这样整船能省多少钱？", "margin"),
            ("比我的目标价差低多少？", "margin"),
        ] {
            assert_eq!(parse(text), Some(json!({"kind": kind})), "{text}");
        }
        for (text, price, basis) in [
            ("Would $2,086/MT delivered work?", "2086", "delivered"),
            (
                "Would $2,068/MT before delivery work?",
                "2068",
                "before_delivery",
            ),
            ("What if $2,086/MT delivered?", "2086", "delivered"),
            (
                "What if the supplier quotes $2,068/MT before delivery?",
                "2068",
                "before_delivery",
            ),
            (
                "What if the supplier offers 2,086.50 USD per tonne delivered?",
                "2086.5",
                "delivered",
            ),
            (
                "What if the delivered price is USD 100,000/MT?",
                "100000",
                "delivered",
            ),
            (
                "What if the price before delivery is $0.000001/MT?",
                "0.000001",
                "before_delivery",
            ),
            ("如果到船价是每吨2,086美元呢？", "2086", "delivered"),
            ("如果不含配送费每吨2,068美元呢？", "2068", "before_delivery"),
            (
                "如果供应商报价 2086 美元/吨，含配送费呢？",
                "2086",
                "delivered",
            ),
            ("每吨2068美元不含配送费可以吗？", "2068", "before_delivery"),
        ] {
            assert_eq!(
                parse(text),
                Some(json!({
                    "kind":"supplier_offer", "usd_per_mt": price, "basis":basis
                })),
                "{text}"
            );
        }
    }

    #[test]
    fn keeps_an_explicit_positive_increment_exact() {
        for (text, rate) in [
            ("What if barging goes up by $5/MT?", "5"),
            ("What if delivery rises by 5.00 USD per tonne?", "5"),
            ("What if barge fees go up USD 0.000001/mt?", "0.000001"),
            ("如果驳运费涨了5美元/吨呢？", "5"),
            ("如果驳运费涨5美元/公吨？", "5"),
            ("驳船费每吨上涨 5.10 美元会怎样？", "5.1"),
            ("如果配送费增加每吨 5 美元呢？", "5"),
        ] {
            assert_eq!(
                parse(text),
                Some(json!({"kind": "delivery_increase", "usd_per_mt": rate})),
                "{text}"
            );
        }
        for (text, total) in [
            ("What if barging goes up by $5 for the whole stem?", "5"),
            (
                "What if barging goes up by $3,500 for the whole stem?",
                "3500",
            ),
            (
                "What if barging goes up by $1,753.50 for the whole stem?",
                "1753.5",
            ),
            ("What if delivery rises by 3500 USD for the voyage?", "3500"),
            (
                "What if total barge fees increase by US$0.000001?",
                "0.000001",
            ),
            (
                "What if delivery goes up by $10,000,000,000.000000 in total?",
                "10000000000",
            ),
            ("如果整船驳运费增加 3,500 美元呢？", "3500"),
            ("如果整个航次配送费涨了3500美元？", "3500"),
            ("驳船费总共上涨 1,753.50 美元会怎样？", "1753.5"),
        ] {
            assert_eq!(
                parse(text),
                Some(json!({"kind": "delivery_total_increase", "usd_total": total})),
                "{text}"
            );
        }
    }

    #[test]
    fn leaves_ambiguous_amounts_and_other_intents_in_chat() {
        for rate in [
            "5",
            "$5",
            "5/MT",
            "5 EUR/MT",
            "$5/ton",
            "$5/bbl",
            "$5/stem",
            "$5 flat",
            "3500 for the whole stem",
            "3500 EUR for the whole stem",
            "$5/MT for the whole stem",
            "$3,50 in total",
            "$0 total",
            "-$3500 total",
            "$10,000,000,000.000001 total",
            "$0.0000001 total",
            "$3500 for the whole stem if fuel falls",
            "$0/MT",
            "-$5/MT",
            "$100001/MT",
            "$0.0000001/MT",
            "$1e2/MT",
            "$5 USD/MT",
            "$5/MT or $10/MT",
            "$5/MT if the slot is confirmed",
        ] {
            assert!(
                parse(&format!("What if barging goes up by {rate}?")).is_none(),
                "{rate}"
            );
        }
        for text in [
            "What if barging goes up to $5/MT?",
            "What if barging goes up to $3,500 total?",
            "What if total barge fees increase by $5/MT?",
            "What if total barge fees increase by $5 total?",
            "Barging goes up by $3,500 for the whole stem.",
            "What if barging goes up by $5/MT for Aurora?",
            "What swap bid do I need if delivery changes?",
            "What swap bid do I need? Place it.",
            "What swap bid do I need and how much would that save?",
            "How much can I pay?",
            "What's the most I can pay for delivery?",
            "What's my delivered price limit for Aurora?",
            "What's my delivered price limit at a $905 swap bid?",
            "What's the highest delivered quote from Shell?",
            "What's the most I can pay for fuel? Book it.",
            "Accept the highest delivered offer.",
            "Would $2,086 delivered work?",
            "Would 2086/MT delivered work?",
            "Would $2,086/MT work?",
            "Would $2,086/MT all-in work?",
            "Would $2,086/MT delivered before delivery work?",
            "Would $2,086 for the whole stem delivered work?",
            "Would $2,086/MT delivered work if the bid rises?",
            "Would a $5/MT delivery fee work?",
            "Would a $2,086/MT delivered target work?",
            "Would $2,086/MT delivered work? Book it.",
            "What if delivery is $2,086/MT?",
            "What if the supplier quotes $2,086/MT delivered for Aurora?",
            "What if the supplier offers $2,086/MT delivered and waives fees?",
            "What if the supplier quotes 2086 EUR/MT delivered?",
            "What if $0/MT delivered?",
            "What if $100000.000001/MT before delivery?",
            "What if $2,086.0000001/MT delivered?",
            "$2,086/MT delivered.",
            "Tell me what swap bid do I need?",
            "Book delivery.",
            "5",
            "",
            "如果驳运费涨了5美元呢？",
            "驳运费涨了5美元/吨。",
            "如果驳运费涨到5美元/吨呢？",
            "如果驳运费每吨涨5美元/吨呢？",
            "如果驳运费涨了5美元一船呢？",
            "如果整船驳运费每吨增加5美元呢？",
            "如果整船驳运费增加5美元/吨呢？",
            "如果整船驳运费增加3500元呢？",
            "整船驳运费增加3500美元。",
            "如果驳运费每吨涨了5元呢？",
            "如果驳运费涨了5美元/吨，价差还合适吗？",
            "Aurora 的掉期买价至少要多少？",
            "掉期买价至少要多少？帮我下单。",
            "我最多能付多少？",
            "燃料到船价最高多少？按每吨900美元算。",
            "燃料到船价最高多少？直接帮我订。",
            "供应商的到船价是多少？",
            "如果到船价是每吨2,086元呢？",
            "如果到船价是2086美元呢？",
            "如果到船价是每吨2086美元，不含配送费呢？",
            "如果配送费是每吨18美元呢？",
            "如果目标是每吨2,086美元含配送费呢？",
            "不含配送费每吨2068美元，可以下单吗？",
            "到船价是每吨2086美元。",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
