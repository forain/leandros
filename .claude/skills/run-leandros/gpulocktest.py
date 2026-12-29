#!/usr/bin/env python3
"""ktest=gpulock: a console print under the virtio-gpu lock returns, also when another module makes it."""
import os, sys
os.environ["KTEST_NAME"] = "gpulock"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
