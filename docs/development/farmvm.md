# farmvm: a LeandrOS KVM guest sized as a farm host

`scripts/farmvm.sh` boots the x86_64 build in a KVM guest with a chosen CPU
count and RAM, plus a large sparse f2fs data disk. It is farmhost stage 1
(design: `farmhost.md`, lane list item 1): the place where `qemuhost`,
`taskmax`, `selfbuild32` and `lockprof` run on the Linux desktop before
anything runs on bare metal.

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
- The prefix lives on the root fs because an absolute symlink on the non-root f2fs mount `/farm`
  is re-rooted at that volume (documented limitation of `resolve_path_ex`; `ln -s /usr/share/qemu
  /farm/x; ls /farm/x/` fails). Anything farm-side that keeps absolute symlinks on `/farm` will hit it.
- Copying images with `ssh ... 'cat > file'` is ~15 MB/s into the guest; two earlier attempts died
  after ~25-30 MB with "Connection closed by remote host" and then worked on retry (not reproduced).
