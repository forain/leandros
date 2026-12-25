#!/usr/bin/env python3
"""f2fscrashtest.py [aarch64|x86_64] [--iters N] [--mode mix|kill|crashpt] [--seed S] [--crashpt N] [--wseed N] [--cmdline "k=v ..."] [--keep] [--keep-fail DIR] [--loop] [--linux] [--mkfs lxext|lx2g|lxdir] [--beside] [--lxcp] [--full] [--diozc]

Crash consistency of f2fs (lane f2fsync), on a fresh 64 MiB volume attached
as an extra disk (run id `<caller>-f2fscr`). Every iteration:

  workload  `mount LABEL=f2fscr-test /mnt/cr`, then `f2fstest crash
            /mnt/cr/w<i> <seed>` (appends, in-place rewrites, new files,
            rename-replace, mkdir/rmdir; every fsync it claims is printed
            after it returned), until the machine dies:
              kill     QEMU is SIGKILLed after a random 4-20 s;
              crashpt  the boot carries `f2fs.crashpt=<random>`: the volume's
                       writes stop (and fail) after that many blocks, as at
                       a power cut in the middle of whatever was being
                       written (a checkpoint, its journal, its home writes,
                       a roll-forward record); QEMU is killed once the
                       workload saw its first failed fsync;
              mix      alternate (default).
  fsck      on the image as the crash left it: scripts/fsck-f2fs.py
            --strict-links (the newest valid checkpoint with its journal must
            be consistent).
  recover   next boot: mount (journal replay + roll-forward), `f2fstest
            crashscan`, compare with the claims: every append file at least
            as long as its last fsync and all pattern; every rewritten block
            a gen that was written there and not older than the last fsynced
            one; every fsynced new file present (unless unlinked later) and
            whole; every r<k> a whole version; the directory and the file that
            are exchanged (RENAME_EXCHANGE) each at one of the two names, as after
            an exchange not older than the last fsynced one; in the file that is punched and zeroed at any byte (h<e>)
            zeros only where that was done, and everywhere where it was fsynced; then umount and fsck again
            with --strict-leaks.
Exit 0 iff every iteration passes.

--loop: the workload only rewrites blocks, through a loop device on the file, and claims them after fsync of that
device or an O_DSYNC write to it: a flush of a loop device must reach the file.

--linux (lane f2fsp2): the whole run uses `f2fs.lxchain=1` (Linux-format fsync
node chains) and, between the crash and the LeandrOS recovery boot, the crashed
image is handed to Linux on the box (scripts/f2fslx/interop.py push/fetch/box;
hold F2FSINTEROP_LOCK=$SP/lock.sh): `fsck.f2fs --dry-run` of the crashed image
(informational), a rw loop mount (Linux's own roll-forward recovery, dmesg
recover_* lines logged), umount, `fsck.f2fs --dry-run` of the result (must be
rc 0), and the recovered image is fetched back and checked by the usual
crashscan against the claims (every fsynced file's content and size).
--mkfs V (lane lapf2fsab): the volume is made by Linux's mkfs.f2fs on the box with the
scripts/f2fslx/interop.py VARIANTS options and size (lxext = extra_attr, lx2g = 2G,
lxdir = 4G), fetched back sparse, instead of the 64M mkfs-f2fs-home.py image.
Suites f2fscrashlxext / f2fscrashlxbig (lx2g) / f2fscrashlxh1 (lxdir) run it with --linux.
--keep-fail DIR (lane f2fsmiss): every iteration's crashed image (pre-recovery),
the workload text and the crash-boot guest log are held until its recovery check;
on a failing iteration they are copied to DIR/<arch>-seed<S>-it<N>/ together with
the post-recovery (umounted) image, the recovery-boot guest log + dmesg, both scan
outputs and a params.txt. The workload is deterministic in --wseed but the kill
instant is wall-clock random, so a replay re-runs the same file mix, not the same cut.
Re-run one failure with the params printed per iteration
(`--wseed W --crashpt C --mode crashpt|kill --iters 1`).
With --linux, when the guest has the architecture of the host, `f2fstest crashscan` (copied to the volume) also runs in that
Linux after its recovery: the files have what fsync promised as Linux itself reads them.
--lxcp: the volume is mounted with the option `lxcp`: checkpoints in Linux's own form. With --linux, `fsck.f2fs --dry-run` of
the crashed image must then be clean too, before anything recovered it, and Linux writes on the recovered volume (new files,
half of them deleted again, and until it is full) before LeandrOS gets it back. Linux must not stop the volume meanwhile, every other
file must keep its contents, and LeandrOS must be able to write on it again.
--full: the volume is filled up to 12 MiB first, with single free blocks between small files, so nodes and data go into those.
--diozc: the volume is on an NVMe disk, the boots have `f2fs.diozc=1`, and most rewrites are O_DIRECT writes: in place, from the
program's own pages, beside fsyncs of the same and of other files. Fails too when no byte went that way in any iteration.
--beside: during the workload another program writes and fsyncs on the root volume the whole time, so both volumes
write fsync records and checkpoints at once.
"""
import hashlib
import imgclone
import os
import hostclean
import platform
import random
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
HOST_ARCH = {"arm64": "aarch64"}.get(platform.machine(), platform.machine())
LABEL = "f2fscr-test"

caller = os.environ.get("LEANDROS_RUN_ID", "")
os.environ["LEANDROS_RUN_ID"] = f"{caller}-f2fscr" if caller else "f2fscr"
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
import driver  # noqa: E402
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
    fsck.full = r.stdout + r.stderr
    return r.returncode == 0, "\n    ".join(tail[-8:])


