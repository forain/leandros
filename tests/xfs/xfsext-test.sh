#!/usr/bin/env bash
# xfsext-test.sh -- files with very many extents (lib/xfs-log src/bmap.rs): the unit tests of the log reservation, the
# extent list and store tests (lib/xfs-log tests/extedit.rs, tests/extstore.rs), and `xfs_repair -n` on the images they
# leave: a tree of three levels made extent by extent, that file cut down to 20 extents, and a volume after such a file is gone.
# Image FILES only, nothing is mounted: mkfs.xfs with a prototype file makes the empty files the tests use.
. "$(dirname "$0")/lib.sh"
W="${XFS_WORK:-$XFS_IMG_DIR/xfsext-work}"; mkdir -p "$W"
host="$(rustc -vV | sed -n 's/^host: //p')"
proto="$W/proto"; { echo "/dev/null"; echo "0 0"; echo "d--755 0 0"; for i in $(seq -w 0 23); do echo "f$i ---644 0 0 /dev/null"; done; echo '$'; } > "$proto"
feat=(-m crc=1,finobt=1,rmapbt=1,reflink=1,bigtime=1,inobtcount=1,metadir=0 -i sparse=1,nrext64=1,exchange=1 -n parent=0,ftype=1)
for k in "xf 512M -b size=1024" "xg 1G"; do
  read -r name size geo <<< "$k"
  rm -f "$W/$name.img"; truncate -s "$size" "$W/$name.img"
  # shellcheck disable=SC2086
  mkfs.xfs -q -f -p "$proto" "${feat[@]}" $geo -d agcount=4 "$W/$name.img" || xfs_die "mkfs $name failed"
done
rm -f "$W/huge.img" "$W/short.img" "$W/gone.img"
( cd "$XFS_HERE/../.." && XFS_ATTR_IMG="$W/xf.img" XFS_DATA_IMG="$W/xg.img" XFS_EXT_OUT="$W" \
  cargo test -p xfs-log --release --target "$host" --lib --test extedit --test extstore -- --nocapture --test-threads=2 2>&1 \
  | grep -E 'reserved for|test result|FAILED|panicked|^error|^test |SKIP' ) | tee "$W/cargo-ext.txt"
fail=0
[ "$(grep -c 'test result: ok' "$W/cargo-ext.txt")" = 3 ] || { echo "FAIL: cargo test"; fail=1; }
if grep -q SKIP "$W/cargo-ext.txt"; then echo "FAIL: a test was skipped"; fail=1; fi
for i in huge short gone; do
  if [ -f "$W/$i.img" ] && xfs_repair -n "$W/$i.img" > "$W/$i.repair.txt" 2>&1; then echo "PASS repair $i"; else echo "FAIL repair $i: $(tail -3 "$W/$i.repair.txt" 2>/dev/null)"; fail=1; fi
done
[ $fail = 0 ] && rm -f "$W"/*.img
exit $fail
