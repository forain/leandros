#!/usr/bin/env python3
"""ktest=msrcall: MSR reads on every CPU through the cross-CPU call, and what it refuses (x86_64)."""
import os, sys
os.environ["KTEST_NAME"] = "msrcall"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
