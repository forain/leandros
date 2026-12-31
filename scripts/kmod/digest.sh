#!/usr/bin/env bash
# digest.sh <arch>                    one hash over everything the loadable modules of <arch> are made from; build-all.sh
#                                     mixes it into the kernel's build-id, which names the modules' directory
# digest.sh <arch> --covers <glob>    fail when a dep-info file (libkmod_*.d) names a source that hash does not cover;
#                                     kmod-build.sh asks this after every build, so the list below cannot fall behind
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
arch="$1"; shift
in=()
# linked into nvidia.kmod (modules/nvidia/link-extra)
while IFS= read -r f; do in+=(--in "$f"); done < <("$ROOT/ports/openrm/libnvrm-paths.sh" "$arch")
[[ -z "${LEANDROS_BOOT_FILE:-}" ]] || in+=(--in "$LEANDROS_BOOT_FILE")
# CONFIG_MODULES_ON_ROOT / CONFIG_INITRD_MODULES decide which modules the initrd carries (build-all.sh writes the file for such a build only)
[[ ! -f "$ROOT/target/kconfig-$arch/kmod-split" ]] || in+=(--in "target/kconfig-$arch/kmod-split")
exec python3 "$ROOT/scripts/stepcache.py" digest "$@" --crate modules --in scripts/kmod --in rust-toolchain.toml \
    --in "targets/$arch-unknown-kernel.json" --in "target/kconfig-$arch/kmod-list" "${in[@]}" \
    --env KMOD_EXTRA --env KMOD_TEST --env KMOD_BOARD --env KMOD_AUTOLOAD --env KMOD_OPENRM
