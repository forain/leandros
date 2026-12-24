#!/usr/bin/env python3
"""maintests.py -- the [[main_tests.options]] of FleetCI's server.toml, from the tables in runtests.py.

FleetCI runs every suite with a command that `regress` lacks, each by itself, on main and at quiet times. This prints how: which
suites need a kernel with other settings or a machine of a certain kind, and which are left out, with the reason. Print it again after
a change to the tables (harnesstest.py checks that no command of the nightly run is lost).
Usage: python3 maintests.py [offer=machine[,machine] ...]     offers: tcg   emulates aarch64 with EL2 (a host of another architecture)
                                                                     svm   an AMD host with nested virtualization
A suite whose offer is not given is left out.
"""
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import runtests  # noqa: E402

COLLECTIONS = ("alonenew", "alonenight", "regress", "regress2", "slow")
NEEDS = {**dict.fromkeys(("kvm", "kvmv2", "kvmmte", "kvmvhe", "kvmqemu", "kvmqemuv2", "kvmqemumig"), ("aarch64", "tcg")),
         **dict.fromkeys(("kvmx86", "kvmqemux86"), ("x86_64", "svm"))}


def options(offers):
    """[(settings, suites)]; a suite is in one entry at most."""
    own, out = runtests.own_boot(), {}
    regress = set(runtests.SUITES["regress"])
    arch_only = {c.split()[1]: a for c in runtests.ALONENIGHT for p, a in (("host:suitex86.py ", "x86_64"), ("host:suitea64.py ", "aarch64")) if c.startswith(p)}

    def put(suite, **settings):
        out.setdefault(json.dumps(settings), []).append(suite)
    for s in runtests.SUITES:
        arch, need = NEEDS.get(s, (arch_only.get(s), None))
        if s in COLLECTIONS:
            put(s, leave_out="a collection: its suites are run one by one")
        elif s == "kvmgate":
            put(s, leave_out="a collection: kvm, kvmv2, kvmmte and kvmvhe are run one by one")
        elif s in runtests.BY_HAND:
            put(s, leave_out=runtests.BY_HAND[s])
        elif runtests.where(s, own) == "regress":
            if set(runtests.SUITES[s]) - regress:
                put(s, leave_out="in regress, in a VM of its own or in parts")
        elif need and need not in offers:
            put(s, leave_out=f"no machine offers {need}")
        elif s in runtests.KCFG or arch or s in own:
            put(s, **{k: v for k, v in (("arches", [arch] if arch else None), ("kcfg", runtests.KCFG.get(s)), ("needs", [need] if need else None)) if v})
    return [(json.loads(k), v) for k, v in out.items()]


def text(offers):
    out = ["offers = { " + ", ".join(f"{k} = {json.dumps(v)}" for k, v in offers.items()) + " }"] if offers else []
    for settings, suites in options(offers):
        out += ["", "[[main_tests.options]]"]
        if not settings:
            out.append("# boot options, RAM or devices of their own: they and other suites with the same commands do not stand for each other")
        out.append("suites = " + json.dumps(suites))
        out += [f"{k} = {json.dumps(v)}" for k, v in settings.items()]
    return "\n".join(out)


if __name__ == "__main__":
    if any("=" not in a for a in sys.argv[1:]):
        sys.exit(__doc__)
    print(text({k: v.split(",") for k, v in (a.split("=", 1) for a in sys.argv[1:])}))
