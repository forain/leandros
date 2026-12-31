#!/usr/bin/env python3
"""sdcardtest - the build whose disk is an SD card (`drivers/src/sdhci_blk.rs`), on QEMU's emulated Raspberry Pi 4.

The Pi 5 has the same block layer, but no emulator. A private `--raspi4b` variant of the tree is booted from a card with a partition
table and the root file system in partition 2, as on a real one. The variant has sdhci.discard=1 built in, which is off by default.
  ready    the controller loses one Buffer Ready bit (sdhci.fail=ready): the read without DMA goes on by the buffer level
  status   the card reports an error after one write (sdhci.fail=status): the write is done again, and it is not counted against the DMA
  loop     file systems are mounted from loop devices (`fpostest -M`; it was EOPNOTSUPP), and a loop device loses its file (`fpostest -L`)
  discard  FITRIM under writes (`fpostest -t`), and the mount option `discard` on the root (`fpostest -T`). QEMU writes over what the card
           is told to erase, so a wrong block shows in the files these read back
  own      the card is /dev/vdb and, as a whole, /dev/mmcblk0, which is written only through a window (`fpostest -C`), and there not
           over the home partition
  home     partition 4 of the own card, a volume labelled leandros-home, is /dev/vdd and mounted as /home; what is written stays
  foreign  a second boot with the card of another system and no root: `fpostest` is `init` and sees that the card is read-only until root
           opens it (BLKROSET), as an installer started from another disk does, and that its partition can then be mounted
  whole    no panic, no failed discard; the partition table and what is outside the partition are as they were
With `mod` the driver is the module `sdhci` (CONFIG_SDHCI=m), loaded from the initrd before the root is mounted;
it has no discard and cannot open a foreign card for writing, so the two `discard` checks and `foreign` are left out.
Always emulated (TCG), so it takes long. Not in the default list.
Usage: sdcardtest.py [aarch64] [mod]
"""
import glob
import os
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
VAR = f"{REPO}-sdvar-aarch64-{os.getpid()}"
SELF_BOOTS = True
MOD = "mod" in sys.argv[1:]
ARGS = [a for a in sys.argv[1:] if a != "mod"]
START, MIB = 8192, 1 << 20   # first sector of the root partition
AT, MARK = 2 * MIB, b"\x5a" * 65536   # userland/fpostest/src/card.rs
CARD = 16 << 30              # QEMU takes only powers of two, and above 2 GiB the card is addressed by sector
HOME_LEN = (2 << 30) // 512  # partition 4, in sectors; 4 MiB are free on both sides of it
HOME = CARD // 512 - START - HOME_LEN
ROOT_LEN = HOME - 2 * START
OUTSIDE = (MIB, (HOME - START) * 512, HOME * 512 - 65536, CARD - START * 512, CARD - MIB)
fails = []


def check(name, ok, detail=""):
    print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
    if not ok:
        fails.append(name)


def build():
    # As kmodsuitetest: the real checkout (REPO is a view of links in a shard), and no old kernel in the copy.
    src = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))
    os.makedirs(VAR, exist_ok=True)
    ents = [os.path.join(src, n) for n in sorted(os.listdir(src)) if n != "logs" and not n.startswith(".busy")]
    r = subprocess.run(["cp", "-a", "--reflink=auto", *ents, VAR + "/"], capture_output=True, text=True, errors="replace")
    if r.returncode:
        print("FAIL: cp of tree: " + r.stderr[-300:])
        return False
    if os.path.realpath(os.path.join(VAR, "target")) != os.path.join(VAR, "target"):
        print("FAIL: variant tree shares its target dir with another tree")
        return False
    for stale in glob.glob(os.path.join(VAR, "target", "final-aarch64", "kernel*")):
        os.unlink(stale)
    if os.path.exists(os.path.join(VAR, ".config")):
        os.unlink(os.path.join(VAR, ".config"))
    if MOD:
        with open(os.path.join(VAR, ".config"), "w") as f:
            f.write("CONFIG_MODULES=y\nCONFIG_SDHCI=m\nCONFIG_BOARD_RASPI4B=y\n")
    env = dict(os.environ, KMOD_ONLY="1", LEANDROS_SDHCI_KNOBS="sdhci.discard=1 sdhci.fail=ready sdhci.fail=status", LEANDROS_RUN_ID=f"{rid}-var")
    for k in ("KMOD_TEST", "KMOD_EXTRA", "KMOD_BOARD", "LEANDROS_KCONFIG"):
        env.pop(k, None)
    log = os.path.join(VAR, "build.log")
    with open(log, "w") as lg:
        r = subprocess.run(["./scripts/build-all.sh", "--arch", "aarch64", "--raspi4b"], cwd=VAR, env=env, stdout=lg, stderr=subprocess.STDOUT)
    if r.returncode:
        with open(log, errors="replace") as f:
            print(f"FAIL: variant build rc={r.returncode}\n" + "".join(f.readlines()[-25:]))
        return False
    # The program that is `init` in the second boot: a test shard has the images of the build, not its programs.
    r = subprocess.run(["./userland/fpostest/build.sh", "aarch64"], cwd=VAR, env=env, capture_output=True, text=True, errors="replace")
    if r.returncode:
        print(f"FAIL: fpostest build rc={r.returncode}\n" + r.stderr[-2000:])
        return False
    return True


