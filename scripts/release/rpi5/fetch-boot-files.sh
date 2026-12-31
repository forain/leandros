#!/usr/bin/env bash
# Fetch the files of the Raspberry Pi 5 boot partition that this tree does not build
# (device tree, overlays, their licence text) and check each against its pin.
#
# Usage: fetch-boot-files.sh <dest dir> [lock file]
#
# The pins are in boot-files.lock: sha256, path on the boot partition, URL at a fixed commit.
# A file whose sha256 differs is deleted and the script stops. Prints `<sha256>  <path>` per file.
# Cache: $LEANDROS_RPI5_BOOT_CACHE, default ~/.cache/leandros/rpi5-boot (files are named by their hash).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEST="${1:?usage: fetch-boot-files.sh <dest dir> [lock file]}"
LOCK="${2:-$HERE/boot-files.lock}"
CACHE="${LEANDROS_RPI5_BOOT_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/leandros/rpi5-boot}"

sha() { if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

mkdir -p "$DEST" "$CACHE"
n=0
while read -r sum path url rest; do
    [[ -z "$sum" || "$sum" == \#* ]] && continue
    [[ "$sum" =~ ^[0-9a-f]{64}$ && -n "$path" && "$url" == https://* && -z "$rest" ]] \
        || { echo "fetch-boot-files: bad line in $LOCK: $sum $path $url $rest" >&2; exit 1; }
    case "$path" in /*|*..*) echo "fetch-boot-files: bad path $path" >&2; exit 1 ;; esac
    f="$CACHE/$sum"
    if [[ ! -f "$f" ]]; then
        curl -fsSL --retry 3 -o "$f.part.$$" "$url" || { rm -f "$f.part.$$"; echo "fetch-boot-files: cannot download $url" >&2; exit 1; }
        mv "$f.part.$$" "$f"
    fi
    got="$(sha "$f")"
    if [[ "$got" != "$sum" ]]; then
        rm -f "$f"
        echo "fetch-boot-files: sha256 of $path is $got, the pin is $sum ($url)" >&2
        exit 1
    fi
    mkdir -p "$DEST/$(dirname "$path")"
    cp "$f" "$DEST/$path"
    echo "$sum  $path"
    n=$((n + 1))
done < "$LOCK"
[[ $n -gt 0 ]] || { echo "fetch-boot-files: $LOCK names no file" >&2; exit 1; }
