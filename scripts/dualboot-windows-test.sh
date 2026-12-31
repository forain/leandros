#!/usr/bin/env bash
# dualboot-windows-test.sh [aarch64|x86_64]  -- install next to a Windows in QEMU. The disk is made here
# (scripts/dualboot-fixture/windows-disk.py): no Windows, but its partitions, boot manager file and an NTFS volume.
#
#  1. a hibernated Windows: check-windows and the install refuse, the disk stays the same byte for byte;
#     Then the same for a disk with a volume that Windows wants to check, one of a hibernated Windows elsewhere and one
#     encrypted with BitLocker; each is named with its reason, and the install names the swap partition of a hibernated Linux;
#  2. `shrink` refuses the Windows volume and says how Windows makes room: LeandrOS never changes a Windows volume.
#     A Windows that is shut down: without --windows the install refuses and names the option; a dry run with it passes the
#     gates for Windows and Secure Boot, prints the plan and writes nothing;
#  3. the install into the free space: Windows' partitions, their bytes and its files on the ESP are the same afterwards, and
#     the last lines say how to add the boot entry in Windows. Then that Windows is hibernated: --reinstall refuses, and
#     the disk stays the same byte for byte;
#  4. on a copy where the firmware starts LeandrOS: it boots from the new partition and cannot write to Windows' partitions.
#
# Env: LEANDROS_INSTALL_BIN: a freshly built leandros-install, pushed into the stick before use.
. "$(cd "$(dirname "$0")" && pwd)/lib/clonecp.sh"
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export LEANDROS_USB_ALLOW_GENERIC_GPU="${LEANDROS_USB_ALLOW_GENERIC_GPU:-1}" LEANDROS_USB_ALLOW_OLD_IMAGE="${LEANDROS_USB_ALLOW_OLD_IMAGE:-1}"
ARCH="${1:-aarch64}"
case "$ARCH" in aarch64|x86_64) ;; *) echo "usage: $0 [aarch64|x86_64]"; exit 2 ;; esac
WORK="$ROOT/target/dualboot-windows-test-$ARCH"
TREE_ID="$(printf '%s' "$ROOT" | cksum | cut -d' ' -f1)"
RUN_ID="dbwin-$ARCH-$((TREE_ID % 100000))"
PORT=$((20000 + $(printf '%s' "$RUN_ID" | cksum | cut -d' ' -f1) % 12000))
STATE="/tmp/leandros-$RUN_ID-ssh"
export LEANDROS_REMOTE="qemu:$RUN_ID"
REMOTE="python3 $ROOT/scripts/remote.py"
DISK="python3 $ROOT/scripts/dualboot-fixture/windows-disk.py"
IMAGES="stick hibernated hibernated-before refused refused-before windows windows-before again again-before scratch"
QPID=""
fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }
no_images() { local f; for f in $IMAGES; do rm -f "${WORK:?}/${f:?}.img"; done; }
cleanup() { [ -n "$QPID" ] && kill "$QPID" 2>/dev/null || true; rm -f "/tmp/leandros-${RUN_ID:?}-ssh"; }
trap cleanup EXIT

