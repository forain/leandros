#!/usr/bin/env python3
"""conlosstest.py -- userland console writes are lossless (lane conloss).

The guest `/bin/conloss` writes N numbered lines (`CONLOSS <seq> xxxx..`) to
the console in bursts of 40 lines per write(2). A tty writer blocks when the
UART cannot keep up; it never drops. The host checks the sequence for gaps in
two copies of the stream: what the serial socket client received and what
QEMU itself logged (serial-full.log), so a loss between the guest and QEMU
shows in both and a loss between QEMU and the harness only in the first. A
line that is intact but for a spliced-in kernel line counts as lost too (the
kernel's diagnostics are line-atomic against user writes since lane conloss).
Kernel diagnostic lines interleaved in the flood are not checked (an IRQ-context
console write may drop under back-pressure by design).

    LEANDROS_RUN_ID=x LEANDROS_TEST_ARCH=aarch64 python3 conlosstest.py
env: CONLOSS_LINES (default 20000), CONLOSS_SLEEP_MS (default 0)
"""
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

N = int(os.environ.get("CONLOSS_LINES", "20000"))
SLEEP_MS = int(os.environ.get("CONLOSS_SLEEP_MS", "0"))
NOISE = False  # conlossnoisetest: kernel lines are printed during every run
ROW = re.compile(rb"CONLOSS (\d{6}) x{40}\r?\n")
def gaps(buf: bytes, n: int):
    seen = {int(m.group(1)) for m in ROW.finditer(buf)}
    return sorted(set(range(1, n + 1)) - seen)


def spliced(seg: bytes):
    """Lines of the flood with a CONLOSS row or its payload inside something else
    (a kernel line spliced into a row, or a row into a kernel line)."""
    bad = []
    for ln in seg.split(b"\n"):
        if (b"CONLOSS " in ln or b"x" * 40 in ln) and not re.fullmatch(rb"CONLOSS \d{6} x{40}\r?", ln):
            if not ln.startswith(b"CONLOSS-DONE"):
                bad.append(ln[:200])
    return bad


def segment(buf: bytes) -> bytes:
    """The flood in `buf`: first CONLOSS line through the DONE line."""
    i = buf.find(b"CONLOSS 000001 ")
    j = buf.find(b"CONLOSS-DONE", i) if i >= 0 else -1  # the DONE after the flood's start
    return buf[i:j] if 0 <= i < j else b""


def context(buf: bytes, gap: int) -> bytes:
    """Raw bytes around the first missing line: from the line before it to the next intact one."""
    i = buf.find(b"CONLOSS %06d " % (gap - 1))
    j = buf.find(b"CONLOSS %06d " % (gap + 12), i if i >= 0 else 0)
    return buf[max(i, 0):j if j > i else (i + 1500)][:2500]


ATOM = re.compile(rb"CONATOM ([AB]) y{53}\r?\n")


def atomic_blocks(buf: bytes):
    """Runs of CONATOM lines by writer, in stream order: [(who, count)]."""
    runs = []
    for m in ATOM.finditer(buf):
        w = m.group(1)
        if runs and runs[-1][0] == w:
            runs[-1][1] += 1
        else:
            runs.append([w, 1])
    return runs


LATE_TICK_LIMIT_MS = 1000  # the kernel lets interrupts in after every 1 KiB (90 ms on a 115200-baud UART)


def late_tick_ms(arch, ser):
    """The longest time a busy CPU took no timer tick since the last call; -1 if unknown."""
    out = driver.serial_run("grep '^# mm ' /proc/sysstat", timeout=30, arch=arch, ser=ser).get("output", "")
    m = re.search(r"late_tick_max_ms (\d+)", out)
    return int(m.group(1)) if m else -1


ATOMIC_ROUNDS = 5


def atomic_check(arch, ser):
    """Two 64 KiB console writes must not interleave (console write lock), and the CPU that writes them must keep
    taking its timer tick: it had none for the whole write, more than 2 s on a slow host. A kernel that writes with
    interrupts masked is late every time, a pause of the host is not: the write is repeated while only the tick was late."""
    for n in range(ATOMIC_ROUNDS):
        ok, late = atomic_round(arch, ser)
        if ok or not late:
            return ok
        print(f"  round {n + 1} of {ATOMIC_ROUNDS}: only the timer tick was late")
    print(f"FAIL conloss_atomic: a late timer tick in each of {ATOMIC_ROUNDS} rounds")
    return False


def atomic_round(arch, ser):
    """(passed, only the timer tick was late)"""
    late_tick_ms(arch, ser)  # reading resets it
    start = len(ser.buf)
    r = driver.serial_run("/bin/conloss atomic", timeout=300, arch=arch, ser=ser)
    ser.pump(2.0)
    sock = ser.buf[start:]
    late = late_tick_ms(arch, ser)
    runs = atomic_blocks(sock)
    whole = r["status"] == "ok" and b"CONATOM-DONE bad=0" in sock and len(runs) == 2 and all(c == 1024 for _, c in runs)
    ok = whole and 0 <= late <= LATE_TICK_LIMIT_MS
    only_late = whole and late > LATE_TICK_LIMIT_MS
    print(f"conloss_atomic: {'PASS' if ok else 'LATE' if only_late else 'FAIL'} (status {r['status']}, runs {[(w.decode(), c) for w, c in runs][:8]}, "
          f"longest time without a timer tick {late} ms, limit {LATE_TICK_LIMIT_MS})")
    if not whole:
        # Why: the guest's own notes, and every line of the two writes that is not whole.
        # One changed or cut line also leaves a stretch of `y` that is not 53 long.
        known = re.compile(rb"CONATOM (?:after-kill|probe) write\r?|(?:CONATOM [AB] )?y{53}\r?|z{63}\r?|w{256}\r?")
        odd = [ln[:200] for ln in sock.split(b"\n") if (b"CONATOM" in ln or b"yyyy" in ln) and not known.fullmatch(ln)]
        # Large writes that a kill cut short end anywhere, so `z` stretches are not listed.
        print(f"  guest notes and damaged lines {len(odd)}: {odd[:8]!r}")
    return ok, only_late


