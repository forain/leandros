"""A caller that may not sleep must never stall the f2fs mount table (lane f2fsatomic).

Reproduces the wifi-brcmf pattern: `ktest=spinfw` starts a kthread that, once a second, holds a
spin lock and reads /etc/brcmf.ctl through request_firmware (-> VFS_OPEN from atomic context).
The root disk's writes are throttled (LEANDROS_ROOTFS_BPS_WRITE, default 600000 B/s) and a
bulk write (F2FSATOMIC_MB MiB, default 100) runs while a probe loop times `cat`/`ls`.
Before the fix every such open counted as a writer, hit cp_throttle and ran a locked
checkpoint (56-200 s F2FS_MOUNTS holds). Gates: worst probe < 500 ms, no
reader waits >= 500 ms for another request of the disk, no VIRTIO_BLK* [LOCKHOLD] >= 1 s that is
longer than the one request it covers, no `[F2FS] long hold`
>= 1000 ms in the serial log, no `[WDOG]` line that a pause of the host does not explain (hostpause.py).
Usage: LEANDROS_RUN_ID=<id> python3 f2fsatomictest.py [aarch64|x86_64]
"""
import hostpause
import imgclone
import glob, os, re, shutil, subprocess, sys, threading, time
import driver
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
RUN_ID = os.environ.get("LEANDROS_RUN_ID", "")
LOG = f"/tmp/leandros{'-' + RUN_ID if RUN_ID else ''}-serial-full.log"
MB = int(os.environ.get("F2FSATOMIC_MB", "100"))
GATE_CS = int(os.environ.get("F2FSATOMIC_GATE_CS", "50"))
PID_FILE = LOG.replace("serial-full.log", "qemu.pid")
CMDLINE = "ktest=spinfw virtio_blk.slow_ms=900 sched.tickcyc=1"

# STEAL_CS is for the reader of a failure only, no gate uses it: how long the host kept the guest's CPUs (all together,
# /proc/stat) from running during the worst probe. 0 with a long probe: there was no such pause, or the host does not tell. Host page
# faults and swapping do not count as such. AT_CS and CAT_CS: the uptime when that probe began, to find it among the serial log's
# time stamps, and the part of it that `cat` took; the rest is `ls`. RUN_CS: the CPU time of the two programs in it (the
# shell's cutime + cstime). Near the length of the probe: they ran, but slowly. Far below it: they waited, and WATCH names for
# what, if one program lasted over about 200 ms: a second shell looks every 100 ms at the newest process, without a fork or a
# file of the disk, and notes uptime:name:state:wchan:syscall. LATE: the late timer ticks (host 1: the host's doing, 0: the kernel's).
GUEST = (
    "rm -rf /root/atom; mkdir -p /root/atom; "
    f"(dd if=/dev/zero of=/root/atom/a bs=1M count={MB} 2>/dev/null; touch /root/atom/done) & "
    "rm -f /tmp/atomw; mkfifo /tmp/atomw; exec 9<>/tmp/atomw; "
    "(o=0; k=0; i=0; l=0; w=; while ! read -t 0.1 -u 9 _; do l=$((l+1)); read -r _ _ _ _ p < /proc/loadavg; "
    "if [ \"$p\" != \"$o\" ]; then o=$p; k=0; continue; fi; k=$((k+1)); [ $k -lt 2 ] && continue; "
    "c=; read -r _ c s _ < /proc/$p/stat; case $c in ''|'(sleep)'|'(dd)') continue;; esac; "
    "y=; read -r y _ < /proc/$p/syscall; h=; read -r h < /proc/$p/wchan; read u _ < /proc/uptime; "
    "w=\"$w$u:$c:$s:$h:$y \"; i=$((i+1)); [ $i -gt 24 ] && w=${w#* }; done 2>/dev/null; echo \"WATCH $l looks: $w\") & "
    "worst=0; n=0; stolen=0; at=0; cat=0; run=0; read a _ < /proc/uptime; echo ATOMSYNC=${a/./}; "
    "while [ ! -e /root/atom/done ]; do "
    "read -r _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ u0 k0 _ < /proc/$$/stat; read a _ < /proc/uptime; read -r _ _ _ _ _ _ _ _ s0 _ < /proc/stat; cat /etc/hostname > /dev/null; read m _ < /proc/uptime; ls /root > /dev/null; "
    "read b _ < /proc/uptime; read -r _ _ _ _ _ _ _ _ s1 _ < /proc/stat; read -r _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ u1 k1 _ < /proc/$$/stat; "
    "d=$(( 10#${b/./} - 10#${a/./} )); [ $d -gt $worst ] && worst=$d && stolen=$((s1 - s0)) && run=$((u1 + k1 - u0 - k0)) && at=$((10#${a/./})) && cat=$(( 10#${m/./} - 10#${a/./} )); n=$((n+1)); sleep 1; done; "
    "echo WORST_CS=$worst PROBES=$n STEAL_CS=$stolen AT_CS=$at CAT_CS=$cat RUN_CS=$run; "
    "echo >&9; exec 9>&-; wait $!; grep late_tick /proc/rqhold | while read -r l; do echo \"LATE $l\"; done"
)


