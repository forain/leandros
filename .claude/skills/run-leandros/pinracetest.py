#!/usr/bin/env python3
"""ktest=pinrace: pageref pin/unpin racing sharers() on other CPUs must never show a pin as a mapper
(lane prefarr2). Runs the array mode (mm.prefarr=1 mm.refaudit=1) unless PINRACE_CMDLINE overrides it.
Usage: LEANDROS_RUN_ID=<lane> python3 pinracetest.py [aarch64|x86_64]"""
import os, sys
os.environ["KTEST_NAME"] = "pinrace"
os.environ.setdefault("KTEST_CMDLINE", os.environ.get("PINRACE_CMDLINE", "mm.prefarr=1 mm.refaudit=1"))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
