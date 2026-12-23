#!/bin/bash
. "$(cd "$(dirname "$0")/../.." && pwd)/scripts/lib/netretry.sh"
# Fetch the pinned OpenRM source tree and its matching GSP firmware into the
# shared cache ($OPENRM_CACHE, default ~/.cache/leandros/openrm -- outside the
# repo, so worktrees share one copy and nothing NVIDIA ships is committed).
# Every download is verified against the sha256 pinned in version.sh.
#
#   $OPENRM_CACHE/open-gpu-kernel-modules-<tag>/   source (MIT/GPLv2 dual)
#   $OPENRM_CACHE/firmware/<tag>/gsp_ga10x.bin     GSP-RM for Ampere/Ada (RTX 3070)
#   $OPENRM_CACHE/firmware/<tag>/gsp_tu10x.bin     GSP-RM for Turing / GA100
#
# The firmware is NVIDIA-proprietary (redistributable under the driver's
# license, as linux-firmware and nvidia-haiku do); it is extracted from the
# official .run installer (a makeself archive whose payload is a zstd tar).
# The 358 MiB .run is deleted afterwards unless KEEP_RUN=1.
#
# fetch.sh firmware    only the firmware: every x86_64 image has it, also one whose kernel is built without OpenRM.
# Files that are there with the right hash are kept and nothing is downloaded; parallel builds may run it at once.
#
# Needs: curl, shasum (or sha256sum), tar, zstd.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=ports/openrm/version.sh
source "$HERE/version.sh"
WHAT="${1:-all}"
case "$WHAT" in all|firmware) ;; *) echo "usage: $0 [firmware]" >&2; exit 2 ;; esac
mkdir -p "$OPENRM_CACHE"
TMP="$(mktemp -d "$OPENRM_CACHE/.fetch.XXXXXX")"      # this run's own files: another build fetches beside us
trap 'rm -rf "$TMP"' EXIT

sha256() {
    if command -v sha256sum >/dev/null; then sha256sum "$1" | awk '{print $1}'
    else shasum -a 256 "$1" | awk '{print $1}'; fi
}

verify() { # file expected
    local got; got="$(sha256 "$1")"
    if [[ "$got" != "$2" ]]; then
        echo "fetch.sh: sha256 mismatch for $1" >&2
        echo "  expected $2" >&2
        echo "  got      $got" >&2
        exit 1
    fi
}

missing() { # url reason
    echo "fetch.sh: $1 is needed and not in the cache $OPENRM_CACHE ($2)." >&2
    if [[ "$WHAT" == firmware ]]; then
        echo "  Every x86_64 image carries NVIDIA's GSP firmware. Either run ports/openrm/fetch.sh firmware once with a network" >&2
        echo "  (358 MB), or copy firmware/$OPENRM_TAG/ into that cache from a machine that has it, or build an image without it:" >&2
        echo "  LEANDROS_OPTIONAL_PORTS=openrm-firmware (NVIDIA cards then have no driver)." >&2
    fi
    exit 1
}

fetch() { # url dest sha
    if [[ -f "$2" ]] && [[ "$(sha256 "$2")" == "$3" ]]; then return; fi
    [[ "${LEANDROS_OFFLINE:-0}" != 1 ]] || missing "$1" "LEANDROS_OFFLINE=1"
    echo "=== [openrm] downloading $1"
    net_curl -fL --retry 3 --connect-timeout 20 -o "$TMP/part" "$1" || missing "$1" "the download failed"
    verify "$TMP/part" "$3"
    mv -f "$TMP/part" "$2"
}

# ---- source -----------------------------------------------------------------
if [[ "$WHAT" == all && ! -d "$OPENRM_SRC/src/nvidia" ]]; then
    TARBALL="$OPENRM_CACHE/open-gpu-kernel-modules-$OPENRM_TAG.tar.gz"
    fetch "$OPENRM_TARBALL_URL" "$TARBALL" "$OPENRM_TARBALL_SHA256"
    tar -xzf "$TARBALL" -C "$TMP"
    # renamed into place whole; when another build was faster, its copy stays
    [[ -d "$OPENRM_SRC" ]] || mv "$TMP/$(basename "$OPENRM_SRC")" "$OPENRM_SRC"
fi
[[ "$WHAT" != all ]] || echo "=== [openrm] source: $OPENRM_SRC"

# ---- GSP firmware -------------------------------------------------------------
GA="$OPENRM_FW_DIR/gsp_ga10x.bin"
TU="$OPENRM_FW_DIR/gsp_tu10x.bin"
if [[ ! -f "$GA" || "$(sha256 "$GA")" != "$GSP_GA10X_SHA256" ||
      ! -f "$TU" || "$(sha256 "$TU")" != "$GSP_TU10X_SHA256" ]]; then
    RUN="$TMP/NVIDIA-Linux-x86_64-$OPENRM_TAG.run"
    fetch "$NVRUN_URL" "$RUN" "$NVRUN_SHA256"
    SKIP="$(head -n 20 "$RUN" | LC_ALL=C sed -n "s/^skip=//p")"
    mkdir -p "$OPENRM_FW_DIR" "$TMP/fw"
    tail -n +"$SKIP" "$RUN" | zstd -dc | \
        tar -x -C "$TMP/fw" --strip-components 1 firmware/gsp_ga10x.bin firmware/gsp_tu10x.bin
    [[ "${KEEP_RUN:-0}" != 1 ]] || mv -f "$RUN" "$OPENRM_CACHE/"
    verify "$TMP/fw/gsp_ga10x.bin" "$GSP_GA10X_SHA256"
    verify "$TMP/fw/gsp_tu10x.bin" "$GSP_TU10X_SHA256"
    mv -f "$TMP/fw/gsp_ga10x.bin" "$GA"
    mv -f "$TMP/fw/gsp_tu10x.bin" "$TU"
fi
echo "=== [openrm] firmware: $OPENRM_FW_DIR"
ls -l "$OPENRM_FW_DIR"
