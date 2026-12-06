# AWS EC2

Status: **booted on real EC2, both architectures (2026-12-06, lane ec2real; t3a.nano x86_64 and t4g.nano
aarch64, us-east-1).** Proven on real instances: the UEFI disk image boots (Limine), the Amazon EBS NVMe root
mounts read-write (`Amazon Elastic Block Store`, 48-bit DMA / 300 s quirks applied, `xvda` name decoded), the
ENA device (`1d0f:ec20`, device version 0.10) comes up with MSI-X (x86_64), DHCP lease, IMDSv2 `ec2init`
(key for root and the login user, hostname `ip-<addr>`), ssh in, `nettest` 29/0 on x86_64, AENQ keep-alives
every second, no drift of the guest clock against the host over 60+ s on both architectures. The ENA
register, admin queue, CREATE_CQ/CREATE_SQ and AENQ layouts held; the first real run found two bugs (below).
Still open: LLQ (the t3a and t4g nano types do not offer it, see below), aarch64 ITS interrupt delivery on
Graviton (see "Graviton ITS investigation": no LPI ever reaches the guest; the boot-time INT selftest now turns the ITS off so the drivers poll), real EBS beyond the first
instance, and PCI segments other than the first ECAM one. The design is in `orch/designs/design-ec2.md`.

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

One boot runs every hypothesis of orch/designs/its-graviton.md and prints one line per stage:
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
num_LPIs, `usable LPIs=0x80`) all still fail; this ruled out H1/H2/H3 of orch/designs/its-graviton.md.
Positive control, Amazon Linux 2023 6.18 arm64 on t4g.nano: ENA and NVMe MSI-X work, per-CPU counts rise
(`ITS-PCI-MSIX`). Its dmesg: `ITS@0x10080000: allocated 8192 Devices (indirect, esz 8, psz 64K, shr 1)`, `allocated
8192 Interrupt Collections (flat, esz 8, psz 64K)`, `GICv3: using LPI property table`, `ITS: Using hypervisor restricted
LPI range [128]`, per-CPU pending tables. The remaining differences to ours are the flat 512 KiB device table
(Linux: indirect), 4 KiB command queue (Linux 64 KiB), selftest DeviceID 0xFFFF (not a real device; the lab's
0x28 also failed) and cache/shareability details: next steps, all in one boot with `its.diag2`-style stages.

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
* A time cap (`EC2_MAX_MINUTES`) for any instance launch.

## ENA network driver and LLQ

The ENA driver (`drivers/src/ena.rs`, core in `ena_hw.rs`) brings up one TX and one RX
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

**NVMe interrupts.** The NVMe driver also supports one MSI-X vector (admin + I/O CQ) on x86_64. It
is opt-in with `nvme.msix=1` (polling stays the default: on QEMU, with and without an IOPS
throttle, the interrupt path used no less CPU than the polled slices; real EBS latency is unmeasured). The first 200 us of a command still spin; after that a
sleeping waiter parks until the interrupt, with a 2 ms safety wake that re-checks the CQ so a lost
interrupt cannot hang I/O. The boot log shows `MSI-X vector 0 -> IDT vector ...` and the power-off
statistics print `MSI-X interrupts since boot`. Test: `python3 .claude/skills/run-leandros/nvmemsixtest.py`
(QEMU `-device nvme`, x86_64).

**Caveat: only the non-LLQ path is proven on real hardware.** There is no QEMU ENA model. The register, admin command,
descriptor and LLQ entry layouts (including the meta descriptor, the header-length field and the
SET_FEATURE LLQ body) were written from memory of the public Linux/DPDK ENA headers, and the mock
device in `drivers/ena-tests` encodes the same reading, so a misreading passes the tests. The first real
instance (2026-12-06) proved the register, admin and queue-creation layouts (see above) after two fixes;
the LLQ entry layout and the SET_FEATURE LLQ body are still unchecked.

Without a working ENA an instance has no network: use `get-console-output` or the EC2 Serial
Console to observe it.
