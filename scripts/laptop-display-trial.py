#!/usr/bin/env python3
"""Helpers for display trials on a real Intel laptop, run from the build machine.

The machine is the one scripts/remote.py talks to ($LEANDROS_REMOTE). Nothing
here deploys a kernel; see the skill laptop-deploy-kernel for that.

  snapshot FILE           save /proc/i915 and the display lines of the console log
  compare BEFORE AFTER    what changed between two snapshots; exit 1 on a fault
  crc KLOG                judge the pipe CRCs of `i915test ytc` or `ytcb`
  boots N --out DIR       boot the armed trial N times (i915.ccs=1) and keep each log
"""
import argparse
import os
import re
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
KLOG_MARK = "== console log =="
KLOG_RE = "underrun|breaker|extpipe:|outputs:|addfb|hpd|link-status"

# GETPARAM answers for parameters the driver does not have: every process that
# opens a GPU context asks them.
PROBE = re.compile(r"ioctl 0x46 GETPARAM -(19|22) ")


def parse_snapshot(text):
    """(counters, error lines by sequence number, console log lines)."""
    proc, _, klog = text.partition(KLOG_MARK)
    vals, errs = {}, {}
    for line in proc.splitlines():
        m = re.match(r"uapi_err #(\d+) ", line)
        if m:
            errs[int(m.group(1))] = line
            continue
        m = re.match(r"(\w+) (\d+)$", line)
        if m:
            vals[m.group(1)] = int(m.group(2))
        elif line.startswith("extpipe:"):
            u = re.search(r"underruns B/C (\d+)/(\d+)", line)
            t = re.search(r"tripped (\d)", line)
            if u:
                vals["underruns_b"], vals["underruns_c"] = int(u.group(1)), int(u.group(2))
            if t:
                vals["tripped"] = int(t.group(1))
            vals["extpipe_lit"] = sum(1 for s in re.findall(r"\b[BC] (DDI\d|off)\b", line) if s != "off")
        elif line.startswith("extflip:"):
            pipes = re.findall(r"flips \d+ stuck (\d+) underrun irqs (\d+)", line)
            vals["extflip_stuck"] = sum(int(p[0]) for p in pipes)
            vals["extflip_underrun_irqs"] = sum(int(p[1]) for p in pipes)
        elif line.startswith("hpd:"):
            h = re.match(r"hpd: gen (\d+) storms (\d+)", line)
            if h:
                vals["hpd_gen"], vals["hpd_storms"] = int(h.group(1)), int(h.group(2))
    return vals, errs, [l for l in klog.splitlines() if l.strip()]


def cursor_blocks(raw):
    """Blocks of a BUF_CFG value (start | end-1 << 16), 0 for none."""
    return ((raw >> 16) & 0x7FF) - (raw & 0x7FF) + 1 if raw else 0


def compare(before, after):
    """(report lines, faults)."""
    a, ea, ka = parse_snapshot(before)
    b, eb, kb = parse_snapshot(after)
    out, faults = [], []
    for k in ("uapi_errors", "underruns_b", "underruns_c", "tripped", "extflip_stuck",
              "extflip_underrun_irqs", "hpd_gen", "hpd_storms",
              "extpipe_lit", "cursor_size"):
        if k in a or k in b:
            out.append(f"{k}: {a.get(k, '-')} -> {b.get(k, '-')}")
    if "ddb_cursor" in b:
        out.append(f"cursor display buffer: {cursor_blocks(a.get('ddb_cursor', 0))} -> {cursor_blocks(b['ddb_cursor'])} blocks")
    for k in ("underruns_b", "underruns_c", "extflip_stuck", "extflip_underrun_irqs", "hpd_storms"):
        if b.get(k, 0) > a.get(k, 0):
            faults.append(f"{k} grew")
    if b.get("tripped"):
        faults.append("the underrun breaker tripped")
    added = b.get("uapi_errors", 0) - a.get("uapi_errors", 0)
    new = [eb[n] for n in sorted(eb) if n not in ea and n >= a.get("uapi_errors", 0)]
    for line in new:
        kind = "parameter probe" if PROBE.search(line) else "LOOK AT THIS"
        out.append(f"  {kind}: {line}")
        if kind != "parameter probe":
            faults.append("an i915 call failed: " + line)
    if added > len(new):
        out.append(f"  {added - len(new)} more errors left the ring of 8; repeat with a shorter step")
    seen = set(ka)
    for line in kb:
        if line not in seen and re.search("underrun|breaker|link-status", line):
            out.append("  log: " + line)
            if "breaker" in line:
                faults.append(line)
    return out, faults


CRC = re.compile(r"kms: crc (?:pipe [BC] )?fb \d+ tiling=(\w+) \d+x\d+ .*?RES \[([0-9a-fA-F, ]+)\](?: underruns (\d+))?")


