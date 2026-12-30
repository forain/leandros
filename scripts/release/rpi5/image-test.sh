#!/usr/bin/env bash
# Tests of the Raspberry Pi 5 release image tools with made-up parts: no build, no network, no root rights.
# Usage: scripts/release/rpi5/image-test.sh      (prints PASS/FAIL lines; exit 1 when one failed)
# Needs mkfs.vfat, mtools, python3. Without them the test fails: a machine that cannot run it proves nothing.
set -uo pipefail
# The release script refuses to run with some of these set, and a test machine may have them in its environment.
for v in $(compgen -e | grep -E '^(LEANDROS|RPI5|KMOD)_'); do unset "$v"; done

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REL="$(cd "$HERE/.." && pwd)"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
bad=0
ok() { echo "PASS $1"; }
no() { echo "FAIL $1${2:+: $2}"; bad=$((bad + 1)); }
expect_pass() { local n="$1"; shift; if "$@" > "$T/out" 2>&1; then ok "$n"; else no "$n" "$(grep -m3 '^FAIL\|Error\|error' "$T/out" | tr '\n' ' ')"; fi; }
# expect_fail NAME 'text the output must have' cmd...
expect_fail() { local n="$1" want="$2"; shift 2; if "$@" > "$T/out" 2>&1; then no "$n" "passed, must fail"; elif grep -q -- "$want" "$T/out"; then ok "$n"; else no "$n" "failed without '$want': $(tail -2 "$T/out" | tr '\n' ' ')"; fi; }

for t in mkfs.vfat mcopy mmd mdir mtype python3; do command -v "$t" >/dev/null || { echo "FAIL tools: $t not found"; exit 1; }; done

# made-up parts
python3 - "$T" <<'EOF'
import hashlib, os, struct, sys
t = sys.argv[1]
def blob(seed, n):
    out = b""; i = 0
    while len(out) < n:
        out += hashlib.sha256(b"%s%d" % (seed, i)).digest(); i += 1
    return out[:n]
open(t + "/kernel.bin", "wb").write(b"\x1f\x20\x03\xd5" + blob(b"k", 3 << 20))
name = b"bin/init\0"
hdr = b"070701" + b"%08X" * 13 % (1, 0o100755, 0, 0, 1, 0, 4, 0, 0, 0, 0, len(name), 0)
open(t + "/initrd.cpio", "wb").write(hdr + name + b"\0" * 3 + b"init" + b"TRAILER!!!\0")
def root(path, extra=b""):
    sb = bytearray(1024)
    struct.pack_into("<I", sb, 0, 0xF2F52010)
    struct.pack_into("<I", sb, 16, 12)
    struct.pack_into("<Q", sb, 36, 16384)
    sb[124:124 + 26] = "leandros-root".encode("utf-16-le")
    with open(path, "wb") as f:
        f.truncate(64 << 20)
        f.seek(1024); f.write(sb)
        f.seek(8 << 20); f.write(extra)
root(t + "/root.img")
root(t + "/root-pem.img", b"-----BEGIN OPENSSH PRIVATE KEY-----\n" + b"b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n")
root(t + "/root-const.img", b"-----BEGIN OPENSSH PRIVATE KEY-----\0-----END OPENSSH PRIVATE KEY-----\0")   # a program's text, no key
root(t + "/root-oldpem.img", b"-----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIPAKWV7+pZe9c5EubMNfAEKWRQtP/MvlO9HehwHmJssNoAoGCCqGSM49\n")   # an unknown key
root(t + "/root-testkey.img", b"-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIH4WeqmZGZQlSY/8H85ZZimVd26h6I68gFNyBvyh3Vcy\n-----END PRIVATE KEY-----\n")   # a published test vector in gnutls, on the list
root(t + "/root-pw.img", b"\nroot:$6$rounds=5000$lnd0rootsalt0000$" + b"A" * 86 + b":20000:0:99999:7:::\n")
root(t + "/root-path.img", b"/home/somebody/.cargo/registry/src/x.rs")
os.makedirs(t + "/boot/overlays"); os.makedirs(t + "/boot/licences")
for n in ("bcm2712-rpi-5-b.dtb", "overlays/overlay_map.dtb", "overlays/bcm2712d0.dtbo"):
    open(t + "/boot/" + n, "wb").write(b"\xd0\x0d\xfe\xed" + blob(n.encode(), 2000))
