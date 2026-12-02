//! The numbers of a reply and the evidence that holds them. A reply may state a
//! number only when a tool result that it cites, or a buyer message or attached
//! block that the model sees, holds the same number. A difference that the model
//! calculated is in neither, so the turn refuses it.
use chrono::{DateTime, Datelike, Utc};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

/// Each number of a text as written, such as "1,102.50" or "4". Digits that
/// follow an ASCII letter, a digit or an underscore are part of a name, such as
/// B100, Q1 or a hexadecimal identifier, and are not numbers. The hour after the
/// 'T' of a timestamp is a number. A sign is not part
/// of a number: a reply can say "19 below" for a difference of -19.
#[cfg(test)]
pub(super) fn numbers_in(text: &str) -> Vec<&str> {
    // Each number starts and ends at ASCII bytes, so both are character boundaries.
    number_spans(text.as_bytes())
        .into_iter()
        .map(|span| &text[span])
        .collect()
}

/// The byte range of each number of a reply that the number check reads: each
/// number of the text, except the labels of numbered lists.
fn reply_number_spans(reply: &str) -> Vec<Range<usize>> {
    let bytes = reply.as_bytes();
    let spans = number_spans(bytes);
    let labels: Vec<&Range<usize>> = spans
        .iter()
        .filter(|span| is_label_shaped(bytes, span))
        .collect();
    let skip_labels = is_numbered_list(bytes, &labels);
    spans
        .into_iter()
        .filter(|span| !(skip_labels && is_label_shaped(bytes, span)))
        .collect()
}

/// The reply has a number that the number check reads. The digits of a name,
/// such as B100 or Q1, and the labels of a numbered list are not numbers.
pub(super) fn has_numbers(reply: &str) -> bool {
    !reply_number_spans(reply).is_empty()
}

/// The byte range of each number of a text.
fn number_spans(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let starts_a_number = bytes[index].is_ascii_digit() && !follows_a_name(bytes, index);
        if !starts_a_number {
            index += 1;
            continue;
        }
        let end = number_end(bytes, index);
        spans.push(index..end);
        index = end;
    }
    spans
}

fn follows_a_name(bytes: &[u8], index: usize) -> bool {
    index > 0 && is_name_byte(bytes[index - 1]) && !follows_a_date_time_separator(bytes, index)
}

/// The 'T' that separates the date from the time of an RFC 3339 timestamp, as
/// in "2026-12-02T09:58:14Z", follows the day "-02". The hour after it is a
/// number, not part of a name.
fn follows_a_date_time_separator(bytes: &[u8], index: usize) -> bool {
    let Some(start) = index.checked_sub(4) else {
        return false;
    };
    match &bytes[start..index] {
        [b'-', tens, units, b'T'] => tens.is_ascii_digit() && units.is_ascii_digit(),
        _ => false,
    }
}

/// The most digits of a list label: a reply has fewer than 100 list items.
const MAX_LABEL_DIGITS: usize = 2;

/// The fewest label lines of a numbered list. One "1)" line can hide a number.
const MIN_LIST_ITEMS: usize = 2;

/// The number in `span` has the shape of a list label: at most two digits at the
/// start of a line (after spaces or tabs), then ")", "." or " -", then white
/// space or the end of the text. "2.5" and "3 -50" are numbers, not labels.
fn is_label_shaped(bytes: &[u8], span: &Range<usize>) -> bool {
    span.len() <= MAX_LABEL_DIGITS
        && starts_a_line(bytes, span.start)
        && label_mark_len(&bytes[span.end..]).is_some()
}

