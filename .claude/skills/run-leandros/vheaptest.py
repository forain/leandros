#!/usr/bin/env python3
"""ktest=vheap (lane memfrag): see the t_vheap ktest in kernel/src/ktest.rs."""
import os, sys
os.environ["KTEST_NAME"] = "vheap"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
