//! The numbers of a reply and the evidence that holds them. A reply may state a
//! number only when a tool result that it cites, or a buyer message or attached
//! block that the model sees, holds the same number. A difference that the model
//! calculated is in neither, so the turn refuses it.
use serde_json::Value;
use std::{collections::HashSet, ops::Range};

/// Each number of a text as written, such as "1,102.50" or "4". Digits that
/// follow an ASCII letter, a digit or an underscore are part of a name, such as
/// B100, Q1 or a hexadecimal identifier, and are not numbers. The hour after the
/// 'T' of a timestamp is a number. A sign is not part
/// of a number: a reply can say "19 below" for a difference of -19.
pub(super) fn numbers_in(text: &str) -> Vec<&str> {
    // Each number starts and ends at ASCII bytes, so both are character boundaries.
    number_spans(text.as_bytes())
        .into_iter()
        .map(|span| &text[span])
        .collect()
}

/// The numbers of a reply that the number check reads: each number of the text,
/// except the labels of a numbered list.
fn reply_numbers(reply: &str) -> Vec<&str> {
    let bytes = reply.as_bytes();
    let spans = number_spans(bytes);
    let labels: Vec<&Range<usize>> = spans
        .iter()
        .filter(|span| is_label_shaped(bytes, span))
        .collect();
    let skip_labels = is_numbered_list(bytes, &labels);
    spans
        .iter()
        .filter(|span| !(skip_labels && is_label_shaped(bytes, span)))
        .map(|span| &reply[span.clone()])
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

/// The label-shaped numbers of a reply are the labels of a numbered list: there
/// are at least two, they are 1, 2, 3, ... in order, and each one has text after
/// its mark on the same line. Otherwise each of them is a number to check.
fn is_numbered_list(bytes: &[u8], labels: &[&Range<usize>]) -> bool {
    let counts_from_one = labels.iter().enumerate().all(|(position, label)| {
        let expected = (position + 1).to_string();
        bytes.get(label.start..label.end) == Some(expected.as_bytes())
    });
    let each_has_text = labels
        .iter()
        .all(|label| has_text_after_mark(bytes, label.end));
    labels.len() >= MIN_LIST_ITEMS && counts_from_one && each_has_text
}

fn starts_a_line(bytes: &[u8], start: usize) -> bool {
    let indent = bytes[..start]
        .iter()
        .rev()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count();
    let line_start = start - indent;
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

/// The numbers that a set of tool results and buyer texts holds.
#[derive(Default)]
pub(super) struct NumberEvidence {
    numbers: HashSet<String>,
}

impl NumberEvidence {
    pub(super) fn add_text(&mut self, text: &str) {
        let numbers = numbers_in(text).into_iter().map(comparable);
        self.numbers.extend(numbers);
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
                for field in fields.values() {
                    self.add_value(field);
                }
            }
            Value::Bool(_) | Value::Null => {}
        }
    }

    /// The numbers of `reply` that no evidence holds, as written and each one time.
    pub(super) fn unsupported<'a>(&self, reply: &'a str) -> Vec<&'a str> {
        let mut unsupported: Vec<&str> = Vec::new();
        for number in reply_numbers(reply) {
            let held = self.numbers.contains(&comparable(number));
            if !held && !unsupported.contains(&number) {
                unsupported.push(number);
            }
        }
        unsupported
    }
}
