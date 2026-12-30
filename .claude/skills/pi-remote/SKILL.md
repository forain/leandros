---
name: pi-remote
description: Put a new LeandrOS kernel on the Raspberry Pi 5 over the network and run it with no SD-card swap - upload the rpi5 build into the root, kexec into it, verify, promote. A bad kernel is recovered by a power cycle (the firmware always boots the card's kernel.img, which this flow never writes). Use for every rpi5 kernel change once the Pi has network.
---

# Pi 5: deploy -> kexec -> verify -> promote

Prerequisites: the Pi is up on the network with sshd and the remote key
installed (same as the laptop: see `laptop-remote-debug`, `remote.py setup`).

```bash
export LEANDROS_REMOTE=pi LEANDROS_PI_HOST=<pi-ip>   # or LEANDROS_REMOTE=pi:<ip>
./scripts/build-all.sh --arch aarch64 --rpi5          # release only
python3 scripts/remote.py pi-deploy                   # upload to /boot/pi/trial, kexec, wait, check uname -v
python3 scripts/remote.py pi-status                   # slots, running kernel, cmdline
python3 scripts/remote.py pi-promote                  # trial -> good, old good -> prev
python3 scripts/remote.py pi-boot good                # after a power cycle: back to the promoted kernel
```

How it works
- The Pi's boot FAT (partition 1) is NOT reachable from LeandrOS: the SD driver
  exposes only the f2fs root (partition 2) as `/dev/vdb`. Kernels therefore live
  in the root at `/boot/pi/{trial,good,prev}/{kernel,initrd,info}` and are
  entered with `kexec -l ... --reuse-cmdline; kexec -e` (firmware cmdline kept).
- `kernel` is the rpi5 `target/final-aarch64/kernel-direct` ELF (not
  kernel.img); `pi-deploy` refuses an ELF whose lowest PT_LOAD is not 0x200000.
- `pi-deploy` refuses, before it uploads anything, when the kernel needs login
  ids and the Pi's `/bin/greetd` lacks the string `loginuid`: the desktop would
  have no keyboard or mouse. Update the root first:
  `./scripts/build-all.sh --arch aarch64 && python3 scripts/remote.py pi-sync`,
  then build with `--rpi5` and deploy again.
- Slots: `trial` = last deployed; `good` = promoted; `prev` = the good before.
  `pi-promote` only works while the running kernel was kexec'd from `trial`.
- Recovery: power-cycle. The firmware boots the card's kernel.img (the
  "factory" kernel, last written at card-prep time); then `pi-boot good`.
  Updating kernel.img itself still needs a card swap
  (`scripts/prepare-rpi5-sdcard.sh`) until the FAT partition is exposed.
- `--append ARGS` adds kernel arguments for that kexec only; `--no-exec` stages
  without booting.

Expected serial (uart10) on a kexec
```
[KEXEC] carrying DTB reserved 0x0-0x80000 (left out of /memory)   # BL31; at kexec -l
[KEXEC] exec plan: purgatory=... park=... idmap L0=... (N GiB) ...
kexec_core: Starting new kernel
[KEXEC] stopping 3 other CPU(s) from cpuN
[KEXEC] cpu0: other CPUs off; purgatory ... -> entry 0x200000 fdt ...
... then the new kernel's normal early boot ("[early] dtb reserved: none" is
expected in gen2: the reserved ranges are absent from /memory instead).
```
`[KEXEC] cpuN mpidr=... still not OFF` means BL31 refused PSCI CPU_OFF: the
new kernel will fail CPU_ON for that core (ALREADY_ON) but still boot.

## Dual-boot card (Raspberry Pi OS default, LeandrOS on request)
Layout: p1 FAT32 = LeandrOS boot (kernel.img, config.txt, tryboot.txt, A/B
slots) + `autoboot.txt`; p2 F2FS = LeandrOS root (16 GiB, label leandros-root,
sectors 199667712+33554432 since 2026-11-29, AFTER p4 in disk order); p3 FAT32 =
Raspberry Pi OS boot; p4 ext4 = Linux root (9551872+190115840, about 90 GiB).
Both OSes find their root by LABEL, so partition order does not matter. The old
3.6 GiB p2 bytes (sectors 1003520+7495680) are unused, no longer a partition.
Resize history and backups: orch/designs/pigrow-design.md + pigrow-handoff.md;
writes to other partitions need a `blkwin /dev/mmcblk0 START COUNT -- CMD`
window (the SD lock keeps foreign partitions read-only otherwise). p1's `autoboot.txt`:
```
[all]
boot_partition=3
```
Never add `tryboot_a_b=1` (it makes the firmware ignore tryboot.txt).

**Scratch region (raw test data only, may be overwritten any time).** The last
8 GiB of the card is outside every partition: sectors 233222144..249999359
(512-byte sectors; bytes 119409737728..127999672319, exactly 16777216 sectors
= 8589934592 bytes). It starts right after p2 (which ends at 233222144). Write it from
LeandrOS through `/dev/mmcblk0` (e.g. `mbrtool copy IN /dev/mmcblk0 --seek
$((233222144*512))`, `mbrtool sha256 /dev/mmcblk0 --skip ... --count ...`);
the SD driver only guards its own F2FS root (p2), so no EBUSY there. Never
create a partition or filesystem over it that anything depends on; Linux does
not touch it. The pre-shrink MBR is in `/root/mbr-before-sdscratch.bin` on the
LeandrOS root.

