# Self-hosting: building the kernel inside LeandrOS

The LeandrOS kernel builds inside a running LeandrOS guest, with the pinned nightly toolchain, in an Alpine chroot. The result boots and passes the regression suite. It works on AArch64 (first done in October 2026) and on x86-64 in a [farmvm](farmvm.md) guest, where one script does the guest side and times the build.

## Result

AArch64 under HVF, 8 GiB guest, 4 vCPUs, `cargo -j2`:

| | Host (macOS, `-j2`) | Guest (LeandrOS, `-j2`) |
|---|---|---|
| `cargo build` of the standard kernel, clean | 28 s | 129 s |
| `.text`, `.rodata`, `.data`, `.bss` | | identical sizes |
| Functions (name without crate hashes, size) | 2463 | 2463, all equal |
| Boot and `runtests.py aarch64` | pass | pass |

The two ELFs are not byte-identical, and they cannot be with an unpatched cargo. Cargo mixes the output of `rustc -vV` into each crate's `-C metadata`, and that output names the host triple (`aarch64-apple-darwin` on the Mac, `aarch64-unknown-linux-musl` in the guest). The crate disambiguators in symbol names therefore differ, and the linker orders functions by those names. Every function has the same size on both sides, and `.rodata` differs only in the function pointers that the different layout moves. The strings are identical, because both builds remap the source, `CARGO_HOME` and sysroot paths. `scripts/selfhost/compare.py host.elf guest.elf` makes this comparison.

## How it runs

| Script (in `scripts/selfhost/`) | Role |
|---|---|
| `stage.sh [arch]` | Fills `~/.cache/leandros/selfhost/<arch>/` (`LEANDROS_SELFHOST_DIR` overrides): the nightly pinned in `rust-toolchain.toml` (`rustc`, `cargo`, `rust-std` for the musl host, `rust-src`; downloaded from `static.rust-lang.org` and verified against the channel manifest's sha256), `cargo-home.tar.gz` with the registry index and the crates the workspace and the build-std'd library need (the guest builds `--offline`), `git archive HEAD` without `artifacts/`, the guest driver and `SHA256SUMS` |
| `serve.py DIR OUTDIR [--port N] [--bind ADDR]` | Serves that directory over HTTP (port 8765) and takes `PUT` uploads of the kernel and the log. The guest reaches the host at its default gateway: `10.0.2.2` under SLIRP, `192.168.105.1` under socket_vmnet. It binds every address by default; `--bind 127.0.0.1` is enough for SLIRP |
| `guest-build-kernel.sh URL [JOBS]` | Runs inside the chroot: fetches and verifies the inputs, unpacks the toolchain into `/opt/rust`, runs `kernel-cargo.sh` and uploads the result. It refuses to run without `/proc/self/exe` |
| `kernel-cargo.sh SRC TD ARCH [JOBS]` | The command both sides run: `build-all.sh`'s standard (Limine) kernel command plus `--remap-path-prefix` for the three absolute paths that end up in panic locations |
| `farmvm-build.sh setup\|kernel` | The guest side in a farmvm guest, below |
| `farmvm-build-test.sh` | Tests `farmvm-build.sh` against a stand-in for `farmvm.sh`, without a guest |

### In a farmvm guest (x86-64)

The chroot lives on the data disk (`/farm/sk`), so a new, empty disk only needs `setup` again. The script starts `serve.py` on 127.0.0.1 itself.

```sh
scripts/selfhost/stage.sh x86_64
scripts/farmvm.sh start --smp 8 --mem 24
scripts/selfhost/farmvm-build.sh setup
scripts/selfhost/farmvm-build.sh kernel 8 smp8-a   # clean build; log, kernel and times in selfhost-out/smp8-a/summary.txt
```

`OUT` sets the output directory and `SELFHOST_PORT` the port. A tag can be used once.

### By hand (any guest)

On the host: `stage.sh <arch>`, then `serve.py <stage> <out>`. In the guest, as root:

```sh
/usr/sbin/alpine-sysroot /sk busybox curl tar xz gcc musl-dev ca-certificates
mkdir -p /sk/proc /sk/dev /sk/build
mount -t proc proc /sk/proc && mount --bind /dev /sk/dev
chroot /sk /usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root \
    /bin/sh -c 'curl -fsS -o /build/g.sh http://<gateway>:8765/guest-build-kernel.sh &&
                sh /build/g.sh http://<gateway>:8765 2'
umount /sk/dev; umount /sk/proc
```

The chroot needs `/proc` and `/dev`: musl computes the program's `$ORIGIN` from `/proc/self/exe`, and without it `rustc` does not find `librustc_driver`.

To boot a kernel built in the guest, put it into the boot image's FAT partition: `mcopy -o -i leandros-limine-aarch64.img@@1M kernel-aarch64-guest ::/kernel.elf`. `build-all.sh` puts the host's kernel back.

### Resources

- **Memory and CPUs.** `LEANDROS_QEMU_MEM=8G` with 4 vCPUs is enough (the default is 4G).
- **Disk.** The build needs about 1.3 GB: the toolchain unpacks to 920 MB, the downloads take 160 MB, the chroot about 170 MB and the target directory about 250 MB. The root disk ships about 1.8 GB free; the farmvm data disk has room for more.

## The whole of LeandrOS, and scaling

Both run in a farmvm guest for hours; use a quiet machine.

```sh
LEANDROS_SELFHOST_FULL=1 scripts/selfhost/stage.sh x86_64
scripts/farmvm.sh start --smp 32 --mem 64
scripts/selfhost/farmvm-build.sh setup
scripts/selfhost/farmvm-build.sh full 32 full32-a     # guest-build-all.sh: the kernel, then build-all.sh --arch x86_64
scripts/selfhost/scaling.sh                           # kernel builds with 2, 4, 8, 16 and 32 CPUs, guest and host
```

`full` also stages the sibling checkouts (brush, crossterm, coreutils, bottom, doomgeneric) and gives cargo and rustc a stand-in that drops the `+toolchain` word, because the guest has no rustup. `build-all.sh` downloads crates and Alpine packages, so the guest needs the network. The log with the time of each phase comes back as `full-x86_64.log`. This build has not yet run to its end. `scaling.sh` writes `scaling.txt`: the median time of a clean kernel build in the guest and on the host per CPU count, and the guest's speedup over the smallest count. Compare only times of the same source and optimisation level.

## Kernel bugs the first build found

All are fixed; they show what a compiler toolchain exercises that the test suites did not.

| Bug | Symptom |
|---|---|
| `execve` cut argv and envp at 64 strings or 8 KiB, silently | `gcc` lost the tail of its link line, including `crtn.o`; every build script died with SIGILL. The limits are Linux's now (a quarter of the stack, 128 KiB per string, `E2BIG` beyond) |
| f2fs and tmpfs `getdents` cursors were entry ordinals | `rm -rf` skipped as many entries as it had removed: "Directory not empty". Cursors are slot positions now |
| `poll` treated any descriptor 0 as the console | `while read …; done < file` hung in busybox |
| `fchmodat` read a fourth argument that does not exist; `fchmodat2` was missing | GNU tar: "Cannot change mode" |
| SVE and SME access traps raised SIGSEGV instead of SIGILL (AArch64) | OpenSSL's capability probe in the static `cargo` died |

## Known gaps

- `lstat("/proc/self/exe")` gave `ENOENT` at the time of the first builds, while `readlink` and `stat` worked. Nothing in the build depends on it; it has not been checked again since.
