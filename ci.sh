#!/usr/bin/env bash
# Run exactly what CI runs, locally. Needs macOS 15 on Apple silicon, and the Blood version below.
set -euo pipefail
cd "$(dirname "$0")"
want=0.0.23
blood -V | grep -qF "$want" || { echo "needs Blood $want, found: $(blood -V)"; exit 1; }
blood check
blood lint
blood test
# The built program, on a fixture made here: 6 projects, each with one outer node_modules.
tmp=$(mktemp -d)
trap '[ -f "$tmp/.purgeon-bench" ] && rm -rf "$tmp"' EXIT
touch "$tmp/.purgeon-bench"
python3 bench/gen_fixture.py "$tmp" 6 8 5
blood build varney.main -o "$tmp/varney"
"$tmp/varney" scan "$tmp" -t node_modules | python3 -c 'import json,sys; n = len(json.load(sys.stdin)["results"]); sys.exit(n != 6 and f"expected 6 folders, found {n}")'
echo "all green"
