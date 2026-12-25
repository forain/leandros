# farmvm: a LeandrOS KVM guest sized as a farm host

`scripts/farmvm.sh` boots the x86_64 build in a KVM guest with a chosen CPU
count and RAM, plus a large sparse f2fs data disk. It is the place where `qemuhost`,
`taskmax`, `selfbuild32` and `lockprof` run on a Linux host before
anything runs on bare metal. The measurements below are of December 2026.

```
./scripts/build-all.sh --arch x86_64          # images the guest boots
scripts/farmvm.sh start                        # 8 CPUs, 24 GB, 1T data disk
scripts/farmvm.sh start --smp 32 --mem 64      # full size
scripts/farmvm.sh check                        # CPUs, memory, f2fs mount + write/read, dmesg warnings
scripts/farmvm.sh run <cmd...>                 # run in the guest (root, by key)
scripts/farmvm.sh status | stop | kill
```

Options of `start`: `--smp N` (even; the guest sees N/2 cores x 2 threads),
`--mem GB`, `--data-size 1T` (only when the file is first created), `--dir`
(default `/data/farmvm`), `--port` (ssh hostfwd), `--name` (several guests).

- Data disk: one sparse file `DIR/farm-data.img`, formatted on the host with
  `mkfs.f2fs -l farm` (default features, which the LeandrOS driver reads),
  attached as virtio-blk `vdd`. It is not mounted at boot: `check` mounts it
  on `/farm` (`mount -t f2fs /dev/vdd /farm`). A fresh 1T volume costs
  ~120 MB on the host and shows ~2.3 GB used in the guest.
- Networking: QEMU user-mode, guest sshd forwarded to `127.0.0.1:PORT`. No
  host bridge or tap is used (the desktop has none; its uplink is Wi-Fi), and
  the script never changes host networking.
- The guest boots the images of the checkout the script lives in; the console
  log is `DIR/NAME.console.log`. `scripts/remote.py` works against it with
  `LEANDROS_REMOTE=qemu:farmvm`.
- Never point `--dir` at a device; the script only creates and opens that one
  regular file.

## Measured 2026-12-08 (desktop 7950X, KVM, images of main f71bebfc)

| guest | ssh up | nproc / online | MemTotal | kernel reserve | f2fs /farm | shutdown |
|---|---|---|---|---|---|---|
| 8 CPU / 24 GB | ~2 s | 8 / 0-7 | 25070300 kB | ~93 MB | rw, 1T, write+sha256 readback ok | ~4 s |
| 32 CPU / 64 GB | ~2 s | 32 / 0-31 | 67009644 kB | ~97 MB | rw, 1T, write+sha256 readback ok | ~4 s |

At both sizes dmesg (cmdline lines dropped) showed no warning, panic or lockup;
only the known headless-VM gpu-env notices. Not yet exercised: load at 32 CPUs
(that is `taskmax`, `lockprof`, `selfbuild32`).

## Running runtests inside the guest (`qemuhost`)

`scripts/farmhost/qemuhost-shard.sh` drives an aarch64 TCG `runtests.py` run
inside the farmvm guest (guest QEMU = Alpine edge apk, nested TCG on KVM):

```
scripts/farmvm.sh start
scripts/farmhost/qemuhost-shard.sh setup      # apk tools + QEMU wrapper prefix
scripts/farmhost/qemuhost-shard.sh push       # .claude scripts configs + aarch64 images -> /farm/tree (~6 GB, ~10 min)
scripts/farmhost/qemuhost-shard.sh run <tag> --suite regress --shards 1
scripts/farmhost/qemuhost-shard.sh pull <tag>
```

Findings (2026-12-08):

- Tools (apk edge on the live root): python3 3.14.10, qemu-system-aarch64 11.1.4, bash 5.3.9,
  coreutils 9.11, flock/util-linux 2.42.4, procps (pgrep), zstd 1.6.0, rsync, tar, git, mtools
  (`set-image-cmdline.sh` needs `mcopy`), plus `qemu-hw-display-virtio-gpu`, `-gpu-pci`,
  `qemu-hw-usb-host` (Alpine splits the devices out; the default install lacks `virtio-gpu-pci`).
  `apk add coreutils util-linux ...` prints "8 errors ... trying to overwrite" for files that
  `leandros-base` already ships; apk skips them and everything else installs. Install the
  single util-linux subpackage `flock`, not all of util-linux.
