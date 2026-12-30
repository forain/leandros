# Remote machines and trial kernels

The real test machines (an HP EliteBook 840 G5, a PC and a Raspberry Pi 5) are driven over SSH instead of being re-flashed for every change. [`scripts/remote.py`](../../scripts/remote.py) runs on the development machine against the guest's `sshd` ([programs](../userland/programs.md#sshd)), as root and by key, and uses `/usr/sbin/espctl` in the guest to manage the boot partition. A kernel is tried as a one-shot *trial* boot entry, so a bad kernel cannot brick the machine. The same tool works against a QEMU VM, which is how it is tested.

## Reaching the machine

```sh
export LEANDROS_REMOTE=<address>[:port]     # or user@host; `qemu` / `qemu:<run-id>` for a VM; `pi[:<address>]` for the Pi
python3 scripts/remote.py discover          # scan the local /24 for the sshd banner
python3 scripts/remote.py status            # kernel, uptime, cmdline, boot entries
```

- The key is `~/.ssh/leandros_remote` (`LEANDROS_REMOTE_KEY` overrides; `remote.py keygen` creates it). `write-usb.sh` copies its public half to the ESP as `/leandros/authorized_keys`, and `espctl boot` imports it into `/root/.ssh` on every boot. Root logs in by key only. `remote.py setup` prints the one-time steps when no key is on the stick.
- Host keys are kept in `~/.ssh/leandros_known_hosts`; a re-flashed stick or a fresh installation has a new one (`remote.py forget-host`).
- The machine gets its address by DHCP, on Ethernet or on Wi-Fi with the saved profiles ([netctl](../servers/netctl.md)). The console prints `DHCP configured, address: X (ifname)` once per interface.
- `LEANDROS_REMOTE=qemu` reads the port forward that the QEMU driver recorded for `LEANDROS_RUN_ID`. Use `LEANDROS_NET=user` for it. A stick image built with `scripts/write-usb.sh <arch> --image <img>` and booted with `LEANDROS_USB_STICK=<img>` has the laptop's ESP, log partition and boot entries.

## Commands

