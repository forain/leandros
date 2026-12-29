#!/usr/bin/env python3
"""rootstricttest.py [aarch64|x86_64] [a|b|c|d|e|f|g|h ...]: a named root= is never replaced by another disk
(lane strictroot).

Boots the QEMU boot image (ESP on virtio, a VALID f2fs root on virtio vdb, the historical fallback)
with `root=PARTUUID=<guid>` naming a GPT partition on a USB stick (qemu-xhci + usb-storage):
  a  the named stick is present: root mounts from it (sdX), not vdb
  b  the stick is absent, `rootwait=6 root.fail=reboot`: vdb is NOT mounted, the console says what
     was wanted, and init restarts the machine (a second "Init (PID 1) starting" in one QEMU)
  c  the stick is hot-added (QMP) ~10 s after init started waiting: root mounts from it
  d  two sticks (decoy first, then named first: both enumeration orders), the decoy has a bigger
     partition and another PARTUUID: only the named one is root
  e  unknown root= form (UUID=) with a valid removable f2fs stick present: nothing is mounted, init restarts
  f  root=LABEL=<the root image's label>: root mounts and logs in
  g  root=LABEL=<no such label> with a stick present: nothing is mounted, init restarts
  h  the same PARTUUID on two sticks: refused (nothing mounted, init restarts), no stick is guessed
Every boot gets a private clone of the root image (LEANDROS_ROOT_IMAGE), never the build's.
First it runs the cmdline parser unit tests (userland/init/src/rootspec.rs) with rustc --test.
Red on a build without the strict root policy: b, e, g, h (vdb or a stick is mounted); a, c, d, f pass anyway.
Usage: LEANDROS_RUN_ID=<lane> python3 rootstricttest.py [aarch64|x86_64] [a b c d]
"""
import imgclone
import hashlib, json, os, re, shutil, subprocess, sys, time, uuid
import driver

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MIB = 1024 * 1024
INIT_LINE = "LeandrOS Init (PID 1) starting"


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def serial(rid):
    """The whole console output of the guest `rid`, and of no other: the driver's `log` reads the guest of
    LEANDROS_RUN_ID, which here is the caller's own (up, with a mounted root)."""
    try:
        with open(f"/tmp/leandros-{rid}-serial-full.log", errors="replace") as f:
            return f.read()
    except OSError:
        return ""


def copy_sparse(src, dst, dst_off):
    """Copy the data extents of src into dst at dst_off (holes stay holes)."""
    with open(src, "rb") as f, open(dst, "r+b") as g:
        pos = 0
        end = os.fstat(f.fileno()).st_size
        while pos < end:
            try:
                d = f.seek(pos, os.SEEK_DATA)
            except OSError:
                break
            h = f.seek(d, os.SEEK_HOLE)
            f.seek(d)
            g.seek(dst_off + d)
            left = h - d
            while left:
                b = f.read(min(left, 8 * MIB))
                if not b:
                    break
                g.write(b)
                left -= len(b)
            pos = h


def make_stick(arch, path, guid, extra_mib=0):
    """GPT image with one partition holding a copy of the root filesystem image."""
    root = os.path.join(REPO, f"f2fs-data0-{arch}.img")
    size = os.path.getsize(root)
    total = size + (2 + extra_mib) * MIB
    with open(path, "wb") as f:
        f.truncate(total)
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "sparseimg.py"), "gpt", path,
                    "--type", "0FC63DAF-8483-4772-8E79-3D69D8477DE4", "--part-guid", guid],
                   check=True, capture_output=True)
    copy_sparse(root, path, MIB)


def unit_tests(tmp):
    exe = os.path.join(tmp, "rootspec_test")
    src = os.path.join(REPO, "userland", "init", "src", "rootspec.rs")
    p = subprocess.run(["rustc", "--edition", "2021", "--test", src, "-o", exe], capture_output=True, text=True, errors="replace")
    if p.returncode != 0:
        return False, p.stderr[-400:]
    p = subprocess.run([exe], capture_output=True, text=True, errors="replace")
    return p.returncode == 0, p.stdout[-300:]


