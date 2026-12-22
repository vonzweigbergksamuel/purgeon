#!/usr/bin/env bash
# Install the packages made by build.mjs from local files and check that purgeon runs:
#   npm/smoke.sh PACKAGES_DIR
set -euo pipefail
pkgs=$(cd "$1" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
platform=$(node -p '`${process.platform}-${process.arch}`')
version=$(node -p 'require(process.argv[1]).version' "$pkgs/purgeon/package.json")
for p in "$platform" purgeon; do
  (cd "$pkgs/$p" && npm pack --silent --pack-destination "$tmp" >/dev/null)
done
mkdir "$tmp/app" "$tmp/home"
cd "$tmp/app"
npm init -y >/dev/null
# The other platforms are not on npm yet, and optional, so npm skips them.
npm install --silent --no-audit --no-fund --ignore-scripts ../*.tgz
export HOME="$tmp/home" XDG_CACHE_HOME="$tmp/home/cache"
bin=node_modules/.bin/purgeon
[ "$("$bin" --version)" = "purgeon $version" ]
mkdir -p "$tmp/work/a/node_modules/x" && echo '{}' >"$tmp/work/a/package.json" && echo x >"$tmp/work/a/node_modules/x/f"
"$bin" scan "$tmp/work" --json | grep -q '"count":1,'
"$bin" delete "$tmp/work/a/node_modules" --json | grep -q '"failed":\[\]'
[ ! -e "$tmp/work/a/node_modules" ] && [ -f "$tmp/work/a/package.json" ]
code=0; "$bin" --no-such-option 2>/dev/null || code=$?
[ "$code" = 2 ] # exit codes come through
echo "npm packages work on $platform"
