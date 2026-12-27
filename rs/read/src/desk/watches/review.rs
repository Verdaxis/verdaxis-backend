//! A one-off calculation against a reviewed voyage. The buyer supplies all
//! four prices together. No stored quote, market query or order path is used.
mod coverage;

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use uuid::Uuid;

use super::{Comparator, Watch};
use crate::{
    ApiError,
    desk::{
        amounts::{parse_exact, plain_text, quoted_numbers},
        invalid_request,
        tools::hedge::MatchedQuotes,
    },
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewRequest {
    pub(super) expected_revision: i32,
    physical_ask_usd_per_mt: String,
    exit_bid_usd_per_mt: String,
    delivery_usd_per_mt: String,
    other_costs_usd_per_mt: String,
}

impl ReviewRequest {
    /// Guard the saved position separately from the four new prices. Both
    /// creation and historical recap must reject a conflicting buyer message.
    pub(super) fn verify(
        &self,
        watch: &Watch,
        source: &str,
        recent: &[String],
    ) -> Result<(), &'static str> {
        let prices = coverage::prices(
            &watch.terms.vessel,
            &watch.terms.quantity_mt,
            source,
            recent,
        )?;
        self.evidence(&prices)
    }

    /// Each amount needs its own evidence, even when prices coincide.
    /// Name the gap so a one-off comparison can keep the supported inputs.
    fn evidence(&self, text: &str) -> Result<(), &'static str> {
        const FUEL: &str = "The fuel price for a dated voyage check is unconfirmed in this message. To compare a revised bid at earlier costs, use check_delivered_spread with just exit_bid_usd_per_mt. Include changes to fees if supplied.";
        const BID: &str =
            "The swap exit bid for a dated voyage check is unconfirmed in this message.";
        const MISSING_DELIVERY: &str =
            "The delivery charge for a dated voyage check is unconfirmed in this message.";
        const FEES: &str = "The buyer hasn't confirmed other charges in this message. Only a dated check needs the prices and charges together. A one-off comparison can include previously supplied fees.";
        const CHARGES: &str =
            "The buyer hasn't confirmed delivery and other charges in this message.";
        static INCLUDED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"\b(?:all[- ]in|nothing else|everything included|no extras|both zero|",
                r"(?:all|delivery and other) (?:fees|costs|charges) (?:are )?included)\b|全包|全含|全部包含|无额外费用"
            ))
            .unwrap()
        });
        static DELIVERY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"\b(?:(?:free|no|zero|includes?) (?:delivery|barging)|",
                r"(?:delivery|barging)(?: fee)? (?:is )?(?:already )?(?:included|free|zero))\b|",
                r"(?:包含|含|免|无)(?:配送|运费|驳船|交付)|(?:配送|运费|驳船|交付)费?(?:已含|已包含|为零|免费)"
            )).unwrap()
        });
        static OTHER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"\b(?:(?:zero|no|without) (?:other|additional|extra|further) (?:costs?|charges?|fees?)|",
                r"other (?:costs?|charges?|fees?) (?:are )?(?:included|zero|none))\b|",
                r"(?:没有|无|零)(?:其他|其它|额外)(?:费|成本)|(?:其他|其它|额外)费用?(?:为零|已含|已包含|没有)"
            )).unwrap()
        });
        static NO_FEES: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\b(?:zero|no) fees\s*(?:[,.;!]|$)").unwrap());
        static EXCEPTION: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\b(?:except|excluding|apart from|other than)\b").unwrap()
        });
        let text = text.to_ascii_lowercase();
        let affirmed = |phrase: &Regex| {
            phrase.find_iter(&text).any(|m| {
                let before = text[..m.start()].trim_end();
                // An exception qualifies the waiver it follows. It must not
                // silently turn a separately quoted cost into zero.
                let after = text[m.end()..]
                    .trim_start_matches(|c: char| c.is_whitespace() || c.is_ascii_punctuation());
                EXCEPTION.find(after).is_none_or(|found| found.start() != 0)
                    && !before.ends_with("not")
                    && !before.ends_with("n't")
                    && !before.ends_with("n’t")
                    && !before.ends_with(['不', '未', '非'])
            })
        };
        let mut amounts = quoted_numbers(&text).collect::<Vec<_>>();
        // A bare fee waiver covers only other costs. Delivery still needs its
        // own evidence, and an exception or unexplained amount needs review.
        let no_fees = affirmed(&NO_FEES);
        let included = affirmed(&INCLUDED);
        let mut zeros = 0;
        let mut missing = CHARGES;
        for (field, covered, gap) in [
            (&self.physical_ask_usd_per_mt, None, FUEL),
            (&self.exit_bid_usd_per_mt, None, BID),
            (
                &self.delivery_usd_per_mt,
                Some(affirmed(&DELIVERY)),
                MISSING_DELIVERY,
            ),
            (
                &self.other_costs_usd_per_mt,
                Some(no_fees || affirmed(&OTHER)),
                FEES,
            ),
        ] {
            let value = parse_exact(field).ok_or(gap)?;
            if value.is_zero() {
                if !covered.ok_or(gap)? && !included {
                    zeros += 1;
                    missing = if zeros == 1 { gap } else { CHARGES };
                }
            } else if let Some(index) = amounts.iter().position(|n| *n == value) {
                amounts.swap_remove(index);
            } else {
                return Err(gap);
            }
        }
        if no_fees
            && (parse_exact(&self.other_costs_usd_per_mt) != Some(rust_decimal::Decimal::ZERO)
                || EXCEPTION.is_match(&text)
                || amounts.iter().any(|n| !n.is_zero()))
        {
            return Err(FEES);
        }
        (amounts.iter().filter(|n| n.is_zero()).count() >= zeros)
            .then_some(())
            .ok_or(missing)
    }
}

