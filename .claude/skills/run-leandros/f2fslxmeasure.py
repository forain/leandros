#!/usr/bin/env python3
"""f2fslxmeasure.py [aarch64|x86_64] [--rounds N | --minutes M] [--size 1G] [--prep MIB] [--keep]

What the mount option `lxcp` of f2fs (checkpoints in Linux's form) costs: two new volumes in one guest, one with the option and one
without, get the same work in turn (`f2fstest lxbench`; which one is first changes every round). A measurement, not a regression test:
it fails only when the work or the check of a volume fails.

  prep     both volumes get --prep MiB of files with holes between them (default 300), so they are not empty
  rounds   N times (default 7), or until M minutes are over: small files with fsync, replace by rename, sqlite-like transactions,
           one large file, untar, git-like checkout, checkpoints with 1 and with 200 changed files, the longest wait of another process
           during such checkpoints (stall), a tree deleted
  read     after a new mount: the large file and the newest tree
  image    after QEMU: fsck-f2fs.py, empty segments, how full the others are, pieces of the large file

Per phase: the median of both and of on/off per round, with the quartiles; blocks and flushes per round do not depend on the load of the
machine. With --minutes 60 the last third of the rounds stands beside the first: what ageing does.
"""
import importlib.util
import json
import os
import re
import statistics
import subprocess
import sys
import time

import hostclean

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = os.path.join(HERE, "driver.py")
FORMS = ("nolxcp", "lxcp")
LINE = re.compile(r"LXB (\w+) ops=(\d+) us=(\d+) writes=(\d+) blocks=(\d+) flushes=(\d+)")


def label(img, text):
    name = text.encode("utf-16-le")
    with open(img, "r+b") as f:
        for base in (0, 4096):
            f.seek(base + 1024 + 124)
            f.write(name + bytes(1024 - len(name)))


