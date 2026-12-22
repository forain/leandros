#!/usr/bin/env bash
# Host-side unit tests for sshd's userauth.rs (userland/sshd/unit). Runs on the
# build machine (Mac or Linux), no QEMU. Fails on a test failure; skips with a
# message only when the pinned toolchain is not installed.
set -euo pipefail
export CARGO_UNSTABLE_CHECKSUM_FRESHNESS=true   # sources by content, not by time (see scripts/build-all.sh)
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TC="$(sed -n 's/^channel = "\(.*\)"/\1/p' "$ROOT_DIR/rust-toolchain.toml" | head -1)"
PLUS="+$TC"; command -v rustup >/dev/null 2>&1 || PLUS=""   # no rustup: the toolchain on PATH is the pin
if ! rustc $PLUS -vV >/dev/null 2>&1; then
    echo "sshd-unit: SKIPPED, pinned toolchain $TC is not installed"
    exit 0
fi
HOST="$(rustc $PLUS -vV | sed -n 's/^host: //p')"
# A musl host (the self-host guest) is its own native toolchain: the repo's static clang wrapper cannot
# link proc-macro dylibs, so link this host-side test with the system cc (scoped to this script).
case "$HOST" in
    *-unknown-linux-musl) if command -v gcc >/dev/null 2>&1; then
        _v=CARGO_TARGET_$(printf %s "$HOST" | tr 'a-z-' 'A-Z_')_LINKER; export "$_v=gcc"; fi ;;
esac
# Per-checkout target dir: a dir shared by several worktrees/lanes is rebuilt under
# each other (path deps embed the checkout path) and broke the test with E0463.
# It lives under the tree (target/ is git-ignored, on disk) so it is reused by
# every run in this tree and removed with the worktree. It used to live in the
# RAM-backed /tmp, one ~250 MB dir per tree, and filled it.
export CARGO_TARGET_DIR="${SSHD_UNIT_TARGET_DIR:-$ROOT_DIR/target/sshd-unit}"
# Reap the legacy /tmp dirs of earlier versions. By age only (a running script
# keeps touching its dir via cargo), so a dir in use is never removed.
find "${TMPDIR:-/tmp}" -maxdepth 1 -type d -name "leandros-sshd-unit-target-$(id -u)-*" \
    -mmin +360 -exec rm -rf {} + 2>/dev/null || true
echo "sshd-unit: cargo $PLUS test --release --target $HOST"
LOG="$(mktemp)"
trap 'rm -f "$LOG"' EXIT
if cargo $PLUS test --release --target "$HOST" --manifest-path "$ROOT_DIR/userland/sshd/unit/Cargo.toml" >"$LOG" 2>&1; then
    grep -E "^test result" "$LOG" | head -1
else
    grep -E "FAILED|^error|^ *--> |panicked" "$LOG" | head -20
    echo "sshd-unit: FAILED"
    exit 1
fi
