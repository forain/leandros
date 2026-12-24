#!/usr/bin/env python3
"""f2fsrfdroptest.py [aarch64|x86_64] [--iters N] [--seed S]

Roll-forward fsync without the pre-record flush (lane f2fs1fl). The LRF1 record carries a
CRC32c per newly bound data block and the mount verifies the LAST record only.

  A  stale revert: file f gets P1 and a completed fsync, then P2 appended with `f2fs.rfdrop=2`
     (the 2nd record with data CRCs is written WITHOUT its data, as a volatile cache that
     reordered the writes, then every write is dropped). Reboot: f must equal P1 (size and md5),
     an unrelated file h is unchanged, rf_drop is 1 and dmesg says "last record dropped". The
     control boot (`f2fs.rfverify=0`) must show the stale P2 (size 64 KiB): the test is not vacuous.
  B  seal: a small-append+fsync log (100 B lines) across block boundaries, the fresh tail
     rewritten without fsync, a checkpoint forced by `sync`, a crash at a random block. Every
     acknowledged line must survive (no false discard of a completed fsync). A clean run
     must have counted rf_seal >= 1.
  C  overflow: an fsync of 4 MiB fresh data does not fit the entries: rf_flushed_mode >= 1,
     and the file is whole after a crash.
  R2 eviction of an unsealed block (lane f2fsr2), cases R2-D1..R2-D5:
     D1 `f2fs.evictu=1 f2fs.rfaudit=1`: f gets 8 KiB and a completed fsync, block 0 is overwritten
        (O_DIRECT, no fsync), new blocks are written (take_slot evicts the unsealed dirty block, sealing the
        last record first), power cut. f is whole after mount (rf_drop 0, rf_evict_seal >= 1, rf_audit 0).
     D2 control `f2fs.eseal=0`: the old in-place write; f is empty again, rf_drop >= 1 (D1 is not vacuous).
     D3 `f2fs.evictu_disarm=1`: no seal possible, the mount goes read-only: the next fsync fails
        and f still holds P1 after a reboot.
     D4 soak with `f2fs.growfail=1` and a small cache: a log append and a bulk writer that works until the
        log is done (on a volume with room for both, 256 MiB); no write in place of an unsealed block, rf_audit 0, fsck clean.
     D5 `f2fs.victimfail=1`: the device refuses the write-back of an evicted block (no slot for the request):
        EIO, the mount goes read-only, reads go on, and f still holds P1 after a reboot, fsck clean.
Exit 0 iff everything passes.
"""
import hashlib
import os
import random
import re
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import f2fscrashtest as ct  # noqa: E402  (sets the run id, imports driver)
import hostclean  # noqa: E402
import imgclone  # noqa: E402
import shutil  # noqa: E402

driver = ct.driver
REPO = ct.REPO
LABEL = ct.LABEL


def stat(run, key):
    m = re.search(rf"\b{key}[ =:]+(\d+)", run("cat /proc/f2fsstat")["output"])
    return int(m.group(1)) if m else -1


def line(i):
    return (f"L{i:04d} " + "x" * 93)[:99] + "\n"


