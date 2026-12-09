// AArch64 bare-metal entry point supporting Limine — kernel/src/entry_aarch64.s

.section ".text.boot", "ax", @progbits

// Write one character straight at the PL011 data register, for bring-up
// tracing before any Rust runs. Deliberately kept though currently unused:
// it costs nothing when not invoked, and it is the only way to see anything at
// all from this file — dropping a few of these through the EL drop, the BSS
// zero and the MMU enable is what localised every early-boot failure on real
// Pi 5 hardware. Emitting one before the MPIDR gate also counts how many cores
// the firmware released. EARLY_UART_BASE is `.set` by kernel/src/main.rs
// to whichever board this was built for.
//
// Deliberately does not poll the TX-full flag: the PL011 FIFO is 32 bytes deep
// and this stub emits fewer than a dozen characters, so there is nothing to
// wait for — and a polling loop here could hang on a UART that is not actually
// alive, which is precisely the failure this macro exists to diagnose. Uses
// only x9/x10, which nothing else in this file touches, so it can be dropped
// anywhere without disturbing the DTB pointer in x0/x19 or the live scratch
// registers around it.
.macro EARLY_PUTC ch
    movz    x9,  #(EARLY_UART_BASE & 0xffff)
    movk    x9,  #((EARLY_UART_BASE >> 16) & 0xffff), lsl #16
    movk    x9,  #((EARLY_UART_BASE >> 32) & 0xffff), lsl #32
    mov     w10, #\ch
    str     w10, [x9]
.endm

// ── arm64 Linux image header ─────────────────────────────────────────────────
// Documentation/arm64/booting.rst. The Raspberry Pi firmware implements the
// arm64 boot protocol and reads this structure for the image's size and
// placement constraints.
//
// Adding it did not by itself fix the original silent hardware boot — that was
// an unloadable kernel_address, and the firmware never read far enough to
// consult this header. It is here because the protocol requires it, and because
// `image_size` is how a loader learns the image needs more room than the file
// occupies: ~7.8MB of ours is .bss, which has no bytes on disk.
//
// Costs nothing on the paths that do not want it: code0 is a branch over the
// header to _start, so a loader that ignores the header and jumps to offset 0
// still lands in the right place, and QEMU/Limine use the ELF's e_entry, which
// ENTRY(_start) still points at _start itself.
.globl _arm64_image_header
_arm64_image_header:
    b       _start                          // code0: branch past the header
    .long   0                               // code1
    .quad   0                               // text_offset: load exactly at kernel_address
    .quad   __bss_end - _arm64_image_header // image_size: through the end of .bss
    // flags, per the layout in booting.rst:
    //   bit 0    endianness      0 = little-endian
    //   bits 1-2 page size       1 = 4K (this kernel's TCR_EL1 granule)
    //   bit 3    placement       1 = may be loaded anywhere in usable RAM
    //
    // Bit 3 clear would promise the loader this image sits at `text_offset`
    // from a *2MB-aligned* base — a constraint there is no reason to impose,
    // since we are linked for one fixed address and loaded there by
    // kernel_address. The stock Raspberry Pi 5 kernel sets 0xc for the same
    // reason (bit 3, plus 16K pages); 4K here because that is our granule.
    .quad   0xa                             // flags: LE, 4K pages, relocatable
    .quad   0                               // res2
    .quad   0                               // res3
    .quad   0                               // res4
    .ascii  "ARM\x64"                      // magic
    .long   0                               // res5

.globl _start
_start:
    // ── Park non-primary cores ────────────────────────────────────────────────
    // Unlike QEMU `-machine virt` (only CPU 0 ever executes _start; APs stay
    // PSCI-powered-off until arch/aarch64/src/smp.rs explicitly calls
    // cpu_on() much later), QEMU `-M raspi4b` releases all 4 cores
    // simultaneously at reset with identical initial PC — confirmed via QMP
    // register dumps showing multiple cores concurrently executing this
    // file with garbage register state (a translation fault on a wild
    // pointer, varying between runs — the signature of unsynchronized
    // concurrent BSS-zero/page-table-build races, not a fixed bad address).
    // Every step below assumes single-threaded execution by one core.
    //
    // Gated on the whole MPIDR_EL1 affinity, Aff3:Aff2:Aff1:Aff0 = 0
    // (boot/src/mpidr.rs, whose host tests check this sequence). Aff0 alone
    // let every Cortex-A76 core through (Pi 5: core in Aff1, Aff0 = 0) and
    // one core per cluster on multi-cluster parts. On raspi4b, confirmed via QEMU's GDB stub reading each
    // vCPU's VMPIDR_EL2 as 0/1/2/3 respectively before any of our code runs.
    // An earlier version of this gate used a first-core-wins LDAXR/STLXR
    // election instead, reasoning that QEMU's raspi4b MPIDR encoding was
    // unconfirmed; that turned out to livelock all 4 vCPUs under QEMU TCG
    // (confirmed via GDB stub single-stepping: the same LDAXR/STLXR sequence
    // completes correctly for one core stepped in isolation but never
    // resolves under real concurrent execution, with or without
    // `-accel tcg,thread=multi`) — a QEMU TCG exclusive-monitor quirk under
    // 4-way contention, not a logic bug. MPIDR reads are purely local to
    // each core (no shared memory, no contention possible even in
    // principle), so this is the more robust choice now that the encoding
    // is confirmed.
    //
    // Real RPi5 firmware may already gate this like `virt` does —
    // unconfirmed without hardware — so this is unconditional and harmless
    // wherever only one core ever reaches here. SMP bring-up is out of scope
    // for the raspi4b QEMU test target (a stepping stone for the sdhci
    // driver, not a hardware target) — parked cores here are never released.
    mrs     x4, mpidr_el1
    and     x5, x4, #0xffffff           // Aff2:Aff1:Aff0
    ubfx    x6, x4, #32, #8             // Aff3
    orr     x4, x5, x6
    cbz     x4, _start_primary

