#!/usr/bin/env python3
"""f2fsckpttest.py [aarch64|x86_64] [--n N] [--count-only|--cut-only] [--cut-mode plain|cfg] [--cpfsync [--cpfail 1|2]]

Atomic small writes on f2fs (lane f2fsckpt3), on a fresh 64 MiB volume attached as
an extra disk (run id `<caller>-f2fsckpt`).

  count  `f2fstest cfgpat` N atomic writes of each pattern (plain: temp file +
         fsync + rename + fsync(dir); cfg: cosmic-config's mkdir + create + fsync
         + rename + fsync(tmpdir) + fsync(dir) + rmdir); checkpoints taken are
         /proc/f2fsstat cp_total deltas. Gate: <= CP_MAX[pattern] * N + 4 (the
         slack covers an age/pressure checkpoint), so the cost cannot silently grow.
  cut    for each pattern and stage 1 (after the file's fsync), 2 (after the
         rename), 3 (after the last fsync returned): generation 1 is durable, the
         guest writes generation 2 and the machine is SIGKILLed at the stage.
         fsck of the crashed image must pass; after recovery c0 must be a whole
         generation 1 or 2 (stage 3: generation 2) and fsck must pass again.
--cut-mode M runs the cut cases of that pattern only (implies --cut-only); runtests schedules
count, cut plain and cut cfg as three commands (lane slowsplit), each on its own VM.
--cpfsync [--n N] (lane vblkchunk) concurrent fsyncs during checkpoints: a guest 40 MiB writer loop (pressure
         checkpoints) plus 4 loops that create file cpf/f<k>.<n> (content n), fsync it and print `ACK k n`; the
         host SIGKILLs the machine a few seconds in, fsck, and after recovery every acked file must exist whole.
--cpseq (lane cpseqfix) boots with `f2fs.cpfail=3` (every checkpoint snapshot AND the emergency commit fail, nothing is
         written): 4 dirty files are fsynced concurrently and once more afterwards; every fsync must fail (EIO), none
         may return 0. After a hard kill (cmdline back to no knob) any file whose fsync returned 0 must hold its data.
--rfnid (lane rfnat) roll-forward NAT owner: create f (1 block), sync; a 2000-block fsync'ed dd allocates
         an indirect node after the last checkpoint; the host SIGKILLs right after the ACK. After recovery
         (serial shows the roll-forward line) mount, umount; our fsck and Linux fsck.f2fs --dry-run must be clean.
--cpfail N (with --cpfsync, lane cpfail) boots with `f2fs.cpfail=N` (1: every 3rd checkpoint snapshot fails, 2: all fail,
         so every checkpoint goes through the emergency zero-copy commit); each iteration's serial log must show the
         armed knob and the fallback path (mode 1: `writing back under the lock`, mode 2: `emergency (zero-copy) commit`
         and no `checkpoint refused`). Same kill / fsck / remount / acked-files-whole checks.
Exit 0 iff everything passes."""
import os
import hostclean
import re
import shutil
import signal
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
LABEL = "f2fsckpt-test"
# Checkpoints per atomic write that the implementation may take (measured 2026-11-21).
CP_MAX = {"plain": float(os.environ.get("F2FSCKPT_PLAIN_MAX", "1")), "cfg": float(os.environ.get("F2FSCKPT_CFG_MAX", "2"))}

caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fsckpt" if caller else "f2fsckpt"
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
import driver  # noqa: E402
import imgclone  # noqa: E402
import linuxtool  # noqa: E402
linuxtool.install_infra_hook()


def relabel(img):
    name = LABEL.encode("utf-16-le")
    with open(img, "r+b") as f:
        for base in (0, 4096):
            f.seek(base + 1024 + 124)
            f.write(name + bytes(1024 - len(name)))


def fsck(img, strict_leaks):
    args = [sys.executable, os.path.join(REPO, "scripts", "fsck-f2fs.py"), img, "--strict-links"]
    if strict_leaks:
        args.append("--strict-leaks")
    r = subprocess.run(args, capture_output=True, text=True, errors="replace", timeout=600)
    tail = [l for l in r.stdout.splitlines() if l.startswith(("ERROR", "warning", "checkpoint", "fsck", "note"))]
    return r.returncode == 0, "\n    ".join(tail[-8:])


