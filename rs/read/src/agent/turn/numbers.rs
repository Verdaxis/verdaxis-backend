//! The numbers of a reply and the evidence that holds them. A reply may state a
//! number only when a tool result that it cites, or a buyer message or attached
//! block that the model sees, holds the same number. A difference that the model
//! calculated is in neither, so the turn refuses it.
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

/// The most words after a number that can name what a count field counts, as in
/// "2 matching offers".
const COUNT_NOUN_WINDOW: usize = 2;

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

/// The words of a count field's name that name what it counts: "bid_order_count"
/// counts bid orders. A field that does not end in "_count" is not a count.
fn counted_words(key: &str) -> Option<Vec<String>> {
    let name = key.strip_suffix("_count")?;
    let words = name
        .split('_')
        .filter(|word| !word.is_empty() && *word != "total")
        .map(str::to_owned)
        .collect();
    Some(words)
}

/// The first words after a number, in lower case and singular, up to the end of
/// its clause: "2 matching offers; ..." gives "matching" and "offer".
fn words_after(text: &str, number_end: usize) -> Vec<String> {
    let rest = &text[number_end..];
    let clause_end = rest.find(['.', ',', ';', ':', '!', '?', '(', ')', '\n']);
    let clause = &rest[..clause_end.unwrap_or(rest.len())];
    clause
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(COUNT_NOUN_WINDOW)
        .map(singular_lower_case)
        .collect()
}

fn singular_lower_case(word: &str) -> String {
    let lower = word.to_lowercase();
    match lower.strip_suffix('s') {
        Some(singular) => singular.to_owned(),
        None => lower,
    }
}

/// The numbers that a set of tool results and buyer texts holds. A value holds
/// each number that has the same value. A small part of a date or a time holds
/// only the same part of a date or a time, and a count field holds only a count
/// of the thing that it counts. So the month 2 of "2027-02" or an offer_count of
/// 1 does not hold a difference of 2 or 1 USD/mt that the model calculated.
#[derive(Default)]
pub(super) struct NumberEvidence {
    values: HashSet<String>,
    /// As written, such as "02" or "58".
    date_time_parts: HashSet<String>,
    /// The words that name what is counted, for each count value.
    counts: HashMap<String, HashSet<String>>,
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
        match (counted_words(key), field) {
            (Some(words), Value::Number(count)) => self.add_count(&count.to_string(), words),
            _ => self.add_value(field),
        }
    }

    fn add_count(&mut self, count: &str, words: Vec<String>) {
        let counted = self.counts.entry(comparable(count)).or_default();
        counted.extend(words);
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
    }

    fn holds_as_date_time_part(&self, reply: &str, span: &Range<usize>) -> bool {
        let number = &reply[span.clone()];
        is_date_time_part(reply.as_bytes(), span) && self.date_time_parts.contains(number)
    }

    fn holds_as_count(&self, reply: &str, span: &Range<usize>, value: &str) -> bool {
        let Some(counted) = self.counts.get(value) else {
            return false;
        };
        words_after(reply, span.end)
            .iter()
            .any(|word| counted.contains(word))
    }
}
