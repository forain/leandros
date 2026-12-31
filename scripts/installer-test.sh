#!/usr/bin/env bash
# End-to-end test of the LeandrOS installer backend (userland/leandros-install)
# in QEMU:
#
#   scripts/installer-test.sh [aarch64|x86_64] [virtio|nvme|ahci] [--via-gui]     (default: aarch64 virtio)
#
# ahci: the target is a SATA disk (needs a kernel with CONFIG_AHCI, build-all.sh --kconfig ahci or ahcimod). It is an
# `sd` disk like the stick, so its name is read from the installer's list, and after the install the root disk is told
# from the stick by not being removable.
#
#  1. boot a GPT USB stick image with a blank install-target disk attached;
#  2. over ssh (scripts/remote.py, LEANDROS_REMOTE=qemu): `leandros-install list`
#     marks the stick "boot disk" and the target eligible; installing onto the
#     stick is refused; a dry run writes nothing; the real install emits `done`;
#  3. on the host: the GPT is valid, the copied root passes scripts/fsck-f2fs.py,
#     the home volume is a home volume, limine.conf on the new ESP carries
#     root=PARTUUID=<new p2> and no usbms.*;
#  4. boot the target ALONE (--boot-disk): root and home come from the target
#     and the login manager runs (checked over ssh and the serial log);
#  5. boot the target with the stick also attached: root still comes from the
#     target's PARTUUID.
#
# Exit 0 only when every check holds. Needs a release build (build-all.sh) and
# ~/.ssh/leandros_remote{,.pub} (remote.py keygen).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# QEMU-only test: the stick needs no Intel iris/ANV ship-set (write-usb.sh refuses otherwise)
export LEANDROS_USB_ALLOW_GENERIC_GPU="${LEANDROS_USB_ALLOW_GENERIC_GPU:-1}"
# the images may come from the farm's store, with new file times
export LEANDROS_USB_ALLOW_OLD_IMAGE="${LEANDROS_USB_ALLOW_OLD_IMAGE:-1}"
cd "$ROOT"
ARCH="${1:-aarch64}"
BUS="${2:-virtio}"
[ "${3:-}" = "--via-gui" ] && VIA_GUI=1
case "$ARCH" in aarch64|x86_64) ;; *) echo "usage: $0 [aarch64|x86_64] [virtio|nvme|ahci]"; exit 2 ;; esac
case "$BUS" in virtio|nvme|ahci) ;; *) echo "usage: $0 [aarch64|x86_64] [virtio|nvme|ahci]"; exit 2 ;; esac
TARGET_DEV=/dev/vda; [ "$BUS" = nvme ] && TARGET_DEV=/dev/nvme0n1
PSEP=""; [ "$BUS" = nvme ] && PSEP=p
WORK="$ROOT/target/installer-test-$ARCH-$BUS"
# Keyed by arch, bus AND the tree path, so runs of different arch/bus/trees never share the ssh port or the /tmp state file.
TREE_ID="$(printf '%s' "$ROOT" | cksum | cut -d' ' -f1)"
RUN_ID="installer-$ARCH-$BUS-$((TREE_ID % 100000))"
PORT=$((20000 + $(printf '%s' "$ARCH$BUS$ROOT" | cksum | cut -d' ' -f1) % 12000))
STATE="/tmp/leandros-$RUN_ID-ssh"
export LEANDROS_REMOTE="qemu:$RUN_ID"
REMOTE="python3 $ROOT/scripts/remote.py"
mkdir -p "$WORK"
QPID=""

fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }
cleanup() { [ -n "$QPID" ] && kill "$QPID" 2>/dev/null || true; rm -f "$STATE"; }
trap cleanup EXIT

# boot_vm <logname> <run-qemu args...>: start QEMU headless in the background.
boot_vm() {
    local log="$WORK/$1.log"; shift
    echo "127.0.0.1 $PORT" > "$STATE"
    LEANDROS_NET=user LEANDROS_SSH_PORT=$PORT "$ROOT/scripts/run-qemu.sh" "$ARCH" --uefi --no-gpu "$@" -display none \
        > "$log" 2>&1 < /dev/null &
    QPID=$!
    local i
    for i in $(seq 1 120); do
        kill -0 "$QPID" 2>/dev/null || { tail -5 "$log"; fail "QEMU exited early ($log)"; }
        if $REMOTE run true >/dev/null 2>&1; then ok "ssh up (${i}x2s) log=$log"; return 0; fi
        sleep 2
    done
    # The log stays on the machine that ran the test: show its end.
    tr -d '\r' < "$log" | grep -av '^[[:space:]]*$' | tail -40 | cut -c1-200
    fail "no ssh within 240 s ($log)"
}

