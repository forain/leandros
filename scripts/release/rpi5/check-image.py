#!/usr/bin/env python3
"""Check a Raspberry Pi 5 release image without a board: structure, boot files, root file system, private data.

  check-image.py IMG --variant usb|sd-text|sd-desktop [--lock boot-files.lock] [--kernel F] [--initrd F] [--root F] [--manifest F.files]
                     [--forbid TEXT ...] [--forbid-warn TEXT ...] [--no-fsck] [--no-scan]

IMG is the raw image (not the .xz). Prints one `PASS name` or `FAIL name: why` line per check and exits 1
when one failed. What each group proves:

  table     MBR: p1 FAT32 (0x0c, active) at 1 MiB, p2 Linux (0x83) directly behind it, both inside the file,
            no third partition
  boot      p1 is FAT32 labelled RPI5BOOT; the files the firmware reads are there and say what the kernel
            expects (flat kernel at 0x200000, initrd at 0x10000000, root by f2fs label on a card, by partition on a stick); the pinned files have
            the sha256 of --lock; kernel.img/initrd.cpio equal --kernel/--initrd; nothing else is on p1
            (no key, no GPU firmware blob, no file that is not on the list)
  root      p2 holds f2fs, labelled leandros-root (the kernel writes only to a card whose root has that
            label), not longer than the partition; equal to --root; fsck.f2fs finds nothing
  private   with --manifest (the file list LEANDROS_IMAGE_STRICT=1 writes): no ssh host key, machine id,
            DHCPv6 identifier, Bluetooth bond, Wi-Fi credentials, authorized_keys or filled log
            is in the root; the Wi-Fi/Bluetooth firmware has its licence text beside it.
            Scan of every byte of the image: each password hash is the published default of its account
            (root/root, leandro/leandro) with the fixed salt, no private key in PEM form except the published
            test vectors of packaged libraries that known-test-keys.txt lists by hash, and none of
            the --forbid texts (the builder's home folder, checkout path, host name). --forbid-warn
            texts are counted and shown but do not fail.

  variant   with --manifest. sd-text: no graphical program, library or data is in the root, the programs of a text
            system are. sd-desktop: the desktop is there. usb: the desktop, the installer and live-setup are there
            and no account has a password. An installed system (sd-*) has no live-setup, and its command line
            has no leandros.live.

The scan reads the raw blocks, so it finds a text only where the file system stored it in one piece and
uncompressed; that is how the image builder writes every file.
"""
import argparse
import hashlib
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile

SECTOR = 512
MIB = 1 << 20
F2FS_MAGIC = 0xF2F52010
ROOT_LABEL = "leandros-root"
# Everything that may be on p1. A file outside this list fails the check.
BOOT_ALLOWED = {"config.txt", "cmdline.txt", "kernel.img", "initrd.cpio", "bcm2712-rpi-5-b.dtb",
                "overlays/overlay_map.dtb", "overlays/bcm2712d0.dtbo", "licences/copying.linux",
                "licences/licence.cypress", "licences/readme.txt", "third-party.md", "readme.txt"}
BOOT_REQUIRED = ("config.txt", "cmdline.txt", "kernel.img", "initrd.cpio", "bcm2712-rpi-5-b.dtb",
                 "overlays/overlay_map.dtb", "overlays/bcm2712d0.dtbo", "licences/copying.linux", "third-party.md")
# Root paths that belong to one machine or one person (the installer's identity list, userland/leandros-install/src/identity.rs,
# and what the image builder can be told to stage).
PRIVATE_EXACT = {"/etc/machine-id", "/var/lib/dbus/machine-id", "/var/lib/dhcp6/duid", "/var/lib/dhcp6/duid.tmp",
                 "/etc/leandros/wifi.conf", "/etc/wpa_supplicant/wpa_supplicant.conf"}
PRIVATE_RE = [r"^/etc/ssh/ssh_host_", r"^/var/lib/bluetooth/.", r"/\.ssh/(authorized_keys|id_[a-z0-9_]+|known_hosts)",
              r"^/etc/NetworkManager/system-connections/.", r"^/etc/netctl/.", r"^/var/lib/netctl/.", r"^/var/lib/iwd/.",
              r"/\.bash_history$", r"/\.claude(/|\.json$)", r"/\.netrc$", r"/\.git-credentials$",
              r"^/(etc|root|home|var)/.*\.key$", r"^/etc/ssl/private/."]
