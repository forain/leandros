# AWS EC2

LeandrOS boots on AWS EC2 Nitro instances of both architectures from its own AMI: the EBS NVMe root
mounts read-write, the ENA network card comes up, `ec2init` fetches the SSH key and the host name from
the instance metadata, and SSH works. It has run on t3a and t4g (nano and micro), c6id.large and
c7gd.large instances. This page covers the image and AMI scripts, what a real run needs, the drivers'
behaviour on Nitro, and the performance baseline against Amazon Linux.

## Status

| Part | State |
|---|---|
| UEFI disk image, Limine | Works on x86_64 and aarch64 (Graviton) |
| EBS NVMe root | Works; EBS quirks applied |
| ENA network | Works with MSI-X on t3a and t4g. On c6id.large and c7gd.large it runs with polled completions |
| ENA low-latency queue (LLQ) | Written and tested against a mock device only: no instance type tried so far offers it |
| aarch64 interrupts | GICv3 with the ITS works on Graviton |
| First-boot setup (`ec2init`, IMDSv2) | Works ([userland/programs.md](../userland/programs.md)) |
| Guest clock | No drift against the host |
| Devices on PCI segments other than the first | Not scanned |

Only Nitro instance types work (`t3`, `t3a`, `m5`, `c6i`, `t4g`, `m7g`, ...). The Xen types (`t2`, `m4`,
`c4`) have neither NVMe nor ENA.

## Building the image

```bash
./scripts/build-all.sh --arch x86_64        # or aarch64
./scripts/ec2-image.sh x86_64               # -> build/ec2-x86_64.img
./scripts/ec2-image.sh aarch64              # -> build/ec2-aarch64.img
```

`ec2-image.sh <arch> [--out F] [--authorized-keys F | --no-keys]` uses `write-usb.sh --image --gpt`: a
raw GPT disk with a FAT32 ESP (Limine, unsigned, so Secure Boot must be off), the F2FS root, a 1 GiB
`/home` and a 64 MiB log partition. The file is sparse, about 8.5 GiB apparent.

The kernel command line is `root=PARTUUID=... nvme.rw=1 ec2=1`, with `console=ttyS0` on x86_64.

| Variable | Meaning |
|---|---|
| `LEANDROS_EC2_CMDLINE` | Replaces the arguments after `root=` |
| `LEANDROS_EC2_ROOT_GIB` | Size reserved for the root partition |
| `LEANDROS_EC2_HOME_GIB` | Size of `/home` (default 1) |

## Testing without AWS

QEMU has no ENA and no EBS, so the EC2-specific parts are tested separately:

| What | How |
|---|---|
| The ENA driver | Against a mock device: `drivers/ena-tests` |
| The image | As a plain NVMe disk under UEFI: `scripts/ec2-image-test.sh boot x86_64` (or `aarch64`), no other devices, up to `login:` |
| The AWS commands | A dry run compared with a recorded one: `scripts/ec2-image-test.sh dryrun`, `scripts/ec2bench/test-dryrun.sh`. No AWS call, no credentials |
| Nitro timing on x86_64 | Suite `nitrolevel`: a KVM guest with `-cpu host,level=0xd` (`LEANDROS_X86_KVM_LEVEL=0xd`), which hides the CPUID leaves with the TSC rate and has no PIT or HPET. The kernel must take the TSC rate from kvmclock and stay within 0.1 % of the host. Suite `nitrox86` covers the missing PIT |
| ACPI-only aarch64 boot | `a64acpitest.py` |
| The ITS | `a64itstest.py` |

## AMI flow

```bash
scripts/ec2-ami.sh --dry-run all x86_64     # prints every command, runs none, reads no credentials
LEANDROS_EC2_REAL=1 scripts/ec2-ami.sh --region eu-west-1 all x86_64
```

| Command | What it does |
|---|---|
| `upload` | `coldsnap upload`: the image becomes an EBS snapshot directly (no S3 bucket, no import role) |
| `register` | `aws ec2 register-image --boot-mode uefi --ena-support`, root device `/dev/xvda` |
| `all` | `upload` and `register` |
| `run` | Start an instance (IMDSv2 required). Default types `t3a.nano` and `t4g.nano` |
| `console` | `get-console-output` |
| `teardown` | Terminate the instance, deregister the image, delete the snapshot |