| Command | What it does |
|---|---|
| `run <cmd…>`, `shell` | Run a command (exit status passed through), or an interactive shell |
| `push <local> <remote>`, `pull <remote> <local>` | Copy a file or directory, sha256-verified; `push` writes a temporary name and renames it, and skips identical files |
| `deploy-files LOCAL:REMOTE[:MODE] …` or `--manifest F` | Upload many files. A running binary keeps its old inode: restart the process |
| `deploy-kernel [--kernel F] [--initrd F] [--cmdline ARGS] [--netwatch S] [--no-arm] [--reboot [--promote]]` | Install the release kernel and initrd as the trial entry ([below](#trial-kernels)) |
| `dev-sync [--dry-run] [--list]` | Update the root file system of an x86-64 machine in place from the current build (`pi-sync` on the Pi) |
| `promote`, `discard` | Make the trial the good entry, or drop it |
| `espctl <args…>` | Run `espctl` in the guest: `status`, `arm`, `disarm`, `default <trial\|good\|factory>`, `cmdline <slot> <args…>`, `klog [--all\|--list\|--boot N]`, `scrub-psk`, `oneshot <entry-file> <save-path>`, and `ls`/`cat`/`get`/`put`/`rm` on the ESP |
| `logs [--out DIR]` | Fetch the console log of this boot and of the four kept boots, status, partitions, `limine.conf`, `/var/log` and `/tmp/*.log` into `artifacts/remote-logs/<time>-<host>/` |
| `reboot [--no-wait] [--timeout S] [--no-logs]`, `wait` | Sync and reboot, wait for sshd, report the boot time and fetch the logs |

Kernel and initrd always go through the boot entries, never through `push`.

**Logs are redacted.** A Wi-Fi passphrase can ride on the kernel command line (`wifi.psk=`, `iwlwifi.psk=`). `remote.py logs` replaces its value with `<redacted>` in everything it saves. Logs fetched any other way (`espctl klog` by hand, `read-usb-log.sh`) are not redacted: never paste or commit them unchecked. `espctl scrub-psk` removes `wifi.psk=` from the configuration files on the ESP.

## Trial kernels

The ESP holds up to three Limine entries:

| Entry | What | When it boots |
|---|---|---|
| `LeandrOS trial <id>` | The last deployed kernel | Once: `espctl boot` in init sets the default back as soon as the trial reaches init |
| `LeandrOS good <id>` | The last promoted kernel | The default otherwise |
| `LeandrOS factory` | The flashed `/kernel.elf` | The fallback when there is no good entry; never modified |

```sh
./scripts/build-all.sh --arch x86_64                 # release; LEANDROS_KERNEL_TAG=<label> names the build
python3 scripts/remote.py deploy-kernel --reboot     # upload, verify, arm, reboot, check, fetch logs
python3 scripts/remote.py promote                    # only after the new kernel proved itself
```

`deploy-kernel` uploads `target/final-<arch>/kernel` and the initrd with sha256 checks. `espctl install` copies them to `/leandros/k/<id>/` on the ESP, reads them back from the medium, and only then rewrites `limine.conf` (through a shadow copy, so a power cut leaves a complete configuration) with the trial entry as the default. With `--reboot` it waits for sshd and prints `NEW KERNEL RUNNING: trial <id>` and `uname -v`, or says that the trial is not running. Each entry's command line carries `leandros.slot=` and `leandros.kid=`, so `status` always says what booted.

`--cmdline 'ARGS'` sets the trial entry's extra kernel arguments (default: the good entry's). Deploying the same build again with another `--cmdline` is how a command-line option is compared on hardware.

`deploy-kernel` refuses a kernel that opens input devices only for the login session on screen when the target's `/bin/greetd` is too old to write a login id: the desktop would have no keyboard. Update the root first (`dev-sync`, `pi-sync`).

### The network watchdog: `netwatch=`

A laptop reachable only over Wi-Fi is lost when a trial kernel breaks the network but otherwise boots. `deploy-kernel --netwatch S` appends `netwatch=S` to the trial entry's command line only. The kernel then starts a thread ([`kernel/src/netwatch.rs`](../../kernel/src/netwatch.rs)) that checks once a second whether any interface has an IPv4 address. If none has one `S` seconds after boot, it prints `[netwatch] no network address after S s — rebooting to the fallback entry` and reboots through the normal restart path. Since the trial has already disarmed itself, the machine comes back on the good entry.

| Option | Default | Effect |
|---|---|---|
| `netwatch=S` | off | Reboot when no interface has an address `S` seconds after boot. Choose 60 to 120 s on Wi-Fi |
| `netwatch.loss=S` | off | Reboot when, after an address was seen, every interface has been without one for `S` seconds |
| `netwatch.reach=`, `netwatch.every=`, `netwatch.fails=`, `netwatch.host=` | 300 s, 10 s, 3, the default gateway | The trial watch: on a kernel booted as `leandros.slot=trial` with any `netwatch` option, an ICMP echo goes to the host every interval. The kernel reboots into the good entry when no reply came for `reach` and the last `fails` probes all failed. `reach=0` turns it off |
| `netwatch.trial_max=` | off | Reboot a trial that was not promoted after this many minutes |

Durations take `s`, `m` or `h`. `promote` disarms everything for the rest of that boot and removes `netwatch=` from the good entry: a good kernel must never reboot itself for a network outage. `netwatchtest.py` and `trialwatchtest.py` (suite `trialwatch`) check all of this in QEMU.

### When a trial does not come back

`deploy-kernel --reboot` and `reboot` wait 300 s and then say what to do:

1. The trial reached init: it already set the default back, so a power cycle boots the good kernel. With `netwatch=` this happens by itself when the network is what broke.
2. The trial died before init, or Limine refused it: a power cycle boots it again. Pick `LeandrOS good <id>` (or `factory`) in the Limine menu, which shows for 3 s whenever there is more than one entry. That boot's `espctl boot` sees that the trial was skipped and disarms it.
3. Once the machine is up: `remote.py logs` (the failed boot is in `klog-all.txt` if it got far enough), then `remote.py discard`. Never promote a kernel that did not boot.
4. Last resort: re-flash the stick (`scripts/write-usb.sh x86_64 /dev/diskN`, which keeps `/home`), or read its log partition with `scripts/read-usb-log.sh /dev/rdiskN --all`.

**systemd-boot dual boot (the EliteBook's NVMe).** The firmware boots systemd-boot whose default is Linux; LeandrOS is `leandros.conf`. The kernel cannot set EFI variables, so LeandrOS cannot ask for itself as the next boot. Pass `--via-linux USER@HOST` (or `LEANDROS_DUALBOOT_LINUX`) to `reboot` and `deploy-kernel --reboot`: after LeandrOS reboots, `remote.py` waits for the Linux sshd, runs `sudo -n bootctl set-oneshot leandros.conf && sudo -n systemctl reboot`, and waits for LeandrOS as usual.

For a comparison of kernels alone, build only the kernel and use the initrd already on the ESP (`remote.py espctl get /leandros/k/<good>/initrd.gz <file>`, then `remote.py pull`).

### `scripts/device-update.sh`: deploy, verify, promote in one command

One laptop and one Pi serve every lane, so deploy, check and promote happen inside **one hold** of the device's lock ([`scripts/device-lock.sh`](../../scripts/device-lock.sh)). [`scripts/device-update.sh`](../../scripts/device-update.sh) does that:

```sh
scripts/device-update.sh <laptop|pi> <expected-tag> [--via-linux USER@HOST] [--trial-only] [--append ARGS] [--persist ARGS] [--sync-root]
```

It needs a kernel built in the same tree (`build-all.sh --arch x86_64` for the laptop, `--arch aarch64 --rpi5` for the Pi) that is newer than `HEAD`'s commit and whose `uname -v` contains the tag (`LEANDROS_KERNEL_TAG`, see [building](../getting-started/building.md#what-the-build-does)).

1. It deploys (`remote.py deploy-kernel --reboot` on the laptop, `pi-deploy` by kexec on the Pi) and waits for the machine.
2. It checks that ssh works, that the booted slot is the trial with the id just deployed, that `uname -v` contains the tag, and that the kernel log has no panic, watchdog or oops line. On the laptop it also waits out the netwatch window (180 s, `DEVUPDATE_NETWATCH_WAIT`) and requires that a marker written on this boot survived, so a trial that reboots itself is caught. On the Pi it prints `/proc/leandros_sd`.
3. Only if every check passed does it promote. Any failure exits 1, prints the recovery step and leaves the previous good kernel in place.

| Option | Effect |
|---|---|
| `--trial-only` | Deploy and check in the same hold, never promote (`TRIAL OK (not promoted)`) |
| `--append ARGS` | Add options to the trial's command line |
| `--persist ARGS` | Options that may become part of the good entry. Promotion keeps the good entry's previous arguments and adds only these, so a trial option such as `netwatch=` never becomes a default by accident |
| `--sync-root` | After the trial passed and before it is promoted, update the root file system from the same build (`dev-sync` or `pi-sync`). A failed sync leaves the previous good kernel in place; run the command again. Not with `--trial-only` |
| `--via-linux USER@HOST` | Always on the dual-boot laptop |

Rules that came from incidents:

- **Build a trial from current `main`.** Merge `main` into the lane right before the build; a promotion from an older base drops other lanes' fixes from the good kernel.
- **Check that the booted kernel is yours** before measuring or promoting, and never drop the lock between that check and `promote`.
- **Measure with the screen lit** ([below](#measuring-on-the-laptop)).
- Logins for scripted desktop sessions are stored outside the repository; read them at use time and never print them.

`LEANDROS_REMOTE=qemu` runs the same flow against a VM without the netwatch wait, which is how the script is tested.

[`scripts/check-rpi5.sh`](../../scripts/check-rpi5.sh) is the compile check for the Pi 5 kernel, a matter of seconds: `cargo check` with the feature set `build-all.sh --rpi5` derives from the Kconfig, the host-side `rpi_misc_logic` tests, a check that the SD driver's command writes stay gated, and a build of the `hdmi-audio` module. Run it before merging kernel or driver changes (`fleet run … --check rpi5`); `CHECK_PROFILE=usbroot` checks the profile without the SD driver and `CHECK_FEATURE=raspi4b` the Pi 4 variant.

## The Raspberry Pi 5 flow

A Pi 5 with network and the remote key takes kernels the same way, without an SD swap. The firmware boots the card's `kernel.img` (the factory kernel), and the LeandrOS root holds the real kernels in `/boot/pi/{trial,good,prev}/{kernel,initrd,info}`. The card's FAT partition is never mounted in LeandrOS, so a new kernel is staged into the root and entered with `kexec` ([boot](../kernel/boot.md#kexec-leandros-to-leandros)). Build with `./scripts/build-all.sh --arch aarch64 --rpi5`, then:

```sh
export LEANDROS_REMOTE=pi LEANDROS_PI_HOST=<pi-ip>     # or LEANDROS_REMOTE=pi:<ip>
python3 scripts/remote.py pi-deploy [--append ARGS]    # upload to /boot/pi/trial, kexec, wait, check uname -v
python3 scripts/remote.py pi-status                    # slots, running kernel, cmdline
python3 scripts/remote.py pi-promote                   # trial -> good, old good -> prev (only if running the trial)
python3 scripts/remote.py pi-boot good [--append ARGS] # after a power cycle: back to the promoted kernel
python3 scripts/remote.py pi-card status               # the card's own kernel slots (raspberry-pi-5.md)
python3 scripts/remote.py pi-sync [--dry-run] [--list] # update the root file system in place
```

- `--append` is per boot, not cumulative. `pi-deploy` refuses an ELF whose lowest `PT_LOAD` is not `0x200000`.
- A bad kernel is recovered by a power cycle, then `pi-boot good`. A kexec-started trial ignores an inherited `leandros.tryboot=1`.
- Updating `kernel.img` itself needs a card swap (`scripts/prepare-rpi5-sdcard.sh`). The kernel the firmware boots can be changed without one through the card's tryboot slots (`pi-card`, [raspberry-pi-5.md](../hardware/raspberry-pi-5.md#card-kernel-slots-and-dual-boot)).
- `pi-sync` makes the root manifest (path, mode, owner, size, sha256, symlink targets) from the current build, compares it with the target by sha256, and updates files in place with verified bundles and atomic renames. Owners go by account name: the target keeps its own ids, and an account it lacks is added with a free id. It preserves `shadow`, SSH keys and other local state, and needs `rg`, `grep` and `dmesg` on the target. `pi-deploy` updates only kernel and initrd, so userland fixes reach the card only through `pi-sync`.
- Without network, the 3-pin UART is the only channel ([raspberry-pi-5.md](../hardware/raspberry-pi-5.md)); a file push over the serial console plus `kexec` exists for that case (`serialxfertest.py`).

## Starting the desktop remotely

From a root SSH login, a COSMIC session can be started without touching the machine by speaking greetd's IPC protocol to the running greeter's greetd ([login](../desktop/login.md)). `/bin/greetd-login` ([userland/greetdlogin](../../userland/greetdlogin/src/main.rs)) does that: it reads the password from stdin and starts the session from `cosmic.desktop`'s `Exec=`. One command on the development machine logs in and waits until `cosmic-comp` and `cosmic-panel` run as the user:

```sh
LEANDROS_REMOTE=<ip> scripts/desktop-login.sh <credentials-file>   # file: user=NAME / pass=PASSWORD lines
```

It pushes the binary if needed and pipes the password over SSH stdin, so it never appears on a command line or in a log.

The protocol, for reference: the socket is `GREETD_SOCK` in the greeter account's runtime directory (`/run/user/990/greetd-<pid>.sock`), and each message is a native-endian `u32` length followed by JSON: `create_session` with the user name, `post_auth_message_response` with the password, then `start_session` with the command and environment. Send `cancel_session` first if an earlier attempt left a session half-created.

Once the session is up, programs can be started inside it from the root shell with `su` or `sudo` ([logging in](../getting-started/logging-in.md#switching-user-su-and-sudo)), for example Firefox as the user with `WAYLAND_DISPLAY=wayland-1`.

## Measuring on the laptop

- **Check and set the panel state.** After about 15 minutes without input, cosmic-idle blanks the screen. Clients then get frame callbacks at about one per second, and Firefox treats its window as hidden: video decode drops and only audio and network go on. Compare CPU numbers only under the same screen state. `/bin/blanktest --status` (in the session: `XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-1`) prints the outputs' power mode; `--off` and `--on` switch it. The i915 `flips` counter in `/proc/i915` shows whether the panel was being updated.
- **What "playing" looks like:** the RDD process above 5 %, `pipewire-pulse` and `leandros-snd-sink` at 3 to 7 % each, and Wi-Fi receive traffic of megabytes per minute (`/proc/net/dev`).
- **Where the CPU goes:** `/proc/<pid>/stat`, `/proc/sysstat`, `/proc/rqhold`, `/proc/wakestat` and `/proc/lockstat` ([debugging](debugging.md#procfs-counters)). Diff two reads over a fixed window.
- **Wi-Fi state:** `cat /proc/net/nic` gives the `wifi0` association (`ht:`), Block Ack (`rx_ba:`), the AP's rates and retries (`rx_quality:`), TX rate control (`tx_rate:`) and TCP loss recovery (`tcp_recovery:`); see [drivers](../hardware/drivers.md#wi-fi-qos-ht-and-block-ack).

## See also

- [Workflow](workflow.md): machines, lanes, the QEMU driver.
- [Debugging](debugging.md): reading console logs and kernel counters.
- [PC hardware](../hardware/pc.md): the USB stick, its log partition, real-PC drivers.
- [netctl](../servers/netctl.md): Wi-Fi profiles and credentials.
