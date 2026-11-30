#!/usr/bin/env python3
"""klogpersisttest.py -- /bin/klogpersist (lane pireset): kexec into the plain kernel with klog.persist=1, then
the file /var/log/klog.persist exists with mode 0600, three 10 s rounds on an idle system do not re-append the
tail (no gap line, small growth), and SIGTERM flushes the last lines. Usage: LEANDROS_RUN_ID=<lane> python3 klogpersisttest.py"""
import os, re, sys, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import kexecel2test as k  # noqa: E402


PIDS = "grep -l klogpersist /proc/[0-9]*/comm | cut -d/ -f3"


def val(cmd):
    """Run `cmd` in the guest; return the text between RES< and >RES (console noise is interleaved)."""
    _, o = k.guest(f"echo RES\\<$({cmd})\\>RES")
    m = re.findall(r"RES<([^>]*)>RES", o)
    return m[-1].strip() if m else ""


def size():
    try:
        return int(val("wc -c < /var/log/klog.persist"))
    except ValueError:
        return -1


def main():
    c = k.Chain("K", False, "direct")
    try:
        if not c.start():
            return 1
        c.hop(k.PLAIN, "klog.persist=1", "none", None, False)
        time.sleep(15)
        o = val(PIDS + " | wc -l")
        k.check("daemon running", o.strip() == "1", o)
        o = val("ls -l /var/log/klog.persist | cut -c1-10")
        k.check("file exists, mode -rw-------", o == "-rw-------", o)
        s1 = size()
        time.sleep(32)
        s2 = size()
        k.check("3 rounds: growth < 8 KiB (no tail re-append)", 0 <= s2 - s1 < 8192, f"{s1} -> {s2}")
        o = val("grep -c 'klogpersist: gap' /var/log/klog.persist")
        k.check("no gap line", o == "0", o)
        k.guest("echo PMARK-$((1+1)); kill -TERM $(" + PIDS + "); sleep 2")
        o = val("grep -c PMARK-2 /var/log/klog.persist")
        k.check("SIGTERM flushed the last lines", o not in ("", "0"), o)
    finally:
        c.stop()
    print(f"klogpersisttest: {'PASS' if not k.fails else 'FAIL ' + ', '.join(k.fails)}")
    return 1 if k.fails else 0


if __name__ == "__main__":
    sys.exit(main())
