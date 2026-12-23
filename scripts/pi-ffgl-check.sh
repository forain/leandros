#!/bin/bash
# pi-ffgl-check.sh CREDENTIALS_FILE [--keep]
#
# Verify Firefox on the Pi 5 renders on the GPU (V3D): compositor is WebRender
# (hardware, not software), WebGL 1/2 work on a V3D renderer, no GPU device
# reset. Run with LEANDROS_REMOTE=pi LEANDROS_PI_HOST=<ip>. Holds lock3.sh pi
# for the whole session (short). It logs in through greetd when no session
# runs (desktop-login.sh), installs a TEST-ONLY autoconfig (general.config.*)
# that dumps Troubleshoot.snapshot().graphics to Firefox's stdout, launches
# Firefox on a WebGL probe page and reads the result from /tmp/ffgl/ff.log.
# The autoconfig files are removed on exit. Never prints the cmdline/secrets.
# No screenshots: everything is judged from the dumped text.
# Exit: 0 PASS, 1 FAIL.
set -u
REPO=$(cd "$(dirname "$0")/.." && pwd)
LOCK=${LOCK3:-${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}/orch/box/lock3.sh}
CREDS=${1:?usage: pi-ffgl-check.sh CREDENTIALS_FILE}
if [ -z "${PIFFGL_LOCKED:-}" ]; then PIFFGL_LOCKED=1 exec bash "$LOCK" pi bash "$0" "$@"; fi
RM="python3 $REPO/scripts/remote.py"
OUT=$(mktemp -d "${TMPDIR:-/tmp}/pi-ffgl.XXXXXX")
T=$REPO/scripts/pi-ffgl

cleanup() {
  $RM run 'for p in /proc/[0-9]*; do k=$(cat $p/comm 2>/dev/null); case "$k" in *irefox*|*Content*|RDD*|Socket*|Utility*|Privileged*|WebExt*|Isolated*|forkserver) kill -9 ${p#/proc/} 2>/dev/null;; esac; done; rm -f /usr/lib/firefox/defaults/pref/zz-ffgl.js /usr/lib/firefox/ffgl.cfg' >/dev/null 2>&1
  # session ends on the good kernel: reboot into it only when something else runs
  [ "$($RM run 'cat /tmp/.pi-booted-slot' 2>/dev/null | tr -d '\r\n')" = good ] || $RM pi-boot good >/dev/null 2>&1
}
trap cleanup EXIT

# session: greetd IPC through /bin/greetd-login (password from the creds file's pass= line or first line)
have() { $RM run 'for p in /proc/[0-9]*; do c=$(cat $p/comm 2>/dev/null); [ "$c" = cosmic-panel ] && echo up; done' 2>/dev/null | tr -d '\r' | head -n 1; }
if [ "$(have)" != up ]; then
  if grep -q '^pass=' "$CREDS"; then PW=$(sed -n 's/^pass=//p' "$CREDS" | head -n 1); else PW=$(head -n 1 "$CREDS"); fi
  $RM deploy-files "$REPO/userland/greetdlogin/target/aarch64-unknown-linux-musl/release/greetd-login:/bin/greetd-login:755" >/dev/null 2>&1
  for i in 1 2 3; do
    printf '%s\n' "$PW" | $RM run "/bin/greetd-login --user leandro" >"$OUT/login.txt" 2>&1
    for j in $(seq 1 25); do sleep 3; [ "$(have)" = up ] && break 2; done
  done
fi
echo "session: $(have)"
sleep 5
$RM push "$T/gl.html" /tmp/ffgl-gl.html >/dev/null || { echo FAIL push; exit 1; }
$RM push "$T/ffgl.cfg" /usr/lib/firefox/ffgl.cfg >/dev/null || { echo FAIL push cfg; exit 1; }
$RM push "$T/zz-ffgl.js" /usr/lib/firefox/defaults/pref/zz-ffgl.js >/dev/null || { echo FAIL push pref; exit 1; }
$RM run 'rm -rf /tmp/ffgl; mkdir -p /tmp/ffgl; chmod 777 /tmp/ffgl; chmod 644 /tmp/ffgl-gl.html
 echo "FFGL-T0 uptime $(cut -d. -f1 /proc/uptime)" > /tmp/ffgl/t0; su leandro -c "env XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-1 MOZ_CRASHREPORTER_DISABLE=1 '"${PIFFGL_ENV:-}"' nohup firefox file:///tmp/ffgl-gl.html > /tmp/ffgl/ff.log 2>&1 < /dev/null &"
 t=0; while [ $t -lt 90 ]; do grep -q "^FFGL-END" /tmp/ffgl/ff.log 2>/dev/null && break; sleep 3; t=$((t+3)); done
 cp /tmp/ffgl/ff.log /tmp/ffgl/ff.copy; cat /tmp/ffgl/t0 >> /tmp/ffgl/ff.copy; cat /tmp/ffgl/moz.log* > /tmp/ffgl/moz.copy 2>/dev/null' >/dev/null 2>&1
$RM pull /tmp/ffgl/ff.copy "$OUT/ff.log" >/dev/null 2>&1
$RM pull /tmp/ffgl/moz.copy "$OUT/moz.log" >/dev/null 2>&1
$RM run 'dmesg | grep -E "\[V3D\]|\[v3d\]|\[DRM\]" | grep -v "first " > /tmp/ffgl/dm.txt; head -n 14 /tmp/ffgl/dm.txt; echo ...; tail -n 4 /tmp/ffgl/dm.txt' 2>&1 | grep -viE 'cmdline|command line|psk|wifi|passphrase|password' >"$OUT/dmesg.txt"

grep -a "^FFGL" "$OUT/ff.log" | cut -c1-400
echo "--- gfx critical / device reset lines:"
grep -a -E "DeviceReset|GraphicsCriticalError|WebRender.*(fail|error)|Failed to create" "$OUT/ff.log" | cut -c1-200 | head -n 5
echo "--- kernel gpu hang lines:"; cat "$OUT/dmesg.txt" | cut -c1-200

ok=1
grep -aq '^FFGL-JSON .*"windowLayerManagerType":"WebRender"' "$OUT/ff.log" || { echo "FAIL: compositor is not WebRender"; ok=0; }
grep -aq '^FFGL-JSON .*"numAcceleratedWindows":[1-9]' "$OUT/ff.log" || { echo "FAIL: no GPU-accelerated window"; ok=0; }
grep -aq '^FFGL-JSON .*"webgl1Renderer":"[^"]*V3D' "$OUT/ff.log" || { echo "FAIL: WebGL1 not on V3D"; ok=0; }
grep -aq '^FFGL-WEBGL2 WebGL 2' "$OUT/ff.log" || grep -aq '^FFGL-WEBGL2 .*WebGL 2' "$OUT/ff.log" || { echo "FAIL: WebGL2 context"; ok=0; }
[ "$(grep -ac '^FFGL-DRAW ok' "$OUT/ff.log")" = 2 ] || { echo "FAIL: WebGL1+2 draw/readPixels"; ok=0; }
grep -aq "DeviceReset" "$OUT/ff.log" && { echo "FAIL: GPU device reset"; ok=0; }
grep -q "HANG phase" "$OUT/dmesg.txt" && { echo "FAIL: kernel V3D job hangs (GPU reset)"; ok=0; }
[ $ok = 1 ] && echo "PI-FFGL PASS" || echo "PI-FFGL FAIL (logs in $OUT)"
[ $ok = 1 ]
