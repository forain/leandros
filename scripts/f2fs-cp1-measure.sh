#!/bin/sh
# f2fs-cp1-measure.sh [DIR] [ROUNDS]
# Runs ON LeandrOS, as root: how long an f2fs checkpoint holds the volume lock while it copies the changed blocks.
# DIR (default /home) must lie on an f2fs volume with 200 MB free. Every new empty file is one changed node block. After each step it
# syncs and prints the last checkpoint and the largest since boot; run it soon after boot on an idle machine, or "largest" is of
# something else. A background checkpoint starts at 4096 changed blocks, so the large ones show up in "max", not in "last".
# alloc+copy is the time that a copy without the lock could save. All times in us.
set -eu
top=${1:-/home}
rounds=${2:-3}
dir=$top/.cp1-measure.$$
s=/proc/f2fsstat

get() { while read -r k v; do if [ "${k%[:=]}" = "$1" ]; then echo "$v"; return; fi; done < $s; }
show() {
    a=$(get cp1_alloc_wall_"$1"_us) c=$(get cp1_copy_wall_"$1"_us) b=$(get cp1_blocks_"$1")
    echo "CP1 files=$n which=$1 blocks=$b total=$(get cp1_total_wall_"$1"_us) total_cpu=$(get cp1_total_cpu_"$1"_us)" \
        "scan=$(get cp1_scan_wall_"$1"_us) list=$(get cp1_list_wall_"$1"_us) alloc=$a copy=$c rest=$(get cp1_rest_wall_"$1"_us)" \
        "alloc+copy_per_8192=$((b > 0 ? (a + c) * 8192 / b : 0))"
}

mkdir "$dir"
trap 'rm -rf "$dir"' EXIT
trap 'exit 1' INT TERM
sync
case $(get cp1_blocks_max) in ''|0) echo "$s counts no blocks: f2fs is a module, $top is not on f2fs, or the kernel is older" >&2; exit 1;; esac
r=0
while [ $r -lt "$rounds" ]; do
    for n in 500 2000 3500 8000 16000; do
        mkdir "$dir/d"
        sync
        i=0
        while [ $i -lt $n ]; do : > "$dir/d/$i"; i=$((i + 1)); done
        sync
        show last
        show max
        rm -rf "$dir/d"
        sync
    done
    r=$((r + 1))
done
