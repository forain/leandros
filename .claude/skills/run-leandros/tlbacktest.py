#!/usr/bin/env python3
"""ktest=tlback (lane tlbfix): see the t_tlback ktest in kernel/src/ktest.rs."""
import os, sys
if (sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")) != "x86_64":
    # aarch64 flushes with broadcast TLBI: there is no acknowledgement to test (the ktest itself only says SKIP).
    print("ktest tlback: SKIP (x86_64 only)")
    sys.exit(0)
os.environ["KTEST_NAME"] = "tlback"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