def keep_failed(out, img, tag, seed, params, arch):
    """Keep the image as the failure left it plus the full fsck output; at most 2 sets."""
    kd = f"/tmp/f2fscr-failed-{arch}"   # bounded: one fixed path per arch, the next failure replaces it
    os.makedirs(kd, exist_ok=True)
    sets = sorted({f.rsplit(".", 1)[0] for f in os.listdir(kd)}, key=lambda n: os.path.getmtime(os.path.join(kd, n + ".txt")))
    for old in sets[:max(0, len(sets) - 1)]:
        for ext in (".img", ".txt"):
            if os.path.exists(os.path.join(kd, old + ext)):
                os.unlink(os.path.join(kd, old + ext))
    base = os.path.join(kd, f"{arch}-seed{seed}-{tag}")
    subprocess.run([*imgclone.CPC, img, base + ".img"], check=False, stderr=subprocess.DEVNULL)
    if not os.path.exists(base + ".img"):
        shutil.copyfile(img, base + ".img")
    with open(base + ".txt", "w") as f:
        f.write(f"seed {seed} {tag} params: {params}\n" + getattr(fsck, "full", ""))
    print(f"    kept {base}.img (+ .txt)", flush=True)


# What Linux does on a recovered volume of --lxcp. (Nothing inline: fsck-f2fs.py cannot check such files.)
# A volume that LeandrOS filled further than Linux does takes nothing new until something is deleted: `fill` gets smaller.
LINUX_WRITES = """
cd /mnt/t || exit 11
sums() { find . -type f ! -path './lxw/*' ! -path ./fill -exec md5sum {} + | sort | md5sum; }
rm -rf lxw; sync; sums > /tmp/before
if [ -f fill ]; then s=$(stat -c %s fill); [ $s -gt 4194304 ] && truncate -s $((s-4194304)) fill; sync; fi
mkdir lxw && cd lxw || exit 12
i=0; while [ $i -lt 300 ]; do dd if=/dev/zero of=f$i bs=5000 count=1 2>/dev/null || break; i=$((i+1)); done
[ $i -gt 2 ] || exit 13
i=0; while [ $i -lt 300 ]; do rm -f f$i; i=$((i+2)); done
sync
dd if=/dev/zero of=fill bs=65536 2>/dev/null
sync
echo more > g 2>/dev/null
rm -f fill g; sync
mkdir d && mv f1 d/ && ln d/f1 f1b && echo last > last && sync && [ "$(cat last)" = last ] || exit 14
cd ..; sums > /tmp/after; cmp /tmp/before /tmp/after || exit 15
exit 0
"""
SCAN = """/mnt/t/f2fstest crashscan /mnt/t/{0} > /tmp/scan 2>&1; echo "SCAN_RC $? $(wc -c < /tmp/scan) $(md5sum < /tmp/scan)"
cat /tmp/scan; echo SCAN_END
"""


def linux_reads(claims, out):
    """What Linux has of the files after its own recovery, against what fsync promised."""
    m = re.search(r"^SCAN_RC (\d+) (\d+) (\w+) .*\n", out, re.M)
    text = out[m.end():].rsplit("SCAN_END", 1)[0] if m and "SCAN_END" in out else ""
    if not m or (len(text.encode()), hashlib.md5(text.encode()).hexdigest()) != (int(m.group(2)), m.group(3)):
        raise linuxtool.InfraError(f"the output of the scan in Linux came damaged: {len(out)} bytes, {out[:80]!r} .. {out[-80:]!r}")
    if m.group(1) != "0" or "SCAN_DONE" not in text:
        return [f"the scan itself failed (exit code {m.group(1)}), so the contents are not judged; its last lines: {text.splitlines()[-3:]}"]
    out = text
    errs = []
    for e in claims.check(out):
        # Of an fsync that has not returned Linux may show the new length before the data (`fsync_mode=posix`).
        m = re.match(r"a(\d+): content wrong at byte (\d+) ", e)
        if m and int(m.group(2)) >= claims.a.get(int(m.group(1)), 0):
            continue
        if re.match(r"a\d+: no scan line", e) and re.search(rf"^SA_BAD {e[1:e.index(':')]} ", out, re.M):
            continue
        errs.append(e)
    return errs


def journal_home(img):
    """Put the blocks of the newest checkpoint's journal home, as LeandrOS does at every mount; how many differed there."""
    import importlib.util
    spec = importlib.util.spec_from_file_location("fsck_f2fs", os.path.join(REPO, "scripts", "fsck-f2fs.py"))
    m = importlib.util.module_from_spec(spec)
    sys.path.insert(0, os.path.join(REPO, "scripts"))
    spec.loader.exec_module(m)
    v = m.Vol(img)
    todo = {at: b for at, b in v.overlay.items() if v.raw(at) != b}
    v.f.close()
    with open(img, "r+b") as f:
        for at, b in todo.items():
            f.seek(at * len(b))
            f.write(b)
    return len(todo)


def linux_after_crash(img, out, it, recover, home=journal_home):
    """`recover(img)`, and what a failure means; (ok, detail, known).
    KNOWN (docs/servers/filesystems.md, "Checkpoints that Linux can read after a power cut"): a checkpoint in LeandrOS's own form
    commits a journal and writes its blocks home afterwards. Linux does not read that journal, so after a cut in between it finds a
    mix of old and new. Only a volume with such blocks can fail for that reason, and then the same volume with these blocks at home
    must pass. Any other failure is a failure of this test."""
    again = img + ".home"
    try:
        shutil.copyfile(img, again)
        away = home(again)
        ok, det = recover(img)
        if ok or not away:
            return ok, det, False
        print(f"iter {it}: Linux failed ({det[:200]}) with {away} journal block(s) not at home yet; once more with them there", flush=True)
        ok2, det2 = recover(again)
        if not ok2:
            return False, f"{det}; and with the journal's blocks at home: {det2}", False
        os.replace(again, img)
        return True, det, True
    finally:
        if os.path.exists(again):
            os.unlink(again)


