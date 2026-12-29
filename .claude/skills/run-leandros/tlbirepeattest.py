#!/usr/bin/env python3
"""ktest=tlbirepeat (aarch64): the kernel's unmap tests with the second TLBI + DSB of some cores' errata forced on."""
import os, sys
os.environ["KTEST_NAME"] = "tlbirepeat"
os.environ["KTEST_CMDLINE"] = "a64.tlbirepeat=1"
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kmodkapitest
sys.exit(kmodkapitest.main())
