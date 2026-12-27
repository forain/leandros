"""Tells a CPU that the host did not run from one that hangs, by the guest's own [WDOG] report. For every test that must
not fail when the host pauses its VM, and must fail when the kernel stops.
"""
import re

_LINE = re.compile(r"\[WDOG\] +([^\r\n]*)")
_CPU = re.compile(r"(cpu\d+) (took no timer tick|holds |NMI sample: |ticks again after )(.*)")


def wdog(log):
    """(faults, open, pauses) of a console log.

    pauses: reports that the host explains. The CPU ticked again later, and it did not answer the NMI (x86_64) or the kernel's
    record says that the host did not run it (`host 1`: sched::wedge::LateTick::by_host).
    open: reports of CPUs that have not ticked again yet. At the end of a test they are faults.
    faults: every other [WDOG] line: the NMI was answered, the record says `host 0`, nothing is known, or another kind of report.
    """
    faults, pauses, now = [], [], {}
    for m in _LINE.finditer(log):
        c = _CPU.match(m.group(1))
        if not c:
            faults.append(m.group(0))
            continue
        cpu, what, rest = c.groups()
        if what.startswith("took"):
            now.setdefault(cpu, {"text": [], "nmi": []})
        if cpu not in now:
            faults.append(m.group(0))
            continue
        e = now[cpu]
        e["text"].append(m.group(0))
        if what.startswith("NMI"):
            e["nmi"].append("no answer" in rest)
        elif what.startswith("ticks"):
            h = re.search(r", host ([01])\b", rest)
            host = h.group(1) if h else None
            paused = all(e["nmi"]) and host != "0" and (bool(e["nmi"]) or host == "1")
            (pauses if paused else faults).append(" | ".join(e["text"]))
            del now[cpu]
    return faults, [" | ".join(e["text"]) for e in now.values()], pauses
