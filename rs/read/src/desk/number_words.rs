//! English number words in transcripts of speech. A live model's transcript
//! may spell an amount out ("seven hundred dollars per tonne"), so the price
//! guard reads such words as an exact number before it checks figures (see
//! `orchestrator::guard_reply`).
//!
//! A run of number words is read as people say amounts:
//!
//! * `seven hundred and forty-eight` is 748, `two thousand` is 2000 and
//!   `a hundred` is 100;
//! * `six fifty` and `seven forty-eight` are 650 and 748: a number below
//!   twenty directly before a tens or teens word names hundreds;
//! * `point` and digit words add decimals: `seven forty point two five` is
//!   740.25;
//! * `minus` or `negative` right before a run makes it negative: `minus
//!   seven hundred` is -700. The same words before an amount in digits are
//!   a minus sign too, also before its currency (see
//!   [`with_signed_digits`]): `minus 700` is `-700` and `minus USD 700` is
//!   `-USD 700`.
//!
//! Words that do not continue the run end it, so `seven four` is two numbers
//! and `one moment` is the number 1 before a word. In `between seven hundred
//! and nine hundred`, `and` joins the two endpoints of a range, so the run
//! ends before it: the text has two numbers, 700 and 900. Only whitespace and
//! hyphens may join the words of one run. A run starts with a number below
//! one hundred or with `a`: a scale word alone (`hundreds of ships`) is no
//! number, and in `one point five million` the scale word stays text, which
//! the guard reads as a scale (`1.5 million`).
use rust_decimal::Decimal;

/// Words right before an amount, in words or in digits, that make it
/// negative.
const SIGN_WORDS: [&str; 2] = ["minus", "negative"];
/// The word that opens a range whose endpoints `and` joins: `between seven
/// hundred and nine hundred`.
const RANGE_OPENER: &str = "between";

/// One run of number words in a text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SpokenNumber {
    /// The byte range of the run in the text, with its sign word.
    pub start: usize,
    pub end: usize,
    pub value: Decimal,
}

/// The kind of one number word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Word {
    /// `zero` to `nine`.
    Digit(u32),
    /// `ten` to `nineteen`.
    Teen(u32),
    /// `twenty` to `ninety`.
    Tens(u32),
    Hundred,
    /// `thousand`, `million` and `billion`, with their multiplier.
    Scale(u64),
    /// `point`, before the decimals.
    Point,
    /// `and` inside a number: `seven hundred and fifty`.
    And,
    /// `a` before a scale word: `a hundred`, `a thousand`.
    A,
}

fn word_kind(word: &str) -> Option<Word> {
    const DIGITS: [&str; 10] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    const TEENS: [&str; 10] = [
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 8] = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let lower = word.to_ascii_lowercase();
    let position = |words: &[&str]| words.iter().position(|known| *known == lower);
    if let Some(index) = position(&DIGITS) {
        return Some(Word::Digit(index as u32));
    }
    if let Some(index) = position(&TEENS) {
        return Some(Word::Teen(10 + index as u32));
    }
    if let Some(index) = position(&TENS) {
        return Some(Word::Tens(20 + 10 * index as u32));
    }
    match lower.as_str() {
        "hundred" => Some(Word::Hundred),
        "thousand" => Some(Word::Scale(1_000)),
        "million" => Some(Word::Scale(1_000_000)),
        "billion" => Some(Word::Scale(1_000_000_000)),
        "point" => Some(Word::Point),
        "and" => Some(Word::And),
        "a" => Some(Word::A),
        _ => None,
    }
}

/// One ASCII word of a text and its byte range.
#[derive(Clone, Copy, Debug)]
struct Token<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

/// The ASCII letter words of `text`, in order.
fn tokens(text: &str) -> Vec<Token<'_>> {
    let mut found = Vec::new();
    let mut start = None;
    for (index, character) in text.char_indices() {
        match (character.is_ascii_alphabetic(), start) {
            (true, None) => start = Some(index),
            (false, Some(begin)) => {
                found.push(Token {
                    text: &text[begin..index],
                    start: begin,
                    end: index,
                });
                start = None;
            }
            _ => {}
        }
    }
    if let Some(begin) = start {
        found.push(Token {
            text: &text[begin..],
            start: begin,
            end: text.len(),
        });
    }
    found
}

/// True when the text between two words may join them in one number.
fn joins(gap: &str) -> bool {
    !gap.is_empty()
        && gap
            .chars()
            .all(|character| character.is_whitespace() || character == '-')
}

