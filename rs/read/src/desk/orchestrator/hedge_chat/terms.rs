//! Bind each amount to one role, within one buyer message. Every word
//! outside a field must be a separator or an explicit spread question.
//! Joining fragments first could silently repair a broken price or sign.
use super::{LazyLock, Regex, amounts, hedge};
use crate::desk::tools::ToolOutput;
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};

const SIZE: &str = "quantity_mt";
const ENTRY: &str = "entry_usd_per_mt";
const ASK: &str = "physical_ask_usd_per_mt";
const EXIT: &str = "exit_bid_usd_per_mt";
const DELIVERY: &str = "delivery_usd_per_mt";
const FEES: &str = "other_costs_usd_per_mt";
const TARGET: &str = "target_usd_per_mt";
const NUMBER: &str = r"(?:[0-9]{1,3},[0-9]{3}|[0-9]{1,6})(?:\.[0-9]{1,6})?";
static FIELDS: LazyLock<Regex> = LazyLock::new(|| {
    let per = r"(?:\s*(?:/\s*(?:mt|公?吨|tonne)|per\s+(?:mt|tonne)))?";
    let unit = format!(r"(?:\s*(?:usd|美元))?{per}");
    let rate = format!(r"(?:\$|usd|每公?吨)?\s*{NUMBER}{unit}");
    let target = format!(r"(?:(?:\$|usd|每公?吨)\s*-?|-\s*\$?)?\s*{NUMBER}{unit}");
    let is = r"(?:['’]s|\s+is|\s+at|是|为)?\s*";
    Regex::new(&format!(r"(?ix)
        (?P<quantity_mt>
            (?:(?:i['’]m|i\s+am)\s+)?(?:matched\s+)?long(?:\s+(?:a\s+)?(?:matched\s+)?swap)?(?:\s+for)?\s*{NUMBER}\s*(?:mt|tonnes?)
            |(?:(?:i['’]m|i\s+am)\s+)?long\s+(?:a\s+)?matched\s+{NUMBER}\s*(?:mt|tonnes?)\s+swap
            |{NUMBER}\s*(?:mt|tonnes?)(?:\s+of\s+(?:bio[\s-]?methanol|biodiesel|vlsfo|hsfo|mgo))?
               (?:\s+in\s+(?:rotterdam|singapore|houston|dalian|busan|shanghai|los\s+angeles|santos))?\s*[.,]\s*(?:i['’]m|i\s+am)\s+long\s+(?:a\s+)?matched\s+swap
            |(?:掉期)?多头\s*{NUMBER}\s*公?吨
            |(?:我有\s*)?{NUMBER}\s*公?吨\s*[，,]?\s*(?:匹配的)?多头掉期)
      | (?P<entry_usd_per_mt>(?:at|@|(?:my\s+)?entry(?:\s+price)?|开仓价|建仓价){is}{rate})
      | (?P<physical_ask_usd_per_mt>(?:the\s+)?(?:physical(?:\s+ask)?|fuel(?:\s+ask)?|现货(?:卖价|价)?){is}{rate}|{rate}\s+(?:physical|fuel){per})
      | (?P<exit_bid_usd_per_mt>(?:the\s+)?(?:(?:swap\s+(?:exit\s+)?|exit\s+)bid|(?:掉期(?:平仓)?|平仓)买价){is}{rate}
            |{rate}\s+swap\s+(?:exit\s+)?bid{per})
      | (?P<delivery_usd_per_mt>
            (?:the\s+)?(?:delivery|barging|交付费|配送费?|驳船费){is}{rate}
            |(?:{rate}|no|zero)\s+(?:delivery|barging){per}
            |(?:delivery|barging)\s+(?:is\s+)?included|(?:没有|无|已含)(?:配送|交付|驳船)费)
      | (?P<other_costs_usd_per_mt>
            (?:other\s+(?:costs|fees|charges)|其[他它](?:费用|成本)){is}{rate}
            |(?:{rate}|no|zero)\s+(?:other|extra|additional)\s+(?:fees|costs|charges){per}
            |(?:没有|无)其[他它](?:费用|成本))
      | (?P<included>all\s+(?:fees|costs|charges)\s+included|全部费用已含|费用全包)
      | (?P<target_usd_per_mt>
            (?:(?:(?:am\s+i|are\s+we)\s+)?inside(?:\s+my)?
               |(?:my\s+)?(?:spread\s+)?target(?:\s+is)?(?:\s+(?P<strict>below|under))?
               |目标(?:价差)?(?:不超过|(?P<strict_zh>低于|小于))?)\s*{target}(?:\s+spread)?
            |is\s+my\s+{target}\s*spread\s+target\s+met|在\s*{target}的目标内吗|价差到\s*{target}\s*了吗)
    ")).unwrap()
});
static JOIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[\s.,，。;；?？+]|and(?:\s+a)?\b|plus\b|what['’]s the spread|每公?吨价差多少美元|加上|还有)*$").unwrap()
});
static VALUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(NUMBER).unwrap());

fn included(text: &str) -> bool {
    matches!(
        text.trim()
            .trim_end_matches(['.', '。'])
            .to_ascii_lowercase()
            .as_str(),
        "included" | "已含" | "已包含"
    )
}

fn zero_charge(text: &str) -> bool {
    included(text)
        || matches!(
            text.trim()
                .trim_end_matches(['.', '。'])
                .to_ascii_lowercase()
                .as_str(),
            "none" | "no" | "nope" | "zero" | "没有" | "无"
        )
}

pub(super) fn quote_like(text: &str) -> bool {
    static PRICE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)^(?:[$€£¥0-9]|usd\b|eur\b|physical\b|fuel\b|swap\s+(?:exit\s+)?bid\b|delivery\b|barging\b|exit\s+bid\b|other\s+(?:fees|costs)|(?:the\s+)?bid\b|买价|现货|掉期买价|配送|交付|其他费用|每公?吨)"
    ).unwrap()
    });
    zero_charge(text) || FIELDS.is_match(text) || PRICE.is_match(text.trim())
}

// An unqualified barging charge may be a flat price for the entire stem.
fn per_tonne(label: &str) -> bool {
    static PER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)/\s*(?:mt|公?吨|tonne)|per\s+(?:mt|tonne)|每公?吨").unwrap()
    });
    PER.is_match(label)
}

#[derive(Default)]
pub(super) struct Terms {
    fields: HashMap<&'static str, Decimal>,
    strict: bool,
    // An amount was given, but no per-tonne basis has been established.
    unqualified: HashSet<&'static str>,
    needs_rate: HashSet<&'static str>,
    barging: bool,
}

impl Terms {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let mut terms = Self::default();
        static BARGING: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)barging|驳船").unwrap());
        static TIME: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)\bat\s+[0-9]{3,4}$").unwrap());
        let mut after_size = false;
        let mut end = 0;
        for part in FIELDS.captures_iter(text) {
            let whole = part.get(0)?;
            let gap = &text[end..whole.start()];
            // Do not repair a malformed amount by giving the extra digits
            // to the next role ("physical 2060.12345620 delivery").
            let digit = whole.as_str().as_bytes()[0].is_ascii_digit();
            if !JOIN.is_match(gap)
                || (digit && gap.ends_with('.'))
                || (digit
                    && end > 0
                    && text.as_bytes()[end - 1].is_ascii_digit()
                    && matches!(gap, "" | "," | "，"))
            {
                return None;
            }
            end = whole.end();
            // Only the long position can bind a bare "at" or "@". After a
            // quote it might describe a time ("swap bid $2050 at 1400").
            if let Some(entry) = part.name(ENTRY)
                && entry.as_str().to_ascii_lowercase().starts_with(['a', '@'])
                && !after_size
            {
                continue;
            }
            after_size = part.name(SIZE).is_some();
            // An unconfirmed "delivery included?" is not a zero-cost quote.
            // Keep the other known prices and ask only for the missing one.
            if (part.name(TARGET).is_none() && text[end..].trim_start().starts_with(['?', '？']))
                || (part.name(DELIVERY).is_some() && TIME.is_match(whole.as_str()))
            {
                continue;
            }
            // Only a zero, absent or included charge can match without digits.
            let number = VALUE
                .find(whole.as_str())
                .map_or("0", |v| v.as_str())
                .replace(',', "");
            let mut amount = amounts::parse_exact(&number)?;
            terms.strict |= part.name("strict").is_some() || part.name("strict_zh").is_some();
            if whole.as_str().contains('-') && part.name(TARGET).is_some() {
                amount = -amount;
            }
            for key in [SIZE, ENTRY, ASK, EXIT, DELIVERY, FEES, TARGET] {
                let both = matches!(key, DELIVERY | FEES) && part.name("included").is_some();
                if both || part.name(key).is_some() {
                    if matches!(key, DELIVERY | FEES)
                        && !amount.is_zero()
                        && !per_tonne(whole.as_str())
                    {
                        terms.unqualified.insert(key);
                        if key == DELIVERY && BARGING.is_match(whole.as_str()) {
                            terms.barging = true;
                            terms.needs_rate.insert(key);
                        }
                    }
                    let maximum = if key == SIZE {
                        amounts::MAX_QUANTITY_MT
                    } else {
                        amounts::MAX_PRICE_USD
                    };
                    if amount.abs() > maximum
                        || (amount.is_zero() && matches!(key, SIZE | ENTRY | ASK | EXIT))
                        || terms.fields.insert(key, amount).is_some()
                    {
                        return None;
                    }
                }
            }
        }
        if !JOIN.is_match(&text[end..]) || terms.fields.is_empty() {
            return None;
        }
        // In a setup without a paired price list the buyer has not yet
        // answered a USD/MT question. A fee could apply to the entire stem.
        if terms.starts_position()
            && !(terms.fields.contains_key(ASK) && terms.fields.contains_key(EXIT))
        {
            terms.needs_rate.extend(&terms.unqualified);
        }
        terms.check_rates();
        Some(terms)
    }

    pub(super) fn starts_position(&self) -> bool {
        self.fields.contains_key(SIZE)
            && (self.fields.contains_key(ENTRY) || self.fields.contains_key(EXIT))
    }

    fn check_rates(&mut self) {
        // If an unlabeled fee would cost as much as the fuel itself, ask
        // for its unit before multiplying it by the entire stem. Check again
        // when the offer arrives later. An explicit per-tonne rate wins.
        if let Some(ask) = self.fields.get(ASK) {
            for &key in &self.unqualified {
                if self.fields.get(key).is_some_and(|charge| charge >= ask) {
                    self.needs_rate.insert(key);
                }
            }
        }
        for key in &self.needs_rate {
            self.fields.remove(key);
            self.unqualified.remove(key);
        }
    }

    pub(super) fn has_prices(&self) -> bool {
        [ENTRY, ASK, EXIT, DELIVERY, FEES]
            .iter()
            .all(|key| self.fields.contains_key(key))
    }

    fn missing_one(&self) -> Option<&'static str> {
        let mut missing = [ENTRY, ASK, EXIT, DELIVERY, FEES]
            .into_iter()
            .filter(|key| !self.fields.contains_key(key));
        let key = missing.next()?;
        missing.next().is_none().then_some(key)
    }

    pub(super) fn finish_bid(&mut self, price: &str) -> Option<()> {
        if self.missing_one()? != EXIT {
            return None;
        }
        self.fields.insert(EXIT, amounts::parse_exact(price)?);
        Some(())
    }

    // Only one outstanding field may accept a short answer. A bare
    // “none” is a charge, never an ask, a swap bid or two charges.
    pub(super) fn finish_one(&mut self, reply: &str) -> Option<()> {
        let key = self.missing_one()?;
        let amount = if zero_charge(reply) && matches!(key, DELIVERY | FEES) {
            // "No" to "How much per tonne?" cannot erase a quoted charge.
            if self.needs_rate.contains(key) && !included(reply) {
                return Some(());
            }
            Decimal::ZERO
        } else {
            static BID: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"(?i)^(?:(?:the\s+)?bid\b(?:['’]s|\s+is|\s+at)?|买价[是为]?)\s*")
                    .unwrap()
            });
            let rate = if key == EXIT {
                BID.replace(reply.trim(), "")
            } else {
                reply.into()
            };
            // Every single-field prompt above the buyer's reply explicitly
            // asks for USD/MT. A conflicting currency or unit still fails.
            amounts::parse_exact(&super::rate(&rate, true)?)?
        };
        self.fields.insert(key, amount);
        self.needs_rate.remove(key);
        self.check_rates();
        Some(())
    }

    pub(super) fn append(&mut self, extra: Self) -> Option<()> {
        if extra.fields.keys().any(|key| self.fields.contains_key(key)) {
            return None;
        }
        if extra
            .needs_rate
            .iter()
            .any(|key| self.fields.contains_key(key))
        {
            return None;
        }
        self.barging |= extra.barging;
        self.strict |= extra.strict;
        self.unqualified.extend(extra.unqualified);
        self.fields.extend(extra.fields);
        self.needs_rate.extend(extra.needs_rate);
        self.needs_rate.retain(|key| !self.fields.contains_key(key));
        self.check_rates();
        Some(())
    }

    pub(super) fn calculate(&self) -> Option<ToolOutput> {
        let price = |key| self.fields.get(key).copied().map(amounts::plain_text);
        let quotes = hedge::MatchedQuotes::parse(
            &price(ASK)?,
            &price(DELIVERY)?,
            &price(FEES)?,
            &price(EXIT)?,
        )
        .ok()?;
        hedge::supplied(
            *self.fields.get(SIZE)?,
            *self.fields.get(ENTRY)?,
            quotes,
            self.fields.get(TARGET).map(|value| (*value, self.strict)),
        )
    }

    pub(super) fn question(&self, zh: bool) -> String {
        let mut missing = Vec::new();
        for (key, en, cn) in [
            (ENTRY, "swap entry", "掉期开仓价"),
            (ASK, "fuel ask", "现货卖价"),
            (EXIT, "swap exit bid", "掉期平仓买价"),
            if self.barging {
                (DELIVERY, "barging", "驳船费")
            } else {
                (DELIVERY, "delivery", "配送费")
            },
            (FEES, "other fees", "其他费用"),
        ] {
            if !self.fields.contains_key(key) {
                missing.push(if zh { cn } else { en });
            }
        }
        if let Some(key) = self.missing_one() {
            return match (key, zh) {
                (FEES, true) if self.needs_rate.contains(FEES) => {
                    "其他费用折合每吨多少美元？".into()
                }
                (FEES, false) if self.needs_rate.contains(FEES) => {
                    "What are those fees per tonne in USD?".into()
                }
                (FEES, true) => "还有其他费用吗？有的话，每吨多少美元？".into(),
                (FEES, false) => "Any other fees? If so, how much per tonne in USD?".into(),
                (DELIVERY, true) if self.barging => "驳船费折合每吨多少美元？".into(),
                (DELIVERY, false) if self.barging => "How much is barging per tonne in USD?".into(),
                (DELIVERY, true) if self.needs_rate.contains(DELIVERY) => {
                    "配送费折合每吨多少美元？".into()
                }
                (DELIVERY, false) if self.needs_rate.contains(DELIVERY) => {
                    "How much is delivery per tonne in USD?".into()
                }
                (DELIVERY, true) => "需要另付配送费吗？需要的话，每吨多少美元？".into(),
                (DELIVERY, false) => "Is delivery extra? If so, how much per tonne in USD?".into(),
                (_, true) => format!("{}是多少美元/吨？", missing[0]),
                (_, false) => format!("What’s the {} in USD/MT?", missing[0]),
            };
        }
        if zh {
            return format!("{}各是多少美元/吨？", missing.join("、"));
        }
        let last = missing.pop().unwrap_or_default();
        let list = if missing.is_empty() {
            last.to_owned()
        } else {
            format!("{} and {last}", missing.join(", "))
        };
        format!("What do you have for {list} in USD/MT?")
    }
}
