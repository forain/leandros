# AWS EC2

Status: **booted on real EC2, both architectures (2026-12-06, lane ec2real; t3a.nano x86_64 and t4g.nano
aarch64, us-east-1).** Proven on real instances: the UEFI disk image boots (Limine), the Amazon EBS NVMe root
mounts read-write (`Amazon Elastic Block Store`, 48-bit DMA / 300 s quirks applied, `xvda` name decoded), the
ENA device (`1d0f:ec20`, device version 0.10) comes up with MSI-X (x86_64), DHCP lease, IMDSv2 `ec2init`
(key for root and the login user, hostname `ip-<addr>`), ssh in, `nettest` 29/0 on x86_64, AENQ keep-alives
every second, no drift of the guest clock against the host over 60+ s on both architectures. The ENA
register, admin queue, CREATE_CQ/CREATE_SQ and AENQ layouts held; the first real run found two bugs (below).
Still open: LLQ (the t3a and t4g nano types do not offer it, see below), aarch64 ITS interrupt delivery on
Graviton (fixed with the indirect Device table, see "Graviton ITS investigation"), real EBS beyond the first
instance, and a driver for devices on PCI segments other than the first ECAM one (the kernel keeps every ACPI
MCFG record and enumerates the extra segments with `pci::scan_extra_segments()`, tested on QEMU `q35` with a
`pxb-pcie` root, but nothing binds a driver to them yet). Before the real run, the image and AMI tooling, ENA with LLQ
and MSI-X (mock device), Nitro x86_64 timing without a PIT (the `nitrox86` and `nitrolevel` suites), ACPI-only aarch64
boot (`a64acpitest`), aarch64 GICv3 ITS MSI/MSI-X and IMDSv2 first-boot setup (`ec2init`, see
[programs.md](../userland/programs.md#ec2init-ec2-first-boot)) were verified in QEMU or against a mock device only.

## Real-instance results and ENA findings (2026-12-06)

* `GET_FEATURE` answers are in the completion entry (`struct ena_admin_get_feat_resp`, the union at +8),
  not in a control buffer: the first boot read all zeros (max MTU 0, depth 2/2, MAC 00:00:00:00:00:00, no
  AENQ groups) because the driver and its mock both assumed a control buffer. Fixed in `ena_hw.rs`.
* The AENQ head doorbell must be written after `SET_FEATURE AENQ_CONFIG`
  (`ena_com_admin_aenq_enable` in Linux `drivers/net/ethernet/amazon/ena/ena_com.c`) and then counts from
  `q_depth`; written early the device posted no event, so every 6 s the keep-alive watchdog reset the device.
  Fixed; keep-alives now arrive (about 1 per second). `ena.keepalive=0` disables the reset, and a
  keep-alive timeout logs the raw AENQ words and registers (`aenq diag:`).
* Confirmed against the Linux headers (`ena_regs_defs.h`, `ena_admin_defs.h`, `ena_eth_io_defs.h`): all BAR0
  register offsets, the admin command and completion headers, CREATE_CQ / CREATE_SQ command and response
  fields, the AENQ entry and the device attribute and max-queue descriptors.
* Instance types: nano is enough on both architectures (the root is 8.5 GiB sparse; boot to login in
  about 10 s, ssh at about 15 s).
* LLQ: `GET_FEATURE LLQ` is refused on t3a.nano and t4g.nano (`LLQ not offered; host placement`), so the
  LLQ entry layouts are still unexercised on real hardware; they need a type that offers it (6th gen and
  newer x86, most Graviton sizes).
* aarch64 (t4g.nano): ACPI-only boot works (MCFG ECAM, PSCI over HVC, GICv3 + ITS found, PL011 console as
  seen in the get-console-output), ENA works polled. The ITS MSI-X vectors are allocated but
  `/proc/net/nic` `irqs_*` stay 0.

## Graviton ITS investigation (lane ec2its, 2026-12-06)

Symptom: on t4g.nano the ENA MSI-X vectors are programmed (LPIs 8192/8193, DeviceID 0x28 = RID of 00:05.0,
doorbell ITS+0x10040), every ITS command completes, but `/proc/interrupts` and `irqs_*` stay 0. Worse, the
driver believed MSI-X was active, so the network daemon slept up to its 1 s safety timer between polls:
**ping RTT 1000 ms, 50 KB/s download**.

What the real instance shows (boot log `[ITS]`/`[IORT]` lines, `/proc/net/nic msix_dbg`):

* GITS_TYPER 0x1ef71 is exactly the KVM vITS value (physical LPIs, 8-byte ITT entries, 16 ID bits, 16 DeviceID
  bits, PTA 0). The MADT lists one ITS (id 0); the IORT has one PCI root complex with an identity mapping
  0..0xFFFF straight to that ITS group (no SMMU hop), so DeviceID = RID is right. The parser now also follows
  one SMMU hop, picks the MADT ITS whose id matches the IORT ITS group and dumps the IORT at boot.
* GITS_BASER (64 KiB pages forced by the vITS, inner-shareable WB), CBASER, PROPBASER, PENDBASER all read back
  as written; GICR_CTLR.EnableLPIs reads 1, GICD_CTLR 0x52 (ARE_NS, EnableGrp1NS, DS), ICC_PMR 0xF8 (5 priority
  bits), IGRPEN1 1, RPR idle. The MSI-X table reads back the doorbell and EventID, vector unmasked, PBA clear.
* The boot-time **ITS selftest** (`INT` for a scratch DeviceID/EventID/LPI, observed both in ICC_HPPIR1_EL1 with
  the PPIs parked and as a real taken IRQ) never delivers on Graviton and always does on QEMU virt+ITS. The
  `its.lab` matrix (43 variants: DeviceID 0x28/0/0xFFFF, EventID 0/1, INV/INVALL/none, priority, collection 1,
  ITT size 4/7/10, MAPI, HPPIR and IRQ observation) delivers none; the `its.sweep` DeviceID sweep
  (DeviceIDs 0..0x7FF, EventID 0/1, one LPI each) sees nothing from the ENA either. So this is not the DeviceID,
  the doorbell address, cache maintenance or the ENA: no LPI reaches the guest CPU interface at all with this
  programming. Root cause still open; the next experiment is booting Amazon Linux 2023 arm64 on a t4g and
  comparing its ITS register programming and `/proc/interrupts` with ours.

Result of the fix that is in: a failed selftest turns the ITS off (`[ITS] selftest failed: ITS not used`), so
ENA and NVMe poll (`irq_mode: polled`). t4g.nano, same AMI otherwise: ping to 8.8.8.8 1000 ms -> 1-2 ms,
HTTPS download of a 2.5 MB file 50 KB/s -> 43-54 MB/s, nettest 29 passed 0 failed. A two-instance iperf was
not possible: the test security group only admits ssh from the operator address (the restricted IAM user
cannot add a self-referencing rule).

Knobs: `gic.its=0` (no ITS), `gic.its.force=1` (keep the ITS although the selftest fails), `its.lab=1` and
`its.sweep=1` (diagnostics, off by default; the ITS is still turned off afterwards when the selftest
failed). `a64itstest.py` checks the selftest, the sweep and net/NVMe MSI-X on QEMU.

### Staged experiment `its.diag2=1` (lane ec2its2, 2026-12-06)

One boot runs every hypothesis and prints one line per stage:
`ITS diag2 C0|S1|S2|S3|S4: delivered|NO`, after an S0 dump (`[ITS2] S0 ...`: GITS_IIDR, GITS_TYPER, GICD_IIDR,
GICD_TYPER/TYPER2 and, for both redistributors, IIDR, TYPER, CTLR, PROPBASER, PENDBASER, WAKER, read before any
ITS or GICR write of ours). C0 pends the last SPI through GICD_ISPENDR (non-ITS delivery control); S1 is the
baseline selftest; S2 writes PROPBASER with IDbits = GICD_TYPER.IDbits (15) through RD1 (its LPIs still off), reads
both redistributors back (`global=` says whether RD0 followed) and reruns the selftest on RD0 with the 64 KiB
table; S3 enables RD1 in the Linux order (ITS already on, own pending table + PTZ, EnableLPIs, then MAPC ICID 1 +
INVALL + SYNC) with the first AP observing ICC_HPPIR1_EL1; S4 re-maps collection 0 with INVALL once both
redistributors are LPI-enabled and reruns the selftest. The ITS stays on while diagnostics run; the usual gate
turns it off afterwards when the baseline failed. QEMU virt+ITS (TCG): every stage delivers (S2 reports
`PROPBASER is per redistributor` there, so IDbits 15 is only proven on RD1 by S3). `a64itstest.py` boot 2 checks
the five lines. 
Real t4g.nano result (2 boots, IAM v7 allows `coldsnap upload --tag`, now used by `ec2-ami.sh`): **C0 delivered, S1..S4 all NO**.
S0: GITS_IIDR 0x4b00043b, GICD_IIDR 0x4b00143b (product 0x4b, not the KVM vITS product), GICD_TYPER 0x7a3003
(IDbits 15, LPIs supported, **num_LPIs field 6 = only 128 LPIs, INTID 8192..8319**), both redistributors read
PROPBASER = PENDBASER = 0x580 before our writes (hypervisor leftovers, CTLR 0). S2: RD1's PROPBASER write is global (RD0
followed). So IDbits 15, Linux order, MAPC+INVALL, per-AP enable and an in-range LPI (the code now honours
num_LPIs, `usable LPIs=0x80`) all still fail; this ruled out H1/H2/H3.
Positive control, Amazon Linux 2023 6.18 arm64 on t4g.nano: ENA and NVMe MSI-X work, per-CPU counts rise
(`ITS-PCI-MSIX`). Its dmesg: `ITS@0x10080000: allocated 8192 Devices (indirect, esz 8, psz 64K, shr 1)`, `allocated
8192 Interrupt Collections (flat, esz 8, psz 64K)`, `GICv3: using LPI property table`, `ITS: Using hypervisor restricted
LPI range [128]`, per-CPU pending tables. The remaining differences to ours are the flat 512 KiB device table
(Linux: indirect), 4 KiB command queue (Linux 64 KiB), selftest DeviceID 0xFFFF (not a real device; the lab's
0x28 also failed) and cache/shareability details: next steps, all in one boot with `its.diag2`-style stages.

### Graviton ITS fixed (lane ec2its3, 2026-12-06)

Implemented the three remaining differences to Linux from the AL2023 control: a two-level Device table
(`GITS_BASER.Indirect` probed by writing the bit; L1 entries 8 bytes with valid bit 63, one 64 KiB L2 page per
`psz/esz` DeviceIDs, allocated in `cmd_mapd` before the MAPD), 64 KiB BASER pages requested first (Linux order,
read back what stuck), a 64 KiB flat collection table, a 64 KiB command queue, and a selftest on DeviceID 0x28.
Real t4g.nano (one launch, `its.diag2=1`): BASER0 `indirect=1 psz=64K`, CBASER size 16 pages; selftest
`LPI delivered`, `ITS diag2 C0 S1 S2 S3 S4: delivered`. The ITS stays on: ENA MSI-X shows `ITS-MSI` counts rising in
/proc/interrupts, ping 8.8.8.8 1 ms, nettest 29 passed 0 failed. The root cause was therefore the flat 512 KiB
device table (the emulated ITS on Nitro does not take it); command queue size and DeviceID were not individually
isolated. QEMU virt+ITS (TCG): a64itstest 15/15 with the indirect table.

## Building the image

```bash
./scripts/build-all.sh --arch x86_64        # or aarch64
./scripts/ec2-image.sh x86_64               # -> build/ec2-x86_64.img
./scripts/ec2-image.sh aarch64              # -> build/ec2-aarch64.img
```

`ec2-image.sh` wraps `write-usb.sh --image --gpt`: a raw GPT disk with a FAT32 ESP
(`EFI/BOOT/BOOTX64.EFI` or `BOOTAA64.EFI`, Limine revision 6 or newer, unsigned: Secure Boot stays
off), the f2fs root, a 1 GiB `/home` and a 64 MiB log partition. The image file is sparse, about
8.5 GiB apparent. The kernel command line is `root=PARTUUID=... nvme.rw=1 console=ttyS0 ec2=1` on
x86_64 and `root=PARTUUID=... nvme.rw=1 ec2=1` on aarch64 (`nvme.rw=1` makes the EBS root writable;
NVMe is read-only by default; the controller holding the booted root is also made writable automatically on Amazon EBS controllers, `nvme.rw=0` opts out). Amazon EBS NVMe quirks are applied (48-bit DMA, 300 s I/O stall cap); disks appear as `/dev/disk/by-id/nvme-<model>_<serial>[_<nsid>][-part<N>]` (direct opens only, no directory listing) and expose `serial` / `ebs_device` in sysfs. Override with `LEANDROS_EC2_CMDLINE`, `LEANDROS_EC2_ROOT_GIB`,
`LEANDROS_EC2_HOME_GIB`; `--authorized-keys F` bakes an SSH key into the ESP.

## Testing without AWS

There is no QEMU model of ENA or of the EBS NVMe model string, so the EC2-specific pieces are exercised in parts: the ENA driver against a mock device (`drivers/ena-tests`), the image
as a plain NVMe disk under OVMF/AAVMF (below), the AWS commands as a golden dry run, and the timing of a Nitro guest with the suite `nitrolevel` (`runtests --suite nitrolevel`): an x86_64 KVM
guest started with `-cpu host,level=0xd` (`LEANDROS_X86_KVM_LEVEL=0xd`), which hides CPUID leaves `0x15` and `0x16` and has no PIT or HPET as on Nitro, must take its TSC rate from kvmclock and keep the
clock within 0.1 % of the host (`nitrox86` covers PIT-absent detection and APIC timer calibration).

```bash
scripts/ec2-image-test.sh dryrun        # golden test of every aws/coldsnap command; no AWS call
scripts/ec2-image-test.sh boot x86_64   # q35 + OVMF, NVMe only, no VGA/default devices, to "login:"
scripts/ec2-image-test.sh boot aarch64  # virt + AAVMF, NVMe only
```

## AMI flow

```bash
scripts/ec2-ami.sh --dry-run all x86_64     # prints every command, runs none, reads no credentials
LEANDROS_EC2_REAL=1 scripts/ec2-ami.sh --region eu-west-1 all x86_64
```

Steps: `coldsnap upload` (EBS direct APIs, so no S3 bucket and no `vmimport` role) then
`aws ec2 register-image --boot-mode uefi --ena-support --architecture x86_64|arm64
--root-device-name /dev/xvda --block-device-mappings ...`. Further commands: `run` (spot
instance, IMDSv2 required, needs `EC2_MAX_MINUTES`, `EC2_KEY_NAME`, `EC2_SG_ID`), `console`
(`get-console-output`) and `teardown` (terminate, deregister, delete snapshot).
Instance types must be Nitro (`t3`, `m5`, `c6i`, `t4g`, `m7g`...); `t2`/`m4`/`c4` are Xen and
use neither NVMe nor ENA.

Everything `ec2-ami.sh` creates (snapshot, image, instance, volumes, spot request) is tagged
`Project=leandros-test`, and `teardown` only touches resources carrying that tag (the account may hold
unrelated instances and images). The default instance types are `t3a.nano` / `t4g.nano`.

## What you must provide for a real run

A real run spends money on your account, so `ec2-ami.sh` refuses it unless `LEANDROS_EC2_REAL=1`.
You provide:

* AWS credentials for the AWS CLI (profile or environment) with `ebs:*` snapshot-write
  (`StartSnapshot`, `PutSnapshotBlock`, `CompleteSnapshot`), `ec2:RegisterImage`, `ec2:RunInstances`,
  `ec2:TerminateInstances`, `ec2:DeregisterImage`, `ec2:DeleteSnapshot`, `ec2:GetConsoleOutput`.
* [coldsnap](https://github.com/awslabs/coldsnap) installed (`cargo install coldsnap`).
* A region, an EC2 key pair (`EC2_KEY_NAME`) and a security group allowing 22/tcp from your IP
  only (`EC2_SG_ID`).
* A time cap (`EC2_MAX_MINUTES`, a whole number of minutes) for any instance launch. `ec2-ami.sh run` and `ec2-bench.sh up`
  start `scripts/ec2-watchdog.sh`, a process of its own that ends the instances with `terminate-instances` when the time
  is over, also when the script was killed; `teardown` and `down` stop it. It runs on the machine that started the
  instances: if that machine is off, nothing ends them, so check the console and run `down` by hand.

## ENA network driver and LLQ

The ENA driver (`drivers/src/ena.rs`, core in `ena_hw.rs`; `ENA` is a Kconfig tristate, so it builds in or as a module, and the module unloads cleanly with its queues, DMA and MSI-X torn down) brings up one TX and one RX
queue pair. If the device offers the **low-latency queue** (`GET_FEATURE LLQ`) and BAR2 maps, TX
uses device placement: each frame is one 128-byte entry (two descriptors, then up to 96 bytes of
header) written to BAR2, mapped write-combining (x86_64 PAT WC, aarch64 Normal-NC), followed by a
write barrier (`sfence` / `dsb st`) and the SQ doorbell; the rest of the frame is read from host
memory. Entry size falls back to 256 or 192 bytes per the caps. If the device has no LLQ caps, no
usable layout, no BAR2, refuses the device-placement queue, or the cmdline has `ena.llq=0`, TX uses
host placement. The boot log prints `[ena] LLQ active: ...` or the reason it is not used; the same
facts are in `/proc/net/nic`.

**Interrupts (MSI-X).** On x86_64 the driver programs two MSI-X entries: entry 0 carries the
admin/AENQ interrupt, entry 1 the IO queue pair (both CQs are created with `interrupt_mode_enabled`
and that vector). The ISR only counts and wakes the network daemon; the device masks the vector after
firing, and the daemon's `rx_rearm` unmasks it through the CQ's interrupt-unmask register (bit 30)
after draining the ring, then re-checks for frames that slipped in (NAPI style). Polling remains the
fallback: `ena.msix=0`, no MSI-X capability or fewer than two entries, the device refusing an
interrupt-mode CQ or giving no unmask register (the bring-up is redone polled), and aarch64 where the GICv3 ITS
is unavailable (`MsixTable::enable` returns `Unsupported`). With the ITS (lane a64its, verified on
QEMU TCG only) the same code takes the vectors as LPIs, subject to the driver's own gate. The boot log prints `[ena] MSI-X active: ...` or `polled completions (...)`;
`/proc/net/nic` shows `irq_mode`, `irqs_mgmt` and `irqs_io`. Verified on the mock only, like the rest
of the driver (`drivers/ena-tests`: vector assignment, unmask doorbells, completion-driven wakeups,
10k-frame loopback without a lost wakeup, both fallbacks, reset recovery).

**NVMe queueing and interrupts.** The NVMe driver (`drivers/src/nvme.rs`) keeps many commands in flight.
Every controller gets up to four I/O queue pairs (`nvme.queues=N`), as many as it offers; a request runs
on the queue of the CPU it was made on. Each queue has 32 command slots: the slot index is the command
id, each slot owns a 64 KiB bounce buffer and its PRP list, and a completion table is filled by whoever
reaps the CQ first (a waiting thread, or the MSI-X handler), so commands finish in any order. A request
larger than 64 KiB splits into commands that are queued together under one doorbell; `submit_batch`
(trait `BlockDevice`, `blkdev::raw_read_batch`) queues several requests the same way. Queue-full is
backpressure: a thread with no free slot parks until one frees. Completion is interrupt-driven wherever
the platform has MSI-X (x86_64, and aarch64 with the GICv3 ITS): vector 0 serves the admin queue, vectors
1.. the I/O CQs (they share when the table is small); the first 200 us of a command still spin, a
sleeping waiter parks on its own slot, and a 2 ms safety wake re-checks the CQ so a lost interrupt cannot
hang I/O. `nvme.msix=0` forces polling (the fallback when there is no MSI-X). `nvme.serial=1` goes back to
one request at a time per controller (A/B baseline, escape hatch).

Correctness: a Flush is queued after every write the caller already saw complete (a write in flight
on another queue is unordered, as on Linux); `write_sectors_fua` sets Force Unit Access when the
controller has a volatile write cache. A command that gets no completion for the I/O timeout (30 s,
300 s on Amazon) is aborted with the NVMe Abort command; if it still does not complete within 10 s, or
the controller reports a fatal status, the controller is reset: new commands wait, CC.EN drops, every
command in flight is thrown away and its owner resubmits it after the queues are re-created (three
resets per command, then EIO). The boot log shows `N I/O queue pair(s) created` and the power-off
statistics print `most commands in flight on a queue`, per-queue interrupt counts and the number of
resets. Tests: `python3 .claude/skills/run-leandros/nvmeqtest.py` (QEMU `-device nvme`, both arches:
tagged parallel verify, IOPS at 1/4/16 threads with the serial and polled variants, and a
timeout/abort/reset-with-I/O-in-flight boot on a 2-IOPS disk; `userland/nvmebench` is the in-guest
fio-like tool, `nvmebench DEV -t 16 -m read`); `nvmemsixtest.py` still covers the interrupt path.

**Caveat: only the non-LLQ path is proven on real hardware.** There is no QEMU ENA model. The register, admin command,
descriptor and LLQ entry layouts (including the meta descriptor, the header-length field and the
SET_FEATURE LLQ body) were written from memory of the public Linux/DPDK ENA headers, and the mock
device in `drivers/ena-tests` encodes the same reading, so a misreading passes the tests. The first real
instance (2026-12-06) proved the register, admin and queue-creation layouts (see above) after two fixes;
the LLQ entry layout and the SET_FEATURE LLQ body are still unchecked.

Without a working ENA an instance has no network: use `get-console-output` or the EC2 Serial
Console to observe it.


## Performance baseline: AL2023 vs LeandrOS (lane ec2bench, 2026-12-06)

Harness: `scripts/ec2bench/` (`ec2bench.c`: one static musl binary, identical on both OSes, built with
`zig cc -target <arch>-linux-musl`; `ec2-bench.sh`: launch, boot probe, push, interleaved reps, report,
teardown; `aggregate.py`: median and IQR per metric, score = LeandrOS/AL2023 for throughput and
AL2023/LeandrOS for latency/time, so below 1.0 means LeandrOS is behind; `test-dryrun.sh`: golden of every
aws/ssh command, no AWS call). Raw JSON lines: `artifacts/ec2perf/20261206-<type>/`.

```bash
scripts/ec2bench/test-dryrun.sh                       # golden, no credentials
LEANDROS_EC2_REAL=1 EC2_KEY_NAME=... EC2_KEY_FILE=... EC2_SG_ID=... EC2_MAX_MINUTES=45 \
  EC2_IMAGE=build/ec2-x86_64.img scripts/ec2bench/ec2-bench.sh --no-peer --type t3a.micro --reps 5 --arch x86_64 all
```

### Next measurement: disks, interrupts and network on the current main

Not run yet: it needs the account owner's consent. The code since the baseline (I/O queue pairs, MSI-X completion, shadow
doorbells, ENA fixes) has numbers from virtual machines only.

1. Images from the main under test: `scripts/ec2-image.sh x86_64`, `scripts/ec2-image.sh aarch64`; `scripts/ec2bench/test-dryrun.sh` must pass.
2. The command above for `t3a.micro` (x86_64) and `t4g.micro` (aarch64), then `c6id.large` and `c7gd.large` (instance store
   and an LLQ-capable network card; the network of these two did not come up on 2026-12-06). `all` also takes everything down.
3. During `run`, on each LeandrOS instance, before and after the disk rows: `cat /proc/interrupts /proc/nvme`. Expected:
   the `irq` count of the NVMe queues rises on both architectures. A count that stays 0 means polling.
4. Compare `report` with the tables below (same types only).
5. `ec2-bench.sh down`, then check that its list of leftovers is empty.

`EC2_MAX_MINUTES` ends the AL2023 instances by itself (a `shutdown` in their user data) and, through `scripts/ec2-watchdog.sh`,
all three instances from the machine that ran `up` (also when the script is killed, not when that machine is switched off).
Still watch the session, and run `down` by hand at the end.

Method: same instance type, same AZ, same session; LeandrOS (the `lane/ec2real` f038d67af images: x86_64
build 15:03, aarch64 build 15:37 that day) and the latest AL2023 AMI (kernel 6.18.65-130.183.amzn2023,
clocksource `tsc` on x86_64 and `arch_sys_counter` on aarch64, ENA driver 2.17.4g) booted side by side;
one SSH-driven suite per OS, repetitions interleaved (L, A, L, A, ...). The root EBS volume is never
written: write tests run on an 8 GiB scratch gp3 volume (and the instance-store disk where present),
verified by size before every write test. On-demand instances; the AL2023-only c6id/c7gd reference runs
were spot. Spend for the whole lane: about $0.5 (4 + 4 short on-demand micro/large instance sessions,
snapshots, public IPv4; Cost Explorer lags about 24 h, so this is an estimate from run times).

**What could not be measured, and why (needs a decision):**

* **LeandrOS on c6id.large and c7gd.large has no network.** The ENA bring-up fails on both types, on both
  architectures: `[ena] bring-up failed: Admin { opcode: 3, status: 6 }` (CREATE_CQ, `UNKNOWN_ERROR`),
  right after `found 1d0f:ec20`; so no DHCP, no IMDS key, no SSH. The same images boot and work on t3a/t4g nano and micro. This is a 6th-gen/Graviton3 device
  difference (LLQ-capable types) and is the first thing lane L7 (enallq) must fix before any .large
  comparison exists.
  **Lane ec2enalarge (2026-12-06, host-side fix, real-EC2 proof pending):** status 6 is `UNKNOWN_ERROR`
  (completion statuses: 1 resource allocation, 2 bad opcode, 3 unsupported opcode, 4 malformed request,
  5 illegal parameter, 6 unknown, 7 resource busy), so the device gives no reason. Audit of the CREATE_CQ
  command against the Linux field layout (`cq_caps_1` bit 5 interrupt mode, `cq_caps_2` entry size in
  words, depth, MSI-X vector, address low/high) found it correct; the one deviation from Linux was the
  ring depth: it was bounded by the device's max SQ depth only, Linux takes the minimum of the SQ and CQ
  limits (`max_tx_cq_depth`/`max_rx_cq_depth` of `MAX_QUEUES_EXT`), and a device with a smaller CQ limit
  would refuse a deeper CQ. That is now fixed, and a limit of 0 means "not reported". Because the real
  cause is unproven, `init` also walks a CREATE_CQ compatibility ladder when the device answers CREATE_CQ
  with an error (each step is a full reset + re-init; a working step sticks across watchdog resets): 1 adds
  `SET_FEATURE HOST_ATTR_CONFIG` (host info, as Linux sends before queues), 2 also sets the interrupt-mode
  bit with a vector even when polled (Linux always sets it), 3 also skips LLQ (host placement), 4 also
  uses small rings (32/64) and polled CQs. The console now logs `DEVICE_ATTRIBUTES` and `MAX_QUEUES` raw
  words, the LLQ feature words, every failing CREATE_CQ command and one `device limits:` line (SQ/CQ
  counts, max CQ and ring depth, max header, LLQ state, ladder step used). Host tests
  (`drivers/ena-tests`, 55 pass) model devices that refuse CREATE_CQ for each of those reasons.
  **Real result (2026-12-06, c6id.large x86_64 and c7gd.large aarch64, us-east-1, spot, 4 launches
  incl. 2 diagnostic ones):** the CQ depth was NOT the cause. Both types answer the same limits: SQs and
  CQs 2 tx / 2 rx, max SQ and CQ depth 1024, max header 128, per-packet descriptors 17 tx / 12 rx, max MTU
  9216, 48-bit DMA, device v0.10, and **LLQ is not offered** (feature bit 4 absent from the supported
  features word), so no LLQ layout is exercised on these types either. CREATE_CQ (8-byte TX CQ entries,
  depth 128 or 32, polled, with or without host info, with real MSI-X) stays at status 6 UNTIL BOTH the
  host info is set (`SET_FEATURE HOST_ATTR_CONFIG`; payload order `os_info_ba`, `debug_ba`,
  `debug_area_size`; the first attempt with the two addresses swapped was refused with status 5) AND the
  interrupt-mode bit is set with a vector: that is ladder step 2, and it brings ENA up on both types.
  What is still open: which of the two alone is enough (step 1, host info + polled, failed with a valid
  host info; host info + real MSI-X was never tried because the interrupt attempt ran before it, so the
  next change should try host info first then MSI-X mode, which would restore interrupt-driven
  completions; today the type runs polled).
  Results with the fixed images (ladder step 2): ENA up, DHCP, ec2init key, ssh as root and leandro;
  **nettest 29/0** as root on both types (27/0 as the unprivileged user); ICMP RTT to an Internet host
  (1.1.1.1) 2-3 ms on both, to the VPC DNS address the ping times out (no reply from it); a 200 MB
  `ssh root@... head -c` stream to the desktop took 115 s (1.7 MB/s) on c6id, which is the desktop
  uplink and ssh cost, not an ENA limit (no wget/curl in the image, so no HTTP download; a proper
  throughput number needs the peer path of `ec2-bench.sh`). Console lines for the next lanes:
  `[ena] DEVICE_ATTRIBUTES`, `[ena] MAX_QUEUES`, `[ena] device limits: ...` and the failing CREATE_CQ
  commands with the ladder steps. NVMe works on those types (EBS root, EBS data volume and the 110 GiB instance store
  all enumerate and become ready).
* **No inter-instance network numbers (B2-B4 against a peer).** The `leandros-ec2-test` IAM user cannot
  create a placement group (`ec2:CreateTags` on `placement-group` is not allowed at creation) and cannot
  edit security groups (`AuthorizeSecurityGroupIngress` denied), and the only security group allows port 22
  from the desktop. A self-referencing all-traffic rule on that group (one `authorize-security-group-ingress
  --source-group` by an admin) plus `CreateTags` for `ec2:CreateAction=CreatePlacementGroup` would unlock
  `ec2-bench.sh` without `--no-peer` (the peer path is implemented and dry-run tested, not run). Until then
  the network rows are **loopback on the SUT** (`lo_*`): they measure the TCP/UDP stack and the scheduler
  and syscall path, not ENA.
* Single boot sample per OS per type (no repetition of B1).

Caveats on individual rows: `memcpy_4k` of LeandrOS is dominated by its 1 us `clock_gettime` (one clock
read per eight 4 KiB copies); read it as a clock cost, not memory speed. The c6id/c7gd AL2023 runs have 3
repetitions and no `memcpy` (the first build of that case was optimised away; fixed afterwards). The
aarch64 micro run has 3 complete AL2023 repetitions and 4 LeandrOS ones (the AL2023 instance hit its
45 minute shutdown cap). T instances ran in the default unlimited credit mode: CPU is not throttled, but
numbers are not those of a non-burstable type.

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

### AL2023 reference only, c6id.large (x86_64), 3 reps; LeandrOS has no network on this type (see above)

| boot (s) | to running | to ssh banner  |
|---|---|--- |
| al2023 (A) | 6.6 | 14.3  |
| leandros (L) | 6.9 | -1.0  |
 |
| benchmark | metric | AL2023 median (IQR)  |
|---|---|--- |
| blk_ebs/blk_randread_4k_j1 | clat_p50_us | 540.6 (540.1-545.0)  |
| blk_ebs/blk_randread_4k_j1 | iops | 1986 (1872-1987)  |
| blk_ebs/blk_randread_4k_j16 | clat_p50_us | 5329 (5329-5330)  |
| blk_ebs/blk_randread_4k_j16 | iops | 3499 (3499-3499)  |
| blk_ebs/blk_randwrite_4k_j1 | iops | 1152 (1152-1162)  |
| blk_ebs/blk_randwrite_4k_j16 | iops | 3499 (3499-3499)  |
| blk_ebs/blk_seqread_128k_j4 | mb_per_s | 153.0 (153.0-153.0)  |
| blk_ebs/blk_seqwrite_128k_j4 | mb_per_s | 153.0 (153.0-153.0)  |
| blk_nvme/blk_randread_4k_j1 | clat_p50_us | 75.7 (51.9-75.8)  |
| blk_nvme/blk_randread_4k_j1 | iops | 12670 (12666-24052)  |
| blk_nvme/blk_randread_4k_j16 | clat_p50_us | 473.8 (473.8-475.1)  |
| blk_nvme/blk_randread_4k_j16 | iops | 40752 (40741-40944)  |
| blk_nvme/blk_randwrite_4k_j1 | iops | 20675 (20665-20854)  |
| blk_nvme/blk_randwrite_4k_j16 | iops | 19565 (19565-19565)  |
| blk_nvme/blk_seqread_128k_j4 | mb_per_s | 204.8 (202.3-205.1)  |
| blk_nvme/blk_seqwrite_128k_j4 | mb_per_s | 90.2 (89.7-92.2)  |
| clock_gettime_monotonic | ns_per_call | 18.5 (18.5-18.6)  |
| clock_gettime_syscall | ns_per_call | 132.3 (132.3-132.3)  |
| ctxsw_pipe_pinned | ns_per_switch | 1084 (1082-1085)  |
| ctxsw_pipe_unpinned | ns_per_switch | 5987 (5981-6013)  |
| fork_exec_wait | us_per_op | 95.0 (94.7-95.6)  |
| fork_exit_wait | us_per_op | 49.5 (49.5-50.1)  |
| futex_pingpong | ns_per_roundtrip | 10591 (10279-11162)  |
| lo_tcp/tcp_rx_P1 | gbit_per_s | 63.0 (63.0-63.0)  |
| lo_tcp/tcp_tx_P1 | gbit_per_s | 63.2 (63.1-63.2)  |
| lo_tcp/tcp_tx_P4 | gbit_per_s | 76.0 (76.0-76.3)  |
| lo_tcprr/tcprr_64 | p50_us | 19.8 (15.2-19.8)  |
| lo_tcprr/tcprr_64 | p99_us | 20.5 (17.9-20.5)  |
| lo_udprr/udprr_64 | p50_us | 17.4 (17.4-17.4)  |
| lo_udprr/udprr_64 | p99_us | 18.3 (18.2-18.3)  |
| mmap_munmap_4k | ns_per_op | 1291 (1286-1294)  |
| page_fault | ns_per_page | 1211 (1211-1215)  |
| sleep_overshoot_1000us | p99_us | 60.2 (60.1-60.2)  |
| sleep_overshoot_50us | p50_us | 55.9 (55.9-55.9)  |
| stream_triad_1t | gb_per_s | 14.9 (14.9-15.0)  |
| stream_triad_2t | gb_per_s | 17.3 (17.2-17.3)  |
| syscall_getppid | ns_per_op | 98.6 (98.6-98.6)  |
| udp_lo_rx/udp_rx | mpps | 0.34 (0.34-0.34)  |
| udp_lo_tx/udp_tx | mpps | 0.35 (0.35-0.35)  |

### AL2023 reference only, c7gd.large (aarch64), 3 reps; LeandrOS has no network on this type (see above)

| boot (s) | to running | to ssh banner  |
|---|---|--- |
| al2023 (A) | 8.9 | 12.8  |
| leandros (L) | 6.9 | -1.0  |
 |
| benchmark | metric | AL2023 median (IQR)  |
|---|---|--- |
| blk_ebs/blk_randread_4k_j1 | clat_p50_us | 531.1 (529.8-539.8)  |
| blk_ebs/blk_randread_4k_j1 | iops | 2030 (1902-2031)  |
| blk_ebs/blk_randread_4k_j16 | clat_p50_us | 5328 (5324-5329)  |
| blk_ebs/blk_randread_4k_j16 | iops | 3499 (3499-3499)  |
| blk_ebs/blk_randwrite_4k_j1 | iops | 1157 (1156-1157)  |
| blk_ebs/blk_randwrite_4k_j16 | iops | 3499 (3499-3499)  |
| blk_ebs/blk_seqread_128k_j4 | mb_per_s | 153.0 (152.9-153.0)  |
| blk_ebs/blk_seqwrite_128k_j4 | mb_per_s | 153.0 (153.0-153.0)  |
| blk_nvme/blk_randread_4k_j1 | clat_p50_us | 72.0 (48.2-72.2)  |
| blk_nvme/blk_randread_4k_j1 | iops | 12282 (11952-25652)  |
| blk_nvme/blk_randread_4k_j16 | clat_p50_us | 450.5 (449.2-463.2)  |
| blk_nvme/blk_randread_4k_j16 | iops | 41247 (40287-41538)  |
| blk_nvme/blk_randwrite_4k_j1 | iops | 20805 (20774-21009)  |
| blk_nvme/blk_randwrite_4k_j16 | iops | 19565 (19565-19565)  |
| blk_nvme/blk_seqread_128k_j4 | mb_per_s | 190.1 (187.0-198.4)  |
| blk_nvme/blk_seqwrite_128k_j4 | mb_per_s | 92.9 (91.4-94.2)  |
| clock_gettime_monotonic | ns_per_call | 189.2 (189.1-189.2)  |
| clock_gettime_syscall | ns_per_call | 196.3 (195.9-196.4)  |
| ctxsw_pipe_pinned | ns_per_switch | 1268 (1265-1269)  |
| ctxsw_pipe_unpinned | ns_per_switch | 2899 (2899-2933)  |
| fork_exec_wait | us_per_op | 158.4 (158.1-160.7)  |
| fork_exit_wait | us_per_op | 73.3 (72.9-75.8)  |
| futex_pingpong | ns_per_roundtrip | 3971 (3842-4541)  |
| lo_tcp/tcp_rx_P1 | gbit_per_s | 69.5 (69.3-70.2)  |
| lo_tcp/tcp_tx_P1 | gbit_per_s | 71.1 (70.3-72.0)  |
| lo_tcp/tcp_tx_P4 | gbit_per_s | 111.5 (106.0-111.7)  |
| lo_tcprr/tcprr_64 | p50_us | 11.7 (11.6-11.8)  |
| lo_tcprr/tcprr_64 | p99_us | 12.0 (12.0-12.1)  |
| lo_udprr/udprr_64 | p50_us | 10.0 (10.0-10.0)  |
| lo_udprr/udprr_64 | p99_us | 10.6 (10.6-10.6)  |
| mmap_munmap_4k | ns_per_op | 1597 (1594-1601)  |
| page_fault | ns_per_page | 868.3 (867.5-871.5)  |
| sleep_overshoot_1000us | p99_us | 54.6 (54.5-55.0)  |
| sleep_overshoot_50us | p50_us | 53.0 (53.0-53.0)  |
| stream_triad_1t | gb_per_s | 45.9 (45.9-46.0)  |
| stream_triad_2t | gb_per_s | 86.3 (85.9-86.5)  |
| syscall_getppid | ns_per_op | 148.2 (148.1-148.6)  |
| udp_lo_rx/udp_rx | mpps | 0.54 (0.53-0.54)  |
| udp_lo_tx/udp_tx | mpps | 0.54 (0.54-0.54)  |

### What the baseline says (replaces earlier estimates)

Scores below 1.0 mean LeandrOS is behind. All numbers are medians of the tables above (t3a.micro x86_64 /
t4g.micro aarch64).

| Area | x86_64 | aarch64 | Reading |
|---|---|---|---|
| Boot to first ssh command | 24.1 s vs 25.2 s (1.05) | 35.7 s vs 23.0 s (0.64) | parity on x86; on aarch64 the banner is at 23.9 s and the first command only at 35.7 s: about 12 s of sshd/ec2init/login work after the banner |
| Raw syscall (`getppid`) | 1146 ns vs 239 ns (0.21) | 1660 ns vs 129 ns (0.08) | the syscall entry/exit path itself is 5-13x slower than Linux; every other gap below sits on top of it |
| `clock_gettime` | 967 ns vs 34 ns (0.04) | 1517 ns vs 161 ns (0.11) | the vDSO (L4) is worth 28x on x86 and 9x on aarch64 to reach Linux; the syscall floor (row above) decides the rest |
| Context switch (pipe, pinned / unpinned) | 29.5 / 28.2 us vs 4.4 / 16.1 us (0.15 / 0.57) | 15.7 / 16.6 us vs 1.4 / 9.1 us (0.09 / 0.55) | `sched_setaffinity` is ignored (pinned equals unpinned) and a cross-CPU wake costs about 28 us on x86 |
| `fork`+`exit`+`wait` | 9.8 ms vs 157 us (0.02) | 9.8 ms vs 103 us (0.01) | both architectures sit at 9.8 ms, i.e. one 100 Hz tick: the parent's `waitpid` (or the child's start) is woken by the tick, not by the exit. Highest-value single fix for shells, build tools and servers that fork |
| `mmap`+`munmap` 4 KiB | 4.4 us vs 4.4 us (1.01) | 4.8 us vs 2.0 us (0.42) | |
| Page fault (touch) | 1.8 us vs 2.5 us (1.40) | 2.2 us vs 1.1 us (0.49) | |
| Sleep overshoot (50 us nanosleep, p50) | 32 us vs 67 us (2.06) | 16 us vs 60 us (3.74) | LeandrOS wins; no timer work needed (design: "measure only") |
| Memory bandwidth (STREAM triad 1 / 2 threads) | 15.9 / 17.7 vs 15.5 / 17.4 GB/s (1.03 / 1.02) | 24.1 / 45.3 vs 23.1 / 44.5 GB/s (1.05 / 1.02) | parity; nothing to do |
| Loopback TCP, 1 flow / 4 flows (CPU-bound stack) | 3.2 / 3.0 vs 19.6 / 33.1 Gbit/s (0.16 / 0.09) | 2.8 / 4.2 vs 50.7 / 71.8 Gbit/s (0.06 / 0.06) | the stack (smoltcp in a daemon, copies, wakeups) is 6-18x slower per byte even with no NIC; jumbo MTU and checksum offload (L3, L5) cannot close this alone |
| Loopback UDP / TCP round trip p50 (64 B) | 165 / 118 us vs 51 / 57 us (0.31 / 0.48) | 110 / 84 us vs 27 / 30 us (0.24 / 0.36) | 3-4x per-round-trip cost in the stack and scheduler, before any NIC |
| UDP 64 B loopback pps, tx / rx | 0.20 / 0.04 vs 0.14 / 0.14 Mpps (1.45 / 0.31) | 0.14 / 0.04 vs 0.52 / 0.52 Mpps (0.27 / 0.07) | receive path is the slow side |
| EBS gp3 4 KiB randread, 1 thread | 1596 IOPS, p50 630 us vs 2062 IOPS, p50 558 us (0.77) | 1606 vs 2055 IOPS (0.78) | QD1 latency is 13 % above Linux |
| EBS 4 KiB randread / randwrite, 16 threads | 1574 / 1048 IOPS vs 3748 / 3748 (0.42 / 0.28) | 1608 / 1068 vs 3749 / 3748 (0.43 / 0.28) | IOPS do not scale with threads (16 threads = 1 thread, latency x16): the one-command-at-a-time NVMe path (L2) is confirmed and costs 2.4-3.5x up to the 3000-IOPS volume cap |
| EBS 128 KiB sequential read / write, 4 threads | 121 / 64 MB/s vs 164 / 164 (0.73 / 0.39) | 121 / 64 vs 164 / 164 (0.74 / 0.39) | raw writes are 2.6x slower than raw reads on LeandrOS but equal on Linux (unexplained; one command at a time plus a 128 KiB MDTS) |

Instance-store NVMe (c6id.large / c7gd.large, AL2023 only, LeandrOS unreachable): 4 KiB randread 12.7k IOPS
at 1 thread and 40.7k at 16 threads (p50 76 us / 474 us), randwrite about 20k, 128 KiB sequential read 205
MB/s. The QD1-versus-QD16 spread on Linux (3.2x) is the headroom L2/L10 can claim there.

Order of the next lanes by measured gap per effort, from this baseline: (1) ENA on c6id/c7gd (without it no
.large measurement and no real-world use of those types exists), (2) the 9.8 ms `fork`/`wait` wake-up and
the syscall entry cost (5-13x, under every other number), (3) L2 NVMe queue depth (2.4-3.5x on EBS), (4) the
network stack cost per byte and per round trip on loopback (6-18x), (5) L4 vDSO, (6) aarch64 boot tail after
the SSH banner (12 s). L1 (ITS MSI-X) cannot be judged from loopback numbers; its before/after needs the peer
setup above. Timers, memory bandwidth, `mmap` and (on x86) boot time are already at parity or better.
