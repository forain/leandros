#!/usr/bin/env python3
"""f2fstailtest.py [aarch64|x86_64] -- a checkpoint when memory, a write or a read of its tables fails.

Linux takes the newest checkpoint pack only if its footer (the pack's last block) matches the commit block, and loads the
summaries of the open segments from the tail. A commit that lands on a stale tail makes Linux fall back to the older pack
with newer NAT/SIT blocks, or use stale summaries: a damaged volume. Each case has a 64 MiB volume of its own:
`f2fstest tailinj` fills it in rounds, then the last checkpoint (umount, or syncfs and then a killed machine) runs with
one failure injected through /proc/sys/vm/failnth:
  f2fstail    a buffer of the snapshot cannot be allocated (1: the tail, 2: the journal index): the emergency commit must
              write a full tail
  f2fswb, blkbatch  the lists of the write batch cannot grow, in a checkpoint of over 1200 journaled blocks ("big"): it
              must be written in parts. On an NVMe disk: only a device that queues writes gets a batch
  f2fstailio  (boot with f2fs.cpfail=2, every commit is an emergency one) a write of a tail block fails: that commit must
              not land when the retry fails too ("N+": the N-th and every later write; 1 is a summary, 7 the footer), and
              must be whole when the retry works
  f2fsmeta    a read of a SIT block fails while the checkpoint is built (512 MiB: five SIT blocks; the clean ones are dropped
              first). What it could not read looks free, so nothing may be written: the operation fails and the volume
              stays at the state before. coldtrim: the read fails in the search for free blocks of an FITRIM on a disk
              that really discards; no file may lose a block
Then real Linux checks a copy: fsck.f2fs clean, and after a mount every file is there with the right content: the state
after the last round if the operation said it succeeded, else that or the state before it. umount(2) does not report a
failed last write (nor does it on Linux): there the kernel log must, and the volume may be at the state before. Site
"none" is the control.
"""
import hashlib
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fstail" if caller else "f2fstail"
sys.path.insert(0, HERE)
import driver  # noqa: E402
import hostclean  # noqa: E402
import imgclone  # noqa: E402
import linuxtool  # noqa: E402
linuxtool.install_infra_hook()

ROUNDS, FILES, BLOCKS, BIG = 5, 40, 3, 2400   # userland/f2fstest/src/tailinj.rs
BOOTS = [
    ("mm.failinj=1 nvme.rw=1", [("none", 0, "umount"), ("none", 0, "sync"), ("f2fstail", 1, "umount"), ("f2fstail", 1, "sync"),
                      ("f2fstail", 2, "umount"), ("f2fstail", 2, "bigsync"), ("f2fswb", "1+", "bigumount"), ("f2fswb", "8+", "bigsync"),
                      ("blkbatch", "1+", "bigsync")]),
    ("mm.failinj=1 f2fs.cpfail=2", [("none", 0, "umount"), ("f2fstailio", 7, "umount"), ("f2fstailio", 1, "sync"),
                                    ("f2fstailio", "1+", "umount"), ("f2fstailio", "7+", "umount"),
                                    ("f2fstailio", "1+", "sync"), ("f2fstailio", "7+", "sync"),
                                    ("f2fsmeta", 1, "coldsync")]),
    ("mm.failinj=1", [("none", 0, "coldsync"), ("f2fsmeta", 1, "coldsync"), ("f2fsmeta", 2, "coldsync"), ("f2fsmeta", 4, "coldsync"),
                      ("f2fsmeta", "1+", "coldumount")]),
    ("mm.failinj=1", [("none", 0, "coldtrim"), ("f2fsmeta", "1+", "coldtrim")]),
]


def state(rounds, big):
    """{name: "mode md5"} after the first `rounds` rounds."""
    files = {}
    if big:
        empty = hashlib.md5(b"").hexdigest()
        files = {f"e{i:04}": f"{600 if rounds == ROUNDS and i % 2 == 0 else 644} {empty}" for i in range(BIG)}
    for r in range(rounds):
        for i in range(0, FILES, 3) if r else ():
            del files[f"f{r - 1}_{i:02}"]
        for i in range(FILES):
            data = b"".join(bytes([(r * 31 + i * 7 + b * 3 + 1) & 0xff]) * 4096 for b in range(BLOCKS))
            files[f"f{r}_{i:02}"] = "644 " + hashlib.md5(data).hexdigest()
    return files


def set_label(img, label):
    raw = label.encode("utf-16-le")
    with open(img, "r+b") as f:
        for base in (0, 4096):
            f.seek(base + 1024 + 124)
            f.write(raw + bytes(1024 - len(raw)))