def main(argv):
    arch = os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    iters, seed = 6, None
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in ("aarch64", "x86_64"):
            arch = a
        elif a == "--iters":
            iters = int(argv[i + 1]); i += 1
        elif a == "--seed":
            seed = int(argv[i + 1]); i += 1
        else:
            sys.exit(__doc__)
        i += 1
    seed = seed if seed is not None else int(time.time())
    rnd = random.Random(seed)
    print(f"f2fsrfdroptest: seed {seed}, {iters} B iterations", flush=True)
    out = os.environ.get("F2FSRD_OUT", f"/tmp/f2fsrd-{arch}-{os.environ['LEANDROS_RUN_ID']}")  # (two runs on one machine each have their image)
    os.makedirs(out, exist_ok=True)
    hostclean.track(out, glob="/tmp/f2fsrd-*")
    img = os.path.join(out, "rd.img")
    if os.path.exists(img):
        os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                   check=True, stdout=subprocess.DEVNULL)
    ct.relabel(img)
    pci = "virtio-blk-pci,drive=rddisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    os.environ["LEANDROS_QEMU_EXTRA"] = (os.environ.get("LEANDROS_QEMU_EXTRA", "") +
                                         f" -drive if=none,id=rddisk,format=raw,file={img} -device {pci}").strip()
    src = os.path.join(REPO, f"leandros-limine-{arch}.img")
    boot_copy = os.path.join(out, f"boot-{arch}.img")
    fails = []

    def boot(cmdline):
        if os.path.exists(boot_copy):
            os.unlink(boot_copy)
        if cmdline:
            subprocess.run([*imgclone.CPC, src, boot_copy], check=False, stderr=subprocess.DEVNULL)
            if not os.path.exists(boot_copy):
                shutil.copyfile(src, boot_copy)
            subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_copy, cmdline],
                           check=True, stdout=subprocess.DEVNULL)
            os.environ["LEANDROS_DISK_IMAGE"] = boot_copy
        else:
            os.environ.pop("LEANDROS_DISK_IMAGE", None)
        driver.cmd_start(arch)
        driver.cmd_login("root", "root", timeout=int(90 * driver.wait_scale(arch)))

    def run(c, t=180):
        return driver.serial_run(c, timeout=t, arch=arch)

    def mount():
        r = run(f"mkdir -p /mnt/cr && mount -t f2fs LABEL={LABEL} /mnt/cr && echo MOUNT_OK", 120)
        if "MOUNT_OK" not in r["output"]:
            fails.append(f"mount failed: {r['output'][-300:]}")
            return False
        return True

    def hard_kill():
        why = driver.hard_kill()
        if why:
            fails.append(why)

    def type_until(cmd, marker, secs=180):
        ser = driver._Serial()
        try:
            ser.pump(0.2)
            start = len(ser.buf)
            driver._type_line(ser, cmd, 10.0 * driver.wait_scale(arch))
            ser.pump(secs, until=lambda b: marker in b[start:])
            t = driver._lrc_clean(ser.buf[start:], True)
            return t.decode('latin1') if isinstance(t, (bytes, bytearray)) else t
        finally:
            ser.close()

    def md5_of(path):
        o = run(f"md5sum {path} 2>&1; ls -l {path} 2>&1")["output"]
        m = re.search(r"([0-9a-f]{32})\s+" + re.escape(path), o)
        s = re.search(r"\s(\d+)\s+\w{3}\s+\d+\s+[\d:]+\s+" + re.escape(path), o)
        return (m.group(1) if m else None, int(s.group(1)) if s else None)

    # ── A: stale revert, with the rfverify=0 control ────────────────────────────────
    for verify in (True, False):
        if os.path.exists(img):
            os.unlink(img)
        subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                       check=True, stdout=subprocess.DEVNULL)
        ct.relabel(img)
        tag = "A" if verify else "A-control"
        boot("f2fs.rfdrop=2")
        if not mount():
            hard_kill(); break
        run("dd if=/dev/urandom of=/mnt/cr/g bs=4k count=32 2>/dev/null; dd if=/dev/urandom of=/mnt/cr/h bs=4k count=4 2>/dev/null;"
            " sync; rm /mnt/cr/g; sync; echo SETUP_OK")
        mh, _ = md5_of("/mnt/cr/h")
        # f exists in a checkpoint first, so P1 and P2 are plain (no dentry) records.
        run(": > /mnt/cr/f; sync; dd if=/dev/urandom of=/mnt/cr/f bs=4k count=8 conv=notrunc,fsync 2>/dev/null; echo P1_OK")
        m1, s1 = md5_of("/mnt/cr/f")
        early = run("dmesg | grep -v 'f2fs.rfdrop' | grep -c 'rfdrop hi[t]'")["output"]
        if re.search(r"^[1-9]", early.strip(), re.M):
            hard_kill()
            fails.append(f"{tag}: hook fired early"); break
        o = run("dd if=/dev/urandom of=/mnt/cr/f bs=4k count=8 seek=8 conv=notrunc,fsync 2>/dev/null; echo P2_DONE; "
                "dmesg | grep -q 'rfdrop hi[t]' && echo HOOK_FIRE''D", 120)["output"]
        txt = "rfdrop hit" if re.search(r"^HOOK_FIRED", o, re.M) else o
        hard_kill()
        if "rfdrop hit" not in txt:
            fails.append(f"{tag}: rfdrop hook did not fire: {txt.strip()[-160:]}"); break
        boot("" if verify else "f2fs.rfverify=0")
        if not mount():
            hard_kill(); break
        m2, s2 = md5_of("/mnt/cr/f")
        mh2, _ = md5_of("/mnt/cr/h")
        drop = stat(run, "rf_drop")
        dm = run("dmesg | grep -c 'last record dropped'")["output"]
        if verify:
            ok = (m2 == m1 and s2 == s1 == 32768 and mh2 == mh and drop == 1)
            print(f"A: stale revert: {'PASS' if ok else 'FAIL'} (f {s2} bytes, md5 {'==' if m2 == m1 else '!='} P1, h {'same' if mh2 == mh else 'CHANGED'}, rf_drop {drop})", flush=True)
            if not ok:
                fails.append(f"A: f={m2}/{s2} want {m1}/{s1} h {mh2}/{mh} rf_drop {drop} dmesg {dm.strip()[-40:]}")
        else:
            ok = s2 == 65536 and m2 != m1 and mh2 == mh
            print(f"A-control (rfverify=0): {'PASS' if ok else 'FAIL'} (f {s2} bytes: the stale P2 is replayed)", flush=True)
            if not ok:
                fails.append(f"A-control: f size {s2} md5 {m2} (P1 {m1}); the check is vacuous")
        run("umount /mnt/cr; echo U")
        hard_kill()

    # ── C: overflow -> FLUSHED mode ────────────────────────────────────────────────
    if os.path.exists(img):
        os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                   check=True, stdout=subprocess.DEVNULL)
    ct.relabel(img)
    boot("")
    if mount():
        run("sync; echo S")
        run("dd if=/dev/urandom of=/mnt/cr/big bs=4k count=1024 conv=fsync 2>/dev/null; echo BIG_OK")
        mb, sb = md5_of("/mnt/cr/big")
        fm = stat(run, "rf_flushed_mode")
        hard_kill()
        boot("")
        if mount():
            mb2, sb2 = md5_of("/mnt/cr/big")
            ok = fm >= 1 and mb == mb2 and sb2 == 4 << 20
            print(f"C: overflow: {'PASS' if ok else 'FAIL'} (rf_flushed_mode {fm}, size {sb2}, md5 {'==' if mb == mb2 else '!='})", flush=True)
            if not ok:
                fails.append(f"C: rf_flushed_mode {fm} md5 {mb}/{mb2} size {sb2}")
            run("umount /mnt/cr; echo U")
        hard_kill()

    # ── D: big-then-append: only the first fsync may be FLUSHED / 2-flush ──────────────
    if os.path.exists(img):
        os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                   check=True, stdout=subprocess.DEVNULL)
    ct.relabel(img)
    boot("")
    if mount():
        run("sync; echo S")
        run("dd if=/dev/urandom of=/mnt/cr/bigapp bs=1M count=3 conv=fsync 2>/dev/null; echo BIG_OK")
        fm0, rc0 = stat(run, "rf_flushed_mode"), stat(run, "rf_count")
        fls = [stat(run, "rf_flush")]
        for _ in range(5):
            run("head -c 100 /dev/zero | dd of=/mnt/cr/bigapp oflag=append conv=notrunc,fsync status=none; echo AP_OK")
            fls.append(stat(run, "rf_flush"))
        fm1, rc1 = stat(run, "rf_flushed_mode"), stat(run, "rf_count")
        d = [fls[k + 1] - fls[k] for k in range(5)]
        # A seal or a timer checkpoint may add a flush now and then; the old bug re-listed the block set on every append (FLUSHED, 2 flushes each, rf_flushed_mode +5).
        ok = fm1 == fm0 and rc1 - rc0 >= 5 and sum(d) <= 8 and d.count(1) >= 3 and max(d) <= 3
        print(f"D: big-then-append: {'PASS' if ok else 'FAIL'} (rf_flushed_mode +{fm1 - fm0}, flushes per append {d}, fsyncs +{rc1 - rc0})", flush=True)
        if not ok:
            fails.append(f"D: flushed_mode +{fm1 - fm0} flushes {d} fsyncs +{rc1 - rc0}")
        run("umount /mnt/cr; echo U")
    hard_kill()

    # ── B: seal, no false discard ──────────────────────────────────────────────────
    NLINE = 130
    body = "".join(line(k) for k in range(1, NLINE + 1))
    app = ("for i in $(seq 1 %d); do printf 'L%%04d %%s\\n' $i " % NLINE +
           "$(printf 'x%.0s' $(seq 1 93)) | head -c 100 | dd of=/mnt/cr/LOGF oflag=append conv=notrunc,fsync status=none && echo ACK $i || break; done")
    if os.path.exists(img):
        os.unlink(img)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", "64M"],
                   check=True, stdout=subprocess.DEVNULL)
    ct.relabel(img)
    boot("")
    if mount():
        t = run(app.replace("LOGF", "clean"), 400)["output"]
        seal = stat(run, "rf_seal")
        flush = stat(run, "rf_flush")
        n = len(re.findall(r"ACK \d+", t))
        ok = seal >= 1 and n >= NLINE - 5
        print(f"B: clean log run: {'PASS' if ok else 'FAIL'} ({n} fsyncs, rf_seal {seal}, rf_flush {flush})", flush=True)
        if not ok:
            fails.append(f"B: clean run rf_seal {seal} acks {n}")
        run("umount /mnt/cr; echo U")
    hard_kill()
    prev = None
    for it in range(iters + 1):
        last = it == iters
        cp = rnd.randint(150, 900)
        boot(None if last else f"f2fs.crashpt={cp} f2fs.crashpt_mount={2 if prev else 1}")
        if not mount():
            hard_kill(); break
        if prev:
            name, acked = prev
            exp = hashlib.md5(body.encode()[:acked * 100]).hexdigest()
            o = run(f"head -c {acked * 100} /mnt/cr/{name} | md5sum; wc -c < /mnt/cr/{name}")["output"]
            ok = exp in o
            print(f"B iter {it - 1}: {acked} acknowledged lines: {'PASS' if ok else 'FAIL'}", flush=True)
            if not ok:
                fails.append(f"B iter {it - 1}: acked {acked} lines, md5 mismatch or short file: {o.strip()[-120:]}")
            run("umount /mnt/cr; echo U")
            if not last and not mount():
                hard_kill(); break
        if last:
            hard_kill(); break
        name = f"log{it}"
        cmd = app.replace("LOGF", name) + "; dd if=/mnt/cr/%s of=/mnt/cr/%s bs=100 skip=%d seek=%d count=1 conv=notrunc 2>/dev/null; echo hot > /mnt/cr/o; sync; echo BD''ONE" % (name, name, NLINE - 1, NLINE - 1)
        # The last line is rewritten with itself, without fsync: the fresh tail block is dirty
        # again when the checkpoint (`sync`) runs.
        txt = type_until(cmd, b"BDONE", 240)
        hard_kill()
        acked = max([int(x) for x in re.findall(r"ACK (\d+)", txt)] or [0])
        print(f"B iter {it}: crashpt {cp}, {acked} acknowledged", flush=True)
        prev = (name, acked)
    # ── R2-D1..D3: eviction of an unsealed dirty block ──────────────────────────────
    def fresh_img(size="64M"):
        if os.path.exists(img):
            os.unlink(img)
        subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img, "--size", size],
                       check=True, stdout=subprocess.DEVNULL)
        ct.relabel(img)

    def blk_md5(path, n):
        o = run(f"dd if={path} bs=4096 count=1 skip={n} 2>/dev/null | md5sum")["output"]
        m = re.search(r"\b([0-9a-f]{32})\b", o)
        return m.group(1) if m else None

    def r2_case(tag, cmdline, mode):
        fresh_img()
        boot(cmdline)
        if not mount():
            hard_kill(); return
        # One command line (a timer checkpoint between the steps would empty U). The patch is an O_DIRECT write: it dirties the block in the f2fs cache at once (a buffered one waits in the page cache).
        h = lambda f, n: f"$(dd if={f} bs=4096 count=1 skip={n} 2>/dev/null | md5sum | cut -c1-32)"
        o = run(": > /mnt/cr/f; sync; dd if=/dev/urandom of=/mnt/cr/f bs=4k count=2 conv=notrunc,fsync 2>/dev/null; echo P1_ACK; "
                f"M1=$(md5sum /mnt/cr/f | cut -c1-32); B0={h('/mnt/cr/f', 0)}; B1={h('/mnt/cr/f', 1)}; "
                "dd if=/dev/zero of=/mnt/cr/f bs=4096 count=1 oflag=direct conv=notrunc 2>/dev/null; "
                f"BP={h('/mnt/cr/f', 0)}; dd if=/dev/zero of=/mnt/cr/w bs=4096 count=4 oflag=direct 2>/dev/null; echo CAT_DONE; echo MD:$M1:$B0:$B1:$BP:; "
                "dd if=/dev/zero of=/mnt/cr/w bs=100 count=1 conv=notrunc,fsync 2>&1; echo FSYNC_RC=$?; "
                "mkdir /mnt/cr/d3 2>&1; echo MK_RC=$?; sync -f /mnt/cr 2>&1; echo SYNCF_RC=$?", 180)["output"]
        md = re.search(r"MD:([0-9a-f]{32}):([0-9a-f]{32}):([0-9a-f]{32}):([0-9a-f]{32}):", o)
        if not md:
            fails.append(f"R2-{mode}: setup failed: {o[-200:]}")
            hard_kill(); return
        m1s, b0, b1, bp = md.groups()
        es, au = stat(run, "rf_evict_seal"), stat(run, "rf_audit")
        eio = not re.search(r"FSYNC_RC=0", o)
        mk_eio = not re.search(r"MK_RC=0", o) and "MK_RC=" in o
        syncf = re.search(r"SYNCF_RC=(\d+)", o)
        hit = "VF=1:1" in run("echo VF=$(dmesg | grep -c 'victimfail hi[t]'):$(dmesg | grep -c 'write-back faile[d]')")["output"] if mode == "D5" else True
        alive = "RD=1" in run("echo RD=$(ls /mnt/cr | grep -c '^f$')")["output"] if mode == "D5" else True
        hard_kill()
        boot("")
        if not mount():
            hard_kill(); return
        m2 = md5_of("/mnt/cr/f")
        c0, c1 = blk_md5("/mnt/cr/f", 0), blk_md5("/mnt/cr/f", 1)
        drop = stat(run, "rf_drop")
        if mode == "D1":
            # The unsynced zero write after the cat may have reached block 0 too: only P1 or a patch is allowed.
            ok = m2[1] == 8192 and c1 == b1 and c0 in (b0, bp) and drop == 0 and es >= 1 and au == 0
            fl = f"size {m2[1]} b1 {'==' if c1 == b1 else '!='} b0 {'P1' if c0 == b0 else 'patched' if c0 == bp else 'OTHER'} rf_drop {drop} rf_evict_seal {es} rf_audit {au}"
        elif mode == "D2":
            ok = m2[1] == 0 and drop >= 1
            fl = f"size {m2[1]} rf_drop {drop}"
        else:
            # After the drop the mount is fail-stop: fsync AND a later mutating request return EIO
            # (never success), and the acked P1 survives.
            ok = eio and mk_eio and m2[0] == m1s and hit and alive
            fl = (f"fsync {'EIO' if eio else 'OK'}, mkdir {'EIO' if mk_eio else 'OK'}, syncfs rc {syncf.group(1) if syncf else '?'}, "
                  f"f {'==' if m2[0] == m1s else '!='} P1" + ("" if mode != "D5" else f", failure hit {hit}, still readable {alive}"))
        print(f"R2-{mode}: {'PASS' if ok else 'FAIL'} ({fl})", flush=True)
        if not ok:
            fails.append(f"R2-{mode}: {fl}")
        run("umount /mnt/cr; echo U")
        hard_kill()
        if mode == "D5":
            fk, ftxt = ct.fsck(img, False)
            print(f"R2-D5: fsck {'PASS' if fk else 'FAIL'}", flush=True)
            if not fk:
                fails.append(f"R2-D5: fsck {ftxt}")

    r2_case("D1", "f2fs.evictu=1 f2fs.rfaudit=1", "D1")
    r2_case("D2", "f2fs.evictu=1 f2fs.eseal=0 f2fs.rfaudit=1", "D2")
    r2_case("D3", "f2fs.evictu=1 f2fs.evictu_disarm=1", "D3")
    r2_case("D5", "f2fs.victimfail=1", "D5")

    # ── R2-D4: soak, the cache cannot grow ─────────────────────────────────────────────
    fresh_img("256M")
    boot("f2fs.growfail=1 f2fs.cache_kib=4096 f2fs.cachemax=1024 f2fs.nostall=0 f2fs.rfaudit=1")
    if mount():
        # The writer makes its 40 MiB file again and again until the log is complete, so all appends have it beside them.
        cmd = ("rm -f /tmp/soak_end; (n=0; until [ -e /tmp/soak_end ]; do dd if=/dev/zero of=/mnt/cr/w bs=1M count=40 2>/dev/null || break; "
               "n=$((n+1)); done; echo BULK_N=$n SIZE=$(wc -c < /mnt/cr/w)) & " + app.replace("LOGF", "soak") +
               "; touch /tmp/soak_end; wait; sync; echo SOAK_DONE")
        t = run(cmd, 600)["output"]
        n = len(re.findall(r"ACK \d+", t))
        bulk = re.search(r"BULK_N=(\d+) SIZE=(\d+)", t)
        bulk = (int(bulk[1]), int(bulk[2])) if bulk else (0, 0)
        au = stat(run, "rf_audit")
        nums = re.findall(r"IPC=(\d+)", run("echo IPC=$(dmesg | grep -c 'written in plac[e]')")["output"])
        inplace = int(nums[-1]) if nums else -1
        run("umount /mnt/cr; echo U")
        hard_kill()
        fk, ftxt = ct.fsck(img, False)
        ok = au == 0 and inplace == 0 and fk and n >= NLINE - 5 and bulk[0] >= 1 and bulk[1] == 40 << 20
        print(f"R2-D4: {'PASS' if ok else 'FAIL'} (acks {n}, bulk files {bulk[0]} of {bulk[1]} bytes, rf_audit {au}, in-place msgs {inplace}, fsck {'ok' if fk else 'FAIL'})", flush=True)
        if not ok:
            fails.append(f"R2-D4: acks {n} bulk {bulk} rf_audit {au} in-place {inplace} fsck {ftxt}")
    driver.cmd_stop()   # still up when the mount failed

    if os.path.exists(boot_copy):
        os.unlink(boot_copy)
    print(f"f2fsrfdroptest: {'PASS' if not fails else 'FAIL'} {fails}")
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