/// The value of a run of number words while it is read.
#[derive(Debug, Default)]
struct Reading {
    /// The sum of the finished scale groups: `two thousand` in
    /// `two thousand five hundred`.
    total: u64,
    /// The group in progress, below one thousand.
    group: u64,
    /// The kind of the previous whole-number word.
    previous: Option<Word>,
    /// True after a word that gave the run a value.
    has_value: bool,
}

impl Reading {
    /// Add one whole-number word; false when it cannot continue the run.
    fn push(&mut self, word: Word) -> bool {
        let previous = self.previous;
        let added = match word {
            Word::Digit(value) => {
                // `seven four` is two numbers; `forty four` is one.
                if matches!(previous, Some(Word::Digit(_) | Word::Teen(_))) {
                    return false;
                }
                self.group = self.group.saturating_add(u64::from(value));
                true
            }
            Word::Teen(value) | Word::Tens(value) => {
                match previous {
                    // `six fifty` and `nineteen ten` name hundreds.
                    Some(Word::Digit(_) | Word::Teen(_)) if self.group < 100 => {
                        self.group = self
                            .group
                            .saturating_mul(100)
                            .saturating_add(u64::from(value));
                    }
                    Some(Word::Tens(_) | Word::Digit(_) | Word::Teen(_)) => return false,
                    _ => self.group = self.group.saturating_add(u64::from(value)),
                }
                true
            }
            Word::Hundred => {
                if self.group >= 100 {
                    return false;
                }
                self.group = self.group.max(1).saturating_mul(100);
                true
            }
            Word::Scale(multiplier) => {
                let group = self.group.max(1);
                self.total = self.total.saturating_add(group.saturating_mul(multiplier));
                self.group = 0;
                true
            }
            Word::Point | Word::And | Word::A => false,
        };
        if added {
            self.previous = Some(word);
            self.has_value = true;
        }
        added
    }

    fn value(&self) -> u64 {
        self.total.saturating_add(self.group)
    }
}

/// The decimal digits of the words after `point`: digit words give one
/// digit each, a tens word two (`twenty five` is `25`), a teens word two.
fn decimal_digits(words: &[Word]) -> String {
    let mut digits = String::new();
    let mut open_tens = false;
    for word in words {
        match *word {
            Word::Digit(value) if open_tens => {
                // `twenty five`: the five replaces the zero of twenty.
                digits.pop();
                digits.push_str(&value.to_string());
                open_tens = false;
            }
            Word::Digit(value) => digits.push_str(&value.to_string()),
            Word::Teen(value) => {
                digits.push_str(&value.to_string());
                open_tens = false;
            }
            Word::Tens(value) => {
                digits.push_str(&value.to_string());
                open_tens = true;
            }
            _ => break,
        }
    }
    digits
}

fn is_sign_word(word: &str) -> bool {
    SIGN_WORDS
        .iter()
        .any(|sign| sign.eq_ignore_ascii_case(word))
}

/// `text` with each sign word right before an amount in digits written as a
/// minus sign: `minus 700` is `-700`, `negative $5` is `-$5` and `minus usd
/// 700` is `-usd 700`. A run of number words takes its sign word in
/// [`spoken_numbers`], so `minus 700` and `minus seven hundred` are read
/// alike. The sign word must join the amount, or the currency before it, as
/// a number word joins a run: only whitespace and hyphens may stand between
/// them. `currency_prefix` gives the text after the currency sign or code at
/// the start of its argument, or `None` when there is none; the price guard
/// passes its own currency reading, so a sign word and an amount see the
/// same currencies. Only whitespace may stand between a currency and the
/// amount.
pub(crate) fn with_signed_digits(text: &str, currency_prefix: fn(&str) -> Option<&str>) -> String {
    let mut written = String::with_capacity(text.len());
    let mut copied = 0;
    for token in tokens(text)
        .into_iter()
        .filter(|token| is_sign_word(token.text))
    {
        let rest = &text[token.end..];
        let amount = rest
            .trim_start_matches(|character: char| character.is_whitespace() || character == '-');
        let gap = &rest[..rest.len() - amount.len()];
        let digits = currency_prefix(amount)
            .map_or(amount, |rest| rest.trim_start_matches(char::is_whitespace));
        if !joins(gap) || !digits.starts_with(|character: char| character.is_ascii_digit()) {
            continue;
        }
        written.push_str(&text[copied..token.start]);
        written.push('-');
        copied = token.end + gap.len();
    }
    written.push_str(&text[copied..]);
    written
}

