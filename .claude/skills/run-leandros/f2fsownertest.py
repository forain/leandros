#!/usr/bin/env python3
"""f2fsownertest.py [aarch64|x86_64] [--repair|--crash|--refuse|--healthy|--ro|--realbug]

NAT owner repair of the pre-113ac8964 roll-forward bug, and failed-save reporting (lane f2fsowner), on a fresh 64 MiB
volume attached as an extra disk (run id `<caller>-f2fsown`). A damaged image is made the way the bug made it: the
`f2fs.ownerbug=1` test knob puts the old record (owner = nid) back into `durable::recover`; the scenario is f2fsckpttest
--rfnid (fsync of an indirect-node-allocating write, SIGKILL after the ACK, roll-forward on the next mount).

  --repair   damaged image: Linux fsck.f2fs --dry-run complains, `fsck-f2fs.py --owner-check` counts N entries. Check
             only (`f2fs.ownerfix=1` and `mount -o remount,rw,f2fs_owner=check`) leaves the image byte-identical.
             Repair (`f2fs.ownerfix=2`; from the same damaged image `remount,rw,f2fs_owner=repair`): file hash identical,
             owner-check 0, our fsck and Linux fsck.f2fs clean, a second repair run writes nothing.
  --crash    the repair with `f2fs.crashpt=K` for K = 0, 1, ... until a run completes (K = the writes of the repair): after
             every crash the image holds all N damaged entries or none (never a mix); the next boot's repair finishes
             and the same final checks pass. aarch64 (TCG) steps K by 3.
  --refuse   `f2fs.ownerbug=2` also gives one node a footer owner no inode has: the repair must refuse (the verified
             entries stay as they are too), by boot knob and by remount option (mount fails), and the image must stay
             byte-identical; an unknown f2fs_owner= value is refused too.
  --healthy  a healthy image mounted with `f2fs.ownerfix=2` stays byte-identical ("nothing to repair").
  --realbug  needs F2FSOWNER_CONTROL_IMG, the boot image of a kernel whose `durable::recover` has the one line of 113ac8964
             reverted (not in the runtests suite). One image cut by SIGKILL after the fsync is recovered by that kernel
             and, from the same bytes, by this kernel with the knob: the NAT areas must be identical and the rest differ
             only as two runs of the same kernel do. Then the image of the real bug is repaired and checked.
  --ro       (card f2fs-remount-ro-ignores-failed-save) with `f2fs.cpfail=3` (every checkpoint fails) `mount -o remount,ro`
             must fail, the mount must stay read-write, and poweroff must report the failed umount checkpoint
             (init unmounts /mnt/ck first: the shutdown_all branch itself is not reached) and the volume stays without a clean mark.
Exit 0 iff everything passes."""
import hashlib
import os
import hostclean
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
LABEL = "f2fsown-test"

caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fsown" if caller else "f2fsown"
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
import driver  # noqa: E402
import imgclone  # noqa: E402


def relabel(img):
    name = LABEL.encode("utf-16-le")
    with open(img, "r+b") as f:
        for base in (0, 4096):
            f.seek(base + 1024 + 124)
            f.write(name + bytes(1024 - len(name)))


def sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for c in iter(lambda: f.read(1 << 20), b""):
            h.update(c)
    return h.hexdigest()


def fsck(img):
    r = subprocess.run([sys.executable, os.path.join(REPO, "scripts", "fsck-f2fs.py"), img, "--strict-links"],
                       capture_output=True, text=True, errors="replace", timeout=600)
    tail = [l for l in r.stdout.splitlines() if l.startswith(("ERROR", "warning", "checkpoint", "fsck", "note"))]
    return r.returncode == 0, "\n    ".join(tail[-8:])


def linux_fsck(img):
    """(clean, summary); None when fsck.f2fs is not installed."""
    if not shutil.which("fsck.f2fs"):
        return None, "fsck.f2fs not installed"
    r = subprocess.run(["fsck.f2fs", "--dry-run", img], capture_output=True, text=True, errors="replace", timeout=600, stdin=subprocess.DEVNULL)
    bad = [l for l in (r.stdout + r.stderr).splitlines() if "[ASSERT]" in l or "[Fail]" in l or "unreachable" in l]
    return r.returncode == 0 and not bad, "; ".join(bad[:4])


