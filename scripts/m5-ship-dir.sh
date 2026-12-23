#!/bin/bash
# m5-ship-dir.sh [--create] [tree]: the directory in which the builds of this source tree stage busd, leandros-sysbus and
# the rest of m5-session-ship. LEANDROS_M5_SHIP wins; the main checkout ($HOME/code/leandros) uses the shared
# m5-session-ship itself; every other tree has <tree>/.m5-ship, so two builds on one machine never write into the same one
# and the copy goes away with its tree (scripts/m5-ship-clean.py: the copies that older versions left beside the shared one).
# --create copies it from the shared one on first use (that holds fonts and libraries no build makes).
set -eu
create=0; [ "${1:-}" != --create ] || { create=1; shift; }
tree="$(cd "${1:-$(dirname "$0")/..}" && pwd -P)"
shared="$HOME/code/leandros-artifacts/m5-session-ship"
if [ -n "${LEANDROS_M5_SHIP:-}" ]; then echo "$LEANDROS_M5_SHIP"; exit 0; fi
main="$(cd "$HOME/code/leandros" 2>/dev/null && pwd -P)" || main=""
if [ "$tree" = "$main" ]; then echo "$shared"; exit 0; fi
own="$tree/.m5-ship"

if [ "$create" = 1 ] && [ ! -d "$own" ]; then
    # Complete before it has its name: an interrupted copy is not taken for the tree.
    new="$own.new$$"; rm -rf "$new"
    if [ -d "$shared" ]; then
        cp -cpR "$shared" "$new" 2>/dev/null || { rm -rf "$new"; cp -a "$shared" "$new"; }
    else
        mkdir -p "$new"
    fi
    # rename(2), not mv: mv puts it INTO a directory that another build of this tree has made meanwhile.
    python3 -I -c 'import os, sys; os.rename(sys.argv[1], sys.argv[2])' "$new" "$own" 2>/dev/null || rm -rf "$new"
    [ -d "$own" ] || { echo "m5-ship-dir: cannot make $own" >&2; exit 1; }
fi
echo "$own"
