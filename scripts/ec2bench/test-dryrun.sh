#!/usr/bin/env bash
# Golden test of the ec2bench harness: every aws/ssh command of a full session, no AWS call.
#   scripts/ec2bench/test-dryrun.sh [--update]
set -euo pipefail
D="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$D/../.." && pwd)"
sleep() { :; }; export -f sleep   # nothing is started that has to be waited for
got="$(mktemp)"; trap 'rm -f "$got"' EXIT
for a in x86_64 aarch64; do
    EC2_IMAGE=build/ec2-$a.img "$D/ec2-bench.sh" --dry-run --arch "$a" --reps 1 --out /nonexistent/out all 2>&1
    EC2_IMAGE=build/ec2-$a.img "$D/ec2-bench.sh" --dry-run --no-peer --arch "$a" --reps 1 --out /nonexistent/out all 2>&1
done | sed -e 's#/nonexistent/out#OUT#g' -e "s#$REPO/#REPO/#g" > "$got"
if [[ "${1:-}" == --update ]]; then cp "$got" "$D/golden/dryrun.txt"; echo updated; exit 0; fi
diff -u "$D/golden/dryrun.txt" "$got" && echo "ec2bench dry-run golden: ok"
