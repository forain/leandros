#!/usr/bin/env python3
"""SATA disks behind an AHCI controller (drivers/src/ahci.rs), QEMU `-device ich9-ahci` with `ide-hd` and `ide-cd`.

Needs a kernel with CONFIG_AHCI: `--kcfg ahci` (built in) or `--kcfg ahcimod` (module `ahci`, loaded from the initrd by
the early list modules/BOOT). A kernel without it is a skip. Boots, in turn:

  data     two SATA disks and a CD drive on a controller of their own; root stays on virtio. Reads of both disks and of
           the disc are compared with the host's SHA-256; the disc is a hybrid image, its GPT counts 512-byte sectors on
           2048-byte ones: its partitions must be there as sr0p<N>, read-only; 16 MiB are copied from one disk onto the other with fsync and
           the image is hashed on the host after power-off; `nvmebench` verify from 8 threads (queued commands), fsync
           (FLUSH CACHE EXT), `vfstest discard` (TRIM). The log must name the interrupt mode, NCQ and the orderly stop.
  root     boot disk and root file system on SATA: the firmware starts the system from it, root is `/dev/sd?N`. With the
           module build this is the proof of the early list. Then kexec: the next kernel must find root again.
  poll     `ahci.ncq=0 ahci.irq=0`: one command at a time, completion by polling
  err      `ahci.testerr=40`: every 40th transfer is first sent with a block address beyond the disk; the drive reports an
           error, the port is reset, the command runs again; data stays right, the port is not given up
  timeout  `ahci.io_timeout=1` and a disk throttled, once it is up, to one 4 KiB block in 2 seconds, until a command
           timed out: the port is reset with the command in flight, nothing hangs, data stays right
  slow     the disk throttled to one 4 KiB block in 2 seconds for 45 seconds, with 16 writers: a write waits about 30
           seconds for its turn, none gets an error, no command times out
  flush    QEMU fails the first cache flush of the disk (blkdebug): the fsync that caused it must return an error although
           the driver's second attempt succeeds, the next fsync must succeed, the port is not given up
  disc     a second CD drive is empty (no block device, no harm). The disc in the first is changed over QMP for another with
           the same table: reads of its partitions must fail from then on, never return the other disc's data

Usage: LEANDROS_RUN_ID=<lane> [LEANDROS_TEST_ARCH=aarch64] python3 ahcitest.py [mode ...]
"""
import hashlib, json, os, re, socket, struct, subprocess, sys, threading, time, uuid, zlib
import imgclone
import driver

SELF_BOOTS = True
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MB = 1024 * 1024
D0_MB, D1_MB, CD_MB = 64, 48, 6
# Partitions of the disc: number, first and last sector of 512 bytes. Number 3 does not start on a sector of the disc.
CD_PARTS = [(1, 64, 2111), (2, 4096, 10239), (3, 10241, 11264)]
RANGE = 40  # MiB nvmebench works in; its verify pass writes up to 1 MiB per thread behind that

MODES = {
    "data":    dict(cmdline="", throttle=None),
    "root":    dict(cmdline="", throttle=None),
    "poll":    dict(cmdline="ahci.ncq=0 ahci.irq=0", throttle=None),
    "err":     dict(cmdline="ahci.testerr=40", throttle=None),
    "timeout": dict(cmdline="ahci.io_timeout=1", throttle=dict(bps=2048)),
    "slow":    dict(cmdline="", throttle=dict(bps=2048)),
    "flush":   dict(cmdline="", throttle=None),
    "disc":    dict(cmdline="", throttle=None),
}


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                       timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def qmp(cmd, args=None):
    """One QMP command to the running guest (driver.py keeps the socket path in a file)."""
    tag = os.environ.get("LEANDROS_RUN_ID", "")
    path = open(f"/tmp/leandros{'-' + tag if tag else ''}-qmp-sockpath").read().strip()
    s = socket.socket(socket.AF_UNIX); s.settimeout(10); s.connect(path)
    f = s.makefile("rw"); f.readline()
    for c in ({"execute": "qmp_capabilities"}, {"execute": cmd, "arguments": args or {}}):
        f.write(json.dumps(c) + "\n"); f.flush()
        while True:
            r = json.loads(f.readline())
            if "return" in r or "error" in r: break
    s.close()
    return r


def serial_log(run_id):
    _, log = drv("log", timeout=30)
    try: log += open(f"/tmp/leandros-{run_id}-serial-full.log", errors="replace").read()
    except OSError: pass
    return log


