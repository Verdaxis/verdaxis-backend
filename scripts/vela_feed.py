"""Publish Vela pricing observations from a trusted server-side adapter."""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import os
import re
import secrets
import select
import signal
import ssl
import stat
import sys
import time
from datetime import datetime
from uuid import UUID

if __package__:
    from . import vela_fix_bid, vela_supply_quote
    from . import vela_quote_stream as stream
else:
    import vela_fix_bid
    import vela_quote_stream as stream
    import vela_supply_quote

require = stream.require
LEGS = ("swap", "supply")
HOSTS = ("api.verdaxis.exchange", "api-staging.verdaxis.exchange")
MAX_RESPONSE = 256 * 1024
TIMEOUT = 10
TERMS = {
    "swap": {"entry_usd_per_mt", "hedge_period"},
    "supply": {"vessel", "port", "product", "delivery_window"},
}
BASIC = {"status", "quote_id", "observed_at"}
FIRM = BASIC | {"valid_until", "quantity_mt", "unit", "side"}
FIELDS = {
    "swap": FIRM
    | TERMS["swap"]
    | {
        "open_long",
        "prior_fixings",
        "exit_bid_usd_per_mt",
        "broker_fees_included",
        "broker_fees_usd_per_mt",
    },
    "supply": FIRM
    | TERMS["supply"]
    | {
        "physical_ask_usd_per_mt",
        "slot_confirmed",
        "delivery_included",
        "delivery_usd_per_mt",
        "other_costs_included",
        "other_costs_usd_per_mt",
    },
}


def unique(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs))
    return result


def encode(value):
    return json.dumps(value, separators=(",", ":"))


def decode(raw):
    return json.loads(raw.decode("utf-8"), object_pairs_hook=unique)


def initialize(path):
    keys = {leg: secrets.token_hex(32) for leg in LEGS}
    require(keys["swap"] != keys["supply"])
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb") as file:
        os.fchmod(fd, 0o600)
        file.write((encode(keys) + "\n").encode("ascii"))
        file.flush()
        os.fsync(fd)
    return {
        f"{leg}_token_sha256": hashlib.sha256(key.encode("ascii")).hexdigest()
        for leg, key in keys.items()
    }


def private_json(path, limit):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as file:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid())
        require(info.st_nlink == 1 and stat.S_IMODE(info.st_mode) == 0o600)
        raw = file.read(limit + 1)
        require(len(raw) <= limit)
        return decode(raw)


def load_keys(path, leg):
    keys = private_json(path, 1024)
    # An isolated leg process may receive a file containing just its token.
    require(isinstance(keys, dict) and leg in keys and keys.keys() <= set(LEGS))
    for token in keys.values():
        require(isinstance(token, str) and re.fullmatch("[0-9a-f]{64}", token))
    require(len(set(keys.values())) == len(keys))
    return keys


def connection(origin, local_test):
    if local_test:
        match = re.fullmatch(
            r"http://(127\.0\.0\.1|localhost|\[::1\])(?::([0-9]{1,5}))?", origin
        )
        require(match)
        port = int(match[2] or "80")
        require(0 < port <= 65535)
        # Resolve the friendly localhost spelling to a literal loopback address.
        host = "::1" if match[1] == "[::1]" else "127.0.0.1"
        return http.client.HTTPConnection(host, port, timeout=TIMEOUT)
    require(origin in {"https://" + host for host in HOSTS})
    return http.client.HTTPSConnection(
        origin.removeprefix("https://"),
        timeout=TIMEOUT,
        context=ssl.create_default_context(),
    )


def request(args, keys, payload=None):
    conn = connection(args.origin, args.local_test)
    headers = {
        "Authorization": "Bearer " + keys[args.leg],
        "Accept": "application/json",
    }
    body = None
    if payload is not None:
        body = encode(payload).encode("ascii")
        require(len(body) <= stream.MAX_LINE)
        headers["Content-Type"] = "application/json"
    try:
        # http.client makes one request. Never follow Location or replay POST.
        conn.request(
            "GET" if body is None else "POST",
            "/api/desk/spread-feeds/" + args.leg,
            body,
            headers,
        )
        response = conn.getresponse()
        require(response.status == 200)
        require(response.headers.get_content_type() == "application/json")
        raw = response.read(MAX_RESPONSE + 1)
        require(len(raw) <= MAX_RESPONSE)
        result = decode(raw)
        require(isinstance(result, dict))
        # Check decoded strings too, in case a peer JSON-escapes a credential.
        require(not any(key in encode(result) for key in keys.values()))
        return result
    finally:
        conn.close()


