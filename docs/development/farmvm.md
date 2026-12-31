# farmvm: a LeandrOS KVM guest sized as a farm host

`scripts/farmvm.sh` boots the x86-64 build in a KVM guest with a chosen CPU count and RAM, plus a large sparse f2fs data disk. It is where work that needs many CPUs or much disk runs on a Linux host before anything runs on bare metal: `taskmax`, lock profiling, [building the kernel inside LeandrOS](selfhost.md), and running the test harness itself inside LeandrOS. The guest boots and passes its own check at 32 CPUs and 64 GB; running heavy test suites inside it is still far too slow ([below](#running-runtests-inside-the-guest)).

## Use

```
./scripts/build-all.sh --arch x86_64          # the images the guest boots
scripts/farmvm.sh start                        # 8 CPUs, 24 GB, 1T data disk
scripts/farmvm.sh start --smp 32 --mem 64      # full size
scripts/farmvm.sh check                        # CPUs, memory, f2fs write and read back, dmesg warnings
scripts/farmvm.sh run <cmd...>                 # run in the guest (root, by key); also `ssh`
scripts/farmvm.sh status | stop | kill
```

| Option of `start` | Meaning |
|---|---|
| `--smp N` | CPUs (even; the guest sees N/2 cores with 2 threads) |
| `--mem GB` | RAM |
| `--data-size 1T` | Size of the data disk, only when the file is first created |
| `--dir` | Where the data disk and logs live (default `/data/farmvm`). Never a device: the script creates and opens one regular file there |
| `--port` | The host port forwarded to the guest's sshd |
| `--name` | A name, for several guests |

- **Data disk.** One sparse file `DIR/farm-data.img`, formatted on the host with `mkfs.f2fs -l farm` and attached as virtio-blk `vdd`. `start` mounts it at `/farm` and fails if it cannot. A fresh 1T volume costs about 120 MB on the host.
- **Network.** QEMU user mode, with the guest's sshd forwarded to `127.0.0.1:PORT`. The script never changes host networking. SSH uses a known-hosts file per VM (`DIR/known_hosts`), reset at every boot because the guest's host key is new each time.
- **Images.** The guest boots the images of the checkout the script lives in; the console log is `DIR/NAME.console.log`. `scripts/remote.py` works against it with `LEANDROS_REMOTE=qemu:farmvm`.
- **Measured (December 2026, KVM on a 16-core desktop):** at 8 CPUs with 24 GB and at 32 CPUs with 64 GB, ssh is up about 2 s after start, all CPUs are online, the kernel reserves under 100 MB, and shutdown takes about 4 s.

## Running runtests inside the guest

`scripts/farmhost/qemuhost-shard.sh` drives an AArch64 TCG `runtests.py` run inside the farmvm guest, with the guest's QEMU from Alpine edge:

```
scripts/farmvm.sh start
scripts/farmhost/qemuhost-shard.sh setup      # apk tools and the QEMU wrapper prefix
scripts/farmhost/qemuhost-shard.sh push       # scripts, configs and aarch64 images to /farm/tree (about 6 GB, 10 min)
scripts/farmhost/qemuhost-shard.sh run <tag> --suite regress --shards 1
scripts/farmhost/qemuhost-shard.sh pull <tag>
scripts/farmhost/qemuhost-shard.sh copytest  # 10 copies of 5 GiB: lost connections and wrong content, about an hour
```

`push` checks the SHA-256 of each image and tries up to three times. Suite `selfhostpre` (by name only, needs the network) checks in an ordinary guest that the build chroot compiles a program and that the packaged QEMU starts with `split-wx=on` and not without it.

What to know:

- **W^X and TCG.** LeandrOS refuses `PROT_WRITE|PROT_EXEC` (`mmap` and `mprotect` return `EINVAL`), and QEMU's default TCG code buffer is writable and executable: stock `qemu-system-aarch64 -accel tcg` dies with `qemu_mprotect__osdep: mprotect failed: Invalid argument`. The decision is to keep the kernel's policy and run QEMU with `-accel tcg,split-wx=on`, which maps one memfd twice (a writable view for the code generator, an executable view to run), so no mapping is ever both. `setup` installs a wrapper prefix (`/opt/qemuprefix`, used through `LEANDROS_QEMU_PREFIX`) that rewrites `-accel tcg`. A per-process opt-out from W^X was rejected. Python `ctypes` closures fail with `MemoryError` for the same reason; `runtests` does not use them.
- **Packages.** Alpine splits QEMU's devices into packages: `setup` adds `qemu-hw-display-virtio-gpu`, `-gpu-pci` and `qemu-hw-usb-host`. `apk add coreutils util-linux` reports "trying to overwrite" for files `leandros-base` already ships; apk skips them. Install the single subpackage `flock`, not all of util-linux. `set-image-cmdline.sh` needs `mtools`.
- **Images** must be built from the same checkout (`build-all.sh --arch aarch64`).
- **Copying** with `ssh … 'cat > file'` runs at about 15 MB/s into the guest.

### Limits

Nested TCG on KVM is about 1.5 times slower for simple tests, and short, CPU-light suites pass (`waitreap`, `job`, `futex`, `svc`, `devmem`, `cdev`, `faultvma`). Tests that are heavy on mmap or f2fs run 100 to 400 times slower than on the host and time out: `mmapfixrace` (1.9 s on the host, over 900 s in the guest), the `ostree` case of `f2fstest` (8.8 s against 1174 s), and `memtest5` (`late_leader_churn` fails). The cause is not found; the suspects are the guest's page cache and f2fs write-back on `/farm`, and the inner QEMU's split code buffer on a memfd. Raising timeouts is not the fix, and the full `regress` has not been run inside the guest. These numbers are of 14 December 2026 and were not taken again since.