Options: `--region`, `--name`, `--image`, `--ami`, `--dry-run`. Everything the script creates is tagged
`Project=leandros-test`, and `teardown` touches only resources with that tag.

## What you must provide for a real run

A real run costs money on your account, so `ec2-ami.sh` refuses it without `LEANDROS_EC2_REAL=1`. You
need:

- AWS credentials for the AWS CLI that may write EBS snapshots (`ebs:StartSnapshot`,
  `PutSnapshotBlock`, `CompleteSnapshot`) and call `ec2:RegisterImage`, `RunInstances`,
  `TerminateInstances`, `DeregisterImage`, `DeleteSnapshot`, `GetConsoleOutput`.
- [coldsnap](https://github.com/awslabs/coldsnap) (`cargo install coldsnap`).
- A region, a key pair (`EC2_KEY_NAME`) and a security group that allows port 22 from your address
  only (`EC2_SG_ID`).
- A time limit, `EC2_MAX_MINUTES` (a whole number), for every launch. `ec2-ami.sh run` and
  `ec2-bench.sh up` start `scripts/ec2-watchdog.sh`, a separate process that terminates the instances
  when the time is over, also when the script was killed. It runs on the machine that started the
  instances: if that machine is switched off, nothing ends them. `teardown` and `down` stop it.

Without a working network an instance can be watched only through `get-console-output` or the EC2
serial console.

## ENA network driver and LLQ

`drivers/src/ena.rs` (PCI `1d0f:ec20`; the device logic is `ena_hw.rs`) brings up one transmit and one
receive queue and registers an `ethN` interface. `ENA` is a Kconfig tristate; the module unloads
cleanly.

- **Admin queue and events.** Commands go through the admin queue; the device sends a keep-alive event
  about once a second. A watchdog resets and re-initialises the device when keep-alives stop, an admin
  command times out or the device reports a fatal error.
- **Interrupts.** With MSI-X, vector 0 is for admin and events and vector 1 for the queue pair. The
  handler only wakes the network daemon; the daemon drains the ring, unmasks the vector and looks once
  more for frames that arrived meanwhile. The driver polls instead when MSI-X is missing or refused.
- **Low-latency queue.** If the device offers LLQ and BAR2 can be mapped, transmit descriptors and
  packet headers are written straight into device memory (mapped write-combining). Otherwise the
  descriptors stay in host memory. The boot log says `[ena] LLQ active: ...` or why not.
- **Queue creation on newer instance types.** c6id and c7gd refuse `CREATE_CQ` unless the host
  information was sent first *and* the queue is created in interrupt mode. When `CREATE_CQ` fails, the
  driver therefore retries with a ladder of variants (host information, interrupt mode bit, no LLQ,
  small rings) and keeps the one that works. On those types this ends with polled completions.
- The boot log prints the device's limits (`[ena] device limits: ...`) and `/proc/net/nic` shows
  `irq_mode`, `irqs_mgmt`, `irqs_io` and the LLQ state.

| Option | Effect |
|---|---|
| `ena.disable=1` | Do not touch the device |
| `ena.llq=0` | Descriptors in host memory |
| `ena.msix=0` | Polled completions |
| `ena.keepalive=0` | No reset when keep-alives stop |

**What is proven where.** Real instances proved the register layout, the admin queue, queue creation,
events and the data path. The LLQ entry layout has only been checked against the driver's own mock
device, which was written from the same reading of the public headers, so a misreading would pass
those tests.

## NVMe on EBS

The NVMe driver is described in [drivers.md](drivers.md#nvme). On EC2:

- Amazon EBS controllers get 48-bit DMA addresses and a 300 s command timeout.
- NVMe disks are read-only by default; the image passes `nvme.rw=1`, and the controller that holds the
  booted root is made writable anyway (`nvme.rw=0` prevents that).
- Disks have `/dev/disk/by-id/nvme-<model>_<serial>[-part<N>]` names (they can be opened, the
  directory cannot be listed), and sysfs shows `serial` and the EBS device name (`ebs_device`, for
  example `xvda`).

## Interrupts on Graviton

Graviton instances deliver MSI-X through a GICv3 ITS. The ITS that Nitro emulates accepts only a
two-level device table and offers only 128 LPIs; the kernel builds its tables that way (64 KiB pages,
as Linux does). At boot an ITS self-test sends one interrupt to itself. If it does not arrive, the ITS
is not used and all drivers poll (`[ITS] selftest failed: ITS not used`), because a driver that waits
for interrupts that never come makes the network a thousand times slower.

| Option | Effect |
|---|---|
| `gic.its=0` | No ITS |
| `gic.its.force=1` | Keep the ITS although the self-test failed |
| `its.diag2=1`, `its.lab=1`, `its.sweep=1` | Diagnostics that try delivery in stages and with many variants |

## Performance baseline

`scripts/ec2bench/` compares LeandrOS with Amazon Linux 2023 on the same instance type: one static
program (`ec2bench.c`) runs on both, repetitions alternate, and `aggregate.py` reports the median and
the interquartile range. The score is LeandrOS divided by AL2023 for throughput and the inverse for
times, so **below 1.0 means LeandrOS is behind**.

```bash
scripts/ec2bench/test-dryrun.sh                       # no credentials needed
LEANDROS_EC2_REAL=1 EC2_KEY_NAME=... EC2_KEY_FILE=... EC2_SG_ID=... EC2_MAX_MINUTES=45 \
  EC2_IMAGE=build/ec2-x86_64.img scripts/ec2bench/ec2-bench.sh --no-peer --type t3a.micro --reps 5 --arch x86_64 all
```

`ec2-bench.sh` commands: `build`, `up`, `run`, `report`, `down`, `all`. Options: `--arch`, `--type`,
`--reps`, `--spot`, `--no-peer` (network tests on loopback, no second instance), `--roles`, `--out`,
`--only micro,mem,net,blk` (single groups of rows, or `boot` for none), `--dry-run`. Write tests use an extra 8 GiB gp3 volume, never the root volume. After a run, call `down`
and check that its list of leftovers is empty.

The two tables below are the baseline of 6 December 2026. `scripts/perfab/perfab-report.py` reads them
for its EC2 column, so their headings and columns must keep their form. They were measured **before**
the NVMe queue pairs and interrupt completion, the vDSO clock, and later scheduler and system call
work. A later round has its own section below. Read them as the starting point: at that time memory
bandwidth, `mmap`, page faults (x86_64) and timer accuracy were level with Linux or better, and system
calls, process creation, context switches, the loopback network path and parallel disk I/O were
several times slower. The network rows are loopback inside the instance, not ENA.

### LeandrOS vs AL2023, t3a.micro (x86_64)

| boot (s) | to running | to ssh banner | to first command |
|---|---|---|---|
| al2023 (A) | 15.7 | 23.1 | 25.2 |
| leandros (L) | 16.1 | 22.2 | 24.1 |

| benchmark | metric | AL2023 median (IQR) | LeandrOS median (IQR) | score |
|---|---|---|---|---|
| blk_ebs/blk_randread_4k_j1 | clat_p50_us | 558.1 (558.0-560.2) | 629.5 (628.5-629.6) | 0.89 |
| blk_ebs/blk_randread_4k_j1 | iops | 2062 (2054-2063) | 1596 (1589-1596) | 0.77 |
| blk_ebs/blk_randread_4k_j16 | clat_p50_us | 5326 (5326-5327) | 10150 (10145-10169) | 0.52 |
| blk_ebs/blk_randread_4k_j16 | iops | 3748 (3748-3748) | 1574 (1572-1575) | 0.42 |
| blk_ebs/blk_randwrite_4k_j1 | iops | 1128 (1127-1130) | 1055 (1053-1055) | 0.94 |
| blk_ebs/blk_randwrite_4k_j16 | iops | 3748 (3748-3748) | 1048 (1047-1048) | 0.28 |
| blk_ebs/blk_seqread_128k_j4 | mb_per_s | 164.0 (164.0-164.0) | 120.5 (120.4-120.5) | 0.73 |
| blk_ebs/blk_seqwrite_128k_j4 | mb_per_s | 164.0 (164.0-164.0) | 64.1 (64.1-64.2) | 0.39 |
| clock_gettime_monotonic | ns_per_call | 33.9 (33.8-34.0) | 966.6 (966.3-971.8) | 0.04 |
| clock_gettime_syscall | ns_per_call | 371.1 (369.5-371.2) | 971.7 (966.9-977.1) | 0.38 |
| ctxsw_pipe_pinned | ns_per_switch | 4410 (4410-4425) | 29456 (29355-29500) | 0.15 |
| ctxsw_pipe_unpinned | ns_per_switch | 16143 (15790-16238) | 28197 (28191-28663) | 0.57 |
| fork_exec_wait | us_per_op | 293.1 (292.9-294.5) | 9806 (9806-9902) | 0.03 |
| fork_exit_wait | us_per_op | 156.8 (155.9-157.5) | 9807 (9749-9837) | 0.02 |
| futex_pingpong | ns_per_roundtrip | 17717 (15935-18647) | 28069 (27842-28099) | 0.63 |
| lo_tcp/tcp_rx_P1 | gbit_per_s | 19.4 (19.3-19.4) | 3.28 (3.28-3.29) | 0.17 |
| lo_tcp/tcp_tx_P1 | gbit_per_s | 19.6 (19.5-19.8) | 3.17 (3.15-3.17) | 0.16 |
| lo_tcp/tcp_tx_P4 | gbit_per_s | 33.1 (32.9-33.1) | 2.96 (2.95-2.96) | 0.09 |
| lo_tcprr/tcprr_64 | p50_us | 56.5 (56.5-56.7) | 118.3 (117.7-118.9) | 0.48 |
| lo_tcprr/tcprr_64 | p99_us | 72.6 (72.1-72.7) | 152.9 (151.7-154.3) | 0.47 |
| lo_udprr/udprr_64 | p50_us | 51.0 (50.9-51.0) | 164.6 (162.2-165.4) | 0.31 |
| lo_udprr/udprr_64 | p99_us | 66.4 (66.4-66.7) | 196.0 (195.8-196.2) | 0.34 |
| memcpy_65536k | gb_per_s | 6.55 (6.44-6.57) | 6.84 (6.83-6.86) | 1.04 |
| mmap_munmap_4k | ns_per_op | 4402 (4381-4411) | 4375 (4370-4379) | 1.01 |
| page_fault | ns_per_page | 2498 (2479-2506) | 1783 (1781-1795) | 1.40 |
| sleep_overshoot_1000us | p99_us | 95.2 (95.1-96.6) | 58.4 (57.7-63.7) | 1.63 |
| sleep_overshoot_50us | p50_us | 66.9 (66.8-66.9) | 32.4 (32.4-32.4) | 2.06 |
| stream_triad_1t | gb_per_s | 15.5 (15.4-15.5) | 15.9 (15.8-16.0) | 1.03 |
| stream_triad_2t | gb_per_s | 17.4 (17.4-17.5) | 17.7 (17.6-17.8) | 1.02 |
| syscall_getppid | ns_per_op | 239.1 (239.1-239.3) | 1146 (1145-1154) | 0.21 |
| udp_lo_rx/udp_rx | mpps | 0.14 (0.14-0.14) | 0.04 (0.04-0.04) | 0.31 |
| udp_lo_tx/udp_tx | mpps | 0.14 (0.14-0.14) | 0.20 (0.20-0.21) | 1.45 |

### LeandrOS vs AL2023, t4g.micro (aarch64)

| boot (s) | to running | to ssh banner | to first command |
|---|---|---|---|
| al2023 (A) | 11.8 | 20.9 | 23.0 |
| leandros (L) | 15.9 | 23.9 | 35.7 |

| benchmark | metric | AL2023 median (IQR) | LeandrOS median (IQR) | score |
|---|---|---|---|---|
| blk_ebs/blk_randread_4k_j1 | clat_p50_us | 546.1 (538.0-562.0) | 611.0 (610.1-614.1) | 0.89 |
| blk_ebs/blk_randread_4k_j1 | iops | 2055 (1883-2071) | 1606 (1598-1615) | 0.78 |
| blk_ebs/blk_randread_4k_j16 | clat_p50_us | 5316 (5314-5317) | 9884 (9861-9914) | 0.54 |
| blk_ebs/blk_randread_4k_j16 | iops | 3749 (3749-3749) | 1608 (1602-1614) | 0.43 |
| blk_ebs/blk_randwrite_4k_j1 | iops | 1126 (1124-1126) | 1067 (1066-1068) | 0.95 |
| blk_ebs/blk_randwrite_4k_j16 | iops | 3748 (3748-3748) | 1068 (1060-1068) | 0.28 |
| blk_ebs/blk_seqread_128k_j4 | mb_per_s | 164.0 (164.0-164.0) | 121.3 (121.3-121.3) | 0.74 |
| blk_ebs/blk_seqwrite_128k_j4 | mb_per_s | 164.0 (164.0-164.0) | 63.5 (63.5-63.5) | 0.39 |
| clock_gettime_monotonic | ns_per_call | 161.3 (161.2-175.2) | 1517 (1508-1532) | 0.11 |
| clock_gettime_syscall | ns_per_call | 172.8 (172.8-189.8) | 1479 (1462-1491) | 0.12 |
| ctxsw_pipe_pinned | ns_per_switch | 1407 (1406-1435) | 15654 (15455-15975) | 0.09 |
| ctxsw_pipe_unpinned | ns_per_switch | 9137 (5284-9446) | 16647 (16560-16723) | 0.55 |
| fork_exec_wait | us_per_op | 193.2 (173.8-194.1) | 9758 (9711-9854) | 0.02 |
| fork_exit_wait | us_per_op | 103.1 (84.8-108.4) | 9808 (9722-9869) | 0.01 |
| futex_pingpong | ns_per_roundtrip | 16482 (9571-17353) | 18169 (18042-19257) | 0.91 |
| lo_tcp/tcp_rx_P1 | gbit_per_s | 51.7 (50.9-52.3) | 4.64 (4.61-4.67) | 0.09 |
| lo_tcp/tcp_tx_P1 | gbit_per_s | 50.7 (50.5-51.0) | 2.81 (2.75-3.04) | 0.06 |
| lo_tcp/tcp_tx_P4 | gbit_per_s | 71.8 (69.3-74.7) | 4.20 (4.18-4.21) | 0.06 |
| lo_tcprr/tcprr_64 | p50_us | 30.2 (30.1-30.2) | 83.7 (83.5-83.8) | 0.36 |
| lo_tcprr/tcprr_64 | p99_us | 44.5 (44.4-46.5) | 115.2 (114.2-115.9) | 0.39 |
| lo_udprr/udprr_64 | p50_us | 26.9 (26.8-27.0) | 109.8 (108.2-110.0) | 0.24 |
| lo_udprr/udprr_64 | p99_us | 42.4 (41.5-42.7) | 142.4 (140.9-143.9) | 0.30 |
| memcpy_65536k | gb_per_s | 15.1 (14.9-15.2) | 15.2 (15.0-15.3) | 1.01 |
| mmap_munmap_4k | ns_per_op | 1998 (1988-2123) | 4771 (4755-4944) | 0.42 |
| page_fault | ns_per_page | 1082 (1080-1339) | 2227 (2196-2251) | 0.49 |
| sleep_overshoot_1000us | p99_us | 103.3 (99.0-112.8) | 53.7 (49.1-57.9) | 1.92 |
| sleep_overshoot_50us | p50_us | 59.8 (59.6-60.0) | 16.0 (15.9-16.1) | 3.74 |
| stream_triad_1t | gb_per_s | 23.1 (23.0-23.5) | 24.1 (23.9-24.3) | 1.05 |
| stream_triad_2t | gb_per_s | 44.5 (44.0-44.8) | 45.3 (44.4-46.3) | 1.02 |
| syscall_getppid | ns_per_op | 129.2 (128.8-130.2) | 1660 (1655-1708) | 0.08 |
| udp_lo_rx/udp_rx | mpps | 0.52 (0.51-0.52) | 0.04 (0.04-0.04) | 0.07 |
| udp_lo_tx/udp_tx | mpps | 0.52 (0.51-0.52) | 0.14 (0.14-0.15) | 0.27 |

### Round of 25 December 2026

Commit a4b7338d4, `--no-peer --reps 5`. Scores, except where a pair LeandrOS / AL2023 is given:

| | t3a.micro | t4g.micro | c6id.large | c7gd.large |
|---|---|---|---|---|
| EBS gp3, throughput of all six rows | 0.98-1.00 | 0.99-1.00 | 0.99-1.00 | 0.99-1.00 |
| EBS 4 KiB randread, 16 threads, p99 ms | 8.3 / 7.6 | 8.3 / 7.5 | 8.4 / 7.0 | 8.3 / 7.0 |
| EBS 4 KiB randwrite, 16 threads, p99 ms | 8.3 / 7.7 | 8.3 / 7.7 | 8.2 / 6.4 | 8.0 / 6.7 |
| Instance store, IOPS and MB/s | none | none | 0.87-1.04 | 0.95-1.04 |
| NVMe interrupts | MSI-X | MSI-X | MSI-X | MSI-X |
| ENA interrupts | MSI-X | MSI-X | polled | polled |
| Loopback TCP, 4 streams | 0.82 | 0.46-0.48 | 0.58-0.59 | 0.41-0.49 |
| Boot to ssh banner, s (one boot) | 15.9 / 21.7 | 12.2 / 14.0 | 15.9 / 12.1 | 9.8 / 11.5 |
| Boot to first ssh command, s (one boot) | 20.3 / 24.0 | 19.5 / 16.1 | 25.8 / 14.0 | 11.8 / 13.6 |

Three causes are open. The harness records what is needed to find them:

- **Disk tail at 16 threads:** both systems reach the volume's limit of about 3500 IOPS, LeandrOS with a longer
  tail. Run `--only blk` with images whose `LEANDROS_EC2_CMDLINE` adds `nvme.lat=1`, then also
  `nvme.irqaff=1 sched.kwakelocal=1`, then `nvme.lat=1 nvme.park=untimed`. `diag-L.txt` holds the histograms.
- **First ssh command:** run `--only boot` several times. `ssh-L.txt` lists every attempt with its error, and
  the `EC2INIT` lines in `boot-L.txt` say when the metadata answered and when the key was in place.
- **`memcpy` of 16 MiB on c6id.large** (score 0.64): run `--only mem`. The row `nothp_memcpy` is AL2023 without
  transparent huge pages, which LeandrOS does not have.

## Limitations

- LLQ is unproven on real hardware.
- ENA runs polled on c6id and c7gd.
- No ENA throughput figure between two instances exists yet.
- One transmit and one receive queue; no checksum or segmentation offload, no jumbo frames.

## Code and tests

- Drivers: `drivers/src/ena.rs`, `ena_hw.rs`, `nvme.rs`; `arch/aarch64/src/gic.rs` and the ITS code;
  `userland/ec2init/`.
- Scripts: `scripts/ec2-image.sh`, `ec2-image-test.sh`, `ec2-ami.sh`, `ec2-watchdog.sh`,
  `scripts/ec2bench/`.
- Tests: `drivers/ena-tests`, the suites `nitrolevel` and `nitrox86`, `a64acpitest.py`, `a64itstest.py`,
  `nvmeqtest.py`, and the dry runs above (part of the `hostunit` suite).

## See also

- [drivers.md](drivers.md): interrupts, NVMe, PCI
- [virtual-machines.md](virtual-machines.md): the QEMU machines used for the tests
- [servers/networking.md](../servers/networking.md): the network stack above ENA
