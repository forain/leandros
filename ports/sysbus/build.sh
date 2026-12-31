#!/usr/bin/env bash
# Build and stage leandros-sysbus (org.freedesktop.login1 / locale1 / UPower
# for the COSMIC session) -- static musl, both arches, same recipe as
# ports/busd/build.sh (rust-lld, -C relocation-model=static => ET_EXEC; the
# LeandrOS loader maps a static-PIE at vaddr 0 onto the null page).
#
# Output: ~/code/leandros-artifacts/m5-session-ship/<arch>/usr/libexec/leandros-sysbus
# The .service files that make busd activate it live in
# ports/dbus/session-pkg/services/ and are staged by ports/busd/build.sh.
#
# Usage: build.sh [aarch64|x86_64|both]   (default: both)
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/../../scripts/darwin-sdk.sh"

HERE="$(cd "$(dirname "$0")" && pwd)"
# Images are staged in a tree of their own: scripts/m5-ship-dir.sh. Only a run by hand writes into the shared one.
SHIP="${LEANDROS_M5_SHIP:-$HOME/code/leandros-artifacts/m5-session-ship}"

case "${1:-both}" in
  aarch64)  ARCHES=(aarch64) ;;
  x86_64)   ARCHES=(x86_64) ;;
  both|"")  ARCHES=(aarch64 x86_64) ;;
  *) echo "usage: $0 [aarch64|x86_64|both]" >&2; exit 2 ;;
esac

# The pinned nightly, not "+nightly": that is whatever the machine installed last, so two machines shipped
# binaries of two compilers (1.97 and 1.99) for the same commit.
PIN=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$(dirname "${BASH_SOURCE[0]}")/../../rust-toolchain.toml")
[ -n "$PIN" ] || { echo "no channel in rust-toolchain.toml" >&2; exit 1; }

for arch in "${ARCHES[@]}"; do
  target="${arch}-unknown-linux-musl"
  ( cd "$HERE" && \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    RUSTFLAGS="-C relocation-model=static --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo" \
    cargo "+$PIN" build --release --locked --target "$target" )
  install -d "$SHIP/$arch/usr/libexec" "$SHIP/$arch/usr/lib/polkit-1"
  install -m 0755 "$HERE/target/$target/release/leandros-sysbus" \
    "$SHIP/$arch/usr/libexec/leandros-sysbus"
  # The PackageKit facade's root part (started by sudo), and the program cosmic-osd's password dialog starts.
  install -m 0755 "$HERE/target/$target/release/leandros-pk-helper" \
    "$SHIP/$arch/usr/libexec/leandros-pk-helper"
  install -m 0755 "$HERE/target/$target/release/polkit-agent-helper-1" \
    "$SHIP/$arch/usr/lib/polkit-1/polkit-agent-helper-1"
  # Opens the devices for the compositor of a login; greetd and login start it.
  install -m 0755 "$HERE/target/$target/release/leandros-seat" \
    "$SHIP/$arch/usr/libexec/leandros-seat"
  install -d "$SHIP/$arch/usr/bin"
  # /usr/bin/pkcon: the PackageKit client, as a tiny sh wrapper.
  printf '#!/bin/sh\nexec /usr/libexec/leandros-sysbus pkcon "$@"\n' > "$SHIP/$arch/usr/bin/pkcon"
  chmod 0755 "$SHIP/$arch/usr/bin/pkcon"
  # /usr/bin/loginctl: what the desktop's lock actions run (login1 client, lock and unlock only).
  printf '#!/bin/sh\nexec /usr/libexec/leandros-sysbus loginctl "$@"\n' > "$SHIP/$arch/usr/bin/loginctl"
  chmod 0755 "$SHIP/$arch/usr/bin/loginctl"
  install -m 0755 "$HERE/target/$target/release/busctl" "$SHIP/$arch/usr/bin/busctl"
  echo "staged $arch: usr/libexec/leandros-sysbus usr/libexec/leandros-pk-helper usr/lib/polkit-1/polkit-agent-helper-1 usr/libexec/leandros-seat usr/bin/busctl usr/bin/pkcon usr/bin/loginctl"
done
