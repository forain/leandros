#!/usr/bin/env python3
"""Unit tests for ping_gaps.py (no network). Run: python3 scripts/ping_gaps_test.py"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ping_gaps as G


def reply(n, ms=0.4):
    return f"64 bytes from 192.0.2.1: icmp_seq={n} ttl=64 time={ms} ms"


class Gaps(unittest.TestCase):
    def test_all_answered(self):
        self.assertEqual(G.summarise([reply(n) for n in (1, 2, 3)], 3), (3, [], 0.4))

    def test_gaps(self):
        lines = ["PING 192.0.2.1", reply(2), reply(5, 31.5), reply(5), "From 192.0.2.9 icmp_seq=6 Destination Host Unreachable"]
        self.assertEqual(G.summarise(lines, 7), (2, [(1, 1), (3, 4), (6, 7)], 31.5))

    def test_report(self):
        out, rc = G.report("host 1", [reply(1), reply(4)], 4, 0)
        self.assertEqual(rc, 1)
        self.assertIn("2 lost", out[0])
        self.assertIn("no answer for 2 s", out[1])
        self.assertNotIn("192.0.2", "\n".join(out))
        self.assertEqual(G.report("host 1", [reply(1)], 1, 0)[1], 0)
        self.assertEqual(G.report("host 1", [], 5, 0)[1], 3)


if __name__ == "__main__":
    unittest.main()
