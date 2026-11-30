#!/usr/bin/env python3
"""ktest=sleepstress (lane sleepwake): timed sleepers on several kthreads never stall. Opt-in/default per runtests."""
import os, sys
os.environ["KTEST_NAME"] = "sleepstress"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