park_secondary_core:
    wfe
    b       park_secondary_core

_start_primary:

    // ── PRESERVE ARGUMENTS IMMEDIATELY ──
    // x0 holds the DTB pointer on direct (-kernel) boot; preserve across the
    // EL2->EL1 drop below (eret does not clobber GPRs).
    mov     x19, x0
    mov     x20, x1

    // ── Drop to EL2 if entered at EL3 ────────────────────────────────────────
    // QEMU `-M raspi4b` resets the boot CPU into EL3 (confirmed via QMP
    // `info registers` at a halted boot: PC == _start, PSTATE decodes to
    // EL3h) rather than EL2 like `-machine virt` does (no EL3 implemented
    // there, secure=off). Real RPi5 firmware may already drop to EL2 before
    // jumping here like `virt` does — unconfirmed without hardware — so
    // this is a one-time, unconditional drop straight into the existing,
    // already-tested EL2->EL1 logic below, not a parallel code path: it is
    // a no-op everywhere CurrentEL is never observed to be 3.
    mrs     x4, CurrentEL
    lsr     x4, x4, #2
    and     x4, x4, #3
    cmp     x4, #3
    b.ne    check_el2                // not EL3 → fall through to the EL2 check

    mov     x5, #(1 << 0)            // SCR_EL3.NS: EL2/EL1/EL0 are Non-secure
    orr     x5, x5, #(1 << 8)        // SCR_EL3.HCE: HVC enabled at lower ELs
    orr     x5, x5, #(1 << 10)       // SCR_EL3.RW: EL2 executes AArch64
    msr     scr_el3, x5

    mov     x5, #0x3c9               // SPSR_EL3: return to EL2h, DAIF masked
    msr     spsr_el3, x5
    adr     x5, check_el2            // physical address (MMU off) of the EL2 check below
    msr     elr_el3, x5
    isb
    eret

    // ── Drop to EL1 if entered at EL2 ────────────────────────────────────────
    // QEMU `-kernel` on `virt` with `-cpu max` (EL2 implemented, secure=off)
    // enters at EL2.  The rest of this entry — and the kernel — only programs
    // EL1 system registers, so we must hand off to EL1 first.  Limine already
    // enters at EL1, so CurrentEL gates this and leaves that path untouched.
check_el2:

    mrs     x4, CurrentEL
    lsr     x4, x4, #2
    and     x4, x4, #3
    cmp     x4, #2
    b.ne    at_el1                  // not EL2 → already where we want to be

    // Record the EL2 entry: QEMU registers its PSCI emulation on the SMC
    // conduit when the guest boots at EL2 (HVC otherwise), and smp.rs must
    // use the matching instruction for CPU_ON.  boot_entered_el2 lives in
    // .data (not .bss) so the BSS-zero loop below can't wipe it.
    adrp    x5, boot_entered_el2
    add     x5, x5, :lo12:boot_entered_el2
    mov     x6, #1
    str     x6, [x5]
    dmb     sy
    dc      civac, x5               // MMU/D-cache may be off: push the store to memory

.if KVM_VHE
    // ── KVM_VHE=1: stay at EL2 with VHE (E2H=TGE=1) if the CPU has it ─────────
    // ID_AA64MMFR1_EL1.VH (bits 11:8).  No VHE → fall through to the EL1 drop
    // below (unchanged).  With the MMU already on (Limine rev 6 hands over at
    // EL2 with E2H=1) only a CPU that already has E2H set may stay; flipping
    // E2H under a live EL2 translation regime is not safe.
    mrs     x4, id_aa64mmfr1_el1
    ubfx    x4, x4, #8, #4
    cbz     x4, el2_drop_to_el1
    mrs     x4, hcr_el2
    tbnz    x4, #34, el2_vhe_stay   // E2H already set (Limine path)
    mrs     x4, sctlr_el2
    tbnz    x4, #0, el2_drop_to_el1 // MMU on without E2H: cannot convert
el2_vhe_stay:
    // HCR_EL2 = RW | TGE | E2H (+ API|APK when any PAuth algorithm exists).
    movz    x4, #0x8800, lsl #16    // RW (bit 31) | TGE (bit 27)
    mov     x5, #1
    lsl     x5, x5, #34             // E2H
    orr     x4, x4, x5
    mrs     x5, id_aa64isar1_el1
    mov     x6, #0x0ff0
    movk    x6, #0x0ff0, lsl #16    // APA|API|GPA|GPI fields
    and     x5, x5, x6
    cbz     x5, 1f
    mov     x5, #3
    lsl     x5, x5, #40             // APK | API
    orr     x4, x4, x5
