#!/usr/bin/env bash
# Publish the npm packages of a GitHub release:
#   npm/publish.sh v0.1.0
# Packages that are already on npm in this version are skipped, so it can be run again.
set -euo pipefail
cd "$(dirname "$0")/.."
tag=${1:?usage: npm/publish.sh TAG}
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)
[ "$tag" = "v$version" ] || { echo "this checkout is v$version, not $tag"; exit 1; }
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
gh release download "$tag" --repo vonzweigbergksamuel/purgeon --dir "$tmp/dist"
(cd "$tmp/dist" && shasum -a 256 -c SHA256SUMS)
node npm/build.mjs "$tmp/dist" "$tmp/npm"
npm/smoke.sh "$tmp/npm"
# `purgeon` last: it needs the others.
for p in darwin-arm64 darwin-x64 linux-arm64 linux-x64 purgeon; do
  name=$(node -p 'require(process.argv[1]).name' "$tmp/npm/$p/package.json")
  if [ -n "$(npm view "$name@$version" version 2>/dev/null)" ]; then
    echo "$name@$version is already published"
  else
    (cd "$tmp/npm/$p" && npm publish --access public)
  fi
done