stop_vm() {
    $REMOTE run 'sync; poweroff' >/dev/null 2>&1 || true
    local i
    for i in $(seq 1 60); do kill -0 "$QPID" 2>/dev/null || { QPID=""; return 0; }; sleep 1; done
    kill "$QPID" 2>/dev/null || true; QPID=""
}

# 0. Images: a fresh GPT stick (own copy, never the shared one) and a blank target.
echo "== stick image"
STICK="$WORK/stick.img"
rm -f "$STICK" "$WORK/target.img"
"$ROOT/scripts/write-usb.sh" "$ARCH" --image "$STICK" --gpt >"$WORK/write-usb.log" 2>&1 || { tail -5 "$WORK/write-usb.log"; fail "write-usb.sh"; }
TGT="$WORK/target.img"

# 1-2. Install from the stick.
echo "== boot the stick, install"
LEANDROS_USB_IMAGE="$STICK" boot_vm stick --usb-stick=gpt --install-target="$TGT,$BUS"
if [ -n "${LEANDROS_INSTALL_BIN:-}" ]; then
    # Test a freshly built installer without rebuilding the stick image.
    $REMOTE push "$LEANDROS_INSTALL_BIN" /tmp/leandros-install >/dev/null
    $REMOTE run 'chmod +x /tmp/leandros-install && cp /tmp/leandros-install /usr/sbin/leandros-install && sync' >/dev/null
fi
if [ -n "${GUI_BIN:-}" ]; then
    # Likewise for the installer GUI binary.
    $REMOTE push "$GUI_BIN" /tmp/leandros-installer >/dev/null
    $REMOTE run 'chmod +x /tmp/leandros-installer && cp /tmp/leandros-installer /bin/leandros-installer && sync' >/dev/null
fi
$REMOTE run 'leandros-install list --json' > "$WORK/list.json"
if [ "$BUS" = ahci ]; then
    # The one disk that may be installed to: the stick is the boot disk.
    TARGET_DEV="/dev/$(python3 -c "import json,sys; e=[json.loads(l)['name'] for l in open('$WORK/list.json') if l.startswith('{') and json.loads(l)['eligible'] and json.loads(l)['name'].startswith('sd')]; print(e[0] if len(e)==1 else '')")"
    [ "$TARGET_DEV" != /dev/ ] || { cat "$WORK/list.json"; fail "no single eligible sd disk in the list"; }
    $REMOTE run "cat /sys/block/${TARGET_DEV#/dev/}/removable" | tr -d '\r' | grep -qx 0 || fail "$TARGET_DEV is removable: not the SATA disk"
    ok "SATA target is $TARGET_DEV"
fi
python3 - "$WORK/list.json" "${TARGET_DEV#/dev/}" <<'PY' || fail "list --json"
import json, sys
disks = [json.loads(l) for l in open(sys.argv[1]) if l.startswith("{")]
by = {d["name"]: d for d in disks}
tgt = by.get(sys.argv[2])
assert tgt and tgt["eligible"], f"target not eligible: {tgt}"
boots = [d for d in disks if d["boot"]]
assert len(boots) == 1 and not boots[0]["eligible"] and boots[0]["reason"] == "boot disk", boots
print("ok: list marks", boots[0]["name"], "as the boot disk; target", tgt["name"], "eligible")
PY
BOOTDISK="$(python3 -c "import json,sys; print([json.loads(l)['name'] for l in open('$WORK/list.json') if l.startswith('{') and json.loads(l)['boot']][0])")"
if $REMOTE run "leandros-install install --target /dev/$BOOTDISK --yes" >"$WORK/refuse.log" 2>&1; then
    fail "install onto the boot disk was accepted"