1:  msr     hcr_el2, x4
    isb
    // E2H layout: EL0PCTEN|EL0VCTEN (bits 0,1), EL1PCTEN|EL1PTEN (bits 10,11).
    mov     x4, #0x0c03
    msr     cnthctl_el2, x4
    msr     cntvoff_el2, xzr
    // CPACR_EL1 accesses are redirected to CPTR_EL2 (E2H form): no FP/SVE/SME trap.
    movz    x4, #0x0333, lsl #16    // FPEN | ZEN | SMEN
    msr     cptr_el2, x4
    // GICv3 system-register interface for EL2 (same block as the drop path).
    mrs     x4, id_aa64pfr0_el1
    ubfx    x4, x4, #24, #4
    cbz     x4, 2f
    mrs     x4, S3_4_C12_C9_5       // ICC_SRE_EL2
    mov     x5, #0x9                // SRE | Enable
    orr     x4, x4, x5
    msr     S3_4_C12_C9_5, x4
    isb
2:
    // Direct boot enters with the MMU off: give SCTLR_EL2 (now SCTLR_EL1's
    // alias) its reset value.  Limine keeps its MMU-on state untouched.
    mrs     x4, sctlr_el2
    tbnz    x4, #0, 3f
    movz    x5, #0x0800
    movk    x5, #0x30d0, lsl #16
    msr     sctlr_el1, x5
    isb
3:  msr     daifset, #0xf
    b       at_el1                  // never eret: the kernel stays at EL2
.endif
el2_drop_to_el1:
    // x7 = SCTLR_EL2.M on entry.  MMU on (Limine rev 6 enters at EL2 with
    // the MMU on): keep the minimal drop below, we execute at a virtual
    // address in the middle of a regime we must not disturb, and install no
    // EL2 stub there (kexec then falls back to the EL1 jump).  MMU off
    // (firmware, QEMU -kernel, kexec entry): the fixed sequence of the EL2
    // stub design, identical in the AP stub (smp.rs).
    mov     x14, xzr                // 1 = trampoline drop (MMU-on entry, EL1 keeps Limine's tables)
    mrs     x7, sctlr_el2
    and     x7, x7, #1
    cbnz    x7, el2_drop_mmu_on

el2_drop_nvhe_regs:
    // 1. HCR_EL2 = RW first: clears E2H/TGE a VHE parent left set, so every
    //    write below uses the nVHE register layouts.  Without FEAT_E2H0
    //    (ID_AA64MMFR4_EL1.E2H0 [27:24] negative) E2H is RES1: write it as 1.
    movz    x4, #0x8000, lsl #16
    mrs     x6, S3_0_C0_C7_4        // ID_AA64MMFR4_EL1 (RES0 on older CPUs)
    tbz     x6, #27, 5f
    mov     x6, #1
    orr     x4, x4, x6, lsl #34     // HCR_EL2.E2H
5:  msr     hcr_el2, x4
    isb
    // 2. SCTLR_EL2: RES1, M=C=I=0, EE=0, WXN=0.
    movz    x4, #0x0830
    movk    x4, #0x30c5, lsl #16
    msr     sctlr_el2, x4
    isb
    // 3. EL1 may use the physical/virtual counters and timers; no offset.
    // A CPU without FEAT_E2H0 (ID_AA64MMFR4_EL1.E2H0 != 0) has HCR_EL2.E2H
    // RES1: the write above cannot clear it, so read E2H back and use the
    // E2H register layouts then (CNTHCTL EL1PCTEN|EL1PTEN = bits 10,11).
    mrs     x6, hcr_el2
    mov     x4, #3
    tbz     x6, #34, 8f
    mov     x4, #0xc00
8:  msr     cnthctl_el2, x4
    msr     cntvoff_el2, xzr
    // 3b. Leftover EL2/guest state from a KVM parent: stop the EL2 and EL1
    // timers, fix CNTKCTL_EL1 (EL0VCTEN), drop stale guest TLB entries and
    // quiesce the PMU (as Linux el2_setup.h / __kvm_flush_vm_context do).
    msr     cnthp_ctl_el2, xzr
    msr     cntp_ctl_el0, xzr
    msr     cntv_ctl_el0, xzr
    mov     x4, #2
    msr     cntkctl_el1, x4
    tlbi    alle1
    dsb     nsh
    isb
    mrs     x5, id_aa64dfr0_el1
    ubfx    x5, x5, #8, #4
    cbz     x5, .Lpmu_done_bsp
    cmp     x5, #0xf
    b.eq    .Lpmu_done_bsp
    mov     x4, #-1
    msr     pmcntenclr_el0, x4
    msr     pmintenclr_el1, x4
    msr     pmovsclr_el0, x4
    mrs     x4, pmcr_el0
    bic     x4, x4, #1
    msr     pmcr_el0, x4
.Lpmu_done_bsp:
    // 4. CPTR_EL2: nVHE RES1 (incl. TZ, bit 8, RES1 without SVE), no FP traps;
    // TZ clear only with SVE, TSM (bit 12) clear if SME.
    mov     x4, #0x33ff
    mrs     x5, id_aa64pfr0_el1
    ubfx    x5, x5, #32, #4
    cbz     x5, 7f
    bic     x4, x4, #0x100
