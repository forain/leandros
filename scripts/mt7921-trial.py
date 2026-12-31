#!/usr/bin/env python3
"""mt7921-trial.py cmdline STAGE | check STAGE LOGFILE

The trials of the MT7921 driver on a real card. Run from Linux on the machine
with the card; it starts nothing and touches no hardware.

  cmdline   print the kernel command line additions for one LeandrOS boot
  check     judge the kernel log of that boot (LeandrOS's saved klog); exit 0
            PASS, 1 FAIL, 3 the trial did not run

Stages, in order, each only after the one before passed and Linux found the card
again afterwards:
  bm1  ownership handshake and chip id; no reset, no download
  bm2  reset, DMA rings, firmware download, MAC address
  bm3  country list, calibration, one listen-only scan
  bt   the Bluetooth half (USB): firmware set-up and /dev/hci0; Wi-Fi untouched
  net  the card as a network interface (then scripts/wifi-trial.sh on LeandrOS)

Kernel: ./scripts/build-all.sh --arch x86_64 --kconfig mt7921
"""
import re
import sys

COMMON = "wdt.fch=120 klog.interval=2"
STAGES = {
    "bm1": ("mt7921=1 mt7921.test=bm1 bt.skip=0e8d trial.deadline=10",
            [r"mt7921: chip 7961 rev \w+, driver owns it", r"mt7921: bm1: PASS"]),
    "bm2": ("mt7921=1 mt7921.test=bm2 bt.skip=0e8d trial.deadline=10",
            [r"mt7921: chip 7961 .*fw ", r"mt7921: bm2: PASS"]),
    "bm3": ("mt7921=1 mt7921.test=bm3 bt.skip=0e8d trial.deadline=10",
            [r"mt7921: scan: [1-9]\d* BSS", r"mt7921: bm3: PASS"]),
    "bt": ("trial.deadline=10", [r"\[btusb\] mediatek set-up done", r"\[btusb\] /dev/hci0 ready"]),
    "net": ("mt7921=1 mt7921.net=1 bt.skip=0e8d trial.deadline=45", [r"mt7921: registered netif"]),
}
BAD = [r"mt7921: (bm\d: )?FAIL", r"mt7921: .*(failed|not found)", r"\[btusb\] fail ", r"KERNEL PANIC|kernel panic"]


def check(stage, text):
    """(exit code, lines to print) for one stage's log."""
    want = STAGES[stage][1]
    bad = [l for l in text.splitlines() if any(re.search(p, l) for p in BAD)]
    missing = [p for p in want if not re.search(p, text)]
    if bad:
        return 1, [f"{stage}: FAIL"] + bad[:10]
    if len(missing) == len(want):
        return 3, [f"{stage}: NOT RUN: no line of this trial is in the log"]
    if missing:
        return 1, [f"{stage}: FAIL: the log ends early or a step is missing"] + [f"  no line like: {p}" for p in missing]
    return 0, [f"{stage}: PASS", "  still to do by hand: Linux must find the card and connect again"]


def main(argv):
    if len(argv) == 2 and argv[0] == "cmdline" and argv[1] in STAGES:
        print(f"{STAGES[argv[1]][0]} {COMMON}")
        return 0
    if len(argv) == 3 and argv[0] == "check" and argv[1] in STAGES:
        with open(argv[2], errors="replace") as f:
            code, lines = check(argv[1], f.read())
        print("\n".join(lines))
        return code
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
