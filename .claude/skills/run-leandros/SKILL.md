---
name: run-leandros
description: Run, start, boot, launch, test, screenshot, or interact with LeandrOS in QEMU. Use when asked to run the OS, verify a kernel change, test userspace, or take a screenshot of LeandrOS.
---

LeandrOS is a bare-metal Rust microkernel that boots in QEMU. This skill drives it
headlessly via two Unix sockets: one for the serial console (PL011 UART, first `-serial`
port) and one for the QEMU monitor. The driver lives at
`.claude/skills/run-leandros/driver.py` and is the primary agent path — run it instead
of `run-qemu.sh`, which opens an interactive window.

## Prerequisites

```sh
# macOS (Homebrew QEMU already installed; all deps present in this repo)
which qemu-system-aarch64   # /opt/homebrew/bin/qemu-system-aarch64
which qemu-system-x86_64    # /opt/homebrew/bin/qemu-system-x86_64
python3 --version            # Python 3.x — stdlib only, no pip installs needed
```

Pre-built images are checked into the repo root and ready to use:
- `leandros-limine-aarch64.img`  — AArch64 UEFI Limine disk image
- `leandros-limine-x86_64.img`   — x86_64 UEFI Limine disk image

If you need to rebuild after a code change run `./scripts/build-all.sh` first.

## Run (agent path)

All commands run from the **repo root**:

```sh
cd <repo root>

# 1. Boot (defaults to aarch64; takes ~5s on this machine). On an Apple
# Silicon host, aarch64's default "uefi" mode now boots with HVF acceleration
# automatically (fixed 2026-07-15). Pass "uefi-tcg" to force software
# emulation instead. x86_64 is always TCG (no cross-arch HVF).
python3 .claude/skills/run-leandros/driver.py start aarch64
python3 .claude/skills/run-leandros/driver.py start x86_64
python3 .claude/skills/run-leandros/driver.py start aarch64 uefi-tcg

# 1b. LOG IN — boot lands on a "login: " prompt (getty loop in init), not a
# shell. Seeded accounts: root/root (uid 0, /root) and leandro/leandro
# (uid 1000, /home/leandro); shell is /bin/brush for both. Shell exit
# respawns a fresh login prompt. Run root-expecting tests (vfstest's
# permission/chroot cases, etc.) as root — as leandro they fail with EPERM
# by design, and a failed non-root run can leave residue on the persistent
# image that makes a later root run fail too (regenerate images via
# scripts/mkfs-f2fs-populated.py if in doubt).
python3 .claude/skills/run-leandros/driver.py login root root

# 2. Send a shell command, get output. Optional third arg = read-timeout in
# seconds (default 8) — pass a larger value for long-running commands like mame.
python3 .claude/skills/run-leandros/driver.py cmd "help"
python3 .claude/skills/run-leandros/driver.py cmd "ls /bin"
python3 .claude/skills/run-leandros/driver.py cmd "mame captcomm -rompath / -str 30 -skip_gameinfo" 90

# 2b. Run a command and get its EXIT STATUS reliably (tests, scripts):
# prints the output, then `RC=<n> status=<ok|rc-file|timeout|lost>`, and exits
# with the command's status (124 timeout, 125 lost). Optional: timeout, arch
# (the arch scales the echo/prompt waits for TCG).
python3 .claude/skills/run-leandros/driver.py run "/bin/sigtest" 300 aarch64

# 3. Screenshot (GPU framebuffer → PPM + auto-converts to PNG on macOS)
python3 .claude/skills/run-leandros/driver.py screenshot /tmp/screen.ppm

# 4. Check status
python3 .claude/skills/run-leandros/driver.py status

# 5. Serial log: what driver clients read. QEMU drops serial output while no
# client is attached, so lines printed between driver calls are missing here;
# /tmp/leandros[-$LEANDROS_RUN_ID]-serial-full.log (QEMU's own logfile) has
# everything since `start`.
python3 .claude/skills/run-leandros/driver.py log

# 6. Stop
python3 .claude/skills/run-leandros/driver.py stop
```

Only one QEMU instance runs at a time. `start` refuses if one is already running.

