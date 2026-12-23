#!/bin/bash
# m5-ship-dir-test.sh: tests of m5-ship-dir.sh in a scratch home directory. Needs git, nothing else.
set -eu
S="$(cd "$(dirname "$0")" && pwd)/m5-ship-dir.sh"
T="$(mktemp -d)"; T="$(cd "$T" && pwd -P)"; trap 'rm -rf "$T"' EXIT
export HOME="$T/home"; unset LEANDROS_M5_SHIP
SH="$HOME/code/leandros-artifacts/m5-session-ship"
fail=0
is() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }
g() { git -c user.name=t -c user.email=t@example.invalid -c init.defaultBranch=main "$@"; }
mkdir -p "$HOME/code/leandros" "$SH/x86_64/usr/share/fonts" "$T/a" "$T/b"; echo f > "$SH/x86_64/usr/share/fonts/f"
g init -q "$HOME/code/leandros"; g -C "$HOME/code/leandros" commit -q --allow-empty -m x
g -C "$HOME/code/leandros" worktree add -q --detach "$T/a/tree"
g -C "$HOME/code/leandros" worktree add -q --detach "$T/b/tree"
g clone -q "$HOME/code/leandros" "$T/a/leandros"; g clone -q "$HOME/code/leandros" "$T/b/leandros"
is "the main checkout uses the shared tree" "$("$S" "$HOME/code/leandros")" "$SH"
is "a worktree has its own" "$("$S" "$T/a/tree")" "$SH-tree"
is "a worktree of the same name has another" "$("$S" "$T/b/tree")" "$SH-tree1"
a="$("$S" "$T/a/leandros")"; b="$("$S" "$T/b/leandros")"
is "a clone does not use the shared tree" "$([ "$a" != "$SH" ] && echo own)" own
is "two clones of the same name do not share" "$([ "$a" != "$b" ] && echo differ)" differ
is "asking creates nothing" "$([ -e "$a" ] && echo there || echo none)" none
"$S" --create "$T/a/leandros" >/dev/null
is "--create copies the shared content" "$(cat "$a/x86_64/usr/share/fonts/f")" f
echo mine > "$a/x86_64/usr/share/fonts/f"; "$S" --create "$T/a/leandros" >/dev/null
is "an existing tree is kept" "$(cat "$a/x86_64/usr/share/fonts/f")" mine
is "nothing unfinished stays" "$(find "$HOME/code/leandros-artifacts" -name '*.new*' | wc -l | tr -d ' ')" 0
is "LEANDROS_M5_SHIP wins" "$(LEANDROS_M5_SHIP=/x "$S" "$T/a/tree")" /x
rm -rf "$HOME/code/leandros" "$SH"
is "without main checkout and shared tree an empty one is made" "$(ls -A "$("$S" --create "$T/b/leandros")" | wc -l | tr -d ' ')" 0
[ "$fail" = 0 ] && echo "m5-ship-dir OK"; exit "$fail"
