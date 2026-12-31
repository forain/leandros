#!/bin/bash
# scaling.sh - how the kernel build time of LeandrOS grows with the number of CPUs: in a farmvm guest and on the host.
#
#   scripts/selfhost/scaling.sh [--cpus "2 4 8 16 32"] [--runs 3] [--mem GB] [--out DIR] [--no-host] [--dry-run]
#
# For every CPU count it restarts the guest with that many CPUs and times `runs` clean builds (farmvm-build.sh kernel),
# then the same source and the same cargo command on the host, held to the same number of CPUs. The table goes to
# DIR/scaling.txt. Before it: scripts/selfhost/stage.sh x86_64, and the images of this checkout (build-all.sh).
# The machine must be quiet the whole time. Docs: docs/development/selfhost.md
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FARMVM="${FARMVM_SH:-$ROOT/scripts/farmvm.sh}"
BUILD="$ROOT/scripts/selfhost/farmvm-build.sh"
STAGE="${LEANDROS_SELFHOST_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/leandros/selfhost}/x86_64"
CPUS="2 4 8 16 32"; RUNS=3; MEM=64; OUT="$PWD/selfhost-out/scaling"; HOST=1; DRY=0
die() { echo "scaling: $*" >&2; exit 1; }
while [ $# -gt 0 ]; do case "$1" in
    --cpus) CPUS="${2:?}"; shift 2 ;; --runs) RUNS="${2:?}"; shift 2 ;; --mem) MEM="${2:?}"; shift 2 ;;
    --out) OUT="${2:?}"; shift 2 ;; --no-host) HOST=0; shift ;; --dry-run) DRY=1; shift ;;
    *) sed -n 2,10p "$0"; exit 2 ;; esac; done
[[ "$RUNS" =~ ^[1-9][0-9]*$ ]] || die "--runs is a number"
for n in $CPUS; do [[ "$n" =~ ^[1-9][0-9]*$ ]] && [ $((n % 2)) = 0 ] || die "--cpus: even numbers only (the guest has 2 threads a core)"; done
[ -f "$STAGE/SHA256SUMS" ] || [ "$DRY" = 1 ] || die "nothing staged in $STAGE (scripts/selfhost/stage.sh x86_64)"
[ ! -e "$OUT" ] || [ "$DRY" = 1 ] || die "$OUT exists, take another --out"
x() { echo "+ $*"; [ "$DRY" = 1 ] || "$@"; }
# the seconds of a summary or build log line "... cargo build 123 s"
secs() { sed -n 's/.*cargo build \([0-9]*\) s.*/\1/p' "$1" | tail -n 1; }
median() { [ $# -gt 0 ] || { echo -; return; }; printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }

if [ "$HOST" = 1 ] && [ "$DRY" = 0 ]; then
    H="$OUT/host"; mkdir -p "$H/cargo"
    tar -C "$H" -xzf "$STAGE/leandros-src.tar.gz" && tar -C "$H/cargo" -xzf "$STAGE/cargo-home.tar.gz" || die "unpacking the staged source"
fi
[ "$DRY" = 1 ] || mkdir -p "$OUT"
ROWS=()
for n in $CPUS; do
    x "$FARMVM" stop
    x "$FARMVM" start --smp "$n" --mem "$MEM" || die "no guest with $n CPUs"
    if ! { [ "$DRY" = 0 ] && "$FARMVM" run 'mkdir -p /farm; test -x /farm/sk/usr/bin/gcc' >/dev/null 2>&1; }; then
        x "$BUILD" setup || die "setup"
    fi
    g=(); h=()
    for r in $(seq "$RUNS"); do
        OUT="$OUT" x "$BUILD" kernel "$n" "cpus$n-$r" || die "guest build with $n CPUs, run $r"
        [ "$DRY" = 1 ] || g+=("$(secs "$OUT/cpus$n-$r/summary.txt")")
    done
    if [ "$HOST" = 1 ]; then
        for r in $(seq "$RUNS"); do
            echo "+ host build on CPUs 0-$((n - 1)), run $r"
            [ "$DRY" = 1 ] && continue
            rm -rf "$H/target"; t=$(date +%s)
            CARGO_HOME="$H/cargo" KERNEL_CARGO_FLAGS="--offline --features $(cat "$STAGE/kernel-features")" \
                taskset -c "0-$((n - 1))" sh "$H/leandros/scripts/selfhost/kernel-cargo.sh" "$H/leandros" "$H/target" x86_64 "$n" > "$OUT/host-cpus$n-$r.log" 2>&1 \
                || die "host build with $n CPUs, see $OUT/host-cpus$n-$r.log"
            h+=($(($(date +%s) - t)))
        done
    fi
    [ "$DRY" = 1 ] || ROWS+=("$n $(median "${g[@]}") $(median ${h[@]+"${h[@]}"}) ${g[*]} / ${h[*]-}")
done
x "$FARMVM" stop
[ "$DRY" = 1 ] && exit 0
{ echo "source $(cat "$STAGE/leandros-src.rev"), $RUNS runs, median seconds of a clean kernel build"
  echo "cpus guest_s host_s guest/host speedup_guest   (runs: guest / host)"
  first=""
  for row in "${ROWS[@]}"; do
      read -r n gm hm rest <<< "$row"
      first=${first:-$gm}
      awk -v n="$n" -v g="$gm" -v h="$hm" -v f="$first" -v r="$rest" 'BEGIN {
          printf "%d %d %s %s %.2f   %s\n", n, g, h, (h+0 > 0 ? sprintf("%.2f", g/h) : "-"), (g+0 > 0 ? f/g : 0), r }'
  done; } | tee "$OUT/scaling.txt"