class T:
    def __init__(self, arch, tmp):
        self.arch, self.tmp, self.fails = arch, tmp, []
        self.base = os.environ.get("LEANDROS_RUN_ID", "x")

    def check(self, name, cond, detail=""):
        print(f"[{'PASS' if cond else 'FAIL'}] {name}" + (f" ({detail})" if detail and not cond else ""))
        if not cond:
            self.fails.append(name)

    def boot_env(self, case, cmdline, sticks):
        """Env for one boot: cloned boot image with `cmdline`; sticks = [(img, id)] on one xhci."""
        rid = f"{self.base}-rs{case}-{os.getpid()}"  # fresh logs per run
        img = os.path.join(self.tmp, f"boot-{case}.img")
        imgclone.clone_file(os.path.join(REPO, f"leandros-limine-{self.arch}.img"), img)
        subprocess.run(["bash", os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, cmdline],
                       check=True, capture_output=True, cwd=REPO)
        rootimg = os.path.join(self.tmp, f"root-{case}.img")
        imgclone.clone_file(os.path.join(REPO, f"f2fs-data0-{self.arch}.img"), rootimg)
        self.rootimg = rootimg
        env = dict(os.environ, LEANDROS_RUN_ID=rid, LEANDROS_DISK_IMAGE=img, LEANDROS_ROOT_IMAGE=rootimg)
        extra = "-device qemu-xhci,id=xhs"
        for i, (st, sid) in enumerate(sticks):
            extra += (f" -drive if=none,id=d{sid},format=raw,file={st}"
                      f" -device usb-storage,bus=xhs.0,port={i + 1},drive=d{sid},id={sid}")
        env["LEANDROS_QEMU_EXTRA"] = extra
        return rid, env

    def root_dev(self, env):
        rc, out = drv("run", "grep ' / ' /proc/mounts", "30", timeout=90, env=env)
        m = re.search(r"/dev/(\w+) / ", out)
        return m.group(1) if m else None

    def up(self, arch, env):
        drv("stop", timeout=60, env=env)
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            return False, out[-300:]
        return True, ""

    def up_async(self, arch, env):
        drv("stop", timeout=60, env=env)
        return subprocess.Popen(DRV + ["start", arch], env=env, cwd=REPO, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, text=True, errors="replace")

    def login(self, env):
        rc, out = drv("login", "root", "root", "240", timeout=400, env=env)
        return rc == 0, out[-300:]

    def wait_log(self, rid, pred, secs):
        t = time.time()
        while time.time() - t < secs:
            log = serial(rid)
            if pred(log):
                return True, log
            time.sleep(2)
        return False, serial(rid)


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(8 * MIB)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def strict_fail(t, case, cmdline, sticks, expect_log):
    """Boot with a root= that must not resolve: init restarts, nothing is mounted as root."""
    rid, env = t.boot_env(case, cmdline, sticks)
    before = sha256_file(t.rootimg)
    proc = None
    try:
        proc = t.up_async(t.arch, env)
        ok, log = t.wait_log(rid, lambda l: (len(driver.full_log_pieces(l, INIT_LINE)) - 1) >= 2, 200)
        t.check(f"{case}: machine restarted (init ran twice)", ok, f"init lines: {len(driver.full_log_pieces(log, INIT_LINE)) - 1}")
        t.check(f"{case}: nothing mounted as root",
                not driver.full_log_has(log, "F2FS mounted successfully") and not driver.full_log_has(log, "falling back to /dev/vdb"))
        t.check(f"{case}: console says why", driver.full_log_has(log, expect_log),
                "\n".join(l for l in log.splitlines() if "root" in l.lower())[-600:])
    finally:
        if proc:
            proc.kill()
        drv("stop", timeout=60, env=env)
    t.check(f"{case}: vdb image untouched", sha256_file(t.rootimg) == before)