/// Every run of number words in `text` with its exact value. A value past
/// the largest `u64` stays at that bound; no tool returns such a figure.
pub(crate) fn spoken_numbers(text: &str) -> Vec<SpokenNumber> {
    let words = tokens(text);
    let kinds: Vec<Option<Word>> = words.iter().map(|token| word_kind(token.text)).collect();
    let joined = |index: usize| joins(&text[words[index - 1].end..words[index].start]);
    let mut found = Vec::new();
    let mut index = 0;
    while index < words.len() {
        let mut reading = Reading::default();
        let mut next = index;
        // `a` counts only right before a scale word or `hundred`.
        let starts_with_a = kinds[next] == Some(Word::A)
            && next + 1 < words.len()
            && joined(next + 1)
            && matches!(kinds[next + 1], Some(Word::Hundred | Word::Scale(_)));
        if starts_with_a {
            next += 1;
        }
        // `between seven hundred and nine hundred`: the run after `between`
        // is the first endpoint of a range, so the last `and` of its number
        // words joins the endpoints and ends the run. An earlier `and` is
        // part of the first endpoint: `between seven hundred and fifty and
        // nine hundred` is 750 and 900.
        let opens_range =
            index > 0 && joined(index) && words[index - 1].text.eq_ignore_ascii_case(RANGE_OPENER);
        let joins_range_at = |and_at: usize| {
            let mut cursor = and_at + 1;
            while cursor < words.len() && joined(cursor) {
                match kinds[cursor] {
                    Some(Word::And) => return false,
                    Some(_) => cursor += 1,
                    None => break,
                }
            }
            true
        };
        // `seven hundred and nine hundred`: after a group of hundreds, `and`
        // before a second group of hundreds starts a new number.
        let names_second_hundreds = |reading: &Reading, and_at: usize| {
            let digit_at = and_at + 1;
            let hundred_at = and_at + 2;
            reading.group >= 100
                && hundred_at < words.len()
                && joined(hundred_at)
                && matches!(kinds[digit_at], Some(Word::Digit(_) | Word::Teen(_)))
                && kinds[hundred_at] == Some(Word::Hundred)
        };
        let mut end = None;
        while next < words.len() {
            if next > index && !joined(next) {
                break;
            }
            let Some(kind) = kinds[next] else { break };
            let bare_scale = matches!(kind, Word::Hundred | Word::Scale(_)) && !reading.has_value;
            if bare_scale && !starts_with_a {
                break;
            }
            // `and` continues a run only between number words, and not
            // between the two endpoints of a range.
            if kind == Word::And {
                let continues = reading.has_value
                    && next + 1 < words.len()
                    && joined(next + 1)
                    && matches!(
                        kinds[next + 1],
                        Some(Word::Digit(_) | Word::Teen(_) | Word::Tens(_))
                    );
                let ends_first_endpoint = opens_range && joins_range_at(next);
                if !continues || ends_first_endpoint || names_second_hundreds(&reading, next) {
                    break;
                }
                next += 1;
                continue;
            }
            if !reading.push(kind) {
                break;
            }
            end = Some(next);
            next += 1;
        }
        let Some(last) = end else {
            index += 1;
            continue;
        };
        let mut value = Decimal::from(reading.value());
        let mut last = last;
        // Decimals: `point` and the digit words after it.
        if last + 1 < words.len() && kinds[last + 1] == Some(Word::Point) && joined(last + 1) {
            let mut decimals = Vec::new();
            let mut cursor = last + 2;
            while cursor < words.len() && joined(cursor) {
                match kinds[cursor] {
                    Some(word @ (Word::Digit(_) | Word::Teen(_) | Word::Tens(_))) => {
                        decimals.push(word);
                        cursor += 1;
                    }
                    _ => break,
                }
            }
            let digits = decimal_digits(&decimals);
            if let Ok(exact) = Decimal::from_str_exact(&format!("{}.{digits}", reading.value()))
                && !digits.is_empty()
            {
                value = exact;
                last = cursor - 1;
            }
        }
        // A sign word joined to the run makes it negative and is part of it.
        let signed = index > 0 && joined(index) && is_sign_word(words[index - 1].text);
        let (start, value) = if signed {
            (words[index - 1].start, -value)
        } else {
            (words[index].start, value)
        };
        found.push(SpokenNumber {
            start,
            end: words[last].end,
            value: value.normalize(),
        });
        index = last + 1;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(text: &str) -> Vec<String> {
        spoken_numbers(text)
            .into_iter()
            .map(|number| number.value.to_string())
            .collect()
    }

    #[test]
    fn compound_number_words_become_exact_values() {
        for (text, value) in [
            ("seven hundred dollars per tonne", "700"),
            ("eight hundred fifty USD", "850"),
            ("two thousand euros", "2000"),
            ("six fifty dollars", "650"),
            ("seven forty-eight a tonne", "748"),
            ("Seven Hundred and Forty Eight point two five", "748.25"),
            ("a thousand dollars", "1000"),
            ("twelve thousand three hundred", "12300"),
            ("nineteen ten", "1910"),
            ("one point five million", "1.5"),
        ] {
            assert_eq!(values(text), [value], "{text}");
        }
        let found = spoken_numbers("The bid is seven hundred dollars.");
        assert_eq!(found.len(), 1);
        assert_eq!(
            &"The bid is seven hundred dollars."[found[0].start..found[0].end],
            "seven hundred"
        );
    }

    #[test]
    fn separate_words_and_prose_are_not_joined() {
        assert_eq!(values("seven four"), ["7", "4"]);
        assert_eq!(values("one moment, please"), ["1"]);
        assert_eq!(values("a moment and a port"), Vec::<String>::new());
        assert_eq!(values("seven, hundred"), ["7"]);
        assert_eq!(values("hundreds of ships"), Vec::<String>::new());
        assert_eq!(values("at one point we had two ports"), ["1", "2"]);
        assert_eq!(values("someone listened"), Vec::<String>::new());
        assert_eq!(values("forty forty"), ["40", "40"]);
    }

    #[test]
    fn a_spoken_sign_makes_the_run_negative() {
        let text = "The spread is minus seven hundred dollars per tonne.";
        let found = spoken_numbers(text);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].value.to_string(), "-700");
        assert_eq!(&text[found[0].start..found[0].end], "minus seven hundred");
        assert_eq!(values("Negative fifty"), ["-50"]);
        // A sign word that does not touch the run, or no run, stays text.
        assert_eq!(values("minus, seven"), ["7"]);
        assert_eq!(values("minus the fee"), Vec::<String>::new());
    }

    /// The currency signs and codes of these tests; the price guard passes
    /// its own currency reading.
    fn currency_prefix(text: &str) -> Option<&str> {
        ["$", "\u{20AC}", "\u{00A5}", "usd", "eur"]
            .iter()
            .find_map(|currency| text.strip_prefix(*currency))
    }

    #[test]
    fn a_spoken_sign_before_digits_becomes_a_minus_sign() {
        for (text, written) in [
            ("minus 700 dollars per tonne", "-700 dollars per tonne"),
            ("The spread is Negative 12.5.", "The spread is -12.5."),
            ("minus $700 a tonne", "-$700 a tonne"),
            ("minus-700", "-700"),
            // Number words keep their sign word for `spoken_numbers`.
            ("minus seven hundred", "minus seven hundred"),
            // A sign word that does not touch an amount stays text.
            ("minus, 700", "minus, 700"),
            ("minus the fee of 700", "minus the fee of 700"),
            ("minus700", "minus700"),
            ("nonnegative 700", "nonnegative 700"),
            // A currency code before the amount keeps the sign, as a
            // currency sign does.
            ("minus usd 700 per tonne", "-usd 700 per tonne"),
            ("negative eur 12.5", "-eur 12.5"),
            ("minus usd the fee", "minus usd the fee"),
        ] {
            assert_eq!(with_signed_digits(text, currency_prefix), written, "{text}");
        }
    }

    #[test]
    fn the_endpoints_of_a_spoken_range_are_two_numbers() {
        assert_eq!(
            values("the bid is between seven hundred and nine hundred"),
            ["700", "900"]
        );
        assert_eq!(values("between seven fifty and nine fifty"), ["750", "950"]);
        assert_eq!(values("seven hundred and nine hundred"), ["700", "900"]);
        assert_eq!(
            values("between seven hundred and fifty and nine hundred"),
            ["750", "900"]
        );
        // `and` still joins the parts of one number.
        assert_eq!(values("seven hundred and forty-eight"), ["748"]);
        assert_eq!(values("two thousand and five hundred"), ["2500"]);
    }
}
