"""Convert one authorized dealer's parsed FIX 4.4 quote stream to Vela NDJSON.

No sockets, credentials or trading. Run one process per approved position/RFQ.
The session owner validates the wire protocol, routes all invalidations and
assigns a durable increasing sequence (independent of FIX sequence resets).
See checks/swap-sources.md for the supported bilateral convention and examples.
"""

from __future__ import annotations

from uuid import UUID

if __package__:
    from . import vela_quote_stream as stream
else:
    import vela_quote_stream as stream

require = stream.require
exact = stream.exact
amount = stream.amount
instant = stream.instant

# FIX 4.4 Quote: https://fiximate.fixtrading.org/legacy/en/FIX.4.4/body_505583.html
# This bilateral profile defines 54 from the dealer's perspective, and both
# OrderQty and BidSize in metric tonnes. No implicit contract multipliers.
FIXED = {"8": "FIX.4.4", "35": "S", "537": "1", "54": "1", "15": "USD", "423": "2"}
BINDINGS = {
    "49": "dealer_comp_id",
    "56": "target_comp_id",
    "1": "account",
    "131": "quote_req_id",
    "48": "security_id",
    "22": "security_id_source",
    "55": "symbol",
}
QUOTE_TAGS = set(FIXED) | set(BINDINGS) | {"117", "132", "134", "38", "60", "52", "62"}
SUBSCRIPTION = {
    "subscription_id",
    "sequence",
    "hedge_period",
    "quantity_mt",
    "entry_usd_per_mt",
    "cutoff_at",
}
APPROVAL = set(BINDINGS.values()) | {
    "subscription_id",
    "buyer_id",
    "position_id",
    "hedge_period",
    "remaining_mt",
    "entry_usd_per_mt",
    "open_long",
    "prior_fixings",
    "unwind_confirmed",
    "unit",
    "side_54",
    "broker_fees_included",
    "broker_fees_usd_per_mt",
    "approved_at",
    "expires_at",
}


def validate(mapping):
    exact(mapping, {"subscription", "approval"})
    sub, approved = mapping["subscription"], mapping["approval"]
    exact(sub, SUBSCRIPTION)
    exact(approved, APPROVAL)
    sid = sub["subscription_id"]
    require(isinstance(sid, str) and str(UUID(sid)) == sid and UUID(sid).int != 0)
    require(sid == approved["subscription_id"])
    require(type(sub["sequence"]) is int and 0 <= sub["sequence"] < stream.MAX_SEQUENCE)
    period = sub["hedge_period"]
    require(
        isinstance(period, str)
        and period == period.strip()
        and period.isprintable()
        and 0 < len(period) <= 120
        and period == approved["hedge_period"]
    )
    require(amount(sub["quantity_mt"]) == amount(approved["remaining_mt"]))
    require(amount(sub["entry_usd_per_mt"]) == amount(approved["entry_usd_per_mt"]))
    require(approved["unit"] == "USD/MT" and approved["side_54"] == "dealer_buy")
    require(
        approved["open_long"] is True
        and approved["prior_fixings"] is False
        and approved["unwind_confirmed"] is True
    )
    for name in (*BINDINGS.values(), "position_id", "buyer_id"):
        stream.identifier(approved[name])
    included = approved["broker_fees_included"]
    fees = amount(approved["broker_fees_usd_per_mt"], allow_zero=True)
    require(type(included) is bool and (not included or fees == 0))
    approved_at = instant(approved["approved_at"])
    require(
        approved_at < min(instant(approved["expires_at"]), instant(sub["cutoff_at"]))
    )
    return sub, approved


def firm(event, sub, approved, now):
    exact(event, {"sequence", "buyer_id", "position_id", "fix"})
    require(
        event["buyer_id"] == approved["buyer_id"]
        and event["position_id"] == approved["position_id"]
    )
    tags = event["fix"]
    exact(tags, QUOTE_TAGS)
    require(all(tags[tag] == value for tag, value in FIXED.items()))
    require(all(tags[tag] == approved[field] for tag, field in BINDINGS.items()))
    stream.identifier(tags["117"])
    amount(tags["132"])
    require(amount(tags["38"]) == amount(tags["134"]) == amount(sub["quantity_mt"]))
    at = instant(tags["60"], fix=True)
    sent = instant(tags["52"], fix=True)
    require(instant(approved["approved_at"]) <= at <= sent <= now)
    until = min(
        instant(tags["62"], fix=True),
        at + stream.AGE,
        instant(approved["expires_at"]),
        instant(sub["cutoff_at"]),
    )
    require(now < until)
    return {
        "status": "firm",
        "quote_id": tags["117"],
        "observed_at": stream.timestamp(at),
        "valid_until": stream.timestamp(until),
        "hedge_period": sub["hedge_period"],
        "quantity_mt": sub["quantity_mt"],
        "unit": "USD/MT",
        "side": "bid",
        "open_long": True,
        "prior_fixings": False,
        "entry_usd_per_mt": sub["entry_usd_per_mt"],
        "exit_bid_usd_per_mt": tags["132"],
        "broker_fees_included": approved["broker_fees_included"],
        "broker_fees_usd_per_mt": approved["broker_fees_usd_per_mt"],
    }


def convert(mapping, source, target, clock):
    stream.convert(mapping, source, target, clock, validate, firm)


def main(argv=None):
    return stream.main(argv, validate, firm, __doc__)


if __name__ == "__main__":
    raise SystemExit(main())
