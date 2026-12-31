#!/usr/bin/env python3
"""Unit tests for pi_trial_kexec_check.py against a simulated Pi (no Pi needed).
Run: python3 scripts/pi_trial_kexec_check_test.py"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import pi_trial_kexec_check as C


class Fake:
    """A Pi in a trial boot. `flag_stays`: the kexec does not clear the firmware's flag. `resets`: the
    deadline still fires after the kexec."""

    def __init__(self, flag_stays=False, resets=False, armed=True, good=True, marker_stays=False, comes_back=True, line=True):
        self.flag, self.flag_stays, self.resets, self.marker_stays = True, flag_stays, resets, marker_stays
        self.trial, self.good, self.comes_back, self.line, self.up = armed, good, comes_back, line, 100.0
        self.fw_tryboot, self.marker, self.rebooted = 1, armed, False

    def out(self, cmd):
        if cmd == C.STATE_CMD:
            return "state=armed deadline_s=900 left_s=800 holds=0\n" if self.trial else "state=off deadline_s=0 left_s=0 holds=0\n"
        if cmd == C.MARKER_CMD:
            return "1\n" if self.marker else "0\n"
        if cmd == C.ARMED_CMD:
            return "1\n" if self.trial else "0\n"
        if cmd == C.FIRMWARE_CMD:
            return f"[pifw] firmware boot: partition=1 tryboot={self.fw_tryboot} pm_rsts=0x1\n" if self.line else "\n"
        if cmd == C.UPTIME_CMD:
            return f"{self.up:.2f} 0.00\n"
        return "kernel\n"

    def has_good(self):
        return self.good

    def kexec_good(self):
        self.trial, self.marker, self.up = False, self.marker_stays, 20.0
        self.flag = self.flag_stays
        return True

    def sleep(self, s):
        self.up = 20.0 if self.resets else self.up + s

    def reboot1(self):
        self.trial = self.marker = self.flag
        self.fw_tryboot = int(self.flag)
        return self.comes_back


def run(pi):
    said = []
    return C.run(pi, 1200, say=said.append, sleep=pi.sleep), "\n".join(said)


class Check(unittest.TestCase):
    def test_pass(self):
        rc, out = run(Fake())
        self.assertEqual(rc, C.PASS, out)
        self.assertIn("RESULT: PASS", out)

    def test_flag_still_set(self):
        rc, out = run(Fake(flag_stays=True))
        self.assertEqual(rc, C.FAIL)
        self.assertIn("FAIL the next boot is no trial", out)

    def test_deadline_fires(self):
        rc, out = run(Fake(resets=True))
        self.assertEqual(rc, C.FAIL)
        self.assertIn("FAIL no reset while waiting", out)

    def test_marker_inherited(self):
        self.assertEqual(run(Fake(marker_stays=True))[0], C.FAIL)

    def test_nothing_answers(self):
        self.assertEqual(run(Fake(comes_back=False))[0], C.FAIL)

    def test_old_card_kernel(self):
        rc, out = run(Fake(line=False))
        self.assertEqual(rc, C.PASS, out)

    def test_no_verdict(self):
        self.assertEqual(run(Fake(armed=False))[0], C.NOVERDICT)
        self.assertEqual(run(Fake(good=False))[0], C.NOVERDICT)


if __name__ == "__main__":
    unittest.main()
