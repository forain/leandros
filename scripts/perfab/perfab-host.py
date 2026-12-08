#!/usr/bin/env python3
"""perfab host helpers: pick idle host cores, pin QEMU threads, snapshot CPU busy time.

  perfab-host.py pick                      -> six cpu numbers: A_v0 A_v1 A_aux L_v0 L_v1 L_aux
  perfab-host.py pin QMP_SOCK PID V0 V1 AUX  pin the two vCPU threads 1:1 and every other thread to AUX
  perfab-host.py snap CPU...               -> "<busy_jiffies> <total_jiffies>" summed over the CPUs
  perfab-host.py busy A B                  -> busy percent between two `snap` outputs ("b t" "b t")
"""
import json
import os
import socket
import sys
import time


def stat():
    cpus = {}
    for line in open("/proc/stat"):
        if line.startswith("cpu") and line[3].isdigit():
            f = line.split()
            v = [int(x) for x in f[1:]]
            idle = v[3] + v[4]
            cpus[int(f[0][3:])] = (sum(v) - idle, sum(v))
    return cpus


def sibling(c):
    try:
        s = open(f"/sys/devices/system/cpu/cpu{c}/topology/thread_siblings_list").read().strip()
    except OSError:
        return [c]
    out = []
    for part in s.split(","):
        a, _, b = part.partition("-")
        out += list(range(int(a), int(b or a) + 1))
    return out


def pick(n=6):
    a = stat()
    time.sleep(1.5)
    b = stat()
    busy = {c: (b[c][0] - a[c][0]) / max(1, b[c][1] - a[c][1]) for c in b}
    cores = {}
    for c in busy:
        key = tuple(sibling(c))
        cores[key] = cores.get(key, 0.0) + busy[c]
    ranked = sorted((load, key) for key, load in cores.items() if 0 not in key)
    chosen = [min(k) for _, k in ranked[:n]]
    if len(chosen) < n:
        sys.exit(f"perfab-host: fewer than {n} usable physical cores")
    print(" ".join(map(str, chosen)))


def qmp(sock_path, cmd):
    s = socket.socket(socket.AF_UNIX)
    s.connect(sock_path)
    f = s.makefile("rw")
    f.readline()
    f.write(json.dumps({"execute": "qmp_capabilities"}) + "\n"); f.flush(); f.readline()
    f.write(json.dumps({"execute": cmd}) + "\n"); f.flush()
    while True:
        r = json.loads(f.readline())
        if "return" in r:
            return r["return"]


def pin(sock_path, pid, *cores):  # cores: one per vCPU, then the aux core
    *vs, aux = cores
    vc = {c["cpu-index"]: c["thread-id"] for c in qmp(sock_path, "query-cpus-fast")}
    want = {vc[i]: int(v) for i, v in enumerate(vs)}
    for tid in os.listdir(f"/proc/{pid}/task"):
        tid = int(tid)
        os.sched_setaffinity(tid, {want.get(tid, int(aux))})
    print("pinned", {k: v for k, v in want.items()}, "aux", aux)


def snap(cpus):
    s = stat()
    print(sum(s[c][0] for c in cpus), sum(s[c][1] for c in cpus))


if __name__ == "__main__":
    c = sys.argv[1]
    if c == "pick":
        pick(int(sys.argv[2]) if len(sys.argv) > 2 else 6)
    elif c == "pin":
        pin(*sys.argv[2:])
    elif c == "snap":
        snap([int(x) for x in sys.argv[2:]])
    elif c == "busy":
        (b0, t0), (b1, t1) = [tuple(map(int, x.split())) for x in sys.argv[2:4]]
        print(f"{100.0 * (b1 - b0) / max(1, t1 - t0):.0f}")
