#!/usr/bin/env python3
"""The parsing and judging of laptop-display-trial.py, on lines as the kernel writes them."""
import importlib.util, os, unittest
spec = importlib.util.spec_from_file_location("trial", os.path.join(os.path.dirname(os.path.abspath(__file__)), "laptop-display-trial.py"))
t = importlib.util.module_from_spec(spec); spec.loader.exec_module(t)


def snap(errors=86, errs=(), under=0, tripped=0, cursor=860 | 891 << 16, stuck=0, log=""):
    return "\n".join([f"extpipe: B DDI1/DPLL1 C off dpll 1:B 2:- 3:- refs PW2 1 DDI_B_IO 1 DDI_C_IO 0 sagv off tripped {tripped} underruns B/C {under}/0",
                      f"extflip: B flips 10 stuck {stuck} underrun irqs 0, C flips 0 stuck 0 underrun irqs 0",
                      "hpd: gen 3 storms 0 epochs 0:2", "ddb_plane 17", f"ddb_cursor {cursor}", "cursor_size 64",
                      f"uapi_errors {errors}", *errs, t.KLOG_MARK, log])


def err(seq, name="GETPARAM", errno=19, nr=0x46):
    return f"uapi_err #{seq} ioctl {nr:#x} {name} -{errno} pid 9 - arg 0x2a"


def crc(tiling, value, under=0):
    return f"kms: crc fb 1 tiling={tiling} 2560x1600 pitch 10240 ctl 0x0 stride 0x0: CTL 0x80000000 RES [{value}, 00000000] underruns {under}"


class Compare(unittest.TestCase):
    def test_probe_answers_are_no_fault(self):
        out, faults = t.compare(snap(86, [err(85)]), snap(89, [err(85), err(86), err(87), err(88, errno=22)]))
        self.assertEqual(faults, [])
        self.assertIn("uapi_errors: 86 -> 89", out)
        self.assertEqual(sum("parameter probe" in l for l in out), 3)

    def test_another_failing_call_is_a_fault(self):
        out, faults = t.compare(snap(86), snap(87, [err(86, "EXECBUFFER2", 5, 0x69)]))
        self.assertEqual(len(faults), 1)

    def test_underruns_breaker_and_stuck_flips(self):
        _, faults = t.compare(snap(), snap(under=2, tripped=1, stuck=1, log="extpipe: breaker tripped"))
        self.assertIn("underruns_b grew", faults)
        self.assertIn("extflip_stuck grew", faults)
        self.assertIn("the underrun breaker tripped", faults)

    def test_cursor_blocks(self):
        out, _ = t.compare(snap(), snap(cursor=290 | 296 << 16))
        self.assertIn("cursor display buffer: 32 -> 7 blocks", out)


class Crc(unittest.TestCase):
    def run_of(self, ccs_clear="aa", declared="bb", under=0):
        values = ["aa", ccs_clear, "aa", declared, "aa", "cc", "aa"]
        return "\n".join(crc("Linear" if i % 2 == 0 else "YCcs", v, under if i == 6 else 0) for i, v in enumerate(values))

    def test_pass(self):
        self.assertTrue(t.judge_crc(self.run_of())[1])

    def test_ccs_that_differs_from_linear_fails(self):
        self.assertFalse(t.judge_crc(self.run_of(ccs_clear="dd"))[1])

    def test_a_control_that_matches_fails(self):
        self.assertFalse(t.judge_crc(self.run_of(declared="aa"))[1])

    def test_underrun_and_missing_flips_fail(self):
        self.assertFalse(t.judge_crc(self.run_of(under=1))[1])
        self.assertFalse(t.judge_crc(crc("Linear", "aa"))[1])


if __name__ == "__main__":
    unittest.main()
