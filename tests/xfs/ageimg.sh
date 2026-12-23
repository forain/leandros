#!/usr/bin/env bash
# ageimg.sh -- images with a history, made by Linux inside the guest of dbgguest.sh (no loop mount, no sudo).
#   ageimg.sh tools SRC              build fsstress and fsx from the upstream xfstests checkout SRC (outside this repo)
#   ageimg.sh age KIND OUT [SEED]    OUT = a new image of KIND (mkimg.sh: xs, xa, xg, ...) aged by rounds of fsstress and fsx with
#                                    removals between them; clean log. The guest's assertions and xfs_scrub are checked too.
#   ageimg.sh dirty IMG OUT [SEED]   OUT = a copy of IMG whose guest was SIGKILLed in the middle of fsstress: a dirty log with
#                                    everything in flight, unlike `shutdown -f` (dirty.sh), which stops at a point XFS chooses.
#                                    What the guest's disk had completed is in the image; a volatile cache is not modelled.
# Use the results as any other image: oracle.sh, logcmp.sh, dbgguest.sh check, XFS_*_IMG of the cargo tests.
. "$(dirname "$0")/lib.sh"
D="${XFS_ORACLE_DIR:-$XFS_IMG_DIR/oracle}"
cmd="${1:?usage: ageimg.sh tools SRC | age KIND OUT [SEED] | dirty IMG OUT [SEED]}"; shift
case "$cmd" in
  tools) src="${1:?}"
    [ -f "$src/ltp/fsstress.c" ] || xfs_die "not an xfstests checkout: $src"
    case "$(readlink -f "$src")/" in "$(readlink -f "$XFS_HERE/../..")"/*) xfs_die "xfstests must lie outside this repository";; esac
    make -C "$src" -j"${JOBS:-4}" >/dev/null || xfs_die "xfstests build failed"
    mkdir -p "$D/bin"; cp "$src/ltp/fsstress" "$src/ltp/fsx" "$D/bin/" || xfs_die "fsstress or fsx was not built"
    echo "$D/bin";;
  age) kind="${1:?}"; out="${2:?}"; seed="${3:-1}"
    "$XFS_HERE/mkimg.sh" "$kind" "$out" >/dev/null || xfs_die "mkimg $kind failed"
    "$XFS_HERE/dbgguest.sh" run "$out" age "$seed" "${OPS:-3000}" "${PROCS:-4}" || xfs_die "ageing failed"
    [ "$("$XFS_HERE/oracle.sh" logstate "$out")" = clean ] || xfs_die "the aged image is not clean"
    xfs_repair -n "$out" >/dev/null 2>&1 || xfs_die "xfs_repair -n finds something in the aged image"
    echo "$out";;
  dirty) img="${1:?}"; out="${2:?}"; seed="${3:-1}"
    xfs_guard_image "$img"; case "$out" in /dev/*) xfs_die "refusing device path";; esac
    cp --reflink=auto --sparse=always "$img" "$out"
    # 3 to 12 seconds of work, by the seed
    KILL_AFTER="${KILL_AFTER:-$((3 + seed * 7 % 10))}" "$XFS_HERE/dbgguest.sh" run "$out" stress "$seed" "${OPS:-3000}" "${PROCS:-4}" || xfs_die "stress guest failed"
    [ "$("$XFS_HERE/oracle.sh" logstate "$out")" = dirty ] || xfs_die "the log is not dirty: the guest was not killed inside its work"
    echo "$out";;
  *) xfs_die "unknown command $cmd";;
esac