open(t + "/boot/licences/COPYING.linux", "w").write("GNU GENERAL PUBLIC LICENSE Version 2\n")
open(t + "/boot/THIRD-PARTY.md", "w").write("# third party\n")
with open(t + "/lock", "w") as f:
    for n in ("bcm2712-rpi-5-b.dtb", "overlays/overlay_map.dtb", "overlays/bcm2712d0.dtbo", "licences/COPYING.linux"):
        f.write("%s %s https://example.invalid/%s\n" % (hashlib.sha256(open(t + "/boot/" + n, "rb").read()).hexdigest(), n, n))
with open(t + "/manifest", "w") as f:
    for i in range(200):
        f.write("%064x 100644 0 0 10 /usr/share/doc/f%d\n" % (i, i))
    f.write("%064x 100644 0 0 10 /lib/firmware/brcm/cyw43455-sdio.bin\n%064x 100644 0 0 10 /lib/firmware/LICENCE.cypress\n" % (1, 2))
    f.write("%064x 100644 0 0 0 /var/log/sshd.log\n" % 3)
EOF
cp "$HERE/config.txt" "$T/boot/config.txt"

mk() { # <out> <root image> <cmdline> [boot dir]
    python3 "$HERE/mkimage.py" --out "$1" --version 0.0.0-test --kernel "$T/kernel.bin" --initrd "$T/initrd.cpio" \
        --root "$2" --boot-dir "${4:-$T/boot}" --cmdline "$3" --epoch 1767000000 --boot-mib 64
}
chk() { python3 "$HERE/check-image.py" "$@" --no-fsck; }
GOOD="root=LABEL=leandros-root"

expect_pass mkimage_builds mk "$T/a.img" "$T/root.img" "$GOOD"
expect_pass mkimage_builds_again mk "$T/b.img" "$T/root.img" "$GOOD"
if cmp -s "$T/a.img" "$T/b.img"; then ok mkimage_same_inputs_same_image; else no mkimage_same_inputs_same_image "the two images differ"; fi
expect_pass check_accepts_good_image chk "$T/a.img" --lock "$T/lock" --kernel "$T/kernel.bin" --initrd "$T/initrd.cpio" --root "$T/root.img" \
    --manifest "$T/manifest" --forbid /home/somebody
n=$(grep -c '^PASS' "$T/out"); [[ "$n" -ge 30 ]] && ok "check_ran_${n}_checks" || no check_count "only $n checks ran"

# what must be refused
expect_fail mkimage_refuses_missing_devicetree "bcm2712d0.dtbo is missing" bash -c "cp -r '$T/boot' '$T/boot2' && rm '$T/boot2/overlays/bcm2712d0.dtbo' && python3 '$HERE/mkimage.py' --out '$T/x.img' --version t --kernel '$T/kernel.bin' --initrd '$T/initrd.cpio' --root '$T/root.img' --boot-dir '$T/boot2' --cmdline '$GOOD' --boot-mib 64"
expect_fail mkimage_refuses_non_f2fs_root "not an f2fs image" python3 "$HERE/mkimage.py" --out "$T/x.img" --version t --kernel "$T/kernel.bin" --initrd "$T/initrd.cpio" --root "$T/kernel.bin" --boot-dir "$T/boot" --cmdline "$GOOD" --boot-mib 64

