#!/usr/bin/env python3
"""ktest=workqueue: kernel work queues: order, cancel, flush, a private queue, and a busy queue that lets its CPU tick."""
import os, sys
os.environ["KTEST_NAME"] = "workqueue"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
