#!/bin/sh
# Idle power measurement, identical on Linux and LeandrOS: reads /sys/class/powercap/intel-rapl:*/energy_uj,
# the optional pmc_core debugfs counters and the battery power_now, over N windows of W seconds.
#   lappower-measure.sh [-n windows] [-w seconds] [-s settle_seconds] [-o csvfile] [-l label]
# One CSV row per window: label,window,secs,pkg_w,core_w,uncore_w,psys_w,batt_w,slp_s0_us_delta,pkg_c2..c10 %.
# Missing sources (no RAPL in a VM, no debugfs, AC power) leave the column empty; exit 2 if no RAPL at all.
N=5; W=60; SETTLE=0; OUT=; LABEL=idle
while getopts n:w:s:o:l: o; do
  case $o in n) N=$OPTARG;; w) W=$OPTARG;; s) SETTLE=$OPTARG;; o) OUT=$OPTARG;; l) LABEL=$OPTARG;; *) sed -n 2,7p "$0"; exit 1;; esac
done
PC=/sys/class/powercap
[ -e $PC/intel-rapl:0/energy_uj ] && [ ! -r $PC/intel-rapl:0/energy_uj ] && { echo "lappower: run as root (energy_uj is readable by root only)" >&2; exit 2; }
[ -r $PC/intel-rapl:0/energy_uj ] || { echo "lappower: no RAPL (/sys/class/powercap/intel-rapl:0) on this machine" >&2; exit 2; }
DBG=/sys/kernel/debug/pmc_core
BAT=$(ls -d /sys/class/power_supply/BAT* 2>/dev/null | head -n 1)

up() { cut -d' ' -f1 /proc/uptime; }
rd() { cat "$1" 2>/dev/null || echo ""; }
# energy_uj of a domain dir, or empty
en() { rd "$PC/$1/energy_uj"; }
rng() { rd "$PC/$1/max_energy_range_uj"; }
# package C-state counters: "C2 0x..." lines -> decimal list c2..c10 (empty when pmc_core is not there)
pcs() {
  [ -r $DBG/package_cstate_show ] || return 0
  awk '{ gsub(":",""); v=$3; sub(/^0x/,"",v); n=0; for(i=1;i<=length(v);i++) n=n*16+index("0123456789abcdef",tolower(substr(v,i,1)))-1; printf "%s=%.0f ", $2, n }' $DBG/package_cstate_show
}
tsc_khz() { awk -F: '/^cpu MHz/ {printf "%.0f", $2*1000; exit}' /proc/cpuinfo; }
batw() {
  [ -n "$BAT" ] || return 0
  p=$(rd $BAT/power_now); [ -n "$p" ] && [ "$p" != 0 ] && awk -v p="$p" 'BEGIN{printf "%.3f", p/1e6}'
}

HDR="label,window,secs,pkg_w,core_w,uncore_w,psys_w,batt_w,slp_s0_us_delta,pc2,pc3,pc6,pc7,pc8,pc9,pc10"
[ -n "$OUT" ] && [ ! -s "$OUT" ] && echo "$HDR" > "$OUT"
echo "$HDR"
[ "$SETTLE" -gt 0 ] && sleep "$SETTLE"
TSC=$(tsc_khz)
ROWS=
i=1
while [ $i -le $N ]; do
  t0=$(up); p0=$(en intel-rapl:0); c0=$(en intel-rapl:0:0); u0=$(en intel-rapl:0:1); s0=$(en intel-rapl:1)
  l0=$(rd $DBG/slp_s0_residency_usec); k0=$(pcs)
  sleep "$W"
  t1=$(up); p1=$(en intel-rapl:0); c1=$(en intel-rapl:0:0); u1=$(en intel-rapl:0:1); s1=$(en intel-rapl:1)
  l1=$(rd $DBG/slp_s0_residency_usec); k1=$(pcs); b=$(batw)
  row=$(awk -v t0="$t0" -v t1="$t1" -v p0="$p0" -v p1="$p1" -v c0="$c0" -v c1="$c1" -v u0="$u0" -v u1="$u1" \
            -v s0="$s0" -v s1="$s1" -v l0="$l0" -v l1="$l1" -v k0="$k0" -v k1="$k1" -v tsc="$TSC" -v b="$b" \
            -v mp="$(rng intel-rapl:0)" -v mc="$(rng intel-rapl:0:0)" -v mu="$(rng intel-rapl:0:1)" -v ms="$(rng intel-rapl:1)" '
    function w(a, z, m, dt,   d) { if (a == "" || z == "") return ""; d = z - a; if (d < 0) d += m; return sprintf("%.3f", d / 1e6 / dt) }
    function parse(s, arr,   n, i, f, kv) { n = split(s, f, " "); for (i = 1; i <= n; i++) { split(f[i], kv, "="); arr[kv[1]] = kv[2] } }
    BEGIN {
      dt = t1 - t0
      printf "%.1f,%s,%s,%s,%s,%s,", dt, w(p0,p1,mp,dt), w(c0,c1,mc,dt), w(u0,u1,mu,dt), w(s0,s1,ms,dt), b
      printf "%s", (l0 != "" && l1 != "") ? l1 - l0 : ""
      parse(k0, a); parse(k1, z)
      split("C2 C3 C6 C7 C8 C9 C10", names, " ")
      for (i = 1; i <= 7; i++) {
        n = names[i]
        if (n in a && n in z && tsc > 0) printf ",%.1f", (z[n] - a[n]) / (tsc * 1000 * dt) * 100; else printf ","
      }
    }')
  line="$LABEL,$i,$row"
  echo "$line"
  ROWS="$ROWS
$line"
  [ -n "$OUT" ] && echo "$line" >> "$OUT"
  i=$((i + 1))
done
echo "$ROWS" | awk -F, 'NF > 4 && $4 != "" { v[++n] = $4 } END {
  if (!n) exit
  for (i = 1; i <= n; i++) for (j = i + 1; j <= n; j++) if (v[j] < v[i]) { t = v[i]; v[i] = v[j]; v[j] = t }
  m = (n % 2) ? v[(n + 1) / 2] : (v[n / 2] + v[n / 2 + 1]) / 2
  printf "# package power: median %.3f W  min %.3f  max %.3f  (%d windows)\n", m, v[1], v[n], n }'