**`/home` is a throwaway clone.** vdc is the persistent `/home` volume
(`f2fs-data1-<arch>.img`, the user's data, kept across builds). `start` never
boots it directly: it boots a fresh copy-on-write clone,
`f2fs-data1-<arch>.run-<LEANDROS_RUN_ID>.img`, so tests cannot dirty the
user's home and concurrent runs never share one writable image. Writes to
`/home` survive guest reboots within one QEMU, not a `stop`/`start`.
`LEANDROS_PERSIST_HOME=1 driver.py start ...` boots the persistent image itself
(to check that something persists; power the guest off cleanly with
`poweroff` before `stop`, which only kills QEMU).
`stop` sends `quit` to the QEMU monitor then SIGTERMs as fallback.
QEMU's stderr goes to `/tmp/leandros-qemu-stderr.log`.

### Test runners (runtests.py, ffsession.py, magcount.py)

- **Never parse `cmd "<x>; echo RC=$?"` for a status.** Kernel diagnostics
  ([FORK], [MMAP-BIG], [GPU] ...) reach the UART unsynchronised with tty output
  and land inside the RC line; a test printing `-> ` then pausing looked like a
  prompt and ended the read mid-test. `driver.py run` / `driver.serial_run()`
  frame the command with a nonce sentinel (`<<LRC:nonce:rc>>`, matched with
  kernel lines cut out), read until that sentinel only, fall back to a status
  file `/tmp/.lrc-<nonce>` in the guest, and type the command only after its
  echo is seen intact (^C and retype otherwise).
- `--suite slow` (not part of `regress`, which stays ~10 min): f2fsorphan, f2fscp,
  f2fscrash, pagecache-crash, usbunplug, each booting its own VM (2-6 min each,
  ~25 min total). Per-suite timeouts are `HOST_TIMEOUTS` in runtests.py (seconds
  before scaling, used when above `--timeout`). Box: `$SP/box/regress2.sh <ref> <arch> --suite slow`.
- `runtests.py <arch> <tag> [--suite regress|drm] [--virgl] [--repeat N]
  [--timeout S] [cmd ...]`: boot, root login, run, one
  `=== cmd: RC=n [status, secs] fails=k` line each, summary + `summary.json`
  under `$FFSESSION_OUT/tests-<tag>/`. `regress` = the 13 suites + vfstest + nettest + udptest + pcachetest + procmax + syscalltest + chroottest + netctltest + sudotest + nmtest --quick (mock) + sshsmoke + wifisimtest (last; `wifisim` = it alone) (`udp` = udptest alone, all on 127.0.0.1; `net` = nettest alone; it reads its gateway from /proc/net/route, so it passes on slirp and vmnet unchanged, `LEANDROS_NET=user` forces slirp);
  `drm` = drmsmoke (with `--virgl`). Exit 0 iff all RC=0.
  `RUNTESTS_VIRGL=1` still means `--virgl`.
- `nmrealtest.py [arch] [--keep] [--no-reboot]` (`--suite net-e2e`, with
  netctltest and the mock nmtest runs): the NetworkManager shim on the REAL
  stack, no mock — nmtest (nmrs 3.4.0, the applet's library) -> shim
  (/dev/netctl backend) -> /dev/netctl -> wifi_mgr -> wifi_sim, in its own
  boot of a throwaway image clone with `LEANDROS_NIC2=wifisim`. Runs nmtest
  as leandro (netdev) and as leandro without netdev (`nmtest --as leandro
  [--no-netdev] -- /bin/sh /usr/bin/dbus-run-session -- /bin/nmtest --spawn
  --real [--ro]`), checks the image cannot select the mock, then reboots and
  checks the saved profile autoconnects. Run id `<caller>-nmreal`.
- `nmsession.py <arch> <outdir> [--real] [--no-netdev] [--keep]`: COSMIC
  session + the network applet for screenshots (greeter login as leandro),
  on the mock or (`--real`) on wifi_sim; boots a throwaway image clone; with
  `--keep`, `nmsession.py click X Y OUT.png [REF.ppm]`, `key`, `type`,
  `shot`, `stop`. Inside the session, `nmtest --as leandro --user-bus
  --real` (root serial shell) drives the session's own busd-activated shim.
- `storesession.py <arch> <outdir> [--gpu virgl|venus] [--keep]`: same
  boot and greeter login as `gstsession.py`, then starts `cosmic-store` in
  the session and, after ~60 s, requires it alive with no panic, the
  `leandros-sysbus packagekit` facade running and logging a `get-packages`
  transaction (fallback: busctl BackendName `apk`), and the Alpine appstream
  catalog in `/var/lib/swcatalog/xml`. Prints `STORESESSION pass=N fail=M`.
- `wifisimtest.py [arch] [--level N] [--keep]`: the simulated Wi-Fi
  (kernel `wifi_sim`, the same `wifi_mgr` state machine iwlwifi runs with
  `iwlwifi.mgr=1`) in its own boot: a throwaway copy of the boot image with
  `wifisim.selftest=N` on the kernel command line (`LEANDROS_DISK_IMAGE`
  boots it), a second virtio-net NIC with MAC 02:57:53:00:00:01 on SLIRP
  10.0.3.0/24 (that MAC turns the sim on and is its data path), waits for
  `[wifisim] selftest: PASS n/n`, then checks /proc/net/wifi. It stops a
  running VM of the caller's run id first (shared root image) and runs as
  run id `wifisim`. For an interactive sim session add the NIC yourself:
  `LEANDROS_QEMU_EXTRA='-netdev user,id=wsim,net=10.0.3.0/24 -device
  virtio-net-pci,netdev=wsim,mac=02:57:53:00:00:01' driver.py start ...`
  (aarch64: append `,disable-legacy=on`); `wifiscan` then lists SimHome,
  SimCafe, SimWPA3, SimMixed, SimOpen, SimHidden, SimFull
  (drivers/src/wifi_sim.rs has the passphrases and `wifisim.aps=`).
- `netroamtest.py [arch] [--keep] [--only tcp|auto|sec]` (`--suite netroam`,
  last in `net-e2e`): Wi-Fi roaming between two subnets in its own boot
  (throwaway boot + root image clones). `LEANDROS_NIC2=wifisim` plus
  `LEANDROS_NIC3=wifisim` give wifi_sim two data paths (10.0.3.0/24 and
  10.0.4.0/24; an AP with flag `2` in `wifisim.aps` is on the second), each
  with an ssh and a UDP hostfwd (`LEANDROS_NIC2_HOSTFWD` /
  `LEANDROS_NIC3_HOSTFWD` add rules, `LEANDROS_NIC3_SSH_PORT`). Checks sshd
  and a `netcheck --udp-echo` server across address churn, a SIGSTOPped
  sshd's port (queued, not refused), the autoconnect policy (legacy priority
  0, back to the last network after a failed activation, per-BSS back-off of
  an AP that deauths in the handshake), and the not-joinable diagnostics
  (TKIP group, PSK-SHA256-only, MFP-required, FT-PSK-only APs).
- `blanktest.py <arch> [tag]`: Wayland clients while the outputs are powered off.
  - It boots a GPU session with `ffsession.py --nofirefox` and runs `/bin/blanktest` as root against `wayland-1`.
  - The test checks that frame callbacks continue at about 1/s, that a window mapped while the outputs are off gets its first callback, and that an idle inhibitor there does not resume idle. The outputs must stay off throughout.
  - Exit 0 iff `blanktest: PASS`. Without the ports/cosmic-comp 0002/0003 patches it fails.
  - `blanktest --off`, `--on` and `--status` blank, wake or report the outputs of a running session. They also work on the laptop over SSH.
- `cornertest.py <arch> [tag]` (`--suite corner`): a corner radius or padding that is too large for its surface.
  - It boots the same session and runs `/bin/mintest corner` as root against `wayland-1`. Eight clients, layer surfaces and windows, must keep their connection and their frame callbacks.
  - Exit 0 iff `mintest: corner PASS`. Without the ports/cosmic-comp 0005 patch it fails.
- `udppeertest.py [arch] [--keep]` (`--suite udppeer`, last in `net-e2e`):
  `udptest peer 10.9.0.1 10.9.0.2` against a real wire. A host-side Python
  peer (MAC 02:50:45:45:52:01, 10.9.0.1/24) speaks raw Ethernet to a second
  guest NIC added through `LEANDROS_QEMU_EXTRA` (`-netdev dgram` on two
  127.0.0.1 UDP ports, one datagram per frame; the caller's own
  `LEANDROS_QEMU_EXTRA` is kept) and is the link's DHCP server (lease
  10.9.0.2, no router: eth0 keeps the default route). It answers ARP, ICMP
  echo and UDP 7 echo (fragmenting big replies in reverse order, broadcast
  echo to 10.9.0.255), reassembles the guest's fragments (stats: alignment,
  DF, overlap, max frame), sends ICMP unreachables for UDP 9 and TCP SYNs to
  81/82/83, tracks IGMP, and takes commands on UDP 7000 (`MCAST`, `IGMP`,
  `FRAGS`, `TOS`, `STATS`). Cases (userland/udptest/src/peer.rs): peer_frag_echo,
  peer_frag_rx, peer_tos, peer_refused, peer_tcp_icmp, peer_bcast, peer_mdns.
  Needs a udptest in the image built with peer.rs. Own boot of throwaway image
  clones, run id `<caller>-udppeer`; every frame is logged to
  `$UDPPEER_OUT/peer-frames.log` (default `/tmp/udppeer-<arch>/`, with the
  serial log). Prints `udppeertest: PASS|FAIL`.