fi
grep -q "boot disk" "$WORK/refuse.log" || { cat "$WORK/refuse.log"; fail "refusal without 'boot disk'"; }
ok "install onto /dev/$BOOTDISK refused (boot disk)"
# Host key and machine id of the running system; the dbus service may make the id a little after sshd is up.
ident_of() {
    $REMOTE run 'i=0; while [ ! -s /etc/machine-id ] && [ $i -lt 60 ]; do sleep 1; i=$((i+1)); done; echo "hostkey=$(cat /etc/ssh/ssh_host_ed25519_key.pub)"; echo "machineid=$(cat /etc/machine-id)"' | tr -d '\r'
}
IDENT_STICK="$(ident_of)"
$REMOTE run "leandros-install install --target $TARGET_DEV --dry-run --json" > "$WORK/dry.log"
grep -q '"ev":"done","dry_run":true' "$WORK/dry.log" || fail "dry run did not finish"
ok "dry run"
if [ -n "${VIA_GUI:-}" ]; then
    $REMOTE run "leandros-installer --self-test-list" > "$WORK/gui-list.log" 2>&1 || { tail -5 "$WORK/gui-list.log"; fail "GUI --self-test-list failed"; }
    grep -q "$TARGET_DEV" "$WORK/gui-list.log" || fail "GUI list lacks $TARGET_DEV"
    ok "GUI --self-test-list shows $TARGET_DEV"
    # Drive the install through the libcosmic GUI's state machine (real backend).
    $REMOTE run "leandros-installer --self-test-install $TARGET_DEV" > "$WORK/install.log" || { tail -5 "$WORK/install.log"; fail "GUI install failed"; }
    grep -q "page Done" "$WORK/install.log" || fail "GUI did not reach page Done"
    ok "GUI reached page Done"
    DONE="$(sed -n 's/^done root_partuuid=\([^ ]*\) disk_guid=\(.*\)$/{"ev":"done","root_partuuid":"\1","disk_guid":"\2"}/p' "$WORK/install.log" | tail -1)"
else
$REMOTE run "leandros-install install --target $TARGET_DEV --yes --json" > "$WORK/install.log" || { tail -5 "$WORK/install.log"; fail "install failed"; }
DONE="$(grep '"ev":"done"' "$WORK/install.log" | tail -1)"
fi
[ -n "$DONE" ] || fail "no done event"
ROOT_PUUID="$(python3 -c "import json,sys; print(json.loads(sys.argv[1])['root_partuuid'])" "$DONE")"
DISK_GUID="$(python3 -c "import json,sys; print(json.loads(sys.argv[1])['disk_guid'])" "$DONE")"
grep -q 'EROFS\|Read-only file system' "$WORK/stick.log" && echo "note: EROFS seen in the guest log during the install"
ok "install done: root PARTUUID $ROOT_PUUID"
stop_vm

# 3. Host-side checks of the written disk.
echo "== host checks"
python3 - "$TGT" "$WORK" "$ROOT_PUUID" "$DISK_GUID" <<'PY' || fail "target image checks"
import os, struct, sys, uuid, zlib
img, work, want_puuid, want_disk = sys.argv[1:5]
f = open(img, "rb")
f.seek(512); h = f.read(512)
assert h[:8] == b"EFI PART", "no GPT"
c = struct.unpack_from("<I", h, 16)[0]
hh = bytearray(h[:92]); hh[16:20] = b"\0" * 4
assert zlib.crc32(bytes(hh)) == c, "bad header CRC"
assert str(uuid.UUID(bytes_le=h[56:72])) == want_disk, "disk GUID mismatch"
n, esz = struct.unpack_from("<II", h, 80)
f.seek(struct.unpack_from("<Q", h, 72)[0] * 512); ents = f.read(n * esz)
assert zlib.crc32(ents) == struct.unpack_from("<I", h, 88)[0], "bad entries CRC"
parts = {}
for i in range(n):
    e = ents[i * esz:(i + 1) * esz]
    if e[:16] != b"\0" * 16:
        parts[i + 1] = (str(uuid.UUID(bytes_le=e[16:32])), struct.unpack_from("<QQ", e, 32))
assert sorted(parts) == [1, 2, 3, 4], parts
assert parts[2][0] == want_puuid, "root PARTUUID mismatch"
# Backup header.
total = os.path.getsize(img) // 512
f.seek((total - 1) * 512); assert f.read(8) == b"EFI PART", "no backup GPT"
# Extract the f2fs extent of p2 (zero blocks stay holes) for fsck-f2fs.py.
first, last = parts[2][1]
f.seek(first * 512 + 1024); sb = f.read(100)
assert struct.unpack_from("<I", sb, 0)[0] == 0xF2F52010, "p2 is not f2fs"
blocks = struct.unpack_from("<Q", sb, 36)[0]
f.seek(first * 512)
with open(work + "/root.img", "wb") as o:
    o.truncate(blocks * 4096)
    for b in range(blocks):
        d = f.read(4096)
        if d.count(0) != 4096:
            o.seek(b * 4096); o.write(d)
