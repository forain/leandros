#!/usr/bin/env python3
"""The real-hardware trial helpers against stand-ins (no hardware, no root):
wifi-trial.sh, bt-trial.sh, mt7921-trial.py and wifibench.py's rate counts.
Run: python3 scripts/hw_trial_test.py
"""
import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(HERE, file))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


mt = load("mt7921_trial", "mt7921-trial.py")
bench = load("wifibench", "wifibench.py")


def run_sh(script, args, tools, stdin="", env=None):
    """`script` under sh with the stand-ins `tools` (name -> sh body) first in PATH."""
    with tempfile.TemporaryDirectory() as d:
        for name, body in tools.items():
            p = os.path.join(d, name)
            with open(p, "w") as f:
                f.write("#!/bin/sh\n" + body + "\n")
            os.chmod(p, 0o755)
        e = dict(os.environ, PATH=d + os.pathsep + os.environ["PATH"], T=d, **(env or {}))
        return subprocess.run(["sh", os.path.join(HERE, script), *args], input=stdin, capture_output=True,
                              text=True, env=e, timeout=60)


def wifi_tools(replies="55", rekey=True, connect="0"):
    # The second look at the log for installed keys sees one more line.
    more = 'echo "group key 2 installed"' if rekey else ":"
    return {
        "netctl": f"exit {connect}",
        "ping": f'n={replies}; [ "$2" -lt "$n" ] && n=$2; echo "$2 packets transmitted, $n received, 0% packet loss"',
        "dmesg": f'[ "$1" = "group key" ] || exit 0\necho "group key 1 installed"\n'
                 f'[ -e "$T/seen" ] && {more}\n: > "$T/seen"',
    }


class Wifi(unittest.TestCase):
    ARGS = ["-m", "2", "secretnet", "192.0.2.1"]

    def test_pass_names_neither_network_nor_address(self):
        p = run_sh("wifi-trial.sh", self.ARGS, wifi_tools())
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        self.assertIn("replies 110 of 110", p.stdout)
        self.assertIn("reconnects 3 of 3", p.stdout)
        self.assertIn("group key changes seen: 1", p.stdout)
        self.assertNotIn("secretnet", p.stdout)
        self.assertNotIn("192.0.2.1", p.stdout)

    def test_a_silent_link_fails(self):
        p = run_sh("wifi-trial.sh", self.ARGS, wifi_tools(replies="0"))
        self.assertEqual(p.returncode, 1)
        self.assertIn("2 whole minutes without a reply", p.stdout)

    def test_no_key_change_is_said(self):
        p = run_sh("wifi-trial.sh", self.ARGS, wifi_tools(rekey=False))
        self.assertIn("group key change NOT SEEN", p.stdout)

    def test_no_first_connection(self):
        p = run_sh("wifi-trial.sh", self.ARGS, wifi_tools(connect="1"))
        self.assertEqual(p.returncode, 1)
        self.assertIn("the first connection was not made", p.stdout)


class Bluetooth(unittest.TestCase):
    ADDR = "02:00:00:00:00:01"

    def run_bt(self, blocked_gets_in=False):
        btctl = f'''case $1 in
  devices) if [ -e "$T/paired" ]; then
      if [ -e "$T/blocked" ] && [ -z "{'x' if blocked_gets_in else ''}" ]; then echo "Device {self.ADDR} pad [paired] [blocked]"
      else echo "Device {self.ADDR} pad [paired] [connected]"; fi; fi ;;
  pair) : > "$T/paired" ;;
  remove) rm -f "$T/paired" ;;
  block) : > "$T/blocked" ;;
  unblock) rm -f "$T/blocked" ;;
esac'''
        bthid = f'''[ "$1" = stats ] || exit 0
n=$(cat "$T/n" 2>/dev/null || echo 0); n=$((n + 4)); echo $n > "$T/n"
echo "{self.ADDR} connected interrupt $n control 0 early 0 other 0 reports $n silent 0 events-written $n events-failed 0"'''
        tools = {"btctl": btctl, "bthid": bthid, "sleep": ":",
                 "stat": 'case $3 in */linkkeys) echo 600 ;; *) echo 700 ;; esac'}
        return run_sh("bt-trial.sh", [self.ADDR], tools, stdin="\n" * 20)

    def test_pass(self):
        p = self.run_bt()
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        self.assertIn("bt-trial: PASS", p.stdout)

    def test_a_blocked_device_that_connects_fails(self):
        p = self.run_bt(blocked_gets_in=True)
        self.assertEqual(p.returncode, 1)
        self.assertIn("a blocked device connected", p.stdout)


class Mt7921(unittest.TestCase):
    def test_verdicts(self):
        good = "[1.0] mt7921: chip 7961 rev 0010, driver owns it\n[1.1] mt7921: bm1: PASS, card handed back\n"
        self.assertEqual(mt.check("bm1", good)[0], 0)
        self.assertEqual(mt.check("bm1", "[1.0] boot\n")[0], 3)
        self.assertEqual(mt.check("bm1", good.splitlines()[0])[0], 1)
        self.assertEqual(mt.check("bm1", good + "mt7921: bm1: FAIL: Err, hand-back Ok\n")[0], 1)
        self.assertEqual(mt.check("bm2", good)[0], 3)

    def test_the_driver_still_logs_what_is_looked_for(self):
        root = os.path.dirname(HERE)
        src = ""
        for p in ("modules/mt7921/src/pci.rs", "modules/mt7921/src/lib.rs"):
            with open(os.path.join(root, p)) as f:
                src += f.read()
        for text in ("driver owns it", "PASS, card handed back", "mt7921: scan: {} BSS", "mt7921: registered netif"):
            self.assertIn(text, src)


class Rates(unittest.TestCase):
    LINE = "rc x ant 1 up 2 down 3 toggles {} lq 1 mismatched 0 ampdus 9 probes {} kept {} reseeds 0 col 1 colprobes {} kept {}; sr"

    def test_delta(self):
        a, b = self.LINE.format(1, 5, 2, 10, 4), self.LINE.format(3, 9, 3, 16, 5)
        self.assertEqual(bench.rc_delta(a, b, 60), "toggles 2 probes 4 kept 1 colprobes 6 colkept 1 in 60 s")
        self.assertIn("new association", bench.rc_delta(b, a, 60))
        self.assertEqual(bench.rc_delta(None, None, 1), "not reported")


if __name__ == "__main__":
    unittest.main()
