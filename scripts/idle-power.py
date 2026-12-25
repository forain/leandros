#!/usr/bin/env python3
"""idle-power.py - what the idle states of an Intel machine that runs LeandrOS cost and save.

  idle-power.py measure --label L [--secs 300] [--no-latency] --out FILE    one window on the running kernel, appended to FILE
  idle-power.py compare FILE...                                              the windows of FILE as a table, the first one is the base

The target is remote.py's (LEANDROS_REMOTE). A window reads /proc/cpuidle and the package energy counter (RAPL) before and after
a sleep on the target; nothing else runs over the network meanwhile. Then /bin/wakelat measures the wake-ups. The idle mode is a boot
option (idle=mwait, cpuidle.governor=teo), so there is one boot per mode; give each the same screen, power supply and load.
"""
import argparse
import json
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
RAPL = "/sys/class/powercap/intel-rapl:0"
MARK = "==idle-power=="
SNAP = f"echo {MARK}; cat /proc/cpuidle; echo energy_uj $(cat {RAPL}/energy_uj); echo energy_range $(cat {RAPL}/max_energy_range_uj)"
BATTERY = "; for f in /sys/class/power_supply/BAT*; do echo battery $(cat $f/status) $(cat $f/power_now); done"


def parse_snap(text):
    """One reading: mode, governor, package counters in us, energy in uJ, and time and entries per state over all CPUs."""
    s = {"pkg": {}, "time_us": {}, "usage": {}, "cpus": 0, "energy_uj": None, "energy_range": None, "battery": None}
    names, cpus, table = {}, set(), False
    for line in text.splitlines():
        w = line.split()
        if not w:
            continue
        if w[0] == "driver:":
            s["driver"] = w[1]
        elif w[0] == "governor:":
            s["governor"] = w[1]
        elif w[0] == "package":
            s["pkg"] = {k[:-3]: int(v) for k, v in (x.split("=") for x in w[1:])}
        elif line.startswith("cpu state usage"):
            table = True
        elif w[0] in ("energy_uj", "energy_range"):
            table = False
            s[w[0]] = int(w[1]) if len(w) > 1 and w[1].isdigit() else None
        elif w[0] == "battery":
            s["battery"] = {"status": w[1], "uw": int(w[2])} if len(w) == 3 and w[2].isdigit() else None
        elif table and len(w) == 4 and all(x.isdigit() for x in w):
            n = names.get(int(w[1]), w[1])
            cpus.add(w[0])
            s["usage"][n] = s["usage"].get(n, 0) + int(w[2])
            s["time_us"][n] = s["time_us"].get(n, 0) + int(w[3])
        elif not table and line.startswith("  ") and len(w) >= 2 and w[0].isdigit():
            names[int(w[0])] = w[1]
    s["cpus"] = len(cpus)
    if "driver" not in s:
        raise ValueError("no /proc/cpuidle in the reading")
    return s


def window(a, b):
    """The figures between two readings of one boot. The time is the package's own clock, so the ssh round trips do not count."""
    if "tsc" not in a["pkg"] or "tsc" not in b["pkg"]:
        raise ValueError("no package counters: not bare metal, or a CPU model that is not in the table")
    us = b["pkg"]["tsc"] - a["pkg"]["tsc"]
    if us <= 0:
        raise ValueError("the clock went back: the machine was restarted in the window")
    r = {"driver": b["driver"], "governor": b["governor"], "secs": us / 1e6, "watts": None}
    if a["energy_uj"] is not None and b["energy_uj"] is not None:
        e = b["energy_uj"] - a["energy_uj"]
        if e < 0:                                   # the counter has 32 bits: one wrap
            e += b["energy_range"] or 0
        r["watts"] = e / us if e >= 0 else None
    r["pkg_pct"] = {k: 100 * (v - a["pkg"].get(k, 0)) / us for k, v in b["pkg"].items() if k != "tsc"}
    n = max(b["cpus"], 1)
    r["cpu_pct"] = {k: 100 * (v - a["time_us"].get(k, 0)) / us / n for k, v in b["time_us"].items()}
    r["entries_per_s"] = sum(v - a["usage"].get(k, 0) for k, v in b["usage"].items()) * 1e6 / us
    bat = b["battery"]
    r["battery_watts"] = bat["uw"] / 1e6 if bat and bat["status"] == "Discharging" else None
    return r