- `ffsession.py <arch> <tag> ...`: greeter login, cosmic-term, Firefox. Every
  step waits on a process appearing (cosmic-greeter, cosmic-panel,
  cosmic-term, >= 3 firefox processes), polled over one held serial
  connection; `--*-timeout` caps each wait. `steps.json` records how long each
  took.
- Waits scale with the accelerator: `driver.wait_scale()` is 3 on TCG
  (x86_64 on the Mac, aarch64 on the linux boxes), 1 on HVF/KVM;
  `LEANDROS_WAIT_SCALE` overrides.
- `magcount.py IMG.ppm...` counts pure-magenta (#FF00FF, unwritten texel on
  the Mac's MoltenVK stack) pixels.
- The old paths under `artifacts/notes/lane-firefox-tools/` are shims that exec
  these.

### Audio capture (headless verification)

Guest audio is discarded by default (`-audiodev none`). To verify audio
headlessly, set `LEANDROS_AUDIO_WAV=/path/out.wav` on `start` — QEMU then
records everything the guest plays through virtio-sound into that wav
(backend-native 44.1 kHz stereo S16). The RIFF header is only finalized when
QEMU exits; while running, parse PCM from byte offset 44 and watch file size
(~176,400 B/s when a stream plays — silence still grows the file). Verified
workflow: `mame captcomm -rompath / -str 60 -skip_gameinfo` boots silent for
~24 emulated seconds, then plays attract music — check per-second RMS of the
captured PCM, not just file growth (a streaming-but-silent game grows the
file too).

`LEANDROS_QEMU_EXTRA` appends arbitrary QEMU args on `start` (shlex-split),
e.g. `-trace enable=virtio_snd_*,file=/tmp/t.log` for device tracing.

### Shell commands supported

The userspace shell (PID 1) accepts: `help`, `info`, `ls [path]`, `cd <path>`,
`pwd`, `test`, `clear`, `exit`, `<binary>` (executes from `/bin/`).
Binaries in `/bin/`: `init`, `shell`, `aplay`, `hello`, `doom`, `mame`.

### Screenshot notes

`screendump` captures the VirtIO GPU framebuffer even with `-display none`.
Output is a PPM file; the driver auto-converts to PNG via `sips` on macOS.
The framebuffer is 1280×800 (as negotiated with virtio-gpu-pci at boot).

## Run (human path)

```sh
./scripts/run-qemu.sh aarch64   # opens an interactive QEMU window (macOS Cocoa)
./scripts/run-qemu.sh x86_64
./scripts/run-qemu.sh aarch64 --tcg   # force software emulation instead of HVF
```

Same HVF-by-default-on-Apple-Silicon behavior as the driver (aarch64 UEFI mode
only); `--tcg` opts out, `--hvf` forces it on elsewhere (and fails to launch
there). The arch token (`aarch64`/`x86_64`) can go anywhere in the argument
list, not just first.

This is useless headless and blocks the terminal; use the agent path above.

### GPU path (COSMIC never renders in software)

`run-qemu.sh` picks the GPU device by default (`--gpu auto`): Venus
(`venus=on`, guest renders through zink) where the host QEMU/virglrenderer
supports it, virgl where only GL passthrough exists, nothing otherwise
(macOS Homebrew QEMU has no virglrenderer — it prints a warning). Override
with `--venus`, `--virgl`, `--no-gpu` or `LEANDROS_GPU=auto|venus|virgl|none`.

**Mac GPU QEMU.** `scripts/mac-qemu-gpu/build.sh` builds QEMU 11.1.1 + HVF +
virglrenderer on ANGLE (about 10 min, no Xcode needed). Two variants:
`--angle-vulkan` → `~/.local/qemu-gpu-gles31` (ANGLE on Vulkan/MoltenVK, guest
**GLES 3.1 + SSBOs**, so iced/wgpu runs: gpu-env reports `GL_WGPU=1`; guest
`GL_RENDERER` is `virgl (ANGLE (Apple, Vulkan 1.x (Apple M…), MoltenVK))`), and
the default → `~/.local/qemu-gpu` (ANGLE/Metal, guest GLES 3.0, no wgpu).
Both `run-qemu.sh` and `driver.py` use the first one installed, in that order
(`LEANDROS_QEMU_PREFIX=<prefix>` overrides this on any host), and `--gpu auto`
then resolves to virgl. The `--angle-vulkan` build needs
`brew install molten-vk vulkan-loader` at runtime; the launchers point
`VK_DRIVER_FILES` at MoltenVK's ICD themselves (unless you set it or
`VK_ICD_FILENAMES`), and print an error and fall back to `~/.local/qemu-gpu`
when the Homebrew runtime is missing. The display is `egl-headless` plus VNC
(`LEANDROS_VNC` moves the listener, default 127.0.0.1:0 = port 5900): cocoa has
no GL, so there is no native window on a GPU boot. Run interactively (stdout a
terminal), `run-qemu.sh` opens the display in macOS Screen Sharing by itself once
QEMU listens; Screen Sharing refuses no-auth VNC, so that run gets a random
one-run VNC password (`-object secret` + `password-secret=`) passed in the
`vnc://:pw@…` URL, with no prompt. `LEANDROS_NO_VIEWER=1` suppresses the window;
non-interactive runs keep a no-auth listener and never open one; `--no-gpu` gives
the plain cocoa window without GPU (no COSMIC).
`driver.py start aarch64 --virgl` (or `LEANDROS_GPU=virgl`) does the same.
`driver.py screenshot` then grabs over VNC (`LEANDROS_VNC_PORT`, default 5909),
because `screendump` has no surface for a GL scanout. Venus on the Mac is only
an experimental extra stage and does not work yet (see the script).

