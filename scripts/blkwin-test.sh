#!/bin/bash
# blkwin-test.sh [x86_64|aarch64] -- check `blkwin` (espctl multi-call) in QEMU.
# A blank NVMe install target (read-only unless a BLKWRWIN window is held) with an
# MBR and one ext4 partition. Expects: write inside the window ok, outside EROFS,
# e2fsck -fy works under the window and fails without it.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
ARCH="${1:-x86_64}"
WORK="$ROOT/target/blkwin-test-$ARCH"; DISK="$WORK/nvme.img"; RUN_ID="blkwin-$ARCH"
PORT=$((2600 + $(printf '%s' "$RUN_ID" | cksum | cut -d' ' -f1) % 60)); STATE="/tmp/leandros-$RUN_ID-ssh"
export LEANDROS_REMOTE="qemu:$RUN_ID"; REMOTE="python3 $ROOT/scripts/remote.py"
BIN="$ROOT/userland/espctl/target/$ARCH-unknown-linux-musl/release/espctl"
fail() { echo "FAIL: $*" >&2; kill "${QPID:-}" 2>/dev/null; exit 1; }
ok() { echo "ok: $*"; }
r() { $REMOTE run "$1" 2>&1 | tr -d '\r'; }
mkdir -p "$WORK"; rm -f "$DISK"; truncate -s 1G "$DISK"
# p1: ext4 at sector 2048, 256 MiB (524288 sectors); window = exactly that partition
printf 'label: dos\nlabel-id: 0x12345678\nstart=2048,size=524288,type=83\n' | sfdisk -q "$DISK" || fail sfdisk
mkfs.ext4 -q -F -E offset=$((2048*512)) "$DISK" 256M || fail mkfs
echo "127.0.0.1 $PORT" > "$STATE"
LEANDROS_NET=user LEANDROS_SSH_PORT=$PORT scripts/run-qemu.sh "$ARCH" --uefi --no-gpu --install-target="$DISK,nvme" -display none > "$WORK/qemu.log" 2>&1 < /dev/null &
QPID=$!
for i in $(seq 1 150); do kill -0 $QPID 2>/dev/null || fail "qemu exited"; $REMOTE run true >/dev/null 2>&1 && break; sleep 2; done
$REMOTE push "$BIN" /tmp/espctl >/dev/null; r 'chmod +x /tmp/espctl; ln -sf /tmp/espctl /tmp/blkwin'
D=/dev/nvme0n1; r "ls $D ${D}p1" | head -3
# 1 without a window: e2fsck -fy must fail, raw write EROFS
o=$(r "e2fsck -f -y ${D}p1; echo rc=\$?"); echo "$o" | tail -2
echo "$o" | grep -q 'rc=0' && fail "e2fsck -fy succeeded without a window" || ok "e2fsck -fy fails without a window"
o=$(r "printf X | dd of=${D}p1 bs=1 seek=1000000 conv=notrunc 2>&1; echo rc=\$?"); echo "$o" | tail -2
echo "$o" | grep -q 'rc=0' && fail "write without window succeeded" || ok "raw write without window refused"
# 2 window over p1: inside ok, outside (sector 0, and past the partition) EROFS
W="/tmp/blkwin $D 2048 524288 --"
o=$(r "$W sh -c 'printf X | dd of=${D}p1 bs=1 seek=1000000 conv=notrunc 2>&1'; echo rc=\$?"); echo "$o" | tail -1
echo "$o" | grep -q 'rc=0' && ok "write inside window" || fail "write inside window refused"
o=$(r "$W sh -c 'printf X | dd of=$D bs=512 seek=0 conv=notrunc 2>&1'; echo rc=\$?"); echo "$o" | tail -2
echo "$o" | grep -q 'rc=0' && fail "sector-0 write inside p1 window succeeded" || ok "write outside window (sector 0) refused"
o=$(r "$W sh -c 'printf X | dd of=$D bs=512 seek=600000 conv=notrunc 2>&1'; echo rc=\$?")
echo "$o" | grep -q 'rc=0' && fail "write past window succeeded" || ok "write past window refused"
r "$W sh -c 'cat /sys/class/block/nvme0n1p1/ro /sys/class/block/nvme0n1/ro; ls -l /dev/nvme0n1p1'" | tail -3
o=$(r "$W e2fsck -f -y ${D}p1; echo rc=\$?"); echo "$o" | tail -2
echo "$o" | grep -q 'rc=[01]$' && ok "e2fsck -fy under the window" || fail "e2fsck -fy under window failed"
o=$(r "BLKWIN_VERBOSE=1 /tmp/blkwin $D 2048 524288 -- true 2>&1; echo rc=\$?"); echo "$o" | tail -2
echo "$o" | grep -q 'ro=0' && ok "BLKROGET is 0 under a window (no BLKROSET needed)" || fail "BLKROGET still 1 under a window (kernel without the fix?)"
o=$(r "/tmp/blkwin $D 0 1 -- sh -c 'exit 7'; echo rc=\$?"); echo "$o" | grep -q 'rc=7' && ok "exit status passed through" || fail "status: $o"
r 'sync; poweroff' >/dev/null 2>&1; sleep 5; kill $QPID 2>/dev/null; rm -f "$STATE" "$DISK"; echo ALL-OK