def wait_log(run_id, needle, secs):
    """The log once it has the needle, or after secs seconds whatever it has then."""
    end = time.time() + secs
    while True:
        log = serial_log(run_id)
        if driver.full_log_has(log, needle) or time.time() > end: return log
        time.sleep(1)


def kernel_ahci(arch):
    """CONFIG_AHCI of the build: 'y', 'm', '' (not set) or None (no .config to read)."""
    try:
        with open(os.path.join(REPO, f"target/kconfig-{arch}/.config")) as f:
            for l in f:
                if l.startswith("CONFIG_AHCI="): return l.strip().split("=", 1)[1]
        return ""
    except OSError:
        return None


def disc_image():
    """Random data with a protective MBR and a GPT in 512-byte sectors, as on a hybrid ISO image."""
    img = bytearray(os.urandom(CD_MB * MB))
    last = len(img) // 512 - 1
    ent = bytearray(128 * 128)
    for n, a, b in CD_PARTS:
        ent[(n - 1) * 128:n * 128] = struct.pack("<16s16sQQQ72s", uuid.UUID("0fc63daf-8483-4772-8e79-3d69d8477de4").bytes_le, uuid.uuid4().bytes_le, a, b, 0, f"part{n}".encode("utf-16le"))
    disk = uuid.uuid4().bytes_le
    def header(crc):
        return struct.pack("<8sIIIIQQQQ16sQIII", b"EFI PART", 0x10000, 92, crc, 0, 1, last, 34, last - 33, disk, 2, 128, 128, zlib.crc32(ent))
    mbr = bytearray(512)
    mbr[446:462] = struct.pack("<B3sB3sII", 0, b"\0\2\0", 0xEE, b"\xff\xff\xff", 1, last)
    mbr[510:] = b"\x55\xaa"
    img[:512] = mbr
    img[512:1024] = header(zlib.crc32(header(0))).ljust(512, b"\0")
    img[1024:1024 + len(ent)] = ent
    return bytes(img)


def sha(b): return hashlib.sha256(b).hexdigest()


def file_sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for blk in iter(lambda: f.read(MB), b""): h.update(blk)
    return h.hexdigest()


def guest_sha(dev, t=240):
    out = drv("run", f"sha256sum {dev}", str(t), timeout=t + 60)[1]
    m = re.search(r"\b([0-9a-f]{64})\b", out)
    return m.group(1) if m else out.strip()[-200:]


def disks(check, name):
    """{sectors: device} of the sd disks the guest has, and its sr drives."""
    out = drv("run", 'for d in /sys/block/sd* /sys/block/sr*; do echo "BLK $d $(cat $d/size) $(cat $d/removable)"; done', "30", timeout=90)[1]
    found = re.findall(r"BLK /sys/block/(s[dr][a-z0-9]+) (\d+) (\d)", out)
    sd = {int(sz): "/dev/" + n for n, sz, _ in found if n.startswith("sd")}
    # /sys/block has the partitions too here.
    sr = ["/dev/" + n for n, _, _ in found if re.fullmatch(r"sr\d+", n)]
    check(all(rm == "0" for n, _, rm in found if n.startswith("sd")), f"{name}: SATA disks are not removable", out)
    return sd, sr, out


def how_built(check, name, cfg, run_id):
    """Built in or module, from the guest; must agree with the build's .config when there is one."""
    mods = drv("run", "cat /proc/modules; echo MODS_END", "30", timeout=90)[1]
    is_mod = re.search(r"^ahci\b", mods, re.M) is not None
    if cfg in ("y", "m"):
        check(is_mod == (cfg == "m"), f"{name}: driver is {'a module' if cfg == 'm' else 'built in'} as configured (CONFIG_AHCI={cfg})", mods)
    if is_mod:
        check(re.search(r"\[kmod\] (modules\.load )?ahci loaded", serial_log(run_id)) is not None, f"{name}: module ahci loaded from the early list")
    return is_mod


