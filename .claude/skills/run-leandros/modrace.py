"""The memory check that fusemodtest, fsmodtest and ovlmodtest share: 100 mounts and more against a loop that unloads the module.

A control runs the same `kmodctl rmmod` with nothing mounted, so that what the loop itself costs is not taken for a leak. How
often the loop went round nobody knows before: 97718 times in an emulated guest, where a control of as many rounds takes longer
than the race. So the control has a limit in time, and the growth it shows is taken as it is, not multiplied: a control cut
short allows less growth, never more.
"""
import re
import subprocess

MEMFN = "memfree() { set -- $(grep MemFree /proc/meminfo); echo $2; }"
CONTROL_S = 60
ALLOWED_KB = 4096


def run(d, cmd, to):
    """`driver.py run` through `d`: its output. A shell that is still busy with an earlier command is an answer too."""
    try:
        return d("run", cmd, str(int(to)), timeout=to + 60)[1]
    except subprocess.TimeoutExpired:
        return f"no answer within {to + 60:.0f} s, the shell is busy with an earlier command\n"


def control(module, rounds, secs=CONTROL_S):
    """The guest's command: `rounds` times, or as often as `secs` seconds allow (the clock is asked every 50 rounds)."""
    return (f"{MEMFN}; m0=$(memfree); e=$(date +%s); e=$((e+{secs})); i=0; "
            f"while [ $i -lt {rounds} ]; do if [ $((i%50)) -eq 0 ]; then t=$(date +%s); [ $t -lt $e ] || break; fi; "
            f"kmodctl rmmod {module} >/dev/null 2>&1; i=$((i+1)); done; "
            "m1=$(memfree); echo CTRL_DELTA_KB=$((m0-m1)) CTRL_N=$i; echo CT_END")


def judge(race, ctrl):
    """(good, text) from the output of the race and of its control. Not measured is not good, and the text says why."""
    dm = re.search(r"MEM_DELTA_KB=(-?\d+) FD0=(\d+) FD1=(\d+)", race)
    bn = re.search(r"\bBN=(\d+)", race)
    if not dm or not bn:
        return False, "not measured: the race did not finish; " + race.strip()[-160:]
    grown, n = int(dm[1]), int(bn[1])
    text = f"{dm[0]} in {n} rounds"
    if dm[2] != dm[3]:
        return False, text + ": a descriptor leaked"
    cd = re.search(r"CTRL_DELTA_KB=(-?\d+) CTRL_N=(\d+)", ctrl)
    if not cd or n and not int(cd[2]):
        return False, f"{text}; not measured: the control did not finish; {ctrl.strip()[-160:]}"
    base, cn = int(cd[1]), int(cd[2])
    text += f"; control {base} KB in {cn}"
    if grown < base + ALLOWED_KB:
        return True, text
    if cn < n and grown < base * n / cn + ALLOWED_KB:
        return False, f"{text}; not measured: the growth is within what {n} rounds of the control might cost, but it was cut short"
    return False, text + ": memory leaked"
