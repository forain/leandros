# Development workflow

How LeandrOS is developed day to day: which machine does what, how parallel work is organised into lanes, how builds, tests and merges go through FleetCI, how QEMU is driven from scripts, and how to keep build outputs from lying about which code is running.

## Machine roles

Machines are chosen by **accelerator**, not by architecture:

| Machine | Accelerators | Role |
|---|---|---|
| A Linux desktop with an AMD GPU | x86-64/KVM (fast), AArch64/TCG (slow) | The development machine, a FleetCI worker, the host of the FleetCI server and merge queue, and the real-GPU host: Venus/Zink and virgl reach RADV/radeonsi. The machine for `--venus` and GPU performance work |
| A Mac (Apple Silicon) | AArch64/HVF (fast), x86-64/TCG (slow) | A second FleetCI worker that runs every AArch64 suite under HVF. `run-qemu.sh` and the driver support macOS (HVF, `caffeinate`, the GPU QEMU from `scripts/mac-qemu-gpu`) |
| A Linux laptop with an Intel iGPU | x86-64/KVM, AArch64/TCG | A second KVM host with another GPU vendor (Venus over ANV); small, so one QEMU at a time |
| A Raspberry Pi 5 | real Cortex-A76; KVM when booted into Linux | Hardware bring-up and fast AArch64 guests ([Raspberry Pi 5](../hardware/raspberry-pi-5.md)) |
| A real x86-64 PC and an HP EliteBook | real hardware | USB-stick boots, USB HID, NVIDIA and Intel graphics, Wi-Fi ([PC hardware](../hardware/pc.md), [remote](remote.md)) |