def log_checks(check, name, log, arch):
    has = lambda s: driver.full_log_has(log, s)
    check(has("registered as block device"), f"{name}: disks registered")
    irq = sorted(set(re.findall(r"device\(s\), interrupt: (MSI|INTx|polled)", log)))
    if name == "poll":
        check(irq == ["polled"], "poll: completion by polling (ahci.irq=0 honoured)", str(irq))
        check(has("NCQ off") and not has("NCQ on"), "poll: no queued commands (ahci.ncq=0 honoured)")
    else:
        check(irq and "polled" not in irq, f"{name}: interrupts in use ({'/'.join(irq)})", str(irq))
        check(has("NCQ on"), f"{name}: queued commands (NCQ) in use")
    if name in ("err", "flush", "disc"):
        check(has("device or interface error"), f"{name}: the drive's error was seen")
    if name == "timeout":
        check(has("TIMED OUT"), "timeout: a command timed out")
    if name in ("err", "timeout", "flush", "disc"):
        check(has("port reset done"), f"{name}: port reset done, commands run again")
    else:
        check(not has("TIMED OUT") and not has("port reset done") and not has("device or interface error"), f"{name}: no error, no timeout, no reset")
    if name not in ("flush", "disc"):
        check(re.search(r"ahci\d+ port \d+: (read|write) of \d+ sectors at \d+ failed", log) is None, f"{name}: no read or write failed")
    check(not has("marked dead"), f"{name}: no port given up")
    check(not has("KERNEL PANIC"), f"{name}: no panic")
    check(has("flush ok, standby ok"), f"{name}: caches emptied and drives parked at power-off")
    check(re.search(r"ahci\d+: \d+ port\(s\) stopped in \d+ us", log) is not None, f"{name}: controller stopped at power-off")


def kexec_part(check, run_id, is_mod):
    """root mode, last step: the next kernel finds its root on the SATA disk again. Ends the VM's first kernel."""
    push = [sys.executable, os.path.join(REPO, "scripts/pi-serial-push.py"), "--port", "unix:" + driver.SERIAL_SOCK]
    env = dict(os.environ, LEANDROS_PI_SERIAL="unix:" + driver.SERIAL_SOCK, LEANDROS_PI_LOGIN="root:root")

    def guest(cmd, timeout=120):
        r = subprocess.run(push + ["--timeout", str(timeout), "--cmd", cmd], capture_output=True, text=True, errors="replace", env=env)
        return r.returncode, r.stdout + r.stderr

    mark = f"ahci-kexec-{run_id}-{os.getpid()}"
    rc, out = guest(f"echo {mark} > /root/ahcimark && sync && /bin/kexec -l /boot/kexec --initrd=/boot/kexec-initrd --reuse-cmdline --append='kexec.gen=1'")
    check(rc == 0, "root: kexec load", out.strip()[-200:])
    if rc != 0: return
    at = os.path.getsize(driver.SERIAL_FULL_LOG)
    r = subprocess.run(push + ["--timeout", "240", "--kexec-exec", "kexec.gen=1"], capture_output=True, text=True, errors="replace", env=env)
    check(r.returncode == 0, "root: kexec into the next kernel, shell there", (r.stdout + r.stderr).strip()[-300:])
    with open(driver.SERIAL_FULL_LOG, "rb") as f:
        f.seek(at); lg = f.read().decode("latin-1")
    check(re.search(r"ahci\d+: \d+ port\(s\) stopped in \d+ us", lg) is not None, "root: controller stopped before the jump")
    check(driver.full_log_has(lg, "registered as block device"), "root: next kernel found the SATA disks")
    if is_mod:
        check(re.search(r"\[kmod\] (modules\.load )?ahci loaded", lg) is not None, "root: next kernel loaded the module from the initrd")
    rc, out = guest("cat /root/ahcimark; grep ' / ' /proc/mounts; echo GEN1ROOT")
    check(rc == 0 and mark in out and re.search(r"/dev/sd[a-z]\d* / ", out), "root: next kernel has root on SATA with the file written before", out.strip()[-200:])


def disc_parts(check, img):
    """data mode: the partitions of the disc in the first CD drive."""
    out = drv("run", "cd /sys/class/block; for p in sr0p*; do echo \"PART $p $(cat $p/dev) $(cat $p/size) $(cat $p/start) $(cat $p/partition) $(cat $p/ro)\"; done; "
              "grep sr0 /proc/partitions; ls -l /dev/sr0p2; echo PARTS_END", "30", timeout=90)[1]
    got = re.findall(r"^PART (sr0p\d+) (\d+:\d+) (\d+) (\d+) (\d+) (\d)", out.replace("\r", ""), re.M)
    want = [(f"sr0p{n}", f"259:{0x1000 + n}", str(b - a + 1), str(a), str(n), "1") for n, a, b in CD_PARTS[:2]]
    check(got == want, "data: the disc's GPT of 512-byte sectors gives sr0p1 and sr0p2, read-only, 259:4097 and 259:4098, and no sr0p3 (off the disc's sectors)", out)
    check(re.search(rf"^\s*259\s+4098\s+{(CD_PARTS[1][2] - CD_PARTS[1][1] + 1) // 2}\s+sr0p2\b", out, re.M), "data: sr0p2 is in /proc/partitions", out)
    n, a, b = CD_PARTS[1]
    h = guest_sha("/dev/sr0p2")
    check(h == sha(img[a * 512:(b + 1) * 512]), "data: sr0p2 reads as that part of the disc image", h)
    out = drv("run", "dd if=/dev/zero of=/dev/sr0p2 bs=2048 count=1 2>&1; echo DD_RC=$?; blockdev --rereadpt /dev/sr0 2>&1; echo RR_RC=$?", "30", timeout=90)[1]
    check(re.search(r"DD_RC=[1-9]", out), "data: sr0p2 cannot be written", out)
    check(re.search(r"RR_RC=[1-9]", out) and "not found" not in out, "data: BLKRRPART on sr0 is refused, as on Linux", out)


