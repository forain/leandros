#!/usr/bin/env bash
# Two trees of one machine get the same app catalogue, also when upstream changed it between their builds
# (ports/appstream-alpine/build.sh). Host only: the "mirror" is a folder.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
fail() { echo "FAIL appstream_cache: $*"; exit 1; }
tree() {
  mkdir -p "$T/$1/scripts/lib" "$T/$1/ports/appstream-alpine" "$T/$1/ports/alpine"
  cp "$ROOT/scripts/lib/netretry.sh" "$T/$1/scripts/lib/"
  cp "$ROOT/ports/appstream-alpine/build.sh" "$T/$1/ports/appstream-alpine/"
  echo "# release v9.9" >"$T/$1/ports/alpine/x86_64.lock"
}
mirror() {
  for repo in main community; do
    mkdir -p "$T/mirror/v9.9/$repo"
    echo "$1 $repo components" >"$T/mirror/v9.9/$repo/Components-x86_64.xml.gz"
    echo "$1 $repo icons" >"$T/mirror/v9.9/$repo/icons-64x64.tar.gz"
  done
}
build() { APPSTREAM_CACHE="$T/cache" APPSTREAM_MIRROR="file://$T/mirror" "$T/$1/ports/appstream-alpine/build.sh" x86_64 >"$T/$1.log" 2>&1 || { cat "$T/$1.log"; fail "build of tree $1"; }; }
has() { [[ "$(cat "$T/$1/ports/appstream-alpine/out/x86_64/Components-main.xml.gz")" == "$2 main components" ]] || fail "tree $1 has not the catalogue $2 ($3)"; }

tree a; tree b
mirror one; build a; has a one "first download"
mirror two; build b; has b one "another tree, upstream changed meanwhile"
# A week later the file is downloaded again, and every tree gets the new one.
find "$T/cache" -type f -exec touch -t 202001010000 {} +
build a; has a two "a week later"
build b; has b two "a week later, the other tree"
# No mirror and no cache: what the tree has stays.
rm -rf "$T/mirror" "$T/cache"
build a; has a two "offline"
tree d; build d; has d two "offline, a new tree: the cache that the tree with the file has filled again"
# A new tree without mirror and cache fails.
rm -rf "$T/cache"
tree c
if APPSTREAM_CACHE="$T/cache" APPSTREAM_MIRROR="file://$T/mirror" "$T/c/ports/appstream-alpine/build.sh" x86_64 >"$T/c.log" 2>&1; then fail "a build without any catalogue passed"; fi
echo "PASS appstream_cache"
