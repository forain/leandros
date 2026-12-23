# Development workflow

How LeandrOS is developed day to day: which machine does what, how parallel work is organised into lanes, how QEMU is driven from scripts, and how to keep build outputs from lying about which code is running.

## Machine roles

Development uses several machines, chosen by **accelerator**, not by architecture:

| Machine | Accelerators | Role |
|---|---|---|
| A Mac (Apple Silicon), back as a farm in December 2026 | AArch64/HVF (fast), x86-64/TCG (slow) | Was the primary development box until the work moved to the Linux desktop (2026-11-22); since December it is a second farm that runs AArch64 suites under HVF at near-native speed, with a skip list that is now empty (every suite runs there), and FleetCI uses it for AArch64 work. `run-qemu.sh` and the QEMU driver support macOS (HVF, `caffeinate`, the GPU QEMU from `scripts/mac-qemu-gpu`, which builds libslirp 4.9.8 with a patch that returns ICMP port-unreachable to the guest for a refused UDP send on macOS, so `udptest` behaves as on Linux). |
| A Linux desktop with an AMD GPU | x86-64/KVM (fast), AArch64/TCG (slow) | The development machine, a FleetCI worker and the host of its server and merge queue, and the real-GPU host: Venus/Zink and virgl reach a real Vulkan/OpenGL driver (RADV/radeonsi). The machine for `--venus` and GPU performance work. |
| A Linux laptop with an Intel iGPU | x86-64/KVM, AArch64/TCG | A second KVM host with a different GPU vendor (Venus over ANV); small, so one QEMU at a time. Useful for code-and-build lanes. |
| A Raspberry Pi 5 | real Cortex-A76; KVM when booted into Linux | Hardware bring-up and fast AArch64 guests, over the 3-pin UART debug connector ([Raspberry Pi 5](../hardware/raspberry-pi-5.md)). |
| A real x86-64 PC | real hardware | USB-stick boots, USB HID, the NVIDIA work ([PC hardware](../hardware/pc.md)). |