def linux_check(img, op_ok, big):
    """What Linux says about a copy of `img`: a list of problems."""
    copy = img + ".lx"
    subprocess.run(["cp", img, copy], check=True)
    try:
        bad = []
        r = linuxtool.run(["fsck.f2fs", "--dry-run", copy], [copy])
        if r.rc != 0:
            lines = [l.strip() for l in (r.stdout + r.stderr).splitlines() if re.search(r"ASSERT|Fail|FIX", l)]
            bad.append(f"fsck.f2fs rc {r.rc}: " + " | ".join(lines[:4])[:300])
        m = linuxtool.mount_run(copy, "f2fs", 'cd /mnt/t && for f in $(find . -type f); do echo "SUM $f $(stat -c %a $f) $(md5sum < $f)"; done', writable=True)
        if "LT_MOUNT_OK" not in m.stdout:
            return bad + ["Linux cannot mount it: " + m.kernel_log[-200:]]
        got = {n: s for n, s in re.findall(r"^SUM \./(\S+) (\d+ [0-9a-f]{32})", m.stdout, re.M)}
        new, old = state(ROUNDS, big), state(ROUNDS - 1, big)
        if got != new and (op_ok or got != old):
            miss = sorted(set(new) - set(got))
            wrong = sorted(n for n in got if got[n] != new.get(n))
            bad.append(f"Linux sees {len(got)} files, {len(miss)} missing {miss[:3]}, {len(wrong)} wrong or stale {wrong[:3]}")
        return bad
    finally:
        os.unlink(copy)


def main():
    arch = next((a for a in sys.argv[1:] if a in ("aarch64", "x86_64")), os.environ.get("LEANDROS_TEST_ARCH", "aarch64"))
    out = f"/tmp/f2fstail-{arch}{('-' + caller) if caller else ''}"
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    hostclean.track(out, glob="/tmp/f2fstail-*")
    fails, names, failed = 0, [], []
    base_extra = os.environ.get("LEANDROS_QEMU_EXTRA", "")
    for b, (cmdline, cases) in enumerate(BOOTS):
        extra, imgs = base_extra, []
        for c in range(len(cases)):
            img = os.path.join(out, f"b{b}c{c}.img")
            subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "512M" if "cold" in cases[c][2] else "64M"],
                           check=True, stdout=subprocess.DEVNULL)
            set_label(img, f"tail{b}{c}")
            if cases[c][0] in ("f2fswb", "blkbatch"):
                pci = f"nvme,drive=tl{c},serial=tail{c}"
            else:
                pci = f"virtio-blk-pci,drive=tl{c}" + (",disable-legacy=on" if arch == "aarch64" else "")
            extra += f" -drive if=none,id=tl{c},format=raw,discard=unmap,file={img} -device {pci}"
            imgs.append(img)
        os.environ["LEANDROS_QEMU_EXTRA"] = extra.strip()
        boot = os.path.join(out, "boot.img")
        if os.path.exists(boot):
            os.unlink(boot)
        imgclone.clone_file(os.path.join(REPO, f"leandros-limine-{arch}.img"), boot)
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot, cmdline], check=True, stdout=subprocess.DEVNULL)
        os.environ["LEANDROS_DISK_IMAGE"] = boot
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * driver.wait_scale(arch)))
        res = []
        logged = {}
        # The volumes left mounted last: a later umount's work must not hide what a syncfs case left on its disk.
        for c, (site, n, op) in sorted(enumerate(cases), key=lambda e: e[1][2].endswith("sync")):
            d = f"/mnt/t{c}"
            o = driver.serial_run(f"mkdir -p {d} && mount -t f2fs LABEL=tail{b}{c} {d} && /bin/f2fstest tailinj {d} {site} {n} {op}",
                                  timeout=300 * driver.wait_scale(arch), arch=arch)["output"]
            with open(driver.SERIAL_FULL_LOG, errors="replace") as f:
                logged[c] = len(driver.full_log_pieces(f.read(), "unmount: umount checkpoint failed")) - 1 - sum(logged.values())
            m = re.search(r"TAILINJ op=(\w+) fired=(\d+)", o)
            res.append((c, m, o))
        why = driver.hard_kill()
        if why:
            fails += 1
            names.append("hard kill")
            failed.append("FAIL " + why)
            print(failed[-1], flush=True)
        for c, m, o in res:
            site, n, op = cases[c]
            if not m:
                bad = ["the guest part did not finish: " + o[-300:]]
            else:
                io_fails = site == "f2fsmeta" or site == "f2fstailio" and str(n).endswith("+")
                lost = io_fails and op.endswith("umount")
                bad = linux_check(imgs[c], (m.group(1) == "ok" and not lost) or op == "coldtrim", op.startswith("big"))
                if logged[c] != int(lost):
                    bad.append(f"{logged[c]} failed umount checkpoints in the kernel log, want {int(lost)}")
                if n and m.group(2) == "0":
                    bad.append("the failure was not injected")
                if m.group(1) != ("failed" if io_fails and not lost else "ok"):
                    bad.append(f"the operation said {m.group(1)}")
            fails += bool(bad)
            names += [f"{site}/{n}/{op}"] if bad else []
            # Failures again at the end: the harness shows only the last lines.
            line = (f"tail {site} n={n} {op}{' (emergency commits)' if 'cpfail' in BOOTS[b][0] else ''}: {'FAIL ' + '; '.join(bad) if bad else 'PASS'}"
                    + (f" ({m.group(0)})" if m else ""))
            print(line, flush=True)
            if bad:
                failed.append(line)
    print("\n".join(failed))
    print("F2FSTAIL: " + ("PASS" if not fails else f"FAIL {fails}: " + " ".join(names)))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
