"""Offline publisher contract. All transports are mocked and keys ephemeral."""

import hashlib
import io
import json
import os
import ssl
import stat
import sys
import tempfile
import unittest
from contextlib import ExitStack, redirect_stderr, redirect_stdout
from email.message import Message
from pathlib import Path
from unittest.mock import Mock, patch

from scripts import vela_feed as feed

SID = "11090916-3f23-4f64-b736-4e98f8e70dba"
ROW = {
    "subscription_id": SID,
    "sequence": 9,
    "cutoff_at": "2035-03-01T16:00:00+00:00",
    "quantity_mt": "500",
    "hedge_period": "June 2035",
    "entry_usd_per_mt": "2000",
}
QUOTE = {
    "quote_id": "firm-7",
    "status": "firm",
    "quantity_mt": "500",
    "observed_at": "2035-02-28T12:00:00Z",
    "valid_until": "2035-02-28T12:00:45Z",
    "hedge_period": "June 2035",
    "entry_usd_per_mt": "2000",
    "unit": "USD/MT",
    "side": "bid",
    "open_long": True,
    "prior_fixings": False,
    "exit_bid_usd_per_mt": "2050",
    "broker_fees_included": False,
    "broker_fees_usd_per_mt": "1.25",
}
EVENT = {"subscription_id": SID, "sequence": 10, "quote": QUOTE}
ORIGIN = "https://api.verdaxis.exchange"


def reply(value, status=200, mime="application/json"):
    response = Mock(status=status, headers=Message())
    response.headers["Content-Type"] = mime
    response.headers["Location"] = "https://unexpected.invalid"
    raw = value if isinstance(value, bytes) else json.dumps(value).encode()
    response.read.side_effect = lambda size: raw[:size]
    return response


def lines(*events):
    return "".join(json.dumps(x) + "\n" for x in events).encode()


