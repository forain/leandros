#!/usr/bin/env bash
# rwgateimg.sh DIR -- one image per rule of the read-write mount gate (lib/xfs-log src/rwgate.rs, tests/rwgate.rs):
# DIR/ok.img passes, DIR/<rule>.img fails exactly that rule. Image FILES only (xfs_db -x edits the copies; nothing is mounted).
#   rwgateimg.sh DIR
. "$(dirname "$0")/lib.sh"
D="${1:?usage: rwgateimg.sh DIR}"; mkdir -p "$D"
case "$(readlink -f "$D")" in /dev/*|/data) xfs_die "refusing $D";; esac
base="$D/ok.img"
"$XFS_HERE/mkimg.sh" xg "$base" >/dev/null || xfs_die "mkimg xg"
sbw() { local out="$1"; shift; cp --sparse=always "$base" "$out"; python3 "$XFS_HERE/rwgatepatch.py" "$out" "$@" || xfs_die "patch $out"; }
dbw() { local out="$1"; shift; cp --sparse=always "$base" "$out"; local a=(); for c in "$@"; do a+=(-c "$c"); done; xfs_db -x "${a[@]}" "$out" >/dev/null || xfs_die "xfs_db $out: $*"; }
sbf() { xfs_db -r -c 'sb 0' -c "p $1" "$base" | awk '{print $3}'; }
inc=$(sbf features_incompat); ro=$(sbf features_ro_compat); f2=$(sbf features2); vn=$(sbf versionnum); li=$(sbf features_log_incompat)
mk() { local out="$1"; shift; rm -f "$out"; truncate -s 1G "$out"; mkfs.xfs -q -f "$@" "$out" || xfs_die "mkfs $out"; }
feat=(-m crc=1,finobt=1,rmapbt=1,reflink=1,bigtime=1,inobtcount=1,metadir=0 -i sparse=1,nrext64=1,exchange=1 -n parent=0,ftype=1 -d agcount=4)
dd if=/dev/zero of="$D/superblock.img" bs=1M count=1 status=none 2>/dev/null; cp --sparse=always "$base" "$D/superblock.img"; printf '\0\0\0\0' | dd of="$D/superblock.img" conv=notrunc status=none
sbw "$D/v5.img" versionnum=$((vn & ~0xf | 4))
mk "$D/blocksize.img" -m crc=1,finobt=1,rmapbt=1,reflink=0,bigtime=1,inobtcount=1,metadir=0 -i sparse=1,nrext64=1,exchange=1 -n parent=0,ftype=1 -b size=1024 -d agcount=4
mk "$D/sectsize.img" "${feat[@]}" -s size=4096
sbw "$D/external-log.img" logstart=0
sbw "$D/stripe-unit.img" unit=16 width=16
sbw "$D/dirblklog.img" dirblklog=1
sbw "$D/ftype.img" features_incompat=$((inc & ~1))
mk "$D/finobt.img" -m crc=1,finobt=0,rmapbt=1,reflink=1,bigtime=1,inobtcount=0,metadir=0 -i sparse=1,nrext64=1,exchange=1 -n parent=0,ftype=1 -d agcount=4
mk "$D/rmapbt.img" -m crc=1,finobt=1,rmapbt=0,reflink=0,bigtime=1,inobtcount=1,metadir=0 -i sparse=1,nrext64=1,exchange=1 -n parent=0,ftype=1 -d agcount=4
sbw "$D/lazycount.img" features2=$((f2 & ~2))
mk "$D/parent.img" -m crc=1,finobt=1,rmapbt=1,reflink=1,bigtime=1,inobtcount=1,metadir=0 -i sparse=1,nrext64=1,exchange=1 -n parent=1,ftype=1 -d agcount=4
sbw "$D/ascii-ci.img" versionnum=$((vn | 0x4000))
sbw "$D/realtime.img" rblocks=1000 rextents=1000
sbw "$D/metadir.img" features_incompat=$((inc | 0x100))
sbw "$D/needsrepair.img" features_incompat=$((inc | 0x10))
sbw "$D/quota.img" qflags=1
sbw "$D/unknown-ro-compat.img" features_ro_compat=$((ro | 0x100))
sbw "$D/unknown-incompat.img" features_incompat=$((inc | 0x8000))
sbw "$D/unknown-log-incompat.img" features_log_incompat=$((li | 0x8000))
mk "$D/inode-size.img" -m crc=1,finobt=1,rmapbt=1,reflink=1,bigtime=1,inobtcount=1,metadir=0 -i size=2048,sparse=0,nrext64=1,exchange=1 -n parent=0,ftype=1 -d agcount=4
dbw "$D/reflink-shared.img" "agf 1" "addr refcntroot" "write numrecs 1"
agb=$(xfs_db -r -c "sb 0" -c "p agblocks" "$base" | awk '{print $3}'); cp --sparse=always "$base" "$D/ag-metadata.img"; printf '\0\0\0\0' | dd of="$D/ag-metadata.img" bs=1 seek=$((2 * agb * 4096 + 512)) conv=notrunc status=none
dbw "$D/unlinked.img" "agi 3" "write unlinked[5] 133"
sbw "$D/lsn-ahead.img" lsn=$((1000 << 32))
# a log that cannot be read: garbage over its first blocks
cp --sparse=always "$base" "$D/log-unreadable.img"
ls="$(xfs_db -r -c 'sb 0' -c 'p logstart' -c 'p agblocks' -c 'p blocksize' "$base" | awk '{print $3}' | tr '\n' ' ')"; read -r lstart agblocks bsize <<<"$ls"
off=$((lstart * bsize)); head -c 262144 /dev/urandom | dd of="$D/log-unreadable.img" bs=4096 seek=$((off / 4096)) conv=notrunc status=none
echo "rwgateimg: done ($(ls "$D"/*.img | wc -l) images in $D)"