DEFAULT_PASSWORDS = {"root": "root", "leandro": "leandro"}
# Files the image builder stages when a developer's machine has them and that may not be passed on (or where that is unclear).
NOT_REDISTRIBUTABLE_RE = [r"^/captcomm\.zip$", r"\.wad$", r"^/[^/]+\.(tar|oci)$", r"/roms/"]
FIRMWARE_LICENCES = {"/lib/firmware/brcm/": "/lib/firmware/LICENCE.cypress"}

VARIANTS = ("usb", "sd-text", "sd-desktop")
LIVE_SETUP = "/usr/lib/leandros/live-setup"
BINDIRS = ("/bin/", "/sbin/", "/usr/bin/", "/usr/sbin/")
# A name without / is a program in one of BINDIRS.
INSTALLER = ["leandros-install", "leandros-installer", "/usr/share/applications/com.leandros.Installer.desktop"]
DESKTOP = ["cosmic-comp", "cosmic-session", "cosmic-greeter", "greetd", "firefox"]
# What a text system must have.
TEXT_NEEDS = ["sh", "login", "sshd", "apk", "sudo", "passwd", "netctl", "podman", "tailscale", "aplay",
              "/etc/leandros/ask-new-password", "/etc/fstab", "/etc/passwd", "/etc/apk/world"]
# What it must not have. The list is written apart from scripts/release/text-profile.txt: it checks that one's result.
GRAPHICAL_RE = [r"/lib(wayland|EGL|GL|GLES|gbm|vulkan|xkbcommon|gtk|gdk|X11|xcb|cairo|pango|seat|input|gallium|LLVM|Qt)[^/]*\.so",
                r"/bin/(cosmic|greetd|firefox|mame|doom|mpv|gst-|Xwayland)", r"^/usr/lib/(dri|gbm|firefox|gstreamer)",
                r"^/usr/share/(applications|icons|fonts|wayland-sessions|xdg-desktop-portal|vulkan|cosmic|backgrounds)/.",
                r"^/etc/(greetd|cosmic|firefox|fonts)/", r"^/etc/xdg/autostart/.", r"\.desktop$"]

results = []


def check(name, ok, why=""):
    results.append(bool(ok))
    print("%s %s%s" % ("PASS" if ok else "FAIL", name, "" if ok or not why else ": " + why), flush=True)
    return bool(ok)


def sha256_file(path, off=0, length=None):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        f.seek(off)
        left = length
        while left is None or left > 0:
            b = f.read(4 * MIB if left is None else min(4 * MIB, left))
            if not b:
                break
            h.update(b)
            if left is not None:
                left -= len(b)
    return h.hexdigest()


