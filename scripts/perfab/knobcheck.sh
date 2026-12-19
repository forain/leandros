#!/usr/bin/env bash
# Regression check: `fscore.fs=f2fs` on the kernel command line must not change xfs. Runs the xfs fs rows
# on LeandrOS twice (knob off, knob on), same host cores, and fails when stat_hot_t1 / stat_missing_t1 /
# open_close_t1 of the knob-on run are more than 10% slower than the knob-off run.
#   PERFAB_DIR=/data/perfab-x PERFAB_REPO=<checkout with images> scripts/perfab/knobcheck.sh
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
W="${PERFAB_DIR:?set PERFAB_DIR}"; export PERFAB_DIR="$W"
# one quiet-lock hold around both runs (the farm queue yields meanwhile); perfab.sh sees QUIET_HELD and does not wrap again
PERFAB_QUIET="${PERFAB_QUIET-$HOME/code/leandros-artifacts/orch/box/quiet.sh}"
if [[ -z "${QUIET_HELD:-}" && -n "$PERFAB_QUIET" && -x "$PERFAB_QUIET" ]]; then
    export QUIET_HELD=1; exec "$PERFAB_QUIET" hold knobcheck "$0" "$@"
fi
declare -A MED
for mode in off on; do
    if [[ $mode == on ]]; then export PERFAB_L_CMDLINE="fscore.fs=f2fs"; else unset PERFAB_L_CMDLINE; fi
    "$HERE/perfab.sh" --no-a --groups fs --cases fs_xfs --reps 3 all > "$W/knobcheck-$mode.log" 2>&1 || { echo "knobcheck: run $mode failed"; exit 2; }
    cp "$(cat "$W/current")/raw.jsonl" "$W/knobcheck-$mode.jsonl"
done
python3 -I - "$W" <<'E2'
import json, sys, statistics as st
w = sys.argv[1]
def med(mode):
    d = {}
    for l in open(f"{w}/knobcheck-{mode}.jsonl"):
        try: j = json.loads(l)
        except ValueError: continue
        if j.get("os") == "leandros" and j.get("case") == "fs_xfs" and "ns_per_op" in j:
            d.setdefault(j["bench"], []).append(j["ns_per_op"])
    return {k: st.median(v) for k, v in d.items()}
off, on = med("off"), med("on")
bad = 0
for b in ("stat_hot_t1", "stat_missing_t1", "open_close_t1"):
    if b not in off or b not in on: print(f"knobcheck: {b} missing"); bad = 1; continue
    r = on[b] / off[b]
    print(f"knobcheck: xfs {b} off={off[b]:.0f} on={on[b]:.0f} ns ratio={r:.2f} {'FAIL' if r > 1.10 else 'ok'}")
    bad |= r > 1.10
sys.exit(1 if bad else 0)
E2
