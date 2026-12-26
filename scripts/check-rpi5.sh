#!/usr/bin/env bash
# Fast compile-only check of the kernel's Raspberry Pi 5 variant (aarch64).
# Runs `cargo check` (seconds, no image, no userland) with the SAME cargo
# feature set build-all.sh --rpi5 uses: `rpi5` plus whatever the Kconfig
# (configs/rpi5_defconfig, overridden by $ROOT/.config) turns on. Matching the
# Kconfig features matters: code such as kernel/src/kmod is gated on them, so a
# bare `--features rpi5` check misses breakage like a drifted blkdev_sdhci.rs.
# Exits non-zero on any error (including a failed feature derivation).
# CHECK_FEATURE=raspi4b selects the Pi 4 variant; CHECK_TAIL sets lines shown.
set -euo pipefail
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"
source scripts/lib/deny-warnings.sh   # a compiler warning fails the check
board="${CHECK_FEATURE:-rpi5}"
# CHECK_PROFILE=usbroot: Pi 5 with no SD driver (configs/rpi5_usbroot_defconfig).
profile="$board"
if [[ "${CHECK_PROFILE:-}" == "usbroot" ]]; then board=rpi5; profile=rpi5_usbroot; fi
arch=aarch64
kdir="$ROOT_DIR/target/kconfig-check-$profile"
mkdir -p "$kdir"
if [[ -f "$ROOT_DIR/.config" ]]; then
    cat "$ROOT_DIR/configs/${profile}_defconfig" "$ROOT_DIR/.config" > "$kdir/.config.in"
    python3 "$ROOT_DIR/scripts/kconfig/to-cargo.py" olddefconfig --arch "$arch" --config "$kdir/.config.in" --out "$kdir/.config" >&2
else
    python3 "$ROOT_DIR/scripts/kconfig/to-cargo.py" defconfig --arch "$arch" --defconfig "$ROOT_DIR/configs/${profile}_defconfig" --out "$kdir/.config" >&2
fi
kc="$(python3 "$ROOT_DIR/scripts/kconfig/to-cargo.py" features --arch "$arch" --config "$kdir/.config" --kmod-list "$kdir/kmod-list")"
feats="$board"
IFS=',' read -r -a kcf <<< "$kc"
for f in "${kcf[@]}"; do [[ -n "$f" && ",$feats," != *",$f,"* ]] && feats="$feats,$f"; done
echo "check-rpi5: features=$feats"
spec="$ROOT_DIR/targets/aarch64-unknown-kernel.json"
rc=0
RUSTFLAGS="-C link-arg=-T$ROOT_DIR/linkers/aarch64.ld" \
cargo check -p kernel --features "$feats" --target "$spec" \
    --target-dir "target/check-aarch64-$profile" --release \
    -Z build-std=core,alloc -Zbuild-std-features=compiler-builtins-mem -Zjson-target-spec \
    >"$kdir/check.log" 2>&1 || rc=$?
# the errors first, denied warnings among them: the tail may hold only the last one
[[ "$rc" == 0 ]] || { grep -E '^error' -A8 "$kdir/check.log" | head -n 60 || true; }
tail -n "${CHECK_TAIL:-20}" "$kdir/check.log"
# Host unit tests of the Pi logic (PM_RSTS boot partition, RESTART2 "[N] [tryboot]",
# SD MBR F2FS-root pick): the module is self-contained, so plain rustc --test.
if rustc --edition 2021 -D warnings --test "$ROOT_DIR/drivers/src/rpi_misc_logic.rs" -o "$kdir/rpi_misc_logic-test" >"$kdir/hosttest.log" 2>&1 \
   && "$kdir/rpi_misc_logic-test" -q >>"$kdir/hosttest.log" 2>&1; then
    echo "check-rpi5: rpi_misc_logic host tests ok"
else
    tail -n 20 "$kdir/hosttest.log"; echo "check-rpi5: rpi_misc_logic host tests FAILED"; rc=1
fi
# The same and the property mailbox against a simulated firmware.
if rustc --edition 2021 -O --test "$ROOT_DIR/drivers/rpi-misc-tests/src/lib.rs" -o "$kdir/rpi-misc-tests" >"$kdir/hosttest.log" 2>&1 \
   && "$kdir/rpi-misc-tests" -q >>"$kdir/hosttest.log" 2>&1; then
    echo "check-rpi5: rpi-misc-tests ok ($(grep -o '[0-9]* passed' "$kdir/hosttest.log"))"
else
    tail -n 20 "$kdir/hosttest.log"; echo "check-rpi5: rpi-misc-tests FAILED"; rc=1
fi
# No code outside the gated seam may write the Command register (every command
# must pass sdgrant::issue, via send_command or gated_cmd).
bad="$(grep -n 'REG_COMMAND' "$ROOT_DIR/drivers/src/sdhci.rs" | grep -E '\.w(16|32)\(REG_COMMAND' || true)"
if [[ -n "$bad" ]]; then echo "$bad"; echo "check-rpi5: ungated REG_COMMAND write in sdhci.rs FAILED"; rc=1; else echo "check-rpi5: REG_COMMAND only written via the grant gate ok"; fi

# The hdmi-audio module compiles the built-in driver source against the kmod-kapi shim: a
# private-module re-export or a kapi drift there is invisible to `cargo check -p kernel`.
if RUSTFLAGS= cargo build -p kmod-hdmi-audio --target "$spec" --target-dir "$ROOT_DIR/target/kmod-build" --release \
    -Z build-std=core,alloc -Zbuild-std-features=compiler-builtins-mem -Zjson-target-spec >"$kdir/kmod-hdmi-audio.log" 2>&1; then
    echo "check-rpi5: kmod-hdmi-audio builds"
else
    grep -E '^error' -A8 "$kdir/kmod-hdmi-audio.log" | head -n 60; echo "check-rpi5: kmod-hdmi-audio build FAILED"; rc=1
fi
exit "$rc"
