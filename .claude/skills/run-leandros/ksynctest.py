#!/usr/bin/env python3
"""ktest=sync (lane pathframe): kernel sync primitives incl. the contended spinning IoMutex (no lost wakeup). Opt-in per runtests."""
import os, sys
os.environ["KTEST_NAME"] = "sync"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
