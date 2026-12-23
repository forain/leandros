#!/usr/bin/env python3
"""ktest=tlbpark: freed kernel stacks behind a late TLB flush stay visible, bounded and unused until it completes."""
import os, sys
os.environ["KTEST_NAME"] = "tlbpark"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
