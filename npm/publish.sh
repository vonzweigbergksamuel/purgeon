#!/usr/bin/env bash
# Publish the npm packages of a GitHub release, exactly the files that are in it:
#   npm/publish.sh v0.1.0
# It can be run again: a package that is already on npm is skipped if it is the same file,
# and stops the script if it is not.
set -euo pipefail
tag=${1:?usage: npm/publish.sh TAG}
version=${tag#v}
# A prerelease (v0.2.0-rc.1) is only installed by those who ask for vampkill@next.
case $version in *-*) channel=next ;; *) channel=latest ;; esac
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
gh release download "$tag" --repo vonzweigbergksamuel/vampkill --dir "$tmp"
cd "$tmp"
shasum -a 256 -c SHA256SUMS

# field FILE EXPRESSION: something from the package.json (`p`) in a package file
field() {
  [ -f "$1" ] || { echo "the release has no $1" >&2; return 1; }
  tar -xzOf "$1" package/package.json | node -p "const p = JSON.parse(fs.readFileSync(0)); $2"
}
main="vampkill-$version.tgz"
# The packages `vampkill` needs come from its own list, and go first.
needs=$(field "$main" 'Object.keys(p.optionalDependencies).map((n) => n.slice(1).replace("/", "-")).join(" ")')
files=()
for n in $needs; do files+=("$n-$version.tgz"); done
files+=("$main")
for f in "${files[@]}"; do
  [ "$(field "$f" p.version)" = "$version" ] || { echo "$f is not version $version"; exit 1; }
done
"$here/smoke.sh" "$tmp"
for f in "${files[@]}"; do
  name=$(field "$f" p.name)
  ours="sha512-$(openssl dgst -sha512 -binary "$f" | openssl base64 -A)"
  published=$(npm view "$name@$version" dist.integrity 2>/dev/null || true)
  if [ -z "$published" ]; then
    npm publish "./$f" --tag "$channel"
  elif [ "$published" = "$ours" ]; then
    echo "$name@$version is already published"
  else
    echo "$name@$version on npm is not the file in the release"; exit 1
  fi
done
