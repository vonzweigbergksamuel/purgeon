#!/usr/bin/env bash
# Run exactly what CI runs, locally.
set -euo pipefail
cd "$(dirname "$0")"
export RUSTFLAGS="-D warnings" PURGEON_REQUIRE_PARITY="${PURGEON_REQUIRE_PARITY:-1}"
n=$(cargo metadata --locked --format-version 1 | python3 -c 'import json,sys; print(len(json.load(sys.stdin)["packages"]))')
[ "$n" = 1 ] || { echo "purgeon must not have dependencies"; exit 1; }
cargo fmt --check
cargo clippy --locked --all-targets
cargo test --locked
echo "all green"
