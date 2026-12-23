#!/usr/bin/env python3
"""check-config-off.py [--arch A] [--list] [--target-dir D] [SYMBOL...]: does the kernel compile with a driver switched off?

Normal builds and check-rpi5.sh only see the options of the defconfigs, so code that needs an option breaks unnoticed when
it is `n`. For every option of configs/<arch>_defconfig that is on and changes the kernel's cargo features this runs
`cargo check` with that option (and what depends on it) off and everything else as it was. Options that lead to the same
features are checked once. --list prints the cases and runs nothing. Without --arch both architectures.
A case takes as long as `cargo check` of the kernel, or of the drivers crate when the option gates code there.
Exit 1 when a case fails; warnings are errors (scripts/lib/deny-warnings.sh).
"""
import argparse
import importlib.util
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
spec = importlib.util.spec_from_file_location("to_cargo", os.path.join(ROOT, "scripts/kconfig/to-cargo.py"))
tc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tc)


def cases(arch):
    """[(symbols, features)] with one option off each."""
    k = tc.load(arch)
    k.load_config(os.path.join(ROOT, "configs", arch + "_defconfig"))
    base = tuple(tc.features(k)[0])
    out = {}
    for sym in k.unique_defined_syms:
        if sym.type not in (tc.kconfiglib.BOOL, tc.kconfiglib.TRISTATE) or sym.tri_value == 0 or sym.name.startswith(("ARCH_", "BOARD_")):
            continue
        old = sym.user_value
        sym.set_value(0)
        f = tuple(tc.features(k)[0])
        if sym.tri_value == 0 and f != base:
            out.setdefault(f, []).append(sym.name)
        if old is None:
            sym.unset_value()
        else:
            sym.set_value(old)
    return [(names, list(f)) for f, names in out.items()]


def check(arch, feats, target_dir):
    r = subprocess.run(["bash", "-c", '. "$0/scripts/lib/deny-warnings.sh"; exec "$@"', ROOT, "cargo", "check", "-p", "kernel", "--features", ",".join(feats),
                        "--target", "%s/targets/%s-unknown-kernel.json" % (ROOT, arch), "--target-dir", target_dir, "--release",
                        "-Z", "build-std=core,alloc", "-Zbuild-std-features=compiler-builtins-mem", "-Zjson-target-spec"],
                       cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
    if r.returncode:
        found = re.findall(r"^error.*(?:\n.+){0,8}", r.stdout, re.M)
        print("\n".join(found[:6]) or r.stdout[-2000:])
    return r.returncode == 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--arch", choices=["x86_64", "aarch64"])
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--target-dir", default=os.path.join(ROOT, "target/check-config-off"))
    ap.add_argument("symbols", nargs="*")
    a = ap.parse_args()
    want, failed, n = {s.replace("CONFIG_", "", 1) for s in a.symbols}, 0, 0
    for arch in [a.arch] if a.arch else ["x86_64", "aarch64"]:
        for names, feats in cases(arch):
            if want and not want & set(names):
                continue
            n += 1
            what = "%s %s=n" % (arch, "/".join(names))
            if a.list:
                print(what)
                continue
            ok = check(arch, feats, a.target_dir)
            failed += not ok
            print(("ok    " if ok else "FAIL  ") + what, flush=True)
    if not n:
        sys.exit("check-config-off: no such option is on in a defconfig: %s" % " ".join(sorted(want)))
    print("check-config-off: %d cases%s" % (n, "" if a.list else ", %d failed" % failed))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