def parse_wakelat(text):
    """name -> [median, p90] in us, and whether the program passed."""
    lat = {m[1]: [float(m[2]), float(m[3])] for m in
           re.finditer(r"^wakelat: (\S+): (?:PASS|FAIL) median=([\d.]+)us p90=([\d.]+)us", text, re.M)}
    return lat, re.search(r"^wakelat: PASS\s*$", text, re.M) is not None


def table(rows):
    def num(v, f="{:.2f}"):
        return "-" if v is None else f.format(v)
    out = [["", *(r["label"] for r in rows)], ["mode", *(f"{r['driver']}/{r['governor']}" for r in rows)],
           ["window s", *(num(r["secs"], "{:.0f}") for r in rows)], ["package W", *(num(r["watts"]) for r in rows)],
           ["  change %", *(num(100 * (r["watts"] / rows[0]["watts"] - 1), "{:+.1f}") if r["watts"] and rows[0]["watts"] else "-" for r in rows)],
           ["battery W", *(num(r["battery_watts"]) for r in rows)], ["idle entries/s", *(num(r["entries_per_s"], "{:.0f}") for r in rows)]]
    for title, key in (("CPU % ", "cpu_pct"), ("package % ", "pkg_pct")):
        for k in dict.fromkeys(k for r in rows for k in r[key]):
            out.append([title + k, *(num(r[key].get(k), "{:.1f}") for r in rows)])
    for k in dict.fromkeys(k for r in rows for k in r.get("latency", {})):
        out.append([f"{k} median/p90 us", *("/".join(f"{x:.1f}" for x in r["latency"][k]) if k in r.get("latency", {}) else "-" for r in rows)])
    if any("latency_ok" in r for r in rows):
        out.append(["wakelat", *({True: "PASS", False: "FAIL"}.get(r.get("latency_ok"), "-") for r in rows)])
    w = [max(len(r[i]) for r in out) for i in range(len(out[0]))]
    return "\n".join("  ".join(c.ljust(w[i]) if i == 0 else c.rjust(w[i]) for i, c in enumerate(r)).rstrip() for r in out)


def remote(cmd, timeout):
    r = subprocess.run([sys.executable, os.path.join(HERE, "remote.py"), "run", cmd], capture_output=True, text=True, errors="replace",
                       stdin=subprocess.DEVNULL, timeout=timeout)
    return r.returncode, r.stdout, r.stderr


def measure(a):
    rc, out, err = remote(f"{SNAP}; sleep {a.secs}; {SNAP}{BATTERY}", a.secs + 120)
    parts = out.split(MARK)
    if rc or len(parts) != 3:
        sys.exit(f"idle-power: the window failed (status {rc}): {err.strip()[-300:]}")
    try:
        r = {"label": a.label, **window(parse_snap(parts[1]), parse_snap(parts[2]))}
    except ValueError as e:
        sys.exit(f"idle-power: {e}")
    if r["watts"] is None:
        print("idle-power: no energy counter on the target (CONFIG_INTEL_RAPL), the power is missing", file=sys.stderr)
    if not a.no_latency:
        _, out, _ = remote("/bin/wakelat quick", 180)
        r["latency"], r["latency_ok"] = parse_wakelat(out)
        if not r["latency"]:
            print("idle-power: /bin/wakelat gave no figures", file=sys.stderr)
    with open(a.out, "a") as f:
        f.write(json.dumps(r) + "\n")
    print(table([r]))


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    m = sub.add_parser("measure")
    m.add_argument("--label", required=True)
    m.add_argument("--secs", type=int, default=300)
    m.add_argument("--no-latency", action="store_true")
    m.add_argument("--out", required=True)
    sub.add_parser("compare").add_argument("files", nargs="+")
    a = p.parse_args()
    if a.cmd == "measure":
        return measure(a)
    rows = [json.loads(x) for f in a.files for x in open(f) if x.strip()]
    if not rows:
        sys.exit("idle-power: no windows in the files")
    print(table(rows))


if __name__ == "__main__":
    main()
