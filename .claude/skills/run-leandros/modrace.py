"""The memory check that fusemodtest, fsmodtest and ovlmodtest share: 100 mounts and more against a loop that unloads the module.

A control runs the same `kmodctl rmmod` with nothing mounted, so that what the loop itself costs is not taken for a leak. How
often the loop went round nobody knows before: 97718 times in an emulated guest, where a control of as many rounds takes longer
than the race. So the control has a limit in time, and the growth it shows is taken as it is, not multiplied: a control cut
short allows less growth, never more.

`reload` and `judge_reload` are the check of fatmodtest, ext4modtest, fsmodtest and fusemodtest that load and rmmod alone give the memory back. A leak grows
with the cycles, a cache fills up once, so memory is read after 50, 100 and 200 cycles. Three things are kept out of the figure:
clean page cache (dropped), stacks of dead tasks that the kernel keeps for reuse (counted out), and stacks still on their way
there (waited for, up to SETTLE_S). A stack that stays in use is not counted out: a module that leaves a thread behind must show.
"""
import re
import subprocess

MEMFN = "memfree() { set -- $(grep MemFree /proc/meminfo); echo $2; }"
CONTROL_S = 60
ALLOWED_KB = 4096
RELOADS = (50, 100, 200)
RELOAD_KB = 1024       # in all, after the last cycle
RELOAD_GROWTH_KB = 512  # from the first reading to the last: less than one 4 KB page per cycle
STACK_KB = 128
SETTLE_S = 20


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


def reload(module):
    """The guest's command: load and rmmod `module`, with a reading before the first cycle and after each count in RELOADS."""
    return (f"{MEMFN}; ks() {{ set -- $(grep \"^$1 \" /proc/kstackstat); echo $2; }}; busy() {{ echo $(($(ks guarded_live_task)+$(ks parked_slots))); }}; "
            "sample() { echo 3 > /proc/sys/vm/drop_caches; m=$(memfree); c=$(ks cached); b=$(busy); }; "
            f"settle() {{ w=0; while [ $(busy) -gt $b0 ] && [ $w -lt {SETTLE_S} ]; do w=$((w+1)); sleep 1; done; }}; "
            f"upto() {{ while [ $i -lt $1 ]; do kmodctl load {module} >/dev/null || break; kmodctl rmmod {module} >/dev/null || break; i=$((i+1)); done; settle; sample; "
            f"echo LR_AT=$i RAW_KB=$((m0-m)) CACHED=$((c-c0)) BUSY=$((b-b0)) WAITED=$w LR_DELTA_KB=$((m0-m-(c-c0)*{STACK_KB})); }}; "
            f"kmodctl rmmod {module}; sample; m0=$m; c0=$c; b0=$b; i=0; " + "".join(f"upto {n}; " for n in RELOADS) + "echo LR_END")


def judge_reload(out):
    """(good, text) from the output of `reload`."""
    rows = re.findall(r"^(LR_AT=(\d+) .*LR_DELTA_KB=(-?\d+))\s*$", out, re.M)
    text = "; ".join(r[0] for r in rows)
    kb = [int(r[2]) for r in rows]
    if tuple(int(r[1]) for r in rows) != RELOADS:
        return False, "not measured: the cycles did not finish; " + (text or out.strip()[-160:])
    return kb[-1] < RELOAD_KB and kb[-1] - kb[0] < RELOAD_GROWTH_KB, text
