#!/usr/bin/env bash
# logcmp.sh IMG [WORKDIR] -- one comparison: Linux mount-replay of a COPY of IMG (the oracle) vs
# our in-memory replay of IMG (lib/xfs-log example `xlog cmp`). IMG is never written (its hash
# is checked before and after). Prints the xlog RESULT line; exit 0 = every touched sector equal.
. "$(dirname "$0")/lib.sh"
img="${1:?usage: logcmp.sh IMG [WORKDIR]}"; w="${2:-$(mktemp -d "${TMPDIR:-/tmp}/logcmp.XXXXXX")}"
xfs_guard_image "$img"; mkdir -p "$w"
host="$(rustc -vV | sed -n 's/^host: //p')"
X="${XLOG:-$XFS_HERE/../../target/$host/release/examples/xlog}"
[ -x "$X" ] || xfs_die "build it: cargo build -p xfs-log --example xlog --release --target $host"
before="$(sha256sum "$img" | cut -c1-64)"
cp --sparse=always "$img" "$w/ref.img"
m="$(mktemp -d "${TMPDIR:-/tmp}/xfsmnt.XXXXXX")"
sudo mount -o loop "$w/ref.img" "$m" || xfs_die "linux replay mount failed"
for i in 1 2 3 4 5 6; do sudo umount "$m" 2>/dev/null && break; sleep 1; done
mountpoint -q "$m" && xfs_die "could not unmount replay copy $m"
rmdir "$m"
"$X" cmp "$img" "$w/ref.img" ${LOGCMP_V:+-v} ${LOGCMP_X:+-x}; rc=$?
[ "$(sha256sum "$img" | cut -c1-64)" = "$before" ] || { echo "IMAGE MODIFIED"; rc=3; }
[ -n "${KEEP:-}" ] || rm -f "$w/ref.img"
exit $rc
