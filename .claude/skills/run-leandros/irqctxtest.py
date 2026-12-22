#!/usr/bin/env python3
"""ktest=irqctx: may-this-context-sleep checks, IRQ counters, and that the OOM pick leaves out a task group held by its own nofail scope."""
import os, sys
os.environ["KTEST_NAME"] = "irqctx"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
