#!/usr/bin/env python3
"""Raw block-node write rate and unaligned-write correctness (lane/rawwrite).

One boot with an extra virtio-blk disk (64 MiB) and an extra NVMe namespace (48 MiB, nvme.rw=1). On each,
through the raw node (servers/vfs/src/block.rs disk_write):
  * aligned  dd bs=1M of 16 MiB          -> MB/s floor
  * unaligned dd bs=1M at byte offset 1000 (every 1 MiB write has a partial head and tail block) -> MB/s floor
  * small    dd bs=8k of 4 MiB at byte offset 1000 (every 8 KiB write: partial head, one block, partial tail)
  * the bytes before/after the unaligned span are untouched and the span reads back exactly.
The unaligned head/tail used to bounce one block at a time (a read and a write each); now head, body and tail go out
as one multi-block request. Floors are per bus (RW_FLOORS), well below the measured rates, and fail a regression to a
per-block loop.

Usage: LEANDROS_RUN_ID=<lane> python3 rawwritetest.py [aarch64|x86_64]
"""
import imgclone
import os, re, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MIB = 1024 * 1024
SECT = {"virtio": 131072, "nvme": 98304}   # 512 B sectors: tells the extra disks apart from the base ones
# MB/s floors per case; overridable: RAWWRITE_FLOOR_<BUS>_<ALIGNED|UNALIGNED>
# x86_64 KVM measured 2026-12-03: virtio 32-84 / 45-99 / 2.3 (old) 6.7 (fixed); nvme 570-640 / 246-307 / 10.2 (old) 17.5 (fixed).
# "small" separates the head/tail bounce from one span; aarch64 (TCG) floors are scaled by ARCH_SCALE.
RW_FLOORS = {"virtio": {"aligned": 15.0, "unaligned": 15.0, "small": 4.0},
             "nvme": {"aligned": 100.0, "unaligned": 100.0, "small": 13.0}}
ARCH_SCALE = {"x86_64": 1.0, "aarch64": 0.4}  # aarch64 TCG 2026-12-03: virtio 46-52 / 4.2, nvme 80-90 / 9.0 (3 runs differ ~2x)
OFF = 1000
N = 16


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def run(cmd, t="120"):
    return drv("run", cmd, t, timeout=int(t) + 60)[1]


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    imgv = os.path.join(REPO, f"rawwrite-{rid}-v.img")
    imgn = os.path.join(REPO, f"rawwrite-{rid}-n.img")
    boot = os.path.join(REPO, f"rawwrite-{rid}-boot.img")
    for f, s in ((imgv, SECT["virtio"]), (imgn, SECT["nvme"])):
        with open(f, "wb") as fh: fh.truncate(s * 512)
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    if subprocess.run([*imgclone.CPC, src, boot]).returncode != 0:
        import shutil; shutil.copyfile(src, boot)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot, "nvme.rw=1"],
                   check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot
    env["LEANDROS_QEMU_EXTRA"] = (
        f"-drive if=none,id=rwv,format=raw,file={imgv} -device virtio-blk-pci,drive=rwv,disable-legacy=on "
        f"-drive if=none,id=rwn,format=raw,file={imgn} -device nvme,id=rwc,serial=rawwrite0 "
        "-device nvme-ns,bus=rwc,drive=rwn,nsid=1")
    ok = True

    def check(cond, what, detail=""):
        nonlocal ok
        print(("ok   " if cond else "FAIL ") + what + ("" if cond else "  " + detail.strip()[-300:]))
        ok = ok and bool(cond)

    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-800:]); return 1
        rc, out = drv("login", "root", "root", "180", timeout=400, env=env)
        if rc != 0:
            print("FAIL: login\n" + out[-800:]); return 1
        run(f"dd if=/dev/urandom of=/tmp/p1 bs=1M count={N} iflag=fullblock 2>&1 | tail -1; "
            f"dd if=/dev/urandom of=/tmp/p2 bs=1M count={N} iflag=fullblock 2>&1 | tail -1; "
            f"cp /tmp/p1 /tmp/exp; dd if=/tmp/p2 of=/tmp/exp bs=1M oflag=seek_bytes seek={OFF} conv=notrunc 2>&1 | tail -1; "
            f"dd if=/tmp/p1 of=/tmp/exp bs=8k count=512 oflag=seek_bytes seek={OFF} conv=notrunc 2>&1 | tail -1; "
            "sha256sum /tmp/p1 /tmp/exp | cut -c1-16", "240")
        for bus, sect in SECT.items():
            node = run(f"for d in /sys/class/block/*; do [ \"$(cat $d/size)\" = {sect} ] && echo NODE=${{d##*/}}; done")
            m = re.search(r"NODE=(\w+)", node)
            if not m:
                check(False, f"{bus}: extra disk found", node); continue
            dev = "/dev/" + m.group(1)
            print(f"{bus}: {dev}")
            t = {}
            for case, cmd in (
                ("aligned", f"dd if=/tmp/p1 of={dev} bs=1M 2>&1 | tail -1"),
                ("unaligned", f"dd if=/tmp/p2 of={dev} bs=1M oflag=seek_bytes seek={OFF} 2>&1 | tail -1"),
                # 4 MiB in 8 KiB writes at offset 1000: each write is head + 1 block + tail (5 requests when the
                # head and tail bounce one block at a time, 3 as one span)
                ("small", f"dd if=/tmp/p1 of={dev} bs=8k count=512 oflag=seek_bytes seek={OFF} 2>&1 | tail -1"),
            ):
                out = run(f"s=$(date +%s%N); {cmd}; e=$(date +%s%N); echo MS=$(( (e - s) / 1000000 ))", "300")
                mm = re.search(r"MS=(\d+)", out)
                ms = int(mm.group(1)) if mm else 0
                mb = 4 if case == "small" else N
                t[case] = mb * 1000.0 / ms if ms else 0.0
                fl = float(os.environ.get(f"RAWWRITE_FLOOR_{bus.upper()}_{case.upper()}", RW_FLOORS[bus][case] * ARCH_SCALE[arch]))
                print(f"RATE {bus} {case}: {t[case]:.2f} MB/s ({ms} ms, floor {fl})")
                check(ms > 0 and t[case] >= fl, f"{bus} {case} write >= {fl} MB/s", out)
            # data: the aligned pass wrote p1, the unaligned pass p2 at OFF -> device == exp
            out = run(f"dd if={dev} bs=1M iflag=count_bytes,fullblock count={N * MIB + OFF} 2>/dev/null | sha256sum | cut -c1-16; sha256sum /tmp/exp | cut -c1-16")
            h = re.findall(r"^([0-9a-f]{16})", out, re.M)
            check(len(h) >= 2 and h[-1] == h[-2], f"{bus} bytes around and inside the unaligned span exact", out)
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        for f in (imgv, imgn, boot):
            try: os.unlink(f)
            except OSError: pass
    print("PASS rawwrite" if ok else "FAIL rawwrite")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
