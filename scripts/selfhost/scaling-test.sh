#!/bin/bash
# scaling-test.sh - scaling.sh with a stand-in for farmvm.sh. No guest, no build; 127.0.0.1 only.
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
fails=0
ok() { if [ "$1" = 0 ]; then echo "ok   $2"; else echo "FAIL $2"; fails=$((fails + 1)); fi; }
cat > "$T/farmvm" <<'E'
#!/bin/bash
echo "$*" >> "$T/calls"
[ "$1" = run ] || { [ "$1" != start ] || echo "$3" > "$T/cpus"; exit 0; }
case "$2" in
*g.sh*) U=$(grep -o 'http://10.0.2.2:[0-9]*' <<<"$2" | head -1); U=${U/10.0.2.2/127.0.0.1}
    echo "[selfhost] cargo rc=0; fetch+verify 1 s, unpack 1 s, cargo build $((640 / $(cat "$T/cpus"))) s" > "$T/log"
    curl -fsS -T "$T/log" "$U/build-x86_64.log" && curl -fsS -T "$T/log" "$U/kernel-x86_64-guest" ;;
esac
E
chmod +x "$T/farmvm"; mkdir -p "$T/stage/x86_64"; : > "$T/stage/x86_64/SHA256SUMS"; echo abc123 > "$T/stage/x86_64/leandros-src.rev"
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
export T FARMVM_SH="$T/farmvm" LEANDROS_SELFHOST_DIR="$T/stage" SELFHOST_PORT=$PORT
S="$HERE/scaling.sh"
"$S" --cpus "3" --out "$T/a" >/dev/null 2>&1; [ $? = 1 ] && [ ! -e "$T/calls" ]; ok $? "an odd CPU count is refused before the guest is touched"
"$S" --dry-run --cpus "2" > "$T/dry" 2>&1; [ $? = 0 ] && grep -q 'start --smp 2' "$T/dry" && [ ! -e "$T/calls" ]; ok $? "dry run starts nothing"
"$S" --cpus "2 8" --runs 2 --no-host --out "$T/o" >"$T/run.log" 2>&1; ok $? "two CPU counts run"
grep -q '^start --smp 2 --mem 64$' "$T/calls" && grep -q '^start --smp 8 --mem 64$' "$T/calls"; ok $? "the guest is restarted with each count"
grep -q '^2 320 - - 1.00 ' "$T/o/scaling.txt" && grep -q '^8 80 - - 4.00 ' "$T/o/scaling.txt"; ok $? "table: median and speedup"
"$S" --cpus "2" --no-host --out "$T/o" >/dev/null 2>&1; [ $? = 1 ]; ok $? "a used folder is refused"
[ "$fails" = 0 ] || cat "$T/run.log"
[ "$fails" = 0 ] && echo "scaling-test: all ok"; exit $((fails > 0))
