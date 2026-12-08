# perfab: local A/B performance harness (Linux vs LeandrOS)

`scripts/perfab/perfab.sh` boots two QEMU/KVM guests of identical shape on the development machine, runs the
SAME static `ec2bench` binary (`scripts/ec2bench/ec2bench.c`, the benchmark of the EC2 baseline in
`docs/hardware/aws-ec2.md`) in both, with the repetitions interleaved (L, A, L, A, ...), and prints a table
with median, IQR and score. No cloud, no cost. Every perf lane uses it for its before/after numbers.

* **A** = Linux: the Alpine edge `linux-virt` kernel (version in `$PERFAB_DIR/dl/versions.txt`) with a tiny
  initramfs: busybox-static as init, the NVMe/virtio-net modules, `ec2bench` and `perfab-guest.sh`. A busybox
  `nc -e sh` listener on guest port 7000 (host-forwarded) is how the host starts a repetition. No rootfs, no
  package manager; `prepare` downloads the two apks from the Alpine mirror once. Cmdline:
  `console=ttyS0 clocksource=tsc tsc=reliable` (see "Clock" below).
* **L** = LeandrOS: the x86_64 image of the checkout (`leandros-limine-x86_64.img` + `f2fs-data0/1`, built by
  `./scripts/build-all.sh --arch x86_64`), copied (reflink) into the run directory, its limine cmdline
  extended with `nvme.rw=1` (NVMe is read-only by default). Repetitions run over ssh as root with the
  `~/.ssh/leandros_remote` key (the key the image already imports).
* **Same shape**: q35 + KVM, `-cpu host`, 2 vCPUs (1 socket, 2 cores), 4 GiB, one NVMe controller backed by a
  4 GiB raw file in `$PERFAB_DIR` (default `/data/perfab`, XFS on a real disk; the harness refuses `/tmp`),
  `cache=none,aio=native`, one virtio-net (user mode), virtio-rng. L additionally has its three virtio-blk
  system disks.
* **Pinning**: `perfab-host.py pick` samples `/proc/stat` and takes the six least busy physical cores (the
  SMT sibling counts); each guest gets two cores for its two vCPU threads (1:1) and one for QEMU's other
  threads. `PERFAB_CPUS="a0 a1 aux l0 l1 aux"` overrides. Per repetition the harness appends the load
  average, the number of QEMU processes and the busy percentage of the pinned cores and their SMT siblings to
  `load.log`: other lanes and the farm run on the same machine, so read it before believing a number.

## Run

```bash
./scripts/build-all.sh --arch x86_64               # the tree under test (release)
scripts/perfab/perfab.sh all                       # prepare, up, run (5 reps), report, down
scripts/perfab/perfab.sh --reps 7 --groups "micro net" all

# step by step; one row or a few rows
scripts/perfab/perfab.sh prepare                   # build ec2bench (zig cc, musl), fetch Alpine, build initramfs
scripts/perfab/perfab.sh up                        # boot A and L, pin, push the binary; writes $PERFAB_DIR/runs/<stamp>/
scripts/perfab/perfab.sh --reps 5 --cases "clock syscall" run
scripts/perfab/perfab.sh report                    # table, also saved as runs/<stamp>/report.md
scripts/perfab/perfab.sh down
```

* `--groups`: `micro` (syscall, ctxsw, futex, fork/exec, mmap, mmapmt (N threads x mmap 64k+touch+munmap), clock, fault, sleepjitter, memcpy, stream),
  `net` (loopback tcp/udp/rr, udp tx/rx), `blk` (the NVMe scratch disk: 4k rand r/w at 1 and 16 jobs, 128k
  seq). `--cases` takes case names: `syscall ctxsw futex fork mmap mmapmt clock fault sleepjitter memcpy stream1
  stream2 lo_tcp lo_udprr lo_tcprr udp_lo_tx udp_lo_rx blk_nvme`.
* Test two builds against the same Linux: boot only one side with `--no-a` / `--no-l`, or use
  `PERFAB_REPO=<other checkout>` for L. Extra kernel words: `PERFAB_L_CMDLINE="nvme.msix=1"`,
  `PERFAB_A_CMDLINE=...`. Seconds per timed case: `NETSECS DISKSECS MICROSECS` (5 5 1).
* A full 5-repetition run takes about 20 minutes. `$RUN/raw.jsonl` has every sample, `meta.txt` the guests'
  `uname`, clocksource and devices, `guest-*.log` the guests' stderr, `L-serial.log` / `A-serial.log` the
  consoles.
* Output table: `score` is L/A for throughput and A/L for latency and time, so **below 1.00 means LeandrOS
  is behind Linux**; rows are sorted worst first. The `EC2 score` column is the same row in the
  t3a.micro table of `docs/hardware/aws-ec2.md`; `**!**` marks a row where the local and EC2 scores differ by
  more than 3x.

## Clock

The host's clocksource may be `hpet` (check `/sys/devices/system/clocksource/clocksource0/current_clocksource`);
then KVM's kvm-clock is not marked stable and a Linux guest on kvm-clock has no vDSO fast path
(`clock_gettime` ~370 ns). A therefore boots with `clocksource=tsc tsc=reliable`, which is what AL2023 used on
EC2 (vDSO, ~17 ns here). Do not drop it: it would make LeandrOS look better than it is.

## What it does not cover

* aarch64: perf numbers need KVM on an arm64 host (never TCG). The Pi 5 is the only such machine and is
  shared with trials, so there is no aarch64 mode yet; the harness is arch-neutral except for the QEMU line.
* Guest-to-host virtio-net throughput: QEMU's user-mode network measures slirp, not the guest. The network
  rows are loopback inside the guest, as in the EC2 baseline.
* Disk numbers include the host's NVMe and the XFS file below the emulated controller, identical for both
  guests; compare L with A, not with the EC2 numbers.
