#!/usr/bin/env bash
# trim-cache.sh: before the cargo cache is saved, drop what a later run makes again in seconds or never reads:
# images, logs, incremental data and the final copies. The compiled dependencies stay.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
du -sh target userland/target 2>/dev/null || true
rm -rf target/final-* target/kmod target/kmod-check target/steps target/kconfig-* target/ci-boot-*.log
find target userland/target -type d -name incremental -prune -exec rm -rf {} + 2>/dev/null || true
du -sh target userland/target 2>/dev/null || true