def owner_count(img):
    r = subprocess.run([sys.executable, os.path.join(REPO, "scripts", "fsck-f2fs.py"), "--owner-check", img],
                       capture_output=True, text=True, errors="replace", timeout=600)
    m = re.search(r"owner-check: (\d+) NAT", r.stdout)
    return int(m.group(1)) if m else -1


def main(argv):
    try:
        return _main(argv)
    finally:
        try:
            driver.cmd_stop()
        except Exception:  # noqa: BLE001
            pass


def _main(argv):
    arch = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    modes = []
    for a in argv:
        if a in ("aarch64", "x86_64"):
            arch = a
        elif a in ("--repair", "--crash", "--refuse", "--healthy", "--ro", "--realbug"):
            modes.append(a[2:])
        else:
            sys.exit(__doc__)
    modes = modes or ["repair"]
    if caller:
        subprocess.run([sys.executable, os.path.join(HERE, "driver.py"), "stop"],
                       env=dict(os.environ, LEANDROS_RUN_ID=caller), capture_output=True, timeout=120)
    out = os.environ.get("F2FSOWNER_OUT", f"/tmp/f2fsown-{arch}{('-' + caller) if caller else ''}")
    os.makedirs(out, exist_ok=True)
    hostclean.track(out, glob="/tmp/f2fsown-*")
    img = os.path.join(out, "own.img")
    dmg = os.path.join(out, "damaged.img")
    pci = "virtio-blk-pci,drive=owdisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = (os.environ.get("LEANDROS_QEMU_EXTRA", "") +
                                         f" -drive if=none,id=owdisk,format=raw,file={img} -device {pci}").strip()
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    bimg = os.path.join(out, f"boot-{arch}.img")
    if os.path.exists(bimg):
        os.unlink(bimg)
    if subprocess.run([*imgclone.CPC, src, bimg], stderr=subprocess.DEVNULL).returncode != 0:
        shutil.copyfile(src, bimg)
    os.environ["LEANDROS_DISK_IMAGE"] = bimg
    fails = []
    scale = driver.wait_scale(arch)

    def cmdline(c):
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), bimg, c],
                       check=True, stdout=subprocess.DEVNULL)

    def boot():
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * scale))

    def run(c, t=180):
        return driver.serial_run(c, timeout=t, arch=arch)["output"]

    def hard_kill():
        why = driver.hard_kill()
        if why:
            fails.append(why)

    def mount():
        o = run(f"mkdir -p /mnt/ck && mount -t f2fs LABEL={LABEL} /mnt/ck && echo MOUNT_OK", 120)
        return "MOUNT_OK" in o

    def owner_lines():
        o = run("dmesg | grep -E '\\[F2FS\\] (ownerfix|crashpoint|remount ro|shutdown)'; echo DM_END", 60)
        return o.replace("\r", "")

    def fresh_image():
        if os.path.exists(img):
            os.unlink(img)
        subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img,
                        "--size", "64M"], check=True, stdout=subprocess.DEVNULL)
        relabel(img)

    def make_damaged(bug, pre=None):
        """Image with the bug's NAT damage (bug 0: a healthy image with the same files). Returns the file's hash.
        `pre`: keep a copy of the image as the cut left it, before the recovery."""
        fresh_image()
        cmdline(f"f2fs.ownerbug={bug}" if bug else "")
        boot()
        if not mount():
            fails.append("setup: mount failed")
            hard_kill()
            return None
        run("rm -rf /mnt/ck/*; dd if=/dev/zero of=/mnt/ck/f bs=4k count=1 conv=fsync status=none; sync; echo SEED_OK", 120)
        ser = driver._Serial()
        try:
            ser.pump(0.2)
            start = len(ser.buf)
            driver._type_line(ser, "dd if=/dev/urandom of=/mnt/ck/f bs=4k count=2000 conv=notrunc,fsync status=none; echo RFACK_$((1+1))",
                              10.0 * scale)
            ser.pump(60, until=lambda b: b"RFACK_2" in bytes(b[start:]))
            got = b"RFACK_2" in bytes(ser.buf[start:])
        finally:
            ser.close()
        hard_kill()
        if not got:
            fails.append("setup: no ACK before the kill")
            return None
        if pre:
            shutil.copyfile(img, pre)
        return recover()

    def recover():
        """Boot, mount (roll-forward), hash the file, unmount."""
        boot()
        h = None
        if mount():
            dm = run("dmesg | grep -c 'roll-forward'; echo DM_END", 60).replace("\r", "")
            rf = re.search(r"(\d+)\s+DM_END", dm)
            if not rf or rf.group(1) == "0":
                fails.append("setup: no roll-forward on the remount (the cut missed the fsync window)")
            o = run("sha256sum /mnt/ck/f; echo H_END", 120).replace("\r", "")
            m = re.search(r"([0-9a-f]{64})\s+/mnt/ck/f", o)
            h = m.group(1) if m else None
            if not h:
                fails.append(f"setup: no file hash: {o[-200:]!r}")
            run("umount /mnt/ck && echo UMOUNT_OK", 120)
        driver.cmd_stop()
        return h

    def file_hash():
        o = run("sha256sum /mnt/ck/f; echo H_END", 120).replace("\r", "")
        m = re.search(r"([0-9a-f]{64})\s+/mnt/ck/f", o)
        return m.group(1) if m else None

    def recover_repaired():
        """Boot with the repair knob set, hash the file, unmount."""
        boot()
        h = None
        if mount():
            if "ownerfix: repaired" not in owner_lines():
                fails.append("repair knob: no `repaired` line")
            h = file_hash()
            run("umount /mnt/ck && echo UMOUNT_OK", 120)
        driver.cmd_stop()
        return h

    def final_checks(tag, want_hash, want_clean=True):
        """After a repaired image: unmounted, owner-check 0, fsck x2; file hash was checked by the caller."""
        n = owner_count(img)
        ok, detail = fsck(img)
        lx, ldetail = linux_fsck(img)
        good = n == 0 and ok and lx is not False
        print(f"{tag}: owner-check {n}, our fsck {'PASS' if ok else 'FAIL'}, Linux fsck.f2fs "
              f"{'clean' if lx else ('NOT installed' if lx is None else 'COMPLAINS')}: {'PASS' if good else 'FAIL'}"
              + ("" if good else f"\n    {detail} {ldetail}"), flush=True)
        if not good:
            fails.append(f"{tag}: final checks (owner-check {n}, fsck {ok}, linux {lx})")

    def damaged_precheck(tag):
        n = owner_count(img)
        lx, ldetail = linux_fsck(img)
        print(f"{tag}: damaged image: owner-check {n}, Linux fsck.f2fs {'clean' if lx else ('not installed' if lx is None else 'complains')} "
              f"{ldetail}", flush=True)
        if n < 2:
            fails.append(f"{tag}: damaged image has {n} entries, need >= 2")
        if lx is True:
            fails.append(f"{tag}: Linux fsck.f2fs is clean before the repair (damage not reproduced)")
        return n

    # ------------------------------------------------------------------------------------------ repair
    if "repair" in modes:
        h0 = make_damaged(1)
        if h0:
            shutil.copyfile(img, dmg)
            n0 = damaged_precheck("repair")
            before = sha(img)
            # check only: boot knob, then remount option
            for how in ("knob", "remount"):
                cmdline("f2fs.ownerfix=1" if how == "knob" else "")
                boot()
                if mount():
                    if how == "remount":
                        o = run("mount -o remount,rw,f2fs_owner=check /mnt/ck; echo RC=$?", 120)
                        print(f"repair: remount check {o.strip()[-40:]!r}", flush=True)
                    ol = owner_lines()
                    ms_ = list(re.finditer(r"check only: inode entries (\d+) foreign-owner nodes (\d+) other-damage (\d+)", ol))
                    m = ms_[-1] if ms_ else None   # the test volume mounts last (the others scan too under the knob)
                    print(f"repair: check ({how}): {m.group(0) if m else 'NO REPORT ' + ol[-200:]!r}", flush=True)
                    if not m or int(m.group(2)) != n0 or int(m.group(3)) != 0:
                        fails.append(f"repair: check ({how}) report {ol[-300:]!r} (want {n0} foreign-owner nodes)")
                    else:
                        us = re.search(r"scan_us (\d+)", ol)
                        print(f"repair: check ({how}) scan_us {us.group(1) if us else '?'}", flush=True)
                else:
                    fails.append(f"repair: check ({how}): mount failed")
                hard_kill()
                if sha(img) != before:
                    fails.append(f"repair: check ({how}) changed the image")
            print(f"repair: check left the image byte-identical: {'PASS' if sha(img) == before else 'FAIL'}", flush=True)
            # repair: boot knob (first), remount option (second, from the same damaged image)
            for how in ("knob", "remount"):
                shutil.copyfile(dmg, img)
                cmdline("f2fs.ownerfix=2" if how == "knob" else "")
                boot()
                if mount():
                    if how == "remount":
                        # with another process creating files and syncing meanwhile
                        o = run("(i=0; while [ $i -lt 40 ]; do echo $i > /mnt/ck/w$i; sync; i=$((i+1)); done) & "
                                "mount -o remount,rw,f2fs_owner=repair /mnt/ck; echo RC=$?; wait; ls /mnt/ck | grep -c '^w'", 240)
                        if "RC=0" not in o:
                            fails.append(f"repair: remount repair rc: {o[-80:]!r}")
                    ol = owner_lines()
                    ok = re.search(rf"repaired: inode entries \d+ foreign-owner nodes {n0} other-damage 0 repaired {n0}", ol)
                    print(f"repair: repair ({how}): {'PASS' if ok else 'FAIL ' + ol[-300:]!r}", flush=True)
                    if not ok:
                        fails.append(f"repair: repair ({how}) report {ol[-300:]!r}")
                    h1 = file_hash()
                    print(f"repair: file hash after repair ({how}) {'identical' if h1 == h0 else 'DIFFERS'}", flush=True)
                    if h1 != h0:
                        fails.append(f"repair ({how}): file hash {h1} != {h0}")
                    run("umount /mnt/ck && echo UMOUNT_OK", 120)
                else:
                    fails.append(f"repair: repair ({how}): mount failed")
                driver.cmd_stop()
                final_checks(f"repair ({how})", h0)
            # a second repair run on the repaired image writes nothing
            cmdline("f2fs.ownerfix=2")
            before = sha(img)
            boot()
            if mount():
                ol = owner_lines()
                if "nothing to repair" not in ol:
                    fails.append(f"repair: second run: {ol[-200:]!r}")
            hard_kill()
            same = sha(img) == before
            print(f"repair: second repair run left the image byte-identical: {'PASS' if same else 'FAIL'}", flush=True)
            if not same:
                fails.append("repair: second run changed the image")

    # ------------------------------------------------------------------------------------------ crash
    if "crash" in modes:
        h0 = make_damaged(1)
        if h0:
            shutil.copyfile(img, dmg)
            n0 = damaged_precheck("crash")
            step = 1 if arch == "x86_64" else 3
            k, w = 0, None
            while k < 120:
                shutil.copyfile(dmg, img)
                cmdline(f"f2fs.ownerfix=2 f2fs.crashpt={k}")
                boot()
                mount()
                ol = owner_lines()
                hit = "crashpoint reached" in ol
                done = "repaired: inode entries" in ol and not hit
                hard_kill()
                n = owner_count(img)
                atomic = n in (0, n0)
                print(f"crash: K={k}: crashpoint {'hit' if hit else 'not hit'}, entries after the cut {n} (old {n0}, new 0): "
                      f"{'PASS' if atomic else 'FAIL (partial state)'}", flush=True)
                if not atomic:
                    fails.append(f"crash: K={k}: {n} of {n0} entries repaired after the cut")
                if done:
                    w = k
                    break
                # the next boot finishes the job
                cmdline("f2fs.ownerfix=2")
                boot()
                if mount():
                    h1 = file_hash()
                    if h1 != h0:
                        fails.append(f"crash: K={k}: file hash {h1} != {h0}")
                    run("umount /mnt/ck && echo UMOUNT_OK", 120)
                else:
                    fails.append(f"crash: K={k}: recovery mount failed")
                driver.cmd_stop()
                final_checks(f"crash K={k}", h0)
                k += step
            print(f"crash: the repair writes {w} blocks; crashed at K = 0..{k} step {step}", flush=True)
            if w is None:
                fails.append("crash: the repair never completed")

    # ------------------------------------------------------------------------------------------ refuse
    if "refuse" in modes:
        h0 = make_damaged(2)
        if h0:
            n = owner_count(img)
            print(f"refuse: image with one foreign owner and {n - 1} fixable entries", flush=True)
            before = sha(img)
            cmdline("f2fs.ownerfix=2")
            boot()
            if mount():
                ol = owner_lines()
                ok = "repair refused (other damage" in ol
                print(f"refuse: repair refused: {'PASS' if ok else 'FAIL ' + ol[-300:]!r}", flush=True)
                if not ok:
                    fails.append(f"refuse: not refused: {ol[-300:]!r}")
                o = run("mount -o remount,rw,f2fs_owner=repair /mnt/ck; echo RC_A=$?; "
                        "mount -o remount,rw,f2fs_owner=fix /mnt/ck; echo RC_B=$?", 120).replace("\r", "")
                # mount(8) ends with 32 when the mount fails; the texts tell the refused repair (EUCLEAN) from the unknown value (EINVAL).
                a, _, b = o.partition("RC_A=32")
                ok = "the file system is damaged" in a and "bad option" in b and "RC_B=32" in b
                print(f"refuse: the remount options report the refusal: {'PASS' if ok else 'FAIL ' + o[-200:]!r}", flush=True)
                if not ok:
                    fails.append(f"refuse: remount rc: {o[-200:]!r}")
            else:
                fails.append("refuse: mount failed")
            hard_kill()
            same = sha(img) == before
            print(f"refuse: image byte-identical: {'PASS' if same else 'FAIL'}", flush=True)
            if not same:
                fails.append("refuse: the image changed")

    # ------------------------------------------------------------------------------------------ healthy
    if "healthy" in modes:
        h0 = make_damaged(0)
        if h0:
            before = sha(img)
            n = owner_count(img)
            cmdline("f2fs.ownerfix=2")
            boot()
            if mount():
                ol = owner_lines()
                ok = "nothing to repair" in ol
                print(f"healthy: owner-check {n}; scan reports nothing to repair: {'PASS' if ok else 'FAIL ' + ol[-300:]!r}", flush=True)
                if not ok or n != 0:
                    fails.append(f"healthy: {ol[-200:]!r} owner-check {n}")
            else:
                fails.append("healthy: mount failed")
            hard_kill()
            same = sha(img) == before
            print(f"healthy: image byte-identical: {'PASS' if same else 'FAIL'}", flush=True)
            if not same:
                fails.append("healthy: the image changed")

    # ------------------------------------------------------------------------------------------ realbug
    if "realbug" in modes:
        pre = os.path.join(out, "pre.img")
        ctl = os.environ["F2FSOWNER_CONTROL_IMG"]
        shutil.copyfile(ctl, bimg + ".ctl")
        got = {}
        h0 = make_damaged(1, pre)
        got["knob"] = img + ".knob"
        shutil.copyfile(img, got["knob"])
        for tag, kernel in (("knob2", None), ("real", bimg + ".ctl")):
            shutil.copyfile(pre, img)
            if kernel:
                os.rename(bimg, bimg + ".own")
                os.rename(kernel, bimg)
            cmdline("" if kernel else "f2fs.ownerbug=1")
            h = recover()
            if h != h0 or not h0:
                fails.append(f"realbug: {tag}: file hash {h} != {h0}")
            if kernel:
                os.unlink(bimg)
                os.rename(bimg + ".own", bimg)
            got[tag] = img + "." + tag
            shutil.copyfile(img, got[tag])
        with open(img, "rb") as f:
            sb = f.read(4096)[1024:]
        nat, ssa, main = (int.from_bytes(sb[o:o + 4], "little") for o in (84, 88, 92))

        def differ(a, b):
            with open(got[a], "rb") as fa, open(got[b], "rb") as fb:
                x, y = fa.read(), fb.read()
            return [k for k in range(len(x) // 4096) if x[k * 4096:k * 4096 + 4096] != y[k * 4096:k * 4096 + 4096]]
        noise, real = differ("knob", "knob2"), differ("knob", "real")
        in_nat = [k for k in real if nat <= k < ssa]
        n = owner_count(got["real"])
        ok = not in_nat and set(real) <= set(noise) and n >= 2
        print(f"realbug: reverted line vs knob: NAT blocks that differ {len(in_nat)}, blocks that differ {real[:12]} "
              f"(knob vs knob {noise[:12]}; main area from {main}); owner-check {n}: {'PASS' if ok else 'FAIL'}", flush=True)
        if not ok:
            fails.append(f"realbug: the knob is not the real bug: {real[:12]} vs {noise[:12]}, owner-check {n}")
        damaged_precheck("realbug")
        cmdline("f2fs.ownerfix=2")
        h1 = recover_repaired()
        if h1 != h0:
            fails.append(f"realbug: file hash after the repair {h1} != {h0}")
        final_checks("realbug", h0)

    # ------------------------------------------------------------------------------------------ ro
    if "ro" in modes:
        fresh_image()
        cmdline("f2fs.cpfail=3")
        boot()
        if mount():
            o = run("dd if=/dev/urandom of=/mnt/ck/d bs=4k count=20 status=none; "
                    "mount -o remount,ro /mnt/ck; echo REMOUNT_RC=$?; grep ' /mnt/ck ' /proc/mounts; echo MNT_END", 120).replace("\r", "")
            m = re.search(r"REMOUNT_RC=(\d+)", o)
            rc = int(m.group(1)) if m else -1
            ro = bool(re.search(r"/mnt/ck f2fs ro[ ,]", o))
            print(f"ro: remount,ro under cpfail=3: rc {rc}, mount {'ro' if ro else 'rw'}: {'PASS' if rc != 0 and not ro else 'FAIL'}", flush=True)
            if rc == 0 or ro or rc < 0:
                fails.append(f"ro: remount,ro succeeded or reported ro (rc {rc}, ro {ro}): {o[-300:]!r}")
            ser = driver._Serial()
            try:
                ser.pump(0.2)
                start = len(ser.buf)
                driver._type_line(ser, "poweroff", 10.0 * scale)
                ser.pump(90, until=lambda b: b"f2fs volume(s) committed" in bytes(b[start:]))
                text = bytes(ser.buf[start:]).decode("utf-8", "replace")
            finally:
                ser.close()
            failed_line = "umount checkpoint FAILED" in text or "umount checkpoint failed" in text   # init unmounts /mnt/ck first (unmount path)
            print(f"ro: poweroff logs the failed umount checkpoint: {'PASS' if failed_line else 'FAIL'}", flush=True)
            if not failed_line:
                fails.append(f"ro: poweroff did not log the failed umount checkpoint: {text[-300:]!r}")
        else:
            fails.append("ro: mount failed")
        driver.hard_kill()   # its result does not matter: after `poweroff` QEMU may have ended by itself
        cmdline("")
        ok, detail = fsck(img)
        if re.search(r"checkpoint ver (?!1 )\d+ \(clean\)", detail):   # ver 1 = mkfs; nothing may have been committed
            fails.append(f"ro: the volume carries a clean-unmount mark: {detail}")
    print(f"f2fsownertest: {'PASS' if not fails else 'FAIL'} {fails}")
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
