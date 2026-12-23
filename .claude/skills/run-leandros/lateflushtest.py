#!/usr/bin/env python3
"""ktest=lateflush: pages behind a late TLB flush are collected before memory is refused."""
import os, sys
os.environ["KTEST_NAME"] = "lateflush"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