#[derive(Serialize)]
pub(super) struct ReviewResponse {
    watch_id: Uuid,
    revision: i32,
    delivered_usd_per_mt: String,
    spread_usd_per_mt: String,
    effective_usd_per_mt: String,
    effective_total_usd: String,
    target_met: bool,
    // Retain the signed boundary even if any positive bid would qualify.
    required_bid_usd_per_mt: String,
    comparator: Comparator,
}

/// The handler checks the watch's owner, revision, status and saved terms.
/// Reuse the chat calculator's decimal limits and quote-side arithmetic.
pub(super) fn calculate(
    watch: &Watch,
    request: &ReviewRequest,
) -> Result<ReviewResponse, ApiError> {
    let terms = &watch.terms;
    let hedge = terms.hedge()?;
    let saved = |value: &str| {
        parse_exact(value).ok_or_else(|| invalid_request("Check the saved voyage terms."))
    };
    let quantity = saved(&terms.quantity_mt)?;
    let entry = saved(&hedge.entry_usd_per_mt)?;
    let target = saved(&hedge.target_usd_per_mt)?;
    for field in [
        &request.physical_ask_usd_per_mt,
        &request.delivery_usd_per_mt,
        &request.other_costs_usd_per_mt,
        &request.exit_bid_usd_per_mt,
    ] {
        if !super::valid_decimal_shape(field) {
            return Err(invalid_request(
                "Use up to six digits on each side of the decimal point for prices and charges.",
            ));
        }
    }
    let quotes = MatchedQuotes::parse(
        &request.physical_ask_usd_per_mt,
        &request.delivery_usd_per_mt,
        &request.other_costs_usd_per_mt,
        &request.exit_bid_usd_per_mt,
    )
    .map_err(|error| invalid_request(&error.message))?;
    let spread = quotes.spread();
    let effective = quotes.effective(entry);
    Ok(ReviewResponse {
        watch_id: watch.id,
        revision: watch.revision,
        delivered_usd_per_mt: plain_text(quotes.delivered()),
        spread_usd_per_mt: plain_text(spread),
        effective_usd_per_mt: plain_text(effective),
        effective_total_usd: plain_text(quantity * effective),
        target_met: quotes.meets_target(target, hedge.comparator == Comparator::Lt),
        required_bid_usd_per_mt: plain_text(quotes.bid_boundary(target)),
        comparator: hedge.comparator,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::watches::tests::watch;
    use serde_json::json;

    #[test]
    fn a_dated_check_can_identify_a_missing_charge_without_dropping_the_prices() {
        let saved = watch();
        let review = quote();
        let question = "Check Aurora. The supplier wants $2,060 a tonne plus $20 to bring it alongside. The broker is bidding $2,052 to close. That's everything.";
        let error = review.verify(&saved, question, &[]).unwrap_err();
        assert!(
            error.to_ascii_lowercase().contains("other charges"),
            "{error}"
        );
        let explicit = "Check Aurora. The supplier wants $2,060 a tonne plus $20 to bring it alongside. The broker is bidding $2,052 to close. No other charges.";
        assert!(review.verify(&saved, explicit, &[]).is_ok());
        for (source, term) in [
            ("2060, 2052, no other fees.", "delivery"),
            ("2060, 20, no other fees.", "exit bid"),
            ("2052, 20, no other fees.", "fuel price"),
        ] {
            assert!(review.evidence(source).unwrap_err().contains(term));
        }
    }

    fn quote() -> ReviewRequest {
        ReviewRequest {
            expected_revision: 1,
            physical_ask_usd_per_mt: "2060".into(),
            delivery_usd_per_mt: "20".into(),
            other_costs_usd_per_mt: "0".into(),
            exit_bid_usd_per_mt: "2052".into(),
        }
    }

    #[test]
    fn fresh_quotes_support_conversational_numbers_and_zero_costs() {
        for text in [
            "Physical is $2,060/MT, delivery $20, swap bid $2,052. No other costs.",
            "2060 physical, 20.00 delivery, 2052 exit bid, zero other costs in USD/MT.",
            "现货每吨 2,060 美元，配送 20 美元，掉期买价 2,052 美元，没有其他费用。",
            "2060 plus 20 delivery, swap bid to close 2052. No other charges.",
            "2060 plus 20 delivery, swap bid 2052. No fees.",
            "2060, 2052, 20, 0.00",
            "$2060 + 20, bid 2052. Nothing else.",
        ] {
            assert!(quote().evidence(text).is_ok(), "{text}");
        }
        let next = ReviewRequest {
            physical_ask_usd_per_mt: "2100".into(),
            delivery_usd_per_mt: "25".into(),
            exit_bid_usd_per_mt: "2110".into(),
            ..quote()
        };
        next.verify(
            &watch(),
            "The supplier wants more for Aurora. Fuel 2100, delivery 25, same swap now bids 2110, zero fees, all USD/mt. Am I worse off than on that first pair? Just comparing.",
            &["Check my saved Aurora voyage in Singapore. In USD/mt, physical 2060, delivery 20, bid to exit the swap 2052. No other charges.".into()],
        ).unwrap();
    }

    #[test]
    fn a_fresh_quote_cannot_borrow_numbers_from_history_or_partial_tokens() {
        for text in [
            "Check again.",
            "2060, delivery 20, bid 2052",
            "2060, delivery 20, bid 2052, other fees not included",
            "2060, delivery 20, bid 2052, not zero fees.",
            "2060, delivery 20, bid 2052, no fees?",
            "2060, delivery 20, bid 2052, zero fees except brokerage.",
            "2060, delivery 20, bid 2052, no fees, except brokerage.",
            "2060, delivery 20, bid 2052, no fees, other costs $9.",
            "2060, 2052, 20.000001, 0",
            "2060, 2052, -20, 0",
            "2060, 2052, B20, 0",
            "2060, 2052, 20, 0.1",
            "2060, 2052, delivery 20 at 15:00",
            "2060, 2052, delivery 20e2, 0",
        ] {
            assert!(quote().evidence(text).is_err(), "{text}");
        }
        let mut request = quote();
        request.other_costs_usd_per_mt = "20".into();
        assert!(
            request
                .evidence("2060, 2052, delivery 20, no fees, other costs 20.")
                .is_err()
        );
        assert!(request.evidence("2060, 2052, 20").is_err());
        assert!(request.evidence("2060, 2052, 20, 20.00").is_ok());
    }

    #[test]
    fn a_brokerage_exception_cannot_count_as_a_waiver() {
        let mut with_fee = quote();
        with_fee.other_costs_usd_per_mt = "9".into();
        for waiver in [
            "no other fees except $9 brokerage",
            "zero fees, excluding $9 brokerage",
            "no additional costs apart from $9 brokerage",
            "other costs included other than $9 brokerage",
        ] {
            let text = format!("Aurora fuel 2060, delivery 20, exit bid 2052, {waiver}");
            assert!(quote().evidence(&text).is_err(), "{text}");
            assert!(with_fee.evidence(&text).is_ok(), "{text}");
        }
        assert!(
            quote()
                .evidence("Fuel 2060 excluding delivery of 20, exit bid 2052, no other fees.")
                .is_ok()
        );
        let priced = calculate(&watch(), &with_fee).unwrap();
        assert_eq!(priced.spread_usd_per_mt, "37");
        assert_eq!(priced.effective_total_usd, "1018500");
        assert!(!priced.target_met);
    }

    #[test]
    fn both_costs_need_evidence_unless_the_ask_is_all_in() {
        let mut request = quote();
        request.delivery_usd_per_mt = "0".into();
        for suffix in [
            "all-in",
            "delivery included, no other costs",
            "delivery and other fees included",
            "delivery already included, 0 other costs",
            "全包",
            "已含配送，无其他费用",
            "0, 0",
        ] {
            assert!(
                request.evidence(&format!("2060, 2052, {suffix}")).is_ok(),
                "{suffix}"
            );
        }
        for suffix in [
            "0",
            "delivery included",
            "no other costs",
            "zero fees",
            "no fees",
            "无其他费用",
            "not all-in",
            "不含配送，无其他费用",
            "不包含配送，无其他费用",
            "不全包",
        ] {
            assert!(
                request.evidence(&format!("2060, 2052, {suffix}")).is_err(),
                "{suffix}"
            );
        }
    }

    #[test]
    fn barge_only_change_reverses_the_result_without_changing_the_watch() {
        let original = watch();
        let mut request = quote();
        let result = calculate(&original, &request).unwrap();
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            json!({
                "watch_id": original.id, "revision": original.revision,
                "delivered_usd_per_mt": "2080", "spread_usd_per_mt": "28",
                "effective_usd_per_mt": "2028", "effective_total_usd": "1014000",
                "target_met": true, "required_bid_usd_per_mt": "2045", "comparator": "lt"
            })
        );

        request.delivery_usd_per_mt = "30".into();
        let updated = calculate(&original, &request).unwrap();
        assert_eq!(updated.spread_usd_per_mt, "38");
        assert_eq!(updated.required_bid_usd_per_mt, "2055");
        assert!(!updated.target_met);
    }

    #[test]
    fn strict_and_inclusive_boundaries_distinguish_a_millionth_of_a_dollar() {
        let mut saved = watch();
        let mut request = quote();
        request.other_costs_usd_per_mt = "0.000001".into();
        for (bid, strict, inclusive) in [
            ("2045", false, false),
            ("2045.000001", false, true),
            ("2045.000002", true, true),
        ] {
            request.exit_bid_usd_per_mt = bid.into();
            saved.terms.hedge_mut().comparator = Comparator::Lt;
            let result = calculate(&saved, &request).unwrap();
            assert_eq!(result.required_bid_usd_per_mt, "2045.000001");
            assert_eq!(result.target_met, strict);
            saved.terms.hedge_mut().comparator = Comparator::Lte;
            assert_eq!(calculate(&saved, &request).unwrap().target_met, inclusive);
        }
    }

    #[test]
    fn signed_spreads_and_fractional_lots_keep_full_precision() {
        let mut saved = watch();
        saved.terms.hedge_mut().target_usd_per_mt = "-20".into();
        saved.terms.quantity_mt = "1.000001".into();
        let mut request = quote();
        request.exit_bid_usd_per_mt = "2100.000001".into();
        let result = calculate(&saved, &request).unwrap();
        assert!(result.target_met);
        assert_eq!(result.spread_usd_per_mt, "-20.000001");
        assert_eq!(result.required_bid_usd_per_mt, "2100");
        assert_eq!(result.effective_total_usd, "1980.001978999999");

        request.physical_ask_usd_per_mt = "10".into();
        saved.terms.hedge_mut().target_usd_per_mt = "35".into();
        let result = calculate(&saved, &request).unwrap();
        assert_eq!(result.required_bid_usd_per_mt, "-5");
    }

    #[test]
    fn a_review_requires_a_complete_set_and_cannot_override_the_hedge() {
        let mut body = json!({
            "expected_revision": 1, "physical_ask_usd_per_mt": "2060",
            "exit_bid_usd_per_mt": "2052", "delivery_usd_per_mt": "20",
            "other_costs_usd_per_mt": "0"
        });
        for key in body.as_object().unwrap().keys() {
            let mut missing = body.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<ReviewRequest>(missing).is_err());
        }
        body["entry_usd_per_mt"] = json!("1");
        assert!(serde_json::from_value::<ReviewRequest>(body).is_err());
    }

    #[test]
    fn prices_must_be_positive_but_explicitly_zero_costs_are_valid() {
        let saved = watch();
        let mut request = quote();
        request.delivery_usd_per_mt = "0".into();
        assert!(calculate(&saved, &request).is_ok());
        for bad in [
            "-1",
            "",
            "0\n",
            " 1 ",
            "1.0000000",
            ".5",
            "00000001",
            "100000.000001",
            "1.0000001",
            "1e3",
            "NaN",
        ] {
            request.other_costs_usd_per_mt = bad.into();
            assert!(calculate(&saved, &request).is_err());
        }
        request.other_costs_usd_per_mt = "0".into();
        request.physical_ask_usd_per_mt = "0".into();
        assert!(calculate(&saved, &request).is_err());
        request.physical_ask_usd_per_mt = "2060".into();
        request.exit_bid_usd_per_mt = "0".into();
        assert!(calculate(&saved, &request).is_err());
    }
}
