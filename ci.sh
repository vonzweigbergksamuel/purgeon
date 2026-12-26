#!/usr/bin/env bash
# Run exactly what CI runs, locally: ci.sh [VARNEY]
# VARNEY is an already built program to test. Without it, the code is checked and built first.
set -euo pipefail
cd "$(dirname "$0")"
want=0.0.23
version=$(sed -n 's/^ *version: "\(.*\)"$/\1/p' package.blood)
tmp=$(mktemp -d)
trap '[ -f "$tmp/.purgeon-bench" ] && rm -rf "$tmp"' EXIT
touch "$tmp/.purgeon-bench"
varney=${1:-}
if [ -z "$varney" ]; then
  blood -V | grep -qF "$want" || { echo "needs Blood $want, found: $(blood -V)"; exit 1; }
  if grep -q 'deps' package.blood; then echo "varney must not have dependencies"; exit 1; fi
  blood check
  blood lint
  blood test
  varney="$tmp/varney"
  blood build varney.main -o "$varney"
  npm --prefix npm ci --ignore-scripts --no-audit --no-fund --silent
  npm --prefix npm run --silent check
fi
[ "$("$varney" --version)" = "varney $version" ] || { echo "VERSION in src/options.blood is not $version"; exit 1; }
# Against npkill 1.0.0: npm install --global --ignore-scripts npkill@1.0.0
python3 tests/parity.py "$varney"
echo "all green"