def linux_recover(img, out, it, lxcp=False, claims=None):
    """Hand the crashed image to real Linux (linuxtool: native tools, a Linux VM for the mount); returns (ok, detail).
    The image is replaced by Linux's recovered + unmounted result."""
    f0 = img + ".f0"
    try:
        subprocess.run(["cp", "--sparse=always", img, f0], check=True)
        r0 = linuxtool.run(["fsck.f2fs", "--dry-run", f0], [f0])
        m = linuxtool.mount_run(img, "f2fs", (SCAN.format(f"w{it}") if claims else "") + (LINUX_WRITES if lxcp else "true"), writable=True,
                                options="noinline_data,noinline_dentry,noinline_xattr" if lxcp else "")
        rec = [l for l in m.kernel_log.splitlines() if re.search(r"recover_|f2fs.*(error|corrupt|invalid|Failed)", l)][:6]
        r1 = linuxtool.run(["fsck.f2fs", "--dry-run", img], [img])
        fl = [l for l in (r1.stdout + r1.stderr).splitlines() if re.search(r"^\[FSCK\]|Fail|\[ASSERT\]", l)][:4]
        o = (f"FSCK0_RC={r0.rc}\n{'LX_MOUNT_OK' if 'LT_MOUNT_OK' in m.stdout else 'LX_MOUNT_FAIL'}\n"
             f"{'LX_UMOUNT_OK' if 'LT_UMOUNT_OK' in m.stdout else 'LX_UMOUNT_FAIL'}\n" + "\n".join(rec + fl)
             + f"\nFSCK1_RC={r1.rc}\n")
        print("    linux:", " | ".join(l.strip()[:110] for l in o.splitlines() if l.strip())[-420:], flush=True)
        with open(os.path.join(out, f"linux-{it}.txt"), "w") as f:
            f.write(o + "\n--- dmesg ---\n" + m.kernel_log + "\n--- fsck after ---\n" + r1.stdout + r1.stderr)
        if "LX_MOUNT_OK" not in o or "LX_UMOUNT_OK" not in o:
            return False, "Linux mount/umount failed"
        if stop := re.findall(r"F2FS-fs.*(?:Stopped filesystem|Failed to allocate|Cannot recover all fsync data).*", m.kernel_log):
            return False, f"Linux had no room, or found an error: {stop[0][:200]}"
        if lxcp and m.rc != 0:
            return False, f"Linux could not write on the recovered volume (rc {m.rc}): {(m.stdout + m.stderr)[-200:]!r}"
        if claims:
            errs = linux_reads(claims, m.stdout)
            print(f"iter {it}: files as Linux reads them after its recovery: {'PASS' if not errs else 'FAIL'}", flush=True)
            if errs:
                return False, "in Linux: " + "; ".join(errs[:6])
        bad0 = [l for l in (r0.stdout + r0.stderr).splitlines() if re.search(r"\[Fail\]|\[ASSERT\]", l)]
        if lxcp and (r0.rc != 0 or bad0):
            return False, f"fsck.f2fs of the crashed image, before any recovery: rc {r0.rc} {bad0[:3]}"
        if r1.rc != 0:
            return False, "fsck.f2fs after Linux recovery rc != 0"
        return True, ""
    finally:
        if os.path.exists(f0):
            os.unlink(f0)


def unsplice(s):
    """Drop kernel log lines ("[IRQ] ...", "[F2FS] ...") from guest output; the
    console is shared, so one can land inside a claim line ("U 6" + log + "99")
    and the line used to be lost, giving a false "fsynced but missing"."""
    tag = r"\[[A-Z][A-Z0-9_]*\][^\n]*\n"
    junk = r"(?:\x1b\[[0-9;?]*[A-Za-z]|[ \t\r\[\]0-9.])*"
    s = re.sub(r"(?m)^" + junk + tag, "", s)
    return re.sub(r"(?:\[ *[0-9.]+\] ?)?" + tag, "", s)


def selftest():
    for a, b in (("U 6[F2FS] x\n99\n", "U 699"), ("N 6[   31.2] [IRQ] y\n99 4096\n", "N 699 4096"),
                 ("[IRQ] z\nN 5 7\n", "N 5 7")):
        assert b in unsplice(a), (a, unsplice(a))
    # a lost "N 58 / U 26" pair must not make n26 a durability claim; the newest 32 stay claims
    c = Claims()
    c.parse("\n".join(f"N {i} 8" for i in range(0, 100) if i != 58))
    c.finish()
    assert c.lost_n == [58] and 26 in c.unlinked and 66 in c.unlinked and 67 not in c.unlinked, (c.lost_n, sorted(c.unlinked))
    # exchanges: 3 made, 2 fsynced: after 2 (directory at p0) or 3 (file at p0), never half of one
    c = Claims()
    c.parse("SETUP\nY 1\nY 2\nX 2\nY 3\n")
    assert not c.check("SX 1 2\n") and not c.check("SX 2 1\n") and c.check("SX 2 2\n") and c.check("SX 0 1\n")
    c.parse("X 3\nA 0 8\n")
    assert c.check("SA 0 8\nSX 1 2\n") and not c.check("SA 0 8\nSX 2 1\n")
    c = Claims()
    c.parse("SETUP\nY 1\nX 1\n")  # the line of a second exchange may have been lost with the kill
    assert not c.check("SX 1 2\n")
    # punches at any byte: the fsynced one must be there, the next one may be, half of one too, others not
    c = Claims()
    c.parse("HN 0\nH 0 0 8 5000\nHF 0 1\nH 0 1 20000 808\n")
    end = "SH_END 0 49152\n"
    assert not c.check("SH 0 8 5008\n" + end) and not c.check("SH 0 8 5008\nSH 0 20000 20480\n" + end)
    assert c.check("SH 0 8 4096\n" + end) and c.check("SH_BAD 0 8\n" + end) and c.check("SH 0 8 5008\n") and c.check("SH 0 8 5008\nSH_END 0 4096\n")
    assert c.check("SH 0 8 5008\nSH 0 8192 40960\n" + end) and not c.check("SH 0 8 5008\nSH 0 40000 40960\n" + end)
    # A failure in Linux is the known one only with journal blocks that were not at home, and when it goes away with them there.
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        img = os.path.join(d, "v")
        for away, first, then, want in ((3, False, True, (True, True)), (3, False, False, (False, False)), (0, False, True, (False, False)),
                                        (3, True, False, (True, False)), (0, True, True, (True, False))):
            with open(img, "w") as f:
                f.write("crashed")

            def home(p):
                with open(p, "a") as f:
                    f.write("+home")
                return away

            def recover(p):
                with open(p) as f:
                    healed = f.read().endswith("+home")
                return (then if healed else first), "why"
            ok, _, known = linux_after_crash(img, d, 0, recover, home)
            with open(img) as f:
                assert ((ok, known), f.read() == "crashed+home", os.listdir(d)) == (want, want[1], ["v"]), (away, first, then, ok, known)
    print("selftest: PASS")