def subscription_id(value):
    require(
        isinstance(value, str) and str(UUID(value)) == value and UUID(value).int != 0
    )


def sequence(value, minimum=1):
    require(type(value) is int and minimum <= value <= stream.MAX_SEQUENCE)


def subscriptions(args, keys):
    data = request(args, keys)
    stream.exact(data, {"subscriptions"})
    rows = data["subscriptions"]
    require(isinstance(rows, list) and len(rows) <= 50)
    seen = set()
    for row in rows:
        stream.exact(
            row,
            {"subscription_id", "sequence", "cutoff_at", "quantity_mt"}
            | TERMS[args.leg],
        )
        sid = row["subscription_id"]
        subscription_id(sid)
        require(sid not in seen)
        seen.add(sid)
        sequence(row["sequence"], 0)
        stream.instant(row["cutoff_at"])
        stream.amount(row["quantity_mt"])
        for field in TERMS[args.leg]:
            value = row[field]
            require(
                isinstance(value, str) and value.isprintable() and 0 < len(value) <= 120
            )
        if args.leg == "swap":
            stream.amount(row["entry_usd_per_mt"])
    return data


def submit(args, keys, event):
    stream.exact(event, {"subscription_id", "sequence", "quote"})
    subscription_id(event["subscription_id"])
    sequence(event["sequence"])
    quote = event["quote"]
    require(isinstance(quote, dict) and quote.get("status") in ("firm", "withdrawn"))
    stream.exact(quote, BASIC if quote["status"] == "withdrawn" else FIELDS[args.leg])
    require(all(type(v) in (bool, str) for v in quote.values()))
    # Keep economic validation on the server so a rejected replacement clears
    # the previous price and advances its sequence.
    receipt = request(args, keys, event)
    require(
        receipt.keys() in ({"sequence", "accepted"}, {"sequence", "accepted", "reason"})
    )
    require(type(receipt["accepted"]) is bool)
    sequence(receipt["sequence"], event["sequence"])
    if receipt["accepted"]:
        require(receipt["sequence"] == event["sequence"] and "reason" not in receipt)
    elif "reason" in receipt:
        require(
            receipt["reason"] in ("invalid", "inactive", "mismatch", "stale", "expired")
        )
    return receipt


def publish(args, keys, event):
    receipt = submit(args, keys, event)
    print(encode(receipt), flush=True)
    require(receipt["accepted"])


def withdraw(args, keys):
    sid = args.subscription_id
    subscription_id(sid)
    rows = subscriptions(args, keys)["subscriptions"]
    row = next((r for r in rows if r["subscription_id"] == sid), None)
    require(row is not None)
    publish(args, keys, withdrawal(sid, row["sequence"] + 1))


def utc_now():
    return datetime.now(stream.UTC)


def withdrawal(sid, next_sequence):
    return {
        "subscription_id": sid,
        "sequence": next_sequence,
        "quote": {
            "status": "withdrawn",
            "quote_id": f"withdrawn-{next_sequence}",
            "observed_at": stream.timestamp(utc_now()),
        },
    }


def live_records(fd, idle, until):
    # A partial line is never a heartbeat. Read at most one bounded buffer,
    # with a monotonic deadline starting before the first complete record.
    pending = bytearray()
    deadline = time.monotonic() + idle
    while True:
        remaining = min(
            deadline - time.monotonic(), (until - utc_now()).total_seconds()
        )
        require(remaining > 0)
        if b"\n" not in pending:
            room = stream.MAX_LINE - len(pending)
            require(room > 0 and select.select([fd], [], [], remaining)[0])
            chunk = os.read(fd, room)
            require(chunk)
            pending.extend(chunk)
            continue
        end = pending.index(b"\n") + 1
        line = bytes(pending[:end])
        del pending[:end]
        deadline = time.monotonic() + idle
        yield stream.decode(line)