def image(path):
    """Segments of a volume by what is valid in them, and the pieces of its large file."""
    spec = importlib.util.spec_from_file_location("fsckf2fs", os.path.join(REPO, "scripts", "fsck-f2fs.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    v = m.Vol(path)
    used = [v.sit(s)[0] for s in range(v.seg_cnt_main)]
    part = [u for u in used if 0 < u < 512]
    f = m.Fsck(v)
    f.run()
    ino = next(c for n, c, _ in f.dir_children[v.root] if n == b"b")
    ino = next(c for n, c, _ in f.dir_children[ino] if n == b"seq0")
    blocks = [a for a in f.inodes[ino][3] if a]
    return {"segments": len(used), "empty": used.count(0), "full": used.count(512), "partly": len(part),
            "partly_filled": round(sum(part) / 512 / len(part), 3) if part else 0,
            "free_blocks_in_partly": sum(512 - u for u in part),
            "large_file_pieces": 1 + sum(1 for a, b in zip(blocks, blocks[1:]) if b != a + 1)}


def table(rows, title):
    """rows: {phase: {form: [(us, writes, blocks, flushes) per round]}}"""
    print(f"\n{title}\n{'phase':<10}{'off ms':>10}{'on ms':>10}{'on/off':>8}{'quartiles':>14}{'blocks off':>12}{'on':>9}{'flushes off':>13}{'on':>7}")
    res = {}
    for ph, r in rows.items():
        off, on = r["nolxcp"], r["lxcp"]
        n = min(len(off), len(on))
        if n == 0:
            continue
        ratio = sorted(on[k][0] / max(1, off[k][0]) for k in range(n))
        q = statistics.quantiles(ratio, n=4) if n > 1 else ratio * 3
        med = lambda x, k: statistics.median(y[k] for y in x)
        res[ph] = {"off_ms": round(med(off, 0) / 1000, 1), "on_ms": round(med(on, 0) / 1000, 1), "ratio": round(statistics.median(ratio), 3),
                   "q1": round(q[0], 3), "q3": round(q[2], 3), "rounds": n, "blocks_off": med(off, 2), "blocks_on": med(on, 2),
                   "flushes_off": med(off, 3), "flushes_on": med(on, 3)}
        x = res[ph]
        print(f"{ph:<10}{x['off_ms']:>10}{x['on_ms']:>10}{x['ratio']:>8}{x['q1']:>7}{x['q3']:>7}{x['blocks_off']:>12.0f}{x['blocks_on']:>9.0f}"
              f"{x['flushes_off']:>13.0f}{x['flushes_on']:>7.0f}")
    return res


def main(argv):
    arch, rounds, minutes, size, prep, keep = os.environ.get("LEANDROS_TEST_ARCH", "x86_64"), 7, 0, "1G", 300, False
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in ("aarch64", "x86_64"):
            arch = a
        elif a == "--keep":
            keep = True
        elif a in ("--rounds", "--minutes", "--size", "--prep") and i + 1 < len(argv):
            i += 1
            if a == "--rounds":
                rounds = int(argv[i])
            elif a == "--minutes":
                minutes = int(argv[i])
            elif a == "--prep":
                prep = int(argv[i])
            else:
                size = argv[i]
        else:
            sys.exit(__doc__)
        i += 1
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    if caller:      # its guest holds the lock of the root image
        subprocess.run([sys.executable, DRV, "stop"], env=dict(os.environ, LEANDROS_RUN_ID=caller), capture_output=True, timeout=120)
    out = f"/tmp/f2fslxm-{arch}{('-' + caller) if caller else ''}"
    os.makedirs(out, exist_ok=True)
    hostclean.track(out, glob="/tmp/f2fslxm-*")
    env = dict(os.environ, LEANDROS_RUN_ID=f"{caller}-f2fslxm" if caller else "f2fslxm")
    imgs, extra = {}, []
    for form in FORMS:
        img = imgs[form] = os.path.join(out, form + ".img")
        if os.path.exists(img):
            os.unlink(img)
        subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", size],
                       check=True, stdout=subprocess.DEVNULL)
        label(img, "m-" + form)
        extra.append(f"-drive if=none,id={form}disk,format=raw,file={img} -device virtio-blk-pci,drive={form}disk"
                     + (",disable-legacy=on" if arch == "aarch64" else ""))
    env["LEANDROS_QEMU_EXTRA"] = " ".join([env.get("LEANDROS_QEMU_EXTRA", ""), *extra]).strip()

    def drv(*args, timeout=600):
        return subprocess.run([sys.executable, DRV, *args], env=env, capture_output=True, text=True, errors="replace", timeout=timeout)

    def run(cmd, timeout=900):
        r = drv("run", cmd, str(timeout), arch, timeout=timeout + 120)
        if r.returncode:
            print(f"--- {cmd}\n" + "\n".join(r.stdout.strip().splitlines()[-12:]), flush=True)
        return r.returncode == 0, r.stdout

    def end(ok, why=""):
        print(f"f2fslxmeasure: {'PASS' if ok else 'FAIL'} {why}".rstrip(), flush=True)
        return 0 if ok else 1

    def mount(form):
        return run(f"mkdir -p /mnt/{form} && mount -t f2fs -o {form} LABEL=m-{form} /mnt/{form} && mkdir -p /mnt/{form}/b", 60)[0]

    def forms():
        """Does /proc/mounts name the form each volume should have? (One that found no room to move its blocks gives the option up.)"""
        has = {}
        for m in re.finditer(r"^/dev/(\w+) /mnt/(\w+) f2fs (\S+)", run("cat /proc/mounts", 60)[1], re.M):
            disk[m.group(2)], has[m.group(2)] = m.group(1), m.group(3).split(",")
        return "lxcp" in has.get("lxcp", []) and "lxcp" not in has.get("nolxcp", ["lxcp"])

    rows, disk = {}, {}

    def bench(form, rest, timeout=900):
        ok, o = run(f"/bin/f2fstest lxbench /mnt/{form}/b {rest}", timeout)
        for ph, _, *n in LINE.findall(o):
            rows.setdefault(ph, {f: [] for f in FORMS})[form].append(tuple(map(int, n)))
        return ok and "LXB done" in o

    drv("stop", timeout=60)
    if drv("start", arch, timeout=600).returncode:
        return end(False, "the guest did not start")
    n = 0
    try:
        if drv("login", "root", "root", "180", timeout=400).returncode:
            return end(False, "no login")
        for form in FORMS:
            if not mount(form):
                return end(False, f"mount {form}")
        if not forms():
            return end(False, "a volume has not the form it was mounted with")
        for form in FORMS:
            if not bench(form, f"0 {disk[form]} prep {prep}", 1800):
                return end(False, f"prep {form}")
        t0 = time.time()
        while time.time() - t0 < minutes * 60 if minutes else n < rounds:
            for form in FORMS if n % 2 == 0 else FORMS[::-1]:
                if not bench(form, f"{n} {disk[form]}"):
                    return end(False, f"round {n} {form}")
            n += 1
            print(f"round {n}: {int(time.time() - t0)} s", flush=True)
        if not forms():
            return end(False, "a volume gave its form up during the rounds")
        for k in range(3):
            for form in FORMS if k % 2 == 0 else FORMS[::-1]:
                if not (run(f"umount /mnt/{form}", 120)[0] and mount(form) and bench(form, f"{n - 1} {disk[form]} read")):
                    return end(False, f"read {form}")
        for form in FORMS:
            if not run(f"umount /mnt/{form}", 120)[0]:
                return end(False, f"umount {form}")
    finally:
        drv("stop", timeout=120)

    res = {"arch": arch, "rounds": n, "all": table(rows, f"all {n} rounds ({arch}; median, on = lxcp)")}
    if n >= 9:
        k = n // 3
        work = {p: r for p, r in rows.items() if len(r["lxcp"]) >= n - 2}
        res["first"] = table({p: {f: r[f][:k] for f in FORMS} for p, r in work.items()}, f"first {k} rounds")
        res["last"] = table({p: {f: r[f][-k:] for f in FORMS} for p, r in work.items()}, f"last {k} rounds")
    ok = True
    for form in FORMS:
        fk = subprocess.run([sys.executable, os.path.join(REPO, "scripts", "fsck-f2fs.py"), imgs[form], "--strict-leaks", "--strict-links"],
                            capture_output=True, text=True, errors="replace", timeout=1200)
        ok &= fk.returncode == 0
        if fk.returncode:
            print(fk.stdout[-2000:])
        res[form] = image(imgs[form])
        print(f"{form}: fsck {'ok' if fk.returncode == 0 else 'FAILED'}; {res[form]}")
        if not keep:
            os.unlink(imgs[form])
    print("LXMEASURE " + json.dumps(res))
    return end(ok)


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
