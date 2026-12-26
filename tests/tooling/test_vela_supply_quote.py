"""Offline fixtures for the authorized pre-award report adapter."""

import io
import json
import subprocess
import sys
import tempfile
import unittest
from decimal import Inexact, localcontext
from pathlib import Path

from scripts import vela_supply_quote as supply

NOW = "2026-12-19T09:00:00Z"
SID = "4b7ab667-a5d4-43bb-8b3a-2d43a45d96ce"
TERMS = dict(
    vessel="Aurora",
    port="Rotterdam",
    product="Bio Methanol",
    delivery_window="2027-01-07/2027-01-09",
    quantity_mt="500",
)
CUSTOMER = dict(
    supplier_id="S-45", account="BUYER-PRIVATE", rfq_id="RFQ-61", quote_id="Q-77"
)
QUOTE = dict(
    **TERMS,
    **CUSTOMER,
    status="firm",
    provenance="real",
    phase="pre_award",
    observed_at="2026-12-19T08:59:50Z",
    valid_until="2026-12-19T09:01:15Z",
    unit="USD/MT",
    side="ask",
    physical_ask_usd_per_mt="2060.000001",
    slot_confirmed=True,
    delivery_unit="USD/STEM",
    delivery_amount="7500.00",
    delivery_included=False,
    other_costs_included=True,
    other_costs_usd_per_mt="0",
)


def mapping():
    return {
        "subscription": dict(
            **TERMS,
            subscription_id=SID,
            sequence=8,
            cutoff_at="2026-12-20T00:00:00+00:00",
        ),
        "approval": dict(
            **TERMS,
            **CUSTOMER,
            subscription_id=SID,
            approved_at="2026-12-18T00:00:00Z",
            expires_at="2026-12-19T12:00:00Z",
        ),
        "columns": {},
    }


def convert(*rows, config=None, raw=None):
    if raw is None:
        raw = "".join(
            json.dumps({"sequence": n, "row": row}) + "\n"
            for n, row in enumerate(rows, 9)
        ).encode()
    output = io.StringIO()
    supply.convert(
        config or mapping(), io.BytesIO(raw), output, lambda: supply.instant(NOW)
    )
    return [json.loads(line) for line in output.getvalue().splitlines()]


