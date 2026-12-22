#!/usr/bin/env python3
"""hdmiaudtest - host unit tests of the Pi 5 HDMI audio pure logic (drivers/src/hdmi_audio/pure.rs).

Host-only: cargo test of drivers/hdmi-audio-tests (RateMeter, setup_intact, InfoframeRetry,
StallPolicy, ...). Nothing else runs them, so they drift silently.
Usage: hdmiaudtest.py [arch]   (arch ignored; REPO=<checkout> for another tree)
"""
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))
r = subprocess.run(["cargo", "test", "--release", "--target", "x86_64-unknown-linux-gnu"],
                   cwd=os.path.join(REPO, "drivers/hdmi-audio-tests"), capture_output=True, text=True, errors="replace")
if r.returncode:
    print("FAIL hdmiaud_host_tests")
    print(r.stdout[-3000:] + r.stderr[-1000:])
    sys.exit(1)
print("PASS hdmiaud_host_tests")