- Power cycle / plain `reboot` (either OS) / tryboot deadline / panic-watchdog
  reset -> firmware default = p3 = Linux.
  This holds only while p1's `autoboot.txt` says `boot_partition=3`. On the first Pi a plain `reboot` came up in LeandrOS
  from both systems (2026-12-21) because the file said `boot_partition=1`; writing 3 back repaired it (2026-12-25).
  `remote.py pi-card status` prints what a plain reboot boots; "absent" or 1 explains it. A test that needs a reset to
  come straight back to LeandrOS may set 1, and must set 3 back afterwards. If the file says 3 and a plain reboot still
  starts LeandrOS, look at `[pifw] PM_RSTS=... boot-partition=` in that boot's dmesg: 1 = the request of the last
  `reboot 1` was still in the register.
  `[pifw] firmware boot: partition= tryboot= pm_rsts=` (not after a kexec) is
  the bootloader's own account; Raspberry Pi OS has the same values in
  `/proc/device-tree/chosen/bootloader/`.
- Linux -> LeandrOS: `sudo reboot 1` (one-shot boot partition request).
  Trial slot from Linux: `sudo reboot "1 tryboot"` (Linux needs the space form).
- LeandrOS -> Linux: `reboot 3`; LeandrOS -> itself: `reboot 1`.
- `reboot tryboot` / picard `try` (RESTART2 "0 tryboot") on LeandrOS now
  request partition 1 + the tryboot flag, so the trial reads p1's tryboot.txt
  even though autoboot.txt defaults to p3. If the trial is not committed, the
  deadline's plain reboot lands in Linux (not the good LeandrOS slot); enter
  the good slot again with `sudo reboot 1` from Linux.
- Mechanism (Pi 5): the partition goes into PM_RSTS bits 0,2,4,6,8,10
  (`__bcm2835_restart`) and, when given, the PSCI SYSTEM_RESET2 cookie
  (warm reset, as the Raspberry Pi kernel does: Pi 5 resets through BL31);
  tryboot = mailbox SET_REBOOT_FLAGS 1. LeandrOS logs
  `[pifw] booted via reboot partition request N: cleared` at boot.
- kexec deploys (`pi-deploy`) are unaffected: they never reset the board.

Rules: hold `$SP/lock.sh pi` (if the orchestrator defines it) across
deploy -> verify -> promote; check `pi-status` shows YOUR trial before promoting.

## Updating the root fs (userland) without reflashing: `pi-sync`
```bash
./scripts/build-all.sh --arch aarch64                 # userland/rootfs build output
python3 scripts/remote.py pi-sync --dry-run           # per-directory summary + total bytes
python3 scripts/remote.py pi-sync --dry-run --list    # every change
python3 scripts/remote.py pi-sync                     # apply (then reboot or pi-boot good)
```
- Manifest = the card-prep packer (`mkfs-f2fs-populated.py`, `LEANDROS_BOARD=rpi5`,
  CYW43455 + BCM4345C0.hcd firmware fetched) in manifest mode; diff by
  `stat` + `sha256sum` on the Pi; changed contents go up in <=64 MiB verified
  bundles via /tmp/pisync and are renamed into place per file after a sha256 check.
- Never touched: /boot (kernel slots), /etc/shadow, /etc/gshadow, any .ssh/, ssh host
  keys, wifi.conf, /etc/leandros/network/profiles.*, /tmp, /run/user, /proc, /dev,
  intercepted /sys nodes. Create-only: /etc/leandros, /home, /root, /var.
  Merged: /etc/passwd, /etc/group (missing entries and group members appended).
  Files the build does not have are left in place.
- A second run must print `up to date: 0 bytes uploaded`.
- Test against QEMU: `$SP/lock.sh qemu scripts/pi-sync-qemutest.sh` (stale-seeded guest,
  apply, idempotence, protected-file hashes, group merge, reboot).

## Use scripts/device-update.sh

Prefer `scripts/device-update.sh pi <expected-tag>` (normal `--rpi5` build in
the current tree; LEANDROS_REMOTE=pi + LEANDROS_PI_HOST).
One `device-lock.sh pi` hold covers pi-deploy, the checks (trial info == HEAD, booted
slot trial, `uname -v` tag, ssh, dmesg without panic/WDOG/oops, prints
`/proc/leandros_sd`) and pi-promote; nothing is promoted if a check fails.
Limit: the card's kernel.img is unchanged, so after a power cycle you still run
`remote.py pi-boot good`.

`--trial-only` (`device-update.sh pi <tag> --trial-only [--append ARGS]`): same checks in the same hold, never pi-promote; prints `TRIAL OK (not promoted): ...`, good stays. The Pi path has no cmdline merge (kexec args are per boot via `--append`), so `--persist` is laptop-only.
