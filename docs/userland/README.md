# Userland

Everything that runs in user mode above the servers: PID 1, the login programs, the
shell, utilities, tests, and the third-party software of the desktop. The kernel
implements Linux's system calls, so most of it is ordinary Linux software built for
`*-unknown-linux-musl`, much of it unmodified Alpine packages. A smaller in-tree set is
written against LeandrOS's own minimal C runtime.

| Page | What it covers |
|---|---|
| [programs.md](programs.md) | the programs of the image: init, services, sshd, login, `ps`, the shell, utilities |
| [ports.md](ports.md) | Alpine packages and their locks, the `ports/` directory, `apk` on the running system, Firefox, brush, DOOM, MAME |
| [libc.md](libc.md) | `leandros-libc`, musl (static and dynamic), threads |
| [containers.md](containers.md) | `podman`, root and rootless: what the kernel provides, configuration, networking, tests |
| [installer.md](installer.md) | `leandros-install` and the installer GUI: disk layout, account setup, dual boot, tests |

## Where programs come from

| Source | Examples | Linked against | Built by |
|---|---|---|---|
| In-tree `no_std` programs ([userland/](../../userland/)) | `init`, `login`, `greeter-launch`, `mount`, `lsblk`, `aplay`, `vfstest` | `leandros-libc`, static | [scripts/build-userland.sh](../../scripts/build-userland.sh) |
| In-tree tests that need a full libc | `pthreadtest`, `sigtest`, `polltest`, `drmsmoke`, `vttest`, `ping` | musl, static | the same script (`MUSL_LINKED`) |
| In-tree `std` crates and ports | `sshd`, `leandros-install`, `ports/sysbus`, greetd, busd | musl, static | each crate's own `build.sh` |
| Sibling checkouts | brush, uutils coreutils, bottom, disks-rs | musl, static | `scripts/build-all.sh` |
| Alpine and `forain/leandros-apk` packages | COSMIC, Mesa, libinput, Firefox, git, ripgrep, podman, the portal, MAME | musl, dynamic against the image's `ld-musl` (MAME is static) | nothing is built: the package lock in [ports/alpine](../../ports/alpine/) |
| Repackaged from Alpine with files of our own | PipeWire with the LeandrOS sink, GStreamer's PipeWire plugin, libflatpak | musl, dynamic | `ports/*` recipes in Alpine containers |

All of it lands in one f2fs root image, packed by
[scripts/mkfs-f2fs-populated.py](../../scripts/mkfs-f2fs-populated.py), which also writes
the accounts and the files in `/etc`.

## Design decisions

- **Linux programs, unmodified.** Nothing in third-party code should know that it runs on
  LeandrOS. When a port needs a change, the change goes into LeandrOS first, a build flag
  second, and a source patch last; into COSMIC only for upstream bugs
  ([../desktop/README.md](../desktop/README.md#few-cosmic-source-patches)).
- **Packages before ports.** Software that Alpine builds is taken as a package. Software
  that needs a LeandrOS patch is built as a package in `forain/leandros-apk`, not in a new
  `ports/` directory ([ports.md](ports.md#how-ports-are-built)).
- **New in-tree code is Rust.** Programs, tests and probes written for LeandrOS are Rust
  crates under `userland/` or `ports/`. C is tracked where a C interface or a C
  build forces it (the libseat and libudev shims, small programs compiled in Alpine
  containers against C libraries, the DOOM platform layer, the NVIDIA OpenRM glue) and
  in about 70 older single-file programs and tests under `userland/` (`ec2init`,
  `kexec`, `kmodctl` and many `*test` programs), which
  [scripts/build-userland.sh](../../scripts/build-userland.sh) compiles with the clang
  toolchain against static musl.
- **Static where it is cheap, dynamic where `dlopen` requires it.** Small programs are
  static and depend on nothing in the image. The graphics and desktop stack is dynamic
  ([libc.md](libc.md#dynamic-musl)).
- **Tests live with the userland.** A kernel fix that a program exposed gets a test in a
  `userland/*test` crate, run in QEMU on both architectures
  ([../development/testing.md](../development/testing.md)).

## See also

- [../desktop/README.md](../desktop/README.md): the COSMIC desktop built from these pieces
- [../kernel/syscalls.md](../kernel/syscalls.md): the Linux system calls the userland relies on
- [../kernel/processes.md](../kernel/processes.md): `execve`, the ELF loader
- [../getting-started/building.md](../getting-started/building.md): building the image
- [../overview/workspace-layout.md](../overview/workspace-layout.md): sibling repositories
