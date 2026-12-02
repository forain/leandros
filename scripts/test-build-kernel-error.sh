#!/usr/bin/env bash
# Regression: a kernel/drivers compile error must fail build-all.sh (rc != 0, "BUILD FAILED"),
# in the normal path and in the KMOD_ONLY=1 path (which once ran build_kernel in a `||` context,
# where errexit is off: the cargo error was logged, the stale kernel copied, rc 0).
# Needs an already built tree for the arch (KMOD_ONLY skips userland); run as: scripts/test-build-kernel-error.sh [arch]
set -u
ARCH=${1:-x86_64}
ROOT=$(cd "$(dirname "$0")/.." && pwd); cd "$ROOT"
F=drivers/src/lib.rs
cp "$F" "$F.bmsave"
trap 'mv -f "$F.bmsave" "$F"' EXIT
echo 'fn __build_error_probe() { let x: u32 = "not a number"; }' >> "$F"
LOG=$(mktemp); rc=0
for mode in KMOD_ONLY=1 NORMAL=1; do
    env "$mode" ./scripts/build-all.sh --arch "$ARCH" >"$LOG" 2>&1; brc=$?
    if [ $brc -eq 0 ] || ! grep -q "BUILD FAILED" "$LOG"; then
        echo "FAIL ($mode): injected compile error, build-all rc=$brc"; tail -3 "$LOG"; rc=1
    else echo "ok ($mode): rc=$brc"; fi
done
rm -f "$LOG"; [ $rc = 0 ] && echo "build kernel-error guard OK"; exit $rc
