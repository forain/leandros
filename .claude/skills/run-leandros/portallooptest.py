#!/usr/bin/env python3
"""portallooptest.py <arch> [tag]: does xdg-desktop-portal ever stop answering? (by hand, suite `portalloop`)

Seen once on a Pi 5: after a login the portal answered nobody, its main thread in a futex wait. One desktop session
(ffsession.py), and in it portalloop.sh as often as fits in PORTALLOOP_SECONDS (900): the portal, its cosmic backend and
the permission store end, a client makes the bus start them again and asks for a screenshot, with PORTALLOOP_LIMIT (90 s).
Without an answer it writes down, for the portal, both backends and the bus: every thread (name, state, wchan, syscall),
the descriptors, the unread bytes of each socket. LeandrOS has no /proc/<pid>/stack, so there are no stacks.

Then one hang is made on purpose: a permission dialog that nobody answers, and another client that leaves the bus. The
portal's worker holds the lock of the request while it waits for the dialog, and its main thread takes that lock for each
client that leaves. That is a fault of the portal, not of the kernel: reported as KNOWN, it does not fail the test.

FAIL: a hang or an error in the loop, or no usable dump. All of the output: $FFSESSION_OUT/run-<tag>/post.txt.
"""
import os
import re
import sys

LIMIT = 2700   # HOST_TIMEOUTS in runtests.py


def verdict(text):
    """(passed, lines to print) for the output of portalloop.sh."""
    lines = [l.strip() for l in text.splitlines()]
    pl = list(dict.fromkeys(l for l in lines if l.startswith("PL ")))   # the script prints them twice
    loop = re.search(r"^PL LOOP rounds=(\d+) errors=(\d+) hang=(\d+)", "\n".join(pl), re.M)
    dumps = re.search(r"^PL DUMPS threads=(\d+) fds=(\d+) sockets=(\d+)", "\n".join(pl), re.M)
    dialog = re.search(r"^PL DIALOG start=ok hang=(\d)", "\n".join(pl), re.M)
    bad = []
    if not loop or "PL END" not in pl:
        bad.append("the guest script did not end")
    if loop and int(loop[1]) < 2:
        bad.append("fewer than two rounds")
    if loop and int(loop[3]):
        bad.append("the portal stopped answering, see the dump")
    if loop and int(loop[2]):
        bad.append(f"{loop[2]} rounds with an error")
    if not dumps or "0" in dumps.groups():
        bad.append("the dump has no threads, descriptors or sockets")
    if not dialog:
        bad.append("the part with the dialog did not start")
    elif dialog[1] == "1":
        pl.append("KNOWN the portal hangs when a client leaves the bus during an unanswered permission dialog")
    return not bad, pl + ["BAD " + b for b in bad] + [l for l in lines if re.match(r"D |DUMP-", l)]


def main():
    import driver
    import ffsdiag
    here = os.path.dirname(os.path.abspath(__file__))
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    tag = sys.argv[2] if len(sys.argv) > 2 else f"portalloop-{arch}"
    out = os.environ.setdefault("FFSESSION_OUT", "/tmp/ffsession")
    os.environ.setdefault("LEANDROS_RUN_ID", "portalloop")
    scale = driver.wait_scale(arch)
    secs = int(float(os.environ.get("PORTALLOOP_SECONDS", 900)) * scale)
    limit = int(float(os.environ.get("PORTALLOOP_LIMIT", 90)) * scale)
    budget = LIMIT * scale - 30
    rc, flines, _ = ffsdiag.run(arch, tag, ["--nofirefox", "--noterm", "--put", f"{here}/portalloop.sh:/tmp/portalloop.sh",
                                            "--post", f"/bin/sh /tmp/portalloop.sh {secs} {limit} 2>&1", "--post-timeout", "2100"], budget)
    try:
        with open(f"{out}/run-{tag}/post.txt") as f:
            text = f.read()
    except OSError:
        text = ""
    ok, lines = verdict(text)
    print("\n".join(lines))
    ffsdiag.diag(flines, f"{out}/run-{tag}", ok)
    print(f"portallooptest.py {arch}: {'PASS' if ok else 'FAIL'} (ffsession rc {rc}, {out}/run-{tag})")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