class Claims:
    def __init__(self):
        self.a = {}            # k -> last fsynced size
        self.o_allowed = {}    # (k, b) -> set of gens written there (0 = setup)
        self.o_sync = {}       # (k, b) -> last fsynced gen
        self.o_zero = {}       # (k, b) -> newest gen that punched/zeroed the block (lane fsrange)
        self.n = {}            # id -> size (fsynced)
        self.unlinked = set()
        self.t = {}            # (k, g) -> size
        self.max_gen = 0       # newest rewrite gen whose W line arrived
        self.inflight = 0      # blocks of a newer gen (its W line was lost with the kill)
        self.min_gen = None    # oldest rewrite gen whose W line arrived (gens start at 1)
        self.uncaptured = 0    # blocks of a gen older than the capture's first W line
        self.setup = False
        self.lost_n = []       # ids between the first and last N line whose N line never arrived
        self.inferred_u = 0    # fsynced new files taken as unlinked: their U line was lost
        self.x_made = 0        # newest exchange announced
        self.x_sync = 0        # newest exchange fsynced
        self.x_last = False    # its line is the last one that arrived
        self.h = {}            # e -> {i: (from, to)}: the punches of h<e>, which was created and fsynced
        self.h_sync = {}       # e -> how many of them were fsynced

    def finish(self):
        """Claim lines can be lost on the console (lane f2fsmiss: "N 58" and "U 26" absent from the raw
        serial log while n59.. and the later scan prove the workload went on). The workload gives every
        new file id a slot (id % 32) and unlinks the slot's previous file right after claiming it, so once
        N lines of id+33 or later arrived, the unlink of n<id> was issued (not durable, so the file may be
        present or absent, never required). Without this a lost U line is a false "fsynced but missing"."""
        if not self.n:
            return
        lo, hi = min(self.n), max(self.n)
        self.lost_n = [i for i in range(lo, hi + 1) if i not in self.n]
        for i in list(self.n):
            if i + 33 <= hi and i not in self.unlinked:
                self.unlinked.add(i)
                self.inferred_u += 1

    def parse(self, text):
        for raw in text.splitlines():
            m = re.match(r"^\s*(?:\[\s*\d+\.\d+\]\s*)?(A|W|Z|O|N|U|T|R|X|Y|HN|HF|H|SETUP)\b(.*)$", raw)  # a kernel log prefix can land in front of a workload line
            if not m:
                continue
            tag, rest = m.group(1), m.group(2).split()
            try:
                v = [int(x) for x in rest]
            except ValueError:
                continue
            self.x_last = tag == "X"
            if tag == "SETUP":
                self.setup = True
            elif tag in ("X", "Y") and len(v) == 1:
                self.x_made = max(self.x_made, v[0])
                if tag == "X":
                    self.x_sync = max(self.x_sync, v[0])
            elif tag == "HN" and len(v) == 1:
                self.h.setdefault(v[0], {})
            elif tag == "H" and len(v) == 4:
                self.h.setdefault(v[0], {})[v[1]] = (v[2], v[2] + v[3])
            elif tag == "HF" and len(v) == 2:
                self.h_sync[v[0]] = max(self.h_sync.get(v[0], 0), v[1])
            elif tag == "A" and len(v) == 2:
                self.a[v[0]] = max(self.a.get(v[0], 0), v[1])
            elif tag in ("W", "Z") and len(v) == 4:
                self.max_gen = max(self.max_gen, v[1])
                self.min_gen = v[1] if self.min_gen is None else min(self.min_gen, v[1])
                for b in range(v[2], v[2] + v[3]):
                    self.o_allowed.setdefault((v[0], b), {0}).add(v[1])
                    if tag == "Z":
                        self.o_zero[(v[0], b)] = max(self.o_zero.get((v[0], b), 0), v[1])
            elif tag == "O" and len(v) == 4:
                for b in range(v[2], v[2] + v[3]):
                    self.o_sync[(v[0], b)] = max(self.o_sync.get((v[0], b), 0), v[1])
            elif tag == "N" and len(v) == 2:
                self.n[v[0]] = v[1]
            elif tag == "U" and len(v) == 1:
                self.unlinked.add(v[0])
            elif tag == "T" and len(v) == 3:
                self.t[(v[0], v[1])] = v[2]

    def check_h(self, zeros, sizes, bad):
        """The file that is punched and zeroed at any byte: `zeros` e -> runs of zeros, `sizes` e -> bytes."""
        errs = []
        if self.h and max(self.h) not in sizes and max(self.h) + 1 not in sizes:   # (its successor's line may be lost)
            errs.append(f"h{max(self.h)}: fsynced but missing")
        for e, size in sizes.items():
            if e not in self.h:
                continue   # its HN line did not arrive: it need not be whole
            if size != 12 * 4096 or e in bad:
                errs.append(f"h{e}: " + (f"content wrong at byte {bad[e]}" if e in bad else f"size {size}"))
                continue
            z = {w for a, b in zeros.get(e, []) for w in range(a, b, 8)}
            made = self.h[e]
            for i, (a, b) in made.items():
                if i < self.h_sync.get(e, 0) and not z.issuperset(range(a, b, 8)):
                    errs.append(f"h{e}: bytes {a}..{b} were fsynced as zeros and are not")
            rest = sorted(z.difference(*(range(a, b, 8) for a, b in made.values())))
            runs = sum(1 for n, w in enumerate(rest) if n == 0 or w != rest[n - 1] + 8)
            # A line that did not arrive: the one being made as the machine died, or one that the console lost. What was
            # punched before can cut such a range in pieces.
            lost = 1 + len(set(range(max(made, default=-1) + 1)) - set(made))
            if rest and (rest[-1] - rest[0] >= 16000 * lost or runs > lost + len(made)):
                errs.append(f"h{e}: zeros at {rest[0]}..{rest[-1] + 8} that nobody made")
            elif rest:
                self.inflight += 1
        return errs

    def check(self, scan):
        errs = []
        hz, hs, hb = {}, {}, {}
        seen_n = set()
        sa = {}
        for raw in scan.splitlines():
            p = raw.split()
            if not p:
                continue
            tag, v = p[0], p[1:]
            try:
                v = [int(x) for x in v]
            except ValueError:
                continue
            if tag == "SA":
                sa[v[0]] = v[1]
            elif tag == "SH":
                hz.setdefault(v[0], []).append((v[1], v[2]))
            elif tag == "SH_BAD":
                hb[v[0]] = v[1]
            elif tag == "SH_END":
                hs[v[0]] = v[1]
            elif tag == "SA_BAD":
                errs.append(f"a{v[0]}: content wrong at byte {v[2]} (size {v[1]})")
            elif tag in ("SO_MISSING", "SO_SIZE") and not (self.setup or self.min_gen is not None):
                # The crash hit setup before its final fsync (no SETUP line,
                # no rewrite): an o file need not exist or be whole yet.
                pass
            elif tag in ("SO_BAD", "SO_MISSING", "SO_SIZE"):
                errs.append(f"o: {raw.strip()}")
            elif tag == "SO" and v[2] == 1 << 40:
                # An all-zero block (ZGEN): a punch/zero of it must have been issued, and not before
                # the last fsynced gen. A lost Z line (the kill) counts as in flight.
                k, b = v[0], v[1]
                z = self.o_zero.get((k, b))
                if z is None:
                    self.inflight += 1
                elif z < self.o_sync.get((k, b), 0):
                    errs.append(f"o{k} block {b}: zeroed at gen {z}, older than fsynced gen {self.o_sync[(k, b)]}")
            elif tag == "SO":
                k, b, g = v
                allowed = self.o_allowed.get((k, b), {0})
                if g not in allowed and g > self.max_gen:
                    # The rewrite after the last W line that reached the host:
                    # the kill lost its line on the serial port, not the write.
                    self.inflight += 1
                elif self.min_gen is not None and 0 < g < self.min_gen:
                    # The serial capture began after the workload's first W
                    # lines (seen: it started at W gen 13 while the workload
                    # numbers rewrites from 1), so where gen g went is unknown.
                    self.uncaptured += 1
                elif g not in allowed:
                    errs.append(f"o{k} block {b}: gen {g} was never written there (newest W gen {self.max_gen})")
                elif g < self.o_sync.get((k, b), 0):
                    errs.append(f"o{k} block {b}: gen {g} older than fsynced gen {self.o_sync[(k, b)]}")
            elif tag in ("SN", "SN_BAD"):
                i, size, g = v
                seen_n.add(i)
                if tag == "SN_BAD" and not (size == 0 and i not in self.n):
                    errs.append(f"n{i}: content wrong (size {size})")
                elif i in self.n and size != self.n[i]:
                    errs.append(f"n{i}: size {size} != fsynced {self.n[i]}")
            elif tag == "SX" and (self.setup or self.x_made):
                newest = self.x_made + self.x_last  # the line of one more may have been lost with the kill
                state = {(1, 2): 0, (2, 1): 1}.get(tuple(v))
                if state is None:
                    errs.append(f"exchanged pair: not one directory and one file ({v})")
                elif not any(n % 2 == state for n in range(self.x_sync, newest + 1)):
                    errs.append(f"exchanged pair: {v}, but exchange {self.x_sync} was fsynced and {newest} is the newest")
            elif tag in ("SR", "SR_BAD"):
                k, size, g = v
                if tag == "SR_BAD" or self.t.get((k, g)) != size:
                    errs.append(f"r{k}: not a whole version (size {size}, gen {g})")
        errs += self.check_h(hz, hs, hb)
        for k, size in self.a.items():
            got = sa.get(k)
            if got is None:
                # No parseable SA line: a console line (kernel log) torn into
                # it on the serial port, not a lost file (seen 2026-11-18:
                # "a5: missing" while the fs was whole). The caller rescans.
                errs.append(f"a{k}: no scan line (fsynced {size})")
            elif got == 2 ** 64 - 1:
                errs.append(f"a{k}: missing (fsynced {size})")
            elif got < size:
                errs.append(f"a{k}: size {got} < fsynced {size}")
        for i in self.n:
            if i not in self.unlinked and i not in seen_n:
                errs.append(f"n{i}: fsynced but missing")
        return errs


