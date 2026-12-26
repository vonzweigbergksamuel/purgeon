#!/usr/bin/env bash
# Install the packages made by build.ts from local files and check that varney runs:
#   npm/smoke.sh PACKAGES_DIR
set -euo pipefail
pkgs=$(cd "$1" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
platform=$(node -p '`${process.platform}-${process.arch}`')
mkdir "$tmp/app" "$tmp/home"
cd "$tmp/app"
npm init -y >/dev/null
# The packages for other platforms are optional, so npm skips them.
npm install --silent --no-audit --no-fund --ignore-scripts \
  "$pkgs"/vonzweigbergksamuel-varney-"$platform"-*.tgz "$pkgs"/varney-[0-9]*.tgz
version=$(node -p 'require("./node_modules/varney/package.json").version')
# The real node, not a version manager's shim: those look for their files in HOME.
PATH="$(dirname "$(node -p process.execPath)"):$PATH"
export HOME="$tmp/home" XDG_CACHE_HOME="$tmp/home/cache"
bin=node_modules/.bin/varney
[ "$("$bin" --version)" = "varney $version" ]
mkdir -p "$tmp/work/a/node_modules/x"
echo '{}' >"$tmp/work/a/package.json"
echo x >"$tmp/work/a/node_modules/x/f"
"$bin" scan "$tmp/work" --json | grep -q '"count":1,'
if [ -z "${WITHOUT_DELETE:-}" ]; then # deleting is not ported yet
  "$bin" delete "$tmp/work/a/node_modules" --json | grep -q '"failed":\[\]'
  [ ! -e "$tmp/work/a/node_modules" ]
fi
[ -f "$tmp/work/a/package.json" ]
code=0; "$bin" --no-such-option 2>/dev/null || code=$?
[ "$code" = 2 ] # exit codes come through
echo "npm packages work on $platform"
