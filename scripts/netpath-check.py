#!/usr/bin/env python3
"""netpath-check.py [--host NAME] [--url URL] [--tries N] [--watch SECONDS] -- why does a page load slowly here?

Runs on LeandrOS and on Linux, so that the two can be compared on the same network. Prints no address. In this order:
  routes    the interfaces that have a default route, per address family
  lookup    time of a name lookup for IPv4, IPv6 and both, and of each name server for each kind of address
  connect   time of a TCP connection to port 443 per family, and as a plain program makes it (each address in turn)
  page      time to load --url per family
  drops     receive errors of the network cards that grew meanwhile
With --watch it then listens for router advertisements (needs root) and tells the time between them, the lifetime they name,
and every moment at which an IPv6 default route comes or goes. A gap longer than the lifetime ends the route.
"""
import argparse
import glob
import os
import re
import select
import socket
import ssl
import struct
import time
import urllib.parse

LIMIT = 10.0
FAMILIES = ((socket.AF_INET, "IPv4"), (socket.AF_INET6, "IPv6"))


def text(path):
    try:
        with open(path, errors="replace") as f:
            return f.read()
    except OSError:
        return ""


def default_routes():
    """Interfaces with a default route: {"IPv4": [...], "IPv6": [...]}."""
    v4 = [f[0] for f in map(str.split, text("/proc/net/route").splitlines()[1:]) if len(f) > 7 and f[1] == f[7] == "00000000"]
    v6 = [f[9] for f in map(str.split, text("/proc/net/ipv6_route").splitlines())
          if len(f) > 9 and f[0] == "0" * 32 and f[1] == "00" and f[4] != "0" * 32 and f[9] != "lo"]
    return {"IPv4": sorted(set(v4)), "IPv6": sorted(set(v6))}


def drops():
    """Counters of frames that a network card or its driver lost."""
    out = {}
    for p in glob.glob("/sys/class/net/*/statistics/rx_*"):
        kind = os.path.basename(p)
        if kind in ("rx_dropped", "rx_missed_errors", "rx_over_errors", "rx_fifo_errors", "rx_errors") and text(p).strip().isdigit():
            out[f"{p.split('/')[4]} {kind}"] = int(text(p))
    for name, n in re.findall(r"^\s*(\w*(?:overrun|missed|no_buf|resource_err|used_bit)\w*): (\d+)\s*$", text("/proc/net/nic"), re.M):
        out[f"card {name}"] = out.get(f"card {name}", 0) + int(n)
    return out


def timed(f):
    """Seconds and result, or seconds and the error's name."""
    t = time.monotonic()
    try:
        r = f()
    except OSError as e:
        r = e
    return time.monotonic() - t, r


def say(what, took, r, good=""):
    print(f"{what:34} {took:7.3f} s  {type(r).__name__ + ': ' + (r.strerror or 'no answer') if isinstance(r, OSError) else good}", flush=True)


def ask(server, name, kind):
    """One question to one name server: the number of answer records."""
    q = struct.pack(">6H", 0x4C4F, 0x0100, 1, 0, 0, 0) + b"".join(bytes([len(p)]) + p.encode() for p in name.split(".")) + b"\0" + struct.pack(">2H", kind, 1)
    fam, _, _, _, to = socket.getaddrinfo(server, 53, type=socket.SOCK_DGRAM, flags=socket.AI_NUMERICHOST)[0]
    with socket.socket(fam, socket.SOCK_DGRAM) as s:
        s.settimeout(LIMIT)
        s.connect(to)
        s.send(q)
        a = s.recv(4096)
    if len(a) < 12:
        raise OSError(0, "short answer")
    return f"code {a[3] & 15}, {struct.unpack('>H', a[6:8])[0]} records"


def addresses(host, fam):
    return [a[4] for a in socket.getaddrinfo(host, 443, fam, socket.SOCK_STREAM)]


def connect(fam, to):
    s = socket.socket(fam, socket.SOCK_STREAM)
    s.settimeout(LIMIT)
    try:
        s.connect(to)
    except OSError:
        s.close()
        raise
    return s


