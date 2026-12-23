#!/usr/bin/env python3
"""ktest=vmatable: random mmap/munmap/mprotect/mremap/fork on a scratch address space against a page model."""
import os, sys
os.environ["KTEST_NAME"] = "vmatable"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
