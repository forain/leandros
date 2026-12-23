# kvm-x86 golden data: Zen 4 (Ryzen 9 7950X) desktop, Linux KVM (lane svmgold)

Reference data for the x86 SVM KVM host (orch design `svm.md`): what Linux KVM on the farm desktop answers and what an
unmodified QEMU asks of it. Everything is text, captured read-only on the desktop's Linux (7.3.6-arch1-2, kvm_amd
`nested=1 npt=Y avic=Y vnmi=Y`, `pause_filter_count=3000`), QEMU 11.1.3, OVMF `OVMF_CODE.4m.fd`. CPU model strings and
CPUID/MSR values are public-safe; no serials, MACs (the guest NIC used the placeholder 52:54:00:00:00:01) or host IPs.
Host fd numbers, thread ids (renamed T0..Tn in order of first appearance) and host virtual addresses (`<hva>`) are
scrubbed or normalised. `tools/` holds everything needed to redo a capture (see "Reproduce").

## Files

| File | What | How captured |
|---|---|---|
| `host-cpuid-raw.txt` | Raw `CPUID` executed on the bare host (leaves 0-0x1f, 0x40000000, 0x80000000-0x80000029, subleaf walks for 4/7/0xb/0xd/0x1f/0x10/0xf/0x8000001d) | `tools/kvmdump.c` mode 0 |
| `kvm-supported-cpuid.txt` | `KVM_GET_SUPPORTED_CPUID` on `/dev/kvm` (what Linux KVM offers userspace; the golden for D5's hide/expose table) | `kvmdump` mode 1 |
| `kvm-emulated-cpuid.txt` | `KVM_GET_EMULATED_CPUID` | same |
| `kvm-msr-index-list.txt` | `KVM_GET_MSR_INDEX_LIST` (104 MSRs, the `msrlist` phase golden) | same |
| `kvm-msr-feature-list.txt` | `KVM_GET_MSR_FEATURE_INDEX_LIST` + `KVM_GET_MSRS` values on `/dev/kvm` | same |
| `kvm-caps.txt` | every `KVM_CAP_*` in `linux/kvm.h` via `KVM_CHECK_EXTENSION` on the system fd (value in parens if the VM fd differs) | same |
| `qemu-ioctl/<variant>.txt` | Ordered KVM ioctl sequence of QEMU 11.1.3 on the farm command line (`driver.py _build_cmd('x86_64')`: q35, `-smp 4,sockets=1,cores=2,threads=2`, `-cpu host`, `-m 4G`, OVMF pflash, 3 virtio-blk, virtio-vga/kbd/tablet/sound/net(SLIRP)/rng, `-display none`), with argument structs decoded (caps by name, memslots, `SET_CPUID2` entries, `SET_MSRS`, xcrs, ioeventfd, routing, ...). Setup phase = everything up to the first `KVM_RUN`; after it an ioctl histogram plus every distinct call of the rare ioctls (memslot changes, ioeventfds, routing, dirty log, MSIs) with counts. `KVM_RUN` itself is only counted. | `LD_PRELOAD` ioctl shim (`tools/shim.c`) + `tools/decode.py`; 25-30 s run each (boot to login) |
| `exit-mix/qemu-default-irqchip-on.txt`, `exit-mix/qemu-irqchip-split.txt` | `kvm_exit` histogram of one farm-command-line guest booting LeandrOS for 34 s, plus NPF GPA regions, `kvm_mmio`/`kvm_pio` userspace exits, MSR and CPUID traffic and the instruction bytes the in-kernel emulator ran (`kvm_emulate_insn`) | tracefs events filtered to this QEMU's thread ids with `set_event_pid` (`tools/trace.sh`, `tools/exits.py`, sudo); other guests are not in the data |
| `lapic/get_lapic-*.txt`, `lapic/capture-split.sh` | `KVM_GET_LAPIC` pages (1024 B, hex, 16 bytes per line) of a vCPU with the APIC running (x2APIC off, SVR 0x10f, periodic timer vector 0x20, TMICT 0x989680, TDCR 0xb) and of the BSP / AP1 right after QEMU's reset; the layout reference of lane svmsplit (host test `x86_lapic` `golden_linux_*`, kvmx86 `splitreplay`). Linux reports VERSION 0x01050014 (bit 24 = EOI-broadcast suppression) | QEMU `-accel kvm,kernel-irqchip=split` under the `tools/shim.c` LD_PRELOAD shim (raw `out=` hex), `info registers` after `stop` forces QEMU's GET_LAPIC sync |
| `nested-l1-probe.txt` | What an L1 guest sees of SVM under kvm_amd `nested=1`: CPUID walk, VM_CR/EFER/HWCR/DE_CFG/TSC_RATIO/... MSRs, cpuinfo flags | `-cpu host,+svm` L1 booting the host kernel with a static C `init` (`tools/init.c`) as initramfs, MSRs through `/dev/cpu/0/msr` |

Variants in `qemu-ioctl/`: `default` (`-accel kvm`, QEMU default `kernel-irqchip=on`), `split` (`-accel kvm,kernel-irqchip=split`),
`off` (`kernel-irqchip=off`, fails, see below), `nitro` / `splitnitro` (`-machine q35,i8042=off,pit=off,hpet=off`,
`LEANDROS_NITRO=1`), `level0xd` (`-cpu host,level=0xd`, `LEANDROS_X86_KVM_LEVEL`). NVMe/usb-storage/e1000e variants and
the `-netdev dgram` / blkdebug cases were not traced (no new KVM ioctl classes expected; same VM/vCPU surface).

## Findings that differ from, or sharpen, svm.md

1. **`kernel-irqchip=off` does not work with QEMU 11.1.3 on x86.** q35 and pc both abort with
   `KVM does not support userspace APIC` before any vCPU exists (`qemu-ioctl/off.txt`, 88 lines, 0 `KVM_RUN`). The
   userspace-APIC path (svm.md D1 step (a), lane 11 `kvmqemux86 off1/off4`, and the M1 "KVM_INTERRUPT/cr8/apic_base"
   exit set) cannot be driven by an unmodified QEMU. A usable QEMU needs an in-kernel LAPIC: `split` (`KVM_CAP_SPLIT_IRQCHIP`)
   or `on` (`KVM_CREATE_IRQCHIP` + `KVM_CREATE_PIT2`). Userspace-APIC tests have to come from `/bin/kvmtest`
   (our own VMM) only.
2. **Split mode setup** (`qemu-ioctl/split.txt`): `KVM_CHECK_EXTENSION(KVM_CAP_IRQCHIP)=1`, then
   `KVM_ENABLE_CAP(KVM_CAP_SPLIT_IRQCHIP, args[0]=24)` (24 IOAPIC pins), then `KVM_SET_GSI_ROUTING nr=24` (all MSI entries).
   `KVM_CAP_X2APIC_API` is **not** enabled at `-smp 4` (QEMU 11.1.3 does not ask for it with 4 vCPUs), but
   `KVM_GET_LAPIC`/`KVM_SET_LAPIC` (1024 B), `KVM_SIGNAL_MSI` (about 1.2 k per boot) and `KVM_IRQ_LINE_STATUS` (ExtINT
   lines 1, a handful) are used. No `KVM_CREATE_IRQCHIP`/`KVM_CREATE_PIT2`/`KVM_SET_IRQCHIP`/`KVM_SET_PIT2` in split.
3. **Default (`on`)** adds `KVM_CREATE_IRQCHIP`, `KVM_CREATE_PIT2`, and per-boot `KVM_GET_PIT2` (about 1.9 k calls, QEMU polls the
   in-kernel PIT) / `KVM_SET_PIT2` / `KVM_SET_IRQCHIP`. Both modes use `KVM_ENABLE_CAP` MANUAL_DIRTY_LOG_PROTECT2 (3),
   EXCEPTION_PAYLOAD, X86_TRIPLE_FAULT_EVENT, X86_USER_SPACE_MSR (args 4 = filter) with `KVM_X86_SET_MSR_FILTER`, MAX_VCPU_ID(4),
   and the vCPU thread issues `KVM_SET_TSC_KHZ` with the value `KVM_GET_TSC_KHZ` returned (host kHz, exact).
4. **Linux uses AVIC in split mode**, so Linux's split exit mix is not what a non-AVIC SVM host will see. In the default
   (`on`) mode AVIC is inhibited (in-kernel PIT) and LAPIC MMIO shows up as NPF; in `split` the same accesses show up as
   `avic_unaccelerated_access` / `avic_incomplete_ipi` (see `exit-mix/qemu-irqchip-split.txt`: NPF falls 52 % -> 13.5 %,
   AVIC exits take 17.8 %). A non-AVIC split host will keep LAPIC register writes as NPF-class exits (they are
   in-kernel, but still exits). Boot-heavy: serial port I/O (`io`) is 27-47 % here because LeandrOS boot logs through COM1.
   Also in split only: about 3.8 k `read_cr4` exits (info1 bit 63 = decode-assist valid) from OVMF at a 10 ms period.
5. **Nested L1 ASID count is 16, not 8.** `KVM_GET_SUPPORTED_CPUID` returns 0x8000000A `EBX=8` (D2's number), but QEMU
   `-cpu host` synthesises `EBX=0x10` for the L1 (`nested-l1-probe.txt`: `cpuid 8000000a ... ebx=00000010`). Either way
   per-CPU ASID generations stay the right design. 0x8000000A:
   `EAX=1` (rev), `EDX=0x1203147b` = NPT, LbrVirt, NRIPS, TscRateMsr, VmcbClean, FlushByAsid, PauseFilter,
   PauseFilterThreshold, vGIF, vNMI, SpecCtrl. **Not present in L1: DecodeAssists (bit 7), AVIC (13), SVML (2),
   VMSAVEvirt (15)** (host raw has DecodeAssists + AVIC: `edx=1ebfbcff`). So NRIPS is available but the instruction fetch
   walker (D4) is mandatory on the nested test path. In L1, `EFER=0x200d01` (SVME clear, SVM_DIS in VM_CR clear:
   `VM_CR=0`), C0010104 (the probe took it for `TSC_RATIO`, which is C0000104 and was not read) and `SVM_KEY` (C0010118) read `#GP`, `VM_HSAVE_PA=0`, `HWCR=0`, `DE_CFG=0`,
   `VIRT_SPEC_CTRL` readable, `OSVW_ID_LENGTH=4`, microcode `0xa60120a`. 0x80000008 `EBX=0x1302d205`, 0x8000001F is all zero (no SEV in L1), 0x80000021 `EAX=0x18000167`.
6. **Emulated-instruction demand** (D4 data): `exitmix-*.txt` `kvm_emulate_insn` lists the exact opcode bytes the guest
   needed Linux's emulator for; in the default run they are all `(prot64)` and the top entries are xAPIC register
   accesses with 32-bit-displacement `mov` (`c7 80 b0 00 00 00 00 00 00 00` EOI, `c7 80 20 03 ..` LVT timer, `89 b8 80 03 ..` timer
   count, `8b 80 00 03 ..` ICR read, `89 b0 00 03 ..` ICR write), then virtio BAR byte moves (`8a 40 14`, `c6 42 14 00`). Anything beyond the D4 set that appears there is a
   gap. 0 MSR exits (`kvm_msr`) in both runs; CPUID exits ~44 (default) / ~927 (split).
7. **Not captured here (still open for lane 1):** `kvm-unit-tests vmexit.flat` baselines, a QEMU run under the real farm
   workload (regress suites) rather than boot plus idle, and the `NVMe`/`e1000e`/`usb` device variants. The exit mixes
   are a 34 s boot-and-idle run of this lane's own guest, not the farm's running guests (those were not touched).

## Reproduce

```
export GOLD_WORK=/tmp/svmgold REPO=<repo root>; mkdir -p $GOLD_WORK/nest
# caps.h / tab.h generated from /usr/include/linux/kvm.h (see decode.py / kvmdump.c headers):
#   caps.h: struct {const char*n;int v;} capt[] = {{"KVM_CAP_X",KVM_CAP_X},...,{0,0}};
#   tab.h:  struct {unsigned long c; const char*n;} tab[] = {{KVM_IOCTL,"KVM_IOCTL"},...,{0,0}};  (x86-valid ioctls only)
gcc -O1 -shared -fPIC -o shim.so shim.c -ldl      # LD_PRELOAD logger: KVMSHIM_OUT=<file>
gcc -O1 -o kvmdump kvmdump.c; ./kvmdump 0 > host-cpuid-raw.txt; ./kvmdump 1 > kvm.txt
DUR=30 ./q.sh <name> <accel> [machine] [cpu]       # farm command line under the shim (-snapshot, throwaway vars copy)
python3 decode.py ioctl-<name>.log out-<name>.txt
./trace.sh <name> <accel>                          # sudo: tracefs kvm events for this QEMU's threads only
python3 exits.py trace-<name>.txt exitmix-<name>.txt "<accel>"
gcc -static -o init init.c   # find . | cpio -o -H newc | gzip > init.cpio ; qemu -accel kvm -cpu host,+svm -kernel <vmlinuz> -initrd init.cpio
```
Tracefs state is restored after each traced run (events disabled, `set_event_pid` cleared).
