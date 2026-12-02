#!/bin/bash
# devtrial-qemu-test.sh [stick.img]  -- QEMU run of deploy-kernel --reboot + --trial-only + promote:
# the good entry's cmdline keeps its previous args plus only the --persist ones. Needs a release x86_64
# build. Never prints a cmdline: tokens are parsed and asserted, only pass/fail is printed.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export LEANDROS_USB_ALLOW_GENERIC_GPU=1 MTOOLS_SKIP_CHECK=1
IMG=${1:-$ROOT/target/devtrial/stick.img}
export LEANDROS_RUN_ID=devtrial LEANDROS_REMOTE=qemu
RM="python3 $ROOT/scripts/remote.py"
DRV="python3 $ROOT/.claude/skills/run-leandros/driver.py"
fails=0
pass() { echo "PASS: $*"; }
nok() { echo "FAIL: $*"; fails=$((fails+1)); }
# tokens KIND  -> one token per line: kind = good (espctl good_cmdline) | running (/proc/cmdline)
tokens() { if [ "$1" = good ]; then $RM espctl status | sed -n 's/^good_cmdline=//p' | tr ' ' '\n'; else $RM run 'cat /proc/cmdline' | tr -d '\r' | tr ' ' '\n'; fi; }
has() { grep -qxF -- "$2" <<<"$1"; }
chk() { local desc=$1 toks=$2; shift 2; local want=1 t; for t in "$@"; do
    case $t in !*) has "$toks" "${t#!}" && want=0;; *) has "$toks" "$t" || want=0;; esac; done
  [ $want = 1 ] && pass "$desc" || nok "$desc"; }
waitssh() { local i; for i in $(seq 1 90); do $RM run true >/dev/null 2>&1 && return 0; sleep 4; done; return 1; }
[ -f "$IMG" ] || { [ -n "${1:-}" ] && { echo "no image $IMG"; exit 2; }; ./scripts/write-usb.sh x86_64 --image "$IMG" --gpt >/dev/null 2>&1 || { echo "write-usb failed"; exit 2; }; }
LEANDROS_NET=user LEANDROS_USB_STICK=$IMG $DRV start x86_64 >/dev/null 2>&1; waitssh || { echo "no ssh"; exit 2; }
trap '$DRV stop >/dev/null 2>&1' EXIT

# 1. first good: deploy + reboot + promote, then set an explicit default with espctl cmdline good
$RM deploy-kernel --reboot --promote >/dev/null 2>&1 || nok "initial deploy-kernel --reboot --promote"
$RM espctl cmdline good keep.me=1 >/dev/null 2>&1
chk "baseline good has keep.me=1" "$(tokens good)" keep.me=1

# 2. trial with a knob and a persistent arg; promote keeps only the persistent one
$RM deploy-kernel --reboot --append 'trial.knob=1' --persist 'pers.x=1 pers.y=2' >/dev/null 2>&1 || nok "deploy-kernel --reboot (persist)"
waitssh
chk "trial boot carries knob and persist args" "$(tokens running)" trial.knob=1 pers.x=1 pers.y=2 keep.me=1
chk "trial entry: good untouched before promote" "$(tokens good)" keep.me=1 '!trial.knob=1' '!pers.x=1'
$RM promote >/dev/null 2>&1 || nok "promote"
G=$(tokens good)
chk "after promote good keeps keep.me + persist args" "$G" keep.me=1 pers.x=1 pers.y=2
chk "after promote good lacks trial knobs and marker" "$G" '!trial.knob=1' '!netwatch=180'
grep -q '^devpersist=' <<<"$G" && nok "marker leaked into good" || pass "marker not in good"

# 3. a promote with no --persist leaves good exactly as it was
$RM deploy-kernel --reboot --append 'trial.knob=2' >/dev/null 2>&1 || nok "deploy-kernel --reboot (no persist)"
waitssh
$RM promote >/dev/null 2>&1 || nok "promote 2"
chk "no-persist promote: good unchanged" "$(tokens good)" keep.me=1 pers.x=1 pers.y=2 '!trial.knob=2'

# 4. device-update.sh --trial-only: boots + verifies, never promotes
G0=$($RM espctl status | sed -n 's/^good=//p')
TAG=$($RM run 'uname -v' | tr -d '\r' | awk '{print $1}')
touch "$ROOT/target/final-x86_64/kernel" "$ROOT/initrd-x86_64.cpio"
OUT=$("$ROOT/scripts/device-update.sh" laptop "$TAG" --trial-only --append 'trial.knob=3' 2>&1); rc=$?
[ $rc = 0 ] && grep -q '^TRIAL OK (not promoted)' <<<"$OUT" && pass "device-update --trial-only prints TRIAL OK" || nok "device-update --trial-only (rc=$rc)"
waitssh
[ "$($RM espctl status | sed -n 's/^good=//p')" = "$G0" ] && pass "trial-only left good id untouched" || nok "trial-only changed good id"
[ "$($RM espctl status | sed -n 's/^booted_slot=//p')" = trial ] && pass "trial-only: running kernel is the trial" || nok "trial-only: not running trial"
chk "trial-only: good cmdline untouched" "$(tokens good)" keep.me=1 pers.x=1 pers.y=2 '!trial.knob=3'
$RM discard >/dev/null 2>&1
echo "devtrial-qemu-test: fails=$fails"; exit $((fails>0))
