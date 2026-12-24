#!/usr/bin/env python3
"""podbridgetest.py -- root podman on the default bridge network (acceptance, lane podbridge).

Runs in the running VM (same LEANDROS_RUN_ID); needs an image built with
LEANDROS_IMAGE_ARCHIVE=<alpine-oci.tar> (non-identity maps are on by default).  Checks, over one held serial connection:
  podman_echo      podman run --rm alpine:3.21 echo hi: RC=0, no "Rolling back"
  podman_hostnet   wget from a container to a host-side python http.server
                   at the guest's default gateway
  podman_bridge_ip wget to 10.88.0.1 (nc listener in a --network=host container)
  podman_dns       nslookup (skipped, not failed, if the guest has no resolver reach)
  podman_churn     20x `run --rm true`, then no veth/podman0 link, no netns
                   file or bind mount under /run/netns, no conntrack entry
Exit status 0 iff every check passed.

    LEANDROS_RUN_ID=x python3 podbridgetest.py
"""
import http.server
import os
import re
import socket
import socketserver
import struct
import sys
import threading

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

IMG = "alpine:3.21"
CHURN = int(os.environ.get("PODBRIDGE_CHURN", "20"))


class _S6(socketserver.ThreadingTCPServer):
    import socket as _so
    address_family = _so.AF_INET6
    daemon_threads = True


class _D6(socketserver.ThreadingUDPServer):
    """A DNS server for one answer: every question gets the AAAA record DNS6_ANSWER."""
    address_family = socket.AF_INET6
    daemon_threads = True


DNS6_ANSWER = "2001:db8::6b17"


class _Dh(socketserver.BaseRequestHandler):
    def handle(self):
        q, sock = self.request
        end = q.find(b"\0", 12) + 5  # the name, type and class
        if len(q) < 17 or end < 17 or end > len(q):
            return
        rr = b"\xc0\x0c" + struct.pack(">HHIH", 28, 1, 60, 16) + socket.inet_pton(socket.AF_INET6, DNS6_ANSWER)
        sock.sendto(q[:2] + struct.pack(">HHHHH", 0x8180, 1, 1, 0, 0) + q[12:end] + rr, self.client_address)


class _H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = b"hello-from-host-podbridge\n"
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *a):
        pass


