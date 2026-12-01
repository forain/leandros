#!/usr/bin/env python3
"""ktest=ksyncsleep (lane ksyncsleep): IRQ-driven waits under a spin::Mutex complete (no spin-with-IRQs-masked deadlock). Opt-in/default per runtests."""
import os, sys
os.environ["KTEST_NAME"] = "ksyncsleep"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
