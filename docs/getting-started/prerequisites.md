# Prerequisites

What a host needs before `./scripts/build-all.sh` can produce a bootable image and `./scripts/run-qemu.sh` can run it. Both macOS (Apple Silicon) and Linux hosts build and boot the full system for both architectures.

## What a public checkout can build

The full image, for x86_64 and aarch64, builds from public sources alone. On an x86_64 machine with Ubuntu 24.04:

```sh
git clone https://github.com/forain/leandros.git && cd leandros
./scripts/release/deps-ubuntu.sh        # apt packages, LLVM 21, rustup with the pinned toolchain
./scripts/release/inputs.sh x86_64      # siblings, crossterm, Limine, fonts, musl sysroots; prints every input with its hash
./scripts/build-all.sh --arch x86_64
./scripts/run-qemu.sh x86_64 --no-gpu
```

For the other architecture write `aarch64` in the last three commands. The aarch64 build is a cross build; some of its steps run in emulated containers, so the machine needs the `qemu-aarch64` binfmt handler (`qemu-user-static`, which `deps-ubuntu.sh` installs). Building on an arm64 machine has not been tried.

`inputs.sh` puts `brush`, `crossterm`, `coreutils`, `bottom-leandros` and `disks-rs` beside the checkout and uses `~/code/leandros-artifacts` for the sysroots. It keeps what is there and right, and stops at a checkout it did not make. It removes the package cache of the architecture you did not ask for; `LEANDROS_INPUTS_KEEP_CACHE=1` keeps it.

Measured in an empty Ubuntu 24.04 container with 6 CPUs and 16 GB of memory:

| | x86_64 | aarch64 |
|---|---|---|
| `deps-ubuntu.sh` | 1 min 6 s | 1 min 1 s |
| `inputs.sh` | 3 min 55 s | 4 min 11 s |
| `build-all.sh` | 15 min 21 s | 27 min 0 s |
| disk in use at the peak | 14.3 GiB | 13.3 GiB |

The disk figures include the installed tools and packages, for one architecture. Keep 20 GB free. About 3 GB are downloaded.

Not in such an image: DOOM (its sources and data are not public) and the panel's Sound applet.

The package locks in `ports/alpine` name exact Alpine edge versions, and Alpine keeps only the newest of each. When a pinned version is no longer served, `inputs.sh` moves the locks to the current versions and says so. The build then differs from the committed one and its version ends in `-dirty`. Set `LEANDROS_APK_LOCKED=1` to use the committed locks exactly, or fail.

## Rust toolchain

LeandrOS needs a Rust **nightly** toolchain with bare-metal and musl cross targets. [`rust-toolchain.toml`](../../rust-toolchain.toml) pins the exact channel (`nightly-2026-04-16`) with `rust-src`, `rustfmt` and `clippy`, and the targets `{x86_64,aarch64}-unknown-none` and `{x86_64,aarch64}-unknown-linux-musl`; rustup fetches all of it on the first build.

```sh
rustup show   # confirms the pinned toolchain is active inside the tree
```

Beyond the pin:

- **`llvm-tools`** for the pinned toolchain (`rustup component add llvm-tools --toolchain nightly-2026-04-16`). Without `llvm-objcopy`/`rust-objcopy` the build skips — and deletes any stale copy of — the direct-boot flat binary and 32-bit ELF that Raspberry Pi deployment and `--direct` x86-64 boots use.
- **A bare, undated `nightly`** with both musl targets and `rust-src`. Some port builds (for example `ports/greetd/build.sh`) call `cargo +nightly`; a missing target there stops the build at that port.

The sibling repositories (brush, coreutils, …) are built from their own directories, which `rust-toolchain.toml` does not reach; `build-all.sh` passes the pinned toolchain to them explicitly so every crate compiles with one compiler version.

## QEMU and UEFI firmware

### x86-64

```sh
# Debian / Ubuntu
sudo apt install qemu-system-x86 ovmf dosfstools mtools

# Arch Linux
sudo pacman -S qemu-system-x86 edk2-ovmf dosfstools mtools

# Fedora
sudo dnf install qemu-system-x86 edk2-ovmf dosfstools mtools
```

### AArch64

