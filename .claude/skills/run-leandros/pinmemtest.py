#!/usr/bin/env python3
"""ktest=kvmmem (pin_user_page / unpin / invalidate hook / MADV_DONTFORK, incl. a pin in an eager VMA
surviving unmap_range) on both arches (lane blkzc). Usage: LEANDROS_RUN_ID=<lane> python3 pinmemtest.py [aarch64|x86_64]"""
import os, sys
os.environ["KTEST_NAME"] = "kvmmem"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
