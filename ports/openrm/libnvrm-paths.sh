#!/usr/bin/env bash
# libnvrm-paths.sh <arch>          where libnvrm.a may be, in the order drivers/nvidia/build.rs and
#                                  scripts/kmod/kmod-build.sh look for it
# libnvrm-paths.sh <arch> --sum    a checksum over the ones that exist (empty: none)
set -euo pipefail
paths=()
[[ -z "${NVRM_LIB_DIR:-}" ]] || paths+=("$NVRM_LIB_DIR/libnvrm.a")
paths+=("${OPENRM_CACHE:-$HOME/.cache/leandros/openrm}/build-$1/libnvrm.a")
if [[ "${2:-}" == --sum ]]; then
    for f in "${paths[@]}"; do [[ ! -f "$f" ]] || cksum < "$f"; done | tr '\n' ' '
else
    printf '%s\n' "${paths[@]}"
fi
