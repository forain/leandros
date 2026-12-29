#!/bin/bash
# Every Cargo.lock in the tree fits its manifests: a build with a stale one changes the file (and may take newer crates), and
# `cargo --locked` refuses it. Downloads nothing, changes nothing.
# Usage: check-cargo-locks.sh [folder with a Cargo.lock]...     to repair: `cargo update --workspace --offline` in that folder
set -u
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [ $# -gt 0 ]; then DIRS=$(printf '%s\n' "$@")
elif [ -e .git ]; then DIRS=$(git ls-files 'Cargo.lock' '*/Cargo.lock' | xargs -n1 dirname)
else DIRS=$(find . \( -name target -o -name .work \) -prune -o -name Cargo.lock -printf '%h\n'); fi  # .work: downloaded sources
bad=0; skipped=0; n=0
while read -r d; do
  # A vendored crate brings the lock file of its authors; the workspace it is built in has its own.
  case "$d" in */vendor/*) continue;; esac
  n=$((n + 1))
  # `update --workspace` resolves as a build does and keeps every version that is locked; unlike `metadata` it needs no sources.
  o=$(cd "$d" && cargo update --workspace --locked --offline 2>&1) && continue
  case "$o" in
    *"cannot update the lock file"*|*"needs to be updated"*) echo "stale: $d/Cargo.lock (cargo update --workspace --offline)"; bad=1;;
    *) echo "not checked: $d/Cargo.lock: $(grep -m1 '^error' <<< "$o")"; skipped=$((skipped + 1));;
  esac
done <<< "$DIRS"
[ $bad = 0 ] || exit 1
echo "cargo locks: OK ($((n - skipped)) of $n checked)"
