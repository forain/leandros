#!/usr/bin/env python3
"""ktest=mkwrite (lane xfsw3): a store to a clean shared page waits for the file system's sleeping page_mkwrite; write-back, truncate, unmap in between."""
import os, sys
os.environ["KTEST_NAME"] = "mkwrite"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
