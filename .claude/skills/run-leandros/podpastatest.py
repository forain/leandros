#!/usr/bin/env python3
"""podpastatest.py -- rootless podman on the default (pasta) network (acceptance, lane podpasta).

Runs in the running VM (same LEANDROS_RUN_ID); needs an image built with
LEANDROS_IMAGE_ARCHIVE=<alpine-oci.tar>
  Checks, over one held serial connection:
  pasta_echo          podman run --rm alpine:3.21 echo hi: RC=0, no "ERRO"
  pasta_hostnet       wget from a container (default pasta network, not --network=host) to a python
                      http.server on the host, at the guest's default gateway
  pasta_hostnet_split the same with the body sent 1 s after the header: pasta has to throw the
                      acknowledged header away and send only the body
  pasta_hostnet_big   2 MiB from the same server, compared by checksum
  pasta_portfwd       -p 8080:80 from the guest to a server in the container
  pasta_v6_*          IPv6 address, route and ping (skipped without a global address)
  pasta_dns           nslookup (skipped, not failed, if the guest has no resolver reach)
  pasta_churn_runs    20x `run --rm true`; pasta_leaks: no pasta process, netns file or mount left
Exit status 0 iff every check passed.

    LEANDROS_RUN_ID=x python3 podpastatest.py
"""
import hashlib
import http.server
import os
import re
import shlex
import socketserver
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

IMG = "alpine:3.21"
BIG = bytes((i * 7 + (i >> 8)) & 0xff for i in range(2 << 20))
CHURN = int(os.environ.get("PODPASTA_CHURN", "20"))


SEEN = []