- **W^X vs TCG.** LeandrOS rejects `PROT_WRITE|PROT_EXEC` (`mmap`/`mprotect` -> EINVAL), and QEMU's
  default TCG code buffer is RWX: stock `qemu-system-aarch64 -accel tcg` dies with
  `qemu_mprotect__osdep: mprotect failed: Invalid argument`. `-accel tcg,split-wx=on` works. The
  script installs a wrapper prefix (`/opt/qemuprefix`, used through `LEANDROS_QEMU_PREFIX`) that
  rewrites `-accel tcg`. (Python `ctypes` also fails with `MemoryError` for the same reason, libffi
  closures; runtests does not need it.)
- The prefix lives on the root fs. Once an absolute symlink on the non-root f2fs mount `/farm` was
  re-rooted at that volume by the old path walk (`ln -s /usr/share/qemu /farm/x; ls /farm/x/` failed).
  That walk is gone: what a link names is looked up in the mount table again (see
  [vfs.md](../servers/vfs.md)), so the limitation no longer holds. Not re-measured on the farm host;
  the prefix was left where it is.
- Copying images with `ssh ... 'cat > file'` is ~15 MB/s into the guest; two earlier attempts died
  after ~25-30 MB with "Connection closed by remote host" and then worked on retry (not reproduced).

### W^X decision for nested QEMU TCG (2026-12-14, lane qemuhost2)

Decision: keep the kernel's W^X policy unchanged and run guest QEMU with `-accel tcg,split-wx=on`
(the `/opt/qemuprefix` wrapper). It maps one memfd twice (RW view for the code generator, RX view
for execution), so no mapping is ever W+X, and no LeandrOS-side exemption is needed. Evidence: stock
`-accel tcg` dies with `qemu_mprotect__osdep: mprotect failed: Invalid argument`; with the wrapper
the nested aarch64 LeandrOS boots and runs `runtests` (memtest5 boots, tests execute). The alternative
considered, a libffi/ctypes path, is not relevant: only Python `ctypes` closures need W+X (they fail
with `MemoryError`), and runtests does not use them. Weakening W^X (a per-process opt-out) was rejected.

Other findings from the first in-guest runs:

- `farmvm.sh start` now mounts `/dev/vdd` at `/farm` itself and fails loudly if it cannot (before, `/farm` landed
  on the 6 GB root and filled it).
- Images must be built from the same checkout (`build-all.sh --arch aarch64`): stale images from
  an older tree took an EL1 sync fault at boot on both the host and the guest.
- SSH to the VM uses a per-VM known_hosts (`$DIR/known_hosts`, `StrictHostKeyChecking=accept-new`, reset at every
  boot because the guest host key is regenerated); `~/.ssh/known_hosts` is never touched.
- Timing: nested TCG-on-KVM is ~1.5x slower for the simple test and timing-sensitive tests degrade:
  `memtest5` passes on the normal farm (5/5, ~40 s each) but in the guest 1/5 (`late_leader_churn`
  fails at ~60 s, one run hit the 900 s timeout). Use a larger `--scale` or only non-timing suites
  until the guest QEMU gets more vCPUs/memory.

In-guest vs normal farm, same images (aarch64, one tag each; the host runs are the baseline):

| suite | host | in farmvm |
|---|---|---|
| waitreap + job + futex (6 cmds) | n/a | 6/6 ok, 52 s total |
| svc, devmem, cdev, faultvma | n/a | all ok (<1 s each) |
| memtest5 | 5/5 ok (~40 s each) | 1/5 (late_leader_churn x3, one 900 s timeout) |
| mmapfixrace | ok 1.9 s | timeout 900 s |
| ostree (f2fstest) | ok 8.8 s | timeout 1174 s |

**Open blocker: mmap/f2fs-heavy tests are 100x+ slower in-guest; under investigation.** (mmapfixrace 900 s timeout vs 1.9 s, ostree 1174 s vs 8.8 s, memtest5 late_leader_churn failing.) Short and CPU-light suites work; the heavy mmap/fs-churn tests hang or crawl (100-400x slower, not the
1.5x TCG cost), so the next step is to find why mmap/f2fs-heavy work under nested TCG stalls (guest
page-cache / `/farm` f2fs writeback, or the inner QEMU's memfd split-wx buffer), not to raise timeouts.
The full regress shard was not run: it would time out on those commands (15-20 min each).
