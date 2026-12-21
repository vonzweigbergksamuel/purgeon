#!/usr/bin/env bash
# Benchmark purgeon vs npkill vs rm -rf, one metric at a time:
#
#   cold scan      search + sizes, nothing cached
#   warm rescan    search + sizes again, after a scan of the same tree
#                  (size cache; on macOS also the change-journal index)
#   delete-all     until the command returns (purgeon: folders moved to its trash,
#                  space still being freed in the background)
#   space freed    until the disk space is actually released (purgeon: until the
#                  background reaper has emptied the trash; others: same as above)
#
# Everything happens in a fresh mktemp directory with a sentinel file. Nothing
# outside it is touched; every delete command is pointed at that directory only,
# and XDG_CACHE_HOME (size cache, index, trash) lives inside it too.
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
export XDG_CACHE_HOME="$BENCH/.cache"     # never read/write the real cache or trash
TRASH="$XDG_CACHE_HOME/purgeon/.purgeon-trash"
cleanup() { case "$BENCH" in */purgeon-bench.*) wait_freed; rm -rf "$BENCH" ;; esac; }
trap cleanup EXIT

TEMPLATE="$BENCH/template"; mkdir -p "$TEMPLATE"; touch "$TEMPLATE/.purgeon-bench"
python3 -I "$HERE/bench/gen_fixture.py" "$TEMPLATE" $P $K $F
NFILES=$(find "$TEMPLATE" -type f | wc -l | tr -d ' ')
NM=$(find "$TEMPLATE" -name node_modules -type d -prune | wc -l | tr -d ' ')
echo "fixture: $NM node_modules, $NFILES files ($(du -sh "$TEMPLATE" | cut -f1)) · $(uname -s) $(uname -m) · best of $RUNS"

R="$BENCH/run"
now() { python3 -c 'import time;print(time.time())'; }
trash_busy() { [ -d "$TRASH" ] && [ -n "$(ls -A "$TRASH" | grep -vx '.purgeon-trash' || true)" ]; }
wait_freed() { while trash_busy; do sleep 0.01; done; }
fresh() { wait_freed; rm -rf "$R" "$XDG_CACHE_HOME"; cp -R "$TEMPLATE" "$R"; sync; }
check_deleted() {   # all node_modules gone, every project file still there
  local left; left=$(find "$R" -name node_modules -type d -prune | wc -l | tr -d ' ')
  local src; src=$(find "$R" -name index.ts | wc -l | tr -d ' ')
  [ "$left" = 0 ] && [ "$src" = "$P" ] || { echo "  !! wrong result: $left node_modules left, $src/$P projects intact"; exit 1; }
}
# time_it LABEL PREP KIND CMD...
#   PREP: cold (fresh tree, empty cache) | warm (fresh tree, then one untimed purgeon scan)
#   KIND: find | delete (time until the command returns) | freed (until the trash is empty)
time_it() {
  local label=$1 prep=$2 kind=$3; shift 3; local total=0 best=999999
  for _ in $(seq "$RUNS"); do
    fresh
    [ "$prep" = warm ] && "$PURGEON" scan "$R" -t node_modules --json >/dev/null 2>&1
    local a b; a=$(now); "$@" >/dev/null 2>&1 || true
    [ "$kind" = freed ] && wait_freed
    b=$(now)
    [ "$kind" != find ] && check_deleted
    local t; t=$(python3 -c "print($b-$a)"); total=$(python3 -c "print($total+$t)")
    best=$(python3 -c "print(min($best,$t))")
  done
  printf "  %-44s best %7.3fs   avg %7.3fs\n" "$label" "$best" "$(python3 -c "print($total/$RUNS)")"
}

S=("$PURGEON" scan "$R" -t node_modules --json)
D=("$PURGEON" delete-all "$R" -t node_modules -y --json)
echo "== cold scan (search + sizes, nothing cached)"
time_it "purgeon scan"                                 cold find "${S[@]}"
[ -n "$NPKILL" ] && time_it "npkill --json"            cold find "$NPKILL" -d "$R" -t node_modules --json
echo "== warm rescan (after one scan of the same tree)"
fresh; "${S[@]}" >/dev/null 2>&1
KIND=$("${S[@]}" 2>/dev/null | python3 -c 'import json,sys;print(json.load(sys.stdin).get("index","?"))')
time_it "purgeon scan (index: $KIND)"                  warm find "${S[@]}"
time_it "purgeon scan --no-index (size cache only)"    warm find "${S[@]}" --no-index
[ -n "$NPKILL" ] && time_it "npkill --json (keeps no state)" warm find "$NPKILL" -d "$R" -t node_modules --json
echo "== delete-all: until the command returns"
time_it "purgeon delete-all (background free)"         cold delete "${D[@]}"
time_it "purgeon delete-all, after a scan"             warm delete "${D[@]}"
time_it "purgeon delete-all --wait"                    cold delete "${D[@]}" --wait
[ -n "$NPKILL" ] && time_it "npkill --delete-all"      cold delete "$NPKILL" -d "$R" -t node_modules --delete-all -y --json
time_it "rm -rf (no search)"                           cold delete sh -c "rm -rf '$R'/team*/project*/node_modules"
echo "== delete-all: until the disk space is actually free"
time_it "purgeon delete-all (until trash is empty)"    cold freed "${D[@]}"
time_it "purgeon delete-all --wait"                    cold freed "${D[@]}" --wait
[ -n "$NPKILL" ] && time_it "npkill --delete-all"      cold freed "$NPKILL" -d "$R" -t node_modules --delete-all -y --json
time_it "rm -rf (no search)"                           cold freed sh -c "rm -rf '$R'/team*/project*/node_modules"