def mbr():
    t = bytearray(512)
    t[440:444] = b"SDCT"
    for i, first, n in ((1, START, ROOT_LEN), (3, HOME, HOME_LEN)):
        e = 446 + 16 * i
        t[e + 4] = 0x83
        t[e + 8:e + 12] = first.to_bytes(4, "little")
        t[e + 12:e + 16] = n.to_bytes(4, "little")
    t[510:512] = b"\x55\xaa"
    return bytes(t)


def put_image(c, img, first):
    at, zero = first * 512, bytes(MIB)
    with open(img, "rb") as r:
        while b := r.read(MIB):
            if b != zero[:len(b)]:
                c.seek(at)
                c.write(b)
            at += len(b)


def make_card(root, card):
    """`root`, an f2fs volume, as partition 2, and a new home volume as partition 4. A pattern outside of them, where nobody may write."""
    if os.path.getsize(root) > ROOT_LEN * 512:
        sys.exit("FAIL: the root image does not fit on the card")
    home = card + ".home"
    subprocess.run([sys.executable, os.path.join(VAR, "scripts/mkfs-f2fs-home.py"), "create", home, "--size", "2G"], check=True, stdout=subprocess.DEVNULL)
    with open(card, "wb") as c:
        c.truncate(CARD)
        c.write(mbr())
        for at in OUTSIDE:
            c.seek(at)
            c.write(b"\xa5" * 65536)
        put_image(c, root, START)
        put_image(c, home, HOME)
    os.unlink(home)


def marked(card):
    with open(card, "rb") as c:
        c.seek(AT - 4096)
        return c.read(4096 + 65536 + 4096) == bytes(4096) + MARK + bytes(4096)


def make_foreign(card):
    """The same card with another label: not LeandrOS's own. And without the mark."""
    old, new = "leandros-root".encode("utf-16le"), "another-linux".encode("utf-16le")
    with open(card, "r+b") as c:
        c.seek(AT)
        c.write(bytes(len(MARK)))
        n = 0
        for block in range(2):
            c.seek(START * 512 + block * 4096)
            b = c.read(4096)
            n += b.count(old)
            c.seek(START * 512 + block * 4096)
            c.write(b.replace(old, new))
    return n == 2


def foreign(d, card):
    prog = os.path.join(VAR, "userland/fpostest/target/aarch64-unknown-linux-musl/release/fpostest")
    if not make_foreign(card):
        check("the card of another system is made", False)
        return
    top = os.path.join(VAR, "initrd-foreign")
    for n in ("bin", "mnt"):
        os.makedirs(os.path.join(top, n))
    shutil.copy(prog, os.path.join(top, "bin/init"))
    subprocess.run([sys.executable, os.path.join(VAR, "scripts/mkinitrd.py"), top, os.path.join(VAR, "initrd-aarch64.cpio")], check=True)
    log, end = "", time.time() + 1200
    try:
        d("start", "aarch64", "raspi4b", timeout=900)   # there is no prompt to wait for
        while time.time() < end and not re.search(r"CARDTEST: |KERNEL PANIC", log):
            time.sleep(5)
            with open(f"/tmp/leandros-{rid}-var-serial-full.log", errors="replace") as f:
                log = f.read()
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
    for l in log.splitlines():
        if re.search(r"card foreign|CARDTEST|\[sdhci\] (whole )?card|\[BLK\]|PANIC|panicked", l):
            print("    | " + l, flush=True)
    check("a card of another system is read-only until root opens it", "CARDTEST: PASS" in log and "FAIL" not in log)
    check("the kernel says so", "[sdhci] card of another system: read-only as /dev/mmcblk0" in log)
    check("what was written is on the card", marked(card))


def outside_kept(card):
    with open(card, "rb") as c:
        head = c.read(512)
        around = [c.seek(at) and c.read(65536) for at in OUTSIDE]
    return head == mbr() and all(b == b"\xa5" * 65536 for b in around)


