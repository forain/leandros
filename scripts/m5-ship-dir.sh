#!/bin/bash
# m5-ship-dir.sh [--create] [tree]: the directory in which the builds of this source tree stage busd, leandros-sysbus and
# the rest of m5-session-ship. LEANDROS_M5_SHIP wins; the main checkout ($HOME/code/leandros) uses the shared
# m5-session-ship itself; every other tree has one of its own, so two builds on one machine never write into the same one.
#   a git worktree         m5-session-ship-<its name in git> (unique in its repository; normally the directory's name)
#   any other checkout     m5-session-ship-<directory's name>-<checksum of its path>
# --create copies it from the shared one on first use (that holds fonts and libraries no build makes). Remove it with the tree.
set -eu
create=0; [ "${1:-}" != --create ] || { create=1; shift; }
tree="$(cd "${1:-$(dirname "$0")/..}" && pwd -P)"
shared="$HOME/code/leandros-artifacts/m5-session-ship"
if [ -n "${LEANDROS_M5_SHIP:-}" ]; then echo "$LEANDROS_M5_SHIP"; exit 0; fi
main="$(cd "$HOME/code/leandros" 2>/dev/null && pwd -P)" || main=""
if [ "$tree" = "$main" ]; then echo "$shared"; exit 0; fi

common="$(git -C "$tree" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || common=""
gitdir="$(git -C "$tree" rev-parse --path-format=absolute --git-dir 2>/dev/null)" || gitdir=""
if [ "$gitdir" != "$common" ]; then
    own="$shared-$(basename "$gitdir")"
else
    own="$shared-$(basename "$tree")-$(printf %s "$tree" | cksum | cut -d' ' -f1)"
fi

if [ "$create" = 1 ] && [ ! -d "$own" ]; then
    # Complete before it has its name: an interrupted copy is not taken for the tree.
    new="$own.new$$"; rm -rf "$new"
    if [ -d "$shared" ]; then
        cp -cpR "$shared" "$new" 2>/dev/null || { rm -rf "$new"; cp -a "$shared" "$new"; }
    else
        mkdir -p "$new"
    fi
    mv "$new" "$own"
fi
echo "$own"