open(work + "/p1", "w").write(str(parts[1][1][0] * 512))
open(work + "/p4", "w").write(str(parts[4][1][0] * 512))
print("ok: GPT valid, PARTUUID matches, p2 f2fs", blocks * 4096 >> 20, "MiB")
PY
python3 "$ROOT/scripts/fsck-f2fs.py" "$WORK/root.img" > "$WORK/fsck.log" 2>&1 || { tail -8 "$WORK/fsck.log"; fail "fsck-f2fs.py on the copied root"; }
ok "fsck-f2fs.py: $(tail -1 "$WORK/fsck.log" | cut -c1-110)"
python3 "$ROOT/scripts/mkfs-f2fs-home.py" is-home "$TGT" --offset "$(cat "$WORK/p4")" >/dev/null || fail "p4 is not a leandros-home volume"
ok "p4 is a home volume"
P1="$(cat "$WORK/p1")"
mtype -i "$TGT@@$P1" ::/limine.conf > "$WORK/limine.conf" || fail "cannot read limine.conf from the new ESP"
grep -q "root=PARTUUID=$ROOT_PUUID" "$WORK/limine.conf" || fail "limine.conf lacks root=PARTUUID=$ROOT_PUUID"
! grep -q 'usbms\.' "$WORK/limine.conf" || fail "limine.conf still has usbms.*"
if [ "$BUS" = nvme ]; then grep -q 'nvme.rw=1' "$WORK/limine.conf" || fail "nvme.rw=1 missing"; fi
mdir -i "$TGT@@$P1" ::/EFI/BOOT | grep -qi 'BOOT.*EFI' || fail "EFI/BOOT/BOOT*.EFI missing"
ok "ESP: limine.conf rewritten, EFI/BOOT present"

# root_on_sata: with an sd target the root disk must be the fixed (SATA) one, never the stick.
root_on_sata() {
    [ "$BUS" = ahci ] || return 0
    local d
    d="$($REMOTE run "sed -n 's|^/dev/\\(sd[a-z]\\)2 / .*|\\1|p' /proc/mounts" | tr -d '\r' | head -1)"
    [ -n "$d" ] || fail "no sd root in /proc/mounts"
    $REMOTE run "cat /sys/block/$d/removable" | tr -d '\r' | grep -qx 0 || fail "root disk $d is removable: it is the stick"
    ok "root disk $d is the SATA disk (not removable)"
}

# The ARM firmware for virtual machines (edk2 ArmVirtQemu) has no SATA driver, so it cannot start a boot loader from a SATA
# disk. There the firmware starts from a small virtio disk: a GPT with the target's disk GUID and a copy of its ESP, nothing
# else. Kernel, initrd and limine.conf are the installed ones; root, /home and the kernel log can only come from the SATA disk.
FW_ARGS=()
if [ "$ARCH" = aarch64 ] && [ "$BUS" = ahci ]; then
    python3 - "$TGT" "$WORK/esp.img" <<'PY' || fail "copy of the target's ESP"
import struct, sys, uuid, zlib
S = 512
src, dst = open(sys.argv[1], "rb"), open(sys.argv[2], "wb")
src.seek(S)
hdr = bytearray(src.read(S))
n, esz = struct.unpack_from("<II", hdr, 80)
src.seek(struct.unpack_from("<Q", hdr, 72)[0] * S)
ents = bytearray(src.read(n * esz))
ents[esz:] = bytes(len(ents) - esz)     # p1 (the ESP) only
ents[16:32] = uuid.uuid4().bytes_le     # its own PARTUUID: the target's stays unique
first, last = struct.unpack_from("<QQ", ents, 32)
esecs = (len(ents) + S - 1) // S
total = last + 1 + esecs + 1
def header(my, alt, at):
    h = bytearray(hdr[:92])
    struct.pack_into("<QQQQ", h, 24, my, alt, 2 + esecs, last)
    struct.pack_into("<Q", h, 72, at)
    struct.pack_into("<I", h, 88, zlib.crc32(ents))
    struct.pack_into("<I", h, 16, 0)
    struct.pack_into("<I", h, 16, zlib.crc32(bytes(h)))
    return bytes(h).ljust(S, b"\0")
mbr = bytearray(S)
mbr[446:462] = struct.pack("<B3sB3sII", 0, b"\0\2\0", 0xEE, b"\xff\xff\xff", 1, total - 1)
mbr[510:512] = b"\x55\xaa"
dst.truncate(total * S)
dst.write(mbr + header(1, total - 1, 2) + ents)
src.seek(first * S); dst.seek(first * S)
left = (last - first + 1) * S
while left:
    d = src.read(min(left, 1 << 20))
    assert d, "short read"
    if d.count(0) == len(d): dst.seek(len(d), 1)
    else: dst.write(d)
    left -= len(d)
