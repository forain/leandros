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
