"""Offline FIX 4.4 profile checks. All identifiers and quotes are synthetic."""

import io
import json
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

from scripts import vela_fix_bid as adapter


NOW = datetime(2030, 6, 10, 14, 23, 10, tzinfo=timezone.utc)
SID = "126ef692-8491-4bd4-ac4b-f833b3f4f965"
SUB = {
    "subscription_id": SID,
    "sequence": 0,
    "hedge_period": "July 2030",
    "quantity_mt": "500",
    "entry_usd_per_mt": "2000",
    "cutoff_at": "2030-06-11T00:00:00Z",
}
APPROVAL = {
    "subscription_id": SID,
    "buyer_id": "buyer-7",
    "position_id": "position-8",
    "dealer_comp_id": "dealer-a",
    "target_comp_id": "desk-9",
    "account": "private-account",
    "security_id": "swap-203007",
    "security_id_source": "8",
    "symbol": "FUEL",
    "quote_req_id": "rfq-35",
    "hedge_period": "July 2030",
    "remaining_mt": "500.00",
    "entry_usd_per_mt": "2000.00",
    "unit": "USD/MT",
    "side_54": "dealer_buy",
    "open_long": True,
    "prior_fixings": False,
    "unwind_confirmed": True,
    "broker_fees_included": False,
    "broker_fees_usd_per_mt": "1.25",
    "approved_at": "2030-06-10T14:00:00Z",
    "expires_at": "2030-06-10T14:30:00Z",
}
TAGS = {
    "8": "FIX.4.4",
    "35": "S",
    "49": "dealer-a",
    "56": "desk-9",
    "1": "private-account",
    "48": "swap-203007",
    "22": "8",
    "55": "FUEL",
    "131": "rfq-35",
    "117": "quote-99",
    "537": "1",
    "54": "1",
    "15": "USD",
    "423": "2",
    "132": "2052.123456",
    "134": "500",
    "38": "500.000",
    "60": "20300610-14:23:09.125",
    "52": "20300610-14:23:10",
    "62": "20300610-14:23:25",
}
EVENT = {"sequence": 1, "buyer_id": "buyer-7", "position_id": "position-8", "fix": TAGS}


def lines(*events):
    return b"".join(json.dumps(e).encode() + b"\n" for e in events)


def convert(raw, sub=SUB, approval=APPROVAL):
    target = io.StringIO()
    adapter.convert(
        {"subscription": sub, "approval": approval},
        io.BytesIO(raw),
        target,
        lambda: NOW,
    )
    return [json.loads(line) for line in target.getvalue().splitlines()]


