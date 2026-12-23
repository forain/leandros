#!/usr/bin/env python3
"""ktest=pctrunc: page-cache truncate against fills in flight and against a file size read before it."""
import os, sys
os.environ["KTEST_NAME"] = "pctrunc"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
