#!/usr/bin/env python3
"""ktest=kmodload: see the t_kmodload ktest in kernel/src/ktest.rs."""
import os, sys
os.environ["KTEST_NAME"] = "kmodload"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