def case_a(t, g):
    st = os.path.join(t.tmp, "a.img"); make_stick(t.arch, st, g)
    rid, env = t.boot_env("a", f"root=PARTUUID={g} rootwait=60", [(st, "usba")])
    try:
        ok, why = t.up(t.arch, env); t.check("a: boot", ok, why)
        ok, why = t.login(env) if ok else (False, "")
        t.check("a: login", ok, why)
        if ok:
            dev = t.root_dev(env)
            t.check("a: / is on the USB stick", bool(dev and dev.startswith("sd")), f"root on {dev}")
        log = serial(rid)
        t.check("a: vdb not mounted as root", not driver.full_log_has(log, "falling back to /dev/vdb"))
    finally:
        drv("stop", timeout=60, env=env)


def case_b(t, g):
    rid, env = t.boot_env("b", f"root=PARTUUID={g} rootwait=6 root.fail=reboot", [])
    before = sha256_file(t.rootimg)
    try:
        proc = t.up_async(t.arch, env)   # `start` waits for a login prompt that never comes
        ok, log = t.wait_log(rid, lambda l: (len(driver.full_log_pieces(l, INIT_LINE)) - 1) >= 2, 200)
        t.check("b: machine restarted (init ran twice)", ok, f"init lines: {len(driver.full_log_pieces(log, INIT_LINE)) - 1}")
        t.check("b: vdb never mounted", not driver.full_log_has(log, "F2FS mounted successfully") and not driver.full_log_has(log, "falling back to /dev/vdb"))
        t.check("b: console names the wanted root", driver.full_log_has(log, f"root=PARTUUID={g}"), "\n".join(l for l in log.splitlines() if driver.full_log_has(l.lower(), "root"))[-600:])
        t.check("b: root.fail=reboot message", driver.full_log_has(log, "root.fail=reboot: restarting"))
    finally:
        proc.kill()
        drv("stop", timeout=60, env=env)
    t.check("b: vdb image byte-identical after the failed boot", sha256_file(t.rootimg) == before)


def case_c(t, g):
    st = os.path.join(t.tmp, "c.img"); make_stick(t.arch, st, g)
    rid, env = t.boot_env("c", f"root=PARTUUID={g} rootwait=90", [])
    try:
        proc = t.up_async(t.arch, env)
        ok, log = t.wait_log(rid, lambda l: driver.full_log_has(l, "Waiting for the root device root="), 150)
        t.check("c: init waits for the named root", ok)
        time.sleep(10)
        rc1, _ = drv("qmp", "blockdev-add", json.dumps({"driver": "raw", "node-name": "hotc",
                     "file": {"driver": "file", "filename": st}}), timeout=60, env=env)
        rc2, o2 = drv("qmp", "device_add", json.dumps({"driver": "usb-storage", "bus": "xhs.0",
                      "drive": "hotc", "id": "usbhot"}), timeout=60, env=env)
        t.check("c: hot-add accepted", rc1 == 0 and rc2 == 0 and "error" not in o2.lower(), o2[-200:])
        try:
            out = proc.communicate(timeout=300)[0]
        except subprocess.TimeoutExpired:
            proc.kill(); out = "start timed out"
        t.check("c: start returns once the stick is added", proc.returncode == 0, out[-200:])
        ok, why = t.login(env); t.check("c: login after hot-add", ok, why)
        if ok:
            dev = t.root_dev(env)
            t.check("c: / is on the hot-added stick", bool(dev and dev.startswith("sd")), f"root on {dev}")
        log = serial(rid)
        t.check("c: no fallback", not driver.full_log_has(log, "falling back to /dev/vdb"))
    finally:
        drv("stop", timeout=60, env=env)