def linux_fsck(img):
    """Read-only Linux fsck.f2fs on the image: (clean, summary). The native tool, else a Linux VM (linuxtool);
    a tool or VM failure is an infrastructure error (exit 3), never a pass."""
    r = linuxtool.run(["fsck.f2fs", "--dry-run", img], [img], timeout=600)
    bad = [l for l in (r.stdout + r.stderr).splitlines() if "[ASSERT]" in l or "[Fail]" in l or "unreachable" in l]
    return r.returncode == 0 and not bad, "; ".join(bad[:6])


def main(argv):
    try:
        return _main(argv)
    finally:
        try:
            driver.cmd_stop()   # never leave the VM (and its image write locks) behind
        except Exception:  # noqa: BLE001
            pass


def _main(argv):
    arch = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    n, do_count, do_cut, do_cpf, do_rfn = 100, True, True, False, False
    do_cps = False
    cpfail = 0
    cut_modes = ("plain", "cfg")
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in ("aarch64", "x86_64"):
            arch = a
        elif a == "--n":
            n = int(argv[i + 1]); i += 1
        elif a == "--count-only":
            do_cut = False
        elif a == "--cut-only":
            do_count = False
        elif a == "--cpfsync":
            do_cpf = True; do_count = False; do_cut = False
        elif a == "--cpseq":
            do_cps = True; do_count = False; do_cut = False; cpfail = 3
        elif a == "--rfnid":
            do_rfn = True; do_count = False; do_cut = False
        elif a == "--cpfail":
            cpfail = int(argv[i + 1]); i += 1
            if cpfail not in (1, 2, 3):
                sys.exit(__doc__)
        elif a == "--cut-mode":
            cut_modes = (argv[i + 1],); do_count = False; i += 1
        else:
            sys.exit(__doc__)
        i += 1
    if caller:
        subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "stop"],
                       env=dict(os.environ, LEANDROS_RUN_ID=caller), capture_output=True, timeout=120)
    out = os.environ.get("F2FSCKPT_OUT", f"/tmp/f2fsckpt-{arch}{('-' + caller) if caller else ''}")
    os.makedirs(out, exist_ok=True)
    hostclean.track(out, glob="/tmp/f2fsckpt-*")
    img = os.path.join(out, "ckpt.img")
    if os.path.exists(img):
        os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img,
                    "--size", "64M"], check=True, stdout=subprocess.DEVNULL)
    relabel(img)
    pci = "virtio-blk-pci,drive=ckdisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = (os.environ.get("LEANDROS_QEMU_EXTRA", "") +
                                         f" -drive if=none,id=ckdisk,format=raw,file={img} -device {pci}").strip()
    fails = []

    def boot():
        driver.cmd_start(arch)
        if os.environ.get("F2FSCKPT_LEAK"):   # test knob: die hard with the VM running (runtests must reap it)
            os._exit(3)
        driver.cmd_login("root", "root", timeout=int(90 * driver.wait_scale(arch)))

    def run(c, t=180):
        return driver.serial_run(c, timeout=t, arch=arch)["output"]

    def hard_kill():
        pid = driver._qemu_pid()
        if pid:
            os.kill(pid, signal.SIGKILL)
            time.sleep(1)
        driver.cmd_stop()

    def mount():
        o = run(f"mkdir -p /mnt/ck && mount -t f2fs LABEL={LABEL} /mnt/ck && echo MOUNT_OK", 120)
        if "MOUNT_OK" not in o:
            fails.append(f"mount failed: {o[-300:]}")
            return False
        return True

    bimg = None
    if cpfail and (do_cpf or do_cps):
        src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
        bimg = os.path.join(out, f"boot-{arch}.img")
        if os.path.exists(bimg):
            os.unlink(bimg)
        if subprocess.run([*imgclone.CPC, src, bimg], stderr=subprocess.DEVNULL).returncode != 0:
            shutil.copyfile(src, bimg)
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), bimg, f"f2fs.cpfail={cpfail}"],
                       check=True, stdout=subprocess.DEVNULL)
        os.environ["LEANDROS_DISK_IMAGE"] = bimg
    driver.cmd_stop()
    if do_count:
        boot()
        run('echo WARM_$((1+1))', 120)
        if mount():
            cpt = ("cpt() { while read k v; do [ \"$k\" = cp_total ] && echo $v; done < /proc/f2fsstat; }; "
                   "sleep 3; sync; a=$(cpt); echo STAT0; cat /proc/f2fsstat; echo STAT1; {cmd}; b=$(cpt); echo STAT2; cat /proc/f2fsstat; echo STAT3; echo CPDELTA $((b-a))")
            for mode in ("plain", "cfg"):
                o = run(cpt.replace("{cmd}", f"/bin/f2fstest cfgpat /mnt/ck/{mode} {n} {mode}"), 1200)
                m, t = re.search(r"CPDELTA (\d+)", o), re.search(r"total_us=(\d+)", o)
                def snap(a, b):
                    d = {}
                    for l in o[o.rfind(a):o.rfind(b)].splitlines():
                        w = l.split()
                        if len(w) == 2 and w[1].isdigit(): d[w[0]] = int(w[1])
                    return d
                s0, s2 = snap("STAT0", "STAT1"), snap("STAT2", "STAT3")
                print(f"  stat deltas {mode}: " + " ".join(f"{k}={s2[k]-s0.get(k,0)}" for k in s2 if s2[k] != s0.get(k, 0)), flush=True)
                if not (m and t):
                    fails.append(f"{mode}: no result: {o[-300:]}")
                    continue
                cps, us = int(m.group(1)), int(t.group(1))
                lim = CP_MAX[mode] * n + 4
                ok = cps <= lim
                print(f"count {mode}: {n} atomic writes, {cps} checkpoints ({cps / n:.2f}/write, limit {lim:.0f}), "
                      f"{us / 1000:.0f} ms total ({us / n / 1000:.1f} ms/write) {arch}: {'PASS' if ok else 'FAIL'}", flush=True)
                if not ok:
                    fails.append(f"{mode}: {cps} checkpoints for {n} writes (limit {lim:.0f})")
            run("umount /mnt/ck && echo UMOUNT_OK", 120)
        driver.cmd_stop()
    if do_cut:
        cases = [(m, s) for m in cut_modes for s in (1, 2, 3)]
        prev = None
        for k in range(len(cases) + 1):
            boot()
            if not mount():
                hard_kill(); break
            if prev:
                pm, ps, pd = prev
                o = run(f"/bin/f2fstest cfgscan {pd}", 120)
                m = re.search(r"CFGSCAN gen=(\w+) ok=(\d)", o)
                good = bool(m) and m.group(2) == "1" and m.group(1) in (("2",) if ps == 3 else ("1", "2"))
                print(f"cut {pm} stage {ps}: recovered {m.group(0) if m else 'no scan line: ' + o[-200:]}: "
                      f"{'PASS' if good else 'FAIL'}", flush=True)
                if not good:
                    fails.append(f"cut {pm} stage {ps}: {m.group(0) if m else 'no scan line'}")
                run("umount /mnt/ck && sync && echo UMOUNT_OK", 120)
                ok, detail = fsck(img, strict_leaks=False)
                print(f"cut {pm} stage {ps}: fsck after recovery: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
                if not ok:
                    fails.append(f"cut {pm} stage {ps}: fsck after recovery")
            if k == len(cases):
                driver.cmd_stop(); break
            if prev:
                if "MOUNT_OK" not in run(f"mount -t f2fs LABEL={LABEL} /mnt/ck && echo MOUNT_OK", 120):
                    fails.append("remount failed"); hard_kill(); break
            mode, stage = cases[k]
            d = f"/mnt/ck/cut{k}"
            ser = driver._Serial()
            try:
                ser.pump(0.2)
                start = len(ser.buf)
                driver._type_line(ser, f"/bin/f2fstest cfgcut {d} {mode} {stage}", 10.0 * driver.wait_scale(arch))
                ser.pump(240, until=lambda b: re.search(rb"CUTAT \d", bytes(b[start:])) is not None or b"CFGCUT_FAIL" in b[start:])
                ser.pump(1.0)
                text = bytes(ser.buf[start:]).decode("latin1")
            finally:
                ser.close()
            hard_kill()
            if f"CUTAT {stage}" not in text:
                fails.append(f"cut {mode} stage {stage}: workload did not reach the stage: {text[-1500:]!r}")
                break
            ok, detail = fsck(img, strict_leaks=False)
            print(f"cut {mode} stage {stage}: fsck of the crashed image: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
            if not ok:
                fails.append(f"cut {mode} stage {stage}: fsck of the crashed image")
            prev = (mode, stage, d)
    if do_cpf:
        iters = n if n != 100 else 8
        guest = ("mkdir -p /mnt/ck/cpf; "
                 "(while :; do dd if=/dev/zero of=/mnt/ck/cpf/big bs=1M count=40 conv=fsync status=none 2>/dev/null; done) & "
                 "for k in 1 2 3 4; do (n=0; while :; do n=$((n+1)); echo $n > /mnt/ck/cpf/f$k.$n && sync /mnt/ck/cpf/f$k.$n "
                 "&& echo ACK $k $n; done) & done; wait")
        acked = {}
        for it in range(iters + 1):
            boot()
            if not mount():
                hard_kill(); break
            bad = []
            for k, nn in acked.items():
                o = run(f"ls -l /mnt/ck/cpf/f{k}.{nn} 2>&1; echo CHK $(cat /mnt/ck/cpf/f{k}.{nn}) ENDCHK", 60)
                if not re.search(rf"CHK {nn} ENDCHK", o):
                    bad.append(f"f{k}.{nn}: {o[-400:]!r}")
            print(f"cpfsync iter {it}: verify {len(acked)} acked files: {'PASS' if not bad else 'FAIL'} {bad}", flush=True)
            fails += [f"cpfsync iter {it}: {b}" for b in bad]
            if it < iters:
                run("umount /mnt/ck && echo UMOUNT_OK", 120)
                ok, detail = fsck(img, strict_leaks=False)
                print(f"cpfsync iter {it}: fsck after recovery: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
                if not ok: fails.append(f"cpfsync iter {it}: fsck after recovery")
                if not mount():
                    hard_kill(); break
            if it == iters:
                run("umount /mnt/ck && echo UMOUNT_OK", 120)
                ok, detail = fsck(img, strict_leaks=False)
                print(f"cpfsync final fsck: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
                if not ok: fails.append("cpfsync final fsck")
                driver.cmd_stop(); break
            run("rm -rf /mnt/ck/cpf; sync; echo RM_OK", 240)
            acked = {}
            ser = driver._Serial()
            try:
                ser.pump(0.2)
                start = len(ser.buf)
                driver._type_line(ser, guest, 10.0 * driver.wait_scale(arch))
                ser.pump(60, until=lambda b: len(re.findall(rb"ACK \d+ \d+", bytes(b[start:]))) >= 8)
                ser.pump(2.0 + 1.5 * (it % 4))
                text = bytes(ser.buf[start:]).decode("latin1")
            finally:
                ser.close()
            slog = ""
            if cpfail and do_cpf:
                try:
                    slog = open(driver.SERIAL_FULL_LOG, errors="replace").read()
                except OSError:
                    pass
                gates = [(f"cpfail test armed: mode {cpfail}", True)]
                gates.append(("writing back under the lock", True) if cpfail == 1 else
                             ("emergency (zero-copy) commit", True))
                if cpfail == 2:
                    gates.append(("checkpoint refused", False))
                for pat, want in gates:
                    got = pat in slog
                    print(f"cpfsync iter {it}: serial {'has' if want else 'lacks'} {pat!r}: {'PASS' if got == want else 'FAIL'}", flush=True)
                    if got != want:
                        fails.append(f"cpfsync iter {it}: serial {'lacks' if want else 'has'} {pat!r}")
            hard_kill()
            for m in re.finditer(r"ACK (\d) (\d+)\r?\n", text):
                acked[m.group(1)] = max(acked.get(m.group(1), 0), int(m.group(2)))
            if not acked:
                fails.append(f"cpfsync iter {it}: no ACK before the kill: {text[-300:]!r}"); break
            ok, detail = fsck(img, strict_leaks=False)
            print(f"cpfsync iter {it}: killed after {sum(acked.values())} acked fsyncs; fsck of the crashed image: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
            if not ok: fails.append(f"cpfsync iter {it}: fsck of the crashed image")
    if do_cps:
        boot()
        if mount():
            guest = ("mkdir -p /mnt/ck/cs; for k in 1 2 3 4; do echo data$k > /mnt/ck/cs/f$k; done; "
                     "for k in 1 2 3 4; do (sync /mnt/ck/cs/f$k; echo RC $k $?) & done; wait; "
                     "sync /mnt/ck/cs/f1; echo RC 5 $?; echo CS_DONE")
            o = run(guest, 240)
            rcs = {int(m.group(1)): int(m.group(2)) for m in re.finditer(r"RC (\d) (\d+)", o)}
            slog = open(driver.SERIAL_FULL_LOG, errors="replace").read() if os.path.exists(driver.SERIAL_FULL_LOG) else ""
            armed = "cpfail test armed: mode 3" in slog
            good = [k for k, v in rcs.items() if v == 0]
            print(f"cpseq: armed={armed} fsync rcs {rcs}: {'PASS' if len(rcs) == 5 and not good else 'FAIL'}", flush=True)
            if not armed:
                fails.append("cpseq: knob not armed")
            if len(rcs) != 5 or good:
                fails.append(f"cpseq: fsync returned 0 for {good} (rcs {rcs}): {o[-300:]!r}")
            hard_kill()
            subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), bimg, "f2fs.cpfail=0"],
                           check=True, stdout=subprocess.DEVNULL)
            ok, detail = fsck(img, strict_leaks=False)
            print(f"cpseq: fsck of the crashed image: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
            if not ok: fails.append("cpseq: fsck of the crashed image")
            boot()
            if mount():
                for k in good:
                    nm = k if k <= 4 else 1
                    o = run(f"echo CHK $(cat /mnt/ck/cs/f{nm}) ENDCHK", 60)
                    if f"CHK data{nm} ENDCHK" not in o:
                        fails.append(f"cpseq: f{nm} fsynced OK but lost: {o[-200:]!r}")
                run("umount /mnt/ck && echo UMOUNT_OK", 120)
            driver.cmd_stop()
        else:
            hard_kill()
    if do_rfn:
        boot()
        if mount():
            run("rm -rf /mnt/ck/*; dd if=/dev/zero of=/mnt/ck/f bs=4k count=1 conv=fsync status=none; sync; echo SEED_OK", 120)
            ser = driver._Serial()
            try:
                ser.pump(0.2)
                start = len(ser.buf)
                driver._type_line(ser, "dd if=/dev/urandom of=/mnt/ck/f bs=4k count=2000 conv=notrunc,fsync status=none; echo RFACK_$((1+1))", 10.0 * driver.wait_scale(arch))
                ser.pump(60, until=lambda b: b"RFACK_2" in bytes(b[start:]))
                got = b"RFACK_2" in bytes(ser.buf[start:])
            finally:
                ser.close()
            hard_kill()
            if not got:
                fails.append("rfnid: no ACK before the kill")
            else:
                boot()
                if mount():
                    dm = run("dmesg | grep -c 'roll-forward'; echo DM_END", 60)
                    rf = re.search(r"(\d+)\s+DM_END", dm.replace("\r", ""))
                    print(f"rfnid: roll-forward lines in dmesg: {rf.group(1) if rf else '?'}", flush=True)
                    if not rf or rf.group(1) == "0":
                        fails.append("rfnid: no roll-forward on the remount (the cut missed the fsync window)")
                    run("umount /mnt/ck && echo UMOUNT_OK", 120)
                driver.cmd_stop()
                ok, detail = fsck(img, strict_leaks=False)
                print(f"rfnid: our fsck: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
                if not ok: fails.append("rfnid: our fsck")
                ok, detail = linux_fsck(img)
                print(f"rfnid: Linux fsck.f2fs: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
                if not ok: fails.append("rfnid: Linux fsck.f2fs")
    print(f"f2fsckpttest: {'PASS' if not fails else 'FAIL'} {fails}")
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