boot_vm() { # <log> <run-qemu args...>
    local log="$WORK/$1.log" i; shift
    echo "127.0.0.1 $PORT" > "$STATE"
    LEANDROS_NET=user LEANDROS_SSH_PORT=$PORT "$ROOT/scripts/run-qemu.sh" "$ARCH" --uefi --no-gpu "$@" -display none \
        > "$log" 2>&1 < /dev/null &
    QPID=$!
    for i in $(seq 1 150); do
        kill -0 "$QPID" 2>/dev/null || { tail -5 "$log"; fail "QEMU exited early ($log)"; }
        if $REMOTE run true >/dev/null 2>&1; then ok "ssh up (${i}x2s) $log"; return 0; fi
        sleep 2
    done
    fail "no ssh within 300 s ($log)"
}
stop_vm() {
    local i
    $REMOTE run 'sync; poweroff' >/dev/null 2>&1 || true
    for i in $(seq 1 60); do kill -0 "$QPID" 2>/dev/null || { QPID=""; return 0; }; sleep 1; done
    kill "$QPID" 2>/dev/null || true; QPID=""
}
r() { $REMOTE run "$1" | tr -d '\r'; }
# li <log> <arguments>: the installer in the guest; its exit status is the last line of the log
LI=leandros-install
li() { local log="$WORK/$1.log"; shift; r "$LI $*; echo rc=\$?" > "$log"; }
gate() { # <log> <id> <status>
    grep '"ev":"gate"' "$WORK/$1.log" | grep "\"id\":\"$2\"" | grep -q "\"status\":\"$3\"" || { grep "\"$2\"" "$WORK/$1.log" || tail -3 "$WORK/$1.log"; fail "$1: gate $2 is not $3"; }
    ok "$1: gate $2: $3"
}
new_bin() { [ -z "${LEANDROS_INSTALL_BIN:-}" ] || { $REMOTE push "$LEANDROS_INSTALL_BIN" /tmp/leandros-install >/dev/null; r 'chmod +x /tmp/leandros-install'; LI=/tmp/leandros-install; }; }
IN="install --mode dualboot --use-free --target /dev/nvme0n1 --json"

echo "== images"
mkdir -p "$WORK"
no_images
STICK="$WORK/stick.img"
"$ROOT/scripts/write-usb.sh" "$ARCH" --image "$STICK" --gpt >"$WORK/write-usb.log" 2>&1 || { tail -5 "$WORK/write-usb.log"; fail "write-usb.sh"; }
$DISK make "$WORK/hibernated.img" hibernated; clone_cp "$WORK/hibernated.img" "$WORK/hibernated-before.img"
$DISK make "$WORK/refused.img" refused; clone_cp "$WORK/refused.img" "$WORK/refused-before.img"
$DISK make "$WORK/windows.img" clean; clone_cp "$WORK/windows.img" "$WORK/windows-before.img"

echo "== a hibernated Windows"
LEANDROS_USB_IMAGE="$STICK" boot_vm stick-hibernated --usb-stick=gpt --install-target="$WORK/hibernated.img,nvme"
new_bin
li hib-check "check-windows --target /dev/nvme0n1 --json"
gate hib-check W1 fail
grep -q 'hibernated' "$WORK/hib-check.log" && ! grep -q '^rc=0' "$WORK/hib-check.log" || fail "check-windows accepts a hibernated Windows"
li hib-install "$IN --windows --yes"
gate hib-install W1 fail
if grep -q '^rc=0\|"ev":"done"' "$WORK/hib-install.log"; then fail "installed next to a hibernated Windows"; fi
stop_vm
cmp "$WORK/hibernated.img" "$WORK/hibernated-before.img" || fail "the disk of the hibernated Windows changed"
ok "refused, disk unchanged"

echo "== volumes that Windows has to look after first"
LEANDROS_USB_IMAGE="$STICK" boot_vm stick-refused --usb-stick=gpt --install-target="$WORK/refused.img,nvme"
new_bin
li ref-check "check-windows --target /dev/nvme0n1 --json"
gate ref-check W1 fail
for want in 'p3 [^;]*needs a check' 'p4 [^;]*another volume' 'p5[^;]*BitLocker'; do
    grep '"id":"W1"' "$WORK/ref-check.log" | grep -q "$want" || { grep '"W1"' "$WORK/ref-check.log"; fail "check-windows does not say: $want"; }
done
li ref-install "$IN --windows --yes"
gate ref-install W1 fail
gate ref-install H1 fail
grep -q 'p6 holds a hibernation image' "$WORK/ref-install.log" || fail "the hibernated swap partition is not named"
if grep -q '^rc=0\|"ev":"done"' "$WORK/ref-install.log"; then fail "installed next to volumes that Windows has to look after"; fi
stop_vm
cmp "$WORK/refused.img" "$WORK/refused-before.img" || fail "the disk with the refused volumes changed"
ok "each volume named with its reason, disk unchanged"

