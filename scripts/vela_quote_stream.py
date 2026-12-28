"""Read an approved adapter mapping and project one trusted leg into Vela NDJSON.

No network access or credentials. A well-sequenced invalid replacement clears
the leg immediately. Stop on ambiguous ordering so the owner can resynchronize.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from datetime import datetime, timedelta, timezone
from decimal import Decimal

MAX_LINE = 16_384
MAX_SEQUENCE = 2**53 - 1
AGE = timedelta(seconds=60)
UTC = timezone.utc


def require(condition):
    if not condition:
        raise ValueError("Unsupported or invalid input")


def exact(value, keys):
    require(isinstance(value, dict) and value.keys() == keys)


def identifier(value):
    require(isinstance(value, str) and re.fullmatch(r"[!-~]{1,120}", value))


def amount(value, allow_zero=False):
    require(
        isinstance(value, str) and re.fullmatch(r"[0-9]{1,6}(?:\.[0-9]{1,6})?", value)
    )
    number = Decimal(value)
    require(number <= 100000 and (allow_zero or number > 0))
    return number


def instant(value, *, fix=False):
    require(isinstance(value, str))
    if fix:
        require(
            re.fullmatch(r"[0-9]{8}-[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]{3})?", value)
        )
        value = value[:4] + "-" + value[4:6] + "-" + value[6:8] + "T" + value[9:] + "Z"
    require(
        re.fullmatch(
            r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}"
            r"(?:\.[0-9]{1,6})?(?:Z|\+00:00)",
            value,
        )
    )
    # Python 3.10's fromisoformat accepts only three or six fractional digits.
    # Keep the exact time of all valid dealer and delivery quote revisions.
    fmt = "%Y-%m-%dT%H:%M:%S"
    if "." in value:
        fmt += ".%f"
    return datetime.strptime(value, fmt + "%z")


def timestamp(value):
    return value.astimezone(UTC).isoformat().replace("+00:00", "Z")


def unique_object(pairs):
    result = dict(pairs)
    if len(result) == len(pairs):
        return result
    # Duplicate fields invalidate the entire object. A single unambiguous
    # envelope sequence still lets us withdraw the affected leg.
    if sum(key == "sequence" for key, _ in pairs) == 1:
        return {"sequence": result["sequence"]}
    return None


def decode(raw):
    require(0 < len(raw) <= MAX_LINE)
    return json.loads(
        raw.decode("utf-8"),
        object_pairs_hook=unique_object,
        # Only sequence can be numeric. Never let a huge integer in a
        # malformed quote abort parsing before its sequence is known.
        parse_int=lambda raw: int(raw) if len(raw) <= 16 else None,
        parse_constant=lambda _: None,
        parse_float=lambda _: None,
    )


def source_order(event, quote):
    """Compare validated revisions without extending the actual quote lifetime."""
    observed = instant(quote["observed_at"])
    # Several dealer revisions can share the same FIX TransactTime (60).
    # Only use SendingTime (52) to break ties, never to date the price.
    sent = instant(event["fix"]["52"], fix=True) if "fix" in event else observed
    return observed, sent


def convert(mapping, source, target, clock, validate, firm):
    sub, approved = validate(mapping)
    previous = sub["sequence"]
    watermark = None
    withdrawn = False
    for line in iter(lambda: source.readline(MAX_LINE + 1), b""):
        event = decode(line)
        require(isinstance(event, dict))
        sequence = event.get("sequence")
        require(type(sequence) is int and previous < sequence <= MAX_SEQUENCE)
        previous = sequence
        now = clock()
        try:
            quote = firm(event, sub, approved, now)
            order = source_order(event, quote)
            observed = order[0]
            # The API ages cancellations too. An old cancellation is still
            # evidence the leg must clear, so withdraw it locally now.
            require(observed <= now and now - observed < AGE)
            # A new envelope can contain a delayed dealer message. Once
            # withdrawn, even a same-tick replay cannot restore a firm leg.
            if watermark is not None:
                require(order >= watermark)
                if withdrawn and quote["status"] == "firm":
                    require(observed > watermark[0])
        except (ValueError, OverflowError):
            # One leg per input stream. Any cancellation (including a mass
            # cancel), status change, gap signal or invalid replacement clears it.
            quote = {
                "status": "withdrawn",
                "quote_id": approved.get("quote_id", f"withdrawn-{sequence}"),
                "observed_at": timestamp(now),
            }
        withdrawn = quote["status"] == "withdrawn"
        # The server fences withdrawals by receipt time. A delayed export
        # after the source cancellation but before receipt cannot reopen it.
        fence = (now, now) if withdrawn else order
        watermark = fence if watermark is None else max(fence, watermark)
        payload = {
            "subscription_id": sub["subscription_id"],
            "sequence": sequence,
            "quote": quote,
        }
        print(json.dumps(payload, separators=(",", ":")), file=target, flush=True)
    require(watermark is not None)


class AdapterParser(argparse.ArgumentParser):
    def error(self, message):
        self.exit(2, "Expected --mapping FILE. Do not pass credentials.\n")


def main(argv, validate, firm, description=None):
    parser = AdapterParser(description=description or __doc__, allow_abbrev=False)
    parser.add_argument(
        "--mapping", required=True, help="Approved local subscription and RFQ JSON"
    )
    args = parser.parse_args(argv)
    try:
        with open(args.mapping, "rb") as stream:
            mapping = decode(stream.read(MAX_LINE + 1))
        convert(
            mapping,
            sys.stdin.buffer,
            sys.stdout,
            lambda: datetime.now(UTC),
            validate,
            firm,
        )
    except (ValueError, OSError, RecursionError):
        print(
            "Empty or invalid stream, mapping or sequence. Stop publishing and invalidate the leg upstream.",
            file=sys.stderr,
        )
        return 2
    return 0