cp -r "$T/boot" "$T/boot-key"; mkdir "$T/boot-key/leandros"; echo "ssh-ed25519 AAAA someone" > "$T/boot-key/leandros/authorized_keys"
mk "$T/key.img" "$T/root.img" "$GOOD" "$T/boot-key" >/dev/null 2>&1
expect_fail check_refuses_key_on_boot_partition "FAIL boot_no_other_file" chk "$T/key.img"
cp -r "$T/boot" "$T/boot-fw"; echo blob > "$T/boot-fw/start4.elf"
mk "$T/fw.img" "$T/root.img" "$GOOD" "$T/boot-fw" >/dev/null 2>&1
expect_fail check_refuses_unlisted_firmware_blob "FAIL boot_no_other_file" chk "$T/fw.img"
cp -r "$T/boot" "$T/boot-dtb"; printf '\xd0\x0d\xfe\xedother' > "$T/boot-dtb/bcm2712-rpi-5-b.dtb"
mk "$T/dtb.img" "$T/root.img" "$GOOD" "$T/boot-dtb" >/dev/null 2>&1
expect_fail check_refuses_devicetree_off_its_pin "FAIL boot_pin_bcm2712-rpi-5-b.dtb" chk "$T/dtb.img" --lock "$T/lock"
mk "$T/dev.img" "$T/root.img" "root=/dev/mmcblk0p2" >/dev/null 2>&1
expect_fail check_refuses_root_not_by_label "FAIL boot_cmdline_root_by_label" chk "$T/dev.img"
mk "$T/vm.img" "$T/root.img" "$GOOD leandros.vmimage=1" >/dev/null 2>&1
expect_fail check_refuses_vm_mark "FAIL boot_cmdline_not_a_vm_image" chk "$T/vm.img"
mk "$T/pem.img" "$T/root-pem.img" "$GOOD" >/dev/null 2>&1
expect_fail check_refuses_private_key "FAIL private_no_unknown_private_key: 1: OPENSSH" chk "$T/pem.img"
mk "$T/const.img" "$T/root-const.img" "$GOOD" >/dev/null 2>&1
expect_pass check_accepts_key_marker_without_body chk "$T/const.img"
mk "$T/oldpem.img" "$T/root-oldpem.img" "$GOOD" >/dev/null 2>&1
expect_fail check_refuses_old_format_key "FAIL private_no_unknown_private_key: 1: EC" chk "$T/oldpem.img"
mk "$T/testkey.img" "$T/root-testkey.img" "$GOOD" >/dev/null 2>&1
expect_pass check_accepts_listed_test_key chk "$T/testkey.img"
grep -q "known test keys: 1 in gnutls" "$T/out" && ok check_names_listed_test_key || no check_names_listed_test_key
mk "$T/pw.img" "$T/root-pw.img" "$GOOD" >/dev/null 2>&1
expect_fail check_refuses_other_password "FAIL private_password_hashes" chk "$T/pw.img"
mk "$T/path.img" "$T/root-path.img" "$GOOD" >/dev/null 2>&1
expect_fail check_refuses_forbidden_text "FAIL private_text_absent" chk "$T/path.img" --forbid /home/somebody
expect_pass check_warn_text_does_not_fail chk "$T/path.img" --forbid-warn /home/somebody
for p in /etc/ssh/ssh_host_ed25519_key /etc/machine-id /etc/leandros/wifi.conf /root/.ssh/authorized_keys /var/lib/bluetooth/AA/BB/info /var/lib/dhcp6/duid; do
    { cat "$T/manifest"; printf '%064x 100600 0 0 10 %s\n' 9 "$p"; } > "$T/manifest-bad"
    expect_fail "check_refuses_${p//\//_}" "FAIL private_no_identity_or_credentials_file" chk "$T/a.img" --no-scan --manifest "$T/manifest-bad"
done
{ cat "$T/manifest"; printf '%064x 100644 0 0 99 /var/log/messages\n' 9; } > "$T/manifest-bad"
expect_fail check_refuses_filled_log "FAIL private_logs_empty" chk "$T/a.img" --no-scan --manifest "$T/manifest-bad"
grep -v LICENCE.cypress "$T/manifest" > "$T/manifest-bad"
expect_fail check_refuses_firmware_without_licence_text "FAIL licence_text_for_lib_firmware_brcm" chk "$T/a.img" --no-scan --manifest "$T/manifest-bad"
python3 -c 'import sys; f = open(sys.argv[1], "r+b"); f.seek(446 + 16 + 4); f.write(b"\x05")' "$T/a.img"
expect_fail check_refuses_wrong_partition_type "FAIL table_p2_linux_behind_p1" chk "$T/a.img" --no-scan