The rule that follows from the table: **fast x86-64 work goes to a Linux machine, host-GPU work to the Linux desktop, and fast AArch64 work to the Raspberry Pi 5 (a guest there runs several times faster than the desktop's TCG) or a Mac**, and a result is always quoted with its accelerator. The Mac and a Linux PC are mirror images — what looks "AArch64-only" on one is "slow-target-only", and reproduces on x86-64 on the other ([methodology](methodology.md#the-accelerator-is-not-the-architecture)).

The repository moves in one direction: commits go from the development machine to the shared remote, and each other machine fast-forwards (`git pull --ff-only`). The out-of-tree staging directory and the sibling repositories are synced separately (below).

## Lanes and waves

Parallel work is organised into **lanes**. A lane is one question or one fix, with:

- its own branch, `lane/<name>`, branched from `main`;
- its own worktree, **a sibling of the repository root** (`../leandros-<name>`), never nested inside it. The build resolves `../brush`, `../crossterm`, `../coreutils`, `../doomgeneric` relative to the tree, and a nested worktree silently produces an image without a shell;
- its own `LEANDROS_RUN_ID`, so its QEMU instances do not collide with anyone else's (below);
- a declared set of files it owns, with overlaps with other lanes named up front — two lanes once fixed the same page-table leak independently because the overlap was not named;
- a **lane note**, `artifacts/notes/lane-<name>-<date>.md`, recording the outcome (FIXED, PARTIAL or **REFUTED** — a refuted premise is a valid and common result), the commits, the evidence per architecture and accelerator with numbers, and what is left open.

A **wave** is a set of lanes started from the same `main` and merged together. Lanes are merged one at a time into an integration branch, which is then rebuilt and verified on both architectures before `main` moves: each lane compiling alone does not mean they compile together (one wave caught two cross-lane compile breaks this way — a new enum variant against another lane's exhaustive `match`). For single lanes the [merge queue](#locks-the-regress-farm-and-lane-discipline) does this. Integration verification runs the regression suites on fresh images, a graphical session on every GPU path, and the scenario checks (VT switching, power-off and restart, privilege tests), and records a GO/NO-GO per architecture. Each wave ends with a reconciliation of the [project board](https://github.com/users/forain/projects/1) and a wave note (`artifacts/notes/wave-<date>.md`).

On a shared machine, only stop QEMU processes you started (by PID). Note that `pkill -f qemu-system-aarch64` run over ssh matches, and kills, the ssh command itself; use a pattern such as `qemu-system-aarch6[4]`.

### Locks, the regress farm and lane discipline

Builds, tests and merges run through [FleetCI](https://github.com/forain/fleetci), a server with one worker per machine. It builds a commit, spreads its tests over the machines that can run them, and keeps a table with one row per test. Its README describes the installation; the `fleet` command is all a lane needs. Without a FleetCI installation, run `runtests.py` directly ([testing](testing.md#running-the-suites)). The real devices (laptop, Pi) are not part of it: one trial at a time, under a lock that `device-update.sh` takes.

Since the move off the Mac (2026-11-22) the Linux desktop is the development machine: it runs x86-64 under KVM and AArch64 under TCG.

**Lane worktrees.** Lanes use a fixed pool of worktrees (`leandros-slotN` next to the repository). They are never deleted, so their `target/` directories, port outputs and images stay warm and only what changed rebuilds. A lane with no free slot stops.

**The regress farm.** A run takes a full commit sha, never uncommitted files:

```sh
J=$(fleet run $(git rev-parse HEAD) --suite vfs)   # repeat --suite; both architectures unless --arch is given
fleet wait $J                                      # exit status 0 pass, 1 fail, 3 no verdict
fleet result $J --bad-only                         # the rows that failed
fleet logs $J --task $J.t3 --grep 'FAIL|panic'     # --raw shows compiler warnings too
fleet evidence $J.t3 --out DIR                     # serial log and guest state of failed commands
```

`fleet compare $J --against <sha of main>` runs the failed commands on `main`: what fails there too is not the lane's fault. Tests that already passed for the same images and the same test files are taken over (`--fresh` runs them again). `--check rpi5` is the Pi 5 compile check and `--board rpi5` builds the Pi 5 image without tests. `infra-error` means a machine failed, not the commit. `fleet status`, `fleet jobs --state open` and `fleet flow` show machines, open jobs and throughput.

**Speed tests.** `fleet perf --arch x86_64 <base sha> <commit sha> -- <guest command>` builds both commits the same way and boots them in turn on a machine that does nothing else. It fails when the commit is more than 2 % slower; the base must contain the same benchmark.

**Kernel-config runs.** `fleet run <sha> --kcfg <name> --suite <suite>` builds with the fragment `configs/<name>.config` on top of the defconfig (`build-all.sh --kconfig <name>`); the build fails if a fragment line is missing from the resolved config. KVM is on in the x86-64 default kernel and off on AArch64, so the AArch64 KVM suites need `--kcfg kvm` (suite `kvmgate`, a meta-suite of `kvm`, `kvmv2`, `kvmmte` and `kvmvhe` with a `CONFIG_KVM` preflight).

**The merge queue.** `fleet queue add <lane> <full sha> "<merge message>"` queues a lane that passed. The queue merges the lanes that fit together into a batch, runs the full regress on both architectures, splits a batch that fails, and moves `main` only to a commit it has tested. `fleet queue` lists it and `fleet queue history` says what it did. FleetCI never pushes: `fleet queue push-check <sha>` checks a commit before a manual push.

**Device trials.** `device-update.sh --trial-only` deploys a kernel to a real device and runs all checks inside one lock hold without ever promoting it; `--append` adds trial knobs to the command line. Promotion keeps the known-good entry's arguments plus only those marked `--persist`, so trial knobs (`netwatch`, `f2fs.rf=0`, `iwlwifi.igtk=1`, `i915.extpipe=1`) never become defaults. Verify the booted trial id and the kernel's version tag before promoting.

**Lane discipline learned the hard way.**

- *Small lanes, short reports.* Work that does not fit one lane ends with a hand-off note (done, in progress, next steps, the exact lines to change).
- *Both architectures run once per merge batch.* A lane may test one of them first. An x86-64 or hardware claim is made on the machine that can make it ([the accelerator is not the arch](methodology.md#the-accelerator-is-not-the-architecture)).
- *Lanes do not run the full regress.* The merge queue does that on both architectures, so a lane runs only the suites for the code it touched (`fleet run … --suite <name>`). FleetCI limits the open runs per lane.
- *Check the diff before queueing a lane.* Look at `git diff --stat` against the base and at the project board for an existing item on the same topic: one lane's merge once reverted the move to Alpine edge, and a file-based tracker once collected duplicate entries that had to be cleaned out.
- *Checking out in a primary checkout is forbidden.* A lane gets its own worktree slot; with no free slot it stops instead of using the main checkout.
- *A lane worktree is about 4 GiB* (images are dense), and a full disk failed lanes twice. The ports' target cache grew to 236 GB once; check it first when the disk fills. The COSMIC cargo cache is pruned by deleting unit directories older than a few hours under `release/build/<crate>/`.
- *Shared build outputs.* `build-all.sh` in a worktree (not the main checkout) uses a copy of its own of `../leandros-artifacts/m5-session-ship`, `.m5-ship` in the worktree (sysbus/busd/fonts; override with `LEANDROS_M5_SHIP`), which goes away with the worktree. Until 2026-12-23 the copies lay beside the shared one and stayed: `scripts/m5-ship-clean.py` lists those of module test variants whose tree is gone, `--remove` removes them. The large m6 cargo targets stay shared; `m6-session-bins/build-rust.sh` takes a lock per target directory.
- *Never `git stash`* (the stash is shared by every worktree; a pop once applied another lane's work in progress) and never switch the branch of the main checkout: commit work in progress on the lane branch and merge `main` into it.
- *Pushes are deliberate.* Before any push, scan the commit messages of the new range for tool-attribution trailers; one once reached the remote and had to be force-fixed.

## Work items and the board

Open work lives on the GitHub project board <https://github.com/users/forain/projects/1>, not in a file of the repository. One board item is one bug, gap or feature; it is a draft item with a stable key (the hidden marker `<!-- key: slug -->` at the end of its body), a title, a body with the still-open facts (files, numbers, shas, design doc), and three single-select fields.

**Status** (the kanban columns):

- *Todo*: open, nobody is working on it. Includes watch items that are waiting for a repeat.
- *In Progress*: a lane is working on it right now; the body names the lane.
- *Done*: fixed and merged, or closed with a reason. Done items stay on the board as the record; `git log` and `artifacts/notes/lane-<name>-<date>.md` hold the evidence.

**Severity** (priority tier, most severe first):

- *Critical*: data loss, corruption, security.
- *High*: crashes, hangs, panics, boot failures, wrong results.
- *Medium*: intermittent test failures and functional gaps in supported features (f2fs, xfs, tmpfs, proc, sysfs, devtmpfs, FUSE, overlay first).
- *Perf*: gaps against Linux, largest gap first.
- *Features*: missing features; user goals first (filesystem completion, performance parity, farm host on bare metal, filesystems as kernel modules).
- *Tooling*: tooling, docs and developer experience.

**Area** is the subsystem (f2fs, xfs, fs, mm, kernel, net, drm, pi, laptop, aarch64, x86, kvm, apk, tests, tooling, docs, ...).

Rules:

- Put a new item on the board at the right severity; one item per bug or feature, and search the board first so there is no duplicate. When a lane starts an item, move it to In Progress; when it merges, move it to Done and trim the body to what is still open (open remainders become their own Todo item).
- Keep bodies factual and public-safe: the board and repository can be public, so no secrets, credentials, serials, addresses or network names, and security items state the facts without an exploit recipe.
- Things that are by design, upstream-blocked, out of scope or deferred by the user are not work items; they go to [known-limits.md](known-limits.md).

## The QEMU driver

`run-qemu.sh` is the interactive path ([running](../getting-started/running.md)). [`.claude/skills/run-leandros/driver.py`](../../.claude/skills/run-leandros/driver.py) is the scriptable one: it starts QEMU headless with the serial console and the monitor on Unix sockets and a QMP socket, and exposes subcommands:

| Command | Does |
|---|---|
| `start [aarch64\|x86_64] [mode] [--venus\|--virgl] [--no-desktop]` | Boot and wait for the serial prompt. `mode` is `uefi` (HVF on Apple Silicon), `uefi-tcg`, `uefi-hvf`, `direct` or `raspi4b`. Without a GPU flag the guest gets plain virtio-gpu — the headless-test path, with no greeter burning CPU. |
| `login <user> <password>` | Log in on the serial console; waits for a real shell prompt with kernel lines stripped, exits 2 if none appears |
| `cmd "<command>" [timeout]` | Send a shell command, print its output |
| `run "<command>" [timeout] [arch]` | Run a command and report its **exit status** reliably: prints the output, then `RC=<n> status=<ok\|rc-file\|timeout\|lost>`, and exits with the command's status (124 timeout, 125 lost) |
| `session <step_s> <cmd>…` | Pump one command per step over one held serial connection |
| `screenshot [out.ppm]` | Capture the display (PPM, converted to PNG on macOS); over VNC for GL scanouts, which have no surface for `screendump` |
| `chord <qcode>…`, `wheel <dir> [n] [x y]`, `qmp <cmd> [json]` | Hold a key chord (e.g. `ctrl alt f2`), scroll, or send raw QMP |
| `state <file>` | Save the CPU registers and the kernel's task list of a guest that no longer answers |
| `ssh-target` | Print host and port of the guest's sshd |
| `log`, `status`, `stop` | Serial log, liveness, clean shutdown |

**Never parse `cmd "<x>; echo RC=$?"` for a status.** Kernel diagnostics reach the UART unsynchronised with tty output and can land inside the `RC=` line, and a test that prints `-> ` and pauses looks like a prompt and ends the read mid-test. `run` frames the command with a nonce sentinel (`<<LRC:nonce:rc>>`, matched with kernel lines cut out), reads until that sentinel only, falls back to a status file in the guest, and types the command only after its echo is seen intact.

Waits scale with the accelerator: ×3 on TCG, ×1 on HVF/KVM (`LEANDROS_WAIT_SCALE` overrides). QEMU drops serial output while no client is attached, so `log` shows only what was read during a connection; `/tmp/leandros[-<RUN_ID>]-serial-full.log`, QEMU's own log file, has everything since `start`. QEMU's stderr goes to `/tmp/leandros-qemu-stderr.log` — read it first when a boot produces zero serial output (a launch refusal such as HVF's GICv2 error lands there).

### Driver environment variables

| Variable | Effect |
|---|---|
| `LEANDROS_RUN_ID` | Scopes every socket, PID file, log and image path the driver owns to a name, so several QEMUs (one per lane) run on one machine without colliding. Every call in a lane must carry the same value. Unset = the default paths. |
| `LEANDROS_VNC_PORT` | Which VNC listener a GL capture connects to (default 5909), for machines running more than one GPU session |
| `LEANDROS_WAIT_SCALE` | Override the accelerator wait multiplier |
| `LEANDROS_QEMU_EXTRA` | Extra QEMU arguments (shell-split), e.g. `-trace enable=virtio_snd_*,file=…` |
| `LEANDROS_AUDIO_WAV=<file>` | Record everything the guest plays through virtio-sound into a WAV (44.1 kHz stereo S16; the header is finalised when QEMU exits) |
| `LEANDROS_QEMU_MEM`, `LEANDROS_SMP` | Guest RAM; CPU topology (`LEANDROS_SMP=1` rules out SMP races) |
| `LEANDROS_TCG_THREAD=single\|multi`, `LEANDROS_X86_CPU` | TCG threading; the x86-64 TCG CPU model |
| `LEANDROS_DISK_CACHE=<mode>` | QEMU cache mode of the virtio disks. `runtests.py` sets `unsafe`, so that a guest's fsync does not wait for the host's disk; the data survives a killed QEMU, not a host crash |
| `LEANDROS_USB_STICK=<img>[,…]`, `LEANDROS_USB_INPUT` | Boot from USB sticks; USB HID input |
| `LEANDROS_GPU`, `LEANDROS_QEMU_PREFIX`, `LEANDROS_NET`, `LEANDROS_MAC` | As for `run-qemu.sh` |

### Tools built on the driver

All in [`.claude/skills/run-leandros/`](../../.claude/skills/run-leandros) unless noted:

| Tool | Purpose |
|---|---|
| `runtests.py <arch> <tag> [--suite regress\|net\|drm] [--gpu …] [--repeat N] [--shards K]` | Boot, log in as root, run the suites; one `=== cmd: RC=n [status, secs] fails=k` line each, `summary.json`; exit 0 iff all passed ([testing](testing.md)) |
| `liveness-run.py <label> "<cmd>" [--wav] [--timeout S]` | Run one guest command with a persistent timestamped serial reader, a userspace heartbeat, optional WAV-growth tracking and — only on a stall — a host-side sample of the QEMU process. Use it for any workload where "it hung" is a possible outcome. |
| `clockdrift.py <secs> <label>` | Guest clock against host wall time: `guest=… host=… ratio=… err=…`. Expect \|err\| < 0.5 % idle; use 30 s windows, since a 10 s window carries ±0.5 % of serial noise. |
| `ffsession.py`, `doomsession.py`, `coldstart-bench.py` | Scripted desktop sessions: greeter login, `cosmic-term`, Firefox; DOOM under COSMIC; app and dialog launch latency (VNC-polled, ±0.3 s) |
| `gpu-session-loop.py <n> <tag> [virgl\|venus]` | Soak N sessions and count host GPU faults per boot |
| `audio-glitch-test.sh`, `coreutils-test.py`, `magcount.py` | Audio stall detection; the coreutils conformance run; counting undrawn-texture (magenta) pixels in a capture |
| [`scripts/zinkbench.py`](../../scripts/zinkbench.py) | Boot a `--venus` guest, run a fixed input script, report fps/flip counters, host QEMU thread CPU and a VNC photograph — the tool behind the Zink performance numbers |
| [`scripts/scmrun.py`](../../scripts/scmrun.py) | Persistent serial reader for a long command, with an optional completion marker |
| `scripts/greeterstorm.py`, `scripts/vnclat.py`, `scripts/gpuirqbench.py` | Greeter respawn-storm leak measurement, VNC input latency, GPU interrupt benchmarking |

Every tool takes its paths from `LEANDROS_RUN_ID`, so it can run beside other lanes. [`artifacts/`](../../artifacts) holds the older, milestone-specific harnesses that earlier claims were measured with.

## Build outputs and image provenance

Images are gitignored build outputs (several GiB per tree), and a QEMU boots whatever is on disk. The pitfalls in [building](../getting-started/building.md#image-provenance-pitfalls) apply; on top of them, for parallel work:

- **Build outputs are shared state that file ownership does not protect.** Partitioning lanes by file works for source; it does nothing for `leandros-limine-*.img` and `f2fs-data*.img` in a shared tree. Each lane builds in its own worktree; to test without rebuilding, clone images with a copy-on-write copy (`cp -c` on APFS, `cp --reflink` on btrfs/XFS), which is instant and free.
- **Shared siblings.** `../doomgeneric` and the other siblings are one directory per machine for every worktree; the build isolates object directories per worktree and architecture, but a binary left in a sibling belongs to whichever tree linked it last.
- **The out-of-tree staging directory diverges per machine.** The image builder reads prebuilt COSMIC binaries, the Mesa GPU stack, session data, icons and the wallpaper from `~/code/leandros-artifacts`, which is gitignored and hand-synced. When two machines disagree about what the desktop looks like, diff these trees before suspecting the architecture. On 2026-08-09 "full desktop on AArch64, only a clock on x86-64" was three per-machine gaps in that directory (a whole data subtree shadowing the repository's, three missing applet binaries, ten missing icons) with zero architecture involvement. Two recurring shapes: a directory that exists at all can shadow the repository's copy (now merged per file), and "outputs synced, machinery never was" — binaries present without the sources and scripts that built them. Compare manifests with `LC_ALL=C` on both `sort` and `comm`; a locale-collating `comm` reports files missing from both sides.
- **Re-generate before debugging up-stack.** A file system that mounted is not a file system that is intact: when mounts start failing, regenerate the images (and check a pristine `git archive HEAD` kernel fails identically) before blaming code.

## See also

- [Testing](testing.md) — the suites and how to run them.
- [Debugging](debugging.md) — what to do when a run stalls or goes silent.
- [Methodology](methodology.md) — how claims are established.
- [Conventions](conventions.md)
