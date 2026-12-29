#!/usr/bin/env python3
"""userroottest.py [0|1|asid] -- ktest=userroot (aarch64) with a64.zeroroot=<arg> or a64.asid=1: which user root a CPU holds between tasks.
In all three it must be the zero root."""
import os, sys
MODES = {"0": "a64.zeroroot=0", "1": "a64.zeroroot=1", "asid": "a64.asid=1"}
mode = sys.argv[1] if len(sys.argv) > 1 else "1"
if mode not in MODES:
    sys.exit(f"usage: userroottest.py [{'|'.join(MODES)}]")
os.environ["KTEST_NAME"] = "userroot"
# strict: a root loaded over one that nobody left panics instead of only being counted.
os.environ["KTEST_CMDLINE"] = MODES[mode] + " ksync.atomic_sleep=strict"
os.environ["LEANDROS_RUN_ID"] = f"{os.environ.get('LEANDROS_RUN_ID', 'x')}-{mode}"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
