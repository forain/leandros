#!/usr/bin/env bash
# Runs scripts/installer-test.sh (unchanged source) with a personalized install: derives a patched copy in
# the tree's scripts/ dir that installs with --user/--full-name/--password-hash-file/--timezone/--keymap
# and, after the target boots alone, checks the account, time zone and keyboard files over ssh.
#
#   test/installer-setup-test.sh <aarch64|x86_64> [virtio|nvme]       (env: ROOT = built tree, default this repo;
#                                                                      LEANDROS_INSTALL_BIN = fresh installer)
# Lane instsetup-tests owns the permanent version of this check; this wrapper keeps the lane test self-contained.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="${ROOT:-$(cd "$HERE/../../.." && pwd)}"
SRC="$ROOT/scripts/installer-test.sh"
GEN="$ROOT/scripts/.installer-setup-test.gen.sh"
USER_="${INSTSETUP_USER:-alice}"; TZ_="${INSTSETUP_TZ:-Europe/Berlin}"; KM_="${INSTSETUP_KEYMAP:-de:nodeadkeys}"
PW_="${INSTSETUP_PASSWORD:-correct horse}"
HASH="$(openssl passwd -6 -salt "abcdefgh12345678" "$PW_")"
python3 - "$SRC" "$GEN" "$USER_" "$TZ_" "$KM_" "$HASH" <<'PY'
import sys
src, gen, user, tz, km, h = sys.argv[1:7]
h = h.replace('$', '\\$')
s = open(src).read()
old = '$REMOTE run "leandros-install install --target $TARGET_DEV --yes --json" > "$WORK/install.log"'
assert s.count(old) == 1
new = ('$REMOTE run "umask 077; printf \'%s\\n\' \'' + h + '\' > /tmp/pw.hash; leandros-install validate-setup --user ' + user +
       ' --timezone ' + tz + ' --keymap ' + km + ' --json"  > "$WORK/validate.log" || fail "validate-setup"\n'
       'grep -q \'"ev":"setup"\' "$WORK/validate.log" && ! grep -q \'\\$6\\$\' "$WORK/validate.log" || fail "validate-setup event"\n'
       '$REMOTE run "leandros-install install --target $TARGET_DEV --yes --json --user ' + user + ' --full-name \'Alice Test\' --password-hash-file /tmp/pw.hash --timezone ' + tz +
       ' --keymap ' + km + ' --lock-root" > "$WORK/install.log"')
s = s.replace(old, new)
chk = r'''
# --- personalization checks (generated)
SH="$($REMOTE run 'id USER_; echo c1=$(grep -c ^leandro: /etc/passwd /etc/group /etc/shadow /etc/subuid /etc/subgid | tr "\n" " "); echo home=$(stat -c "%u %a" /home/USER_); echo ls=$(ls /home | tr "\n" " "); echo tz=$(cat /etc/timezone) zone=$(date +%Z); echo vc=$(cat /etc/vconsole.conf); echo x11=$(grep -c XkbLayout /etc/X11/xorg.conf.d/00-keyboard.conf); echo xkb=$(cat /usr/share/cosmic/com.system76.CosmicComp/v1/xkb_config | tr -d "\n"); echo rootsh=$(grep ^root: /etc/shadow | cut -c1-6); echo usersh=$(grep ^USER_: /etc/shadow | cut -c1-12)' | tr -d '\r')"
echo "$SH" | sed 's/^/   /'
echo "$SH" | grep -q 'uid=1000(USER_) gid=1000(USER_)' || fail "id USER_"
echo "$SH" | grep -q 'wheel' || fail "USER_ not in wheel"
echo "$SH" | grep -q 'c1=/etc/passwd:0 /etc/group:0 /etc/shadow:0 /etc/subuid:0 /etc/subgid:0' || fail "leandro entries remain"
echo "$SH" | grep -q 'home=1000 700' || fail "/home/USER_ owner/mode"
echo "$SH" | grep -q 'ls=.*USER_' && ! echo "$SH" | grep -q 'ls=.*leandro ' || fail "/home listing"
echo "$SH" | grep -q 'tz=TZ_ zone=C' || fail "time zone"
echo "$SH" | grep -q 'vc=KEYMAP=de-latin1-nodeadkeys' || fail "vconsole.conf"
echo "$SH" | grep -q 'layout: "de"' || fail "cosmic xkb_config"
echo "$SH" | grep -q 'rootsh=root:!' || fail "root not locked"
echo "$SH" | grep -q 'usersh=USER_:\$6\$' || fail "USER_ hash"
ok "personalized: account USER_, zone TZ_, keymap KM_, root locked"
$REMOTE run 'ls /bin/su >/dev/null 2>&1 && echo hassu' | grep -q hassu && { $REMOTE run "su USER_ -c id" 2>&1 | grep -q 'uid=1000(USER_)' && ok "su USER_ -c id" || echo "note: su USER_ -c id gave no uid=1000(USER_)"; } || true
'''.replace('USER_', user).replace('TZ_', tz).replace('KM_', km)
marker = 'ok "userland up (login stage reached)"\n'
assert s.count(marker) == 1
s = s.replace(marker, marker + chk)
s = s.replace('PASS: installer-test', 'PASS: installer-setup-test')
open(gen, 'w').write(s)
PY
chmod +x "$GEN"
exec "$GEN" "$@"