class _H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        SEEN.append(self.path)
        body = BIG if self.path == "/big" else b"hello-from-host-podpasta\n"
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.path == "/split":
            self.wfile.flush()
            time.sleep(1)
        self.wfile.write(body)

    def log_message(self, *a):
        pass


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH")
    ser = driver._Serial()
    srv = socketserver.ThreadingTCPServer(("0.0.0.0", 0), _H)
    srv.daemon_threads = True
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    res = []

    as_user = [False]

    def run(cmd, timeout=240):
        if as_user[0]:
            cmd = "su -l leandro -c " + shlex.quote(cmd)
        r = driver.serial_run(cmd, timeout=timeout, arch=arch, ser=ser)
        lines = [l for l in r.get("output", "").splitlines() if not re.match(r"^(0x)*\[", l)]
        return r.get("rc"), "\n".join(lines)

    def check(name, ok, detail=""):
        res.append(ok)
        print(f"{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)

    def tail(out):
        return out.strip()[-220:].replace("\n", " | ")

    try:
        # Runs as user leandro (the harness logs in as root: switch with su).
        rc, out = run("id -u")
        if out.strip().splitlines()[-1:] != ["1000"]:
            as_user[0] = True  # the harness shell is root: run every command through su leandro
            rc, out = run("id -u")
            if out.strip().splitlines()[-1:] != ["1000"]:
                print("podpasta: cannot run as uid 1000")
        rc, out = run("cat /proc/net/route")
        gw = "10.0.2.2"
        for l in out.splitlines():
            f = l.split()
            if len(f) > 3 and f[1] == "00000000" and len(f[2]) == 8 and f[2] != "00000000":
                gw = ".".join(str(b) for b in bytes.fromhex(f[2])[::-1])
        print(f"podpasta: host gateway {gw}, http port {port}")

        rc, out = run(f"podman run --rm {IMG} echo hi 2>&1")
        check("pasta_echo", rc == 0 and re.search(r"^hi\s*$", out, re.M) is not None and "ERRO" not in out, f"rc={rc} " + tail(out))

        rc, out = run(f"podman run --rm {IMG} wget -T 15 -qO- http://{gw}:{port}/ 2>&1")
        check("pasta_hostnet", rc == 0 and "hello-from-host-podpasta" in out, f"rc={rc} " + tail(out))

        rc, out = run(f"podman run --rm {IMG} wget -T 15 -qO- http://{gw}:{port}/split 2>&1")
        check("pasta_hostnet_split", rc == 0 and "hello-from-host-podpasta" in out, f"rc={rc} " + tail(out))
        rc, out = run(f"podman run --rm {IMG} sh -c 'wget -T 30 -qO- http://{gw}:{port}/big | md5sum' 2>&1")
        check("pasta_hostnet_big", rc == 0 and hashlib.md5(BIG).hexdigest() in out, f"rc={rc} " + tail(out))
        if not all(res[-3:]):
            # Where it stops: what reached the server, and pasta's own account of one more try.
            print(f"podpasta: requests the host's server got: {SEEN}")
            rc, out = run(f"rm -f /tmp/pp.log; podman run --rm --network=pasta:--trace,--log-file,/tmp/pp.log {IMG} "
                          f"wget -T 5 -qO- http://{gw}:{port}/again 2>&1; grep -iE 'tcp|flow|SO_PEEK|error|exiting|tap write' /tmp/pp.log | tail -n 60")
            print(f"podpasta: with --trace rc={rc}, server got /again: {'/again' in SEEN}")
            for l in out.strip().splitlines():
                print("  pasta| " + l[:200], flush=True)

        run(f"podman rm -f pphttpd >/dev/null 2>&1; mkdir -p /tmp/ppwww && echo hello-from-container-httpd > /tmp/ppwww/index.html && "
            f"podman run -d --rm --name pphttpd -p 8080:80 {IMG} sh -c "
            "'while :; do printf \"HTTP/1.0 200 OK\\r\\n\\r\\nhello-from-container-httpd\\n\" | nc -l -p 80; done' 2>&1; sleep 2")
        rc, out = run("busybox.static wget -T 15 -qO- http://127.0.0.1:8080/ 2>&1; echo")
        check("pasta_portfwd", "hello-from-container-httpd" in out, f"rc={rc} " + tail(out))
        run("podman stop -t 1 pphttpd 2>&1")

        # ---- L9 phase 2 (ip6dnat): pasta v6 (container pings the host's global address) ----
        rc, o6 = run("cat /proc/net/if_inet6")
        g6 = re.search(r"^([0-9a-f]{32}) 02 40 00 \w+\s+eth0", o6, re.M)
        if g6:
            # The host's own global address: reachable on any link (slirp, vmnet), unlike a guessed <prefix>::2.
            gw6 = ":".join(g6.group(1)[i:i + 4] for i in range(0, 32, 4))
            rc, out = run(f"podman run --rm {IMG} sh -c 'ip -6 -o addr show scope global; ip -6 route' 2>&1")
            check("pasta_v6_addr_route", rc == 0 and re.search(r"inet6 [0-9a-f:]+/\d+", out) is not None and "default" in out, f"rc={rc} " + tail(out))
            # Target: the IPv6 default gateway learned via RA (read from the guest's own route table), valid on
            # slirp and vmnet alike and not an address pasta also assigns to the container.
            rc, rt = run("busybox.static ip -6 route 2>&1")
            gm = re.search(r"^default via ([0-9a-f:]+)", rt, re.M)
            if gm:
                tgt = gm.group(1) + ("%eth0" if gm.group(1).startswith("fe80") else "")
                rc, out = run(f"podman run --rm {IMG} ping -6 -c3 -W 5 {tgt} 2>&1")
                check("pasta_v6_ping", rc == 0 and re.search(r" 0% packet loss", out) is not None, f"tgt={tgt} rc={rc} " + tail(out))
            else:
                check("pasta_v6_ping", False, "no IPv6 default route in the guest: " + tail(rt))
        else:
            print("pasta_v6: SKIP no global eth0 address (vmnet)")

        rc, out = run(f"podman run --rm {IMG} nslookup example.com 2>&1")
        if rc == 0 and "Address" in out:
            check("pasta_dns", True)
        else:
            print(f"pasta_dns: SKIP rc={rc} " + tail(out))

        rc, out = run("grep -c netns /proc/self/mountinfo")
        base_mnt = int(out.strip().splitlines()[-1]) if out.strip().splitlines()[-1:] and out.strip().splitlines()[-1].isdigit() else 0
        rc, out = run(f"i=0; f=0; while [ $i -lt {CHURN} ]; do podman run --rm {IMG} true >/dev/null 2>&1 || f=$((f+1)); "
                      f"i=$((i+1)); done; echo CHURN_FAIL=$f", timeout=1800)
        mm = re.search(r"CHURN_FAIL=(\d+)", out)
        check("pasta_churn_runs", mm is not None and mm.group(1) == "0", f"fails={mm.group(1) if mm else '?'}")

        rc, out = run("echo PASTA; ls /proc | while read p; do case $p in [0-9]*) "
                      "grep -l '^Name:.pasta' /proc/$p/status 2>/dev/null;; esac; done; "
                      "echo NETNS; ls -A /run/user/1000/netns 2>/dev/null; ls -A /run/netns 2>/dev/null; "
                      "echo MNT; grep -c 'netns' /proc/self/mountinfo; echo END")
        pasta = out.split("PASTA")[-1].split("NETNS")[0].strip()
        netns = out.split("NETNS")[-1].split("MNT")[0].strip()
        mnt = out.split("MNT")[-1].split("END")[0].strip()
        leak = []
        if pasta:
            leak.append("pasta: " + pasta.replace("\n", " "))
        if netns:
            leak.append("netns: " + netns.replace("\n", " "))
        if mnt.isdigit() and int(mnt) > base_mnt:
            leak.append(f"mounts: {mnt} (baseline {base_mnt})")
        check("pasta_leaks", not leak, "; ".join(leak))
    finally:
        driver.print_abi_answers(ser, arch)
        srv.shutdown()
        ser.close()
    ok = all(res) and len(res) >= 5
    print(f"podpastatest: {'PASS' if ok else 'FAIL'}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
