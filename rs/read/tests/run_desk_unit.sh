#!/usr/bin/env bash
# Desk unit checks: pure desk logic, the desk settings, the desk model
# client against a loopback stub and the 50 offline evaluation scenarios.
# No database or provider credential is used.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../../.." && pwd)
log=$(mktemp)
trap 'rm -f "$log"' EXIT

# Fail unless the last run passed exactly the expected number of cases.
check_count() {
  local expected=$1
  local label=$2
  if ! grep -Eq "^test result: ok\. ${expected} passed; 0 failed; 0 ignored;" "$log"; then
    printf 'desk %s: expected exactly %s passing cases\n' "$label" "$expected" >&2
    exit 1
  fi
}

cargo test --manifest-path "$repo/rs/Cargo.toml" --locked -p verdaxis-read \
  --lib desk:: -- --test-threads=1 2>&1 | tee "$log"
check_count 192 'module tests'
cargo test --manifest-path "$repo/rs/Cargo.toml" --locked -p verdaxis-read \
  --lib runtime::desk_config:: -- --test-threads=1 2>&1 | tee "$log"
check_count 3 'settings tests'
cargo test --manifest-path "$repo/rs/Cargo.toml" --locked -p verdaxis-read \
  --test group_runtime desk_llm:: -- --test-threads=1 2>&1 | tee "$log"
check_count 6 'model client tests'
cargo test --manifest-path "$repo/rs/Cargo.toml" --locked -p verdaxis-read \
  --test group_runtime desk_eval_suite:: -- --test-threads=1 2>&1 | tee "$log"
check_count 50 'evaluation scenarios'
printf 'desk unit: all expected cases passed\n'
