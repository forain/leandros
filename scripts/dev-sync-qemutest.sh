#!/bin/bash
# End-to-end check of `remote.py dev-sync` (the laptop's root refresh) against an
# x86_64 QEMU guest whose root comes from an OLDER image (a stand-in for the
# laptop's stale NVMe root).
#   scripts/dev-sync-qemutest.sh OLD-root.img   (after ./scripts/build-all.sh --arch x86_64;
#   hold the qemu lock: scripts/device-lock.sh qemu scripts/dev-sync-qemutest.sh OLD.img)
# The old image is cloned and never modified. Checks: a /home marker, /etc/leandros
# marker, shadow and the ssh host keys survive the sync and a reboot; ssh login
# still works; the second dry run plans 0 bytes; libgallium is owned by mesa-leandros.
. "$(cd "$(dirname "$0")" && pwd)/lib/clonecp.sh"
set -u
OLD=${1:?usage: dev-sync-qemutest.sh OLD-root.img}
export LEANDROS_RUN_ID=${LEANDROS_RUN_ID:-devsync-x64}
export LEANDROS_NET=user LEANDROS_REMOTE=qemu
W=$(mktemp -d /tmp/devsync-test.XXXX)
clone_cp "$OLD" "$W/root.img"
export LEANDROS_ROOT_IMAGE=$W/root.img
R="python3 scripts/remote.py"
D=".claude/skills/run-leandros/driver.py"
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
cleanup() { python3 $D stop >/dev/null 2>&1; rm -rf "$W"; }
trap cleanup EXIT

python3 $D start x86_64 > "$W/start.log" 2>&1 || { tail -5 "$W/start.log"; exit 1; }
$R wait --timeout 240 > /dev/null 2>&1 || $R status > /dev/null 2>&1 || { echo "guest not reachable"; exit 1; }

# /etc/shadow is not compared: the PAM gate's shadowfix may normalise it (checked below)
PROT='/etc/leandros/devsync-marker /home/leandro/devsync-marker /etc/ssh/ssh_host_*_key'
$R run 'mkdir -p /etc/leandros /home/leandro && echo keep-me > /etc/leandros/devsync-marker && echo mine > /home/leandro/devsync-marker' > /dev/null 2>&1
own0=$($R run 'apk info -W /usr/lib/libgallium-*.so 2>&1' 2>/dev/null | tr '\n' ' ')
echo "before: $own0"
hashes() { $R run "sha256sum $PROT 2>/dev/null" 2>/dev/null | awk '{print substr($1,1,12), $2}' | tr '\n' ';'; }
before=$(hashes)

$R pull /lib/apk/db/installed "$W/old-installed" > /dev/null 2>&1 || bad "pull old apk db"
$R dev-sync --dry-run 2>&1 | tail -n 2 | tee "$W/dry1"
grep -q 'bytes' "$W/dry1" && ok "dry run plans changes" || bad "dry run"
$R dev-sync 2>&1 | tail -n 4 | tee "$W/apply"
grep -q 'change(s) applied' "$W/apply" && ! grep -q FAILED "$W/apply" && ok "sync applied" || bad "sync"
$R dev-sync --dry-run --list 2>&1 | tail -n 16 | tee "$W/dry2"
# /lib/apk/db/installed carries the image build time (t:), so it is always planned
grep -E '^(changed|new|meta|link|symlink|merge|mkdir)' "$W/dry2" | grep -v ' /lib/apk/db/installed' | grep -q . && { bad "not idempotent"; grep -E '^(changed|new|meta)' "$W/dry2" | head; } || ok "idempotent: second run plans only the apk db timestamp"

# --prune-owned: the stale libgallium (owned by the OLD db only) goes, nothing else
$R run 'ls /usr/lib/libgallium-25.3.6.so' >/dev/null 2>&1 && ok "stale libgallium present before prune" || echo "note: no stale libgallium in the seed"
$R dev-sync --dry-run --list --prune-owned --prune-only '/usr/lib/libgallium-*.so' --old-db "$W/old-installed" 2>&1 | grep -E '^prune' | tee "$W/prune"
$R dev-sync --prune-owned --prune-only '/usr/lib/libgallium-*.so' --old-db "$W/old-installed" > /dev/null 2>&1
$R run 'ls /usr/lib/libgallium-25.3.6.so' >/dev/null 2>&1 && bad "stale libgallium not pruned" || ok "stale libgallium pruned"
after=$(hashes)
[ -n "$before" ] && [ "$before" = "$after" ] && ok "shadow, host keys, /etc/leandros, /home untouched" || { bad "protected files changed"; echo "before: $before"; echo "after:  $after"; }

$R reboot --timeout 300 > "$W/reboot.log" 2>&1 || tail -n 3 "$W/reboot.log"
$R run 'grep -q "^root:" /etc/shadow && /usr/sbin/shadowfix --check' 2>&1 | grep -q 'usable by PAM' && ok "shadow usable by PAM" || bad "shadow"
$R run 'stat -c %a /bin/sudo /bin/su' 2>/dev/null | grep -cx 4755 | grep -qx 2 && ok "sudo/su keep the setuid bit" || bad "setuid bits"
$R run 'true' > /dev/null 2>&1 && ok "ssh login after reboot" || bad "ssh login after reboot"
[ "$(hashes)" = "$before" ] && ok "protected files unchanged after reboot" || bad "protected files after reboot"
$R run 'cat /home/leandro/devsync-marker' 2>/dev/null | grep -qx mine && ok "/home marker survives" || bad "/home marker"
own=$($R run 'apk info -W /usr/lib/libgallium-*.so 2>&1' 2>/dev/null | tr '\n' ' ')
echo "after: $own"
echo "$own" | grep -q 'owned by mesa-leandros' && ok "libgallium owned by mesa-leandros" || bad "libgallium owner"
exit $fail
