#!/usr/bin/env python3
"""ktest=stackoverflow (lane stackguard): a kernel thread recurses into its guard page; the kernel must print a clear
"kernel stack overflow" report (deliberately fatal; the driver stop reaps the VM, so the box does not hang)."""
import os, sys
os.environ["KTEST_NAME"] = "stackoverflow"
os.environ["KTEST_EXPECT"] = r"kernel stack overflow cpu=\d+"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