# the pinned fetch: a cached file that is not the pinned one is refused and removed (no network: the cache is filled by hand)
mkdir -p "$T/cache"; sum=$(python3 -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$T/boot/licences/COPYING.linux")
echo "$sum licences/COPYING.linux https://example.invalid/x" > "$T/lock1"
cp "$T/boot/licences/COPYING.linux" "$T/cache/$sum"
LEANDROS_RPI5_BOOT_CACHE="$T/cache" expect_pass fetch_takes_pinned_file "$HERE/fetch-boot-files.sh" "$T/dest" "$T/lock1"
echo tampered > "$T/cache/$sum"
LEANDROS_RPI5_BOOT_CACHE="$T/cache" expect_fail fetch_refuses_file_off_its_pin "the pin is $sum" "$HERE/fetch-boot-files.sh" "$T/dest2" "$T/lock1"
[[ ! -e "$T/cache/$sum" ]] && ok fetch_removes_refused_file || no fetch_removes_refused_file
echo "$sum ../escape https://example.invalid/x" > "$T/lock2"
LEANDROS_RPI5_BOOT_CACHE="$T/cache" expect_fail fetch_refuses_path_outside "bad path" "$HERE/fetch-boot-files.sh" "$T/dest3" "$T/lock2"

# the release script refuses what would put private things into the image, before it builds anything
LEANDROS_WIFI_CONF=/nonexistent expect_fail release_refuses_wifi_credentials "LEANDROS_WIFI_CONF is set" "$REL/rpi5-image.sh" --version 1 --out "$T/o"
LEANDROS_AUTHORIZED_KEYS=/nonexistent expect_fail release_refuses_ssh_keys "LEANDROS_AUTHORIZED_KEYS is set" "$REL/rpi5-image.sh" --version 1 --out "$T/o"
RPI5_USBROOT=1 expect_fail release_refuses_other_kernel_profile "RPI5_USBROOT is set" "$REL/rpi5-image.sh" --version 1 --out "$T/o"
expect_fail release_refuses_bad_version "version V is required" "$REL/rpi5-image.sh" --version "a b" --out "$T/o"

# the list of third-party files names exactly the pinned files: every hash of the two locks, and no other
python3 - "$REL" > "$T/out" 2>&1 <<'EOF' && ok third_party_list_matches_the_locks || no third_party_list_matches_the_locks "$(tail -3 "$T/out" | tr '\n' ' ')"
import os, re, sys
rel = sys.argv[1]
tree = os.path.dirname(os.path.dirname(rel))
doc = open(os.path.join(rel, "THIRD-PARTY.md")).read()
m = re.search(r"^## Raspberry Pi 5 image\n(.*?)(?=^## |\Z)", doc, re.S | re.M)
assert m, "no '## Raspberry Pi 5 image' section"
sec = m.group(1)
want = {}
for line in open(os.path.join(rel, "rpi5/boot-files.lock")):
    f = line.split()
    if len(f) == 3 and not f[0].startswith("#"):
        want[f[0]] = f[1]
for line in open(os.path.join(tree, "ports/alpine/firmware.lock")):
    f = line.split()
    if f[:2] == ["file", "aarch64"]:
        want[f[3]] = f[2]
    if f[:1] == ["lic"] and f[2] in ("LICENCE.cypress", "LICENCE.broadcom_bcm43xx", "WHENCE"):
        want[f[3]] = f[2]
have = set(re.findall(r"\b[0-9a-f]{64}\b", sec))
missing = {n for h, n in want.items() if h not in have}
extra = have - set(want)
assert not missing, "not listed with their current sha256: %s" % sorted(missing)
assert not extra, "sha256 in the list that no lock has: %s" % sorted(extra)
EOF

echo "image-test: $bad failed"
[[ $bad -eq 0 ]]
