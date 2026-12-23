# scripts/toolchain — clang/lld + Alpine musl sysroot

Every host-side C/C++ compile and link in the tree goes through these wrappers.

- `<arch>-linux-musl-{cc,c++}` — static musl cc/c++ (static ET_EXEC, non-PIE codegen,
  no aarch64 outline atomics, `-DNDEBUG` at -O2/-O3/-Os/-Oz; cc-rs `--target` stripped; `-Wl,--version-script <p>` joined).
  `-shared`/`-pie`/`-dynamic` links stay dynamic. C++ = libc++ + libc++abi + libunwind, static.
- `mk-sysroot.sh <arch>` — builds `$LEANDROS_TOOLCHAIN/lock-<sha12 of toolchain.lock>/<arch>/{sysroot,resource}` (default `<artifacts>/llvm-musl`); trees on different locks coexist, builds serialise through `tclock.py` (mkdir lock, stale-pid recovery), old `lock-*` dirs are pruned (keep 3 newest, none touched within 72 h)
  from `ports/alpine/toolchain.lock` (musl-dev == image musl, linux-headers, compiler-rt builtins, llvm-libunwind, libc++).
  `toolchain-lock.py refresh` re-pins the lock (run after `alpine-lock.py refresh`).
- `check.sh [arch]` — fails with a fix-it line when sysroot is missing/stale (clang upgrade, lock change).
- `selftest.sh <arch> [--guest]` — G1. `--guest` runs the binaries in the LeandrOS guest (QEMU); otherwise natively
  on a matching Linux host or under qemu-<arch> user mode.
- Host tools: Mac = Homebrew `llvm` (clang, llvm-ar/nm/strip) + `lld` if installed, else a rust-lld shim
  (`$TC_ROOT/bin/ld.lld`, written by mk-sysroot.sh, `-flavor gnu`). Linux = /usr/bin (clang, lld, llvm).

## dyn/ - the dynamic (COSMIC / GL stack) toolchain

`dyn/` holds the canonical wrappers for the dynamic musl world: `<arch>-linux-musl-{cc,c++,ar,ranlib}`
(clang against the sysroot of the tree's locks, L0 sysroot only for Linux UAPI headers, compiler-rt
and libc++ headers), `ld.lld` (rustc `-C linker=` with `linker-flavor=ld`), `musl-dyn-link.sh`
(raw-lld exe/shared link), `gen-cargo-config.sh` and `build-rust.sh`. `dyn/install.sh [dir...]` rewrites the one-line forwarders in
`$ART/{m6-session-bins,m3-gl-stack}/toolchain` (and m6's `gen-cargo-config.sh`) so those paths keep working; run it
from the checkout that should be canonical.

`sysroot.sh <arch>` prints the folder that holds `sysroot-<arch>`: `$ART/m3-gl-stack/sysroots/<arch>-<hash>`. The hash
covers the locked `-dev` packages of `ports/alpine/devworld`, their runtime packages and the base files (musl, wayland,
libdrm and a few more: `base-files.list`, copied from the hand-built `$ART/m3-gl-stack/sysroot-<arch>`). It is put
together from nothing when it is missing (well under a second) and never changed afterwards, so two trees with
different locks do not share files and an upgraded package leaves nothing behind. When a package in it changes, the
path changes, and cargo builds the programs that link against it again. Folders unused for 30 days are removed.
