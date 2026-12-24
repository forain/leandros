#!/bin/bash
# m5-ship-dir-test.sh: tests of m5-ship-dir.sh and m5-ship-clean.py in a scratch home directory. Needs git and python3.
set -eu
S="$(cd "$(dirname "$0")" && pwd)/m5-ship-dir.sh"
T="$(mktemp -d)"; T="$(cd "$T" && pwd -P)"; trap 'rm -rf "$T"' EXIT
export HOME="$T/home"; unset LEANDROS_M5_SHIP LEANDROS_ARTIFACTS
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
is "a worktree has its own" "$("$S" "$T/a/tree")" "$T/a/tree/.m5-ship"
is "a worktree of the same name has another" "$("$S" "$T/b/tree")" "$T/b/tree/.m5-ship"
cp -a "$T/a/tree" "$T/a/tree-kmodvar-x86_64-1"
is "a copy of a worktree has its own" "$("$S" "$T/a/tree-kmodvar-x86_64-1")" "$T/a/tree-kmodvar-x86_64-1/.m5-ship"
a="$("$S" "$T/a/leandros")"; b="$("$S" "$T/b/leandros")"
is "a clone does not use the shared tree" "$([ "$a" != "$SH" ] && echo own)" own
is "two clones of the same name do not share" "$([ "$a" != "$b" ] && echo differ)" differ
is "asking creates nothing" "$([ -e "$a" ] && echo there || echo none)" none
"$S" --create "$T/a/leandros" >/dev/null
is "--create copies the shared content" "$(cat "$a/x86_64/usr/share/fonts/f")" f
echo mine > "$a/x86_64/usr/share/fonts/f"; "$S" --create "$T/a/leandros" >/dev/null
is "an existing tree is kept" "$(cat "$a/x86_64/usr/share/fonts/f")" mine
rm -rf "$a"; for i in 1 2 3 4; do "$S" --create "$T/a/leandros" >/dev/null & done; wait
is "four builds at once get one copy" "$(ls "$a")" x86_64
is "nothing is left beside the shared tree" "$(ls "$HOME/code/leandros-artifacts")" m5-session-ship
is "nothing unfinished stays" "$(find "$T" -name '*.new*' | wc -l | tr -d ' ')" 0
# The clean-up: 99999999 is no process number.
C="$(dirname "$S")/m5-ship-clean.py"; D=99999999
for n in tree-kmodvar-x86_64-$D tree-fsabivar-aarch64-$D-123 there-ovlmodvar-x86_64-$D used-kmodvar-x86_64-$D pid-kmodvar-x86_64-$$ leandros-slot9 rw-0a1b2c-x86_64; do
  cp -a "$SH" "$SH-$n"
done
for p in $D $$; do cp -a "$SH" "$HOME/code/leandros-artifacts/.removing-$p-m5-session-ship-x-kmodvar-x86_64-$D"; done
mkdir -p "$T/jobs/1/there-ovlmodvar-x86_64-$D"; before="$(ls "$HOME/code/leandros-artifacts")"
left() { ls "$HOME/code/leandros-artifacts" | sed -n 's/^m5-session-ship-//p' | cut -d- -f1,2 | tr '\n' ' '; }
"$C" --trees "$T/jobs" --hours 0 >/dev/null; is "the clean-up only lists" "$(ls "$HOME/code/leandros-artifacts")" "$before"
"$C" --trees "$T/jobs" --remove >/dev/null; is "a copy changed lately stays" "$(ls "$HOME/code/leandros-artifacts")" "$before"
(cd "$SH-used-kmodvar-x86_64-$D" && exec sleep 600) & bg=$!
# in the directory once it is sleep
for _ in $(seq 600); do case "$(ps -o comm= -p $bg)" in *sleep) break;; esac; sleep 0.1; done
"$C" --trees "$T/jobs" --hours 0 --remove >/dev/null; kill $bg
is "a half removed copy goes, one that is being removed stays" "$(ls -A "$HOME/code/leandros-artifacts" | grep -c removing)" 1
is "only unused variants without a tree go" "$(left)" "leandros-slot9 pid-kmodvar rw-0a1b2c there-ovlmodvar used-kmodvar "
is "LEANDROS_M5_SHIP wins" "$(LEANDROS_M5_SHIP=/x "$S" "$T/a/tree")" /x
rm -rf "$HOME/code/leandros" "$SH"
is "without main checkout and shared tree an empty one is made" "$(ls -A "$("$S" --create "$T/b/leandros")" | wc -l | tr -d ' ')" 0
O="$(dirname "$S")/ship-outs.sh"; A="$T/ship/x86_64"; mkdir -p "$A/usr/bin" "$A/usr/share"; touch "$A/usr/bin/"{one,two,other} "$T/outside"
"$O" "$A/.outs" "$A/usr/bin/one" "$A/usr/bin/two" "$A/usr/share" "$A/../../outside"
is "the first call removes nothing" "$(ls "$A/usr/bin" | xargs)" "one other two"
"$O" "$A/.outs" "$A/usr/bin/one" >/dev/null
is "what this commit does not build goes, the rest stays" "$(ls "$A/usr/bin" | xargs) $(ls -d "$A/usr/share" "$T/outside" | wc -l | tr -d ' ')" "one other 2"
[ "$fail" = 0 ] && echo "m5-ship-dir OK"; exit "$fail"
