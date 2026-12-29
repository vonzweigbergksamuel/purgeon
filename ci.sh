#!/usr/bin/env bash
# Run exactly what CI runs, locally: ci.sh [VAMPKILL]
# VAMPKILL is an already built program to test. Without it, the code is checked and built first.
set -euo pipefail
cd "$(dirname "$0")"
want=0.0.23
version=$(sed -n 's/^ *version: "\(.*\)"$/\1/p' package.blood)
tmp=$(mktemp -d)
trap '[ -f "$tmp/.vampkill-bench" ] && rm -rf "$tmp"' EXIT
touch "$tmp/.vampkill-bench"
vampkill=${1:-}
if [ -z "$vampkill" ]; then
  blood -V | grep -qF "$want" || { echo "needs Blood $want, found: $(blood -V)"; exit 1; }
  if grep -q 'deps' package.blood; then echo "vampkill must not have dependencies"; exit 1; fi
  blood check
  blood lint
  blood test
  vampkill="$tmp/vampkill"
  blood build vampkill.main -o "$vampkill"
  npm --prefix npm ci --ignore-scripts --no-audit --no-fund --silent
  npm --prefix npm run --silent check
fi
[ "$("$vampkill" --version)" = "vampkill $version" ] || { echo "VERSION in src/options.blood is not $version"; exit 1; }
# parity compares with npkill 1.0.0: npm install --global --ignore-scripts npkill@1.0.0
failed=
run() { # these suites side by side
  local suites=("$@") pids=() s i
  for s in "${suites[@]}"; do python3 "tests/$s.py" "$vampkill" >"$tmp/$s.log" 2>&1 & pids+=($!); done
  for i in "${!suites[@]}"; do
    wait "${pids[$i]}" || failed="$failed ${suites[$i]}"
    echo "== tests/${suites[$i]}.py"
    cat "$tmp/${suites[$i]}.log"
  done
}
run cli parity
# The change journal, on its own: on a disk that is very busy, a rescan does not rely on it.
[ "$(uname)" = Darwin ] && run incremental
[ -z "$failed" ] || { echo "failed:$failed"; exit 1; }
echo "all green"