def sha512_crypt(password, salt, rounds):
    """sha512-crypt ($6$), as crypt(3) does it; returns the hash field only."""
    pw, sl = password.encode(), salt.encode()[:16]
    H = lambda b: hashlib.sha512(b).digest()
    b = H(pw + sl + pw)
    a = hashlib.sha512(pw + sl)
    a.update((b * (len(pw) // 64 + 1))[:len(pw)])
    i = len(pw)
    while i:
        a.update(b if i & 1 else pw)
        i >>= 1
    a = a.digest()
    dp = H(pw * len(pw))
    p = (dp * (len(pw) // 64 + 1))[:len(pw)]
    ds = H(sl * (16 + a[0]))
    s = (ds * (len(sl) // 64 + 1))[:len(sl)]
    c = a
    for r in range(rounds):
        h = hashlib.sha512(p if r & 1 else c)
        if r % 3:
            h.update(s)
        if r % 7:
            h.update(p)
        h.update(c if r & 1 else p)
        c = h.digest()
    tab = "./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
    out = ""
    order = [(0, 21, 42), (22, 43, 1), (44, 2, 23), (3, 24, 45), (25, 46, 4), (47, 5, 26), (6, 27, 48), (28, 49, 7),
             (50, 8, 29), (9, 30, 51), (31, 52, 10), (53, 11, 32), (12, 33, 54), (34, 55, 13), (56, 14, 35), (15, 36, 57),
             (37, 58, 16), (59, 17, 38), (18, 39, 60), (40, 61, 19), (62, 20, 41)]
    for x, y, z in order:
        v = c[x] << 16 | c[y] << 8 | c[z]
        for _ in range(4):
            out += tab[v & 63]
            v >>= 6
    v = c[63]
    for _ in range(2):
        out += tab[v & 63]
        v >>= 6
    return out


def mtools(args, img, off):
    env = dict(os.environ, MTOOLS_SKIP_CHECK="1", TZ="UTC")
    return subprocess.run([args[0], "-i", "%s@@%d" % (img, off)] + args[1:], env=env, capture_output=True)


def fat_list(img, off):
    """-> {lower-case path: size} of every file on the FAT volume, or None."""
    r = mtools(["mdir", "-/", "-b", "-a"], img, off)
    if r.returncode:
        return None
    out = {}
    for line in r.stdout.decode(errors="replace").splitlines():
        p = line.strip()
        if not p.startswith("::/") or p.endswith("/"):
            continue
        out[p[3:].lower()] = p[3:]
    return out


def fat_read(img, off, path):
    r = mtools(["mtype", "::/" + path], img, off)
    return r.stdout if r.returncode == 0 else None


def read_lock(path):
    pins = {}
    for line in open(path):
        f = line.split()
        if len(f) == 3 and not f[0].startswith("#"):
            pins[f[1].lower()] = f[0]
    return pins


def check_table(img, size):
    with open(img, "rb") as f:
        mbr = f.read(SECTOR)
    if not check("table_mbr_signature", len(mbr) == SECTOR and mbr[510:512] == b"\x55\xaa"):
        return None
    ent = [struct.unpack("<B3sB3sII", mbr[446 + 16 * i:462 + 16 * i]) for i in range(4)]
    (a1, _, t1, _, s1, l1), (a2, _, t2, _, s2, l2) = ent[0], ent[1]
    check("table_p1_fat32_active_at_1mib", t1 == 0x0C and a1 == 0x80 and s1 * SECTOR == MIB and l1 > 0,
          "type %#x active %#x start %d" % (t1, a1, s1))
    check("table_p2_linux_behind_p1", t2 == 0x83 and a2 == 0 and s2 == s1 + l1 and l2 > 0, "type %#x start %d" % (t2, s2))
    check("table_no_other_partition", all(e[2] == 0 and e[5] == 0 for e in ent[2:]))
    check("table_partitions_inside_image", (s2 + l2) * SECTOR <= size, "p2 ends at %d, image has %d" % ((s2 + l2) * SECTOR, size))
    check("table_image_ends_with_p2", (s2 + l2) * SECTOR == size, "%d bytes behind p2" % (size - (s2 + l2) * SECTOR))
    check("table_disk_signature_set", mbr[440:444] != b"\0\0\0\0")
    return s1 * SECTOR, l1 * SECTOR, s2 * SECTOR, l2 * SECTOR


def check_boot(img, off, a):
    with open(img, "rb") as f:
        f.seek(off)
        bs = f.read(SECTOR)
    check("boot_fat32_label", bs[82:90] == b"FAT32   " and bs[71:82].rstrip() == b"RPI5BOOT", repr(bs[71:90]))
    files = fat_list(img, off)
    if not check("boot_listing", files is not None, "mdir cannot read p1"):
        return
    missing = [p for p in BOOT_REQUIRED if p not in files]
    check("boot_required_files", not missing, "missing " + " ".join(missing))
    extra = sorted(set(files) - BOOT_ALLOWED)
    check("boot_no_other_file", not extra, "not on the list: " + " ".join(extra))
    data = {p: fat_read(img, off, files[p]) for p in files if p in BOOT_ALLOWED}
    cfg = (data.get("config.txt") or b"").decode(errors="replace")
    live = [l.split("#")[0].strip() for l in cfg.splitlines()]
    for want in ("arm_64bit=1", "kernel=kernel.img", "kernel_address=0x200000", "initramfs initrd.cpio 0x10000000"):
        check("boot_config_" + re.sub(r"\W+", "_", want), want in live)
    bad = [l for l in live if re.match(r"(device_tree|os_prefix|cmdline|include|start_file|fixup_file)\b", l)]
    check("boot_config_names_no_other_file", not bad, "; ".join(bad))
    cmd = (data.get("cmdline.txt") or b"").decode(errors="replace").strip()
    roots = [t for t in cmd.split() if t.startswith("root=")]
    if a.variant == "usb":
        # A LeandrOS card in the slot has the same f2fs label: the stick names its own partition.
        with open(img, "rb") as f:
            f.seek(440)
            want = "root=PARTUUID=%08x-02" % struct.unpack("<I", f.read(4))[0]
        check("boot_cmdline_root_is_this_stick", "\n" not in cmd and roots == [want], "%r, want %s" % (cmd[:120], want))
        check("boot_cmdline_live_session", "leandros.live=1" in cmd.split(), repr(cmd[:120]))
    else:
        check("boot_cmdline_root_by_label", "\n" not in cmd and roots == ["root=LABEL=" + ROOT_LABEL], repr(cmd[:120]))
        check("boot_cmdline_no_live_session", "leandros.live" not in cmd, repr(cmd[:120]))
    check("boot_cmdline_not_a_vm_image", not any(t.startswith("leandros.vmimage=") for t in cmd.split()))
    secret = [t for t in cmd.split() if re.match(r"(wifi|psk|ssid|password|pass|key|token|leandros\.remote)[^=]*=", t, re.I)]
    check("boot_cmdline_no_credentials", not secret, "has " + " ".join(t.split("=")[0] for t in secret))
    for p in ("bcm2712-rpi-5-b.dtb", "overlays/overlay_map.dtb", "overlays/bcm2712d0.dtbo"):
        check("boot_devicetree_magic_" + os.path.basename(p), (data.get(p) or b"")[:4] == b"\xd0\x0d\xfe\xed")
    ird = data.get("initrd.cpio") or b""
    check("boot_initrd_cpio_with_init", ird[:6] in (b"070701", b"070702") and b"bin/init\0" in ird, "%d bytes" % len(ird))
    k = data.get("kernel.img") or b""
    check("boot_kernel_flat_image", len(k) > MIB and k[:4] != b"\x7fELF", "%d bytes, starts %r" % (len(k), k[:4]))
    if a.lock:
        for p, want in sorted(read_lock(a.lock).items()):
            got = hashlib.sha256(data.get(p) or b"").hexdigest()
            check("boot_pin_" + p, p in data and got == want, "sha256 %s, pin %s" % (got, want))
    for name, path, key in (("kernel", a.kernel, "kernel.img"), ("initrd", a.initrd, "initrd.cpio")):
        if path:
            check("boot_%s_is_the_built_one" % name, hashlib.sha256(data.get(key) or b"").hexdigest() == sha256_file(path))


def check_root(img, off, length, a):
    with open(img, "rb") as f:
        f.seek(off + 1024)
        sb = f.read(1024)
    magic = struct.unpack_from("<I", sb, 0)[0]
    if not check("root_f2fs_magic", magic == F2FS_MAGIC, "%#x" % magic):
        return
    log_bs = struct.unpack_from("<I", sb, 16)[0]
    blocks = struct.unpack_from("<Q", sb, 36)[0]
    label = sb[124:124 + 2 * 64].decode("utf-16-le", errors="replace").split("\0")[0]
    check("root_label", label == ROOT_LABEL, repr(label))
    fs = blocks << log_bs if 9 <= log_bs <= 16 else 0
    check("root_fs_fits_partition", 0 < fs <= length, "file system %d bytes, partition %d" % (fs, length))
    print("  root: f2fs %d MiB in a partition of %d MiB, uuid %s" % (fs >> 20, length >> 20, sb[108:124].hex()))
    if a.root:
        n = os.path.getsize(a.root)
        check("root_is_the_built_one", n <= length and sha256_file(img, off, n) == sha256_file(a.root))
    if a.no_fsck:
        return
    if not shutil.which("fsck.f2fs"):
        check("root_fsck", False, "fsck.f2fs not found (package f2fs-tools); --no-fsck leaves this check out")
        return
    with tempfile.TemporaryDirectory(dir=os.path.dirname(os.path.abspath(img))) as td:
        part = a.root
        if not part:
            part = os.path.join(td, "p2")
            with open(img, "rb") as s, open(part, "wb") as d:
                d.truncate(length)
                s.seek(off)
                pos = 0
                while pos < length:
                    b = s.read(min(4 * MIB, length - pos))
                    if not b:
                        break
                    if b.count(0) != len(b):
                        d.seek(pos)
                        d.write(b)
                    pos += len(b)
        r = subprocess.run(["fsck.f2fs", "--dry-run", "-f", part], capture_output=True, text=True, errors="replace")
        out = r.stdout + r.stderr
        bad = [l for l in out.splitlines() if re.search(r"\[FAIL\]|\[ASSERT\]|Fail$", l)]
        check("root_fsck", r.returncode == 0 and not bad, "exit %d; %s" % (r.returncode, "; ".join(bad[:4]) or out.strip()[-300:]))


def check_variant(paths, variant):
    """What the root of this variant has and lacks."""
    has = lambda w: w in paths if w[0] == "/" else any(d + w in paths for d in BINDIRS)
    lacks = lambda want: [w for w in want if not has(w)]
    if variant == "sd-text":
        hits = sorted(p for p in paths if any(re.search(r, p) for r in GRAPHICAL_RE))
        check("variant_text_nothing_graphical", not hits, "%d: %s" % (len(hits), " ".join(hits[:12])))
        check("variant_text_programs", not lacks(TEXT_NEEDS), "missing " + " ".join(lacks(TEXT_NEEDS)))
    else:
        check("variant_desktop_programs", not lacks(DESKTOP), "missing " + " ".join(lacks(DESKTOP)))
    if variant == "usb":
        check("variant_live_setup", LIVE_SETUP in paths, LIVE_SETUP + " is not in the root")
        check("variant_installer", not lacks(INSTALLER), "missing " + " ".join(lacks(INSTALLER)))
    else:
        check("variant_no_live_setup", LIVE_SETUP not in paths, LIVE_SETUP + " is in an installed system")


def check_manifest(path, variant):
    paths = {}
    for line in open(path, errors="replace"):
        f = line.rstrip("\n").split(None, 5)
        if len(f) == 6 and f[5].startswith("/") and f[0] != "-":
            paths[f[5]] = int(f[4]) if f[4].isdigit() else 0
    if not check("private_manifest_read", len(paths) > 100, "%d paths in %s" % (len(paths), path)):
        return
    check_variant(paths, variant)
    hits = sorted(p for p in paths if p in PRIVATE_EXACT or any(re.search(r, p) for r in PRIVATE_RE))
    check("private_no_identity_or_credentials_file", not hits, " ".join(hits[:12]))
    nonfree = sorted(p for p in paths if any(re.search(r, p, re.I) for r in NOT_REDISTRIBUTABLE_RE))
    check("licence_no_file_that_may_not_be_passed_on", not nonfree, " ".join(nonfree[:8]))
    fw = sorted(p for p in paths if p.startswith("/lib/firmware/") and not p.startswith("/lib/firmware/brcm/")
                and p not in ("/lib/firmware/LICENCE.cypress", "/lib/firmware/LICENCE.broadcom_bcm43xx", "/lib/firmware/WHENCE"))
    check("licence_no_firmware_outside_the_list", not fw, " ".join(fw[:8]))
    logs = sorted(p for p, n in paths.items() if p.startswith("/var/log/") and n > 0)
    check("private_logs_empty", not logs, " ".join(logs[:8]))
    homes = sorted(p for p in paths if re.match(r"^/home/[^/]+/.", p) or re.match(r"^/root/.", p))
    print("  files below /root and /home/*: %d%s" % (len(homes), "".join("\n    " + p for p in homes[:40])))
    for prefix, lic in FIRMWARE_LICENCES.items():
        if any(p.startswith(prefix) for p in paths):
            check("licence_text_for_" + prefix.strip("/").replace("/", "_"), lic in paths, lic + " is not in the root")


def scan(img, forbid, warn, variant):
    """One pass over the raw bytes."""
    pats = {"shadow": re.compile(rb"(?:^|[\n\0])([a-z_][a-z0-9_-]{0,31}):\$(\d[a-z]?)\$(?:rounds=(\d+)\$)?([./0-9A-Za-z]{1,16})\$([./0-9A-Za-z]{22,86}):"),
            "pem": re.compile(rb"-----BEGIN (?:([A-Z0-9]+) )?PRIVATE KEY-----\r?\n?(?=[A-Za-z0-9+/=]{40})")}
    texts = {t: t.encode() for t in list(forbid) + list(warn) if t}
    found = {"shadow": {}, "pem": {}}
    counts = {t: 0 for t in texts}
    first = {}
    keep = 8192
    with open(img, "rb") as f:
        pos = 0
        tail = b""
        while True:
            b = f.read(16 * MIB)
            if not b:
                break
            if b.count(0) == len(b):
                pos += len(b)
                tail = b""
                continue
            buf = tail + b
            base = pos - len(tail)
            for m in pats["shadow"].finditer(buf):
                found["shadow"][(m.group(1), m.group(2), m.group(3), m.group(4), m.group(5))] = base + m.start()
            for m in pats["pem"].finditer(buf):
                end = buf.find(b"-----END", m.end(), m.end() + keep)
                body = b"".join(buf[m.end():end].split()) if end >= 0 else b""
                # a key cut by the end of this buffer is seen again, whole, in the tail of the next one
                found["pem"][base + m.start()] = ((m.group(1) or b"PKCS8").decode(), hashlib.sha256(body).hexdigest())
            for t, tb in texts.items():
                i = buf.find(tb, max(0, len(tail) - len(tb) + 1))
                while i >= 0:
                    counts[t] += 1
                    if t not in first:
                        s = buf[max(0, i - 60):i + len(tb) + 80]
                        first[t] = (base + i, re.sub(rb"[^\x20-\x7e]", b".", s).decode())
                    i = buf.find(tb, i + 1)
            pos += len(b)
            tail = buf[-keep:]
    # passwords
    bad = []
    seen = set()
    for (user, kind, rounds, salt, digest), at in sorted(found["shadow"].items(), key=lambda x: x[1]):
        u = user.decode()
        seen.add(u)
        pw = DEFAULT_PASSWORDS.get(u)
        if pw is None or kind != b"6":
            bad.append("%s (at byte %d): not an account with a published default" % (u, at))
        elif sha512_crypt(pw, salt.decode(), int(rounds or 5000)) != digest.decode():
            bad.append("%s (at byte %d): the hash is not the one of the published default password" % (u, at))
    check("private_password_hashes_are_the_published_defaults", not bad, "; ".join(bad[:5]))
    if variant == "usb":
        check("private_live_accounts_have_no_password", not seen, "hash of " + " ".join(sorted(seen)))
    print("  password hashes found for: %s" % (" ".join(sorted(seen)) or "nobody"))
    # Packaged crypto libraries carry private keys as self-test vectors: those are known by hash, any other key fails.
    known = {}
    for line in open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "known-test-keys.txt")):
        f = line.split(None, 2)
        if len(f) == 3 and not line.startswith("#"):
            known[f[0]] = f[2].strip()
    pem = sorted(found["pem"].items())
    bad = ["%s at byte %d (%s)" % (kind, at, digest) for at, (kind, digest) in pem if digest not in known]
    check("private_no_unknown_private_key", not bad, "%d: %s" % (len(bad), "; ".join(bad[:12])))
    where = [known[digest] for _, (_, digest) in pem if digest in known]
    for w in sorted(set(where)):
        print("  known test keys: %d in %s" % (where.count(w), w))
    for t in forbid:
        if t:
            check("private_text_absent[%s]" % t, counts[t] == 0, "%d times, first at byte %d: %s" % ((counts[t],) + first.get(t, (0, ""))))
    for t in warn:
        if t:
            print("  note: %r is in the image %d times%s" % (t, counts[t], "" if t not in first else ", first at byte %d: %s" % first[t]))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("image")
    ap.add_argument("--variant", required=True, choices=VARIANTS)
    ap.add_argument("--lock")
    ap.add_argument("--kernel")
    ap.add_argument("--initrd")
    ap.add_argument("--root")
    ap.add_argument("--manifest")
    ap.add_argument("--forbid", action="append", default=[])
    ap.add_argument("--forbid-warn", action="append", default=[])
    ap.add_argument("--no-fsck", action="store_true")
    ap.add_argument("--no-scan", action="store_true")
    a = ap.parse_args()
    for tool in ("mdir", "mtype"):
        if not shutil.which(tool):
            sys.exit("check-image: %s not found (package mtools)" % tool)
    size = os.path.getsize(a.image)
    t = check_table(a.image, size)
    if t:
        boot_off, _, root_off, root_len = t
        check_boot(a.image, boot_off, a)
        check_root(a.image, root_off, root_len, a)
    if a.manifest:
        check_manifest(a.manifest, a.variant)
    if not a.no_scan:
        scan(a.image, a.forbid, a.forbid_warn, a.variant)
    bad = results.count(False)
    print("check-image: %d checks, %d failed" % (len(results), bad))
    sys.exit(1 if bad else 0)


main()