/// The label-shaped numbers of a reply are the labels of numbered lists: each
/// label is 1 or the next number after the previous label of its indent (the
/// previous label of the reply when its indent has none), one list has at least
/// two items, and each label has text after its mark on the same line. So a
/// reply can hold two lists, or a list in a list. Otherwise each of them is a
/// number to check.
fn is_numbered_list(bytes: &[u8], labels: &[&Range<usize>]) -> bool {
    let mut previous_label_at_indent: HashMap<usize, u8> = HashMap::new();
    let mut previous_label: Option<u8> = None;
    let mut longest_list = 0;
    for label in labels {
        let Some(value) = label_value(&bytes[label.start..label.end]) else {
            return false;
        };
        let indent = indent_of(bytes, label.start);
        let previous = previous_label_at_indent
            .get(&indent)
            .copied()
            .or(previous_label);
        let continues_a_list = previous.is_some_and(|previous| value == previous + 1);
        if value != 1 && !continues_a_list {
            return false;
        }
        previous_label_at_indent.insert(indent, value);
        previous_label = Some(value);
        longest_list = longest_list.max(usize::from(value));
    }
    let each_has_text = labels
        .iter()
        .all(|label| has_text_after_mark(bytes, label.end));
    longest_list >= MIN_LIST_ITEMS && each_has_text
}

/// The value of a label of at most two digits, written with no leading zero.
fn label_value(label: &[u8]) -> Option<u8> {
    if label.first() == Some(&b'0') {
        return None;
    }
    std::str::from_utf8(label).ok()?.parse().ok()
}

/// The number of spaces and tabs before `start` on its line.
fn indent_of(bytes: &[u8], start: usize) -> usize {
    bytes[..start]
        .iter()
        .rev()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count()
}

fn starts_a_line(bytes: &[u8], start: usize) -> bool {
    let line_start = start - indent_of(bytes, start);
    line_start == 0 || bytes[line_start - 1] == b'\n'
}

/// The length of the label mark at the start of `rest` when white space or the
/// end of the text follows the mark.
fn label_mark_len(rest: &[u8]) -> Option<usize> {
    let mark_len = match rest {
        [b')' | b'.', ..] => 1,
        [b' ', b'-', ..] => 2,
        _ => return None,
    };
    let after_mark = rest.get(mark_len);
    after_mark
        .is_none_or(u8::is_ascii_whitespace)
        .then_some(mark_len)
}

/// A character other than white space follows the label mark on its line.
fn has_text_after_mark(bytes: &[u8], label_end: usize) -> bool {
    let Some(mark_len) = label_mark_len(&bytes[label_end..]) else {
        return false;
    };
    bytes[label_end + mark_len..]
        .iter()
        .take_while(|byte| **byte != b'\n')
        .any(|byte| !byte.is_ascii_whitespace())
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The end of the number that starts at `start`: its digits, each group of three
/// digits after a comma, and a decimal fraction.
fn number_end(bytes: &[u8], start: usize) -> usize {
    let mut end = digits_end(bytes, start);
    while bytes.get(end) == Some(&b',') && is_thousands_group(bytes, end + 1) {
        end = digits_end(bytes, end + 1);
    }
    let has_fraction =
        bytes.get(end) == Some(&b'.') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit);
    if has_fraction {
        end = digits_end(bytes, end + 1);
    }
    end
}

fn digits_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    end
}

/// Exactly three digits start at `start`.
fn is_thousands_group(bytes: &[u8], start: usize) -> bool {
    digits_end(bytes, start) == start + 3
}

/// A number as text that compares by value: no group commas, no leading zeros
/// and no trailing zeros of a fraction. "1,102.50" and "1102.5" are both "1102.5".
fn comparable(number: &str) -> String {
    let plain = number.replace(',', "");
    let (whole, fraction) = plain.split_once('.').unwrap_or((plain.as_str(), ""));
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    }
}

/// The digits of a year, such as the 2027 of the window "2027-02".
const YEAR_DIGITS: usize = 4;

/// The number in `span` is part of a date or a time, such as each number of
/// "2027-02", "2026-12-02T09:58:14Z" or "09:58": a '-' or ':' joins it to the
/// next number, or a '-', ':' or the 'T' of a timestamp joins it to the one before.
fn is_date_time_part(bytes: &[u8], span: &Range<usize>) -> bool {
    let joined_to_previous = span.start >= 2
        && matches!(bytes[span.start - 1], b'-' | b':' | b'T')
        && bytes[span.start - 2].is_ascii_digit();
    let joined_to_next = matches!(bytes.get(span.end), Some(b'-' | b':'))
        && bytes.get(span.end + 1).is_some_and(u8::is_ascii_digit);
    joined_to_previous || joined_to_next
}