7:
    mrs     x5, id_aa64pfr1_el1
    ubfx    x5, x5, #24, #4
    cbz     x5, 1f
    bic     x4, x4, #0x1000
1:  tbz     x6, #34, 9f             // E2H RES1 (no FEAT_E2H0): E2H CPTR_EL2 layout
    movz    x4, #0x0333, lsl #16    // FPEN|ZEN|SMEN, no traps
9:  msr     cptr_el2, x4
    // 5. MDCR_EL2.HPMN = PMCR_EL0.N (no debug/PMU traps), HSTR = 0, VTTBR = 0.
    mov     x4, xzr
    mrs     x5, id_aa64dfr0_el1
    ubfx    x5, x5, #8, #4
    cbz     x5, 2f
    mrs     x4, pmcr_el0
    ubfx    x4, x4, #11, #5
2:  msr     mdcr_el2, x4
    msr     hstr_el2, xzr
    msr     vttbr_el2, xzr
    mrs     x5, id_aa64mmfr0_el1
    ubfx    x5, x5, #56, #4
    cbz     x5, 3f
    msr     S3_4_C1_C1_4, xzr           // HFGRTR_EL2
    msr     S3_4_C1_C1_5, xzr           // HFGWTR_EL2
    msr     S3_4_C1_C1_6, xzr           // HFGITR_EL2
    msr     S3_4_C3_C1_4, xzr           // HDFGRTR_EL2
    msr     S3_4_C3_C1_5, xzr           // HDFGWTR_EL2
3:
    // 6. The real IDs (a KVM parent may have left a guest's vMPIDR behind).
    mrs     x4, midr_el1
    msr     vpidr_el2, x4
    mrs     x4, mpidr_el1
    msr     vmpidr_el2, x4
    b       el2_drop_sre

