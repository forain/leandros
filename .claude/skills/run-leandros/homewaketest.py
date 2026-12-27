#!/usr/bin/env python3
"""ktest=homewake: a task woken on its own busy CPU waits a slice, not the whole lead of its virtual time."""
import os, sys
os.environ["KTEST_NAME"] = "homewake"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
