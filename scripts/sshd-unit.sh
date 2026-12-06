#!/usr/bin/env bash
# Host-side unit tests for sshd's userauth.rs (userland/sshd/unit). Runs on the
# build machine (Mac or Linux), no QEMU. Fails on a test failure; skips with a
# message only when the pinned toolchain is not installed.
set -euo pipefail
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
TREE_ID="$(printf %s "$ROOT_DIR" | cksum | cut -d' ' -f1)"
export CARGO_TARGET_DIR="${SSHD_UNIT_TARGET_DIR:-${TMPDIR:-/tmp}/leandros-sshd-unit-target-$(id -u)-$TREE_ID}"
echo "sshd-unit: cargo $PLUS test --release --target $HOST"
LOG="$(mktemp)"
trap 'rm -f "$LOG"' EXIT
if cargo $PLUS test --release --target "$HOST" --manifest-path "$ROOT_DIR/userland/sshd/unit/Cargo.toml" >"$LOG" 2>&1; then
    grep -E "^test result" "$LOG" | head -1
else
    grep -E "FAILED|^error|panicked" "$LOG" | head -20
    echo "sshd-unit: FAILED"
    exit 1
fi
