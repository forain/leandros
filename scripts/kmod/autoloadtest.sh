#!/usr/bin/env bash
# autoloadtest.sh [arch] [virtio_rng|e1000e|virtio_net|virtio_snd|virtio_keyboard|hda|iwlwifi|uvc|usb_hid|of|i915]: host-side test of the modules.alias autoload path.
# Builds with CONFIG_MODULES=y CONFIG_VIRTIO_RNG=m (the driver is then ONLY a module, found via
# modules.alias, no modules.load), boots under QEMU and checks that it autoloads, is listed, feeds
# the CSPRNG, and that modules.blacklist=virtio_rng boots without it. Restores .config afterwards
# (the next build-all then rebuilds the =y kernel). Takes a full build-all: run it by hand or in CI.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
arch="${1:-aarch64}"
mod="${2:-virtio_rng}"
cd "$ROOT"
saved=""
if [[ -f .config ]]; then saved="$(mktemp)"; cp .config "$saved"; fi
restore() { if [[ -n "$saved" ]]; then cp "$saved" .config; rm -f "$saved"; else rm -f .config; fi; }
trap restore EXIT
if [[ "$mod" == "e1000e" ]]; then
    # CONFIG_E1000E=m: the NIC is ONLY a module (alias 8086:10d3 of QEMU's 82574L). x86_64 is the
    # useful arch (the aarch64 =m kernel only has to compile); QEMU gets LEANDROS_NIC=e1000e.
    printf 'CONFIG_MODULES=y\nCONFIG_E1000E=m\n' > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    if find "target/kmod/$arch" -name modules.load | grep -q .; then echo "FAIL: modules.load present, alias path not isolated"; exit 1; fi
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch" LEANDROS_NIC=e1000e
    python3 "$RT" "$arch" alt1 "cat /proc/modules" "kmodctl list" "/bin/nettest" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] e1000e loaded id' "e1000e autoloaded"
    check "$L" '\[kmod e1000e\].*found 8086:10d3' "probe line"
    check "$L" '\[kmod e1000e\].*interrupt: MSI vector' "MSI"
    check "$L" '\[NET\] DHCP configured' "DHCP"
    check "$L" '^nettest: .* 0 failed' "nettest passes"
    check "$L" '^e1000e [0-9]* [0-9]* - Live' "listed in /proc/modules"
    check "$L" '^e1000e .* Live ' "listed by kmodctl list"
    python3 "$RT" "$arch" alt2 --cmdline "modules.blacklist=e1000e" "ip link" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt2/serial-full.log
    check "$L" 'alias pci 8086:10d3 e1000e: Blacklisted' "blacklist refuses the alias load"
    if grep -aq 'DHCP configured' "$L"; then echo "FAIL eth up despite blacklist"; fail=1; fi
    [[ $fail -eq 0 ]] && echo "autoloadtest e1000e: PASS" || { echo "autoloadtest e1000e: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "virtio_blk" || "$mod" == "nvme" ]]; then
    # Boot-path block drivers as modules (root disk on virtio-blk / nvme via LEANDROS_ROOT_BUS): loaded from the
    # initrd through modules/BOOT, root mounts; modules.blacklist=<name> must time out without a hang.
    sym=$(echo "$mod" | tr a-z A-Z)
    printf 'CONFIG_MODULES=y\nCONFIG_%s=m\n' "$sym" > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    [[ "$mod" == "nvme" ]] && export LEANDROS_ROOT_BUS=nvme
    python3 "$RT" "$arch" blk1 "cat /proc/modules" "kmodctl list" "cat /proc/mounts" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-blk1/serial-full.log
    check "$L" "^\\[kmod\\] .*$mod loaded" "$mod loaded"
    check "$L" "^$mod [0-9]* [0-9]* - Live" "listed in /proc/modules"
    check "$L" "^$mod .* Live " "listed by kmodctl list"
    [[ "$mod" == "nvme" ]] && check "$L" 'nvme0n1' "nvme0n1 registered"
    # Negative: blacklisted boot-path driver. The root disk never appears; the boot must give up
    # cleanly (blacklist line, no module loaded) instead of hanging the harness.
    export LEANDROS_RUN_ID="autoloadtest-$arch-bl"
    python3 "$RT" "$arch" blk2 --timeout 150 --cmdline "modules.blacklist=$mod" "cat /proc/modules" > /dev/null 2>&1 || true
    L2="/tmp/leandros-autoloadtest-$arch-bl-serial-full.log"
    check "$L2" "^\\[kmod\\] $mod Blacklisted" "$mod blacklisted"
    # The lx root image is a separate virtio disk (nvme only carries the boot disk), so only the
    # virtio_blk case loses its root disk when blacklisted.
    [[ "$mod" == "virtio_blk" ]] && check "$L2" "ERROR: Failed to mount the root filesystem" "root wait gave up cleanly"
    if grep -aq "^\\[kmod\\] .*$mod loaded" "$L2"; then echo "FAIL blacklisted $mod was loaded"; fail=1; else echo "ok   blacklisted $mod not loaded"; fi
    [[ $fail -eq 0 ]] && echo "autoloadtest $mod: PASS" || { echo "autoloadtest $mod: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "virtio_keyboard" ]]; then
    # CONFIG_VIRTIO_KEYBOARD=m: virtio-input (keyboard + tablet, alias 1af4:1052) is ONLY a module; it
    # claims the evdev nodes through kapi_input_register and polls from kapi_tick_register.
    printf 'CONFIG_MODULES=y\nCONFIG_VIRTIO_KEYBOARD=m\n' > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    if find "target/kmod/$arch" -name modules.load | grep -q .; then echo "FAIL: modules.load present, alias path not isolated"; exit 1; fi
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    python3 "$RT" "$arch" alt1 "cat /proc/modules" "kmodctl list" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] virtio_keyboard loaded id' "virtio_keyboard autoloaded"
    check "$L" '\[INPUT\] -> keyboard (event0)' "keyboard claimed event0"
    check "$L" '\[INPUT\] -> tablet (event1)' "tablet claimed event1"
    check "$L" '^virtio_keyboard [0-9]* [0-9]* - Live' "listed in /proc/modules"
    python3 "$RT" "$arch" alt2 --cmdline "modules.blacklist=virtio_keyboard" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt2/serial-full.log
    check "$L" 'alias pci 1af4:1052 virtio_keyboard: Blacklisted' "blacklist refuses the alias load"
    [[ $fail -eq 0 ]] && echo "autoloadtest virtio_keyboard: PASS" || { echo "autoloadtest virtio_keyboard: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "virtio_snd" ]]; then
    # CONFIG_VIRTIO_SND=m: the sound device is ONLY a module (alias 1af4:1059). No built-in backend
    # exists, so the module's attach registers /dev/pipewire lazily; `sndtest all` plays through it.
    printf 'CONFIG_MODULES=y\nCONFIG_VIRTIO_SND=m\n' > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    if find "target/kmod/$arch" -name modules.load | grep -q .; then echo "FAIL: modules.load present, alias path not isolated"; exit 1; fi
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    python3 "$RT" "$arch" alt1 "cat /proc/modules" "kmodctl list" "sndtest all" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] virtio_snd loaded id' "virtio_snd autoloaded"
    check "$L" '\[kmod virtio_snd\].*virtio-sound attached' "backend attached by the module"
    check "$L" '^virtio_snd [0-9]* [0-9]* - Live' "listed in /proc/modules"
    check "$L" '^virtio_snd .* Live ' "listed by kmodctl list"
    check "$L" 'both channels done: [0-9]* B' "sndtest played through the module"
    python3 "$RT" "$arch" alt2 --cmdline "modules.blacklist=virtio_snd" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt2/serial-full.log
    check "$L" 'alias pci 1af4:1059 virtio_snd: Blacklisted' "blacklist refuses the alias load"
    [[ $fail -eq 0 ]] && echo "autoloadtest virtio_snd: PASS" || { echo "autoloadtest virtio_snd: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "iwlwifi" ]]; then
    # CONFIG_IWLWIFI=m, no Intel Wi-Fi in QEMU: KMOD_AUTOLOAD forces the load. The module must build,
    # load, find no device (init -19), free its slot and leave nothing registered or listed. The built-in
    # stack (wifi-stack) stays up: the simulated radio still serves /proc/net/wifi.
    printf 'CONFIG_MODULES=y\nCONFIG_IWLWIFI=m\n' > .config
    KMOD_AUTOLOAD=iwlwifi ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    nocheck() { if grep -aq -- "$2" "$1"; then echo "FAIL $3"; fail=1; else echo "ok   $3"; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    python3 "$RT" "$arch" alt1 "cat /proc/modules" "kmodctl list" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] iwlwifi init failed -19, slot freed' "no device: init -19, slot freed"
    nocheck "$L" '^iwlwifi [0-9]* [0-9]* - Live' "not listed in /proc/modules"
    nocheck "$L" 'iwlwifi init failed -19, [0-9]* pages leaked' "nothing left registered"
    [[ $fail -eq 0 ]] && echo "autoloadtest iwlwifi: PASS" || { echo "autoloadtest iwlwifi: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "i915" ]]; then
    # CONFIG_I915=m, no Intel GPU in QEMU: KMOD_AUTOLOAD forces the load. (1) no device: init -19, slot freed.
    # (2) i915.fake=2 i915.kms=1 (the suites imply the cmdline): the module is Live and the i915fake,
    # i915crtc2 and i915fence suites pass against the MODULE build (exercises every kms/uapi trampoline).
    printf 'CONFIG_MODULES=y\nCONFIG_I915=m\n' > .config
    KMOD_AUTOLOAD=i915 ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    nocheck() { if grep -aq -- "$2" "$1"; then echo "FAIL $3"; fail=1; else echo "ok   $3"; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    python3 "$RT" "$arch" alt1 "cat /proc/modules" "kmodctl list" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] i915 init failed -19, slot freed' "no device: init -19, slot freed"
    nocheck "$L" '^i915 [0-9]* [0-9]* - Live' "not listed in /proc/modules"
    nocheck "$L" 'i915 init failed -19, [0-9]* pages leaked' "nothing left registered"
    for s in i915fake i915crtc2 i915fence; do
        export LEANDROS_RUN_ID="autoloadtest-$arch-$s"
        python3 "$RT" "$arch" "alt-$s" --suite "$s" "cat /proc/modules" > "/tmp/autoloadtest-$s.out" 2>&1 || true
        L="/tmp/ffsession/tests-alt-$s/serial-full.log"
        check "$L" '^i915 [0-9]* [0-9]* - Live' "$s: i915 Live in /proc/modules"
        # aarch64 =y (built-in) already fails exactly these two ddb cases (artifacts/notes/lane-lapdispC1-2026-10-27.md,
        # lane-i915kenv-2026-10-30.md), so the module build must match that baseline there; x86_64 must have none.
        known=""; [[ "$arch" == "aarch64" ]] && known='ddb_plane_whole_pipe_0_860|ddb_cursor_top_32_860_892'
        unexpected=$({ grep -aE ': FAIL$' "$L" || true; } | tr -d '\r' | { if [[ -n "$known" ]]; then grep -avE "$known" || true; else cat; fi; } | wc -l | tr -d ' ')
        if [[ "$unexpected" == "0" ]]; then echo "ok   $s: no unexpected FAIL case lines"; else echo "FAIL $s: $unexpected unexpected FAIL lines"; fail=1; fi
        grep -aEh 'i915test: .*(passed|failed)|PASS|FAIL' "$L" | tail -n 3
    done
    [[ $fail -eq 0 ]] && echo "autoloadtest i915: PASS" || { echo "autoloadtest i915: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "hda" ]]; then
    # CONFIG_HDA=m: the controller is ONLY a module (PCI class alias 040300/ffff00). x86_64 QEMU gets
    # `intel-hda` + `hda-duplex` (LEANDROS_SND=hda-duplex); `sndtest all` plays through the module.
    printf 'CONFIG_MODULES=y\nCONFIG_HDA=m\n' > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    if find "target/kmod/$arch" -name modules.load | grep -q .; then echo "FAIL: modules.load present, alias path not isolated"; exit 1; fi
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch" LEANDROS_SND=hda-duplex
    python3 "$RT" "$arch" alt1 "cat /proc/modules" "kmodctl list" "sndtest all" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] hda loaded id' "hda autoloaded"
    check "$L" '\[kmod hda\].*hda attached' "backend attached by the module"
    check "$L" '^hda [0-9]* [0-9]* - Live' "listed in /proc/modules"
    check "$L" '^hda .* Live ' "listed by kmodctl list"
    check "$L" 'both channels done: [0-9]* B' "sndtest played through the module"
    python3 "$RT" "$arch" alt2 --cmdline "modules.blacklist=hda" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt2/serial-full.log
    check "$L" '\[kmod\] hda Blacklisted' "blacklist refuses the alias load"
    [[ $fail -eq 0 ]] && echo "autoloadtest hda: PASS" || { echo "autoloadtest hda: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "virtio_net" ]]; then
    # CONFIG_VIRTIO_NET=m (WIFI_SIM needs =y so it drops out): the QEMU NIC is ONLY a module
    # (alias 1af4:1041). Both arches boot with the default virtio NIC.
    printf 'CONFIG_MODULES=y\nCONFIG_VIRTIO_NET=m\n' > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    if find "target/kmod/$arch" -name modules.load | grep -q .; then echo "FAIL: modules.load present, alias path not isolated"; exit 1; fi
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    python3 "$RT" "$arch" alt1 "cat /proc/modules" "kmodctl list" "/bin/nettest" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] virtio_net loaded id' "virtio_net autoloaded"
    check "$L" '\[kmod virtio_net\].*registered netif' "netif registered by the module"
    check "$L" '\[NET\] DHCP configured' "DHCP"
    check "$L" '^nettest: .* 0 failed' "nettest passes"
    check "$L" '^virtio_net [0-9]* [0-9]* - Live' "listed in /proc/modules"
    check "$L" '^virtio_net .* Live ' "listed by kmodctl list"
    python3 "$RT" "$arch" alt2 --cmdline "modules.blacklist=virtio_net" "ip link" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt2/serial-full.log
    check "$L" 'alias pci 1af4:10\(41\|00\) virtio_net: Blacklisted' "blacklist refuses the alias load"
    if grep -aq 'DHCP configured' "$L"; then echo "FAIL eth up despite blacklist"; fail=1; fi
    [[ $fail -eq 0 ]] && echo "autoloadtest virtio_net: PASS" || { echo "autoloadtest virtio_net: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "of" ]]; then
    # Platform registry: hello is built as an extra module carrying `of: ["leandros,test"]`;
    # plat.alias_selftest=1 announces that compatible with no built-in driver, so the registry's
    # autoload hook must load hello through the `of` alias row (no modules.load).
    printf 'CONFIG_MODULES=y\n' > .config
    KMOD_EXTRA=hello ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    if find "target/kmod/$arch" -name modules.load | grep -q .; then echo "FAIL: modules.load present, alias path not isolated"; exit 1; fi
    if ! grep -rqa 'of leandros,test hello' "target/kmod/$arch/initrd/lib/modules" 2>/dev/null; then echo "FAIL: no 'of leandros,test hello' alias row"; exit 1; fi
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    python3 "$RT" "$arch" alt1 --cmdline "plat.alias_selftest=1" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[plat\] DT compatibles' "DT walker ran"
    check "$L" '\[kmod\] of leandros,test -> hello' "of alias autoload via the platform registry"
    check "$L" '\[kmod\] hello loaded id' "hello loaded"
    check "$L" '^hello [0-9]* [0-9]* - Live' "listed in /proc/modules"
    python3 "$RT" "$arch" alt2 --cmdline "plat.alias_selftest=1 modules.blacklist=hello" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt2/serial-full.log
    check "$L" 'alias of leandros,test hello: Blacklisted' "blacklist refuses the of load"
    python3 "$RT" "$arch" alt3 --cmdline "kmod=0 plat.alias_selftest=1" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt3/serial-full.log
    if grep -aq '\[kmod\] hello loaded' "$L"; then echo "FAIL kmod=0 still loaded hello"; fail=1; else echo "ok   kmod=0 blocks the of hook"; fi
    [[ $fail -eq 0 ]] && echo "autoloadtest of: PASS" || { echo "autoloadtest of: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "usb_hid" ]]; then
    # CONFIG_USB_HID=m: a boot keyboard enumerates, the `usb 03 01 01` alias loads usb_hid, which opens
    # the interrupt pipe over the kapi and registers a per-device evdev node.
    printf 'CONFIG_MODULES=y\nCONFIG_USB_HID=m\n' > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    if find "target/kmod/$arch" -name modules.load | grep -q .; then echo "FAIL: modules.load present, alias path not isolated"; exit 1; fi
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    export LEANDROS_QEMU_EXTRA="-device qemu-xhci,id=xhs -device usb-kbd,bus=xhs.0,id=kbd1"
    python3 "$RT" "$arch" alt1 "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] usb .* 030101 -> usb_hid' "usb alias autoload at enumerate"
    check "$L" '\[kmod\] usb_hid loaded id' "usb_hid loaded"
    check "$L" '\[USB-HID\].*keyboard' "keyboard bound by the module"
    check "$L" '^usb_hid [0-9]* [0-9]* - Live' "listed in /proc/modules"
    python3 "$RT" "$arch" alt2 --cmdline "modules.blacklist=usb_hid" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt2/serial-full.log
    check "$L" 'usb_hid: Blacklisted' "blacklist refuses the alias load"
    if grep -aq '\[kmod\] usb_hid loaded' "$L"; then echo "FAIL blacklisted module loaded"; fail=1; fi
    [[ $fail -eq 0 ]] && echo "autoloadtest usb_hid: PASS" || { echo "autoloadtest usb_hid: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "usb_storage" ]]; then
    # CONFIG_USB_STORAGE=m: a QEMU usb-storage stick enumerates, the `usb * * 08 06 50` alias (or
    # modules/BOOT) gives it to usb_storage, which opens the bulk pipes over the kapi, registers the
    # disk through kapi_blk_register; a known block reads back through /dev/sda.
    printf 'CONFIG_MODULES=y\nCONFIG_USB_STORAGE=m\n' > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    IMG="${TMPDIR:-/tmp}/autoload-stick-$arch.img"
    python3 - "$IMG" <<'PY'
import sys
b = bytearray(8 * 1024 * 1024)
b[3 * 512:3 * 512 + 16] = b"KMODSTOR-BLOCK3\n"
open(sys.argv[1], "wb").write(b)
PY
    export LEANDROS_QEMU_EXTRA="-drive if=none,id=stk0,file=$IMG,format=raw -device qemu-xhci,id=xhs -device usb-storage,bus=xhs.0,drive=stk0,id=stick0,removable=on"
    python3 "$RT" "$arch" alt1 "cat /proc/modules" "sh -c 'echo SYSDIR=\$(readlink -f /sys/class/block/sda) RMB=\$(cat /sys/class/block/sda/removable) MODEL=\$(cat /sys/class/block/sda/device/model)'" "sh -c 'dd if=/dev/sda bs=512 skip=3 count=1 2>/dev/null | head -c 15; echo'" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] usb_storage loaded id' "usb_storage loaded"
    check "$L" '\[USB-MSC\] interface 0 LUN 0: 16384 x 512-byte sectors' "disk probed by the module"
    check "$L" '^usb_storage [0-9]* [0-9]* - Live' "listed in /proc/modules"
    check "$L" 'KMODSTOR-BLOCK3' "known block 3 reads back through /dev/sda"
    check "$L" '^SYSDIR=/sys/devices/platform/usb[0-9]*/[0-9.-]*/[0-9.-]*:1\.0/block/sda RMB=1 MODEL=QEMU' "the disk is below its USB interface, with the removable bit and the model"
    python3 "$RT" "$arch" alt2 --cmdline "modules.blacklist=usb_storage" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt2/serial-full.log
    if grep -aq '\[kmod\] usb_storage loaded' "$L"; then echo "FAIL blacklisted module loaded"; fail=1; else echo "ok   blacklist refuses the load"; fi
    unset LEANDROS_QEMU_EXTRA
    [[ $fail -eq 0 ]] && echo "autoloadtest usb_storage: PASS" || { echo "autoloadtest usb_storage: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "bt" ]]; then
    # CONFIG_BT=m: QEMU has no USB Bluetooth controller, so the `usb * * e0 01 01` alias is exercised
    # by usb.alias_selftest=bt (a synthetic HCI interface through the enumerate hook). The module
    # loads, registers its class driver (no device: nothing probes) and stays resident.
    printf 'CONFIG_MODULES=y\nCONFIG_BT=m\n' > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    python3 "$RT" "$arch" alt1 --cmdline "usb.alias_selftest=bt" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] usb 1234:5678 e00101 -> bt' "usb alias autoload at enumerate"
    check "$L" '\[kmod\] bt loaded id' "bt loaded"
    check "$L" 'usb alias selftest: class driver wants the interface: Some(224)' "module's class driver registered"
    check "$L" '^bt [0-9]* [0-9]* - Live' "listed in /proc/modules"
    python3 "$RT" "$arch" alt3 --cmdline "usb.alias_selftest=bt modules.blacklist=bt" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt3/serial-full.log
    check "$L" 'alias usb 1234:5678 e00101 bt: Blacklisted' "blacklist refuses the alias load"
    if grep -aq '\[kmod\] bt loaded' "$L"; then echo "FAIL blacklisted module loaded"; fail=1; fi
    [[ $fail -eq 0 ]] && echo "autoloadtest bt: PASS" || { echo "autoloadtest bt: FAIL"; exit 1; }
    exit 0
fi
if [[ "$mod" == "uvc" ]]; then
    # CONFIG_USB_VIDEO_CLASS=m: the camera driver is ONLY a module. QEMU has no UVC device, so the
    # `usb 0e 02` alias is exercised by usb.alias_selftest=1 (the enumerate hook on a synthetic
    # interface), and the camera path by the fake camera (uvc.fake=1, registered by the module's init).
    printf 'CONFIG_MODULES=y\nCONFIG_USB_VIDEO_CLASS=m\n' > .config
    ./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
    if find "target/kmod/$arch" -name modules.load | grep -q .; then echo "FAIL: modules.load present, alias path not isolated"; exit 1; fi
    RT=.claude/skills/run-leandros/runtests.py
    fail=0
    check() { if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi; }
    export LEANDROS_RUN_ID="autoloadtest-$arch"
    python3 "$RT" "$arch" alt1 --cmdline "usb.alias_selftest=1" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt1/serial-full.log
    check "$L" '\[kmod\] usb 1234:5678 0e0200 -> uvc' "usb alias autoload at enumerate"
    check "$L" '\[kmod\] uvc loaded id' "uvc loaded"
    check "$L" 'usb alias selftest: class driver wants the interface: Some(14)' "module's class driver registered"
    check "$L" '^uvc [0-9]* [0-9]* - Live' "listed in /proc/modules"
    python3 "$RT" "$arch" alt2 --cmdline "uvc.fake=1 modules.load=uvc" "/bin/camtest --probe" "/bin/camtest 8" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt2/serial-full.log
    check "$L" 'camtest: probe: camera present, ioctls PASS' "camtest --probe"
    check "$L" 'camtest: SUMMARY PASS frames 8/8' "camtest 8"
    python3 "$RT" "$arch" alt3 --cmdline "usb.alias_selftest=1 modules.blacklist=uvc" "cat /proc/modules" > /dev/null 2>&1 || true
    L=/tmp/ffsession/tests-alt3/serial-full.log
    check "$L" 'alias usb 1234:5678 0e0200 uvc: Blacklisted' "blacklist refuses the alias load"
    if grep -aq '\[kmod\] uvc loaded' "$L"; then echo "FAIL blacklisted module loaded"; fail=1; fi
    [[ $fail -eq 0 ]] && echo "autoloadtest uvc: PASS" || { echo "autoloadtest uvc: FAIL"; exit 1; }
    exit 0
fi
printf 'CONFIG_MODULES=y\nCONFIG_VIRTIO_RNG=m\n' > .config
./scripts/build-all.sh --arch "$arch" > "${TMPDIR:-/tmp}/autoloadtest-build.log" 2>&1 || { tail -n 20 "${TMPDIR:-/tmp}/autoloadtest-build.log"; exit 1; }
if find "target/kmod/$arch" -name modules.load | grep -q .; then echo "FAIL: modules.load present, alias path not isolated"; exit 1; fi
RT=.claude/skills/run-leandros/runtests.py
fail=0
check() { # check <log> <pattern> <what>
    if grep -aq -- "$2" "$1"; then echo "ok   $3"; else echo "FAIL $3"; fail=1; fi
}
export LEANDROS_RUN_ID="autoloadtest-$arch"
python3 "$RT" "$arch" alt1 "cat /proc/modules" "kmodctl list" "head -c 16 /dev/urandom | wc -c" > /dev/null 2>&1 || true
L=/tmp/ffsession/tests-alt1/serial-full.log
check "$L" '\[kmod\] virtio_rng loaded id' "virtio_rng autoloaded"
check "$L" '\[kmod virtio_rng\].*virtio-rng bound' "module bound"
check "$L" '\[RANDOM\] reseeded (late source) from: virtio-rng' "CSPRNG reseeded from the module"
check "$L" '^virtio_rng [0-9]* 1 - Live' "listed in /proc/modules"
check "$L" '^virtio_rng .* Live ' "listed by kmodctl list"
if grep -aq '\[RNG\] virtio-rng bound' "$L"; then echo "FAIL built-in driver also bound"; fail=1; fi
python3 "$RT" "$arch" alt2 --cmdline "modules.blacklist=virtio_rng" "kmodctl list" > /dev/null 2>&1 || true
L=/tmp/ffsession/tests-alt2/serial-full.log
check "$L" 'alias pci 1af4:1044 virtio_rng: Blacklisted' "blacklist refuses the alias load"
if grep -aq '\[kmod\] virtio_rng loaded' "$L"; then echo "FAIL blacklisted module loaded"; fail=1; fi
[[ $fail -eq 0 ]] && echo "autoloadtest: PASS" || { echo "autoloadtest: FAIL"; exit 1; }