def main():
    if (ARGS[0] if ARGS else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")) != "aarch64":
        print("FAIL: only aarch64 has this machine")
        return 1
    q = subprocess.run(["qemu-system-aarch64", "-machine", "help"], capture_output=True, text=True, errors="replace")
    if not re.search(r"^raspi4b\s", q.stdout, re.M):
        print("sdcardtest: SKIP (this QEMU has no raspi4b)")
        return 0
    import vartree
    vartree.guard(VAR, REPO, "aarch64", keep=False)
    if not build():
        return 1
    card = os.path.join(VAR, "card.img")
    make_card(os.path.realpath(os.path.join(VAR, "f2fs-data0-aarch64.img")) if not os.environ.get("LEANDROS_ROOT_IMAGE") else os.environ["LEANDROS_ROOT_IMAGE"], card)
    env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-var", LEANDROS_ROOT_IMAGE=card)
    env.pop("LEANDROS_QEMU_EXTRA", None)
    drv = [sys.executable, os.path.join(VAR, ".claude/skills/run-leandros/driver.py")]

    def d(*a, timeout):
        p = subprocess.run(drv + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=VAR)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to):
        o = d("run", f"{cmd}; echo SDCT_RC=$?", str(to), timeout=to + 120)[1]
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        print("    | " + o.strip().replace("\n", "\n    | ")[-3000:], flush=True)
        return re.search(r"SDCT_RC=0\s*$", o, re.M) is not None, o

    try:
        # The start gives up on the prompt after some minutes and leaves the guest running; the login waits longer.
        rc, out = d("start", "aarch64", "raspi4b", timeout=600)
        rc, out2 = d("login", "root", "root", "900", timeout=1100)
        if rc:
            print("FAIL: boot or login\n" + out[-1500:] + out2[-600:])
            return 1
        ok, o = run("dmesg | grep -a 'sdhci. ' | while read -r l; do echo \"D: $l\"; done; grep ' / ' /proc/mounts", 120)
        dmesg = o
        check("the root file system is in partition 2 of the card", "partition 2, labelled leandros-root" in o)
        check("the card may be told about free blocks", "[sdhci] discard: on" in o)
        if MOD:
            check("the driver is the module", re.search(r"^sdhci \d+ ", run("cat /proc/modules", 60)[1], re.M) is not None)
        o = run("cat /proc/leandros_sd", 60)[1]
        check("a read without DMA survives a lost Buffer Ready bit", "a Buffer Ready bit is thrown away" in dmesg and " pio_lost_ready=1" in o)
        ok = run("dd if=/dev/urandom of=/root/sdS bs=1M count=8 && a=$(sha256sum </root/sdS) && sync && echo 3 >/proc/sys/vm/drop_caches && b=$(sha256sum </root/sdS) && [ \"$a\" = \"$b\" ]", 300)[0]
        o = run("cat /proc/leandros_sd; dmesg | grep -a 'sdhci. ' | while read -r l; do echo \"D: $l\"; done; rm -f /root/sdS", 120)[1]
        check("a write the card reports an error for is done again", ok and "the card reports an error after a write" in o
              and re.search(r"multi-block write .* card status 0x[0-9a-f]+\), (is done again without DMA|single-sector redo ok)", o)
              and " card_errors=1" in o and " dma_fails=0 " in o and " flush_fails=0 " in o)
        ok, o = run("test -b /dev/vdb && test -b /dev/mmcblk0 && test -b /dev/mmcblk0p2; r=$?; cat /proc/partitions; test $r = 0", 60)
        check("the card is in the list of disks", ok)
        ok, o = run("grep '^/dev/vdd /home f2fs rw' /proc/mounts && dd if=/dev/urandom of=/home/sdH bs=1M count=8 && a=$(sha256sum </home/sdH) && sync"
                    " && echo 3 >/proc/sys/vm/drop_caches && b=$(sha256sum </home/sdH) && [ \"$a\" = \"$b\" ] && rm /home/sdH", 300)
        check("the home partition of the own card is /home", ok)
        check("the own card is written only through a window", run("/bin/fpostest -C /dev/mmcblk0", 300)[0])
        run("mkdir -p /root/sdL /root/sdM /root/sdT /tmp/sdL /tmp/sdM", 60)
        check("file systems on loop devices", run("/bin/fpostest -M /root/sdM /tmp/sdM", 1200)[0])
        check("a loop device loses its file", run("/bin/fpostest -L /root/sdL /tmp/sdL", 1200)[0])
        if not MOD:  # the module has no discard (docs/servers/filesystems.md: "with the built-in driver")
            check("fstrim under writes", run("/bin/fpostest -t /root/sdT", 1200)[0])
            check("mount option discard on the root", run("mount -o remount,discard / && /bin/fpostest -T /root/sdT", 1200)[0])
        run("sync", 120)
    finally:
        log = ""
        try:
            log = d("log", timeout=60)[1]
            with open(f"/tmp/leandros-{rid}-var-serial-full.log", errors="replace") as f:
                log += f.read()
        except (OSError, subprocess.TimeoutExpired):
            pass
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
    bad = [l for l in log.splitlines() if re.search(r"KERNEL PANIC|Data abort|discard failed|option discard: switched off", l)]
    check("no panic and no failed discard in the console log", bool(log) and not bad, "; ".join(bad[:3])[:300])
    check("nothing outside the partition and the window was written", outside_kept(card) and marked(card))
    if not MOD:  # the module cannot open a card of another system for writing
        foreign(d, card)
        check("nothing else was written on the card of another system", outside_kept(card))
    return 1 if fails else 0


if __name__ == "__main__":
    rc = main()
    if rc:
        for n in fails:
            print(f"FAIL sdcard: {n}")
    elif not fails:
        print("sdcardtest: done")
    sys.exit(rc)
