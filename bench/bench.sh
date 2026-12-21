#!/usr/bin/env bash
# Benchmark search and deletion: purgeon vs npkill vs rm -rf.
# Everything happens in a fresh mktemp directory with a sentinel file. Nothing
# outside it is touched; every delete command is pointed at that directory only.
#
# usage: bench/bench.sh [small|large] [runs]
set -euo pipefail
SCALE=${1:-small}; RUNS=${2:-3}
case $SCALE in
  small) P=40;  K=25; F=15 ;;   # ~15k files
  large) P=120; K=60; F=25 ;;   # ~180k files
  *) echo "scale: small|large"; exit 2 ;;
esac
HERE=$(cd "$(dirname "$0")/.." && pwd)
PURGEON=${PURGEON:-$HERE/target/release/purgeon}
NPKILL=${NPKILL:-$(command -v npkill || true)}
[ -x "$PURGEON" ] || (cd "$HERE" && cargo build --release -q)

BENCH=$(mktemp -d "${TMPDIR:-/tmp}/purgeon-bench.XXXXXX")
touch "$BENCH/.purgeon-bench"
export XDG_CACHE_HOME="$BENCH/.cache"     # never read/write the real size cache
cleanup() { case "$BENCH" in */purgeon-bench.*) rm -rf "$BENCH" ;; esac; }
trap cleanup EXIT

TEMPLATE="$BENCH/template"; mkdir -p "$TEMPLATE"; touch "$TEMPLATE/.purgeon-bench"
python3 -I "$HERE/bench/gen_fixture.py" "$TEMPLATE" $P $K $F
NFILES=$(find "$TEMPLATE" -type f | wc -l | tr -d ' ')
NM=$(find "$TEMPLATE" -name node_modules -type d -prune | wc -l | tr -d ' ')
echo "fixture: $NM node_modules, $NFILES files ($(du -sh "$TEMPLATE" | cut -f1))"

fresh() { rm -rf "$BENCH/run"; cp -R "$TEMPLATE" "$BENCH/run"; sync; }
now() { python3 -c 'import time;print(time.time())'; }
check_deleted() {   # all node_modules gone, every project file still there
  local left; left=$(find "$BENCH/run" -name node_modules -type d -prune | wc -l | tr -d ' ')
  local src; src=$(find "$BENCH/run" -name index.ts | wc -l | tr -d ' ')
  [ "$left" = 0 ] && [ "$src" = "$P" ] || { echo "  !! wrong result: $left node_modules left, $src/$P projects intact"; exit 1; }
}
time_it() {  # label, kind(find|delete), command...
  local label=$1 kind=$2; shift 2; local total=0 best=999999
  for _ in $(seq "$RUNS"); do
    fresh; rm -rf "$XDG_CACHE_HOME"
    local a b; a=$(now); "$@" >/dev/null 2>&1 || true; b=$(now)
    [ "$kind" = delete ] && check_deleted
    local t; t=$(python3 -c "print($b-$a)"); total=$(python3 -c "print($total+$t)")
    best=$(python3 -c "print(min($best,$t))")
  done
  printf "  %-34s best %6.3fs   avg %6.3fs\n" "$label" "$best" "$(python3 -c "print($total/$RUNS)")"
}

R="$BENCH/run"
echo "== find + sizes"
time_it "purgeon scan"                       find   "$PURGEON" scan "$R" -t node_modules --json
[ -n "$NPKILL" ] && time_it "npkill --json"  find   "$NPKILL" -d "$R" -t node_modules --json
echo "== delete everything found"
time_it "purgeon delete-all"                 delete "$PURGEON" delete-all "$R" -t node_modules -y --json
[ -n "$NPKILL" ] && time_it "npkill --delete-all" delete "$NPKILL" -d "$R" -t node_modules --delete-all -y --json
time_it "rm -rf (baseline, no search)"     delete sh -c "rm -rf '$R'/team*/project*/node_modules"