el2_drop_mmu_on:
    // E2H=1 and the MMU on (Limine under virtualization=on): try to turn this
    // into the same state as the MMU-off drop (nVHE, EL2 stub installed, so
    // kexec keeps EL2).  Needs the code from el2_drop_nvhe_regs to
    // el2_tramp_end to be identity-mapped in the live EL2&0 regime, so the EL2
    // MMU can be switched off while executing at the physical alias.  Probe
    // that with AT S1E2R; if any page is not identity-mapped, fall back to the
    // E2H-kept drop below (no stub).
    mrs     x5, hcr_el2
    tbz     x5, #34, el2_mmuon_keep
    mrs     x5, S3_4_C2_C0_2        // TCR_EL2
    tbnz    x5, #59, el2_mmuon_keep // DS (LPA2): descriptor formats differ, keep Limine's regime
    adrp    x0, KERNEL_ADDR_REQUEST
    add     x0, x0, :lo12:KERNEL_ADDR_REQUEST
    ldr     x1, [x0, #40]
    cbz     x1, el2_mmuon_keep
    ldr     x2, [x1, #8]              // physical_base
    ldr     x3, [x1, #16]             // virtual_base
    sub     x2, x2, x3                // phys - virt
    adr     x15, at_el1               // virtual at_el1 (EL1 return address)
    adr     x8, el2_drop_nvhe_regs
    add     x8, x8, x2                // physical start of the trampoline region
    adr     x9, el2_tramp_end
    add     x9, x9, x2                // physical end
    adr     x12, el2_tramp
    add     x12, x12, x2              // physical entry
    // The EL1 regime takes Limine's tables (EL12 aliases, E2H is still 1).
    mrs     x5, S3_4_C10_C2_0       // MAIR_EL2
    msr     S3_5_C10_C2_0, x5
    mrs     x5, S3_4_C2_C0_2        // TCR_EL2
    msr     S3_5_C2_C0_2, x5
    mrs     x5, S3_4_C2_C0_0        // TTBR0_EL2
    msr     S3_5_C2_C0_0, x5
    mrs     x5, S3_4_C2_C0_1        // TTBR1_EL2
    msr     S3_5_C2_C0_1, x5
    mrs     x5, S3_4_C1_C0_0        // SCTLR_EL2
    movz    x6, #0xc000, lsl #16    // EnIA | EnIB (31, 30)
    orr     x6, x6, #(1 << 27)      // | EnDA
    orr     x6, x6, #(1 << 13)      // | EnDB
    bic     x5, x5, x6              // HCR_EL2.API is not set for EL1: no PAuth enables
    msr     S3_5_C1_C0_0, x5        // SCTLR_EL12

    // Limine rev 6 maps no identity range, so give the low half (TTBR0_EL2)
    // our own: 1 GiB Normal blocks over the GiB(s) holding the trampoline,
    // built in early_pgtables (unused on the Limine path; BSS is zeroed later).
    // Needs a Normal write-back MAIR_EL2 attribute (0xff) to name.
    mrs     x4, S3_4_C10_C2_0
    mov     x5, xzr
2:  and     x6, x4, #0xff
    cmp     x6, #0xff
    b.eq    3f
    lsr     x4, x4, #8
    add     x5, x5, #1
    cmp     x5, #8
    b.lt    2b
    b       el2_mmuon_keep
3:  lsl     x5, x5, #2              // AttrIndx
    orr     x5, x5, #1              // block
    orr     x5, x5, #(3 << 8)       // SH inner
    orr     x5, x5, #(1 << 10)      // AF
    adrp    x16, early_pgtables
    add     x16, x16, :lo12:early_pgtables
    mov     x6, x16
    add     x4, x16, #0x2000
4:  stp     xzr, xzr, [x6], #16
    cmp     x6, x4
    b.lo    4b
    add     x17, x16, #0x1000       // L1 (virtual)
    add     x4, x17, x2             // L1 physical
    orr     x4, x4, #3
    lsr     x6, x8, #39
    and     x6, x6, #0x1ff
    str     x4, [x16, x6, lsl #3]   // L0[i] -> L1
    lsr     x6, x8, #30
    and     x6, x6, #0x1ff          // GiB of the trampoline start
    cmp     x6, #510
    b.hi    el2_mmuon_keep
    lsl     x4, x6, #30
    orr     x4, x4, x5
    str     x4, [x17, x6, lsl #3]
    add     x6, x6, #1
    movz    x10, #0x4000, lsl #16   // + 1 GiB
    add     x4, x4, x10
    str     x4, [x17, x6, lsl #3]   // the next GiB too (image may straddle)
    dsb     ishst
    mrs     x21, S3_4_C2_C0_0       // keep Limine's TTBR0_EL2/TCR_EL2 for el2_mmuon_fail
    mrs     x22, S3_4_C2_C0_2
    add     x4, x16, x2             // L0 physical
    msr     S3_4_C2_C0_0, x4        // TTBR0_EL2
    mrs     x4, S3_4_C2_C0_2        // TCR_EL2: low half = 48-bit VA, 4K, WB, inner-shareable, walks on
    movz    x6, #0xffbf
    bic     x4, x4, x6
    movz    x6, #0x3510
    orr     x4, x4, x6
    msr     S3_4_C2_C0_2, x4
    isb
    tlbi    alle2
    dsb     sy
    isb
    bic     x10, x8, #0xfff
1:  at      s1e2r, x10
    isb
    mrs     x11, par_el1
    tbnz    x11, #0, el2_mmuon_fail   // not mapped
    ubfx    x11, x11, #12, #36
    lsr     x13, x10, #12
    cmp     x11, x13
    b.ne    el2_mmuon_fail            // mapped, but not identity
    add     x10, x10, #4096
    cmp     x10, x9
    b.ls    1b
    // Clean+invalidate the stub-flag line through its virtual alias, so a dirty
    // line loaded by Limine cannot be evicted over the physical store later.
    adrp    x4, el2_stub_present
    add     x4, x4, :lo12:el2_stub_present
    dc      civac, x4
    mov     x14, #1
    dsb     sy
    isb
    br      x12

el2_mmuon_fail:
    // The probe failed after TTBR0_EL2/TCR_EL2 were rewritten: put Limine's
    // back before the keep path copies them to the EL12 aliases.
    msr     S3_4_C2_C0_0, x21
    msr     S3_4_C2_C0_2, x22
    isb
    tlbi    alle2
    dsb     nsh
    isb
el2_mmuon_keep:
    // Let EL1 read the physical/virtual counter without trapping to EL2,
    // otherwise the timer init later faults into nonexistent EL2 vectors.
    // With HCR_EL2.E2H=1 (Limine under QEMU virtualization=on) CNTHCTL_EL2
    // uses the VHE layout: EL1PCTEN|EL1PTEN are bits 10,11.
    mrs     x5, hcr_el2
    mrs     x4, cnthctl_el2
    tbnz    x5, #34, 1f
    orr     x4, x4, #3              // EL1PCTEN | EL1PCEN
    b       2f
1:  orr     x4, x4, #0xc00          // E2H layout: EL1PCTEN | EL1PTEN
2:  msr     cnthctl_el2, x4
    msr     cntvoff_el2, xzr        // zero virtual counter offset

    // E2H=1 and the MMU on: clearing E2H would flip the live EL2 translation
    // regime under this very fetch (prefetch abort into VBAR 0).  Keep E2H
    // and only clear TGE: EL1 is then a plain EL1 and the EL2 regime is
    // untouched (Linux likewise never changes E2H with the MMU on).
    movz    x4, #0x8000, lsl #16    // HCR_EL2.RW (bit 31): EL1 executes AArch64
    tbz     x5, #34, 3f
    mov     x6, #1
    orr     x4, x4, x6, lsl #34     // keep E2H
    // E2H layout of CPTR_EL2: no FP/SVE/SME trap for EL1 (FPEN|ZEN|SMEN).
    movz    x6, #0x0333, lsl #16
    msr     cptr_el2, x6
3:  msr     hcr_el2, x4
    isb
    tlbi    vmalle1                 // drop EL1&0 entries cached under the old HCR_EL2
    dsb     nsh
    isb

el2_drop_sre:
    // 7. GICv3 system-register interface (see the identical block in the AP
    // stub, arch/aarch64/src/smp.rs): without ICC_SRE_EL2.Enable, EL1's
    // ICC_SRE_EL1 access traps to EL2.  Gated on ID_AA64PFR0_EL1.GIC so a
    // core without the interface never touches the register.
    mrs     x4, id_aa64pfr0_el1
    ubfx    x4, x4, #24, #4
    cbz     x4, el2_sre_done
    mrs     x4, S3_4_C12_C9_5       // ICC_SRE_EL2
    mov     x5, #0x9            // SRE | Enable (0b1001 is not a logical immediate)

    orr     x4, x4, x5
    msr     S3_4_C12_C9_5, x4
    isb
    cbnz    x7, el2_sre_done        // MMU-on path: ICH_HCR_EL2 untouched
    msr     S3_4_C12_C11_0, xzr     // ICH_HCR_EL2 = 0 (no maintenance IRQs, no vGIC)
el2_sre_done:
    // 8. Install the EL2 stub (MMU-off entry only) and record it.  The flag is
    // a plain .data store, like boot_entered_el2 above.
    cbnz    x7, el2_stub_skip
    adrp    x4, el2_stub_vectors
    add     x4, x4, :lo12:el2_stub_vectors
    msr     vbar_el2, x4
    isb
    adrp    x4, el2_stub_present
    add     x4, x4, :lo12:el2_stub_present
    mov     x5, #1
    str     x5, [x4]
    dmb     sy
    dc      civac, x4               // MMU/D-cache may be off: push the store to memory
el2_stub_skip:
    cbnz    x14, el2_tramp_finish

    // Check if we are running at a virtual address (MMU ON)
    adr     x4, at_el1
    tbz     x4, #63, el2_mmu_off    // if bit 63 is 0, MMU is already off

    // MMU on with E2H kept (Limine under virtualization=on): the EL2&0 regime
    // has the EL1 register layouts, so hand Limine's own tables to EL1
    // (translation registers through their _EL12 aliases) and eret to the
    // virtual at_el1 with the EL1 MMU on: limine_entry then runs unchanged.
    mrs     x6, hcr_el2
    tbz     x6, #34, 4f
    mrs     x5, S3_4_C10_C2_0       // MAIR_EL2
    msr     S3_5_C10_C2_0, x5       // MAIR_EL12
    mrs     x5, S3_4_C2_C0_2        // TCR_EL2
    msr     S3_5_C2_C0_2, x5        // TCR_EL12
    mrs     x5, S3_4_C2_C0_0        // TTBR0_EL2
    msr     S3_5_C2_C0_0, x5        // TTBR0_EL12
    mrs     x5, S3_4_C2_C0_1        // TTBR1_EL2
    msr     S3_5_C2_C0_1, x5        // TTBR1_EL12
    mrs     x5, S3_4_C1_C0_0        // SCTLR_EL2
    movz    x9, #0xc000, lsl #16    // EnIA | EnIB (31, 30)
    orr     x9, x9, #(1 << 27)      // | EnDA
    orr     x9, x9, #(1 << 13)      // | EnDB
    bic     x5, x5, x9              // EL1 gets no PAuth enables (HCR_EL2.API/APK clear)
    msr     S3_5_C1_C0_0, x5        // SCTLR_EL12
    mov     x5, #0x3c5              // SPSR_EL2: EL1h, DAIF masked
    msr     spsr_el2, x5
    msr     elr_el2, x4             // virtual at_el1
    isb
    eret

    // Trampoline entry (physical alias, EL2 regime still E2H=1): MMU and
    // D-cache off, then the standard nVHE drop runs from el2_drop_nvhe_regs
    // with x7=0 (HCR_EL2=RW clears E2H, EL2 stub installed).
el2_tramp:
    mrs     x4, sctlr_el2
    bic     x4, x4, #1              // M
    bic     x4, x4, #4              // C
    msr     sctlr_el2, x4
    isb
    mov     x7, xzr
    b       el2_drop_nvhe_regs

    // x15 = virtual at_el1; EL1 MMU state (Limine's) is already programmed.
el2_tramp_finish:
    mov     x5, #0x3c5              // SPSR_EL2: EL1h, DAIF masked
    msr     spsr_el2, x5
    msr     elr_el2, x15
    tlbi    vmalle1
    dsb     nsh
    isb
    eret
el2_tramp_end:
4:
    // MMU is ON: Translate virtual at_el1 to physical address using KERNEL_ADDR_REQUEST
    adrp    x0, KERNEL_ADDR_REQUEST
    add     x0, x0, :lo12:KERNEL_ADDR_REQUEST
    ldr     x1, [x0, #40]             // Response pointer
    cbz     x1, translation_failed
    ldr     x2, [x1, #8]              // physical_base
    ldr     x3, [x1, #16]             // virtual_base
    sub     x4, x4, x3                // at_el1 offset from kernel base
    add     x4, x4, x2                // physical address of at_el1
    b       el2_mmu_off

translation_failed:
    b       translation_failed

el2_mmu_off:
    // Configure SCTLR_EL1 with MMU OFF
    movz    x5, #0x0800             // SCTLR_EL1 reset: RES1 bits set, MMU off
    movk    x5, #0x30d0, lsl #16
    msr     sctlr_el1, x5

    mov     x5, #0x3c5              // SPSR_EL2: return to EL1h, DAIF masked
    msr     spsr_el2, x5
    msr     elr_el2, x4             // x4 contains physical address of at_el1
    isb
    eret

at_el1:

    // Force SP_EL1
    msr     SPSel, #1
    isb
    
    // Check if MMU is on
    mrs     x4, sctlr_el1
    tst     x4, #1
    b.ne    limine_entry

    // ── Direct Boot Path (MMU is OFF) ────────────────────────────────────────

    // 0. Zero BSS *now*, before building page tables.
    //    early_pgtables lives in .bss; once we install it as the live page
    //    table we must never zero it again.  adrp/add is PC-relative, so with
    //    the MMU off it yields the *physical* BSS addresses we can write here.
    //    (The Limine path zeroes BSS later instead — there early_pgtables is
    //    unused, so clearing it is harmless.)
    adrp    x0, __bss_start
    add     x0, x0, :lo12:__bss_start
    adrp    x1, __bss_end
    add     x1, x1, :lo12:__bss_end
direct_bss:
    cmp     x0, x1
    b.ge    direct_bss_done
    str     xzr, [x0], #8
    b       direct_bss
direct_bss_done:


    // 1. MAIR
    mov     x4, #0x04FF
    msr     mair_el1, x4

    // 2. TCR: 48-bit VA, 4KB granule, and a *cacheable* page-table walker.
    //
    // 0x2B5103510 vs the original 0x280100010 sets IRGN0/ORGN0 and IRGN1/ORGN1
    // to Write-Back Write-Allocate and SH0/SH1 to Inner Shareable. Those fields
    // describe how the hardware walker fetches descriptors, and leaving them
    // Non-cacheable is only survivable while SCTLR_EL1.C is clear too.
    //
    // Once the caches are enabled below, the CPU's writes to a page table land
    // in L1 through a Normal Write-Back mapping while a non-cacheable walker
    // reads around the cache and sees stale memory. Every mapping created after
    // that point is invisible to translation: `handle_page_fault` writes a
    // correct PTE, reports success, and EL0 retries the same instruction
    // forever — an infinite fault loop that prints nothing. On this board that
    // was userspace init's very first instruction fetch, faulting at
    // far == elr == its entry point with DFSC 0x04 (level-0 translation fault),
    // "handled" every time.
    //
    // The tables built above are unaffected either way: they are written before
    // the caches come on, so they reach memory regardless. That asymmetry is
    // exactly why the kernel ran perfectly while userspace could not start.
    ldr     x4, =0x2B5103510
    msr     tcr_el1, x4
    isb

    // 3. Setup temporary page tables using early_pgtables
    adrp    x0, early_pgtables
    add     x0, x0, :lo12:early_pgtables
    
    mov     x5, #32768
    mov     x6, x0
clear_pgt:
    str     xzr, [x6], #8
    subs    x5, x5, #8
    b.ne    clear_pgt

    // Level 0 (PGD)
    mov     x5, #0x1003
    add     x5, x0, x5
    str     x5, [x0, #0]
    str     x5, [x0, #2048]
    str     x5, [x0, #4088]

    // Level 1 (PUD)
    add     x6, x0, #0x1000
    movz    x5, #EARLY_LOWMEM_DESC  // 0..1GB (Device on QEMU virt, Normal on RPi5)
    str     x5, [x6, #0]
    ldr     x5, =0x0000000040000701 // 1..2GB (Normal)
    str     x5, [x6, #8]
    ldr     x5, =0x0000000080000701 // 2..3GB (Normal)
    str     x5, [x6, #16]
    ldr     x5, =0x00000000C0000701 // 3..4GB (Normal)
    str     x5, [x6, #24]

    // Physical RAM above 4GiB — PUD entries 4..15 — Normal.
    //
    // The four entries above are exactly enough for QEMU virt, the only
    // machine this path had ever run on. Real hardware is not so small: this
    // Pi 5 reports 128 Gbit of SDRAM (16GiB), and `mm::init_with_map` adds
    // every region the DTB advertises to the buddy allocator. A frame handed
    // out from above 4GiB is then addressed through the HHDM at
    // 0xffff_8000_0000_0000 + phys, lands in an empty PUD slot, and faults —
    // and the fault surfaces inside whatever asked for the frame, nowhere near
    // here, long after the evidence is gone.
    movz    x11, #0x4000, lsl #16       // 1GiB stride
    movz    x8,  #0x0701                // Normal, AF, inner-shareable, block
    movk    x8,  #0x0001, lsl #32       // | phys 4GiB
    mov     x7,  #4
pud_ram_loop:
    str     x8, [x6, x7, lsl #3]
    add     x8, x8, x11
    add     x7, x7, #1
    cmp     x7, #16
    b.lt    pud_ram_loop

    // BCM2712 MMIO — PUD entries 64 and 65 — Device.
    //
    // Entry 65 covers 0x10_4000_0000..0x10_8000_0000, holding both the PL011 at
    // 0x10_7D00_1000 and the GIC-400 at 0x10_7FFF_9000; entry 64 covers the
    // SDHCI controller at 0x10_00FF_F000. `arch::init` does map the UART with
    // `paging::map_4k` before its first print, but only after the buddy
    // allocator is up and the DTB is parsed — too late to report on anything
    // that fails before it, and unable to report on its own failure. Two
    // stores here make the UART reachable from the instant the MMU comes on.
    //
    // Inert on QEMU virt: nothing is backed at 64GiB there and nothing
    // addresses it, because uart::BASE is a per-board compile-time constant.
    movz    x8,  #0x0705                // Device, AF, inner-shareable, block
    movk    x8,  #0x0010, lsl #32       // | phys 0x10_0000_0000
    str     x8,  [x6, #512]             // entry 64
    add     x8,  x8, x11                // + 1GiB
    str     x8,  [x6, #520]             // entry 65
    // The GiB holding this image — 2 MiB blocks, not one 1 GiB block.
    //
    // `early_nomap_a64` takes DTB `no-map` ranges out of the HHDM by
    // splitting the block that covers them, and refuses to split a block
    // the running code, stack or parent table lives in (break-before-make
    // would unmap them under its own feet). With a 1 GiB block that refusal
    // covered the whole GiB the kernel was loaded into — on a Pi 5 RAM GiB 0,
    // where the firmware's own no-map carve-outs sit — so those ranges stayed
    // mapped Normal cacheable. Mapping that GiB through an L2 table here
    // shrinks the refusal to the 2 MiB blocks the image really occupies.
    // Same attributes as the block it replaces (descriptor + n * 2 MiB);
    // the L2 table is early_pgtables page 2 (pages 0/1 are L0/L1).
    // x12-x14 only: x9/x10 belong to EARLY_PUTC, x19 holds the DTB.
    adr     x12, .                      // physical PC (MMU still off)
    lsr     x12, x12, #30               // GiB index of the running image
    ldr     x5,  [x6, x12, lsl #3]      // its 1 GiB block descriptor
    add     x13, x0, #0x2000            // L2 table
    movz    x14, #0x20, lsl #16         // 2 MiB stride
    mov     x7,  #0
l2_image_loop:
    str     x5,  [x13, x7, lsl #3]      // block (bits[1:0] = 01 at L2 too)
    add     x5,  x5, x14
    add     x7,  x7, #1
    cmp     x7,  #512
    b.lt    l2_image_loop
    orr     x5,  x13, #3                // table descriptor
    str     x5,  [x6, x12, lsl #3]

    // Set page tables
    msr     ttbr0_el1, x0
    msr     ttbr1_el1, x0
    isb

    // Invalidate TLB
    tlbi    vmalle1
    dsb     nsh
    isb


    // 4. Enable MMU and SIMD
    // Turn on the MMU *and* the caches together.
    //
    // Enabling only M (as this did) leaves SCTLR_EL1.C clear, and with C clear
    // every data access behaves as Normal Non-cacheable no matter what the page
    // tables say. AArch64's exclusive monitor needs cacheable Normal memory:
    // against non-cacheable memory STXR can fail permanently, so the first
    // `spin::Mutex::lock()` — a compare_exchange retry loop — never completes.
    // On this board that was `mm::buddy::reserve_range`, the kernel's first lock
    // acquisition, hanging with the operands already proven correct.
    //
    // QEMU's TCG implements exclusives regardless of cacheability, which is why
    // the direct-boot path ran for years in emulation with the caches off and
    // could never have worked on a Cortex-A76.
    //
    // Safe to enable here without a set/way invalidate: the arm64 boot protocol
    // requires the loader to hand the kernel a clean, invalidated D-cache, and
    // the page tables and BSS written above went straight to memory while C was
    // still clear, so there are no stale lines to shadow them. `ic iallu` is
    // belt-and-braces for instruction fetch now that I is being set.
    ic      iallu
    dsb     nsh
    isb
    mrs     x4, sctlr_el1
    orr     x4, x4, #(1 << 0)       // M: MMU enable
    orr     x4, x4, #(1 << 2)       // C: data cache + unification, and with it
                                    //    a working exclusive monitor
    orr     x4, x4, #(1 << 12)      // I: instruction cache
    msr     sctlr_el1, x4
    isb
    
    mrs     x5, cpacr_el1
    orr     x5, x5, #(3 << 20)
    msr     cpacr_el1, x5
    isb


    // Transition to high virtual address — land *after* the BSS-zero loop so
    // we don't wipe the page tables we just installed.
    ldr     x4, =setup_stack
    br      x4

limine_entry:
    // FP/SIMD on before any Rust code runs.
    mrs     x2, cpacr_el1
    orr     x2, x2, #(3 << 20)
    msr     cpacr_el1, x2
    isb


    // ── Zero BSS (Limine path only) ──────────────────────────────────────────
    // Limine supplies its own page tables, so clearing all of .bss here (which
    // includes early_pgtables) is safe.
    adrp    x0, __bss_start
    add     x0, x0, :lo12:__bss_start
    adrp    x1, __bss_end
    add     x1, x1, :lo12:__bss_end
bss_loop:
    cmp     x0, x1
    b.ge    bss_done
    str     xzr, [x0], #8
    b       bss_loop
bss_done:

setup_stack:

    // Set up initial stack
    adrp    x1, EARLY_STACK
    add     x1, x1, :lo12:EARLY_STACK
    mov     x2, #0x40000          // EARLY_STACK_SIZE (kernel/src/main.rs)
    add     x2, x2, #0x1000       // + EARLY_STACK_GUARD = EARLY_STACK_TOTAL
    add     x1, x1, x2
    mov     sp, x1


    // Call kernel_main
    mov     x0, x19
    ldr     x1, kernel_main_val
    blr     x1

.align 3
kernel_main_val:
    .quad kernel_main

halt:
    wfe
    b       halt
