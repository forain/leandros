#!/usr/bin/env bash
. "$(cd "$(dirname "$0")/../.." && pwd)/scripts/lib/netretry.sh"
# Fetch the Alpine appstream snapshot cosmic-store reads (names, summaries,
# icons for the apk packages of the image's Alpine branch).
#
# Same files alpine-appstream-downloader fetches in a stock Alpine:
#   https://appstream.alpinelinux.org/data/<branch>/<repo>/Components-<arch>.xml.gz
#   https://appstream.alpinelinux.org/data/<branch>/<repo>/icons-64x64.tar.gz
# for repo in main community, both arches, into
#   ports/appstream-alpine/out/<arch>/{Components-<repo>.xml.gz,icons-<repo>.tar.gz,branch}
# scripts/mkfs-f2fs-populated.py stages them as /var/lib/swcatalog/xml/
# alpinelinux-<branch>-<repo>.xml.gz and icons/alpinelinux-<branch>-<repo>/64x64/.
#
# The branch is the release the image's lock pins (ports/alpine/<arch>.lock,
# "# release vX.Y" = latest-stable at the last `alpine-lock.py refresh`).
# The downloads are kept once per machine (APPSTREAM_CACHE, default
# ~/.cache/leandros/appstream) and every tree copies them from there, so that two
# builds of one commit have the same catalogue: upstream changes it under the same
# name. A file is downloaded again when it is 7 days old; offline, an existing file
# is kept with a warning. Missing files with no network are an error.
#
# Usage: build.sh [aarch64|x86_64|both]   (default: both)
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
BASE="${APPSTREAM_MIRROR:-https://appstream.alpinelinux.org/data}"

case "${1:-both}" in
  aarch64) ARCHES=(aarch64) ;;
  x86_64)  ARCHES=(x86_64) ;;
  both|"") ARCHES=(aarch64 x86_64) ;;
  *) echo "usage: $0 [aarch64|x86_64|both]" >&2; exit 2 ;;
esac

CACHE="${APPSTREAM_CACHE:-${XDG_CACHE_HOME:-${HOME:-/nonexistent}/.cache}/leandros/appstream}"
fresh() { [[ -z "$(find "$1" -mtime +7 2>/dev/null)" ]]; }
# Whole or not at all, with the time of the download.
put() { cp -p "$1" "$2.tmp.$$" && mv "$2.tmp.$$" "$2" || rm -f "$2.tmp.$$"; }

branch_of() {
  local lock="$ROOT/ports/alpine/$1.lock" b=""
  [[ -f "$lock" ]] && b="$(sed -n 's/^# release \(v[0-9.]*\|edge\).*/\1/p' "$lock" | head -1)"
  if [[ -z "$b" ]]; then
    b="$(net_curl -fsSL --max-time 30 "https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/$1/latest-releases.yaml" \
         | sed -n 's/^ *branch: *\(v[0-9.]*\).*/\1/p' | head -1 || true)"
  fi
  echo "$b"
}

rc=0
for arch in "${ARCHES[@]}"; do
  branch="$(branch_of "$arch")"
  if [[ -z "$branch" ]]; then echo "appstream-alpine: cannot determine the Alpine branch for $arch" >&2; rc=1; continue; fi
  out="$HERE/out/$arch"
  mkdir -p "$out"
  for repo in main community; do
    for pair in "Components-$arch.xml.gz:Components-$repo.xml.gz" "icons-64x64.tar.gz:icons-$repo.tar.gz"; do
      remote="${pair%%:*}"; local_name="${pair##*:}"
      dest="$out/$local_name"
      held=0   # dest is this branch's
      [[ -s "$dest" && -f "$out/branch" && "$(cat "$out/branch")" == "$branch" ]] && held=1
      cached="$CACHE/$branch/$arch/$local_name"
      mkdir -p "${cached%/*}" 2>/dev/null && [[ -w "${cached%/*}" ]] || cached="$dest"
      # A tree that has a fresh file fills an empty cache with it: no download.
      if [[ $held == 1 && ! -s "$cached" ]] && fresh "$dest"; then put "$dest" "$cached"; fi
      if ! { [[ -s "$cached" ]] && fresh "$cached" && [[ "$cached" != "$dest" || $held == 1 ]]; }; then
        if net_curl -fsSL --retry 2 --max-time 300 -o "$cached.tmp.$$" "$BASE/$branch/$repo/$remote"; then
          mv "$cached.tmp.$$" "$cached"
          echo "appstream-alpine: $arch $branch/$repo/$remote ($(du -h "$cached" | cut -f1))"
        else
          rm -f "$cached.tmp.$$"
          if [[ -s "$cached" || $held == 1 ]]; then
            echo "appstream-alpine: WARNING cannot refresh $arch $repo/$remote; keeping the existing file" >&2
          else
            echo "appstream-alpine: cannot fetch $BASE/$branch/$repo/$remote" >&2; rc=1
          fi
        fi
      fi
      if [[ -s "$cached" && "$cached" != "$dest" ]] && ! cmp -s "$cached" "$dest"; then put "$cached" "$dest"; fi
    done
  done
  [[ $rc -eq 0 ]] && echo "$branch" > "$out/branch"
done
exit $rc