class FixBidTests(unittest.TestCase):
    def test_firm_preserves_precision_but_keeps_ids_private(self):
        self.assertEqual(
            convert(lines(EVENT)),
            [
                {
                    "subscription_id": SID,
                    "sequence": 1,
                    "quote": {
                        "status": "firm",
                        "quote_id": "quote-99",
                        "observed_at": "2030-06-10T14:23:09.125000Z",
                        "valid_until": "2030-06-10T14:23:25Z",
                        "unit": "USD/MT",
                        "quantity_mt": "500",
                        "side": "bid",
                        "open_long": True,
                        "prior_fixings": False,
                        "hedge_period": "July 2030",
                        "entry_usd_per_mt": "2000",
                        "exit_bid_usd_per_mt": "2052.123456",
                        "broker_fees_included": False,
                        "broker_fees_usd_per_mt": "1.25",
                    },
                }
            ],
        )

    def test_included_fees_require_explicit_zero(self):
        approval = dict(APPROVAL, broker_fees_included=True, broker_fees_usd_per_mt="0")
        quote = convert(lines(EVENT), approval=approval)[0]["quote"]
        self.assertIs(quote["broker_fees_included"], True)
        self.assertEqual(quote["broker_fees_usd_per_mt"], "0")

    def test_bad_approvals_fail_before_publishing(self):
        for key, value in (
            ("subscription_id", "bad"),
            ("buyer_id", ""),
            ("position_id", None),
            ("account", " "),
            ("hedge_period", "July 2031"),
            ("remaining_mt", "501"),
            ("entry_usd_per_mt", "2000.000001"),
            ("unit", "USD/bbl"),
            ("side_54", "client_buy"),
            ("open_long", False),
            ("open_long", 1),
            ("prior_fixings", True),
            ("prior_fixings", 0),
            ("unwind_confirmed", False),
            ("broker_fees_included", True),
            ("broker_fees_included", 0),
            ("broker_fees_usd_per_mt", 0.5),
            ("broker_fees_usd_per_mt", "-1"),
            ("broker_fees_usd_per_mt", "1.0000001"),
            ("expires_at", "2030-06-10T14:00:00Z"),
            ("approved_at", "2030-06-10T14:00:00"),
            ("unknown", "value"),
        ):
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                convert(lines(EVENT), approval={**APPROVAL, key: value})
        for key in APPROVAL:
            with self.subTest(missing=key), self.assertRaises(ValueError):
                convert(
                    lines(EVENT),
                    approval={k: v for k, v in APPROVAL.items() if k != key},
                )

    def assert_withdrawn(self, replacement):
        results = convert(lines(EVENT, dict(replacement, sequence=2)))
        self.assertEqual(results[0]["quote"]["status"], "firm")
        self.assertEqual(
            results[1],
            {
                "subscription_id": SID,
                "sequence": 2,
                "quote": {
                    "status": "withdrawn",
                    "quote_id": "withdrawn-2",
                    "observed_at": "2030-06-10T14:23:10Z",
                },
            },
        )

    def test_revocations_and_routing_changes_clear_prior_bid(self):
        for event in (
            {"invalidate": True},
            dict(EVENT, fix={"35": "Z", "298": "4"}),
            dict(EVENT, fix={"35": "AI", "297": "17"}),
            dict(EVENT, buyer_id="buyer-8"),
            dict(EVENT, position_id="position-9"),
            dict(EVENT, qualifier="indicative"),
        ):
            with self.subTest(event=event):
                self.assert_withdrawn(event)

    def test_every_tag_is_required(self):
        for key in TAGS:
            with self.subTest(missing=key):
                self.assert_withdrawn(
                    dict(EVENT, fix={k: v for k, v in TAGS.items() if k != key})
                )

    def test_absent_provider_or_test_message_never_yields_live_bid(self):
        with self.assertRaises(ValueError):
            convert(b"")
        for forbidden in ({"464": "Y"}, {"43": "Y"}, {"97": "Y"}, {"647": "1"}):
            self.assert_withdrawn(dict(EVENT, fix={**TAGS, **forbidden}))

    def test_incompatible_or_ambiguous_terms_withdraw(self):
        for tag, value in (
            ("8", "FIX.4.2"),
            ("35", "W"),
            ("49", "other"),
            ("56", "other"),
            ("1", "other"),
            ("48", "swap-203008"),
            ("22", "4"),
            ("55", "wrong"),
            ("131", "other"),
            ("117", ""),
            ("537", "0"),
            ("537", "2"),
            ("537", "3"),
            ("537", 1),
            ("54", "2"),
            ("15", "EUR"),
            ("423", "1"),
            ("134", "499.999999"),
            ("134", "1000"),
            ("38", "1"),
            ("132", 1.1),
            ("132", "NaN"),
            ("132", "0"),
            ("132", "-1"),
            ("132", "1e3"),
            ("132", "1.0000001"),
            ("132", "100000.01"),
            ("133", "2053"),
            ("43", "Y"),
            ("58", "subject to credit"),
            ("60", "20300610-14:22:10"),
            ("60", "20300610-14:23:11"),
            ("52", "20300610-14:23:11"),
            ("52", "20300610-14:23:09"),
            ("62", "20300610-14:23:10"),
            ("62", "20300631-14:23:40"),
            ("62", "20300610-14:23:40Z"),
            ("62", "20300610-14:23:40.0001"),
        ):
            with self.subTest(tag=tag, value=value):
                self.assert_withdrawn(dict(EVENT, fix={**TAGS, tag: value}))

    def test_approval_and_cutoff_bound_expiry(self):
        short = "2030-06-10T14:23:12Z"
        for sub, approval in (
            (dict(SUB, cutoff_at=short), APPROVAL),
            (SUB, dict(APPROVAL, expires_at=short)),
        ):
            self.assertEqual(
                convert(lines(EVENT), sub, approval)[0]["quote"]["valid_until"], short
            )
        long = dict(EVENT, fix={**TAGS, "62": "20300610-14:25:00"})
        self.assertEqual(
            convert(lines(long))[0]["quote"]["valid_until"],
            "2030-06-10T14:24:09.125000Z",
        )
        now = "2030-06-10T14:23:10Z"
        for sub, approval in (
            (dict(SUB, cutoff_at=now), APPROVAL),
            (SUB, dict(APPROVAL, expires_at=now)),
            (SUB, dict(APPROVAL, approved_at=now)),
        ):
            self.assertEqual(
                convert(lines(EVENT), sub, approval)[0]["quote"]["status"], "withdrawn"
            )

    def test_duplicate_tags_withdraw_without_guessing_sequence(self):
        raw = lines(EVENT).replace(b'"537": "1"', b'"537": "0", "537": "1"')
        self.assertEqual(convert(raw)[0]["quote"]["status"], "withdrawn")
        with self.assertRaises(ValueError):
            convert(
                lines(EVENT).replace(b'"sequence": 1', b'"sequence": 2, "sequence": 1')
            )

    def test_bad_replacement_with_one_sequence_always_clears_previous_bid(self):
        replacement = lines(dict(EVENT, sequence=2))
        for raw in [
            replacement.replace(b'"fix":', b'"fix": {}, "fix":'),
            replacement.replace(b'"buyer_id":', b'"buyer_id":"other", "buyer_id":'),
            replacement.replace(b'"2052.123456"', b"9" * 5000),
        ]:
            first, last = convert(lines(EVENT) + raw)
            self.assertEqual(first["quote"]["status"], "firm")
            self.assertEqual(last["sequence"], 2)
            self.assertEqual(last["quote"]["status"], "withdrawn")
        with self.assertRaises(ValueError):
            convert(b'{"sequence":2,"sequence":2,"fix":{},"fix":{}}')

    def test_higher_sequence_cannot_rewind_observation_time(self):
        older = {**TAGS, "117": "prior", "60": "20300610-14:23:08", "132": "2066"}
        self.assert_withdrawn(dict(EVENT, fix=older))

    def test_delayed_bid_with_the_same_transaction_time_clears_the_leg(self):
        older = {**TAGS, "52": "20300610-14:23:09.800", "132": "2060"}
        self.assert_withdrawn(dict(EVENT, fix=older))

    def test_later_send_can_revise_but_cannot_refresh_the_observation(self):
        first = {**TAGS, "52": "20300610-14:23:09.800", "132": "2050"}
        later = dict(EVENT, sequence=2, fix={**TAGS, "132": "2060"})
        quotes = [r["quote"] for r in convert(lines(dict(EVENT, fix=first), later))]
        self.assertEqual([q["exit_bid_usd_per_mt"] for q in quotes], ["2050", "2060"])
        self.assertEqual(quotes[0]["observed_at"], quotes[1]["observed_at"])

    def test_after_cancel_only_a_newer_observation_can_restore_the_bid(self):
        cancel = dict(EVENT, sequence=2, fix={"35": "Z", "298": "4"})
        same_tick = {**TAGS, "117": "same", "60": "20300610-14:23:10"}
        after = {
            **TAGS,
            "117": "new",
            "60": "20300610-14:23:10.001",
            "52": "20300610-14:23:10.001",
        }
        raw = lines(
            EVENT,
            cancel,
            dict(EVENT, sequence=3),
            dict(EVENT, sequence=4, fix=same_tick),
            dict(EVENT, sequence=5, fix=after),
        )
        ticks = iter([NOW] * 4 + [NOW + timedelta(milliseconds=1)])
        output = io.StringIO()
        adapter.convert(
            {"subscription": SUB, "approval": APPROVAL},
            io.BytesIO(raw),
            output,
            lambda: next(ticks),
        )
        quotes = [json.loads(line)["quote"] for line in output.getvalue().splitlines()]
        self.assertEqual(
            [q["status"] for q in quotes],
            ["firm", "withdrawn", "withdrawn", "withdrawn", "firm"],
        )
        self.assertEqual(quotes[-1]["quote_id"], "new")

    def test_sequences_durable_across_restarts(self):
        for sequence in (None, -1, 0, 1, True, "3", 3.0, 2**53):
            with self.subTest(sequence=sequence), self.assertRaises(ValueError):
                convert(lines(dict(EVENT, sequence=sequence)), dict(SUB, sequence=1))
        with self.assertRaises(ValueError):
            convert(lines(EVENT, EVENT))
        maximum = 2**53 - 1
        result = convert(
            lines(dict(EVENT, sequence=maximum)), dict(SUB, sequence=maximum - 1)
        )
        self.assertEqual(result[0]["sequence"], maximum)

    def test_cli_rejects_corrupt_stream_without_echoing_input(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "map.json"
            path.write_text(json.dumps({"subscription": SUB, "approval": APPROVAL}))
            result = subprocess.run(
                [sys.executable, "-B", adapter.__file__, "--mapping", str(path)],
                input=b'{"sequence":2,"invalidate":true}\nprivate-value\n',
                capture_output=True,
                timeout=10,
            )
        self.assertEqual(result.returncode, 2)
        self.assertEqual(json.loads(result.stdout)["quote"]["status"], "withdrawn")
        self.assertNotIn(b"private", result.stdout + result.stderr)
        self.assertNotIn(b"Traceback", result.stderr)