class SupplyReport(unittest.TestCase):
    def test_utc_quote_times_preserve_each_supported_fractional_precision(self):
        for suffix in ("Z", "+00:00"):
            for digits in range(1, 7):
                fraction = "123456"[:digits]
                raw = f"2026-12-19T08:59:50.{fraction}{suffix}"
                [event] = convert(dict(QUOTE, observed_at=raw))
                self.assertEqual(
                    event["quote"]["observed_at"],
                    f"2026-12-19T08:59:50.{fraction.ljust(6, '0')}Z",
                )
        for bad in (".1234567Z", ".5+08:00", ".Z"):
            with self.assertRaises(ValueError):
                supply.instant("2026-12-19T08:59:50" + bad)

    def test_custom_columns_and_exact_per_tonne_charge(self):
        config = mapping()
        config["columns"] = {
            "delivery_amount": "Barging USD",
            "quote_id": "Quotation #",
        }
        row = dict(QUOTE)
        row["Barging USD"] = row.pop("delivery_amount")
        row["Quotation #"] = row.pop("quote_id")
        [event] = convert(row, config=config)
        self.assertEqual(
            event,
            {
                "subscription_id": SID,
                "sequence": 9,
                "quote": {
                    **TERMS,
                    "quote_id": "Q-77",
                    "status": "firm",
                    "observed_at": QUOTE["observed_at"],
                    "valid_until": "2026-12-19T09:00:50Z",
                    "unit": "USD/MT",
                    "side": "ask",
                    "slot_confirmed": True,
                    "physical_ask_usd_per_mt": "2060.000001",
                    "delivery_included": False,
                    "delivery_usd_per_mt": "15",
                    "other_costs_included": True,
                    "other_costs_usd_per_mt": "0",
                },
            },
        )

    def test_explicit_inclusions_and_separate_supplier_charges(self):
        a, b = convert(
            dict(QUOTE, delivery_included=True, delivery_amount="0"),
            dict(
                QUOTE,
                delivery_unit="USD/MT",
                delivery_amount="20.000001",
                other_costs_included=False,
                other_costs_usd_per_mt="1.05",
            ),
        )
        self.assertTrue(a["quote"]["delivery_included"])
        self.assertEqual(a["quote"]["delivery_usd_per_mt"], "0")
        self.assertEqual(b["quote"]["delivery_usd_per_mt"], "20.000001")
        self.assertEqual(b["quote"]["other_costs_usd_per_mt"], "1.05")

    def test_never_round_flat_charges_or_truncate_tonnes(self):
        config = mapping()
        for name in ["approval", "subscription"]:
            config[name]["quantity_mt"] = "3.000001"
        row = dict(QUOTE, quantity_mt="3.000001")
        exact, repeating = convert(
            dict(row, delivery_amount="30.000010"),
            dict(row, delivery_amount="30"),
            config=config,
        )
        self.assertEqual(exact["quote"]["delivery_usd_per_mt"], "10")
        self.assertEqual(repeating["quote"]["status"], "withdrawn")

    def test_embedded_decimal_context_cannot_round_charges_or_hide_remainders(self):
        with localcontext() as context:
            context.prec = 6
            context.traps[Inexact] = True
            exact, fractional = convert(
                dict(QUOTE, delivery_amount="7500.000500"),
                dict(QUOTE, delivery_amount="7500.000501"),
            )
        self.assertEqual(exact["quote"]["delivery_usd_per_mt"], "15.000001")
        self.assertEqual(fractional["quote"]["status"], "withdrawn")

    def test_canonical_columns_cannot_swap_ask_and_flat_delivery_charge(self):
        config = mapping()
        config["columns"] = {
            "physical_ask_usd_per_mt": "delivery_amount",
            "delivery_amount": "physical_ask_usd_per_mt",
        }
        row = dict(QUOTE, physical_ask_usd_per_mt="2060", delivery_amount="50")
        with self.assertRaises(ValueError):
            convert(row, config=config)

    def test_invalid_replacement_or_any_missing_field_clears_previous_ask(self):
        invalid = {
            **{k: "other" for k in TERMS.keys() | CUSTOMER.keys()},
            "status": "indicative",
            "phase": "awarded",
            "provenance": "demo",
            "side": "bid",
            "unit": "EUR/MT",
            "slot_confirmed": 1,
            "physical_ask_usd_per_mt": "0",
            "delivery_amount": -1,
            "delivery_unit": "USD/BBL",
            "delivery_included": True,
            "other_costs_included": 1,
            "other_costs_usd_per_mt": "1",
            "unknown_column": "private",
            "observed_at": "2026-12-19T08:59:00Z",
            "valid_until": NOW,
        }
        for key, value in invalid.items():
            with self.subTest(key=key):
                replaced = dict(QUOTE, **{key: value})
                missing = {k: v for k, v in QUOTE.items() if k != key}
                rows = [replaced, missing] if key in QUOTE else [replaced]
                first, *rest = convert(QUOTE, *rows)
                self.assertEqual(first["quote"]["status"], "firm")
                for index, output in enumerate(rest, 10):
                    self.assertEqual(output["sequence"], index)
                    self.assertEqual(
                        output["quote"],
                        {"status": "withdrawn", "quote_id": "Q-77", "observed_at": NOW},
                    )

    def test_expiry_is_limited_by_approval_slot_and_booking_deadline(self):
        for section, field in [
            ("subscription", "cutoff_at"),
            ("approval", "expires_at"),
        ]:
            config = mapping()
            config[section][field] = deadline = "2026-12-19T09:00:02Z"
            self.assertEqual(
                convert(QUOTE, config=config)[0]["quote"]["valid_until"], deadline
            )
            config[section][field] = NOW
            self.assertEqual(
                convert(QUOTE, config=config)[0]["quote"]["status"], "withdrawn"
            )
        for field, value in [
            ("observed_at", "2026-12-19T09:00:00.000001Z"),
            ("observed_at", "2026-12-19T08:59:59.1234567Z"),
            ("observed_at", "2026-12-19T08:59:59"),
            ("valid_until", "2026-12-19T09:00:00+01:00"),
        ]:
            [output] = convert(dict(QUOTE, **{field: value}))
            self.assertEqual(output["quote"]["status"], "withdrawn")

    def test_withdrawal_retains_supplier_time_and_only_public_fields(self):
        row = dict(**CUSTOMER, status="withdrawn", observed_at="2026-12-19T08:59:58Z")
        _, last = convert(QUOTE, row)
        self.assertEqual(
            last,
            {
                "subscription_id": SID,
                "sequence": 10,
                "quote": {
                    "status": "withdrawn",
                    "quote_id": "Q-77",
                    "observed_at": row["observed_at"],
                },
            },
        )

    def test_stale_cancellation_is_a_fresh_local_withdrawal(self):
        for at in ("2026-12-19T08:59:00Z", "2026-12-19T08:58:59.999999Z"):
            row = dict(CUSTOMER, status="withdrawn", observed_at=at)
            [last] = convert(row)
            self.assertEqual(
                last["quote"],
                {"status": "withdrawn", "quote_id": "Q-77", "observed_at": NOW},
            )

    def test_retraction_fences_delayed_revisions_until_receipt(self):
        row = dict(CUSTOMER, status="withdrawn", observed_at="2026-12-19T08:59:49Z")
        output = convert(row, QUOTE, dict(QUOTE, observed_at=NOW))
        self.assertEqual(
            [event["quote"]["status"] for event in output], ["withdrawn"] * 3
        )

    def test_empty_supplier_stream_cannot_signal_success(self):
        with self.assertRaises(ValueError):
            convert(raw=b"")

    def test_unapproved_subscription_or_ambiguous_column_names_stop_the_stream(self):
        for key, value in [
            ("subscription_id", "48706674-8b34-4c00-a531-3db9a89d6cc7"),
            ("port", "Singapore"),
            ("quantity_mt", "501"),
            ("account", ""),
            ("quote_id", ["Q-77", "Q-78"]),
            ("unexpected", "private"),
        ]:
            config = mapping()
            config["approval"][key] = value
            with self.assertRaises(ValueError):
                convert(QUOTE, config=config)
        for columns in [
            {"delivery_amount": "quantity_mt"},
            {"unknown": "vessel"},
            {"quote_id": "A", "rfq_id": "A"},
        ]:
            config = mapping()
            config["columns"] = columns
            with self.assertRaises(ValueError):
                convert(QUOTE, config=config)

    def test_duplicate_fields_and_sequence_replays(self):
        duplicate = json.dumps(QUOTE).replace(
            '"status":', '"status":"indicative","status":'
        )
        [event] = convert(raw=('{"sequence":9,"row":' + duplicate + "}").encode())
        self.assertEqual(event["quote"]["status"], "withdrawn")
        for raw in [
            b'{"sequence":8}',
            b'{"sequence":9}\n{"sequence":9}',
            b'{"sequence":9,"sequence":10}',
            b'{"sequence":false}',
            b'{"sequence":9007199254740992}',
            b"{" * 16385,
        ]:
            with self.assertRaises(ValueError):
                convert(raw=raw)

    def test_cli_never_echoes_private_input(self):
        cmd = [sys.executable, str(Path(supply.__file__))]
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder, "mapping.json")
            path.write_text(json.dumps(mapping()), encoding="utf-8")
            for args in [["--mapping", str(path)], ["--mapping", str(path), "PRIVATE"]]:
                result = subprocess.run(
                    cmd + args, input=b"PRIVATE", capture_output=True
                )
                self.assertEqual(result.returncode, 2)
                self.assertEqual(result.stdout, b"")
                self.assertNotIn(b"PRIVATE", result.stderr)
                self.assertNotIn(b"Traceback", result.stderr)


if __name__ == "__main__":
    unittest.main()
