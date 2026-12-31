# C libraries

LeandrOS userland runs on two C runtimes. **leandros-libc** is a small in-tree runtime
for `no_std` programs such as init and login. **musl** (Alpine's 1.2.6), static and as
the image's dynamic `ld-musl`, runs every ported program, the desktop and the tests that
need a complete POSIX library. Both issue the same Linux system calls; neither translates
anything.

| Library | Where | Used by | Linkage |
|---|---|---|---|
| leandros-libc | [userland/libc](../../userland/libc/src/lib.rs) | `init`, `login`, `shell`, `greeter-launch`, `mount`, `aplay`, `vfstest`, DOOM, … | static, target `<arch>-unknown-none` |
| musl | Rust's own musl, Alpine's `libc.a`, and the image's `ld-musl` + `libc.so` | brush, coreutils, busd, greetd, COSMIC, Mesa, PipeWire, Firefox, MAME, and the `MUSL_LINKED` tests | static or dynamic |

## leandros-libc

[userland/libc](../../userland/libc/) is Rust, `no_std`, and exports C symbols, so Rust
programs and C code (DOOM) share one interface. It provides `_start` and
`__libc_start_main`, system-call wrappers with the Linux numbers, file and process calls,
a bump allocator, string and `printf` functions, `errno`, time, fstab and loop-device
helpers, and the LeandrOS-specific pieces: `ipc_call` and the helpers that read the
servers' port ids from the ELF auxiliary vector ([../kernel/ipc.md](../kernel/ipc.md)).

It exists because PID 1 and the login path should depend on as little as possible.
Programs built on it are static `ET_EXEC` images with `--entry=_start`.

## musl

Third-party software is built for `*-unknown-linux-musl` and is not patched to know that
it runs on LeandrOS. That works because the kernel implements Linux's system calls, not a
translation layer.

### Static musl

- **Rust crates** (busd, greetd, `leandros-sysbus`, `killmt`, `spawnwedge`) are
  built with the pinned nightly for the musl targets and linked with `rust-lld`; no
  cross-gcc is needed.
- **Sibling projects** (brush, coreutils, bottom, disks-rs) link through the wrappers
  `scripts/toolchain/<arch>-linux-musl-cc`. Crates that compile C need the `ar` wrapper
  too: the macOS `ar` writes archives that ld.lld cannot read.
- **The `MUSL_LINKED` tests** in [scripts/build-userland.sh](../../scripts/build-userland.sh)
  (`pthreadtest`, `sigtest`, `polltest`, `drmsmoke`, `vttest`, `ping`, …) are `no_std`
  crates linked against static musl; `userland/muslrt` holds their shared start-up
  pieces.

The recipes pass `-C relocation-model=static`. By default x86_64 musl produces static-PIE
(`ET_DYN`) and aarch64 `ET_EXEC`; the flag makes both architectures produce the same kind
of image. The loader runs static-PIE too: an `ET_DYN` main program is loaded at 2 MiB
(`MAIN_DYN_BASE`) and musl relocates itself.

### Dynamic musl

The desktop needs dynamic linking, because `dlopen` is on its critical path: EGL in
cosmic-comp, Mesa's driver loader, cosmic-panel. The image ships `ld-musl-<arch>.so.1`,
and the ported stack links against it.

The kernel side is in [../kernel/processes.md](../kernel/processes.md): an `ET_DYN` main
program is loaded at its bias, the `PT_INTERP` interpreter is mapped at `INTERP_BASE`
(768 MiB) and entered first, and the auxiliary vector has `AT_BASE`, `AT_PHDR` and
`AT_ENTRY`. Every dynamic musl program is a PIE.

Dynamic programs built in this tree compile with clang against a sysroot of their own
(`scripts/toolchain/dyn/sysroot.sh`) and link with `ld.lld`
(`scripts/toolchain/dyn/musl-dyn-link.sh`). No in-tree crate is a shared library.

#### Alpine musl as the runtime libc

The image's libc is Alpine's unmodified `musl` package, pinned in
`ports/alpine/<arch>.lock` and owned by apk like any other package
([ports.md](ports.md#live-root-apk)). `scripts/musl/alpine-parity.sh`, run by
`build-all.sh`, stops the build when its symbols differ from the recorded list
(`alpine-parity.<arch>.golden`).

| Path | What |
|---|---|
| `/lib/ld-musl-<arch>.so.1` | Alpine's file, the only libc inode (the kernel follows no link for `PT_INTERP`) |
| `/lib/libc.musl-<arch>.so.1`, `/usr/lib/libc.so` | links to it |
| `/lib/ld-musl-<arch>.so.1.recovery` | a copy that no package owns. If the loader is damaged: `/bin/busybox.static cp /lib/ld-musl-<arch>.so.1.recovery /lib/ld-musl-<arch>.so.1` |

- `apk del musl` is refused. `musl` is pinned in `/etc/apk/world`; a new version needs
  the full test set.
- Alpine's packages and the repackaged PipeWire and GStreamer ship their ELF files
  unchanged: no soname is rewritten. The loader exports `__stack_chk_guard`, which
  aarch64 GCC code reads; the build scripts fail when it does not.
  `libleandros_ssp.so.1` stays in the image for older in-tree programs that need it.
- The loader is stripped; install `musl-dbg` for symbols.

## Threads

pthreads work on both architectures: create and join, mutexes, condition variables,
thread-local storage, cleanup handlers. As on Linux, the kernel provides only `clone`
(with `CLONE_VM`, a thread in the caller's address space) and `futex` (`FUTEX_WAIT`,
`FUTEX_WAIT_BITSET`, `FUTEX_WAKE`, the PI family); musl builds everything else in user
space ([../kernel/threads-and-futex.md](../kernel/threads-and-futex.md)).

What musl needs from the kernel exactly:

- `CLONE_PARENT_SETTID` for every thread's id (without it a keyboard shortcut that started
  a program deadlocked cosmic-comp; `userland/spawnwedge`);
- `CLONE_CHILD_CLEARTID` wake-ups for `join`;
- the time of `FUTEX_WAIT_BITSET` is an absolute deadline;
- private futexes are keyed per process, not by address alone;
- `sched_setaffinity`/`sched_getaffinity` masks, which the scheduler honours.

`pthreadtest` checks contended mutexes, condition variables and the order of
thread-specific destructors.

## Code & tests

| Where | What |
|---|---|
| [userland/libc/src/](../../userland/libc/src/) | leandros-libc |
| [targets/](../../targets/) | the kernel target specs and `x86_64-unknown-leandros` (hard-float leandros-libc for DOOM) |
| [scripts/build-userland.sh](../../scripts/build-userland.sh) | which programs link musl and which leandros-libc |
| [scripts/toolchain/](../../scripts/toolchain/README.md) | the musl cross toolchain |
| [elf/src/lib.rs](../../elf/src/lib.rs), [kernel/src/syscall.rs](../../kernel/src/syscall.rs) | loader bias, `PT_INTERP`, auxiliary vector |
| [userland/pthreadtest](../../userland/pthreadtest/), [userland/spawnwedge](../../userland/spawnwedge/), [userland/killmt](../../userland/killmt/) | thread tests |

## See also

- [README.md](README.md), [programs.md](programs.md), [ports.md](ports.md)
- [../kernel/processes.md](../kernel/processes.md): the ELF loader and `execve`
- [../getting-started/prerequisites.md](../getting-started/prerequisites.md): the musl cross toolchain
