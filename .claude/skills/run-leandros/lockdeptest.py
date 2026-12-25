#!/usr/bin/env python3
"""ktest=lockdep with lockdep=1: the lock order checker finds every planted fault and is silent on the correct variants."""
import os, sys
os.environ["KTEST_NAME"] = "lockdep"
os.environ["KTEST_CMDLINE"] = "lockdep=1"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
