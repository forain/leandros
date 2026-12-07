# AWS EC2

Status: **image and AMI tooling, plus the EC2-specific kernel pieces, all verified in QEMU or against a
mock device only; no real EC2 instance has been booted yet** (the gated real-instance runs need AWS
credentials and explicit approval). Done: the disk image boots as a plain UEFI NVMe disk on both
architectures; Amazon EBS NVMe quirks; the ENA network driver with LLQ and MSI-X (mock device);
Nitro x86_64 timing without a PIT (PIT-absent detection, kvmclock-derived TSC rate, APIC timer
calibration, the `nitrox86` and `nitrolevel` suites); ACPI-only aarch64 boot (`acpi=force`, `a64acpitest`); aarch64
MSI/MSI-X through the GICv3 ITS; and IMDSv2 first-boot setup (`ec2init`, see
[programs.md](../userland/programs.md#ec2init-ec2-first-boot)). Still open: proof of the ENA/LLQ
register layouts on a real instance (they were written from the public headers, and the mock encodes
the same reading), real EBS verification (QEMU cannot set the EBS model string), and a driver for
devices on PCI segments other than the first (the kernel now keeps every ACPI MCFG record and
enumerates the extra segments with `pci::scan_extra_segments()`, tested on QEMU `q35` with a `pxb-pcie`
root, but nothing binds a driver to them yet). The design is in `orch/designs/design-ec2.md`.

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

## What you must provide for a real run

A real run spends money on your account, so `ec2-ami.sh` refuses it unless `LEANDROS_EC2_REAL=1`.
You provide:

* AWS credentials for the AWS CLI (profile or environment) with `ebs:*` snapshot-write
  (`StartSnapshot`, `PutSnapshotBlock`, `CompleteSnapshot`), `ec2:RegisterImage`, `ec2:RunInstances`,
  `ec2:TerminateInstances`, `ec2:DeregisterImage`, `ec2:DeleteSnapshot`, `ec2:GetConsoleOutput`.
* [coldsnap](https://github.com/awslabs/coldsnap) installed (`cargo install coldsnap`).
* A region, an EC2 key pair (`EC2_KEY_NAME`) and a security group allowing 22/tcp from your IP
  only (`EC2_SG_ID`).
* A time cap (`EC2_MAX_MINUTES`) for any instance launch.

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

**Caveat: unproven on real hardware.** There is no QEMU ENA model. The register, admin command,
descriptor and LLQ entry layouts (including the meta descriptor, the header-length field and the
SET_FEATURE LLQ body) were written from memory of the public Linux/DPDK ENA headers, and the mock
device in `drivers/ena-tests` encodes the same reading, so a misreading passes the tests. A real EC2
instance (gate G1) is the only proof.

Without a working ENA an instance has no network: use `get-console-output` or the EC2 Serial
Console to observe it.
