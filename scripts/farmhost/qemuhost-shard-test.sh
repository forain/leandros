#!/bin/bash
# qemuhost-shard-test.sh - the copy checks of qemuhost-shard.sh with a stand-in for ssh. No guest, no network.
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
T=$(mktemp -d); NAME="qhtest-$$"; trap 'rm -rf "$T" "/tmp/leandros-$NAME-ssh"' EXIT
fails=0
ok() { if [ "$1" = 0 ]; then echo "ok   $2"; else echo "FAIL $2"; fails=$((fails + 1)); fi; }
# The stand-in keeps "the guest's" file in $T/g; $T/drop fails the next copy, $T/short cuts it off.
cat > "$T/ssh" <<'E'
#!/bin/bash
c=${!#}
case "$c" in
"cat > "*) if [ -e "$T/drop" ]; then rm "$T/drop"; head -c 1000 >/dev/null; echo "Connection closed by remote host" >&2; exit 255; fi
    if [ -e "$T/short" ]; then rm "$T/short"; head -c 1000 > "$T/g"; cat > /dev/null; else cat > "$T/g"; fi ;;
"sha256sum < "*) sha256sum < "$T/g" ;;
dmesg) echo guest-log ;;
esac
E
chmod +x "$T/ssh"; echo "127.0.0.1 2222 $T/known" > "/tmp/leandros-$NAME-ssh"
export T PATH="$T:$PATH" FARMVM_NAME="$NAME" OUT="$T/out"
Q="$HERE/qemuhost-shard.sh"
"$Q" copytest 2 1 > "$T/log" 2>&1; [ $? = 0 ] && grep -q '2 copies of 1 MiB: 0 lost connections, 0 with other content' "$T/log"; ok $? "good copies pass"
touch "$T/drop"; "$Q" copytest 2 1 > "$T/log" 2>&1; [ $? = 1 ] && grep -q '1 lost connections, 0 with' "$T/log" && grep -q guest-log "$T/out/copytest/copy1.dmesg"; ok $? "a lost connection is counted and the guest log kept"
touch "$T/short"; "$Q" copytest 2 1 > "$T/log" 2>&1; [ $? = 1 ] && grep -q '0 lost connections, 1 with' "$T/log"; ok $? "a short file is counted"
[ ! -e "$T/out/copytest/data" ]; ok $? "the test file is removed"
"$Q" copytest x >/dev/null 2>&1; [ $? = 2 ]; ok $? "a count that is no number is refused"
[ "$fails" = 0 ] && echo "qemuhost-shard-test: all ok"; exit $((fails > 0))