def case_d_order(t, g, tag, decoy_first):
    decoy = os.path.join(t.tmp, f"{tag}-decoy.img"); make_stick(t.arch, decoy, str(uuid.uuid4()), extra_mib=64)
    st = os.path.join(t.tmp, f"{tag}-named.img"); make_stick(t.arch, st, g)
    order = [(decoy, "usbdecoy"), (st, "usbnamed")]
    if not decoy_first:
        order.reverse()
    rid, env = t.boot_env(tag, f"root=PARTUUID={g} rootwait=60", order)
    try:
        ok, why = t.up(t.arch, env); t.check(f"{tag}: boot", ok, why)
        ok, why = t.login(env) if ok else (False, "")
        t.check(f"{tag}: login", ok, why)
        if ok:
            dev = t.root_dev(env)
            t.check(f"{tag}: / is on a USB stick", bool(dev and dev.startswith("sd")), f"root on {dev}")
            # the decoy's partition is 64 MiB bigger than the named one: root must be the smaller sd?1
            _, out = drv("run", "cat /proc/partitions", "30", timeout=90, env=env)
            parts = {m.group(2): int(m.group(1)) for m in re.finditer(r"^\s*\d+\s+\d+\s+(\d+)\s+(sd\w*1)$", out, re.M)}
            rootsize = parts.get(dev) if dev else None
            t.check(f"{tag}: root partition is the named (smaller) one",
                    len(parts) == 2 and rootsize == min(parts.values()) and len(set(parts.values())) == 2,
                    f"root {dev}, partitions {parts}")
    finally:
        drv("stop", timeout=60, env=env)


def case_d(t, g):
    case_d_order(t, g, "d1", True)    # decoy enumerates first
    case_d_order(t, g, "d2", False)   # named stick enumerates first


def case_e(t, g):
    st = os.path.join(t.tmp, "e.img"); make_stick(t.arch, st, str(uuid.uuid4()))
    strict_fail(t, "e", f"root=UUID={g} rootwait=6 root.fail=reboot", [(st, "usbe")], f"root=UUID={g}")


def case_f(t, g):
    rid, env = t.boot_env("f", "root=LABEL=leandros-root rootwait=60", [])
    try:
        ok, why = t.up(t.arch, env); t.check("f: boot", ok, why)
        ok, why = t.login(env) if ok else (False, "")
        t.check("f: login", ok, why)
        t.check("f: root mounted", bool(ok and t.root_dev(env)))
    finally:
        drv("stop", timeout=60, env=env)


def case_g(t, g):
    st = os.path.join(t.tmp, "g.img"); make_stick(t.arch, st, str(uuid.uuid4()))
    strict_fail(t, "g", "root=LABEL=nosuchlabel-" + g[:8] + " rootwait=6 root.fail=reboot", [(st, "usbg")],
                "root=LABEL=nosuchlabel-")


def case_h(t, g):
    s1 = os.path.join(t.tmp, "h1.img"); make_stick(t.arch, s1, g)
    s2 = os.path.join(t.tmp, "h2.img"); make_stick(t.arch, s2, g)
    strict_fail(t, "h", f"root=PARTUUID={g} rootwait=6 root.fail=reboot", [(s1, "usbh1"), (s2, "usbh2")],
                f"root=PARTUUID={g}")


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
    cases = []
    for a in sys.argv[1:]:
        if a in ("aarch64", "x86_64"):
            arch = a
        else:
            cases.append(a)
    cases = cases or ["a", "b", "c", "d", "e", "f", "g", "h"]
    tmp = os.path.join(REPO, f"rootstrict-{os.environ.get('LEANDROS_RUN_ID', 'x')}")
    os.makedirs(tmp, exist_ok=True)
    t = T(arch, tmp)
    try:
        ok, out = unit_tests(tmp)
        t.check("parser unit tests", ok, out)
        for c in cases:
            {"a": case_a, "b": case_b, "c": case_c, "d": case_d, "e": case_e, "f": case_f, "g": case_g, "h": case_h}[c](t, str(uuid.uuid4()))
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"rootstricttest {arch}: {'PASS' if not t.fails else 'FAIL ' + ', '.join(t.fails)}")
    return 1 if t.fails else 0


if __name__ == "__main__":
    sys.exit(main())