dst.seek((last + 1) * S)
dst.write(bytes(ents).ljust(esecs * S, b"\0") + header(total - 1, 1, last + 1))
PY
    FW_ARGS=(--fw-disk="$WORK/esp.img")
    ok "no SATA driver in this firmware: it starts from a virtio copy of the target's ESP"
fi

# 4. Boot the target alone.
echo "== boot the target alone"
[ "$BUS" = ahci ] && TARGET_DEV='/dev/sd[a-z]'
boot_vm alone --boot-disk="$TGT,$BUS" ${FW_ARGS[@]+"${FW_ARGS[@]}"}
CMD="$($REMOTE run 'cat /proc/cmdline' | tr -d '\r')"
case "$CMD" in *"root=PARTUUID=$ROOT_PUUID"*) ok "booted with root=PARTUUID=$ROOT_PUUID" ;; *) fail "cmdline: $(echo "$CMD" | sed -E 's/([A-Za-z0-9_.]*(psk|password)[A-Za-z0-9_.]*=)[^ ]*/\1<redacted>/g')" ;; esac
MNT="$($REMOTE run 'cat /proc/mounts' | tr -d '\r')"
echo "$MNT" | grep -Eq "^${TARGET_DEV}${PSEP}2 / " || { echo "$MNT" | head -5; fail "root is not ${TARGET_DEV}${PSEP}2"; }
echo "$MNT" | grep -Eq "^${TARGET_DEV}[p]?4 /home " || { echo "$MNT" | head -8; fail "/home is not on the target"; }
root_on_sata
ok "root and /home mounted from the target"
# Headless --no-gpu: init declines to start COSMIC (no software rendering) and
# leaves the serial login; ssh answering (above) and that message are the
# evidence that userland came up on the target.
grep -aq "serial login only\|greetd" "$WORK/alone.log" || fail "userland did not reach the login stage (serial log)"
ok "userland up (login stage reached)"
grep -aq "\[BLK\] boot disk: GPT disk GUID $DISK_GUID" "$WORK/alone.log" || fail "serial log: boot disk GUID is not the target's ($DISK_GUID)"
grep -aq "\[KLOG\] logging to ${TARGET_DEV}${PSEP}3" "$WORK/alone.log" || fail "serial log: klog not on the target's p3"
ok "serial log: boot disk GUID and klog partition are the target's"
# The stick's host key and machine id must not have come along.
IDENT="$(ident_of)"
for k in hostkey machineid; do
    a="$(echo "$IDENT_STICK" | grep "^$k=")"; b="$(echo "$IDENT" | grep "^$k=")"
    [ "${#a}" -gt 30 ] && [ "${#b}" -gt 30 ] || fail "$k missing on the stick or on the target"
    [ "$a" != "$b" ] || fail "the installed system has the stick's $k"
done
ok "the installed system has its own host key and machine id"
grep -aq 'panic' "$WORK/alone.log" && fail "panic in the serial log"
stop_vm

# 5. Boot the target with the stick also attached.
echo "== boot the target with the stick attached"
LEANDROS_USB_IMAGE="$STICK" boot_vm both --boot-disk="$TGT,$BUS" ${FW_ARGS[@]+"${FW_ARGS[@]}"} --usb-stick=gpt
CMD="$($REMOTE run 'cat /proc/cmdline' | tr -d '\r')"
case "$CMD" in *"root=PARTUUID=$ROOT_PUUID"*) ;; *) fail "cmdline with stick: $(echo "$CMD" | sed -E 's/([A-Za-z0-9_.]*(psk|password)[A-Za-z0-9_.]*=)[^ ]*/\1<redacted>/g')" ;; esac
MNT="$($REMOTE run 'cat /proc/mounts' | tr -d '\r')"
echo "$MNT" | grep -Eq "^${TARGET_DEV}${PSEP}2 / " || { echo "$MNT" | head -5; fail "with the stick attached, root is not ${TARGET_DEV}${PSEP}2"; }
echo "$MNT" | grep -Eq "^${TARGET_DEV}[p]?4 /home " || { echo "$MNT" | head -8; fail "with the stick attached, /home is not on the target"; }
root_on_sata
ok "stick attached: root and /home still come from the target"
stop_vm

echo "PASS: installer-test $ARCH $BUS"