class HostView(threading.Thread):
    """What the host gave QEMU, every 100 ms, for the reader of a failure: the steal time above says nothing under emulation. Linux
    hosts only; silent elsewhere."""
    def __init__(self):
        super().__init__(daemon=True)
        self.rows, self.sync, self.end = [], None, threading.Event()

    def look(self, pid):
        t = {}
        for f in glob.glob(f"/proc/{pid}/task/*/schedstat"):
            try: t[f.split("/")[4]] = [int(x) / 1e6 for x in open(f).read().split()[:2]]
            except (OSError, ValueError): pass  # the thread has ended
        psi = {}
        for k in ("cpu", "memory", "io"):
            try: psi[k] = int(re.search(r"some .*total=(\d+)", open(f"/proc/pressure/{k}").read()).group(1)) / 1e3
            except (OSError, AttributeError): pass  # a host without it
        return time.monotonic(), t, psi, int(open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()[9])

    def run(self):
        pos = 0
        while not self.end.wait(0.1):
            try:
                self.rows.append(self.look(int(open(PID_FILE).read())))
                if self.sync is None:
                    with open(LOG, "rb") as f:
                        f.seek(pos); new = f.read()
                    m = re.search(rb"ATOMSYNC=(\d+)\s", new)
                    if m: self.sync = time.monotonic() - int(m.group(1)) / 100
                    pos += max(0, len(new) - 40)
            except (OSError, ValueError, IndexError):
                continue  # no QEMU now, or no such files here

    def tell(self, at, length):
        """The report for `length` seconds from the guest's uptime `at` on, and 0.2 s on both sides."""
        if self.sync is None: return
        a, b = self.sync + at - 0.2, self.sync + at + length + 0.2
        w = [r for r in list(self.rows) if a <= r[0] <= b]
        if len(w) < 2: return
        (t0, th0, p0, f0), (t1, th1, p1, f1) = w[0], w[-1]
        busy = sorted(((v[0] - th0[k][0], v[1] - th0[k][1]) for k, v in th1.items() if k in th0), reverse=True)[:5]
        gap = max(y[0] - x[0] for x, y in zip(w, w[1:]))
        print(f"host, {(t1 - t0) * 1000:.0f} ms around it: QEMU's busiest threads ran/waited for a CPU (ms) "
              + " ".join(f"{r:.0f}/{q:.0f}" for r, q in busy) + f"; {f1 - f0} major faults; some task waited (ms) for "
              + " ".join(f"{k} {p1[k] - p0[k]:.0f}" for k in p1 if k in p0) + f"; longest gap between looks {gap * 1000:.0f} ms")