In the guest, `/bin/gpu-env` (sourced by `/etc/profile`, `greeter-real`,
`start-cosmic-leandros`) verifies a hardware `GL_RENDERER` with
`/bin/gpuprobe gl` before any compositor starts. No GPU renderer ⇒ the
graphical login is **not started**, init prints a `NO GPU RENDERER` banner on
serial, and `start-cosmic-leandros` exits 78. The serial login is unaffected,
so **`driver.py start` without `--venus` is the headless-test path** (plain
virtio-gpu, no greeter burning CPU). softpipe is explicit opt-in only:
`touch /etc/leandros/allow-software-render` (or `LEANDROS_RENDERER=software`).
The Mesa ship-set is the `mesa-leandros-*` APKs of the Alpine lock (`ports/alpine/world*`, built by
forain/leandros-apk); mkfs refuses an image whose lock lacks libgallium. /bin/gpuprobe, es31test and vkprobe are
cross-built by `ports/gputests/build.sh <arch>`.

## Build

```sh
./scripts/build-all.sh              # both architectures (aarch64 + x86_64)
./scripts/build-all.sh --arch aarch64   # one arch only
```

Always build **release** targets — debug builds crash during early boot (see CLAUDE.md).
Build time: ~3–5 minutes clean, ~30s incremental.

## Gotchas

