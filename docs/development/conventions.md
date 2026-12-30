# Conventions

The standing rules for changing LeandrOS. Most exist because breaking them once cost real time; the reason is given with each.

## Release builds only

Always build and test **release** targets (`./scripts/build-all.sh` builds nothing else). Debug builds hang or crash early in boot: they need far larger kernel stacks, and their symbols do not match the running image. Never trust a result obtained on one ([building](../getting-started/building.md#release-builds-only)).

## Limine boot protocol revision 6 or newer

The kernel's Limine requests require base revision **6** at minimum. Never lower it, not even as a workaround for a bootloader problem: when Limine wedged on FEAT_LPA2 under TCG, the fix went into the QEMU CPU model (`-cpu max,lpa2=off`). See [boot](../kernel/boot.md).

## Both architectures, after every change

Every change is built and run on **x86-64 and AArch64** before it is called done. A lane may test one architecture first and run only the suites for the code it touched; the merge queue runs the full regress on both ([workflow](workflow.md#locks-the-regress-farm-and-lane-discipline)). By hand:

```sh
./scripts/build-all.sh
./scripts/run-qemu.sh aarch64
./scripts/run-qemu.sh x86_64
```

Report results by accelerator (HVF, KVM, TCG), not only by architecture ([methodology](methodology.md#the-accelerator-is-not-the-architecture)). For changes to early boot, MMU or cache setup, linker scripts or locks reachable before userspace, QEMU is not enough evidence for real hardware ([methodology](methodology.md#qemu-cannot-catch-arm-hardware-bugs)); kernel and driver changes also pass `scripts/check-rpi5.sh`.

## Rust-only

The kernel, servers and drivers are Rust, and so is every new in-tree program. Do not commit C sources for new probes or tests, and do not teach the build a C compilation path to make an import convenient. A capability worth keeping is written as a Rust crate under `userland/` and joins the regression suites. `artifacts/.gitignore` blocks `*.c` and `*.h`.

The C that exists is there because it is the interface: ABI shims for third-party C libraries (`ports/input-stack/shims`, `ports/openrm/glue`, port glue for Mesa, PipeWire and Firefox), vendored third-party files, and about 70 older programs and tests under `userland/` that wait for their port (`git ls-files 'userland/*.c'` lists them; see [userland](../userland/README.md)).

## Linux semantics win

When LeandrOS and Linux behave differently, LeandrOS changes, error codes and their order included. Do not patch ported software to accommodate the kernel, and never patch COSMIC to hide a problem of our own: the few patches in `ports/cosmic-comp` and `ports/cosmic-idle` fix upstream bugs. COSMIC renders on the GPU; do not tune for software rendering. See [design principles](../overview/design-principles.md).

## Kernel code

The full list is in [kernel invariants](../kernel/invariants.md). In short:

- No bare `static mut` outside the boot parsers and arch stubs; wrap shared state in `spin::Mutex` or atomics.
- Never touch user memory while holding a scheduler spinlock.
- Use checked arithmetic at memory boundaries; round time conversions up; program timers as absolute deadlines.
- Keep kernel stack frames small: the build fails above 48 KiB. Build large structures in place (`Box::new_uninit()`), because `Box::new(Struct { .. })` makes the struct on the stack first.
- Every `ENOMEM` goes through `enomem_site()`.
- New debug output is gated behind a constant that defaults to off.
- MMIO register accesses are volatile (`addr_of_mut!(…).write_volatile(…)`). LLVM can merge non-volatile writes to adjacent fields into a store-pair instruction that HVF cannot decode.
- Interrupt and panic paths do not allocate, sleep or take a lock that an interrupt takes. The lock checker (`lockdep=1`) and `ksync.atomic_sleep=strict` find violations ([debugging](debugging.md#the-lock-checker)).

## Tests

- Show a new guard failing on the unfixed code before trusting it passing ([testing](testing.md#show-a-new-guard-failing-before-you-trust-it-passing)).
- Tests wait for conditions, not for time; a memory hog runs in a child.
- Run suites that matter on fresh images.
- Quote a result with its commit, architecture and accelerator.
- A new suite is in `regress`, in `alonenight`, or listed as by hand with a reason; the harness test fails otherwise.

## Commit hygiene

- Commit messages state what was wrong or what now holds, in plain words, for example `futex: FUTEX_WAIT_BITSET takes an absolute deadline, not an interval`.
- No tool, assistant or session attribution in commit messages, trailers or authorship; check before pushing.
- `main` moves only through the merge queue, to a commit that was tested on both architectures.
- Work items live on the [project board](workflow.md#work-items-and-the-board); `git log` is the record of what happened.
- Use the latest major versions of any GitHub Actions a workflow references.
- The repository is public: no real host names, addresses, serials, logins or keys in code, docs or commit messages.

## Worktrees and shared state

- Development worktrees are siblings of the repository root, never nested.
- Never run `build-all.sh` while a QEMU booted from the same tree is running.
- Give each concurrently driven QEMU its own `LEANDROS_RUN_ID`.
- Keep the brush sibling on its pin (`ports/brush/sync.sh apply ../brush`).
- Never `git stash`; never switch the branch of the main checkout.

See [workflow](workflow.md).

## Two artifact trees

`artifacts/` in the repository is the tracked tree: design notes and the notes that the code or the handbook names, small tools and the sources of staged payloads. `~/code/leandros-artifacts` is an unversioned host directory beside the checkout, from which the image build reads prebuilt blobs (`m4-input-ship`, `m3-gl-stack`, `m5-session-ship`, `s1-musl-spike`, …). Neither tree is a superset of the other. The repository copy is canonical for anything the build verifies against tracked sources; the host directory is canonical for binary blobs, which are never committed. Diff the two before trusting either (`diff -rq ~/code/leandros-artifacts artifacts`).

Session binaries that the ports build are staged per tree in `<tree>/target/m6-out` (`LEANDROS_M6_OUT` overrides; `scripts/lib/m6out.sh`). The image build reads that first and falls back per file to the shared `leandros-artifacts/m6-session-bins/out`.

## Build guards

The image build fails when `libseat.so.1`, `libudev.so.1`, `/bin/brush` or `/bin/coreutils` cannot be staged, and `build-all.sh` fails when the `../crossterm` sibling that brush needs is absent. `LEANDROS_ALLOW_PARTIAL_IMAGE=1` turns the image checks into warnings for kernel-only work. A bare `cargo build` of a musl-linked test gets `-C relocation-model=static` from `.cargo/config.toml`.

## Alpine

LeandrOS tracks Alpine **edge**. Every port and container script takes its release from `ports/alpine/toolchain.lock` through `scripts/lib/alpine-release.sh`. To move to the packages edge serves now: `alpine-lock.py refresh aarch64|x86_64`, then `toolchain/toolchain-lock.py refresh`, `alpine-dev.py lock <arch>` and `alpine_firmware.py refresh`. `LEANDROS_ALPINE_PIN=1` keeps the current release; numbered releases still work. Never merge the lock files by hand.

## Documentation

The handbook describes the current design; dated milestones go in [history](../overview/history.md). Design notes, and notes that the code or the handbook names, stay in `artifacts/`; older lane notes are in the git history only, and the history of design decisions and the roadmap is kept outside this repository. When a change alters a design decision, update the handbook page that states it.

## See also

- [Workflow](workflow.md)
- [Testing](testing.md)
- [Design principles](../overview/design-principles.md)