def supervise(args, keys):
    require(1 <= args.idle_seconds <= 60)
    adapter, normalize = (
        (vela_fix_bid, vela_fix_bid.firm)
        if args.leg == "swap"
        else (vela_supply_quote, vela_supply_quote.observation)
    )
    sub, approved = adapter.validate(private_json(args.mapping, stream.MAX_LINE))
    sid = sub["subscription_id"]
    high = sub["sequence"]
    until = min(
        stream.instant(approved["expires_at"]), stream.instant(sub["cutoff_at"])
    )
    require(stream.instant(approved["approved_at"]) <= utc_now() < until)
    require(sub in subscriptions(args, keys)["subscriptions"])

    handlers = {}
    closing = False
    confirmed = False

    def stop(signum, frame):
        if not closing:
            raise InterruptedError

    try:
        for signum in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            handlers[signum] = signal.signal(signum, stop)
        watermark = None
        for event in live_records(sys.stdin.fileno(), args.idle_seconds, until):
            require(isinstance(event, dict))
            seq = event.get("sequence")
            sequence(seq, high + 1)
            # Reserve one sequence for shutdown. Never use stdin for routing.
            require(seq < stream.MAX_SEQUENCE)
            now = utc_now()
            quote = normalize(event, sub, approved, now)
            require(quote["status"] == "firm")
            order = stream.source_order(event, quote)
            require(watermark is None or order >= watermark)
            watermark = order
            # A transport failure can happen after the server committed.
            # A later-arriving in-flight POST must lose to cleanup.
            high = seq
            receipt = submit(
                args, keys, {"subscription_id": sid, "sequence": seq, "quote": quote}
            )
            high = receipt["sequence"]
            require(receipt["accepted"])
    except (Exception, KeyboardInterrupt):
        # Do not log input, server errors or exceptions from the source.
        pass
    finally:
        closing = True
        try:
            confirmed = submit(args, keys, withdrawal(sid, high + 1))["accepted"]
        except (Exception, KeyboardInterrupt):
            pass
        finally:
            for signum, previous in handlers.items():
                signal.signal(signum, previous)
    if confirmed:
        print("Feed stopped. Withdrawal confirmed.", file=sys.stderr)
        return 2
    print(
        "Feed stopped. Withdrawal unconfirmed. Reconcile the subscription immediately.",
        file=sys.stderr,
    )
    return 3


class Parser(argparse.ArgumentParser):
    def error(self, message):
        self.exit(
            2,
            "Invalid options. Use --help. Never pass credentials on the command line.\n",
        )


def main(argv=None):
    parser = Parser(description=__doc__, allow_abbrev=False)
    commands = parser.add_subparsers(dest="command", required=True)
    for command in ("init", "list", "publish", "withdraw", "supervise"):
        p = commands.add_parser(command, allow_abbrev=False)
        p.add_argument("--keys", required=True, help="Private 0600 key file")
        if command != "init":
            p.add_argument("--leg", required=True, choices=LEGS)
            p.add_argument("--origin", required=True)
            p.add_argument(
                "--local-test", action="store_true", help="Loopback HTTP only"
            )
        if command == "supervise":
            p.add_argument(
                "--mapping",
                required=True,
                help="Private approved adapter mapping (0600)",
            )
            p.add_argument(
                "--idle-seconds",
                type=int,
                default=15,
                help="Seconds between complete input records (1 to 60)",
            )
        if command == "withdraw":
            p.add_argument("--subscription-id", required=True)
    args = parser.parse_args(argv)
    try:
        if args.command == "init":
            print(encode(initialize(args.keys)))
            return 0
        keys = load_keys(args.keys, args.leg)
        if args.command == "supervise":
            return supervise(args, keys)
        if args.command == "list":
            print(encode(subscriptions(args, keys)))
        elif args.command == "withdraw":
            withdraw(args, keys)
        else:
            received = False
            for line in iter(
                lambda: sys.stdin.buffer.readline(stream.MAX_LINE + 1), b""
            ):
                require(len(line) <= stream.MAX_LINE)
                publish(args, keys, decode(line))
                received = True
            if not received:
                print(
                    "No feed observations received. Check the source and withdraw the affected leg.",
                    file=sys.stderr,
                )
                return 2
    except FileExistsError:
        print("Key file already exists. Choose a new private path.", file=sys.stderr)
        return 2
    except (ValueError, OSError, RecursionError, http.client.HTTPException):
        print(
            "Feed operation failed. Stop the writer and check the key file, origin and latest sequence.",
            file=sys.stderr,
        )
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
