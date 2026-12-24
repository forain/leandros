#!/usr/bin/env bash
# ship-outs.sh LIST FILE...: FILE... are what a build step of this commit puts into the ship tree. What the step of an earlier
# commit put there (LIST, written by the last call) and this one does not is removed: the image takes the whole ship tree, so
# a program that a commit no longer has, or does not have yet, came into its image when the tree had built another commit.
set -eu
list="$1"; shift
dir="$(dirname "$list")"; mkdir -p "$dir"
new="$list.new$$"; printf '%s\n' "$@" > "$new"
if [ -f "$list" ]; then
    grep -vxF -f "$new" "$list" | while IFS= read -r f; do
        # Only files inside the ship tree; a directory is shared by several ports.
        case "$f" in *..*) continue ;; "$dir"/*) ;; *) continue ;; esac
        [ -f "$f" ] || continue
        rm -f "$f"; echo "ship tree: removed $f (this commit does not build it)"
    done
fi
mv "$new" "$list"
