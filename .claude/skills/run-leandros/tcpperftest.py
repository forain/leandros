"""tcpperftest.py [aarch64|x86_64] [--keep] [--secs N] -- loopback TCP/UDP throughput and latency (ec2bench rows).

Boots, logs in, starts ec2bench servers on 127.0.0.1 and prints one JSON line per row:
lo_tcp tx/rx 1 and 4 streams, lo_tcprr 64, lo_udprr 64, udp_lo tx/rx.
Exit 0 iff every row produced a result (a regression gate is the BOUNDS table).  Run id `<caller>-tcpperf`.
"""
import os, re, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
DRV = os.path.join(HERE, "driver.py")
# Minimum acceptable (loose: catches a collapse, not a tuning win): row key -> (field, min)
BOUNDS = {"tcp_tx_P1": ("gbit_per_s", 0.3), "tcp_rx_P1": ("gbit_per_s", 0.3)}


def main(argv):
    arch = "x86_64" if "x86_64" in argv else ("aarch64" if "aarch64" in argv else os.environ.get("LEANDROS_TEST_ARCH", "aarch64"))
    keep = "--keep" in argv
    secs = argv[argv.index("--secs") + 1] if "--secs" in argv else "5"
    caller = os.environ.get("LEANDROS_RUN_ID", "")
    subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)
    os.environ["LEANDROS_RUN_ID"] = f"{caller}-tcpperf" if caller else "tcpperf"
    sys.path.insert(0, HERE)
    import driver  # noqa: E402
    scale = driver.wait_scale(arch, "uefi")

    def sh(cmd, t=60):
        return driver.serial_run(cmd, timeout=t * scale, arch=arch).get("output", "")

    def stop():
        subprocess.run([sys.executable, DRV, "stop"], capture_output=True, timeout=120)

    ok = False
    try:
        stop()
        subprocess.run([sys.executable, DRV, "start", arch], capture_output=True, text=True, errors="replace", timeout=900)
        lg = subprocess.run([sys.executable, DRV, "login", "root", "root", str(int(120 * scale))],
                            capture_output=True, text=True, errors="replace", timeout=1200)
        B = "/bin/ec2bench"
        sh(f"({B} tcpsrv 5201 &) ; ({B} udprr-server 5202 &) ; ({B} tcprr-server 5203 &) ; sleep 1", 30)
        cmds = [f"{B} tcp 127.0.0.1 5201 {secs} 1 S", f"{B} tcp 127.0.0.1 5201 {secs} 1 R",
                f"{B} tcp 127.0.0.1 5201 {secs} 4 S", f"{B} tcp 127.0.0.1 5201 {secs} 4 R",
                f"{B} tcprr 127.0.0.1 5203 64 {secs}", f"{B} udprr 127.0.0.1 5202 64 {secs}",
                f"{B} sockcost", f"({B} udpsink 5204 {secs} > /tmp/sink.out 2>&1 &) ; sleep 1; {B} udpblast 127.0.0.1 5204 64 {secs}; sleep 3; cat /tmp/sink.out"]
        rows = {}
        for c in cmds:
            out = sh(c, int(float(secs)) * 3 + 60)
            for line in out.splitlines():
                line = line.strip()
                if line.startswith("{"):
                    print(line, flush=True)
                    m = re.search(r'"bench":"([^"]+)"', line)
                    if m: rows[m.group(1)] = line
        ok = lg.returncode == 0 and len(rows) >= 7
        for k, (f, mn) in BOUNDS.items():
            m = re.search(rf'"{f}":([0-9.]+)', rows.get(k, ""))
            if not m or float(m.group(1)) < mn:
                ok = False
                print(f"bound FAIL {k}.{f} < {mn}", flush=True)
    finally:
        if not keep:
            stop()
    print(f"tcpperftest: {'PASS' if ok else 'FAIL'}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