def judge_crc(klog):
    """(report lines, passed) for the last run of `i915test ytc|ytcb`: seven flips, linear between
    each of the compressed cases."""
    rows = [(m.group(1), m.group(2), m.group(3)) for m in map(CRC.search, klog.splitlines()) if m][-7:]
    if [r[0] for r in rows] != ["Linear", "YCcs"] * 3 + ["Linear"]:
        return [f"not the seven flips of i915test ytc/ytcb (i915.kmscrc=1, i915.ccs=1?): {[r[0] for r in rows]}"], False
    crc = [r[1].replace(" ", "") for r in rows]
    linear = {crc[i] for i in (0, 2, 4, 6)}
    out, ok = [], True
    for name, good in (("the four linear flips agree", len(linear) == 1),
                       ("CCS with a clear aux surface equals linear", crc[1] == crc[0]),
                       ("control: a linear layout declared CCS differs", crc[3] != crc[0])):
        out.append(f"{'PASS' if good else 'FAIL'}  {name}")
        ok &= good
    out.append(f"info  CCS with a mis-laid aux surface {'differs' if crc[5] != crc[0] else 'equals linear'}")
    under = [int(r[2]) for r in rows if r[2] is not None]
    if under:
        good = max(under) == min(under)
        out.append(f"{'PASS' if good else 'FAIL'}  no underrun during the flips ({min(under)} -> {max(under)})")
        ok &= good
    return out, ok


def remote(*args, check=True, timeout=600):
    p = subprocess.run([sys.executable, os.path.join(HERE, "remote.py"), *args], capture_output=True, text=True,
                       errors="replace", timeout=timeout)
    if check and p.returncode:
        sys.exit(f"remote.py {' '.join(args)} failed ({p.returncode}): {p.stderr.strip()[-500:]}")
    return p


def snapshot_text():
    return remote("run", f"cat /proc/i915; echo '{KLOG_MARK}'; sync; espctl klog | grep -a -E '{KLOG_RE}' || true").stdout


def boots(n, out, wait=180, settle=60):
    os.makedirs(out, exist_ok=True)
    used = 0
    for i in range(1, n + 1):
        remote("espctl", "arm")
        if remote("reboot", "--no-logs", check=False, timeout=900).returncode:
            print(f"boot {i}/{n}: DID NOT COME BACK. Note what the screen shows, power-cycle (the good entry "
                  "boots), then run `remote.py logs` and read klog-all.txt for the last ccstrace line.")
            return 1
        if "i915.ccs=1" not in remote("run", "cat /proc/cmdline").stdout.split():
            sys.exit(f"boot {i}: the running kernel has no i915.ccs=1; deploy the trial with it first")
        # The hang struck when the compositor started using the display: wait for its first
        # compressed framebuffer, then see that the machine still answers a while later.
        end = time.monotonic() + wait
        while True:
            log = remote("run", "sync; espctl klog").stdout
            seen = "modifier Y_TILED_CCS" in log
            if seen or time.monotonic() > end:
                break
            time.sleep(5)
        time.sleep(settle)
        if remote("run", "true", check=False, timeout=120).returncode:
            print(f"boot {i}/{n}: STOPPED ANSWERING after the boot. Power-cycle and run `remote.py logs`.")
            return 1
        log = remote("run", "sync; espctl klog").stdout
        with open(os.path.join(out, f"boot-{i}.txt"), "w") as f:
            f.write(log)
        used += seen
        bad = [l for l in log.splitlines() if "breaker" in l]
        print(f"boot {i}/{n}: alive; compressed framebuffer {'used' if seen else 'NOT seen'}"
              + (f"; {bad[-1]}" if bad else ""))
    print(f"{n} boots, none hung; a compressed framebuffer in {used}. Logs in {out}")
    return 0 if used == n else 1


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("snapshot").add_argument("file")
    p = sub.add_parser("compare")
    p.add_argument("before")
    p.add_argument("after")
    sub.add_parser("crc").add_argument("klog")
    p = sub.add_parser("boots")
    p.add_argument("n", type=int)
    p.add_argument("--out", required=True)
    a = ap.parse_args()
    if a.cmd == "boots":
        return boots(a.n, a.out)
    if a.cmd == "snapshot":
        with open(a.file, "w") as f:
            f.write(snapshot_text())
        return 0
    read = lambda path: open(path, errors="replace").read()
    if a.cmd == "crc":
        out, ok = judge_crc(read(a.klog))
        print("\n".join(out))
        return 0 if ok else 1
    out, faults = compare(read(a.before), read(a.after))
    print("\n".join(out))
    print("FAULTS: " + "; ".join(faults) if faults else "no fault")
    return 1 if faults else 0


if __name__ == "__main__":
    sys.exit(main())