class Publisher(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name, "test-keys")
        self.digests = feed.initialize(self.path)
        self.keys = json.loads(self.path.read_text())
        stack = ExitStack()
        self.addCleanup(stack.close)
        self.http = stack.enter_context(patch.object(feed.http.client, "HTTPConnection"))
        self.https = stack.enter_context(
            patch.object(feed.http.client, "HTTPSConnection")
        )
        self.conn = self.https.return_value

    def invoke(
        self, command="list", *extra, leg="swap", origin=ORIGIN, data=b"", path=None
    ):
        args = [command, "--keys", str(path or self.path)]
        if command != "init":
            args += ["--leg", leg, "--origin", origin]
        out, err = io.StringIO(), io.StringIO()
        with (
            patch.object(sys, "stdin", io.TextIOWrapper(io.BytesIO(data))),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            try:
                rc = feed.main(args + list(extra))
            except SystemExit as stop:
                rc = stop.code
        for token in self.keys.values():
            self.assertNotIn(token, out.getvalue() + err.getvalue())
        self.assertNotIn("Traceback", err.getvalue())
        return rc, out.getvalue(), err.getvalue()

    def test_init_exclusive_private_file_and_ascii_digests(self):
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        self.assertEqual(set(self.keys), {"swap", "supply"})
        self.assertNotEqual(self.keys["swap"], self.keys["supply"])
        for leg, token in self.keys.items():
            self.assertRegex(token, "^[a-f0-9]{64}$")
            self.assertEqual(
                self.digests[leg + "_token_sha256"],
                hashlib.sha256(token.encode("ascii")).hexdigest(),
            )
        before = self.path.read_bytes()
        self.assertEqual(self.invoke("init")[:2], (2, ""))
        self.assertEqual(self.path.read_bytes(), before)
        new = self.path.with_name("new")
        rc, stdout, stderr = self.invoke("init", path=new)
        self.assertEqual((rc, stderr), (0, ""))
        self.assertEqual(set(json.loads(stdout)), set(self.digests))
        for secret in json.loads(new.read_text()).values():
            self.assertNotIn(secret, stdout)

    def test_no_symlinks_hardlinks_or_shared_files(self):
        linked = self.path.with_name("link")
        linked.symlink_to(self.path)
        self.assertEqual(self.invoke("init", path=linked)[0], 2)
        self.assertEqual(self.invoke(path=linked)[0], 2)
        os.link(self.path, self.path.with_name("second"))
        self.assertEqual(self.invoke()[0], 2)
        self.path.with_name("second").unlink()
        self.path.chmod(0o640)
        self.assertEqual(self.invoke()[0], 2)
        self.https.assert_not_called()

    def test_reject_bad_tokens_and_unknown_options_without_echo(self):
        for key in ["abc", "A" * 64, "a" * 63 + "\n", self.keys["supply"]]:
            self.path.write_text(json.dumps(dict(self.keys, swap=key)))
            self.assertEqual(self.invoke()[0], 2)
        self.assertEqual(self.invoke("list", self.keys["swap"])[0], 2)
        self.https.assert_not_called()

    def test_private_list_uses_only_selected_leg_and_verified_tls(self):
        self.conn.getresponse.return_value = reply({"subscriptions": [ROW]})
        rc, stdout, stderr = self.invoke()
        self.assertEqual((rc, stderr), (0, ""))
        self.assertEqual(json.loads(stdout), {"subscriptions": [ROW]})
        self.https.assert_called_once()
        self.assertEqual(self.https.call_args.args[0], "api.verdaxis.exchange")
        self.assertGreater(self.https.call_args.kwargs["timeout"], 0)
        context = self.https.call_args.kwargs["context"]
        self.assertEqual(context.verify_mode, ssl.CERT_REQUIRED)
        self.assertTrue(context.check_hostname)
        self.conn.request.assert_called_once_with(
            "GET",
            "/api/desk/spread-feeds/swap",
            None,
            {
                "Authorization": "Bearer " + self.keys["swap"],
                "Accept": "application/json",
            },
        )
        self.conn.close.assert_called_once()

    def test_origin_restrictions(self):
        for origin in [
            "http://localhost:8000",
            "http://127.0.0.1",
            "https://other.invalid",
            ORIGIN + ".invalid",
            ORIGIN + "/",
            ORIGIN + "?key=0",
            ORIGIN + "#fragment",
            ORIGIN + "@other.invalid",
            ORIGIN + ":443",
            ORIGIN + "\r\nX: private",
        ]:
            with self.subTest(origin=origin):
                self.assertEqual(self.invoke(origin=origin)[0], 2)
        for origin in [
            ORIGIN,
            "http://127.0.0.1.invalid",
            "http://127.0.0.2",
            "http://localhost:8888@wrong.invalid",
            "http://localhost:65536",
        ]:
            self.assertEqual(self.invoke("list", "--local-test", origin=origin)[0], 2)
        self.https.assert_not_called()
        self.http.assert_not_called()

    def test_local_test_pins_loopback_and_isolated_leg_keys(self):
        self.path.write_text(json.dumps({"supply": self.keys["supply"]}))
        self.assertEqual(self.invoke()[0], 2)
        local = self.http.return_value
        local.getresponse.return_value = reply({"subscriptions": []})
        self.assertEqual(
            self.invoke(
                "list", "--local-test", leg="supply", origin="http://localhost:8888"
            )[0],
            0,
        )
        self.http.assert_called_once_with("127.0.0.1", 8888, timeout=feed.TIMEOUT)
        self.assertEqual(
            local.request.call_args.args[1], "/api/desk/spread-feeds/supply"
        )
        self.assertEqual(
            local.request.call_args.args[3]["Authorization"],
            "Bearer " + self.keys["supply"],
        )

    def test_redirects_http_errors_timeouts_never_echo_or_retry(self):
        self.conn.getresponse.side_effect = [
            reply(self.keys["swap"], 307),
            reply(self.keys["swap"], 401),
            TimeoutError(self.keys["swap"]),
            reply(b"PRIVATE", mime="text/plain"),
        ]
        for n in range(1, 5):
            self.assertEqual(self.invoke()[:2], (2, ""))
            self.assertEqual(self.conn.request.call_count, n)
            self.assertEqual(self.conn.close.call_count, n)

    def test_ambiguous_oversized_or_private_response_suppressed(self):
        self.conn.getresponse.side_effect = [
            reply({"subscriptions": [dict(ROW, hedge_period=self.keys["swap"])]}),
            reply({"subscriptions": [dict(ROW, private_note="private")]}),
            reply({"subscriptions": [ROW, ROW]}),
            reply(b'{"subscriptions":[],"subscriptions":[]}'),
            reply(b'{"subscriptions":[]}' + b" " * feed.MAX_RESPONSE),
        ]
        for _ in range(5):
            self.assertEqual(self.invoke()[:2], (2, ""))

    def test_publish_exact_adapter_payload_and_stop_on_rejection(self):
        receipts = [
            {"accepted": True, "sequence": 10},
            {"accepted": False, "sequence": 11, "reason": "expired"},
        ]
        self.conn.getresponse.side_effect = [reply(value) for value in receipts]
        raw = lines(EVENT, dict(EVENT, sequence=11), dict(EVENT, sequence=12))
        rc, stdout, stderr = self.invoke("publish", data=raw)
        self.assertEqual(rc, 2)
        self.assertEqual([json.loads(line) for line in stdout.splitlines()], receipts)
        self.assertNotIn("firm-7", stdout + stderr)
        self.assertEqual(self.conn.request.call_count, 2)
        method, target, body, headers = self.conn.request.call_args_list[0].args
        self.assertEqual((method, target), ("POST", "/api/desk/spread-feeds/swap"))
        self.assertEqual(json.loads(body), EVENT)
        self.assertEqual(headers["Content-Type"], "application/json")

    def test_empty_publisher_input_never_implies_a_healthy_provider(self):
        rc, stdout, stderr = self.invoke("publish", data=b"")
        self.assertEqual((rc, stdout), (2, ""))
        self.assertIn("No feed observations", stderr)
        self.https.assert_not_called()
        self.http.assert_not_called()

    def test_ambiguous_or_cross_leg_input_never_forwarded(self):
        for data in [
            b"[" * (feed.stream.MAX_LINE + 1),
            b"{}",
            lines(dict(EVENT, sequence=True)),
            lines(dict(EVENT, sequence=2**53)),
            lines(dict(EVENT, body="private")),
            lines(EVENT).replace(b'"sequence":', b'"sequence":11,"sequence":'),
            lines(dict(EVENT, quote=dict(QUOTE, extra="private"))),
        ]:
            self.assertEqual(self.invoke("publish", data=data)[:2], (2, ""))
        self.assertEqual(self.invoke("publish", data=lines(EVENT), leg="supply")[0], 2)
        self.https.assert_not_called()

    def test_replay_latest_sequence_reported_without_auto_resubmission(self):
        receipt = {"accepted": False, "sequence": 19}
        self.conn.getresponse.return_value = reply(receipt)
        rc, stdout, _ = self.invoke("publish", data=lines(EVENT))
        self.assertEqual(rc, 2)
        self.assertEqual(json.loads(stdout), receipt)
        self.conn.request.assert_called_once()

    def test_wrong_receipts_are_suppressed(self):
        for receipt in [
            {"accepted": True, "sequence": 11},
            {"accepted": True, "sequence": 9},
            {"accepted": 1, "sequence": 10},
            {"accepted": False, "sequence": 10, "reason": "private"},
            {"accepted": True, "sequence": 10, "debug": "private"},
        ]:
            self.conn.getresponse.return_value = reply(receipt)
            self.assertEqual(self.invoke("publish", data=lines(EVENT))[:2], (2, ""))

    def test_withdraw_fetches_next_sequence_and_does_not_echo_terms(self):
        self.conn.getresponse.side_effect = [
            reply({"subscriptions": [ROW]}),
            reply({"accepted": True, "sequence": 10}),
        ]
        rc, stdout, _ = self.invoke("withdraw", "--subscription-id", SID)
        self.assertEqual(rc, 0)
        self.assertEqual(json.loads(stdout), {"accepted": True, "sequence": 10})
        first, second = self.conn.request.call_args_list
        self.assertEqual(first.args[0], "GET")
        self.assertEqual(second.args[0], "POST")
        event = json.loads(second.args[2])
        self.assertEqual((event["sequence"], event["subscription_id"]), (10, SID))
        self.assertEqual(set(event["quote"]), feed.BASIC)
        self.assertEqual(event["quote"]["status"], "withdrawn")
        feed.stream.instant(event["quote"]["observed_at"])

    def test_missing_or_exhausted_subscription_never_guesses_sequence(self):
        for rows in [[], [dict(ROW, sequence=feed.stream.MAX_SEQUENCE)]]:
            self.conn.getresponse.return_value = reply({"subscriptions": rows})
            self.assertEqual(self.invoke("withdraw", "--subscription-id", SID)[0], 2)
        self.assertEqual(
            [c.args[0] for c in self.conn.request.call_args_list], ["GET", "GET"]
        )


class ContinuousFeed(unittest.TestCase):
    """Real pipe reads, mocked time and transport. No live API or dealer."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.keys = Path(directory.name, "keys")
        feed.initialize(self.keys)
        self.config = Path(directory.name, "mapping")
        self.mapping = {
            "subscription": ROW,
            "approval": {
                "subscription_id": SID,
                "hedge_period": ROW["hedge_period"],
                "entry_usd_per_mt": "2000",
                "remaining_mt": "500",
                "approved_at": "2035-02-28T11:00:00Z",
                "expires_at": "2035-02-28T13:00:00Z",
                "buyer_id": "Buyer",
                "position_id": "Position",
                "account": "Private",
                "dealer_comp_id": "Dealer",
                "target_comp_id": "Desk",
                "security_id": "Oil",
                "security_id_source": "8",
                "symbol": "FUEL",
                "quote_req_id": "RFQ",
                "side_54": "dealer_buy",
                "unit": "USD/MT",
                "broker_fees_included": True,
                "broker_fees_usd_per_mt": "0",
                "open_long": True,
                "prior_fixings": False,
                "unwind_confirmed": True,
            },
        }
        self.event = {
            "sequence": 10,
            "buyer_id": "Buyer",
            "position_id": "Position",
            "fix": {
                "8": "FIX.4.4",
                "35": "S",
                "49": "Dealer",
                "56": "Desk",
                "1": "Private",
                "48": "Oil",
                "22": "8",
                "55": "FUEL",
                "131": "RFQ",
                "117": "quote-secret",
                "537": "1",
                "54": "1",
                "15": "USD",
                "423": "2",
                "132": "2050.125",
                "134": "500",
                "38": "500",
                "60": "20350228-12:00:00",
                "52": "20350228-12:00:00",
                "62": "20350228-12:00:45",
            },
        }
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(
            patch.object(
                feed,
                "utc_now",
                return_value=feed.stream.instant("2035-02-28T12:00:02Z"),
            )
        )
        self.responses = []
        self.posts = []
        self.leg = "swap"
        self.remote = ROW
        stack.enter_context(patch.object(feed, "request", side_effect=self.request))

    def request(self, args, keys, payload=None):
        if payload is None:
            return {"subscriptions": [self.remote]}
        self.posts.append((args.leg, payload))
        if self.responses:
            response = self.responses.pop(0)
            if isinstance(response, Exception):
                raise response
            return response
        return {"accepted": True, "sequence": payload["sequence"]}

    def run_source(self, data=b"", rc=2, expected="Withdrawal confirmed.", idle="15"):
        self.config.write_text(json.dumps(self.mapping))
        self.config.chmod(0o600)
        args = [
            "supervise",
            "--keys",
            str(self.keys),
            "--mapping",
            str(self.config),
            "--leg",
            self.leg,
            "--origin",
            ORIGIN,
            "--idle-seconds",
            idle,
        ]
        out, err = io.StringIO(), io.StringIO()
        read_fd, write_fd = os.pipe()
        with os.fdopen(write_fd, "wb") as sink:
            sink.write(data)
        with (
            os.fdopen(read_fd, "rb") as source,
            patch.object(sys, "stdin", source),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            actual = feed.main(args)
        self.assertEqual(actual, rc)
        self.assertEqual(out.getvalue(), "")
        self.assertIn(expected, err.getvalue())
        for value in [
            "Private",
            "quote-secret",
            "2050.125",
            SID,
            *json.loads(self.keys.read_bytes()).values(),
        ]:
            self.assertNotIn(value, err.getvalue())
        for leg, event in self.posts:
            self.assertEqual(leg, self.leg)
            self.assertEqual(event["subscription_id"], SID)
        return [(e["sequence"], e["quote"]["status"]) for _, e in self.posts]

    def test_eof_on_live_price_retracts_and_never_retimes(self):
        self.assertEqual(
            self.run_source(lines(self.event)), [(10, "firm"), (11, "withdrawn")]
        )
        self.assertEqual(
            self.posts[0][1]["quote"]["observed_at"], "2035-02-28T12:00:00Z"
        )
        self.assertEqual(
            self.posts[0][1]["quote"]["valid_until"], "2035-02-28T12:00:45Z"
        )

    def test_first_message_stall_retracts_even_without_a_quote(self):
        with (
            patch.object(feed.select, "select", return_value=([], [], [])) as wait,
            patch.object(feed.time, "monotonic", return_value=10),
        ):
            self.assertEqual(self.run_source(), [(10, "withdrawn")])
        self.assertEqual(wait.call_args.args[-1], 15)

    def test_silence_after_price_and_approval_deadline_use_earliest_timer(self):
        self.mapping["approval"]["expires_at"] = "2035-02-28T12:00:04Z"
        with patch.object(
            feed.select, "select", side_effect=[([0], [], []), ([], [], [])]
        ) as wait:
            self.assertEqual(
                self.run_source(lines(self.event)), [(10, "firm"), (11, "withdrawn")]
            )
        self.assertEqual([c.args[-1] for c in wait.call_args_list], [2, 2])
        self.assertEqual(
            self.posts[0][1]["quote"]["valid_until"], "2035-02-28T12:00:04Z"
        )

    def test_many_records_in_one_read_keep_distinct_source_sequences(self):
        data = lines(self.event, dict(self.event, sequence=12))
        self.assertEqual(
            self.run_source(data), [(10, "firm"), (12, "firm"), (13, "withdrawn")]
        )

    def test_same_transaction_time_cannot_rewind_an_executable_bid(self):
        # $2,088 delivered. The late message would falsely cross below $35.
        def revision(sequence, millis, bid):
            tags = {
                **self.event["fix"],
                "52": f"20350228-12:00:00.{millis}",
                "132": bid,
            }
            return dict(self.event, sequence=sequence, fix=tags)

        data = lines(
            revision(10, 200, "2048"),
            revision(11, 800, "2050"),
            revision(12, 300, "2060"),
        )
        self.assertEqual(
            self.run_source(data), [(10, "firm"), (11, "firm"), (12, "withdrawn")]
        )
        bids = [e["quote"].get("exit_bid_usd_per_mt") for _, e in self.posts]
        self.assertEqual(bids, ["2048", "2050", None])

    def test_interrupted_input_after_firm_retracts(self):
        with patch.object(
            feed.select, "select", side_effect=[([0], [], []), InterruptedError()]
        ):
            self.assertEqual(
                self.run_source(lines(self.event)), [(10, "firm"), (11, "withdrawn")]
            )

    def test_partial_line_cannot_reset_first_message_deadline(self):
        with (
            patch.object(
                feed.select, "select", side_effect=[([0], [], []), ([], [], [])]
            ) as wait,
            patch.object(feed.time, "monotonic", side_effect=[0, 0, 13]),
        ):
            self.assertEqual(
                self.run_source(b'{"sequence":10,"fix":"Private'), [(10, "withdrawn")]
            )
        self.assertEqual([c.args[-1] for c in wait.call_args_list], [15, 2])

    def test_partial_valid_json_at_eof_never_publishes(self):
        self.assertEqual(
            self.run_source(lines(self.event).rstrip()), [(10, "withdrawn")]
        )

    def test_line_buffer_is_bounded_before_newline(self):
        with patch.object(
            feed.os, "read", return_value=b" " * feed.stream.MAX_LINE
        ) as read:
            self.assertEqual(self.run_source(), [(10, "withdrawn")])
        self.assertEqual(read.call_count, 1)
        self.assertEqual(read.call_args.args[1], feed.stream.MAX_LINE)

    def test_malformed_record_clears_price_without_logging_input(self):
        data = (
            lines(self.event) + b'{"Private"\n' + lines(dict(self.event, sequence=12))
        )
        self.assertEqual(self.run_source(data), [(10, "firm"), (11, "withdrawn")])

    def test_forged_subscription_cannot_redirect_withdrawal(self):
        forged = dict(
            self.event, subscription_id="91090916-3f23-4f64-b736-4e98f8e70dba"
        )
        self.assertEqual(self.run_source(lines(forged)), [(10, "withdrawn")])

    def test_old_mapping_cannot_claim_or_cancel_another_writer(self):
        self.remote = dict(ROW, sequence=10)
        self.assertEqual(
            self.run_source(lines(self.event), expected="Feed operation failed"), []
        )

    def test_declined_observation_and_racing_withdrawal_do_not_loop(self):
        self.responses = [
            {"accepted": False, "sequence": 10, "reason": "expired"},
            {"accepted": False, "sequence": 12},
        ]
        self.assertEqual(
            self.run_source(lines(self.event), rc=3, expected="Withdrawal unconfirmed"),
            [(10, "firm"), (11, "withdrawn")],
        )

    def test_lost_response_to_inflight_quote_needs_newer_withdrawal(self):
        self.responses = [TimeoutError("Private")]
        self.assertEqual(
            self.run_source(lines(dict(self.event, sequence=22))),
            [(22, "firm"), (23, "withdrawn")],
        )

    def test_duplicate_receipt_fences_latest_consumed_sequence(self):
        self.responses = [{"accepted": False, "sequence": 15}]
        self.assertEqual(
            self.run_source(lines(self.event)), [(10, "firm"), (16, "withdrawn")]
        )

    def test_cleanup_network_failure_is_distinct_and_redacted(self):
        self.responses = [TimeoutError("Private")]
        self.assertEqual(
            self.run_source(rc=3, expected="Withdrawal unconfirmed"),
            [(10, "withdrawn")],
        )

    def test_sigterm_in_wait_restores_original_handler(self):
        previous = feed.signal.getsignal(feed.signal.SIGTERM)

        def interrupt(*unused):
            handler = feed.signal.getsignal(feed.signal.SIGTERM)
            handler(feed.signal.SIGTERM, None)

        with patch.object(feed.select, "select", side_effect=interrupt):
            self.assertEqual(self.run_source(), [(10, "withdrawn")])
        self.assertIs(feed.signal.getsignal(feed.signal.SIGTERM), previous)

    def test_stale_quote_after_good_record_does_not_renew_it(self):
        stale = dict(
            self.event,
            sequence=11,
            fix={**self.event["fix"], "60": "20350228-11:59:00"},
        )
        self.assertEqual(
            self.run_source(lines(self.event, stale)), [(10, "firm"), (11, "withdrawn")]
        )

    def test_supplier_leg_binds_slot_and_clears_on_loss(self):
        self.leg = "supply"
        terms = dict(
            vessel="V",
            port="P",
            product="Fuel",
            delivery_window="May 2035",
            quantity_mt="500",
        )
        identity = dict(
            supplier_id="Seller", account="Private", rfq_id="R", quote_id="quote-secret"
        )
        self.remote = dict(
            terms, subscription_id=SID, sequence=9, cutoff_at=ROW["cutoff_at"]
        )
        self.mapping = {
            "subscription": self.remote,
            "columns": {},
            "approval": dict(
                terms,
                **identity,
                subscription_id=SID,
                approved_at="2035-02-28T11:00:00Z",
                expires_at="2035-02-28T13:00:00Z",
            ),
        }
        row = dict(
            terms,
            **identity,
            status="firm",
            phase="pre_award",
            provenance="real",
            side="ask",
            unit="USD/MT",
            slot_confirmed=True,
            physical_ask_usd_per_mt="2050.125",
            delivery_included=False,
            delivery_amount="7500",
            delivery_unit="USD/STEM",
            other_costs_included=True,
            other_costs_usd_per_mt="0",
            observed_at=QUOTE["observed_at"],
            valid_until=QUOTE["valid_until"],
        )
        data = lines(
            {"sequence": 10, "row": row},
            {"sequence": 11, "row": dict(row, slot_confirmed=False)},
        )
        self.assertEqual(self.run_source(data), [(10, "firm"), (11, "withdrawn")])
        self.assertEqual(self.posts[0][1]["quote"]["delivery_usd_per_mt"], "15")
