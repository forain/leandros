#!/usr/bin/env python3
"""idle-power.py - what the idle states of an Intel machine that runs LeandrOS cost and save.

  idle-power.py measure --label L [--secs 300] [--no-latency] --out FILE    one window on the running kernel, appended to FILE
  idle-power.py compare FILE...                                              the windows of FILE as a table, the first one is the base
  idle-power.py series --out FILE [--secs 300] [--settle 120] [--modes hlt,c1e,mwait,teo,hlt] [--via-linux USER@HOST] [--dry-run]
      boots every mode in turn as a trial kernel (remote.py deploy-kernel, the build in target/), measures it, then drops the
      trial and reboots into the kernel that was there before. --dry-run only prints the commands.

The target is remote.py's (LEANDROS_REMOTE). A window reads /proc/cpuidle and the package energy counter (RAPL) before and after
a sleep on the target; nothing else runs over the network meanwhile. Then /bin/wakelat measures the wake-ups. The idle mode is a boot
option (idle=mwait, cpuidle.governor=teo), so there is one boot per mode; give each the same screen, power supply and load.
The machine must run LeandrOS on the hardware itself: a virtual machine always halts, whatever the options say.
"""
import argparse
import json
import os
import re
import shlex
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
RAPL = "/sys/class/powercap/intel-rapl:0"
MARK = "==idle-power=="
# name -> (kernel options, driver and governor that /proc/cpuidle then shows)
MODES = {"hlt": ("idle=hlt", "halt", "ladder"),
         "c1e": ("idle=mwait cpuidle.max=C1E", "intel_idle", "ladder"),
         "mwait": ("idle=mwait", "intel_idle", "ladder"),
         "teo": ("idle=mwait cpuidle.governor=teo", "intel_idle", "teo")}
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


def plan(modes, via_linux):
    """The steps of a series: (label, mode, deploy command), then the commands that put the old kernel back."""
    names = [m for m in modes.split(",") if m]
    unknown = [m for m in names if m not in MODES]
    if unknown or not names:
        raise ValueError(f"unknown mode {','.join(unknown) or '(none)'}: one of {', '.join(MODES)}")
    via = ["--via-linux", via_linux] if via_linux else []
    steps = [(f"{m}-{names[:i + 1].count(m)}", m, ["deploy-kernel", "--arch", "x86_64", "--append", MODES[m][0], *via, "--reboot"])
             for i, m in enumerate(names)]
    return steps, [["discard"], ["reboot", *via]]


def wrong_mode(mode, text):
    """Why the kernel that answered is not in `mode`, or None."""
    try:
        s = parse_snap(text)
    except ValueError as e:
        return str(e)
    _, driver, governor = MODES[mode]
    got = (s.get("driver"), s.get("governor"))
    return None if got == (driver, governor) else f"/proc/cpuidle says driver {got[0]}, governor {got[1]}; {mode} needs {driver}, {governor}"


def series(a):
    try:
        steps, back = plan(a.modes, a.via_linux)
    except ValueError as e:
        sys.exit(f"idle-power: {e}")
    tool = [sys.executable, os.path.join(HERE, "remote.py")]
    if a.dry_run:
        for label, _, cmd in steps:
            print("remote.py", shlex.join(cmd))
            print(f"idle-power.py measure --label {label} --secs {a.secs} --out {a.out}   (after {a.settle} s)")
        for cmd in back:
            print("remote.py", shlex.join(cmd))
        return 0
    try:
        for label, mode, cmd in steps:
            if subprocess.run([*tool, *cmd], stdin=subprocess.DEVNULL).returncode:
                sys.exit(f"idle-power: {label}: the trial kernel did not come up")
            why = wrong_mode(mode, remote("cat /proc/cpuidle", 60)[1])
            if why:
                sys.exit(f"idle-power: {label}: {why}")
            time.sleep(a.settle)
            measure(argparse.Namespace(label=label, secs=a.secs, no_latency=a.no_latency, out=a.out))
    finally:
        print("idle-power: back to the kernel from before", file=sys.stderr)
        for cmd in back:
            if subprocess.run([*tool, *cmd], stdin=subprocess.DEVNULL).returncode:
                print(f"idle-power: `remote.py {shlex.join(cmd)}` failed: do it by hand", file=sys.stderr)
                break
    with open(a.out) as f:
        print(table([json.loads(x) for x in f if x.strip()]))


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    m = sub.add_parser("measure")
    m.add_argument("--label", required=True)
    m.add_argument("--secs", type=int, default=300)
    m.add_argument("--no-latency", action="store_true")
    m.add_argument("--out", required=True)
    sub.add_parser("compare").add_argument("files", nargs="+")
    s = sub.add_parser("series")
    s.add_argument("--out", required=True)
    s.add_argument("--secs", type=int, default=300)
    s.add_argument("--settle", type=int, default=120)
    s.add_argument("--modes", default="hlt,c1e,mwait,teo,hlt")
    s.add_argument("--via-linux", default=os.environ.get("LEANDROS_DUALBOOT_LINUX"))
    s.add_argument("--no-latency", action="store_true")
    s.add_argument("--dry-run", action="store_true")
    a = p.parse_args()
    if a.cmd == "measure":
        return measure(a)
    if a.cmd == "series":
        return series(a)
    rows = [json.loads(x) for f in a.files for x in open(f) if x.strip()]
    if not rows:
        sys.exit("idle-power: no windows in the files")
    print(table(rows))


if __name__ == "__main__":
    main()