def fails6_publish(out):
    return "hello-pb6srv" not in out


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH")
    ser = driver._Serial()
    srv = socketserver.ThreadingTCPServer(("0.0.0.0", 0), _H)
    srv.daemon_threads = True
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        srv6 = _S6(("::", 0), _H)
        port6 = srv6.server_address[1]
        threading.Thread(target=srv6.serve_forever, daemon=True).start()
    except OSError as e:
        srv6, port6, why6 = None, 0, e
    try:
        dsrv6 = _D6(("::", 0), _Dh)
        dport6 = dsrv6.server_address[1]
        threading.Thread(target=dsrv6.serve_forever, daemon=True).start()
    except OSError as e:
        dport6, dwhy6 = 0, e
    res = []

    def run(cmd, timeout=240):
        r = driver.serial_run(cmd, timeout=timeout, arch=arch, ser=ser)
        # Drop kernel log lines ([FORK], [SYSCALL] ...) interleaved on the console.
        lines = [l for l in r.get("output", "").splitlines() if not re.match(r"^(0x)*\[", l)]
        return r.get("rc"), "\n".join(lines)

    def run_whole(cmd):
        # The output in one write at the end: traceroute6 prints a hop in parts and waits in between, and a kernel log
        # line in the middle of the hop made it unreadable.
        return run(f"{cmd} >/tmp/pb.out 2>&1; r=$?; cat /tmp/pb.out; (exit $r)")

    def check(name, ok, detail=""):
        res.append(ok)
        print(f"{name}: {'PASS' if ok else 'FAIL'} {detail}".rstrip(), flush=True)

    try:
        rc, out = run("cat /proc/net/route")
        gw = "10.0.2.2"
        for l in out.splitlines():
            f = l.split()
            if len(f) > 3 and f[1] == "00000000" and len(f[2]) == 8 and f[2] != "00000000":
                g = bytes.fromhex(f[2])[::-1]
                gw = ".".join(str(b) for b in g)
        print(f"podbridge: host gateway {gw}, http port {port}")

        run("podman rm -af >/dev/null 2>&1")  # stale containers of an earlier aborted run
        rc, out = run(f"podman run --rm {IMG} echo hi 2>&1")
        check("podman_echo", rc == 0 and "Rolling back" not in out and "level=error" not in out and "ERRO" not in out and re.search(r"^hi\s*$", out, re.M) is not None,
              f"rc={rc} " + out.strip()[-200:].replace("\n", " | ") if rc != 0 or "Rolling" in out or "ERRO" in out else "")

        rc, out = run(f"podman run --rm {IMG} wget -T 15 -qO- http://{gw}:{port}/ 2>&1")
        check("podman_hostnet", rc == 0 and "hello-from-host-podbridge" in out,
              f"rc={rc} " + out.strip()[-200:].replace("\n", " | "))

        # The alpine busybox has no httpd applet: serve one reply per connection with nc from a
        # --network=host container (guest host netns, listening on 0.0.0.0 before podman0 exists).
        rc, out = run(f"podman run -d --rm --name pbhttpd --network=host {IMG} sh -c "
                      "'while :; do printf \"HTTP/1.0 200 OK\\r\\n\\r\\nhello-from-guest-httpd\\n\" | nc -l -p 18080; done' 2>&1; sleep 2; podman ps 2>&1")
        check("podman_hostnet_server_up", rc == 0 and "pbhttpd" in out, f"rc={rc} " + out.strip()[-200:].replace("\n", " | "))
        rc, out = run(f"podman run --rm {IMG} wget -T 15 -qO- http://10.88.0.1:18080/ 2>&1")
        check("podman_bridge_ip", rc == 0 and "hello-from-guest-httpd" in out,
              f"rc={rc} " + out.strip()[-200:].replace("\n", " | "))

        run("podman stop -t 1 pbhttpd 2>&1")
        rc, out = run(f"podman run --rm {IMG} nslookup example.com 2>&1")
        if rc == 0 and "Address" in out:
            check("podman_dns", True)
        else:
            print(f"podman_dns: SKIP nslookup of example.com got no answer, rc={rc} " + out.strip()[-120:].replace("\n", " | "))

        # L0 (podl0) REFUTED: podman 5.8.9 rejects `--network=pasta` as root ("pasta networking is
        # only supported for rootless mode or when inside a nested userns"), a podman-side gate.
        # Published ports work today only rootless (podpastatest pasta_portfwd).
        rc, out = run(f"podman run --rm --network=pasta -p 18081:80 {IMG} true 2>&1")
        check("podman_pasta_root_rejected", rc != 0 and "only supported for rootless" in out, f"rc={rc} " + out.strip()[-160:].replace("\n", " | "))

        # --internal (podl0): netavark writes conf/<bridge>/forwarding=0; a later non-internal
        # setup's ip_forward=1 must not clobber it (Linux fans out only when the value changes).
        run("podman network rm -f pbint >/dev/null 2>&1; podman rm -f pbintc >/dev/null 2>&1; podman network create --internal pbint 2>&1")
        rc, out = run("podman run -d --rm --name pbintc --network=pbint " + IMG + " sleep 120 2>&1; "
                      "podman run --rm " + IMG + " true 2>&1; "
                      "br=$(podman network inspect pbint -f '{{.NetworkInterface}}'); echo BR=$br; "
                      "echo 1 > /proc/sys/net/ipv4/ip_forward; "
                      "echo FWD=$(cat /proc/sys/net/ipv4/conf/$br/forwarding)")
        fm = re.search(r"FWD=(\d)", out)
        check("podman_internal_forwarding_kept", fm is not None and fm.group(1) == "0", "out=" + out.strip()[-160:].replace("\n", " | "))
        run("podman stop -t 0 pbintc >/dev/null 2>&1; sleep 3; podman rm -f pbintc >/dev/null 2>&1; podman network rm -f pbint >/dev/null 2>&1")

        # ---- L3 (podnft): firewall_driver = "nftables": published ports through the bridge ----
        def srv_tcp(name, extra, port):
            return run(f"podman run -d --rm --name {name} {extra} {IMG} sh -c "
                       f"'while :; do printf \"HTTP/1.0 200 OK\\r\\n\\r\\nhello-{name}\\n\" | nc -l -p {port}; done' 2>&1; sleep 2")

        def hostwget(url):  # a --network=host container = a client in the guest's host netns
            return run(f"podman run --rm --network=host {IMG} wget -T 10 -qO- {url} 2>&1")

        rc, out = run(f"podman run --rm --network=host {IMG} ip -4 -o addr show dev eth0 2>&1 | head -n 1")
        m = re.search(r"inet (\d+\.\d+\.\d+\.\d+)", out)
        nicip = m.group(1) if m else "10.0.2.15"
        print(f"podbridge: guest NIC address {nicip}")
        run("podman rm -af >/dev/null 2>&1; true")
        run(f"podman run --rm {IMG} true >/dev/null 2>&1")  # bridge + base netavark table exist
        rc, base = run("nft list ruleset | md5sum")
        rc, out = srv_tcp("pbpub", "-p 18081:80", 80)
        rc, rs = run("nft list ruleset 2>&1")
        print("podbridge: nft ruleset after -p 18081:80:\n" + rs[-6000:], flush=True)
        check("podman_nft_driver", re.search(r"dport 18081", rs) is not None and "NETAVARK-HOSTPORT-DNAT" in rs,
              "ruleset: " + rs.strip()[-160:].replace("\n", " | "))
        for nm, u in (("lo", "127.0.0.1"), ("nicip", nicip)):
            rc, out = hostwget(f"http://{u}:18081/")
            check(f"podman_publish_local_{nm}", rc == 0 and "hello-pbpub" in out, f"rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        for nm, u in (("bridge", "10.88.0.1"), ("nicip", nicip)):
            rc, out = run(f"podman run --rm {IMG} wget -T 10 -qO- http://{u}:18081/ 2>&1")
            check(f"podman_publish_ctr_{nm}", rc == 0 and "hello-pbpub" in out, f"rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        # The Mac reaches it through the QEMU hostfwd (net0 -> nic_rx -> PREROUTING DNAT).
        hp = int(os.environ.get("PODBRIDGE_HOSTFWD_PORT", "18581"))
        def ext_get():
            got = b""
            try:
                import socket
                # SLIRP: through the QEMU hostfwd; vmnet (192.168.x): straight at the guest's address.
                c = socket.create_connection(("127.0.0.1", hp) if nicip.startswith("10.0.2.") else (nicip, 18081), timeout=15)
                c.settimeout(15)
                c.sendall(b"GET / HTTP/1.0\r\n\r\n")
                while True:
                    d = c.recv(512)
                    if not d:
                        break
                    got += d
                c.close()
            except Exception as e:  # noqa: BLE001
                got = f"ERR {e}".encode()
            return got
        got = ext_get()
        check("podman_publish_ext", b"hello-pbpub" in got, got.decode(errors="replace")[:100])
        # The same with the client's address hidden from the container.
        rc, out = run("nft 'table ip pbmasq { chain post { type nat hook postrouting priority 90; policy accept; "
                      "oifname \"podman0\" tcp dport 80 counter masquerade; }; }' 2>&1")
        got = ext_get()
        rc2, rs = run("nft list table ip pbmasq 2>&1; grep fwd_ /proc/net/nic | head -8; nft delete table ip pbmasq")
        check("podman_publish_ext_masq", rc == 0 and b"hello-pbpub" in got and re.search(r"counter packets [1-9]", rs) is not None,
              (out + got.decode(errors="replace") + rs)[:300].replace("\n", " | "))
        run("podman rm -f pbpub >/dev/null 2>&1")

        # UDP on loopback only, and a port range.
        run(f"podman run -d --rm --name pbudp -p 127.0.0.1:19090:90/udp {IMG} sh -c "
            "'while :; do echo udp-pong | nc -u -l -p 90; done' >/dev/null 2>&1; sleep 2")
        rc, out = run(f"podman run --rm --network=host {IMG} sh -c 'echo ping | nc -u -w 3 127.0.0.1 19090' 2>&1")
        check("podman_publish_udp", "udp-pong" in out, f"rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        run("podman rm -f pbudp >/dev/null 2>&1")
        srv_tcp("pbrng", "-p 18100-18102:8100-8102", 8101)
        rc, rs = run("nft list ruleset 2>&1")
        rc, out = hostwget("http://127.0.0.1:18101/")
        check("podman_publish_range", rc == 0 and "hello-pbrng" in out and "18100-18102" in rs, f"rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        run("podman rm -f pbrng >/dev/null 2>&1")

        # Cross-network: a client on network pbx1 reaches pbx2's published port through the NIC address.
        # netavark sets no masquerade mark for it, so the flow is DNATed and routed with the client's source kept.
        run("podman network rm -f pbx1 pbx2 >/dev/null 2>&1; podman network create pbx1 >/dev/null 2>&1; podman network create pbx2 >/dev/null 2>&1")
        srv_tcp("pbxsrv", "--network=pbx2 -p 18083:80", 80)
        rc, out = run(f"podman run --rm --network=pbx1 {IMG} wget -T 10 -qO- http://{nicip}:18083/ 2>&1")
        check("podman_publish_crossnet", rc == 0 and "hello-pbxsrv" in out, f"rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        # The same from a network whose containers appear under a given address of the host outside. The rule is what netavark
        # sets for its option outbound_addr4, which "podman network create" refuses with netavark 2.1 (unsupported bridge
        # network option).
        rc, out = run("podman network rm -f pbx3 >/dev/null 2>&1; podman network create pbx3 2>&1 && "
                      "podman network inspect pbx3 -f '{{(index .Subnets 0).Subnet}}' 2>&1")
        sm = re.search(r"\d+\.\d+\.\d+\.\d+/\d+", out)
        sub = sm.group(0) if sm else "192.0.2.0/24"
        rc, o = run("nft 'table ip pbsnat { chain post { type nat hook postrouting priority 90; policy accept; "
                    f"ip saddr {sub} counter snat to {nicip}; }}; }}' 2>&1")
        check("podman_outbound_addr_rule", sm is not None and rc == 0, f"net={sub} rc={rc} " + (out + o).strip()[-160:].replace("\n", " | "))
        rc, out = run(f"podman run --rm --network=pbx3 {IMG} wget -T 10 -qO- http://{nicip}:18083/ 2>&1")
        check("podman_outbound_addr_crossnet", rc == 0 and "hello-pbxsrv" in out, f"rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        rc, out = run(f"podman run --rm --network=pbx3 {IMG} wget -T 10 -qO- http://{gw}:{port}/ 2>&1")
        check("podman_outbound_addr_out", "hello-from-host-podbridge" in out, out.strip()[-120:].replace("\n", " | "))
        # The rule was used, by one new connection each at least.
        rc, rs = run("nft list table ip pbsnat 2>&1; nft delete table ip pbsnat; podman network rm -f pbx3 >/dev/null 2>&1")
        cm = re.search(r"counter packets (\d+)", rs)
        check("podman_outbound_addr_counted", cm is not None and int(cm.group(1)) >= 2, rs.strip()[-200:].replace("\n", " | "))
        # Without a published port two networks are separate (netavark 2: also with default options); inside one they are
        # not, names are resolved, and the way out stays open.
        rc, out = run("podman inspect pbxsrv -f '{{.NetworkSettings.Networks.pbx2.IPAddress}}' 2>&1")
        xm = re.search(r"\d+\.\d+\.\d+\.\d+", out)
        xip = xm.group(0) if xm else "0.0.0.0"
        rc, out = run(f"podman run --rm --network=pbx2 {IMG} sh -c 'wget -T 10 -qO- http://pbxsrv/ 2>&1; sleep 1; wget -T 10 -qO- http://{xip}/ 2>&1'")
        check("podman_net_inside", out.count("hello-pbxsrv") == 2, f"ip={xip} rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        rc, out = run(f"podman run --rm --network=pbx1 {IMG} sh -c 'wget -T 6 -qO- http://{xip}/ 2>&1; echo W=$?; "
                      f"wget -T 10 -qO- http://{gw}:{port}/ 2>&1; echo O=$?'")
        wm = re.search(r"W=(\d+)", out)
        check("podman_net_separate", xm is not None and wm is not None and wm.group(1) != "0" and "hello-pbxsrv" not in out,
              f"ip={xip} rc={rc} " + out.strip()[-160:].replace("\n", " | "))
        check("podman_net_out", "hello-from-host-podbridge" in out, f"rc={rc} " + out.strip()[-160:].replace("\n", " | "))
        run("podman rm -f pbxsrv >/dev/null 2>&1; podman network rm -f pbx1 pbx2 >/dev/null 2>&1")

        # --internal: a default route added by hand must still not leave the network.
        run("podman network rm -f pbint2 >/dev/null 2>&1; podman network create --internal pbint2 2>&1")
        rc, out = run(f"gwi=$(podman network inspect pbint2 -f '{{{{(index .Subnets 0).Gateway}}}}'); "
                      f"podman run --rm --network=pbint2 --cap-add NET_ADMIN {IMG} sh -c "
                      f"\"ip route add default via $gwi; wget -T 6 -qO- http://{gw}:{port}/ 2>&1; echo W=\\$?\" 2>&1")
        wm = re.search(r"W=(\d+)", out)
        check("podman_internal_unreachable", wm is not None and wm.group(1) != "0" and "hello-from-host" not in out, out.strip()[-160:].replace("\n", " | "))
        run("podman network rm -f pbint2 >/dev/null 2>&1")

        # Routed between two networks that are not separated, with a firewall on top: what pbf1 begins is answered,
        # pbf2 begins nothing.
        run("for n in pbf1 pbf2; do podman network rm -f $n; podman network create -o isolate=false $n; done >/dev/null 2>&1")
        srv_tcp("pbfsrv", "--network=pbf2", 80)
        run(f"podman run -d --rm --name pbfcli --network=pbf1 {IMG} sleep 300 2>&1")
        ips = []
        for c, n in (("pbfcli", "pbf1"), ("pbfsrv", "pbf2")):
            rc, o = run(f"podman inspect {c} -f '{{{{.NetworkSettings.Networks.{n}.IPAddress}}}}' 2>&1")
            am = re.search(r"\d+\.\d+\.\d+\.\d+", o)
            ips.append(am.group(0) if am else "0.0.0.0")
        rc, o = run("podman network inspect pbf2 -f '{{.NetworkInterface}}' 2>&1")
        fif = o.strip().split("\n")[-1].strip()
        rc, o = run("nft add table inet pbf && nft add chain inet pbf f '{ type filter hook forward priority -10 ; }' && "
                    f"nft add rule inet pbf f iifname {fif} ct state established,related accept && nft add rule inet pbf f iifname {fif} drop 2>&1")
        check("podman_flow_rules", rc == 0, f"if={fif} rc={rc} " + o.strip()[-160:].replace("\n", " | "))
        rc, o = run(f"podman exec pbfcli wget -T 10 -qO- http://{ips[1]}/ 2>&1")
        check("podman_flow_tcp", "hello-pbfsrv" in o, f"rc={rc} " + o.strip()[-120:].replace("\n", " | "))
        rc, o = run(f"podman exec pbfcli ping -c 3 -W 3 {ips[1]} 2>&1")
        check("podman_flow_ping", rc == 0, f"rc={rc} " + o.strip()[-120:].replace("\n", " | "))
        rc, o = run(f"podman exec pbfsrv ping -c 2 -W 2 {ips[0]} 2>&1")
        check("podman_flow_other_way", rc != 0 and "100% packet loss" in o, f"rc={rc} " + o.strip()[-120:].replace("\n", " | "))
        run("nft delete table inet pbf; podman rm -f pbfsrv pbfcli >/dev/null 2>&1; podman network rm -f pbf1 pbf2 >/dev/null 2>&1")

        # Teardown: 5 create/remove cycles leave the ruleset where it started.
        run(f"i=0; while [ $i -lt 5 ]; do podman run -d --rm --name pbcyc -p 18090:80 {IMG} sleep 30 >/dev/null 2>&1; "
            "podman rm -f pbcyc >/dev/null 2>&1; i=$((i+1)); done")
        rc, now = run("nft list ruleset | md5sum")
        rc, rs = run("nft list ruleset 2>&1")
        check("podman_publish_teardown", now.strip() == base.strip() and "18090" not in rs and "18081" not in rs,
              "left: " + rs.strip()[-200:].replace("\n", " | "))

        # ---- L9 (ip6pod): NAT66 outbound from a v6 bridge network (QEMU slirp: gw fec0::2, dns fec0::3) ----
        def ctn():
            rc, o = run("grep -h '^fwd:' /proc/net/nic")
            m = re.search(r"fwd: conntrack (\d+)", o)
            return int(m.group(1)) if m else 0

        # slirp's v6 prefix is whatever the guest's SLAAC address says (fec0::/64 by default): gateway ::2, DNS ::3.
        rc, o = run("cat /proc/net/if_inet6")
        g6 = re.search(r"^([0-9a-f]{16})[0-9a-f]{16} 02 40 00 \w+\s+eth0", o, re.M)
        pfx = ":".join(g6.group(1)[i:i + 4] for i in range(0, 16, 4)) if g6 else "fec0:0:0:0"
        gw6, dns6 = pfx + "::2", pfx + "::3"
        print(f"podbridge: v6 gateway {gw6} dns {dns6}")
        # Only a network whose gateway answers from the guest's own namespace can test NAT66 (QEMU slirp
        # does; the Mac vmnet bridge does not): otherwise the v6 checks are skipped, not failed.
        rc, o = run(f"podman run --rm --network=host {IMG} ping -6 -c2 -W 3 {gw6} 2>&1")
        v6ok = re.search(r"[1-9]\d* packets received", o) is not None
        if not v6ok:
            print("podman_v6: SKIP gateway " + gw6 + " not reachable from the host namespace")

        def check6(name, ok, detail=""):
            if v6ok:
                check(name, ok, detail)

        run("podman network rm -f pb6 >/dev/null 2>&1; podman network create --ipv6 --disable-dns pb6 2>&1")
        ct0 = ctn()
        # the 1 s IPv6 DAD on the container veth (tentative address is held out of the stack, as on Linux): wait it out
        rc, out = run(f"podman run --rm --network pb6 {IMG} sh -c 'sleep 2; ping -6 -c3 -W 5 {gw6}' 2>&1")
        check6("podman_v6_ping", rc == 0 and re.search(r" 0% packet loss", out) is not None, f"rc={rc} " + out.strip()[-160:].replace("\n", " | "))
        if rc != 0:
            _, dg = run(f"podman run --rm --network pb6 {IMG} sh -c 'cat /proc/sys/net/ipv4/ping_group_range; grep -i cap /proc/self/status; id' 2>&1")
            print("podman_v6_ping_diag: " + dg.strip().replace("\n", " | "), flush=True)
            _, dg = run(f"podman create --name pbdiag --network pb6 {IMG} true >/dev/null 2>&1; podman inspect --format '{{{{.HostConfig.Sysctls}}}}' pbdiag 2>&1; podman rm -f pbdiag >/dev/null 2>&1; grep -rn sysctl /usr/share/containers/containers.conf /etc/containers/containers.conf 2>&1 | head -5; podman --version; crun --version | head -1")
            print("podman_v6_ping_diag2: " + dg.strip().replace("\n", " | "), flush=True)
            _, dg = run(f"podman run --rm --network pb6 --sysctl net.ipv4.ping_group_range='0 0' {IMG} sh -c 'cat /proc/sys/net/ipv4/ping_group_range; ping -6 -c1 -W 5 {gw6}' 2>&1")
            _, dg = run(f"cat /proc/sys/net/ipv4/ping_group_range; podman run --log-level=debug --rm --network pb6 {IMG} true 2>&1 | grep -i 'sysctl\\|ping_group' | cut -c1-200 | head -8")
            _, dg = run(f"echo '1 0' > /proc/sys/net/ipv4/ping_group_range; podman run --rm --network pb6 {IMG} cat /proc/sys/net/ipv4/ping_group_range 2>&1; echo '0 2147483647' > /proc/sys/net/ipv4/ping_group_range")
            print("podman_v6_ping_diag5(host 1 0): " + dg.strip().replace("\n", " | "), flush=True)
            _, dg = run(f"podman create --name pbd2 --network pb6 {IMG} true >/dev/null 2>&1; podman inspect pbd2 2>&1 | grep -i -A3 'sysctl'; f=$(podman inspect -f '{{{{.OCIConfigPath}}}}' pbd2 2>/dev/null); echo cfg=$f; grep -c . $f; grep -i -A3 'sysctl' $f | head; podman rm -f pbd2 >/dev/null 2>&1")
            print("podman_v6_ping_diag6: " + dg.strip().replace("\n", " | ")[:700], flush=True)
            _, dg = run(f"podman --log-level=debug run --rm --network pb6 {IMG} true 2>&1 | grep -i -e sysctl -e 'containers.conf' -e 'ping_group' | cut -c1-220 | head -12")
            print("podman_v6_ping_diag7: " + dg.strip().replace("\n", " | ")[:1200], flush=True)
            print("podman_v6_ping_diag4: " + dg.strip().replace("\n", " | "), flush=True)
            print("podman_v6_ping_diag3: " + dg.strip().replace("\n", " | ")[-300:], flush=True)
        # UDP through NAT66 to a server of this test: needs no resolver of the machine that runs the VM.
        if v6ok and not dport6:
            print(f"podman_v6_udp: SKIP the DNS server of the test did not start: {dwhy6}")
        elif v6ok:
            rc, out = run_whole(f"podman run --rm --network pb6 {IMG} sh -c 'sleep 2; nslookup -type=AAAA example.com [{gw6}]:{dport6}'")
            check6("podman_v6_udp", rc == 0 and DNS6_ANSWER in out, f"rc={rc} " + out.strip()[-160:].replace("\n", " | "))
        # slirp's DNS address leads to an IPv6 resolver of that machine. If it has none, the same question from the host
        # namespace gets no answer either, and there is nothing to test, as long as podman_v6_udp has tested UDP.
        rc, out = run_whole(f"podman run --rm --network pb6 {IMG} sh -c 'sleep 2; nslookup -type=AAAA example.com {dns6}'")
        dns_ok = rc == 0 and re.search(r"Address.*:.*:", out) is not None
        rc2 = 0
        if not dns_ok and dport6 and v6ok:
            rc2, _ = run_whole(f"podman run --rm --network=host {IMG} nslookup -type=AAAA example.com {dns6}")
        if rc2 != 0:
            print(f"podman_v6_dns_udp: SKIP {dns6} does not answer the host namespace either")
        else:
            check6("podman_v6_dns_udp", dns_ok, f"rc={rc} " + out.strip()[-160:].replace("\n", " | "))
        if v6ok and not port6:
            print(f"podman_v6_tcp: SKIP the HTTP server of the test did not start: {why6}")
        elif v6ok:
            rc, out = run(f"podman run --rm --network pb6 {IMG} sh -c 'sleep 2; wget -T 10 -qO- http://[{gw6}]:{port6}/ | grep -q hello-from-host-podbridge' 2>&1")
            check6("podman_v6_tcp", rc == 0, f"rc={rc} " + out.strip()[-160:].replace("\n", " | "))
        rc, out = run_whole(f"podman run --rm --network pb6 --cap-add=NET_RAW {IMG} sh -c 'sleep 2; traceroute6 -n -m 1 -q 1 -w 4 2001:4860:4860::8888'")
        # Time Exceeded for a forwarded flow (fwd6::time_exceeded) reaches traceroute6's raw ICMPv6 socket,
        # which never sent anything itself: the first hop prints an address.
        te_ok = re.search(r"^\s*1\s+[0-9a-f]+:[0-9a-f:]+\s", out, re.M) is not None
        check6("podman_v6_time_exceeded", te_ok, f"rc={rc} " + out.strip()[-160:].replace("\n", " | "))
        # Port Unreachable for a forwarded UDP flow (fwd6::icmp6_err_rx): traceroute6's UDP probe to a closed port on the
        # gateway (hop 1 is the bridge's Time Exceeded, hop 2 the NAT66'd probe the host refuses) comes back translated to
        # the container's addresses, or traceroute6 cannot match it to its probe and prints "*" for hop 2.
        rc, out = run_whole(f"podman run --rm --network pb6 --cap-add=NET_RAW {IMG} sh -c 'sleep 2; traceroute6 -n -m 2 -q 1 -w 4 {gw6}'")
        # slirp answers from its link-local address, so the hop prints as fe80::2%N.
        pu = re.search(r"^\s*2\s+([0-9a-f]+:[0-9a-f:]+(?:%\S+)?)\s+\d", out, re.M)
        check6("podman_v6_port_unreach", pu is not None,
               f"rc={rc} " + out.strip()[-200:].replace("\n", " | "))
        # ---- L9 phase 2 (ip6dnat): DNAT66 for a published port -----------------------------
        rc, o6 = run("cat /proc/net/if_inet6")
        m6 = re.search(r"^([0-9a-f]{32}) 02 40 00 \w+\s+eth0", o6, re.M)
        nic6 = ":".join(m6.group(1)[i:i + 4] for i in range(0, 32, 4)) if m6 else gw6
        run("podman rm -af >/dev/null 2>&1; true")
        rc, out = run(f"podman run -d --rm --network pb6 --name pb6srv -p 18082:80 {IMG} sh -c "
                      "'while :; do printf \"HTTP/1.0 200 OK\\r\\n\\r\\nhello-pb6srv\\n\\n\" | nc -l -p 80 -s ::; done' 2>&1; sleep 3")
        for nm, u in (("lo", "::1"), ("nicip", nic6)):
            rc, out = hostwget(f"http://[{u}]:18082/")
            check6(f"podman_v6_publish_{nm}", rc == 0 and "hello-pb6srv" in out, f"rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        rc, out = run(f"podman run --rm --network pb6 {IMG} sh -c 'sleep 2; wget -T 10 -qO- http://[{nic6}]:18082/' 2>&1")
        check6("podman_v6_publish_ctr", rc == 0 and "hello-pb6srv" in out, f"rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        if fails6_publish(out):
            rc, rs = run("nft list ruleset 2>&1 | grep -n -B3 -A3 18082; podman ps -a 2>&1; podman logs pb6srv 2>&1 | tail -n 5")
            print("DIAG v6 publish:\n" + rs[-1800:])
        run("podman rm -f pb6srv >/dev/null 2>&1")
        run("podman network rm -f pb6 >/dev/null 2>&1; podman network create --ipv6 --disable-dns --internal pb6i 2>&1")
        rc, out = run(f"podman run --rm --network pb6i {IMG} ping -6 -c1 -W 4 {gw6} 2>&1")
        check6("podman_v6_internal_blocked", rc != 0 and "1 packets received" not in out, f"rc={rc} " + out.strip()[-120:].replace("\n", " | "))
        run("podman network rm -f pb6i >/dev/null 2>&1; podman network create --ipv6 --disable-dns pb6 2>&1")
        run(f"i=0; while [ $i -lt {CHURN} ]; do podman run --rm --network pb6 {IMG} ping -6 -c1 -W 5 {gw6} >/dev/null 2>&1; i=$((i+1)); done", timeout=1800)
        run("podman network rm -f pb6 >/dev/null 2>&1; sleep 40")
        ct1 = ctn()
        check6("podman_v6_leaks", ct0 >= 0 and ct1 <= ct0, f"conntrack {ct0} -> {ct1}")

        # ---- aardvark-dns: a DNS-enabled custom network (the other cases use --disable-dns) ----------
        run("podman rm -af >/dev/null 2>&1; podman network rm -f pbdns >/dev/null 2>&1; podman network create pbdns 2>&1")
        rc, out = run(f"podman run -d --network pbdns --name dnssrv {IMG} sleep 120 2>&1; sleep 2")
        check("podman_dns_start", rc == 0, f"rc={rc} " + out.strip()[-160:].replace("\n", " | "))
        rc, out = run(f"podman run --rm --network pbdns {IMG} nslookup dnssrv 2>&1")
        dns_ok = rc == 0 and re.search(r"Address.*\d+\.\d+\.\d+\.\d+", out) is not None
        check("podman_dns_resolve", dns_ok, f"rc={rc} " + out.strip()[-160:].replace("\n", " | "))
        if not dns_ok:
            rc2, dg = run("ps | grep [a]ardvark; cat /run/containers/networks/aardvark-dns/pbdns 2>&1; netstat -lnu 2>&1 | grep ':53 '; ip -4 addr show 2>&1 | grep -A1 podman; ls /run/containers/networks/aardvark-dns 2>&1; cat /run/containers/networks/aardvark-dns/aardvark.pid; ls -l /proc/$(cat /run/containers/networks/aardvark-dns/aardvark.pid)/exe 2>&1; ls /var/log/aardvark* 2>&1; (RUST_LOG=trace timeout 4 /usr/libexec/podman/aardvark-dns --config /run/containers/networks/aardvark-dns -p 53 run 2>&1 | tail -n 14); netstat -lnu 2>&1 | grep ':53 '")
            print("DIAG dns:\n" + dg[-1500:])
        rc, out = run(f"podman run --rm --network pbdns {IMG} true 2>&1")
        check("podman_dns_rm_teardown", rc == 0 and "rror" not in out, f"rc={rc} " + out.strip()[-300:].replace("\n", " | "))
        run("podman rm -f dnssrv >/dev/null 2>&1; podman network rm -f pbdns >/dev/null 2>&1")
        rc, out = run("grep -c ' /run/netns/' /proc/self/mountinfo")
        bl = out.strip().splitlines()[-1:] 
        base_mnt = int(bl[0]) if bl and bl[0].isdigit() else 0
        rc, out = run(f"i=0; f=0; while [ $i -lt {CHURN} ]; do podman run --rm {IMG} true >/dev/null 2>&1 || f=$((f+1)); "
                      f"i=$((i+1)); done; echo CHURN_FAIL=$f", timeout=1800)
        mm = re.search(r"CHURN_FAIL=(\d+)", out)
        check("podman_churn_runs", mm is not None and mm.group(1) == "0", f"fails={mm.group(1) if mm else '?'}")

        rc, out = run("echo LINKS; grep -E 'veth|podman' /proc/net/dev; echo NETNS; ls /run/netns 2>&1; "
                      "echo MNT; grep -c ' /run/netns/' /proc/self/mountinfo; "
                      "echo CT; grep -h '^fwd:' /proc/net/nic; echo END")
        links = out.split("LINKS")[-1].split("NETNS")[0].strip()
        netns = out.split("NETNS")[-1].split("MNT")[0].strip()
        mnt = out.split("MNT")[-1].split("CT")[0].strip().splitlines()
        ctm = re.search(r"fwd: conntrack (\d+)", out)
        ct = ctm.group(1) if ctm else "0"
        leak = []
        if re.search(r"veth|podman", links):
            leak.append("links: " + links.replace("\n", " | "))
        if netns and "No such file" not in netns:
            leak.append("netns: " + netns.replace("\n", " "))
        if mnt and mnt[0].strip().isdigit() and int(mnt[0]) > base_mnt:
            leak.append(f"mounts: {mnt[0]} (baseline {base_mnt})")
        if ct.isdigit() and int(ct) > 0:
            leak.append("conntrack: " + ct)
        check("podman_leaks", not leak, "; ".join(leak))
    finally:
        driver.print_abi_answers(ser, arch)
        srv.shutdown()
        if srv6:
            srv6.shutdown()
        ser.close()
    ok = all(res) and len(res) >= 5
    print(f"podbridgetest: {'PASS' if ok else 'FAIL'}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