fn is_year(number: &str) -> bool {
    number.len() == YEAR_DIGITS && number.bytes().all(|byte| byte.is_ascii_digit())
}

/// A field whose name ends in "_count", such as offer_count, holds a count.
fn is_count_key(key: &str) -> bool {
    key.ends_with("_count")
}

// The words and signs that make a number of a reply a measure or a difference.
// The value of a count field holds a number of a reply unless the reply uses the
// number in one of these ways. The same lists serve each language of the replies.

/// Signs of a unit or a currency, compared without case. One of them directly
/// before or after a number makes it a measure: "$1", "1%", "1/mt", "1 美元", "1 吨".
const UNIT_SIGNS: [&str; 7] = ["us$", "$", "%", "/mt", "/t", "美元", "吨"];

/// Unit words, compared as whole words without case. One of them directly before
/// or after a number makes it a measure: "1 USD/mt", "USD 1", "1 mt", "1 tonnes".
const UNIT_WORDS: [&str; 8] = [
    "usd", "mt", "tonne", "tonnes", "ton", "tons", "dollar", "dollars",
];

/// Comparison words, compared as whole words without case. One of them in the
/// same clause and at most `COMPARISON_WORD_WINDOW` words before or after a number
/// makes it a difference: "1 below", "the spread is 1", "a difference of 1".
const COMPARISON_WORDS: [&str; 13] = [
    "below",
    "above",
    "under",
    "over",
    "cheaper",
    "higher",
    "lower",
    "more",
    "less",
    "difference",
    "spread",
    "premium",
    "discount",
];

/// The most words between a number and a comparison word of its clause.
const COMPARISON_WORD_WINDOW: usize = 2;

/// Chinese comparison words. Chinese text has no spaces between words, so one of
/// them in the run of Chinese characters directly before or after a number makes
/// it a difference: "低 1" (1 lower), "价差为 1" (the spread is 1), "便宜 1" (1 cheaper).
/// 低 also holds 低于 and 更低, 差 holds 价差, 差价, 差额 and 相差.
const CHINESE_COMPARISON_WORDS: [&str; 14] = [
    "低", "高", "便宜", "贵", "多", "少", "差", "溢价", "折价", "折扣", "贴水", "升水", "以上",
    "以下",
];

/// The characters that end a clause, in English and in Chinese text.
const CLAUSE_ENDS: [char; 17] = [
    '.', ',', ';', '!', '?', '(', ')', '\n', '。', '，', '；', '！', '？', '（', '）', '、', '\r',
];

/// The text of the clause of the reply before `start`.
fn clause_before(reply: &str, start: usize) -> &str {
    let before = &reply[..start];
    let clause_start = before
        .char_indices()
        .rev()
        .find(|(_, character)| CLAUSE_ENDS.contains(character))
        .map_or(0, |(index, character)| index + character.len_utf8());
    &before[clause_start..]
}

/// The text of the clause of the reply after `end`.
fn clause_after(reply: &str, end: usize) -> &str {
    let after = &reply[end..];
    let clause_end = after.find(CLAUSE_ENDS).unwrap_or(after.len());
    &after[..clause_end]
}