def main(argv):
    if "--selftest" in argv:
        return selftest()
    mkfs_v = None
    arch, iters, mode, seed, keep = os.environ.get("LEANDROS_TEST_ARCH", "aarch64"), 6, "mix", None, False
    extra_cmd = ""
    linux = loop = False
    known = 0
    keepfail = None
    fixed_cp = fixed_ws = None
    beside = lxcp = full = diozc = False
    zc = 0
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in ("aarch64", "x86_64"):
            arch = a
        elif a == "--iters":
            iters = int(argv[i + 1]); i += 1
        elif a == "--cmdline":
            extra_cmd = argv[i + 1]; i += 1
        elif a == "--mode":
            mode = argv[i + 1]; i += 1
        elif a == "--seed":
            seed = int(argv[i + 1]); i += 1
        elif a == "--crashpt":
            fixed_cp = int(argv[i + 1]); i += 1
        elif a == "--wseed":
            fixed_ws = int(argv[i + 1]); i += 1
        elif a == "--keep":
            keep = True
        elif a == "--keep-fail":
            keepfail = os.path.abspath(argv[i + 1]); i += 1
        elif a == "--loop":
            loop = True
        elif a == "--linux":
            linux = True
        elif a == "--mkfs":
            mkfs_v = argv[i + 1]; i += 1
        elif a == "--beside":
            beside = True
        elif a == "--lxcp":
            lxcp = True
        elif a == "--full":
            full = True
        elif a == "--diozc":
            diozc = True
        else:
            sys.exit(__doc__)
        i += 1
    if linux:
        extra_cmd = (extra_cmd + " f2fs.lxchain=1").strip()
    if diozc:
        extra_cmd = (extra_cmd + " nvme.rw=1 f2fs.diozc=1").strip()  # NVMe disks are read-only without nvme.rw=1
    mnt = f"mount -t f2fs {'-o lxcp ' if lxcp else ''}LABEL={LABEL} /mnt/cr"
    seed = seed if seed is not None else int(time.time())
    rnd = random.Random(seed)
    print(f"f2fscrashtest: seed {seed}, {iters} iterations, mode {mode}", flush=True)
    out = os.environ.get("F2FSCR_OUT", f"/tmp/f2fscr-{arch}{('-' + caller) if caller else ''}")
    os.makedirs(out, exist_ok=True)
    hostclean.track(out, glob="/tmp/f2fscr-*")
    img = os.path.join(out, "cr.img")
    if os.path.exists(img):
        os.unlink(img)
    # Of 64 MiB Linux gives files 20 only (its cleaner keeps the rest), and the workload takes more.
    mib = 128 if lxcp and linux else 64
    if mkfs_v:
        sys.path.insert(0, os.path.join(REPO, "scripts", "f2fslx"))
        import interop
        mo, _mnt, *sz = interop.VARIANTS[mkfs_v]
        with open(img, "wb") as f:
            f.truncate(int(sz[0][:-1]) << {"M": 20, "G": 30}[sz[0][-1]] if sz else mib << 20)
        r = linuxtool.run(["mkfs.f2fs", "-q", "-f", "-l", LABEL, *mo.split(), img], [img], writable=True)
        if r.rc != 0:
            sys.exit(f"mkfs variant {mkfs_v} failed: {(r.stdout + r.stderr).strip()[-200:]}")
        print(f"f2fscrashtest: volume from Linux mkfs.f2fs variant {mkfs_v} ({mo or 'defaults'})", flush=True)
    else:
        subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", img,
                        "--size", f"{mib}M"], check=True, stdout=subprocess.DEVNULL)
        relabel(img)
    pci = "virtio-blk-pci,drive=crdisk" + (",disable-legacy=on" if arch == "aarch64" else "")
    if diozc:
        pci = "nvme,id=nvcr,serial=f2fscr -device nvme-ns,bus=nvcr,drive=crdisk,nsid=1"
    os.environ["LEANDROS_QEMU_EXTRA"] = (os.environ.get("LEANDROS_QEMU_EXTRA", "") +
                                         f" -drive if=none,id=crdisk,format=raw,file={img} -device {pci}").strip()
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
        r = driver.serial_run(c, timeout=t, arch=arch)
        return r

    def hard_kill(meanwhile=None):
        why = driver.hard_kill(meanwhile)
        if why:
            fails.append(why)

    prev = None   # (dir, claims) to verify on the next boot
    pk = {}       # --keep-fail: pre-recovery artefacts of the iteration awaiting its check
    for it in range(iters + 1):
        last = it == iters
        how = None
        cmdline = None
        if not last:
            how = mode if mode != "mix" else ("crashpt" if it % 2 else "kill")
            if how == "crashpt":
                cp = rnd.randint(50, 6000)
                cp = fixed_cp if fixed_cp is not None else cp
                cmdline = (f"f2fs.crashpt={cp} "
                           f"f2fs.crashpt_mount={2 if prev is not None else 1}")
        cmdline = " ".join(x for x in (cmdline, extra_cmd) if x) or None
        boot(cmdline)
        r = run(f"mkdir -p /mnt/cr && {mnt} && echo MOUNT_OK", 120)
        if "MOUNT_OK" not in r["output"]:
            fails.append(f"iter {it}: mount failed: {r['output'][-300:]}")
            hard_kill()
            break
        if lxcp:
            # (the kernel log has the command lines, too: a pattern must not match itself)
            r = run("n=$(dmesg | grep -c \"[c]heckpoints in Linux's form (lxcp)\"); echo LXCP=$n.", 60)
            if not re.search(r"LXCP=[1-9]\d*\.", r["output"]):
                fails.append(f"iter {it}: the mount does not write its checkpoints in Linux's form: {r['output'][-200:]}")
                hard_kill()
                break
        if linux and it == 0:
            # A file that stays: Linux and this kernel both keep records of who owns its blocks, and fsck compares them.
            r = run("cp /bin/f2fstest /mnt/cr/f2fstest && sync && echo COPY_OK", 120)
            if "COPY_OK" not in r["output"]:
                fails.append(f"iter {it}: f2fstest could not be copied to the volume")
                hard_kill()
                break
        if full and it == 0:
            r = run("cd /mnt/cr && mkdir small && i=0; while [ $i -lt 600 ]; do echo $i > small/$i; i=$((i+1)); done; sync; "
                    "i=0; while [ $i -lt 600 ]; do rm small/$i; i=$((i+2)); done; sync; "
                    "cd /; df -k /mnt/cr", 400)
            free = re.search(r"\s(\d+)\s+\d+%\s+/mnt/cr", r["output"])
            mb = int(free.group(1)) // 1024 - 12 if free else 0
            if mb > 0:
                r = run(f"dd if=/dev/zero of=/mnt/cr/fill bs=1M count={mb} 2>/dev/null && sync && echo FILL_OK", 400)
            if mb <= 0 or "FILL_OK" not in r["output"]:
                fails.append(f"iter {it}: the volume could not be filled: {r['output'][-200:]}")
                hard_kill()
                break
        if lxcp and linux and not (full and it == 0):
            run("[ -f /mnt/cr/fill ] && [ $(stat -c %s /mnt/cr/fill) -gt 8388608 ] || dd if=/dev/zero of=/mnt/cr/fill bs=1M count=8 2>/dev/null; sync", 120)
        lg = driver.serial_run("dmesg 2>/dev/null | grep -E 'F2FS.*(roll-forward|journal|packs|crashpoint|emergency|in place|refused)' | tail -5",
                               timeout=30, arch=arch)["output"]
        for l in lg.splitlines():
            if "F2FS" in l:
                print("  log:", l.strip()[:160], flush=True)
        if prev is not None:
            pdir, claims, ppre = prev
            r = run(f"/bin/f2fstest crashscan {pdir}", 300)
            scan = r["output"]
            scans = [scan]
            if "SCAN_DONE" not in scan:
                fails.append(f"iter {it - 1}: crashscan did not finish: {scan[-300:]}")
            else:
                errs = claims.check(scan)
                if errs and all(("no scan line" in e or "fsynced but missing" in e) for e in errs):
                    first_missing = [e for e in errs if "fsynced but missing" in e]
                    # crashscan only reads: a torn console line does not repeat.
                    print("    rescan: " + "; ".join(errs[:4]), flush=True)
                    r2 = run(f"/bin/f2fstest crashscan {pdir}", 300)
                    scans.append(r2["output"])
                    if "SCAN_DONE" in r2["output"]:
                        errs = [e.replace("no scan line", "no scan line twice").replace("fsynced but missing", "fsynced but missing in both scans")
                                for e in claims.check(r2["output"])]
                        # A fsynced file missing from the first post-recovery scan is a durability bug even if a
                        # rescan finds it (a reader saw it gone); only torn console lines may be retried away.
                        if first_missing and not any("fsynced but missing" in e for e in errs):
                            errs += [e.replace("fsynced but missing", "fsynced but missing in the first scan only (transient)") for e in first_missing]
                nclaims = len(claims.a) + len(claims.o_sync) + len(claims.n)
                extra = f"; {claims.inflight} blocks of the in-flight rewrite" if claims.inflight else ""
                if claims.uncaptured:
                    extra += (f"; {claims.uncaptured} blocks of a rewrite older than the capture's "
                              f"first W line (gen {claims.min_gen})")
                print(f"iter {it - 1}: recovered: {'PASS' if not errs else 'FAIL'} "
                      f"({nclaims} durability claims checked{extra})", flush=True)
                for e in errs[:12]:
                    print("    ", e, flush=True)
                if errs:
                    fails.append(f"iter {it - 1}: {len(errs)} recovery errors")
                    if ppre and os.path.exists(ppre):
                        keep_failed(out, ppre, f"it{it - 1}-prelinux", seed, "image before Linux recovery", arch)
            dm = run("dmesg 2>/dev/null | tail -150", 60)["output"] if keepfail and fails else ""
            run(f"rm -rf {pdir}", 300)
            r = run("umount /mnt/cr && sync && echo UMOUNT_OK", 120)
            if keepfail and fails and fails[-1].startswith(f"iter {it - 1}:"):
                kdir = os.path.join(keepfail, f"{arch}-seed{seed}-it{it - 1}")
                os.makedirs(kdir, exist_ok=True)
                for src_, dst_ in ((pk.get("img"), "crashed.img"), (img, "recovered.img"),
                                   (pk.get("work"), "work.txt"), (pk.get("log"), "crash-boot-serial.log"),
                                   (driver.SERIAL_FULL_LOG, "recovery-boot-serial.log")):
                    if src_ and os.path.exists(src_):
                        subprocess.run([*imgclone.CPC, src_, os.path.join(kdir, dst_)], check=False, stderr=subprocess.DEVNULL)
                        if not os.path.exists(os.path.join(kdir, dst_)):
                            shutil.copyfile(src_, os.path.join(kdir, dst_))
                for n_, t_ in enumerate(scans):
                    with open(os.path.join(kdir, f"scan{n_}.txt"), "w") as f:
                        f.write(t_)
                with open(os.path.join(kdir, "dmesg.txt"), "w") as f:
                    f.write(dm)
                with open(os.path.join(kdir, "params.txt"), "w") as f:
                    f.write(f"{pk.get('params')}\nerrors: {fails[-1]}\n")
                print(f"    kept failing iteration in {kdir}", flush=True)
            ok, detail = fsck(img, strict_leaks=True)
            print(f"iter {it - 1}: fsck after recovery + umount: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
            if not ok:
                fails.append(f"iter {it - 1}: fsck after recovery failed")
                keep_failed(out, img, f"it{it - 1}-recovered", seed, "see log", arch)
            if last:
                driver.cmd_stop()
                break
            r = run(f"{mnt} && echo MOUNT_OK", 120)
            if "MOUNT_OK" not in r["output"]:
                fails.append(f"iter {it}: remount failed")
                hard_kill()
                break
        if last:
            driver.cmd_stop()
            break
        if beside:
            r = run("rm -f /root/f2fscr-beside; /bin/fsbench dbwrite /root/f2fscr-beside 300 600 >/dev/null 2>&1 & BP=$!; sleep 2; "
                    "test -d /proc/$BP && test -s /root/f2fscr-beside && echo BESIDE_OK", 60)
            if "BESIDE_OK" not in r["output"]:
                fails.append(f"iter {it}: the writer on the root volume did not start")
                hard_kill()
                break
        # The workload, until the crash.
        d = f"/mnt/cr/w{it}"
        wseed = rnd.randint(1, 10 ** 9)
        wseed = fixed_ws if fixed_ws is not None else wseed
        print(f"iter {it}: params seed={seed} how={how} wseed={wseed} cmdline={cmdline!r}", flush=True)
        ser = driver._Serial()
        try:
            ser.pump(0.2)
            start = len(ser.buf)
            driver._type_line(ser, f"/bin/f2fstest crash {d} {wseed}{' loop' if loop else ' direct' if diozc else ''}", 10.0 * driver.wait_scale(arch))
            if how == "kill":
                secs = rnd.uniform(4, 20)
                ser.pump(secs)
            else:
                ser.pump(180, until=lambda b: b"FSYNC_FAIL" in b[start:] or b"WRITE_FAIL" in b[start:]
                         or b"CRASH " in b[start:])
            # Kill the VM BEFORE taking the capture, and keep draining the held connection until QEMU's end
            # closes. The guest keeps running (printing a claim line, then issuing the op) while the capture is
            # cleaned, the connection closed and the kill delivered; those lines used to be lost, so a punch
            # (Z) of the tail was never seen and the checker blamed LeandrOS for "zeroed, older than fsynced"
            # (lane f2fslxzero: f2fscrashlxv lx2g/lxdir, 24 lost gens, the last line cut mid-word).
            if how == "kill":
                hard_kill(lambda: ser.pump(15))
            text = unsplice(driver._lrc_clean(ser.buf[start:], True))
            if os.environ.get("F2FSCR_OUT"):
                with open(os.path.join(os.environ["F2FSCR_OUT"], f"raw-{it}.bin"), "wb") as f:
                    f.write(bytes(ser.buf[max(0, start - 400):]))
        finally:
            ser.close()
        if how != "kill":
            hard_kill()
        if os.environ.get("F2FSCR_OUT") or linux:
            with open(os.path.join(os.environ.get("F2FSCR_OUT") or out, f"work-{it}.txt"), "w") as f:
                f.write(text)
        claims = Claims()
        claims.parse(text)
        claims.finish()
        if claims.lost_n or claims.inferred_u:
            print(f"    note: {len(claims.lost_n)} N claim line(s) lost on the console (ids {claims.lost_n[:8]}); "
                  f"{claims.inferred_u} unlinks inferred from the slot rule", flush=True)
        ops = text.count("\n")
        print(f"iter {it}: {how}{(' ' + cmdline) if cmdline else ''}: workload printed {ops} lines "
              f"(setup {'done' if claims.setup else 'NOT done'}; {len(claims.a)} append files, "
              f"{len(claims.o_sync)} fsynced blocks, {len(claims.n)} new files)", flush=True)
        if diozc:
            n = max((int(x) for x in re.findall(r"^\s*ZC (\d+)\s*$", text, re.M)), default=0)
            zc += n
            print(f"iter {it}: {n >> 10} KiB written without a copy", flush=True)
        if how == "crashpt" and "FSYNC_FAIL" not in text and "WRITE_FAIL" not in text:
            print("    note: the crash point was not reached within 180 s", flush=True)
        ok, detail = fsck(img, strict_leaks=False)
        print(f"iter {it}: fsck of the crashed image: {'PASS' if ok else 'FAIL'}\n    {detail}", flush=True)
        if not ok:
            fails.append(f"iter {it}: fsck of the crashed image failed")
            keep_failed(out, img, f"it{it}-crashed", seed, f"how={how} wseed={wseed} cmdline={cmdline!r}", arch)
        pre = None
        if linux:
            pre = os.path.join(out, f"pre-linux-{it}.img")
            subprocess.run([*imgclone.CPC, img, pre], check=False, stderr=subprocess.DEVNULL)
            if not os.path.exists(pre):
                shutil.copyfile(img, pre)
            lok, ldet, lknown = linux_after_crash(img, out, it, lambda p: linux_recover(p, out, it, lxcp, claims if HOST_ARCH == arch else None),
                                                  (lambda _: 0) if lxcp else journal_home)
            known += lknown
            print(f"iter {it}: Linux recovery + fsck.f2fs: "
                  f"{'KNOWN (journal not at home; right with it there)' if lknown else 'PASS' if lok else 'FAIL ' + ldet}", flush=True)
            if not lok:
                fails.append(f"iter {it}: Linux recovery: {ldet} (seed={seed} wseed={wseed} how={how} cmdline={cmdline!r})")
                keep_failed(out, img, f"it{it}-linux", seed, f"how={how} wseed={wseed} cmdline={cmdline!r}", arch)
                break
        if keepfail:
            pk = {"params": f"seed={seed} it={it} how={how} wseed={wseed} cmdline={cmdline!r}",
                  "img": os.path.join(out, "keepfail-crashed.img"), "work": os.path.join(out, "keepfail-work.txt"),
                  "log": os.path.join(out, "keepfail-crash-serial.log")}
            for src_, dst_ in ((img, pk["img"]), (driver.SERIAL_FULL_LOG, pk["log"])):
                if os.path.exists(dst_):
                    os.unlink(dst_)
                if os.path.exists(src_):
                    subprocess.run([*imgclone.CPC, src_, dst_], check=False, stderr=subprocess.DEVNULL)
                    if not os.path.exists(dst_):
                        shutil.copyfile(src_, dst_)
            with open(pk["work"], "w") as f:
                f.write(text)
        prev = (d, claims, pre)
    if not keep and os.path.exists(boot_copy):
        os.unlink(boot_copy)
    if diozc and not zc and not fails:
        fails.append("no direct write went without a copy: nothing was tested")
    if known:
        print(f"f2fscrashtest: {known} time(s) Linux could not use the crashed volume because our journal was not at home yet (known; not with lxcp)")
    print(f"f2fscrashtest: {'PASS' if not fails else 'FAIL'} {fails}")
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(hostclean.run(main, sys.argv[1:]))
