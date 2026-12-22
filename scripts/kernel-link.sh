#!/bin/bash
# kernel-link.sh: linker of the kernel builds (scripts/build-all.sh sets it with -C linker=).
# Runs the toolchain's rust-lld with the arguments rustc gives it. When LEANDROS_KERNEL_LD2 names a second linker
# script, the same objects are linked once more with that script into
# <output>.direct: the standard and the direct-boot kernel are the same code at two addresses, so one compile and
# one fat LTO serve both. kernel/build.rs makes cargo link again when a linker script or this file changes.
set -eu
lld="$(command -v rust-lld || true)"   # rustc puts its own tools directory in PATH for the linker
[ -n "$lld" ] || lld="$(find "$(rustc --print sysroot)" -name rust-lld | head -n 1)"
"$lld" "$@"
[ -n "${LEANDROS_KERNEL_LD2:-}" ] || exit 0
args=(); out=""; scripts=0; prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; a="$a.direct"; fi
    case "$a" in -T?*) a="-T$LEANDROS_KERNEL_LD2"; scripts=$((scripts + 1)) ;; esac
    args+=("$a"); prev="$a"
done
[ -n "$out" ] && [ "$scripts" -eq 1 ] || { echo "kernel-link.sh: want one -o and one -T<script>, got '$out' and $scripts" >&2; exit 1; }
rm -f "$out.direct.sum"
"$lld" "${args[@]}"
printf '%s\n' "${LEANDROS_KERNEL_LD_SUM:-}" > "$out.direct.sum"   # which scripts this file was linked with
