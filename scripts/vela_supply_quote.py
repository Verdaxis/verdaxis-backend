"""Translate a normalized, authorized supplier report into Vela supply NDJSON.

Bind one supplier, buying account, RFQ and quote to one subscription. Column
names are local to the approved report. See checks/delivery-sources.md for the
input contract. No credentials, network calls, pricing assumptions or orders.
"""

import re
from decimal import Decimal
from uuid import UUID

if __package__:
    from . import vela_quote_stream as stream
else:
    import vela_quote_stream as stream

require = stream.require
exact = stream.exact
amount = stream.amount
instant = stream.instant

TERMS = {"vessel", "port", "product", "delivery_window"}
IDENTITY = {"supplier_id", "account", "rfq_id", "quote_id"}
SUBSCRIPTION = TERMS | {"subscription_id", "sequence", "quantity_mt", "cutoff_at"}
APPROVAL = (
    TERMS
    | IDENTITY
    | {
        "subscription_id",
        "quantity_mt",
        "approved_at",
        "expires_at",
    }
)
RETRACTION = IDENTITY | {"status", "observed_at"}
FIRM = (
    RETRACTION
    | TERMS
    | {
        "valid_until",
        "provenance",
        "phase",
        "quantity_mt",
        "side",
        "unit",
        "slot_confirmed",
        "physical_ask_usd_per_mt",
        "delivery_included",
        "delivery_amount",
        "delivery_unit",
        "other_costs_included",
        "other_costs_usd_per_mt",
    }
)


def label(value):
    require(
        isinstance(value, str)
        and value == value.strip()
        and value.isprintable()
        and 0 < len(value) <= 120
    )


def validate(mapping):
    exact(mapping, {"subscription", "approval", "columns"})
    sub, approved = mapping["subscription"], mapping["approval"]
    exact(sub, SUBSCRIPTION)
    exact(approved, APPROVAL)
    sid = sub["subscription_id"]
    require(isinstance(sid, str) and str(UUID(sid)) == sid and UUID(sid).int != 0)
    require(sid == approved["subscription_id"])
    require(type(sub["sequence"]) is int and 0 <= sub["sequence"] < stream.MAX_SEQUENCE)
    for key in TERMS:
        label(sub[key])
        require(sub[key] == approved[key])
    for key in IDENTITY:
        stream.identifier(approved[key])
    require(amount(sub["quantity_mt"]) == amount(approved["quantity_mt"]))
    require(
        instant(approved["approved_at"])
        < min(instant(approved["expires_at"]), instant(sub["cutoff_at"]))
    )

    # Reserve canonical names even when aliased, so a column mapping cannot
    # silently swap a flat delivery charge with the per-tonne ask.
    columns = mapping["columns"]
    require(isinstance(columns, dict) and columns.keys() <= FIRM)
    names = {}
    for key in FIRM:
        column = columns.get(key, key)
        label(column)
        require(column == key or column not in FIRM)
        require(column not in names)
        names[column] = key
    return sub, {**approved, "names": names}


def delivery_per_tonne(row, quantity):
    raw = row["delivery_amount"]
    if row["delivery_unit"] == "USD/MT":
        amount(raw, allow_zero=True)
        return raw
    require(row["delivery_unit"] == "USD/STEM")
    require(isinstance(raw, str) and re.fullmatch(r"[0-9]{1,11}(?:\.[0-9]{1,6})?", raw))
    # Use integer ratios throughout. Decimal multiplication can round before
    # divmod if the embedding application sets a low decimal precision.
    dollars, dollar_scale = Decimal(raw).as_integer_ratio()
    tonnes, tonne_scale = quantity.as_integer_ratio()
    rate, remainder = divmod(dollars * tonne_scale * 1_000_000, dollar_scale * tonnes)
    require(remainder == 0)
    whole, fraction = divmod(rate, 1_000_000)
    return f"{whole}.{fraction:06d}".rstrip("0").rstrip(".")


def observation(event, sub, approved, now):
    exact(event, {"sequence", "row"})
    source = event["row"]
    names = approved["names"]
    require(isinstance(source, dict) and source.keys() <= names.keys())
    row = {names[key]: value for key, value in source.items()}
    require(all(row.get(key) == approved[key] for key in IDENTITY))
    observed = instant(row.get("observed_at"))
    require(observed <= now)
    if row.get("status") == "withdrawn":
        exact(row, RETRACTION)
        return {
            "status": "withdrawn",
            "quote_id": row["quote_id"],
            "observed_at": stream.timestamp(observed),
        }

    exact(row, FIRM)
    require(
        row["status"] == "firm"
        and row["phase"] == "pre_award"
        and row["provenance"] == "real"
        and row["slot_confirmed"] is True
    )
    require(row["side"] == "ask" and row["unit"] == "USD/MT")
    require(all(row[key] == sub[key] for key in TERMS))
    quantity = amount(row["quantity_mt"])
    require(quantity == amount(sub["quantity_mt"]))
    require(instant(approved["approved_at"]) <= observed)
    until = min(
        instant(row["valid_until"]),
        observed + stream.AGE,
        instant(approved["expires_at"]),
        instant(sub["cutoff_at"]),
    )
    require(now < until)
    amount(row["physical_ask_usd_per_mt"])
    delivery = delivery_per_tonne(row, quantity)
    other = row["other_costs_usd_per_mt"]
    for flag, cost in [
        (row["delivery_included"], delivery),
        (row["other_costs_included"], other),
    ]:
        value = amount(cost, allow_zero=True)
        require(type(flag) is bool and (not flag or value == 0))
    return {
        "status": "firm",
        "quote_id": row["quote_id"],
        "observed_at": stream.timestamp(observed),
        "valid_until": stream.timestamp(until),
        "quantity_mt": sub["quantity_mt"],
        "vessel": sub["vessel"],
        "port": sub["port"],
        "product": sub["product"],
        "delivery_window": sub["delivery_window"],
        "unit": "USD/MT",
        "side": "ask",
        "slot_confirmed": True,
        "physical_ask_usd_per_mt": row["physical_ask_usd_per_mt"],
        "delivery_included": row["delivery_included"],
        "delivery_usd_per_mt": delivery,
        "other_costs_included": row["other_costs_included"],
        "other_costs_usd_per_mt": other,
    }


def convert(mapping, source, target, clock):
    stream.convert(mapping, source, target, clock, validate, observation)


def main(argv=None):
    return stream.main(argv, validate, observation, __doc__)


if __name__ == "__main__":
    raise SystemExit(main())