def drv(*args, timeout=200, env=None):
    try:
        p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=REPO)
    except subprocess.TimeoutExpired:
        return 124, f"driver {args[0]} timed out after {timeout}s"
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    out = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp/ffsession"), f"f2fsatomic-{RUN_ID or arch}")
    os.makedirs(out, exist_ok=True)
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(REPO, f"leandros-limine-{arch}.img")
    img = os.path.join(out, f"f2fsatomic-{arch}.img")
    if os.path.exists(img): os.unlink(img)
    if subprocess.run([*imgclone.CPC, src, img], stderr=subprocess.DEVNULL).returncode != 0:
        shutil.copyfile(src, img)
    subprocess.run([os.path.join(REPO, "scripts", "set-image-cmdline.sh"), img, CMDLINE],
                   check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ, LEANDROS_DISK_IMAGE=img,
               LEANDROS_ROOTFS_BPS_WRITE=os.environ.get("LEANDROS_ROOTFS_BPS_WRITE", "600000"))
    ok = True
    drv("stop", timeout=120)
    host = HostView()
    try:
        rc, o = drv("start", arch, timeout=400, env=env)
        if rc != 0:
            print("FAIL: boot\n" + o[-800:]); ok = False
        elif drv("login", "root", "root", "240", timeout=300)[0] != 0:
            print("FAIL: root login"); ok = False
        else:
            host.start()
            rc, o = drv("run", GUEST, "1500", arch, env=env, timeout=1600)
            m = re.search(r"WORST_CS=(\d+) PROBES=(\d+) STEAL_CS=(\d+) AT_CS=(\d+) CAT_CS=(\d+) RUN_CS=(\d+)", o)
            if not m:
                ok = False; print("FAIL: no WORST_CS line\n" + o[-400:])
            else:
                worst, n, stolen, at, cat, run = (int(g) for g in m.groups())
                print(f"worst probe {worst * 10} ms over {n} probes (gate {GATE_CS * 10} ms); the host kept the CPUs from running for {stolen * 10} ms in it; it began at {at / 100:.2f} s of uptime, cat took {cat * 10} ms of it")
                print(f"its programs had {run * 10} ms of CPU time")
                host.tell(at / 100, worst / 100)
                for l in re.findall(r"^(?:WATCH \d+ looks|LATE #).*", o, re.M): print(l.strip()[:1500])
                if worst >= GATE_CS or n < 3:
                    ok = False; print("FAIL: probe stall too long")
        log = open(LOG, "rb").read().decode("utf-8", "replace")
        holds = [int(x) for x in re.findall(r"\[F2FS\] long hold (\d+) ms", log)]
        print(f"long holds: {sorted(holds)[-5:]}  spinfw polls: {len(re.findall(r'spinfw: \d+ polls', log))}")
        if any(h >= 1000 for h in holds):
            ok = False; print("FAIL: a long hold >= 1 s")
        # virtio-blk has one lane per kind of request, held for one request of at most 256 KiB
        # (~440 ms at the throttle). A host that takes seconds for one flush or write (a Raspberry
        # Pi writing its SD card) makes that lane's hold as long, and the driver logs the request
        # (slow_ms above); a longer hold covers more than one request. Readers must not notice.
        slow = {}
        for t, ms in re.findall(r"slow request: type (\d+) sector \d+ completed after (\d+) ms", log):
            slow.setdefault({"0": "RD", "1": "WR", "4": "FLUSH"}.get(t, t), []).append(int(ms))
        lh = [(n, int(x)) for n, x in re.findall(r"\[LOCKHOLD\] VIRTIO_BLK_(\w+): .*?held it (\d+) ms", log)]
        print(f"VIRTIO_BLK lane holds: {sorted(lh, key=lambda h: h[1])[-3:]}  slow requests: { {k: max(v) for k, v in slow.items()} }")
        for n, h in lh:
            if h >= 1000 and (n in ("RD", "ATOMIC") or h > max(slow.get(n, [0])) + 200):
                ok = False; print(f"FAIL: a VIRTIO_BLK_{n} hold of {h} ms")
        lw = [int(x) for x in re.findall(r"\[LOCKWAIT\] VIRTIO_BLK_(?:RD|ATOMIC): .*?slept (\d+) ms", log)]
        if lw:
            ok = False; print(f"FAIL: readers waited {sorted(lw)[-3:]} ms for the disk")
        faults, silent, pauses = hostpause.wdog(log)
        for p in pauses[:12]: print(f"the host paused a CPU: {p[:300]}")
        if faults or silent:
            ok = False; print("FAIL: watchdog line in the serial log that a pause of the host does not explain")
            for l in (faults + silent)[:12]: print("  " + l[:300])
            keep = os.path.join(out, "serial.log"); open(keep, "w").write(log); print("serial log kept: " + keep)
        # The kernel's ktest lines go straight to the UART (no console lock) and a "start"
        # line can be lost in boot-time output; a "N polls" line (every 30 s) proves the
        # thread ran, so that is the evidence, not the one-shot start line.
        if not driver.full_log_has(log, "spinfw: start") and not re.search(r"spinfw: \d+ polls", log):
            ok = False; print("FAIL: the spinfw knob never started")
    finally:
        host.end.set()
        drv("stop", timeout=60)
    print("PASS" if ok else "FAIL")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
