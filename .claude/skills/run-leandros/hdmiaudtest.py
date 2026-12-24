#!/usr/bin/env python3
"""hdmiaudtest - host unit tests of the Pi 5 HDMI audio pure logic (drivers/src/hdmi_audio/pure.rs).

Host-only: cargo test of drivers/hdmi-audio-tests (RateMeter, setup_intact, InfoframeRetry,
StallPolicy, ...). Nothing else runs them, so they drift silently.
Usage: hdmiaudtest.py [arch]   (arch ignored; REPO=<checkout> for another tree)
"""
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
CRATE = os.path.join(REPO, "drivers/hdmi-audio-tests")
# The tree's default target is a kernel: name this machine's own.
host = re.search(r"^host: (\S+)", subprocess.run(["rustc", "-vV"], cwd=CRATE, capture_output=True, text=True, errors="replace").stdout, re.M)[1]
r = subprocess.run(["cargo", "test", "--release", "--target", host],
                   cwd=CRATE, capture_output=True, text=True, errors="replace")
if r.returncode:
    print("FAIL hdmiaud_host_tests")
    print(r.stdout[-3000:] + r.stderr[-1000:])
    sys.exit(1)
print("PASS hdmiaud_host_tests")