SPLIT = re.compile(rb"CONSPLT (\d{6}) s{16}\r?")


def split_check(arch, ser, lines=20000):
    """Lines printed with several write(2) calls stay whole: a kernel line waits for the end of a user line.
    Only conlossnoisetest runs it (it has a source of kernel lines): with no kernel line it proves nothing and fails."""
    start = len(ser.buf)
    r = driver.serial_run(f"/bin/conloss split {lines}", timeout=300, arch=arch, ser=ser)
    sock = ser.buf[start:]
    i = sock.find(b"CONSPLT 0")
    sock = sock[max(i, 0):sock.find(b"CONSPLT-DONE")]
    rows = sock.split(b"\n")
    whole = {int(m.group(1)) for m in map(SPLIT.fullmatch, rows) if m}
    bad = [ln[:200] for ln in rows if (b"CONSPLT" in ln or b"ssss" in ln) and not SPLIT.fullmatch(ln)]
    klines = sum(1 for ln in rows if re.match(rb"\[ *\d+\.\d+\] ", ln))
    ok = r["status"] == "ok" and len(whole) == lines and not bad and klines > 0
    print(f"conloss_split: {'PASS' if ok else 'FAIL'} (status {r['status']}, whole lines {len(whole)}/{lines}, "
          f"cut lines {len(bad)}, kernel lines between them {klines})" + (f" {bad[:4]!r}" if bad else ""))
    return ok


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH")
    ser = driver._Serial()
    fails = []
    try:
        start = len(ser.buf)
        # serial-full.log holds every earlier flood of this VM too: only this run's bytes count.
        try:
            log_off = os.path.getsize(driver.SERIAL_FULL_LOG)
        except OSError:
            log_off = 0
        r = driver.serial_run(f"/bin/conloss {N} 40 {SLEEP_MS}", timeout=600, arch=arch, ser=ser)
        ser.pump(2.0)
        sock = ser.buf[start:]
        out = r.get("output", "")
        m = re.search(r"CONLOSS-DONE lines=(\d+) bytes=(\d+) calls=(\d+) short=(\d+) retry=(\d+)", out)
        full = b""
        try:
            with open(driver.SERIAL_FULL_LOG, "rb") as f:
                full = f.read()
        except OSError:
            pass
        if len(full) < log_off:  # the log shrank: the VM rebooted in between, start from 0
            log_off = 0
        full = full[log_off:]
        gs = gaps(sock, N)
        # QEMU's own logfile can DUPLICATE a byte when the chardev socket takes a
        # partial write (seen on x86_64: +75 bytes in 1.1 MB, socket stream exact),
        # so the log copy is held only to "not shorter than what the socket got";
        # aarch64 logs are byte-exact and also checked for gaps.
        seg_s, seg_f = segment(sock), segment(full)
        gf = gaps(full, N) if arch == "aarch64" else []
        short = max(0, len(seg_s) - len(seg_f))
        # The kernel's own count of console bytes it dropped on the UART.
        d = driver.serial_run("cat /proc/sysstat", timeout=30, arch=arch, ser=ser).get("output", "")
        md = re.search(r"# uartdrop total (\d+) user (\d+)", d)
        user_drops = int(md.group(2)) if md else -1
        sp = spliced(seg_s)
        if sp:
            print(f"  spliced lines {len(sp)}: {sp[:3]!r}")
        conds = {"status": r["status"] == "ok", "done_line": m is not None, "no_splice": not sp, "socket_no_gaps": not gs,
                 "log_no_gaps": not gf, "log_not_shorter": not short, "socket_seg_nonempty": bool(seg_s),
                 "user_drops_0": user_drops == 0}
        ok = all(conds.values())
        if not ok:
            print(f"  failed conditions: {[k for k, v in conds.items() if not v]}; log size {len(full)} "
                  f"DONE at {[x.start() for x in re.finditer(rb'CONLOSS-DONE', full)]} "
                  f"start at {full.find(b'CONLOSS 000001 ')}; sock size {len(sock)}")
            try:
                with open(f"conloss-fail-{os.getpid()}-serial-full.log", "wb") as f:
                    f.write(full)
            except OSError:
                pass
        print(f"conloss_lossless: {'PASS' if ok else 'FAIL'} (lines {N}, status {r['status']}, "
              f"{m.group(0) if m else 'no DONE line'}; socket gaps {len(gs)} {gs[:10]}; "
              f"qemu-log gaps {len(gf)} {gf[:10]} (bytes socket {len(seg_s)} log {len(seg_f)}); {md.group(0) if md else 'no # uartdrop line'})")
        if not atomic_check(arch, ser):
            fails.append("atomic")
        if NOISE and not split_check(arch, ser):
            fails.append("split")
        if not ok:
            fails.append("lossless")
            for name, g, b in (("qemu-log", gf, full), ("socket", gs, sock)):
                if g:
                    print(f"  {name} context around line {g[0]}: {context(b, g[0])!r}")
    finally:
        ser.close()
    print("conloss", "FAIL" if fails else "PASS")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
