"""Release identity stays separate from approved migration transitions."""
from __future__ import annotations

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FINAL_ALEMBIC = "ob_20261031_offboarding"
SQLX_REVISIONS = ["sqlx_10"]


def string_constant(path: str, name: str) -> list[str]:
    source = (ROOT / path).read_text()
    match = re.search(rf"pub const {name}:.*?=\s*&\[(.*?)\];", source, re.DOTALL)
    assert match is not None, name
    return re.findall(r'"([a-z0-9_]+)"', match[1])


def test_startup_lists_are_exact_and_do_not_admit_old_bundle_pins():
    assert json.loads((ROOT / "deploy/rust/allowed-revisions.json").read_text()) == SQLX_REVISIONS
    assert string_constant("rs/read/src/runtime/artifact.rs", "ALLOWED_REVISIONS") == SQLX_REVISIONS
    assert string_constant("rs/read/src/runtime/config.rs", "PRODUCTION_REVISIONS") == SQLX_REVISIONS


def test_policy_rows_move_hosts_to_the_head_sqlx_revision():
    baseline = json.loads((ROOT / "deploy/rust/sqlx-baseline.json").read_text())
    assert baseline["alembic_head"] == FINAL_ALEMBIC
    rows = {
        tuple(line.split("\t"))
        for line in (ROOT / "deploy/migration-checkpoints.tsv").read_text().splitlines()
        if line and not line.startswith("#")
    }
    # Keep the historical rows and add the current release transitions.
    assert ("sqlx_1", "sqlx_2") in rows
    assert ("sqlx_2", "sqlx_2") in rows
    assert ("sqlx_2", "sqlx_3") in rows
    assert ("sqlx_3", "sqlx_3") in rows
    assert ("sqlx_3", "sqlx_4") in rows
    assert ("sqlx_4", "sqlx_4") in rows
    assert ("sqlx_2", "sqlx_4") not in rows
    assert ("sqlx_4", "sqlx_5") in rows
    assert ("sqlx_5", "sqlx_5") in rows
    assert ("sqlx_3", "sqlx_5") in rows
    assert ("sqlx_2", "sqlx_5") not in rows
    assert {source for source, target in rows if target == "sqlx_6"} == {"sqlx_5", "sqlx_6"}
    assert {source for source, target in rows if target == "sqlx_7"} == {"sqlx_5", "sqlx_6", "sqlx_7"}
    assert {source for source, target in rows if target == "sqlx_8"} == {"sqlx_5", "sqlx_6", "sqlx_7", "sqlx_8"}
    assert {source for source, target in rows if target == "sqlx_9"} == {"sqlx_5", "sqlx_6", "sqlx_7", "sqlx_8", "sqlx_9"}
    assert {source for source, target in rows if target == "sqlx_10"} == {"sqlx_5", "sqlx_6", "sqlx_7", "sqlx_8", "sqlx_9", "sqlx_10"}
    assert (FINAL_ALEMBIC, "sqlx_1") not in rows
    assert ("sqlx_1", "sqlx_1") not in rows
    assert all("head" not in pair and "latest" not in pair for pair in rows)
    assert sorted((path.name for path in (ROOT / "rs/read/migrations").glob("*.sql")), key=lambda name: int(name.split("_", 1)[0])) == [
        "1_baseline.sql",
        "2_drop_alembic_version.sql",
        "3_agent_foundation.sql",
        "4_agent_ladders.sql",
        "5_desk_v2.sql",
        "6_desk_watches.sql",
        "7_desk_spread_monitors.sql",
        "8_desk_port_savings.sql",
        "9_desk_physical_offers.sql",
        "10_desk_coverage.sql",
    ]


def test_native_runtime_projection_uses_the_production_identity_list():
    source = (ROOT / "rs/read/src/cli/ops/runtime_env.rs").read_text()
    assert "use crate::runtime::config::PRODUCTION_REVISIONS;" in source
    assert "!PRODUCTION_REVISIONS.contains(&migration_revision)" in source


def test_schema_capabilities_do_not_depend_on_startup_admissions():
    for path, function in (
        ("rs/read/src/streams/runtime.rs", "schema_has_streams"),
        ("rs/read/src/order_write/producer/mod.rs", "schema_has_producer"),
    ):
        source = (ROOT / path).read_text()
        body = source.split(f"pub fn {function}(", 1)[1].split("\n}", 1)[0]
        assert "ALLOWED_REVISIONS" not in body
        assert '"sqlx_1"' in body