def load(url, fam):
    u = urllib.parse.urlsplit(url)
    host, n = u.hostname, 0
    with connect(fam, addresses(host, fam)[0]) as raw, ssl.create_default_context().wrap_socket(raw, server_hostname=host) as s:
        s.sendall(f"GET {u.path or '/'}{'?' + u.query if u.query else ''} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: Mozilla/5.0\r\nConnection: close\r\n\r\n".encode())
        while b := s.recv(65536):
            n += len(b)
    return n


def watch(seconds):
    try:
        s = socket.socket(socket.AF_INET6, socket.SOCK_RAW, socket.IPPROTO_ICMPV6)
    except OSError as e:
        print(f"watch: no raw socket ({e.strerror}): only the routes are watched")
        s = None
    start, last, routes, worst = time.monotonic(), {}, default_routes()["IPv6"], {}
    print(f"watch: {seconds} s, IPv6 default route on: {' '.join(routes) or 'none'}", flush=True)
    while (now := time.monotonic()) < start + seconds:
        if s and select.select([s], [], [], 1)[0]:
            m, src = s.recvfrom(2048)
            if len(m) >= 16 and m[0] == 134:
                key = (src[0], src[3])
                name = socket.if_indextoname(src[3]) if src[3] else "?"
                life, now = struct.unpack(">H", m[6:8])[0], time.monotonic()
                gap = now - last.get(key, now)
                worst[name] = max(worst.get(name, 0), gap)
                print(f"{now - start:7.0f} s  advertisement on {name}: lifetime {life} s, {f'{gap:.0f} s after the one before' if key in last else 'the first'}"
                      f"{'  LONGER THAN THE LIFETIME' if life and gap > life else ''}", flush=True)
                last[key] = now
        elif not s:
            time.sleep(1)
        r = default_routes()["IPv6"]
        if r != routes:
            print(f"{time.monotonic() - start:7.0f} s  IPv6 default route on: {' '.join(r) or 'none'} (was: {' '.join(routes) or 'none'})", flush=True)
            routes = r
    print("watch: longest gap " + (", ".join(f"{n} {g:.0f} s" for n, g in sorted(worst.items())) or "unknown: no advertisement seen"))


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--host", default="www.youtube.com")
    p.add_argument("--url", help="an https page; default: the start page of --host")
    p.add_argument("--tries", type=int, default=3)
    p.add_argument("--watch", type=int, default=0, metavar="SECONDS")
    a = p.parse_args()
    before = drops()
    for fam, where in default_routes().items():
        print(f"default route {fam}: {' '.join(where) or 'none'}")
    servers = re.findall(r"^\s*nameserver\s+(\S+)", text("/etc/resolv.conf"), re.M)
    for _ in range(a.tries):
        for fam, label in (*FAMILIES, (socket.AF_UNSPEC, "both")):
            took, r = timed(lambda: addresses(a.host, fam))
            say(f"lookup {label}", took, r, f"{len(r)} addresses" if isinstance(r, list) else "")
        for i, srv in enumerate(servers, 1):
            for kind, label in ((1, "IPv4"), (28, "IPv6")):
                took, r = timed(lambda: ask(srv, a.host, kind))
                say(f"server {i} ({'IPv6' if ':' in srv else 'IPv4'}) asked for {label}", took, r, r)
        for fam, label in FAMILIES:
            _, found = timed(lambda: addresses(a.host, fam))
            if isinstance(found, OSError) or not found:
                print(f"connect {label}: no address")
                continue
            took, r = timed(lambda: connect(fam, found[0]))
            say(f"connect {label}", took, r, "connected")
            if not isinstance(r, OSError):
                r.close()
            took, r = timed(lambda: load(a.url or f"https://{a.host}/", fam))
            say(f"page {label}", took, r, f"{r} bytes")
        took, r = timed(lambda: socket.create_connection((a.host, 443), LIMIT))
        say("connect as a plain program", took, r, "connected")
        if not isinstance(r, OSError):
            r.close()
    grew = {k: v - before.get(k, 0) for k, v in drops().items() if v > before.get(k, 0)}
    print("drops: " + (", ".join(f"{k} +{n}" for k, n in sorted(grew.items())) or "none"))
    if a.watch:
        watch(a.watch)


if __name__ == "__main__":
    main()