```sh
sudo apt install qemu-system-arm qemu-efi-aarch64    # Debian/Ubuntu
sudo pacman -S qemu-system-aarch64 edk2-aarch64      # Arch
sudo dnf install qemu-system-aarch64 edk2-aarch64    # Fedora
```

`run-qemu.sh` searches the usual firmware locations for each distribution (OVMF/AAVMF, `edk2-ovmf`, `edk2-armvirt`, Arch's split 4 MB `CODE`/`VARS` pairs, Homebrew's `edk2-*-code.fd`) and copies a writable `VARS` template next to the image on first boot.

QEMU **11.1 or newer** is assumed on macOS: HVF only launches on a GICv3 `virt` machine since 11.1, which is what the runner configures (the kernel drives GICv2 or GICv3 by detection, so the same command line works under TCG and KVM).

### A GPU-capable QEMU

COSMIC renders on the host GPU only (see [Running](running.md#gpu-paths)), so for a desktop the host QEMU must have **virglrenderer**:

- **Linux**: a distribution QEMU built with virglrenderer and a render node (`/dev/dri/renderD*`). For Venus (Vulkan) the QEMU must expose the `venus=` device property and the host needs a Vulkan driver. Add yourself to the `kvm` group for KVM.
- **macOS**: Homebrew's QEMU has no virglrenderer and no `*-gl` devices. Build the GPU QEMU once with [`scripts/mac-qemu-gpu/build.sh`](../../scripts/mac-qemu-gpu/build.sh) (QEMU 11.1.1 + HVF + virglrenderer on ANGLE, about ten minutes, Command Line Tools only, no Xcode). The recommended variant is `--angle-vulkan`, which runs ANGLE on Vulkan/MoltenVK and gives the guest **GLES 3.1** with storage buffers, so iced/wgpu COSMIC clients work; it needs `brew install molten-vk vulkan-loader` at run time. The default variant (ANGLE on Metal) stops at GLES 3.0, on which wgpu clients cannot start. The runner picks either up automatically.

Without a GPU-capable QEMU the system still boots and the serial login works; the graphical login does not start.

## Host tools

```sh
sudo apt install clang lld llvm build-essential python3 git curl zstd openssl    # Debian/Ubuntu
sudo pacman -S clang lld llvm base-devel python git curl zstd openssl            # Arch
```

`ld.lld` links both targets. The build also runs `mkfs.fat` (dosfstools) and `mtools`, listed above; on macOS `brew install dosfstools mtools`. `zstd` unpacks the firmware packages when Python is older than 3.14, and `openssl` checks the signatures of Alpine's package indexes.

## The clang/lld musl cross toolchain

Third-party userspace (brush, coreutils, the ports) and every in-tree C program are built for `{x86_64,aarch64}-unknown-linux-musl` with **clang and lld**; zig is not used. The toolchain links against the **same musl the image runs**.

The host needs LLVM 21 or newer: macOS `brew install llvm lld` (without `lld`, `mk-sysroot.sh` writes a `ld.lld` shim around Rust's bundled `rust-lld -flavor gnu` into `$LEANDROS_TOOLCHAIN/bin`, so the Rust toolchain alone is enough); Linux `clang lld llvm` from the distribution.

The target side comes from **locked Alpine packages**, never from the host: [`ports/alpine/toolchain.lock`](../../ports/alpine/toolchain.lock) pins musl-dev (identical to the musl in the image), `linux-headers`, the compiler-rt builtins, `llvm-libunwind` and libc++. `scripts/toolchain/mk-sysroot.sh <arch>` unpacks them into `$LEANDROS_TOOLCHAIN/lock-<hash of the lock>/<arch>/{sysroot,resource}` (default `<artifacts>/llvm-musl`); the build calls it, or `scripts/toolchain/ensure.sh <arch>`, which creates the sysroot when it is missing or stale (a clang upgrade or a lock change), and `check.sh` / `selftest.sh <arch> [--guest]` verify it, the latter by running the produced binaries natively, under qemu user mode, or inside the guest. `toolchain-lock.py refresh` re-pins the lock after `alpine-lock.py refresh`. Details: [scripts/toolchain/README.md](../../scripts/toolchain/README.md).

Two families of wrappers drive the cross-build:

- **Static** - `scripts/toolchain/<arch>-linux-musl-{cc,c++}`: static non-PIE musl executables, no aarch64 outline atomics, `cc-rs`'s `--target=` spelling stripped; C++ is static libc++, libc++abi and libunwind. `-shared`, `-pie` and `-dynamic` links stay dynamic. The older `scripts/cc-<arch>-musl.sh`, `scripts/linker-<arch>-musl.sh` and `scripts/ar-musl.sh` are thin entry points into them; `ar-musl.sh` is `llvm-ar`, needed because `cc-rs` otherwise picks macOS `ar`, whose Mach-O archives `ld.lld` cannot read (the objects compile and every symbol comes back undefined at link time).
- **Dynamic** - `scripts/toolchain/dyn/`: the wrappers for the COSMIC and GL stack, which links against a sysroot made for the tree's package locks (`dyn/sysroot.sh <arch>` prints where) and so produces the dynamic musl binaries the desktop needs. `dyn/install.sh` rewrites the forwarders under `<artifacts>/{m6-session-bins,m3-gl-stack}/toolchain`, so run it from the checkout that should be canonical.

Without the toolchain, `build-all.sh` fails with a fix-it message instead of skipping the shims and the C programs.

## Container tooling

Firefox and the other vanilla Alpine packages are installed from a lock on the host, with no container ([Building](building.md#alpine-packages-and-container-staged-ports)). The PipeWire/WirePlumber, GStreamer and libflatpak ports still stage inside a container of the target architecture. A working **podman** (preferred) or **docker** is needed the first time; [`scripts/container-lib.sh`](../../scripts/container-lib.sh) probes it with a bounded timeout (`LEANDROS_CT_TIMEOUT`, default 20 s) so a hung daemon cannot stall the build; `LEANDROS_CONTAINER=podman|docker|none` skips the probe. See [Building](building.md#alpine-packages-and-container-staged-ports) for the fallbacks.

## macOS specifics

- **SDK selection.** A Command Line Tools update can leave the default SDK newer than the installed linker understands (`ld: tapi error: malformed file … libSystem.B.tbd`), which breaks every host link. [`scripts/darwin-sdk.sh`](../../scripts/darwin-sdk.sh), sourced by the build, picks the newest CLT SDK that can link a trivial C program when `SDKROOT` is unset. An explicit `SDKROOT` is never overridden.
- **Networking.** Optional: `socket_vmnet` (`brew install socket_vmnet`, then `sudo brew services start socket_vmnet`) gives the guest a routable address. Without it the runner falls back to user-mode networking.
- macOS ships **openrsync**, which rejects GNU rsync flags such as `--info=stats2` and prints usage while exiting 0 — a "successful" transfer that moved nothing. Use GNU rsync for syncing trees between machines.

## Sibling repositories

Some large dependencies live outside this tree, as siblings of the repository root, and are built by `build-all.sh`. A missing one is skipped with a warning, but the image builder stops without `brush` and `coreutils`:

| Path | Purpose |
|---|---|
| `../doomgeneric` | DOOM port ([not published](#what-a-public-checkout-can-build)) |
| `../cosmic-epoch` | COSMIC desktop sources, needed only for `LEANDROS_COSMIC_FROM_SOURCE=1` (a normal build takes COSMIC from packages) |
| `../brush` | The `brush` shell: a clone of [reubeno/brush](https://github.com/reubeno/brush), set to the pinned revision plus `ports/brush/patches` by `ports/brush/sync.sh apply ../brush` |
| `../crossterm` | The crossterm fork brush depends on ([not published](#what-a-public-checkout-can-build)) |
| `../coreutils` | uutils coreutils, branch `leandros` of [forain/coreutils](https://github.com/forain/coreutils) |
| `../bottom-leandros` | The `bottom` monitor, [forain/bottom-leandros](https://github.com/forain/bottom-leandros) |
| `../disks-rs` | [AerynOS/disks-rs](https://github.com/AerynOS/disks-rs), for the test program `disktester` |

MAME is a package (`mame-leandros`) and needs no checkout.

The full table, and the out-of-tree staging directory the image builder reads, are in [workspace layout](../overview/workspace-layout.md#sibling-repositories).

## See also

- [Building](building.md)
- [Running](running.md)
- [Development workflow](../development/workflow.md) — machine roles and per-machine setup.