/// The words of ASCII letters and underscores of a text, in lower case.
fn ascii_words(text: &str) -> Vec<String> {
    text.split(|character: char| !(character.is_ascii_alphabetic() || character == '_'))
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// The word of ASCII letters at the start of a text, in lower case.
fn leading_ascii_word(text: &str) -> String {
    text.chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The word of ASCII letters at the end of a text, in lower case.
fn trailing_ascii_word(text: &str) -> String {
    let start = text
        .char_indices()
        .rev()
        .take_while(|(_, character)| character.is_ascii_alphabetic())
        .last()
        .map_or(text.len(), |(index, _)| index);
    text[start..].to_ascii_lowercase()
}

/// Chinese characters (letters that are not ASCII), as a run with no space.
fn is_chinese_letter(character: char) -> bool {
    !character.is_ascii() && character.is_alphanumeric()
}

/// The run of Chinese characters at the start of a text.
fn leading_chinese_run(text: &str) -> &str {
    let end = text
        .char_indices()
        .find(|(_, character)| !is_chinese_letter(*character))
        .map_or(text.len(), |(index, _)| index);
    &text[..end]
}

/// The run of Chinese characters at the end of a text.
fn trailing_chinese_run(text: &str) -> &str {
    let start = text
        .char_indices()
        .rev()
        .take_while(|(_, character)| is_chinese_letter(*character))
        .last()
        .map_or(text.len(), |(index, _)| index);
    &text[start..]
}

/// A unit or a currency is written directly before or after the number.
fn has_unit_next_to(before: &str, after: &str) -> bool {
    let before = before.trim_end().to_lowercase();
    let after = after.trim_start().to_lowercase();
    let sign_before = UNIT_SIGNS.iter().any(|sign| before.ends_with(sign));
    let sign_after = UNIT_SIGNS.iter().any(|sign| after.starts_with(sign));
    let word_before = UNIT_WORDS.contains(&trailing_ascii_word(&before).as_str());
    let word_after = UNIT_WORDS.contains(&leading_ascii_word(&after).as_str());
    sign_before || sign_after || word_before || word_after
}

/// A comparison word is next to the number in the same clause.
fn has_comparison_near(before: &str, after: &str) -> bool {
    let words_before = ascii_words(before);
    let near_before = words_before.iter().rev().take(COMPARISON_WORD_WINDOW);
    let words_after = ascii_words(after);
    let near_after = words_after.iter().take(COMPARISON_WORD_WINDOW);
    let english = near_before
        .chain(near_after)
        .any(|word| COMPARISON_WORDS.contains(&word.as_str()));
    let chinese_runs = [
        trailing_chinese_run(before.trim_end()),
        leading_chinese_run(after.trim_start()),
    ];
    let chinese = chinese_runs.iter().any(|run| {
        CHINESE_COMPARISON_WORDS
            .iter()
            .any(|word| run.contains(word))
    });
    english || chinese
}

/// The reply uses the number in `span` as a measure or a difference: a unit is
/// next to it, or a comparison word is near it in its clause.
fn is_measure_or_difference(reply: &str, span: &Range<usize>) -> bool {
    let before = clause_before(reply, span.start);
    let after = clause_after(reply, span.end);
    has_unit_next_to(before, after) || has_comparison_near(before, after)
}

/// The English month names, in full and in short, from January.
const MONTH_NAMES: [(&str, &str); 12] = [
    ("january", "jan"),
    ("february", "feb"),
    ("march", "mar"),
    ("april", "apr"),
    ("may", "may"),
    ("june", "jun"),
    ("july", "jul"),
    ("august", "aug"),
    ("september", "sep"),
    ("october", "oct"),
    ("november", "nov"),
    ("december", "dec"),
];

/// The calendar month after the month of the current time. A reply can state it
/// for "next month" with its year, also when the year is the next year: "January
/// 2027", "Jan 2027", "2027-01" or "2027年1月" in December 2026.
struct NextMonth {
    year: String,
    month: u32,
}

impl NextMonth {
    fn after(now: DateTime<Utc>) -> Self {
        let (year, month) = match now.month() {
            12 => (now.year() + 1, 1),
            month => (now.year(), month + 1),
        };
        Self {
            year: year.to_string(),
            month,
        }
    }

    fn two_digit_month(&self) -> String {
        format!("{:02}", self.month)
    }

    /// The number in `span` is the year or the month of this month, written as a date.
    fn is_written_at(&self, reply: &str, span: &Range<usize>) -> bool {
        let number = &reply[span.clone()];
        let before = &reply[..span.start];
        let after = &reply[span.end..];
        if number == self.year {
            return self.name_is_before(before)
                || after.starts_with(&format!("-{}", self.two_digit_month()))
                || after.starts_with(&format!("年{}月", self.month));
        }
        let month_after_year =
            number == self.two_digit_month() && before.ends_with(&format!("{}-", self.year));
        let chinese_month = number == self.month.to_string()
            && before.ends_with(&format!("{}年", self.year))
            && after.starts_with('月');
        month_after_year || chinese_month
    }

    /// The English name of this month, in full or in short, is the word before.
    fn name_is_before(&self, before: &str) -> bool {
        let word = trailing_ascii_word(before.trim_end());
        let index = usize::try_from(self.month - 1).unwrap_or(usize::MAX);
        MONTH_NAMES
            .get(index)
            .is_some_and(|(full, short)| word == *full || word == *short)
    }
}

/// The numbers that a set of tool results, buyer texts and the current time hold.
/// A value holds each number that has the same value. A small part of a date or a
/// time holds only the same part of a date or a time, and a count field holds only
/// a number that the reply does not use as a measure or a difference. So the month
/// 2 of "2027-02" or an offer_count of 1 does not hold a difference of 2 or 1 USD/mt
/// that the model calculated.
#[derive(Default)]
pub(super) struct NumberEvidence {
    values: HashSet<String>,
    /// As written, such as "02" or "58".
    date_time_parts: HashSet<String>,
    /// The values of count fields, in comparable form.
    counts: HashSet<String>,
    /// The month after the month of the current time, when the time is known.
    next_month: Option<NextMonth>,
}

impl NumberEvidence {
    pub(super) fn add_text(&mut self, text: &str) {
        let bytes = text.as_bytes();
        for span in number_spans(bytes) {
            let number = &text[span.clone()];
            let is_small_date_time_part = is_date_time_part(bytes, &span) && !is_year(number);
            if is_small_date_time_part {
                self.date_time_parts.insert(number.to_owned());
            } else {
                self.values.insert(comparable(number));
            }
        }
    }

    /// Each string and number of a JSON value. Object keys are names, and the
    /// length of an array is not evidence: a tool states each count that a reply
    /// needs as a field, such as product_count.
    pub(super) fn add_value(&mut self, value: &Value) {
        match value {
            Value::String(text) => self.add_text(text),
            Value::Number(number) => self.add_text(&number.to_string()),
            Value::Array(items) => {
                for item in items {
                    self.add_value(item);
                }
            }
            Value::Object(fields) => {
                for (key, field) in fields {
                    self.add_field(key, field);
                }
            }
            Value::Bool(_) | Value::Null => {}
        }
    }

    fn add_field(&mut self, key: &str, field: &Value) {
        match field {
            Value::Number(count) if is_count_key(key) => {
                self.counts.insert(comparable(&count.to_string()));
            }
            _ => self.add_value(field),
        }
    }

    /// The current time of the turn, as its first observation states it in
    /// current_time_utc: its year is a value, its other parts are date and time
    /// parts, and the month after its month can be written with its year.
    pub(super) fn add_current_time(&mut self, now: DateTime<Utc>, current_time_utc: &str) {
        self.add_text(current_time_utc);
        self.next_month = Some(NextMonth::after(now));
    }

    /// The numbers of `reply` that no evidence holds, as written and each one time.
    pub(super) fn unsupported<'a>(&self, reply: &'a str) -> Vec<&'a str> {
        let mut unsupported: Vec<&str> = Vec::new();
        for span in reply_number_spans(reply) {
            let number = &reply[span.clone()];
            if !self.holds(reply, &span) && !unsupported.contains(&number) {
                unsupported.push(number);
            }
        }
        unsupported
    }

    fn holds(&self, reply: &str, span: &Range<usize>) -> bool {
        let number = &reply[span.clone()];
        let value = comparable(number);
        self.values.contains(&value)
            || self.holds_as_date_time_part(reply, span)
            || self.holds_as_count(reply, span, &value)
            || self.holds_as_next_month(reply, span)
    }

    fn holds_as_date_time_part(&self, reply: &str, span: &Range<usize>) -> bool {
        let number = &reply[span.clone()];
        is_date_time_part(reply.as_bytes(), span) && self.date_time_parts.contains(number)
    }

    fn holds_as_count(&self, reply: &str, span: &Range<usize>, value: &str) -> bool {
        self.counts.contains(value) && !is_measure_or_difference(reply, span)
    }

    fn holds_as_next_month(&self, reply: &str, span: &Range<usize>) -> bool {
        self.next_month
            .as_ref()
            .is_some_and(|next_month| next_month.is_written_at(reply, span))
    }
}