def change_disc(check, img, other):
    """disc mode: another disc with the same partition table takes the place of the one the partitions are from."""
    a = CD_PARTS[1][1] * 512
    rd = lambda skip: drv("run", f"dd if=/dev/sr0p2 of=/tmp/disc bs=2048 count=64 skip={skip} 2>&1; echo DD_RC=$?; sha256sum /tmp/disc; rm -f /tmp/disc", "60", timeout=120)[1]
    out = rd(0)
    check("DD_RC=0" in out and sha(img[a:a + 128 * 1024]) in out, "disc: sr0p2 reads before the change", out)
    r = qmp("blockdev-change-medium", dict(device="cd0", filename=other, format="raw"))
    check("error" not in r, "disc: another disc put in over QMP", r)
    # Each a part of the disc that was not read before, so not from the page cache.
    for i, skip in enumerate((512, 1024)):
        out = rd(skip)
        check(re.search(r"DD_RC=[1-9]", out), f"disc: read {i + 1} of sr0p2 after the change fails", out)


def one_mode(arch, run_id, name, base, imgs, data, cfg, check):
    m = MODES[name]
    failed = check.failed
    boot_img = os.path.join(REPO, f"ahci-{run_id}-{name}-boot.img")
    if subprocess.run([*imgclone.CPC, base, boot_img]).returncode != 0:
        import shutil; shutil.copyfile(base, boot_img)
    if m["cmdline"]:
        subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), boot_img, m["cmdline"]], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ)
    env["LEANDROS_DISK_IMAGE"] = boot_img
    d0, d1, cd = imgs
    if name == "root":
        # The UEFI firmware for aarch64 has no SATA driver: the boot disk stays virtio there.
        if arch == "x86_64": env["LEANDROS_ROOT_BUS"] = "ahci"
        env["LEANDROS_ROOTFS_BUS"] = "ahci"
    else:
        # Fresh contents for every boot: the boot before wrote to them.
        for p, b in zip(imgs, data):
            with open(p, "wb") as f: f.write(b)
        file0 = f"file={d0}"
        if name == "flush":
            file0 = (f"file.driver=blkdebug,file.image.driver=file,file.image.filename={d0},file.inject-error.0.event=flush_to_disk,"
                     "file.inject-error.0.errno=5,file.inject-error.0.once=on,werror=report")
        env["LEANDROS_QEMU_EXTRA"] = (
            "-device ich9-ahci,id=ahcit "
            f"-drive if=none,id=sd0,format=raw,{file0},discard=unmap -device ide-hd,drive=sd0,bus=ahcit.0,serial=ahcitest0,discard_granularity=512 "
            f"-drive if=none,id=sd1,format=raw,file={d1} -device ide-hd,drive=sd1,bus=ahcit.1,serial=ahcitest1 "
            f"-drive if=none,id=cd0,format=raw,file={cd},media=cdrom,readonly=on -device ide-cd,drive=cd0,bus=ahcit.2"
            + (" -drive if=none,id=cd1,media=cdrom,readonly=on -device ide-cd,drive=cd1,bus=ahcit.3" if name == "disc" else ""))
    try:
        drv("stop", timeout=60)
        rc, out = drv("start", arch, timeout=400, env=env)
        if rc != 0:
            check(False, f"{name}: boot", out); return
        rc, out = drv("login", "root", "root", "240", timeout=500, env=env)
        if rc != 0:
            check(False, f"{name}: login", out + serial_log(run_id)[-600:]); return
        log = serial_log(run_id)
        if not driver.full_log_has(log, "[AHCI] ") and cfg != "y" and cfg != "m" and name != "root":
            return "skip"
        is_mod = how_built(check, name, cfg, run_id)
        print(f"info: {name}: driver {'is the module ahci' if is_mod else 'is built in'}")
        if name == "root":
            out = drv("run", "grep ' / ' /proc/mounts; echo MOUNTS_END", "30", timeout=90)[1]
            mm = re.search(r"/dev/(sd[a-z])\d* / ", out)
            check(mm, "root: root file system is on a SATA disk", out)
            out = drv("run", "dd if=/dev/urandom of=/root/ahciblob bs=1M count=8 conv=fsync 2>&1 | tail -n 1; sha256sum /root/ahciblob; sync; sha256sum /root/ahciblob; rm /root/ahciblob", "120", timeout=200)[1]
            hs = re.findall(r"\b[0-9a-f]{64}\b", out)
            check(len(hs) == 2 and hs[0] == hs[1], "root: 8 MiB file written, synced and read back with the same hash", out)
            kexec_part(check, run_id, is_mod)
            lg = serial_log(run_id)
            check(not driver.full_log_has(lg, "marked dead") and not driver.full_log_has(lg, "TIMED OUT") and not driver.full_log_has(lg, "KERNEL PANIC"),
                  "root: no timeout, no port given up, no panic")
            return
        sd, sr, out = disks(check, name)
        a, b = sd.get(D0_MB * MB // 512), sd.get(D1_MB * MB // 512)
        check(a and b, f"{name}: both SATA disks present with their sizes", out)
        if not (a and b): return
        print(f"info: {name}: disks {a} ({D0_MB} MiB) and {b} ({D1_MB} MiB), CD drives {sr}")
        expect_b = sha(data[1])
        if m["throttle"]:
            res = {}
            limit = lambda **kw: qmp("block_set_io_throttle", {**dict(device="sd0", bps=0, bps_rd=0, bps_wr=0, iops=0, iops_rd=0, iops_wr=0), **kw})
            def late():
                try: return len(driver.full_log_pieces(open(f"/tmp/leandros-{run_id}-serial-full.log", errors="replace").read(), "TIMED OUT")) - 1
                except OSError: return 0
            before = late()

            def lift():
                # timeout: not before a command timed out, however long the shell needs to start the program.
                end = time.monotonic() + 60
                if name == "slow": time.sleep(45)  # the length is the test: longer than one turn
                while name == "timeout" and time.monotonic() < end and late() <= before: time.sleep(0.3)
                res["r"] = limit()
            check("error" not in limit(**m["throttle"]), f"{name}: disk throttled over QMP")
            th = threading.Thread(target=lift); th.start()
            rc, out = drv("run", f"nvmebench {a} -r {RANGE} -v -t {16 if name == 'slow' else 4}; echo VERIFY_RC=$?", "400", timeout=500)
            th.join()
            check("error" not in res.get("r", {"error": 1}), f"{name}: throttle lifted over QMP", res)
            check("VERIFY_RC=0" in out and "ok" in out, f"{name}: every write and read of verify succeeds with the right data", out if len(out) < 400 else out[:1500] + " ... " + out[-200:])
        elif name == "disc":
            check(sr == ["/dev/sr0"], "disc: the drive with a disc is sr0, the empty one is no block device", out)
            other = cd + ".2"
            with open(other, "wb") as f:  # same table, other data
                f.write(data[2][:MB // 32] + os.urandom(len(data[2]) - MB // 32))
            try: change_disc(check, data[2], other)
            finally: os.unlink(other)
        elif name == "flush":
            dd = f"dd if=/dev/zero of={a} bs=4096 count=1 conv=fsync"
            out = drv("run", f"{dd} 2>&1; echo DD1_RC=$?; {dd} 2>&1; echo DD2_RC=$?", "60", timeout=120)[1]
            check(re.search(r"DD1_RC=[1-9]", out), "flush: the fsync whose flush the drive failed returns an error", out)
            check("DD2_RC=0" in out, "flush: the next write and fsync succeed", out)
        else:
            if name == "data":
                check(guest_sha(a) == sha(data[0]), f"data: {a} reads as the host wrote it (SHA-256 of {D0_MB} MiB)")
                check(guest_sha(b) == sha(data[1]), f"data: {b} reads as the host wrote it (SHA-256 of {D1_MB} MiB)")
                check(len(sr) == 1, "data: the CD drive is a block device sr0", out)
                if sr:
                    nodes = drv("run", f"ls -l /dev/vd* {sr[0]}; cat /sys/class/block/sr0/dev; echo LS_END", "30", timeout=90)[1]
                    check(re.search(r"\b11:0\b", nodes), "data: sr0 has the device number 11:0, no other disk's", nodes)
                    got = guest_sha(sr[0])
                    check(got == sha(data[2]), f"data: {sr[0]} reads as the disc image (SHA-256 of {CD_MB} MiB, PACKET READ(10))", got)
                    ro = drv("run", f"dd if=/dev/zero of={sr[0]} bs=2048 count=1 2>&1; echo DD_RC=$?", "30", timeout=90)[1]
                    check("DD_RC=0" not in ro, "data: the disc cannot be written", ro)
                    disc_parts(check, data[2])
                out = drv("run", f"dd if={a} of={b} bs=1M count=16 seek=8 conv=fsync 2>&1 | tail -n 1; echo DD_RC=$?", "120", timeout=200)[1]
                new_b = data[1][:8 * MB] + data[0][:16 * MB] + data[1][24 * MB:]
                expect_b = sha(new_b)
                check("DD_RC=0" in out, f"data: 16 MiB copied from {a} to {b} at 8 MiB, fsync", out)
                check(guest_sha(b) == expect_b, f"data: {b} reads back with the copy in place")
            rc, out = drv("run", f"nvmebench {a} -r {RANGE} -v -t 8; echo VERIFY_RC=$?", "240", timeout=400)
            check("VERIFY_RC=0" in out and "verify" in out and "ok" in out, f"{name}: verify (tagged stripes from 8 threads, 1 MiB transfers) correct", out)
            rc, out = drv("run", f"nvmebench {a} -r {RANGE} -t 4 -s 1 -m write -f; echo WRITE_RC=$?", "90", timeout=200)
            check("WRITE_RC=0" in out and "fsync ok" in out, f"{name}: fsync (FLUSH CACHE EXT) after parallel writes", out)
            if name == "data":
                out = drv("run", f"vfstest discard {a} yes; echo DISCARD_RC=$?", "90", timeout=200)[1]
                check("DISCARD_RC=0" in out, "data: discard (TRIM) of 2 MiB, neighbours kept, rewrite", out)
        drv("run", "poweroff", "10", timeout=60)
        log = wait_log(run_id, "port(s) stopped in", 90)
        drv("stop", timeout=60)
        log_checks(check, name, log, arch)
        if check.failed != failed:
            # The files under /tmp are those of the last boot only.
            for l in [l for l in log.splitlines() if re.search(r"AHCI|ahci\.|io_timeout|command line|cmdline", l)][:80]: print(f"log: {name}: {l.strip()[:300]}")
        if name == "data":
            check(file_sha(d1) == expect_b, "data: the image on the host holds the copy after power-off")
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        try: os.unlink(boot_img)
        except OSError: pass


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH") or (sys.argv[1] if len(sys.argv) > 1 and sys.argv[1] in ("x86_64", "aarch64") else "x86_64")
    names = [a for a in sys.argv[1:] if a in MODES] or list(MODES)
    run_id = os.environ.get("LEANDROS_RUN_ID", "x")
    cfg = kernel_ahci(arch)
    if cfg == "":
        print("ahcitest: SKIP (kernel built without CONFIG_AHCI; build with --kcfg ahci or ahcimod)")
        return 0
    imgs = [os.path.join(REPO, f"ahci-{run_id}-{n}.img") for n in ("d0", "d1", "cd")]
    data = [os.urandom(D0_MB * MB), os.urandom(D1_MB * MB), disc_image()]
    base = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    ok = True

    def check(cond, what, detail=""):
        nonlocal ok
        print(("ok   " if cond else "FAIL ") + what + ("" if cond else "  " + str(detail).strip()[-1800:]), flush=True)
        ok = ok and bool(cond)
        check.failed += not cond
    check.failed = 0

    try:
        # Without a .config to read, a boot with the data disks tells whether the kernel has the driver.
        if cfg is None and "data" not in names: names.insert(0, "data")
        for n in sorted(names, key=lambda n: n != "data"):
            if one_mode(arch, run_id, n, base, imgs, data, cfg, check) == "skip":
                print("ahcitest: SKIP (kernel without the AHCI driver; build with --kcfg ahci or ahcimod)")
                return 0
    finally:
        for p in imgs:
            try: os.unlink(p)
            except OSError: pass
    print("PASS ahci" if ok else "FAIL ahci")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
