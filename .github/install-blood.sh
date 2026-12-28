#!/usr/bin/env bash
# Installs the pinned Blood compiler on a CI machine, checked against the checksums here.
# `want` in ci.sh is the same version.
set -euo pipefail
version=0.0.23
case "$(uname -s) $(uname -m)" in
  "Darwin arm64")  name=macos-arm64  sum=f211878a859e2c230a952092a10b07979783afc18d68ab321f4ea927c3e34355 ;;
  "Linux aarch64") name=linux-arm64  sum=d91624e00ac7560d213b17b6e0e44bd147710971a15a4fbd6985bf6efb506d7e ;;
  "Linux x86_64")  name=linux-x86_64 sum=22bc7b4896607dfc0d69dab91db54416b94367b81646e77d12054f682866ec9a ;;
  *) echo "Blood $version has no compiler for $(uname -sm)"; exit 1 ;;
esac
archive="blood-$version-$name.tar.gz"
cd "$RUNNER_TEMP"
curl -fsSLO --retry 3 "https://github.com/anomalyco/blood/releases/download/v$version/$archive"
echo "$sum  $archive" | shasum -a 256 -c
mkdir blood
tar -xzf "$archive" -C blood
echo "$RUNNER_TEMP/blood" >> "$GITHUB_PATH"
