#!/usr/bin/env python3
"""ktest=kmodflush (lane tlbfix): see the t_kmodflush ktest in kernel/src/ktest.rs."""
import os, sys
os.environ["KTEST_NAME"] = "kmodflush"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