- **HMP `x` / `info registers` can hang QEMU's main loop for good under HVF
  (QEMU 11.1.1, in-kernel GICv3, macOS 26) — do not poll them as a liveness
  probe.** Both need `run_on_cpu` on a vCPU; roughly one call in a few hundred
  never completes (seen 4× on 2026-09-15, including on an *idle* guest with
  nothing else running). The monitor then stops answering, `quit`/SIGTERM are
  ignored (SIGKILL works), and — because every virtio device is processed by the
  main loop — the guest sees dead devices: `[GPU] control-queue TIMEOUT`, frozen
  audio/wav, `[PW] producer gap`, fork/exec blocked on virtio-blk. The probe
  manufactures the whole-guest wedge it was meant to diagnose. Liveness comes
  from the guest instead: `liveness-run.py` (below), the `[WDOG]`/`[TIMER]`
  kernel lines, and a userspace heartbeat. Serial output still works during a
  main-loop hang (PL011 TX runs on the vCPU thread), serial *input* does not.

- **Host GPU faults (linux desktop, AMD Raphael iGPU) — `GALLIUM_THREAD=0` on amdgpu hosts.**
  A virgl session that opens cosmic-term faulted the HOST GPU in most boots: `[gfxhub] page fault ...
  SQC (data)` at garbage GPU addresses (0x0, 0x3f800000 = 1.0f, 0x80010xx000), gfx ring reset, QEMU exits
  with "The CS has cancelled because the context is lost". It is radeonsi's threaded context (host Mesa
  26.1.3, virglrenderer 1.3.0): with `GALLIUM_THREAD=0` it never happened, Venus/RADV never faulted, and
  a virgl guest cannot hand the host GPU an address (no blob resources, so guest pages are never
  GPU-mapped). `run-qemu.sh` and `driver.py` therefore export `GALLIUM_THREAD=0` to QEMU on a Linux host
  whose render node is amdgpu (set it yourself to override). `gpu-session-loop.py <n> <tag> [virgl|venus]`
  (APPS=1 also opens cosmic-term) soaks N sessions and counts host `amdgpu` faults per boot from
  `journalctl -k`.

