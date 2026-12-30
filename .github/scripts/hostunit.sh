#!/usr/bin/env bash
# hostunit.sh: `cargo test` of every stand-alone host test crate (*-tests, kernel/memtest), the way the farm's suite
# `hostunit` runs them (.claude/skills/run-leandros/hostunittest.py, warnings denied). Given crate directories, the
# suite runs only those and leaves out the tests of the farm's own scripts, which need the farm's machines.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
mapfile -t crates < <(git ls-files '*-tests/Cargo.toml' 'kernel/memtest/Cargo.toml' | xargs -r -n1 dirname | sort)
[[ ${#crates[@]} -gt 0 ]] || { echo "hostunit: no test crate found" >&2; exit 1; }
echo "hostunit: ${#crates[@]} crates"
exec python3 .claude/skills/run-leandros/hostunittest.py "${crates[@]}"
