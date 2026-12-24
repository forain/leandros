#!/usr/bin/env python3
"""suitea64.py <suite> [runtests options] -- suitetest.py for a suite that only aarch64 has (suitetest.ONLY).

A script of its own, because runtests.HOST_ARCH_ONLY, by which a run of the other architecture leaves a test out, goes by scripts.
"""
import sys

import suitetest

SELF_BOOTS = True

if __name__ == "__main__":
    sys.exit(suitetest.main(sys.argv[1:]))