- **`liveness-run.py <label> "<cmd>" [--wav] [--timeout S]`** runs one guest
  command with a userspace heartbeat, a persistent (nothing-dropped, timestamped)
  serial reader, optional wav-growth tracking, and — only at a stall — a
  host-side `sample` of the QEMU process (which vCPU threads spin in `hv_trap`
  vs sleep in the framework's WFI) before any monitor command. Output under
  `$LEANDROS_LIVENESS_OUT` (default `/tmp/leandros-liveness`). Use it for any
  guest workload longer than a few seconds where "it hung" is a possible outcome.

- **`coldstart-bench.py`** (env `CS_REPO CS_OUT CS_ARCH [CS_STEPS]`, see its
  docstring) times app and dialog launches in one fresh `--virgl` boot.
  - **How it works.** It logs in through the greeter as leandro. Each step is timed
    from the key, click or command that triggers it to the first screen change,
    and to a settled frame. The screen is polled over VNC, so times are good to
    about ±0.3 s.
  - **Steps.**
    - `term` and `settings` open through the launcher.
    - `wallpaper` opens cosmic-settings, then Add image (the portal FileChooser).
    - `portal` runs `leandros-sysbus portal open-file` from the root serial shell.
    - A digit suffix repeats a step (`term2`).
  - **Ctrl-T dumps.** Each step takes a Ctrl-T dump. With `sched::pcsample::ENABLED`
    set, the dump gives a per-process `pcs` summary of where the window's time went.
  - **Measured 2026-10-02 at 7d6b7e4**, fresh image, idle host. Values are
    medians, first launch vs second.

    | | term | settings | Add-image dialog | probe dialog |
    |---|---|---|---|---|
    | Mac aarch64 HVF virgl/gles31 | 1.37 / 1.42 s | 1.38 / 1.34 s | 0.87 / 0.89 s | 1.17 / 1.16 s |
    | desktop x86_64 KVM virgl | 1.10 / 1.12 s | 1.46 / 1.45 s | 0.95 / 0.64 s | 1.02 / 1.04 s |

    A build running on the Mac at the same time stretched first launches there to
    about 3.5 s.
  - **Pitfall: the end-anchored prompt regex.** Do not drive the serial shell with
    a prompt regex anchored at end of buffer. Kernel `[FORK]` lines print after
    the prompt, so every command then waits out its whole timeout. Search for the
    prompt after the echoed command instead. The anchored regex once made a 1 s
    dialog read as 11 s.

- **Kernel stall diagnostics (2026-09-15):** every CPU counts its local timer
  ticks; a CPU that takes none for 2 s is reported by a live one on the raw UART as
  `[WDOG] cpuN took no timer tick for ~2 s ...: pid=P (/bin/x) last syscall 0x..
  preempt_disable=.. [spinning for LOCK held by cpuM]`, repeated every 10 s, and
  kicked with a reschedule IPI each scan. `pid=0` = the CPU is idle with a dead
  timer (hypervisor lost the vtimer edge — a `[TIMER] cpuN virtual timer silent
  ... re-armed` line follows once the IPI runs its idle loop); `pid=P in syscall`
  = an IRQ-off spin in the kernel, and the lock line names it when it is one of
  RUN_QUEUE / PIPEWIRE_STATE / FD_TABLES / PIPE_RINGS / VIRTIO_GPU / PORT_TABLE /
  EPOLL / ADDRSPACE_BUSY (`sched::lockwatch`). Only a stall of ALL CPUs at once
  prints nothing — then the host `sample` is the instrument.

- **The guest clock used to run slow — 5–23 % under HVF, 12–17 % under
  aarch64 TCG, 1–36 % on x86_64/TCG — FIXED 2026-09-16 (`67c9ba1`).** aarch64
  reloaded `CNTV_TVAL` from *now* inside the tick handler so each tick's
  interrupt latency stretched the period; x86_64 lost LAPIC periods that TCG
  coalesced. Both now keep the tick on an absolute grid with catch-up, and
  `clock_gettime` reads the counter (CNTVCT / TSC) directly. Measure with
  `clockdrift.py <secs> <label>` (same `LEANDROS_RUN_ID`): it prints
  `guest=… host=… ratio=… err=…`; expect |err| < 0.5 % idle over 30 s (a
  10 s window carries ±50 ms of serial/echo offset, i.e. ±0.5 % of noise —
  use 30 s before believing a rate error). Any timing baseline recorded
  before this date (MAME run wall times, `sleep` durations, desktop settle
  times, `[WDOG]` intervals) was measured on the slow clock. On x86_64 the
  boot log prints the TSC frequency every clock derives from, once:
  `[TSC] 1896.002 MHz (cpuid 0x40000010); pit measured 1895.921 MHz` —
  the source in parentheses is CPUID when the CPU/hypervisor states one
  (QEMU only does with `-cpu …,tsc-frequency=<Hz>`), else `pit`. The same
  number is `cpu MHz` in `/proc/cpuinfo`. Kernel `*_us` diagnostics
  (`[SND] TX stalled t_ms`, `[PW] producer gap`, DRMSTAT) were a raw
  `rdtsc/1000` on x86_64 until 2026-09-18 — 1.9× fast on the laptop, 4.5×
  on the 7950X — and are on this clock since.

- **HVF needs a GICv3 machine since QEMU 11.1 (Homebrew, 2026-09-05).** `-accel hvf` on
  `-machine virt,gic-version=2` exits immediately with `HVF does not support GICv2
  emulation` — a launch refusal, not a guest hang, and the reason every aarch64 boot on
  the Mac silently failed between 2026-09-05 and 2026-09-14. Both launchers now pass
  `gic-version=3`; the kernel detects GICv2 vs GICv3 at `gic::init` (serial prints
  `[GIC] ID_AA64PFR0.GIC=… -> GICv3`) and drives either, so the same command line works
  under TCG and KVM. Only the virt build detects — both Pi boards are GIC-400 (GICv2)
  and stay on the memory-mapped path. If a boot dies with zero serial output, read
  `/tmp/leandros-qemu-stderr.log` for this refusal before bisecting the kernel.

- **HVF acceleration history (the direct-boot path is still TCG-only)** — on QEMU 10.x this was an
  outright crash (`Assertion failed: (isv), function hvf_handle_exception, file hvf.c,
  line 1883`). Re-tested and root-caused 2026-07-15 on QEMU 11.0.2: the crash is gone,
  and the hang is NOT in LeandrOS's own boot path — bisected with serial markers through
  every stage of `entry_aarch64.s` (secondary-core park, EL3→EL2→EL1 drop, MMU/page-table
  setup) and into `kernel_main`, all of which complete correctly and fast under HVF. The
  actual hang is inside `arch/aarch64/src/uart.rs::putc()`'s flow-control spin-wait
  (`while rd(FR) & FR_TXFF != 0`): the *second* consecutive UART write blocks forever —
  confirmed permanent (60s wait, byte count never advances), not merely slow, and
  independent of `-smp 1` vs `4` and `highmem=off` vs default. This matches a known,
  currently-unresolved upstream QEMU bug class: QEMU's PL011 model paces TX-FIFO drain
  via a virtual-time timer that doesn't get serviced while an HVF-accelerated vCPU thread
  runs (see [siderolabs/talos#13108](https://github.com/siderolabs/talos/issues/13108) —
  same symptom, "zero console output, zero CPU usage" shortly after boot, on QEMU
  virt+HVF+Apple Silicon, unresolved as of this writing). Not fixable from LeandrOS code —
  would need a QEMU-side fix. The driver intentionally omits `-accel hvf`; TCG is used
  instead.

  **Tried the fix from that Talos issue's actual resolution comment
  (`-machine virt,gic-version=max` instead of a fixed version) — made it WORSE, not
  better.** Hangs immediately after the very first MMIO write (before the secondary-core
  park check even completes), vs. `gic-version=2`'s hang which at least gets deep into
  `kernel_main`. This isn't simply "our GIC driver is GICv2-only, can't talk to GICv3"
  (true — `arch/aarch64/src/gic.rs` has no redistributor/`ICC_*`-system-register support —
  but that gap can't explain a hang this early, since no GIC-touching code runs before the
  park check). Don't attempt a GICv3 port expecting it to fix this without first
  re-verifying with the same raw-UART-marker bisection technique (see
  `project_mame_perf_investigation` memory) — the earlier hang may be a separate, unrelated
  QEMU/HVF bug specific to this GIC-version/MMIO-trap combination.

  See memory `project_mame_perf_investigation` for the full diagnosis. Re-test on
  future QEMU version bumps since the failure mode already changed once (10.x crash →
  11.0.2 hang); if it's ever fixed upstream, HVF would give a large (5-20x class) speedup
  for aarch64 guest workloads like MAME.

  **Everything above is about the direct-kernel-boot path only — still unfixed, still
  needs an upstream QEMU fix.** The UEFI/Limine boot path (EDK2 firmware + Limine
  bootloader — a completely different code path through `entry_aarch64.s`'s
  `limine_entry:` branch) is a **different story: FIXED 2026-07-15, and now the
  default** for `driver.py start aarch64` / `./scripts/run-qemu.sh aarch64` on an Apple
  Silicon host (pass `uefi-tcg` / `--tcg` to opt back into software emulation). It used
  to hard-crash with `assert(isv)` right after PCI-probing the virtio-sound device (full
  firmware/bootloader/kernel-init/PCI-scan completing first — much further than the
  direct-boot hang). Root cause: `drivers/src/virtio_gpu.rs`'s `init_device()`/
  `setup_queue()` wrote `common_cfg`/`notify_cfg` BAR-mapped VirtIO registers through
  plain (non-`volatile`) raw-pointer field assignments — including three adjacent `u64`
  fields (`queue_desc`/`queue_driver`/`queue_device`) that happened to be 8-byte-aligned
  inside the `#[repr(C, packed)]` struct. Because the writes weren't `volatile`, LLVM was
  free to merge/reorder them; it synthesized a wide store (almost certainly an `STP`
  load/store-pair) that QEMU's HVF backend can't decode (`ESR_EL2.ISV` is clear for that
  instruction form) — a real QEMU bug, but triggered by a real LeandrOS bug.
  `drivers/src/virtio_blk.rs` already used the correct
  `core::ptr::addr_of_mut!(...).write_volatile(...)` idiom for the identical struct;
  `virtio_gpu.rs` had strayed from it. Fixed by converting every `virtio_gpu.rs`
  MMIO-register access (including the `notify_addr` kick writes in
  `send_command`/`send_command_raw`) to the same volatile-safe pattern.

  **A second instance of the identical bug was found the same day in
  `drivers/src/virtio_keyboard.rs`** — surfaced by testing `run-qemu.sh` directly, since
  (unlike `driver.py`'s headless command) it includes `-device virtio-keyboard-pci` by
  default and hit the same `assert(isv)` right after `[KBD] Found VirtIO Input device`.
  An initial grep for the non-volatile pattern across the other virtio drivers missed
  this file because it accesses fields via `self.common_cfg` rather than a bare local
  variable — a reminder to re-run that kind of check with a pattern that actually
  matches the file's access style, not just the first one found. Fixed identically
  (same `init_device()`/`setup_queue()` shape, same three-`u64`-field trigger).

  Verified via `lldb` backtrace before each fix (crash squarely inside
  `hvf_arch_vcpu_exec`, not LeandrOS code) and via full boot-to-shell + GPU-framebuffer
  screenshot after, through both `driver.py` and a real `./scripts/run-qemu.sh aarch64`
  run (which exercises virtio-keyboard-pci, virtio-net, virtio-sound, and virtio-gpu
  together). Both architectures' TCG boot path re-verified unaffected. See
  `project_mame_perf_investigation` memory for the full bisection writeup (serial
  markers narrowed the GPU crash from "somewhere in PCI scan" down to the exact
  three-statement window in `setup_queue()`).

- **Socket "Connection refused" on first connect** — QEMU's Unix chardev creates the
  socket file before `listen()` is called. The driver retries for ~6s with 150ms gaps;
  do not check `os.path.exists(sock)` alone as readiness gate.

- **`-audiodev none,id=snd0`** — The VirtIO sound device requires an audiodev; `none`
  is a valid backend that discards audio. Without it, QEMU errors on the
  `-device virtio-sound-pci` line. Use `LEANDROS_AUDIO_WAV` (see Audio capture above)
  to capture instead.

- **QEMU 11.x permanently stalls a virtio-snd stream whose queue it ever polls
  empty** — the split audio backend loses its frontend-refill wakeup on the first
  empty poll (one-shot): every control command still returns OK, TX buffers are
  accepted but never complete, capture stays empty. All backends (wav/none/
  coreaudio) affected. The guest self-heals with three mechanisms
  (`drivers/src/snd.rs` + `servers/pipewire/src/lib.rs`): a 100 Hz tick pump
  (sched::register_tick_hook) that drains the spool and pads the ring with
  silence below a watermark; the same padding from inside a blocked producer
  push (the pump can't take the lock then); and a 250 ms frozen-used-index
  stall detector that restarts the stream. A few `[SND] TX stalled …
  recovering stream` lines during an app's silent startup phase are expected
  and inaudible; recoveries during audible playback are a regression.
  **Do not shrink the audio buffers below SPOOL_BYTES=64 KiB /
  buffer_bytes=65536 / natural ring depth**: QEMU's first poll after START
  gulps up to buffer_bytes at once, its timer slips multiply per-tick demand,
  and configurations below this line are bimodally unstable (pass some boots,
  death-spiral others — validated over ~25 test runs on 2026-07-18, aarch64
  HVF). Steady-state audio latency is ~425 ms (10.5 KiB ring + 64 KiB spool,
  both kept full by backpressure). **QEMU 11.1+ enforces the device's 64-entry
  queues** (11.0 silently accepted our 256), so the TX ring holds 21 × 512 B;
  serial prints `TX ring full (first time), submitted=0x15`. **Every TX buffer
  must be whole frames** (traced 2026-09-15): QEMU's audio core writes nothing
  for a sub-frame remainder, virtio-snd reads the 0 as "backend full" and holds
  that buffer forever — the stream freezes with a full ring until the detector
  restarts it, ~30×/min in MAME. `send_pcm_data` rounds down to `channels×2`.
  Re-test with `audio-glitch-test.sh <label> [arch] [--no-build]` (60 s MAME;
  count `recovering stream` + `producer gap` lines — the wav zero-run metric is
  blind to stalls because QEMU's wav backend writes nothing while a stream is
  released) on QEMU upgrades, and check `/tmp/leandros-qemu-stderr.log` for
  `exceeds max size`.

- **AArch64 UEFI outputs VT100 cursor codes on serial** — UEFI and Limine use
  `\e[row;colH` cursor positioning and `\e[K` erase sequences. The serial log contains
  raw bytes; the driver does not strip these (they appear cleanly on a real terminal
  or in the framebuffer screenshot).

- **Monitor line-editing noise** — QEMU monitor echoes each character with `[K[D`
  cursor-movement sequences. `driver.py` strips these with `_strip_ansi()` so monitor
  responses are readable.

- **`-device virtio-keyboard-pci` is now a default device (both arches)** — It used
  to be omitted because it silently hung QEMU on this machine. That was NOT a QEMU
  bug: it was the same non-volatile-MMIO driver bug fixed in `virtio_gpu.rs` on
  2026-07-15, present a third time in `drivers/src/virtio_keyboard.rs`'s
  `init_device()`/`setup_queue()` (the identical wide-store trigger, which QEMU's HVF
  backend can't decode). With that fixed, the device boots cleanly and delivers real
  input. Verified 2026-07-21 end-to-end: booted aarch64 (HVF) with the keyboard
  present (`[KBD] Found VirtIO Input device` / `initialized`), ran
  `mame captcomm -rompath /` to its "Press any key to continue" info screen, and
  injected keys via the QEMU monitor (`sendkey ret`/`5`/`1` over the monitor socket —
  `sendkey` routes through the attached virtio-keyboard as genuine guest input
  events). MAME advanced past the info screen, registered a coin (CREDIT 1), and
  reached the PLAYER SELECT screen — i.e. QEMU → virtio-keyboard → LeandrOS evdev
  input stack → MAME OSD input layer works, distinct keys included. The shell is
  still driven through the serial socket; the keyboard is what real interactive
  apps (MAME, doom) consume. To inject a key headlessly: send `sendkey <qcode>` to
  the monitor socket (e.g. via `driver._monitor_send('sendkey ret')`).

- **x86_64 requires no pflash vars file** — unlike AArch64 which needs `aarch64_vars.fd`
  for UEFI variable storage, x86_64 OVMF works with a single `OVMF_CODE.fd` image.

## Troubleshooting

| Symptom | Fix |
|---|---|
| `HVF assertion failed` | Do not add `-accel hvf`; TCG is the correct mode here |
| `serial socket did not appear` | Check QEMU stderr: `2>/tmp/qemu-err.log`; usually a missing firmware path |
| Shell prompt never appears | Run `driver.py log` to check for kernel panics |
| Guest runs but gives no answer | `driver.py state <file>` saves the registers of every CPU (twice) and the kernel's task list |
| `screendump` produces 0-byte file | VirtIO GPU not initialized; check boot log for `[GPU] VirtIO GPU initialized` |
| `cmd` returns empty output | Shell may have exited; run `start` again |

## Harness footguns handled in code
- stdout/stderr are line-buffered by `driver.py` itself: no `python3 -u` needed, piping no longer hides progress.
- Host tracing (`-d`, `-trace` via `LEANDROS_QEMU_EXTRA`) automatically gets `-D /tmp/leandros<tag>-qemu-trace.log` (path printed) unless you set `-D` or `-trace ...,file=`.
- `box/regress.sh` shell-quotes runtests args, so `regress.sh <ref> x86_64 "/bin/sh -c 'echo a b'"` is ONE command. Guard: `runtests.py <arch> t harness`.

## Linux file system tools on the host (linuxtool.py)
Tests that check LeandrOS disk images with real Linux tools (fsck.f2fs, mkfs.f2fs, mkfs.xfs, xfs_repair, xfs_db, xfs_logprint, and
real Linux mounts for log replay and roll-forward) call `linuxtool.run(argv, images, writable=)` / `linuxtool.mount_run(...)`: the native
tool when installed, else a one-second VM of the host's architecture (KVM or HVF) with a pinned Alpine linux-virt kernel and f2fs-tools,
xfsprogs and e2fsprogs (linuxtool.lock.json, downloaded once into ~/.cache/leandros/linuxtool). `LINUXTOOL_FORCE_VM=1` forces the VM.
A tool or VM failure is an INFRA ERROR (exit 3), never a pass; a failing check is exit 1. The tool versions are printed in the log.
`python3 linuxtool.py --repin` refreshes the lock when the mirror replaces a package (a sha256 mismatch is an infra error).