Fast x86-64 work goes to a Linux machine, host-GPU work to the Linux desktop, and fast AArch64 work to the Mac or the Pi 5. A result is always quoted with its accelerator: what looks "AArch64-only" on the Linux desktop is often "slow-target-only" and reproduces on x86-64 on the Mac ([methodology](methodology.md#the-accelerator-is-not-the-architecture)).

Commits go from the development machine to the shared remote, and every other machine fast-forwards (`git pull --ff-only`). The out-of-tree staging directory and the sibling repositories are synced separately ([below](#build-outputs-and-image-provenance)).

## Lanes and waves

Parallel work is organised into **lanes**. A lane is one question or one fix, with:

- its own branch, started from `main`;
- its own worktree, **a sibling of the repository root**, never nested inside it. The build resolves `../brush`, `../crossterm`, `../coreutils` and `../doomgeneric` relative to the tree, and a nested worktree silently produces an image without a shell. Lanes use a fixed pool of worktrees (`leandros-slotN`), which are never deleted, so their `target/` directories, port outputs and images stay warm. A lane with no free slot stops; it never uses the main checkout;
- its own `LEANDROS_RUN_ID`, so its QEMU instances do not collide with anyone else's;
- a declared set of files it owns, with overlaps with other lanes named up front;
- a short report: the outcome (fixed, partial or **refuted**, which is a valid result), the commits, the evidence per architecture and accelerator, and what is left open. A longer record is kept in `artifacts/notes/` only while the code or the handbook names it. Design notes, and notes that the code or the handbook names, stay in `artifacts/`; older lane notes are in the git history only, and the history of design decisions and the roadmap is kept outside this repository.

A **wave** is a set of lanes started from the same `main`. Lanes that passed are merged by the [merge queue](#locks-the-regress-farm-and-lane-discipline), which tests the merged tree on both architectures before `main` moves: each lane compiling alone does not mean they compile together. A wave ends with a check of the [project board](#work-items-and-the-board).

On a shared machine, stop only the QEMU processes you started, by PID. `pkill -f qemu-system-aarch64` over ssh matches, and kills, the ssh command itself.

### Locks, the regress farm and lane discipline

Builds, tests and merges run through [FleetCI](https://github.com/forain/fleetci), a server with one worker per machine. It builds a commit, spreads its tests over the machines that can run them, and keeps a table with one row per test. Its README describes the installation; the `fleet` command is all a lane needs. Without a FleetCI installation, run `runtests.py` directly ([testing](testing.md#running-the-suites)). The real devices (laptop, Pi) are not part of it: one trial at a time, under a lock that `device-update.sh` takes ([remote](remote.md#scriptsdevice-updatesh-deploy-verify-promote-in-one-command)).

**Test runs.** A run takes a full commit sha, never uncommitted files:

```sh
J=$(fleet run $(git rev-parse HEAD) --suite vfs)   # repeat --suite; both architectures unless --arch is given
fleet wait $J                                      # exit status 0 pass, 1 fail, 3 no verdict
fleet result $J --bad-only                         # the rows that failed
fleet logs $J --task $J.t3 --grep 'FAIL|panic'     # --raw shows compiler warnings too
fleet evidence $J.t3 --out DIR                     # serial log and guest state of failed commands
```

| Command | Use |
|---|---|
| `fleet compare $J --against <sha of main>` | Run the failed commands on `main`: what fails there too is not the lane's fault |
| `fleet run … --fresh` | Run tests again that already passed for the same images and test files (they are taken over otherwise) |
| `fleet run … --check rpi5`, `--board rpi5` | The Pi 5 compile check; build the Pi 5 image without tests |
| `fleet run <sha> --kcfg <name> --suite <suite>` | Build with the fragment `configs/<name>.config` on top of the defconfig (`build-all.sh --kconfig <name>`); the build fails if a fragment line is missing from the resolved config. The AArch64 KVM suites need `--kcfg kvm` ([testing](testing.md#the-kvm-gate)) |
| `fleet perf --arch x86_64 <base sha> <commit sha> -- <guest command>` | A speed test: builds both commits the same way and boots them in turn on a machine that does nothing else. It fails when the commit is more than 2 % slower; the base must contain the same benchmark ([perf notes](perf/README.md)) |
| `fleet status`, `fleet jobs --state open`, `fleet flow` | Machines, open jobs, throughput |

`infra-error` means a machine failed, not the commit.

**The merge queue.** `fleet queue add <lane> <full sha> "<merge message>"` queues a lane that passed. The queue merges the lanes that fit together into a batch, runs the full regress on both architectures, splits a batch that fails, and moves `main` only to a commit it has tested. `fleet queue` lists it and `fleet queue history` says what it did. FleetCI never pushes: `fleet queue push-check <sha>` checks a commit before a manual push.

**Lane discipline.**

- *Small lanes, short reports.* Work that does not fit one lane ends with a hand-off note (done, in progress, next steps).
- *Lanes do not run the full regress.* The merge queue does that on both architectures, so a lane runs only the suites for the code it touched. FleetCI limits the open runs per lane. An x86-64 or hardware claim is made on the machine that can make it.
- *Check the diff before queueing.* Look at `git diff --stat` against the base, and at the board for an existing item on the same topic.
- *Disk.* A lane worktree is about 4 GiB (images are dense). When the disk fills, check the ports' target cache first.
- *Shared build outputs.* `build-all.sh` in a worktree uses its own copy of `../leandros-artifacts/m5-session-ship`, `.m5-ship` in the worktree (override with `LEANDROS_M5_SHIP`). `scripts/m5-ship-clean.py` lists left-over copies of module test variants whose tree is gone; `--remove` removes them. The large m6 cargo targets stay shared; `m6-session-bins/build-rust.sh` takes a lock per target directory.
- *Never `git stash`* (the stash is shared by every worktree) and never switch the branch of the main checkout: commit work in progress on the lane branch and merge `main` into it.
- *Pushes are deliberate.* Before any push, scan the commit messages of the new range for tool-attribution trailers.

## Work items and the board

Open work lives on the GitHub project board <https://github.com/users/forain/projects/1>, not in a file of the repository. One board item is one bug, gap or feature: a draft item with a stable key (the hidden marker `<!-- key: slug -->` at the end of its body), a title, a body with the still-open facts, and three single-select fields.

**Status:** *Todo* (open, nobody works on it; includes watch items waiting for a repeat), *In Progress* (the body names the lane), *Done* (fixed and merged, or closed with a reason; stays on the board as the record).

**Severity**, most severe first:

| Severity | Content |
|---|---|
| Critical | Data loss, corruption, security |
| High | Crashes, hangs, panics, boot failures, wrong results |
| Medium | Intermittent test failures and functional gaps in supported features |
| Perf | Gaps against Linux, largest first |
| Features | Missing features, user goals first |
| Tooling | Tooling, docs and developer experience |

**Area** is the subsystem (f2fs, xfs, fs, mm, kernel, net, drm, pi, laptop, aarch64, x86, kvm, apk, tests, tooling, docs, …).

Rules:

- One item per bug or feature; search the board first. When a lane starts an item, move it to In Progress; when it merges, move it to Done and trim the body to what is still open (open remainders become their own Todo item).
- Keep bodies factual and public-safe: no secrets, credentials, serials, addresses or network names, and security items state the facts without an exploit recipe.
- Things that are by design, upstream-blocked, out of scope or deferred by the user are not work items; they go to [known-limits.md](known-limits.md).

## The QEMU driver

`run-qemu.sh` is the interactive path ([running](../getting-started/running.md)). [`.claude/skills/run-leandros/driver.py`](../../.claude/skills/run-leandros/driver.py) is the scriptable one: it starts QEMU headless with the serial console, the monitor and QMP on Unix sockets.

| Command | Does |
|---|---|
| `start [aarch64\|x86_64] [mode] [--venus\|--virgl] [--no-desktop]` | Boot and wait for the serial prompt. `mode` is `uefi`, `uefi-tcg`, `uefi-hvf`, `direct` or `raspi4b`. Without a GPU flag the guest gets plain virtio-gpu and no greeter |
| `login <user> <password>` | Log in on the serial console; exits 2 if no shell prompt appears |
| `cmd "<command>" [timeout]` | Send a shell command, print its output |
| `run "<command>" [timeout] [arch]` | Run a command and report its exit status reliably: prints the output, then `RC=<n> status=<ok\|rc-file\|timeout\|lost>`, and exits with the command's status (124 timeout, 125 lost) |
| `session <step_s> <cmd>…` | Pump one command per step over one held serial connection |
| `screenshot [out.ppm]` | Capture the display; over VNC for GL scanouts |
| `chord <qcode>…`, `wheel <dir> [n] [x y]`, `qmp <cmd> [json]` | Hold a key chord (`ctrl alt f2`), scroll, or send raw QMP |
| `state <file>` | Save the CPU registers and the kernel's task list of a guest that no longer answers |
| `ssh-target` | Print host and port of the guest's sshd |
| `log`, `status`, `stop` | Serial log, liveness, clean shutdown |

**Never parse `cmd "<x>; echo RC=$?"` for a status.** Kernel lines can land inside the `RC=` line, and a test that prints `-> ` and pauses looks like a prompt. `run` frames the command with a nonce sentinel, reads until that sentinel only, falls back to a status file in the guest, and types the command only after its echo is seen intact. Command lines longer than `LEANDROS_LONG_LINE` (600 bytes) are written to a guest file in pieces and sourced, because the shell repaints the whole edit line for every burst of input.

Waits scale with the accelerator: ×3 on TCG, ×1 on HVF and KVM. QEMU drops serial output while no client is attached, so `log` shows only what was read during a connection; `/tmp/leandros[-<RUN_ID>]-serial-full.log`, QEMU's own log file, has everything since `start`. QEMU's stderr goes to `/tmp/leandros[-<RUN_ID>]-qemu-stderr.log`; read it first when a boot produces no serial output.

### Driver environment variables

| Variable | Effect |
|---|---|
| `LEANDROS_RUN_ID` | Scopes every socket, PID file, log and image path the driver owns to a name, so several QEMUs run on one machine. Every call in a lane must carry the same value |
| `LEANDROS_WAIT_SCALE` | Override the accelerator wait multiplier |
| `LEANDROS_QEMU_MEM`, `LEANDROS_SMP` | Guest RAM; CPU count (`LEANDROS_SMP=1` rules out SMP races) |
| `LEANDROS_QEMU_EXTRA` | Extra QEMU arguments (shell-split) |
| `LEANDROS_DISK_CACHE=<mode>` | QEMU cache mode of the virtio disks; `runtests.py` sets `unsafe` |
| `LEANDROS_PERSIST_HOME=1` | Boot the persistent `/home` image instead of a throwaway clone ([testing](testing.md#fresh-images)) |
| `LEANDROS_NET`, `LEANDROS_NIC`, `LEANDROS_MAC`, `LEANDROS_GUESTFWD` | Network back end (`user` for SLIRP), `none` for no NIC, the MAC, a SLIRP `guestfwd` |
| `LEANDROS_USB_STICK=<img>[,…]`, `LEANDROS_USB_INPUT` | Boot from USB sticks; USB HID input |
| `LEANDROS_GPU`, `LEANDROS_QEMU_PREFIX`, `LEANDROS_VNC_PORT` | As for `run-qemu.sh`; which VNC listener a GL capture connects to (default 5909) |
| `LEANDROS_TCG_THREAD=single\|multi`, `LEANDROS_X86_CPU` | TCG threading; the x86-64 TCG CPU model |
| `LEANDROS_AUDIO_WAV=<file>` | Record everything the guest plays through virtio-sound (44.1 kHz stereo S16) |

### Tools built on the driver

All in [`.claude/skills/run-leandros/`](../../.claude/skills/run-leandros) unless noted. Every tool takes its paths from `LEANDROS_RUN_ID`.

| Tool | Purpose |
|---|---|
| `runtests.py` | Boot, log in as root, run the suites ([testing](testing.md)) |
| `liveness-run.py <label> "<cmd>" [--wav] [--timeout S]` | Run one guest command with a persistent timestamped serial reader, a userspace heartbeat and, only on a stall, a host-side sample of the QEMU process. Use it where "it hung" is a possible outcome |
| `clockdrift.py <secs> <label>` | Guest clock against host wall time. Expect an error below 0.5 % idle; use windows of 30 s |
| `ffsession.py`, `doomsession.py`, `coldstart-bench.py` | Scripted desktop sessions: greeter login, `cosmic-term`, Firefox (`--noterm`, `--nofirefox` skip steps); DOOM under COSMIC; launch latency |
| `virglsessiontest.py <name>`, `blanktest.py`, `cornertest.py`, `portalshottest.py` | One live GPU session and one check each |
| `gpu-session-loop.py <n> <tag> [virgl\|venus]` | Soak N sessions and count host GPU faults per boot |
| `audio-glitch-test.sh`, `coreutils-test.py`, `magcount.py` | Audio stall detection; the coreutils conformance run; counting undrawn-texture pixels in a capture |
| [`scripts/zinkbench.py`](../../scripts/zinkbench.py) | A `--venus` guest with a fixed input script: fps and flip counters, host QEMU thread CPU |
| [`scripts/scmrun.py`](../../scripts/scmrun.py) | Persistent serial reader for a long command |
| `scripts/greeterstorm.py`, `scripts/vnclat.py`, `scripts/gpuirqbench.py` | Greeter respawn leak measurement, VNC input latency, GPU interrupt benchmark |

## Build outputs and image provenance

Images are gitignored build outputs (several GiB per tree), and a QEMU boots whatever is on disk. The pitfalls in [building](../getting-started/building.md#image-provenance-pitfalls) apply; for parallel work also:

- **Build outputs are shared state that file ownership does not protect.** Each lane builds in its own worktree. To test without rebuilding, clone images copy-on-write (`cp -c` on APFS, `cp --reflink` on btrfs and XFS).
- **Never run `build-all.sh` while a QEMU booted from the same tree is running.**
- **Shared siblings.** `../doomgeneric` and the other siblings are one directory per machine for every worktree; the build isolates object directories per worktree and architecture, but a binary left in a sibling belongs to whichever tree linked it last.
- **The out-of-tree staging directory differs per machine.** The image builder reads prebuilt COSMIC binaries, the Mesa GPU stack, session data, icons and the wallpaper from `~/code/leandros-artifacts`, which is not versioned and is synced by hand ([conventions](conventions.md#two-artifact-trees)). When two machines disagree about what the desktop looks like, diff these trees before suspecting the architecture. Compare manifests with `LC_ALL=C` on both `sort` and `comm`.
- **Regenerate before debugging up the stack.** When mounts start failing, regenerate the images and check that a pristine `git archive HEAD` kernel fails the same way before blaming code.

## See also

- [Testing](testing.md): the suites and how to run them.
- [Debugging](debugging.md): what to do when a run stalls or goes silent.
- [Methodology](methodology.md): how claims are established.
- [Conventions](conventions.md)
