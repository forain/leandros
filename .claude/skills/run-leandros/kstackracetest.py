#!/usr/bin/env python3
"""ktest=kstackrace (lane kstackrace): concurrent first-maps of a fresh 2 MiB kstack region keep every PTE."""
import os, sys
os.environ["KTEST_NAME"] = "kstackrace"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
