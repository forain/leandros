#!/bin/bash
# farmvm-build-test.sh - farmvm-build.sh against a stand-in for farmvm.sh. No guest, no network but 127.0.0.1.
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
fails=0
ok() { if [ "$1" = 0 ]; then echo "ok   $2"; else echo "FAIL $2"; fails=$((fails + 1)); fi; }
# The stand-in logs each guest command; for the build it fetches and uploads over the URL it was given, as the guest does.
cat > "$T/farmvm" <<'E'
#!/bin/bash
[ "$1" = run ] || exit 9
echo "$2" >> "$T/calls"
case "$2" in
*'" /farm "'*) [ ! -e "$T/nofarm" ] ;;
*g.sh*) [ ! -e "$T/broken" ] || exit 1
    N=guest-build-kernel.sh; L=build-x86_64.log
    case "$2" in *guest-build-all.sh*) N=guest-build-all.sh; L=full-x86_64.log ;; esac
    U=$(grep -o 'http://10.0.2.2:[0-9]*' <<<"$2" | head -1); U=${U/10.0.2.2/127.0.0.1}
    curl -fsS -o "$T/g.sh" "$U/$N" && echo "[selfhost] cargo rc=0; cargo build 7 s" > "$T/log" &&
    curl -fsS -T "$T/log" "$U/build-x86_64.log" && curl -fsS -T "$T/log" "$U/$L" && curl -fsS -T "$T/g.sh" "$U/kernel-x86_64-guest" ;;
esac
E
chmod +x "$T/farmvm"; mkdir -p "$T/stage/x86_64"
echo guest-script > "$T/stage/x86_64/guest-build-kernel.sh"; echo abc123 > "$T/stage/x86_64/leandros-src.rev"
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
export T FARMVM_SH="$T/farmvm" LEANDROS_SELFHOST_DIR="$T/stage" OUT="$T/out" SELFHOST_PORT=$PORT
B="$HERE/farmvm-build.sh"

"$B" kernel 8 a > /dev/null 2>&1; [ $? = 1 ] && [ ! -e "$T/calls" ]; ok $? "nothing staged: refused before the guest is touched"
: > "$T/stage/x86_64/SHA256SUMS"
"$B" kernel 8 '../x' > /dev/null 2>&1; [ $? = 1 ] && [ ! -e "$T/calls" ]; ok $? "a tag is not a path"
touch "$T/nofarm"; "$B" setup > /dev/null 2>&1; [ $? = 1 ] && ! grep -q alpine-sysroot "$T/calls"; ok $? "/farm not mounted: setup writes nothing"
rm "$T/nofarm"
"$B" setup git > /dev/null 2>&1; [ $? = 0 ] && grep -q 'alpine-sysroot /farm/sk .* git ' "$T/calls"; ok $? "setup makes the chroot on the data disk"
"$B" kernel 8 a > /dev/null 2>&1; [ $? = 0 ] && grep -q 'tag=a jobs=8 rc=0 source=abc123' "$T/out/a/summary.txt" && grep -q 'cargo build 7 s' "$T/out/a/summary.txt"; ok $? "kernel: summary with the time"
grep -q '^rm -rf /farm/sk/build/target; chroot /farm/sk ' "$T/calls"; ok $? "kernel: clean build"
cmp -s "$T/out/a/kernel-x86_64-guest" "$T/stage/x86_64/guest-build-kernel.sh"; ok $? "kernel: result came back"
grep -q 'on 127.0.0.1:' "$T/out/a/serve.log" && ! curl -s -m 2 -o /dev/null "http://127.0.0.1:$PORT/leandros-src.rev"; ok $? "server on the loopback only, and gone afterwards"
"$B" kernel 8 a > /dev/null 2>&1; [ $? = 1 ]; ok $? "a used tag is refused"
touch "$T/broken"; "$B" kernel 8 b > /dev/null 2>&1; [ $? = 1 ] && grep -q 'rc=1' "$T/out/b/summary.txt"; ok $? "a failed build is a failure"
rm "$T/broken"
"$B" full 8 f1 > /dev/null 2>&1; [ $? = 1 ]; ok $? "full without the sibling checkouts is refused"
echo guest-all-script > "$T/stage/x86_64/guest-build-all.sh"; : > "$T/stage/x86_64/sibling-brush.tar.gz"
"$B" full 8 f2 > /dev/null 2>&1; [ $? = 0 ] && cmp -s "$T/out/f2/kernel-x86_64-guest" "$T/stage/x86_64/guest-build-all.sh" && grep -q 'alpine-sysroot /farm/sk bash .* cmake ' "$T/calls"; ok $? "full: packages added, the other guest script runs"
[ "$fails" = 0 ] && echo "farmvm-build-test: all ok"; exit $((fails > 0))
