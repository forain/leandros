#!/usr/bin/env python3
"""ktest=kstackguard (lane stackguard): guarded task stacks are mapped with nothing below them; boot/IST guards unmapped."""
import os, sys
os.environ["KTEST_NAME"] = "kstackguard"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
