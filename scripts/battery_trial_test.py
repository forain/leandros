import os, subprocess, tempfile, unittest
SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "battery-trial.sh")

def watch(*rows):
    return "".join(f"up={u} ac={ac} status={'Discharging' if not ac else 'Charging'} cap={c} now=1 rate=1\n" for u, ac, c in rows)

GOOD = watch((100, 0, 9), (600, 0, 6), (700, 0, 5), (723, 0, 5))
KLOG = "[init] battery at 5% and discharging: power-off in 20 s unless the charger returns\n[init] battery critical (5%) and still draining after 20 s: power-off\n"
NEXT = "[F2FS] /dev/x: checkpoint ver 7 is a clean unmount\n"

class BatteryTrial(unittest.TestCase):
    def run_check(self, log=GOOD, klog=KLOG, nxt=NEXT):
        with tempfile.TemporaryDirectory() as d:
            paths = []
            for name, text in (("w", log), ("k", klog), ("n", nxt)):
                paths.append(os.path.join(d, name))
                with open(paths[-1], "w") as f:
                    f.write(text)
            r = subprocess.run(["sh", SCRIPT, "check", *paths], capture_output=True, text=True)
        return r.returncode, [l for l in r.stdout.splitlines() if l.startswith("FAIL")]

    def test_a_good_run(self):
        self.assertEqual(self.run_check(), (0, []))

    def test_what_fails(self):
        for kw, want in (
                ({"log": watch((100, 0, 9), (600, 0, 6))}, "saw 5 % or less"),
                ({"log": watch((700, 0, 5), (723, 0, 5))}, "above 5 % before"),
                ({"log": watch((100, 0, 9), (700, 0, 5), (900, 0, 2))}, "200 s after"),
                ({"log": watch((100, 0, 9), (700, 0, 5), (703, 0, 5))}, "3 s after"),
                ({"log": watch((100, 0, 9), (700, 0, 5), (710, 1, 5), (723, 0, 5))}, "no charger"),
                ({"klog": ""}, "init began"),
                ({"klog": KLOG + "[THERMAL] EMERGENCY: battery critical for 60 s and init has not powered off; powering off\n"}, "backstop"),
                ({"nxt": NEXT + "[F2FS] /dev/y: checkpoint ver 9 is NOT a clean unmount: x\n"}, "left unclean")):
            rc, failed = self.run_check(**kw)
            self.assertEqual(rc, 1, want)
            self.assertTrue(any(want in f for f in failed), (want, failed))

    def test_show_leaves_the_serial_number_out(self):
        with tempfile.TemporaryDirectory() as d:
            os.mkdir(os.path.join(d, "BAT0"))
            for k, v in (("type", "Battery"), ("capacity", "55"), ("serial_number", "4711")):
                with open(os.path.join(d, "BAT0", k), "w") as f:
                    f.write(v + "\n")
            out = subprocess.run(["sh", SCRIPT, "show"], env={**os.environ, "BATTERY_TRIAL_SYS": d}, capture_output=True, text=True).stdout
        self.assertIn("capacity=55", out)
        self.assertNotIn("4711", out)

    def test_watch_writes_what_check_reads(self):
        with tempfile.TemporaryDirectory() as d:
            for dev, attrs in (("BAT0", {"status": "Not charging", "capacity": "4", "charge_now": "12"}), ("AC", {"online": "0"})):
                os.mkdir(os.path.join(d, dev))
                for k, v in attrs.items():
                    with open(os.path.join(d, dev, k), "w") as f:
                        f.write(v + "\n")
            up, log = os.path.join(d, "uptime"), os.path.join(d, "log")
            with open(up, "w") as f:
                f.write("42.17 10.0\n")
            env = {**os.environ, "BATTERY_TRIAL_SYS": d, "BATTERY_TRIAL_UPTIME": up}
            p = subprocess.Popen(["sh", SCRIPT, "watch", log], env=env, stdout=subprocess.PIPE, text=True)
            try:
                first = p.stdout.readline().strip()
            finally:
                p.kill()
                p.wait()
                p.stdout.close()
            self.assertEqual(first, "up=42 ac=0 status=Not_charging cap=4 now=12 rate=")
            with open(log) as f:
                self.assertEqual(f.readline().strip(), first)

if __name__ == "__main__":
    unittest.main()
