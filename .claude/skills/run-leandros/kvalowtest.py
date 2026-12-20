#!/usr/bin/env python3
"""ktest=kvalow (lane tlbfix): see the t_kvalow ktest in kernel/src/ktest.rs."""
import os, sys
os.environ["KTEST_NAME"] = "kvalow"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
