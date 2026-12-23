#!/bin/bash
# kernel-link.sh: linker of the kernel builds (scripts/build-all.sh sets it with -C linker=).
# Runs the toolchain's rust-lld with the arguments rustc gives it. When LEANDROS_KERNEL_LD2 names a second linker
# script, the same objects are linked once more with that script into
# <output>.direct: the standard and the direct-boot kernel are the same code at two addresses, so one compile and
# one fat LTO serve both. LEANDROS_KERNEL_ORDER names the list of hot functions (linkers/hot-order.txt) that both
# links put first, in its order: scripts/kernel-order.py says why. kernel/build.rs makes cargo link again when a linker
# script, the list or this file changes.
set -eu
lld="$(command -v rust-lld || true)"   # rustc puts its own tools directory in PATH for the linker
[ -n "$lld" ] || lld="$(find "$(rustc --print sysroot)" -name rust-lld | head -n 1)"
if [ -n "${LEANDROS_KERNEL_ORDER:-}" ]; then
    objs=(); out=""; prev=""
    for a in "$@"; do
        [ "$prev" != "-o" ] || out="$a"
        case "$a" in *.o | *.rlib) objs+=("$a") ;; esac
        prev="$a"
    done
    [ -n "$out" ] && [ "${#objs[@]}" -gt 0 ] || { echo "kernel-link.sh: want -o and objects to order the functions" >&2; exit 1; }
    python3 "$(dirname "$0")/kernel-order.py" "$LEANDROS_KERNEL_ORDER" "${objs[@]}" > "$out.order"
    set -- "$@" --symbol-ordering-file="$out.order" --no-warn-symbol-ordering
fi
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
