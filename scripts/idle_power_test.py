import importlib.util, os, unittest
spec = importlib.util.spec_from_file_location("idle_power", os.path.join(os.path.dirname(os.path.abspath(__file__)), "idle-power.py"))
ip = importlib.util.module_from_spec(spec); spec.loader.exec_module(ip)

# The layout of arch_cpuidle_report (arch/x86_64/src/cpuidle.rs).
SNAP = """
driver: {driver}
governor: teo
max_latency_us: 4294967295
max_state: 8
states:
  0 POLL
  1 C1 hint=0x0 exit_us=2 target_us=2
  4 C6 hint=0x20 exit_us=85 target_us=200
package tsc_us={tsc} pc2_us={pc2} pc3_us=0
cpu state usage time_us
0 1 {n} 1000
0 4 5 {c6}
1 4 7 {c6}
energy_uj {uj}
energy_range 262143328850
"""

def snap(**k):
    return ip.parse_snap(SNAP.format(**{"driver": "intel_idle", "tsc": 1_000_000, "pc2": 0, "n": 10, "c6": 0, "uj": 5_000_000, **k}))

class IdlePower(unittest.TestCase):
    def test_window(self):
        r = ip.window(snap(), snap(tsc=11_000_000, pc2=2_500_000, n=110, c6=8_000_000, uj=35_000_000))
        self.assertEqual((r["driver"], r["governor"], r["secs"]), ("intel_idle", "teo", 10))
        self.assertAlmostEqual(r["watts"], 3.0)
        self.assertAlmostEqual(r["pkg_pct"]["pc2"], 25)
        self.assertAlmostEqual(r["cpu_pct"]["C6"], 80)
        self.assertAlmostEqual(r["cpu_pct"]["C1"], 0)
        self.assertAlmostEqual(r["entries_per_s"], 10)

    def test_energy_counter_wraps_once(self):
        r = ip.window(snap(uj=262_143_328_850 - 10_000_000), snap(tsc=11_000_000, uj=20_000_000))
        self.assertAlmostEqual(r["watts"], 3.0)

    def test_what_is_missing_is_not_a_figure(self):
        r = ip.window(snap(uj=""), snap(uj="", tsc=11_000_000))
        self.assertIsNone(r["watts"])
        self.assertIsNone(r["battery_watts"])
        with self.assertRaises(ValueError):
            ip.window(snap(tsc=9_000_000), snap())      # restarted
        with self.assertRaises(ValueError):
            ip.parse_snap("cat: /proc/cpuidle: No such file\n")
        guest = ip.parse_snap("driver: halt\ngovernor: ladder\nstates:\n  0 POLL\n  1 C1-hlt hint=- exit_us=1 target_us=1\ncpu state usage time_us\n0 1 3 4\n")
        self.assertEqual(guest["time_us"], {"C1-hlt": 4})
        with self.assertRaises(ValueError):
            ip.window(guest, guest)

    def test_battery_only_while_it_drives_the_machine(self):
        for status, want in (("Discharging", 4.5), ("Charging", None)):
            b = snap(tsc=11_000_000)
            b["battery"] = ip.parse_snap(SNAP.format(driver="halt", tsc=1, pc2=0, n=1, c6=0, uj=1) + f"battery {status} 4500000\n")["battery"]
            self.assertEqual(ip.window(snap(), b)["battery_watts"], want)

    def test_latency_and_table(self):
        lat, ok = ip.parse_wakelat("wakelat: start fast=1 cpus=8\nwakelat: pipe_rtt: PASS median=25.1us p90=30.0us limit=60us\nwakelat: PASS\n")
        self.assertEqual((lat, ok), ({"pipe_rtt": [25.1, 30.0]}, True))
        self.assertFalse(ip.parse_wakelat("wakelat: x: PASS median=1.0us p90=1.0us limit=2us\nwakelat: FAIL\n")[1])
        a = {"label": "hlt", **ip.window(snap(), snap(tsc=11_000_000, uj=35_000_000)), "latency": lat, "latency_ok": ok}
        b = {"label": "mwait", **ip.window(snap(), snap(tsc=11_000_000, uj=20_000_000))}
        t = ip.table([a, b])
        self.assertRegex(t, r"(?m)^  change % +\+0\.0 +-50\.0$")
        self.assertRegex(t, r"(?m)^pipe_rtt median/p90 us +25\.1/30\.0 +-$")

    def test_series_plan(self):
        steps, back = ip.plan("hlt,teo,hlt", "a@b")
        self.assertEqual([s[0] for s in steps], ["hlt-1", "teo-1", "hlt-2"])
        self.assertEqual(steps[1][2], ["deploy-kernel", "--arch", "x86_64", "--append", "idle=mwait cpuidle.governor=teo",
                                       "--via-linux", "a@b", "--reboot"])
        self.assertEqual(back, [["discard"], ["reboot", "--via-linux", "a@b"]])
        self.assertEqual(ip.plan("hlt", None)[1], [["discard"], ["reboot"]])
        for bad in ("", "hlt,poll"):
            with self.assertRaises(ValueError):
                ip.plan(bad, None)

    def test_the_mode_is_checked_on_the_machine(self):
        text = SNAP.format(driver="intel_idle", tsc=1, pc2=0, n=1, c6=0, uj=1)
        self.assertIsNone(ip.wrong_mode("teo", text))
        self.assertIn("needs intel_idle, ladder", ip.wrong_mode("mwait", text))
        self.assertIn("needs halt", ip.wrong_mode("hlt", text))
        self.assertIsNotNone(ip.wrong_mode("hlt", ""))


if __name__ == "__main__":
    unittest.main()
