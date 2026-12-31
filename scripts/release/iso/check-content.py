#!/usr/bin/env python3
"""Check what the PC release image carries: private data, build paths, firmware without a licence.

  check-content.py IMAGE.iso --files root.img.files --third-party THIRD-PARTY-pc.md [--forbid TEXT ...]

--files is the file list of the root volume (scripts/mkfs-f2fs-populated.py with LEANDROS_IMAGE_LIST=1). Prints one
PASS or FAIL line per check, exits 1 when one failed:

  identity   no host key, machine id, saved network, ssh or other personal key, credential file, filled log
  installer  the installer, its shortcut and the program that draws the desktop's icons are in the image
  licence    every file below /lib/firmware and in the font folders of the list is named with its sha256 in the list
             of third-party files, every file of that list is there, and nothing that may not be passed on is
             (NVIDIA's GSP firmware, WADs, ROMs)
  accounts   no password hash in the whole image: root and the user are locked
  keys       no private key in PEM form except the test vectors that known-test-keys.txt names
  texts      none of the --forbid texts (the builder's home folder, the checkout's path, the host name)

The last three read every byte of the image: the packer stores files whole and uncompressed.
"""
import argparse
import hashlib
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
MIB = 1 << 20
IDENTITY = [r"^/etc/machine-id$", r"^/var/lib/dbus/machine-id$", r"^/var/lib/dhcp6/duid", r"^/etc/leandros/wifi\.conf$",
            r"^/etc/wpa_supplicant/wpa_supplicant\.conf$", r"^/etc/ssh/ssh_host_", r"^/var/lib/bluetooth/.",
            r"/\.ssh/(authorized_keys|id_[a-z0-9_]+|known_hosts)", r"^/etc/NetworkManager/system-connections/.",
            r"^/var/lib/(netctl|iwd|tailscale)/.", r"/\.bash_history$", r"/\.claude(/|\.json$)", r"/\.netrc$",
            r"/\.git-credentials$", r"^/(etc|root|home|var)/.*\.key$", r"^/etc/ssl/private/."]
NOT_FOR_RELEASE = [r"^/lib/firmware/nvidia/", r"\.wad$", r"^/captcomm\.zip$", r"^/[^/]+\.(tar|oci)$", r"/roms/."]
# What "Install LeandrOS" on the live desktop needs: (what, the paths it may have, one is enough).
WANTED = [("cosmic-files-applet (draws the desktop's icons)", ("/usr/bin/cosmic-files-applet", "/bin/cosmic-files-applet")),
          ("the graphical installer", ("/bin/leandros-installer", "/usr/bin/leandros-installer")),
          ("the installer's shortcut", ("/usr/share/applications/com.leandros.Installer.desktop",)),
          ("the installer", ("/usr/sbin/leandros-install", "/bin/leandros-install")),
          ("live-setup", ("/usr/lib/leandros/live-setup",))]
SHADOW = re.compile(rb"(?:^|[\n\0])([a-z_][a-z0-9_-]{0,31}):\$(?:1|2[aby]|5|6|y|7)\$[./0-9A-Za-z$=,]{20,}:")
PEM = re.compile(rb"-----BEGIN (?:([A-Z0-9]+) )?PRIVATE KEY-----\r?\n?(?=[A-Za-z0-9+/=]{40})")
KEEP = 8192     # what a chunk hands to the next one, so that nothing is missed at the border

failed = 0


def check(name, bad):
    """`bad`: what is wrong, empty when the check holds."""
    global failed
    failed += bool(bad)
    more = f" (and {len(bad) - 12} more)" if len(bad) > 12 else ""
    print(f"FAIL {name}: {'; '.join(bad[:12])}{more}" if bad else f"PASS {name}", flush=True)


def matching(paths, patterns):
    return sorted(p for p in paths if any(re.search(r, p, re.I) for r in patterns))


def check_files(list_path, third_party):
    files = {}
    for line in open(list_path):
        sha, _mode, _uid, _gid, size, path = line.rstrip("\n").split("\t", 5)
        if sha != "-":
            files[path] = (sha, int(size))
    check("file list has a system in it", [] if len(files) > 1000 else [f"{len(files)} files"])
    check("installer: the live desktop can offer and start it",
          [f"{what} is missing" for what, paths in WANTED if not any(files.get(p, ("", 0))[1] for p in paths)])
    # An empty /etc/machine-id is the usual form of "none yet".
    check("identity: no file of one machine or person",
          [p for p in matching(files, IDENTITY) if files[p][1] > 0])
    check("identity: logs are empty", sorted(p for p in files if p.startswith("/var/log/") and files[p][1]))
    check("licence: nothing that may not be passed on", matching(files, NOT_FOR_RELEASE))
    listed = dict(re.findall(r"^\| `(/(?:lib/firmware|usr/share/fonts)/[^`]+)` .*?`([0-9a-f]{64})`", open(third_party).read(), re.M))
    folders = ("/lib/firmware/",) + tuple({os.path.dirname(p) + "/" for p in listed if p.startswith("/usr/share/fonts/")})
    shipped = {p: files[p][0] for p in files if p.startswith(folders)}
    check("licence: every firmware and font file is listed", sorted(p for p in shipped if p not in listed))
    check("licence: every listed file is shipped", sorted(p for p in listed if p not in shipped))
    check("licence: the files are the listed ones", sorted(p for p in shipped if listed.get(p, shipped[p]) != shipped[p]))


def scan(image, forbid):
    known = {}
    for line in open(os.path.join(HERE, "known-test-keys.txt")):
        f = line.split(None, 2)
        if len(f) == 3 and not line.startswith("#"):
            known[f[0]] = f[2].strip()
    accounts, keys, texts = set(), {}, {t: [] for t in forbid}
    with open(image, "rb") as f:
        pos, tail = 0, b""
        while b := f.read(16 * MIB):
            if b.count(0) == len(b):
                pos, tail = pos + len(b), b""
                continue
            buf, base = tail + b, pos - len(tail)
            accounts.update(m.group(1).decode() for m in SHADOW.finditer(buf))
            for m in PEM.finditer(buf):
                end = buf.find(b"-----END", m.end(), m.end() + KEEP)
                # A key cut by the end of this chunk is read again, whole, with the next one.
                body = b"".join(buf[m.end():end].split()) if end >= 0 else b""
                keys[base + m.start()] = ((m.group(1) or b"PKCS8").decode(), hashlib.sha256(body).hexdigest())
            for t, at in texts.items():
                # Only what ends in the new bytes: the rest was counted with the chunk before.
                i = buf.find(t.encode(), max(0, len(tail) - len(t.encode()) + 1))
                while i >= 0:
                    at.append(base + i)
                    i = buf.find(t.encode(), i + 1)
            pos, tail = pos + len(b), buf[-KEEP:]
    check("accounts: no password hash", sorted(accounts))
    check("keys: no private key but known test vectors",
          [f"{kind} at byte {at} sha256 {sha}" for at, (kind, sha) in sorted(keys.items()) if sha not in known])
    for t, at in texts.items():
        check(f"texts: {t!r} is not in the image", [f"byte {a}" for a in at])


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("image")
    ap.add_argument("--files", required=True)
    ap.add_argument("--third-party", required=True)
    ap.add_argument("--forbid", action="append", default=[])
    a = ap.parse_args()
    check_files(a.files, a.third_party)
    scan(a.image, [t for t in a.forbid if t])
    print(f"check-content: {'FAILED, ' + str(failed) if failed else 'no'} finding(s)")
    sys.exit(1 if failed else 0)


main()
