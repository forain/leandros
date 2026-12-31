#!/usr/bin/env bash
# inputs-test.sh  -- what of scripts/release/inputs.sh can be tested without a network and without a build:
# the pins it reads from other files are there, the patch of crossterm is a patch of the file it names, and
# sysroot-base.py puts the base folder of the dynamic sysroot together from a static sysroot and the shims.
# The whole of it is tested by a build on a machine that has nothing but the checkout (docs: getting-started/prerequisites).
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
bad=0
ok() { if [ "$1" = 0 ]; then echo "PASS inputs: $2"; else echo "FAIL inputs: $2"; bad=1; fi; }

"$HERE/inputs.sh" >/dev/null 2>&1; [ $? = 2 ]; ok $? "no architecture is a usage error"
"$HERE/inputs.sh" riscv64 >/dev/null 2>&1; [ $? = 2 ]; ok $? "an unknown architecture is a usage error"

lv="$(sed -n 's/^DEFAULT_LIMINE_VERSION="\(.*\)"$/\1/p' "$ROOT/scripts/build-all.sh")"
[ -n "$lv" ] && grep -Eq "^$(printf '%s' "$lv" | sed 's/\./\\./g')\|[0-9a-f]{40}$" "$HERE/inputs.sh"; ok $? "the Limine version of build-all.sh ($lv) has its commit"
[ -n "$(sed -n 's/^PIN=\([0-9a-f]\{40\}\)$/\1/p' "$ROOT/ports/brush/sync.sh")" ]; ok $? "ports/brush/sync.sh has the commit of brush"
n=0; while IFS='|' read -r name repo pin _; do
    [ -n "$name" ] || continue
    case "$repo" in https://github.com/*) ;; *) n=-99 ;; esac
    printf '%s' "$pin" | grep -Eq '^[0-9a-f]{40}$' && n=$((n + 1)) || n=-99
done < <(sed -n '/^SIBLINGS="$/,/^"$/p' "$HERE/inputs.sh" | grep '|')
[ "$n" -ge 3 ]; ok $? "every sibling repository is public and has a full commit id"
grep -q '^+++ b/src/cursor/sys/unix.rs$' "$ROOT"/ports/brush/crossterm/*.patch \
    && ! grep -Eqi '^(From|Author|Signed-off-by):' "$ROOT"/ports/brush/crossterm/*.patch; ok $? "the crossterm patch is a plain diff of one file, without an author line"
grep -q 'crossterm = { path = "../crossterm" }' "$ROOT"/ports/brush/patches/0001-*.patch; ok $? "brush takes crossterm from ../crossterm, where inputs.sh puts it"
! grep -n 'leandros-artifacts\|\$HOME\|~/' "$HERE/sysroot-base.py" "$HERE/deps-ubuntu.sh" | grep -v 'CARGO_HOME\|\$HOME/.cargo' | grep -q .; ok $? "the release scripts name no home path but the artifacts folder of inputs.sh"

# sysroot-base.py: a static sysroot and a shim sysroot with one file for every line of the list
list="$ROOT/scripts/toolchain/dyn/base-files.list"
mk() { # <top> <pattern>: a file (or a folder with a file) that answers the pattern
    local p="$1/${2//\*/x}"
    case "$2" in */) mkdir -p "$p" && echo h > "$p/h.h" ;; *) mkdir -p "$(dirname "$p")" && echo "$2" > "$p" ;; esac
}
while read -r pat; do
    case "$pat" in ''|'#'*) continue ;; usr/lib/libgcc_s.a) continue ;;
        *libseat*|*libudev*) mk "$T/shims" "$pat" ;;
        *) mk "$T/musl" "$pat" ;;
    esac
done < "$list"
echo unwinder > "$T/musl/usr/lib/libunwind.a"
echo other > "$T/musl/usr/lib/libc++.a"
rm "$T/musl/usr/lib/libc.so"; ln -s ../../lib/ld-musl-x.so.1 "$T/musl/usr/lib/libc.so"
python3 -I "$HERE/sysroot-base.py" "$T/musl" "$T/shims" "$T/base" 2>"$T/err"; ok $? "the base folder is made ($(cat "$T/err"))"
[ "$(cat "$T/base/usr/lib/libgcc_s.a" 2>/dev/null)" = unwinder ]; ok $? "libgcc_s.a is the unwinder of the static sysroot"
[ -L "$T/base/usr/lib/libc.so" ] && [ -e "$T/base/usr/lib/libc.so" ]; ok $? "libc.so stays a link, and its target is there"
[ -f "$T/base/usr/include/sys/h.h" ] && [ -f "$T/base/usr/include/libudev.h" ] && [ -f "$T/base/usr/lib/libseatx.sox" -o -f "$T/base/usr/lib/libseat.sox" ]; ok $? "headers and shims are there"
[ ! -e "$T/base/usr/lib/libc++.a" ] && [ ! -e "$T/base/usr/lib/libunwind.a" ]; ok $? "a file the list does not name stays out"
rm "$T/musl/usr/lib/crt1.o"
python3 -I "$HERE/sysroot-base.py" "$T/musl" "$T/shims" "$T/base2" 2>"$T/err"; [ $? != 0 ] && grep -q 'usr/lib/crt1.o' "$T/err"; ok $? "a line without a file stops it and is named"
echo crt > "$T/musl/usr/lib/crt1.o"; rm "$T/musl/lib/ld-musl-x.so.1"
python3 -I "$HERE/sysroot-base.py" "$T/musl" "$T/shims" "$T/base3" 2>"$T/err"; [ $? != 0 ]; ok $? "a missing loader stops it"
exit $bad