echo "== a Windows that is shut down"
LEANDROS_USB_IMAGE="$STICK" boot_vm stick --usb-stick=gpt --install-target="$WORK/windows.img,nvme"
new_bin
for how in "--to 512M --yes" "--to 512M --dry-run" ; do
    li shrink "shrink --part /dev/nvme0n1p3 $how --json"
    grep -q 'Windows volume' "$WORK/shrink.log" && grep -q 'Shrink Volume' "$WORK/shrink.log" && ! grep -q '^rc=0' "$WORK/shrink.log" \
        || { tail -3 "$WORK/shrink.log"; fail "shrink ($how) does not refuse the Windows volume"; }
done
ok "shrink refuses the Windows volume"
li no-option "$IN --dry-run"
gate no-option W1 pass; gate no-option G6 fail
grep -q -e '--windows' "$WORK/no-option.log" || fail "the refusal does not name --windows"
li dry "$IN --windows --dry-run"
gate dry W1 pass; gate dry G6 pass; gate dry G5 pass
# The stick's loader is not signed and the firmware started it.
gate dry SB pass
gate dry H1 pass
grep -q '"ev":"done","dry_run":true' "$WORK/dry.log" && grep -q '^rc=0' "$WORK/dry.log" || { tail -3 "$WORK/dry.log"; fail "dry run"; }
stop_vm
cmp "$WORK/windows.img" "$WORK/windows-before.img" || fail "the dry run wrote to the disk"
ok "refused shrink and dry run: plan printed, disk unchanged"

LEANDROS_USB_IMAGE="$STICK" boot_vm stick-install --usb-stick=gpt --install-target="$WORK/windows.img,nvme"
new_bin
li install "$IN --windows --yes"
DONE="$(grep '"ev":"done"' "$WORK/install.log" | tail -1 || true)"
[ -n "$DONE" ] && grep -q '^rc=0' "$WORK/install.log" || { tail -4 "$WORK/install.log"; fail "install"; }
grep '"ev":"info"' "$WORK/install.log" | grep -q bcdedit || fail "no word on the boot entry"
ROOT_PU="$(python3 -c "import json,sys; print(json.loads(sys.argv[1])['root_partuuid'])" "$DONE")"
stop_vm
$DISK check "$WORK/windows.img" "$WORK/windows-before.img" || fail "Windows' part of the disk"

echo "== reinstall while that Windows is hibernated"
clone_cp "$WORK/windows.img" "$WORK/again.img"
$DISK hibernate "$WORK/again.img"
clone_cp "$WORK/again.img" "$WORK/again-before.img"
LEANDROS_USB_IMAGE="$STICK" boot_vm stick-again --usb-stick=gpt --install-target="$WORK/again.img,nvme"
new_bin
li again "install --mode dualboot --reinstall --target /dev/nvme0n1 --yes --json"
gate again W1 fail
grep -q 'hibernated' "$WORK/again.log" || fail "the reinstall does not say that Windows is hibernated"
if grep -q '^rc=0\|"ev":"done"' "$WORK/again.log"; then fail "reinstalled next to a hibernated Windows"; fi
stop_vm
cmp "$WORK/again.img" "$WORK/again-before.img" || fail "the disk of the hibernated Windows changed"
ok "reinstall refused, disk unchanged"

echo "== LeandrOS starts"
clone_cp "$WORK/windows.img" "$WORK/scratch.img"
$DISK boot "$WORK/scratch.img"
boot_vm leandros --boot-disk="$WORK/scratch.img,nvme"
r 'cat /proc/cmdline' | grep -qi "root=PARTUUID=$ROOT_PU" || fail "not started from the new root"
r 'cat /proc/mounts' | grep -Eq '^/dev/nvme0n1p[0-9]+ / ' || fail "root is not on the disk"
for d in p1 p2 p3 ""; do
    o="$(r "dd if=/dev/zero of=/dev/nvme0n1$d bs=512 count=1 seek=100 conv=notrunc 2>&1; true")"
    echo "$o" | grep -qi 'read-only file system\|EROFS' || { echo "$o"; fail "a write to nvme0n1$d was not refused"; }
done
ok "running from the new root; the ESP, the MSR, the Windows volume and the table are read-only"
stop_vm
no_images
echo "PASS: dualboot-windows-test $ARCH"
