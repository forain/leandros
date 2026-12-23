//! Guest code for kvmtest, hand-assembled A64 (little-endian words, one per
//! instruction, the instruction in the trailing comment).
//!
//! GENERATED once from the comments with `llvm-mc -triple=aarch64 -show-encoding`
//! and cross-checked in kvm/host-tests/tests/blob.rs (skipped without llvm-mc).
//! Keep the `0xXXXXXXXX, // asm` line shape: the host test parses it.
//!
//! The guest runs with its MMU off (accesses are Device), PSTATE 0x3c5 (EL1h,
//! DAIF masked), at GPA 0x4000_0000. 0x0900_0000 has no memslot, so every
//! access to it is an MMIO exit. Encodings used:
//!   movz  Rd,#imm16{,lsl#s}  sf 10 100101 hw imm16 Rd   (W: 0x52800000, X: 0xd2800000)
//!   movk  Rd,#imm16,lsl#s    sf 11 100101 hw imm16 Rd   (W: 0x72800000)
//!   str/ldr Wt,[Xn,#imm]     0xb9000000 / 0xb9400000 | imm/4<<10 | Rn<<5 | Rt
//!   hvc #0 = 0xd4000002, wfi = 0xd503207f, b . = 0x14000000
//!   mrs/msr  0xd5300000 / 0xd5100000 | (o0=1)<<19 | op1<<16 | CRn<<12 | CRm<<8 | op2<<5 | Rt
//!   add Xd,Xn,Xm,lsr#i       0x8b400000 | Xm<<16 | i<<10 | Xn<<5 | Xd
//!   add Xd,Xn,#imm{,lsl#12}  0x91000000 | (sh<<22) | imm12<<10 | Xn<<5 | Xd
/// mmio: store 0x42 to an unbacked IPA (write exit), load from it (read exit, host supplies 0x1234), store the loaded value back
pub static MMIO: [u32; 6] = [
    0xd2a12001, // movz x1, #0x900, lsl #16
    0x52800842, // movz w2, #0x42
    0xb9000022, // str w2, [x1]
    0xb9400423, // ldr w3, [x1, #4]
    0xb9000823, // str w3, [x1, #8]
    0x14000000, // b .
];

/// setway: store 0x5a to RAM+0x800, clean and invalidate by set and way, report the word read back by MMIO
pub static SETWAY: [u32; 11] = [
    0x52800b42, // movz w2, #0x5a
    0xd2a80003, // movz x3, #0x4000, lsl #16
    0xb9080062, // str w2, [x3, #0x800]
    0xd2800000, // movz x0, #0
    0xd5087a40, // dc csw, x0
    0xd5087e40, // dc cisw, x0
    0xd5087640, // dc isw, x0
    0xd2a12001, // movz x1, #0x900, lsl #16
    0xb9480064, // ldr w4, [x3, #0x800]
    0xb9000024, // str w4, [x1]
    0x14000000, // b .
];

/// psci: PSCI_VERSION (0x84000000) and an unknown call (0x8400ffff) over HVC, report both results by MMIO
pub static PSCI: [u32; 10] = [
    0xd2a12001, // movz x1, #0x900, lsl #16
    0x52800000, // movz w0, #0
    0x72b08000, // movk w0, #0x8400, lsl #16
    0xd4000002, // hvc #0
    0xb9000820, // str w0, [x1, #8]
    0x529fffe0, // movz w0, #0xffff
    0x72b08000, // movk w0, #0x8400, lsl #16
    0xd4000002, // hvc #0
    0xb9000c20, // str w0, [x1, #12]
    0x14000000, // b .
];

/// wfi: arm CNTV for about 1 ms, WFI, then disable the timer and report 0x57 by MMIO
pub static WFI: [u32; 13] = [
    0xd53be044, // mrs x4, cntvct_el0
    0xd53be005, // mrs x5, cntfrq_el0
    0x8b452884, // add x4, x4, x5, lsr #10
    0xd51be344, // msr cntv_cval_el0, x4
    0xd2800026, // movz x6, #1
    0xd51be326, // msr cntv_ctl_el0, x6
    0xd503207f, // wfi
    0xd2800006, // movz x6, #0
    0xd51be326, // msr cntv_ctl_el0, x6
    0xd2a12001, // movz x1, #0x900, lsl #16
    0x52800ae2, // movz w2, #0x57
    0xb9000c22, // str w2, [x1, #12]
    0x14000000, // b .
];

/// sysoff: PSCI SYSTEM_OFF (0x84000008)
pub static SYSOFF: [u32; 4] = [
    0x52800100, // movz w0, #8
    0x72b08000, // movk w0, #0x8400, lsl #16
    0xd4000002, // hvc #0
    0x14000000, // b .
];

/// spin: branch to self (sigkick, immexit)
pub static SPIN: [u32; 1] = [
    0x14000000, // b .
];

/// memslot: store 0xbabecafe at RAM+0x1000, then SYSTEM_OFF
pub static MEMSLOT: [u32; 9] = [
    0xd2a80001, // movz x1, #0x4000, lsl #16
    0x91400421, // add x1, x1, #1, lsl #12
    0x52995fc2, // movz w2, #0xcafe
    0x72b757c2, // movk w2, #0xbabe, lsl #16
    0xb9000022, // str w2, [x1]
    0x52800100, // movz w0, #8
    0x72b08000, // movk w0, #0x8400, lsl #16
    0xd4000002, // hvc #0
    0x14000000, // b .
];

/// smp vcpu0: PSCI CPU_ON(target 1, entry RAM+0x100, ctx 0x77), report the result by MMIO
pub static SMP0: [u32; 10] = [
    0xd2a12009, // movz x9, #0x900, lsl #16
    0x52800060, // movz w0, #3
    0x72b88000, // movk w0, #0xc400, lsl #16
    0xd2800021, // movz x1, #1
    0xd2a80002, // movz x2, #0x4000, lsl #16
    0x91040042, // add x2, x2, #0x100
    0xd2800ee3, // movz x3, #0x77
    0xd4000002, // hvc #0
    0xb9000d20, // str w0, [x9, #12]
    0x14000000, // b .
];

/// smp vcpu1 (entry RAM+0x100): x0 = context id; report it by MMIO
pub static SMP1: [u32; 3] = [
    0xd2a12009, // movz x9, #0x900, lsl #16
    0xb9001120, // str w0, [x9, #16]
    0x14000000, // b .
];

/// counter: increment the word at RAM+0x1000 forever (a guest that keeps touching its RAM)
pub static COUNTER: [u32; 6] = [
    0xd2a80001, // movz x1, #0x4000, lsl #16
    0x91400421, // add x1, x1, #1, lsl #12
    0xb9400022, // ldr w2, [x1]
    0x11000442, // add w2, w2, #1
    0xb9000022, // str w2, [x1]
    0x17fffffd, // b #-12
];

/// exc undef: VBAR = RAM+0x800, then read an implementation-defined register (HCR_EL2.TIDCP traps it, the
/// hypervisor injects UNDEFINED); the handler is EXC_HANDLER at RAM+0xa00
pub static EXC_UNDEF: [u32; 6] = [
    0xd2a80000, // movz x0, #0x4000, lsl #16
    0xf2810000, // movk x0, #0x800
    0xd518c000, // msr vbar_el1, x0
    0xd5033fdf, // isb
    0xd538f005, // mrs x5, S3_0_C15_C0_0
    0x14000000, // b .
];

/// hostregs: as exc undef with FP, SVE and SME on in CPACR_EL1; the test replaces word 6
pub static EXC_HOSTREG: [u32; 8] = [
    0xd2a80000, // movz x0, #0x4000, lsl #16
    0xf2810000, // movk x0, #0x800
    0xd518c000, // msr vbar_el1, x0
    0xd2a06662, // movz x2, #0x333, lsl #16
    0xd5181042, // msr cpacr_el1, x2
    0xd5033fdf, // isb
    0xd503201f, // nop
    0x14000000, // b .
];

/// exc undef2: as exc undef, but SCTLR_EL1.SPAN cleared and SCTLR_EL1.DSSBS set first
pub static EXC_UNDEF2: [u32; 10] = [
    0xd2a80000, // movz x0, #0x4000, lsl #16
    0xf2810000, // movk x0, #0x800
    0xd518c000, // msr vbar_el1, x0
    0xd5381001, // mrs x1, sctlr_el1
    0x9268f821, // and x1, x1, #0xffffffffff7fffff
    0xb2540021, // orr x1, x1, #0x100000000000
    0xd5181001, // msr sctlr_el1, x1
    0xd5033fdf, // isb
    0xd538f005, // mrs x5, S3_0_C15_C0_0
    0x14000000, // b .
];

/// exc ifetch: VBAR = RAM+0x800, branch to the unbacked IPA 0x0900_0000 (instruction fetch outside any memslot)
pub static EXC_IFETCH: [u32; 7] = [
    0xd2a80000, // movz x0, #0x4000, lsl #16
    0xf2810000, // movk x0, #0x800
    0xd518c000, // msr vbar_el1, x0
    0xd5033fdf, // isb
    0xd2a12001, // movz x1, #0x900, lsl #16
    0xd61f0020, // br x1
    0x14000000, // b .
];

/// exc handler (VBAR+0x200, EL1h): report SPSR, ESR, ELR, FAR by MMIO at +0, +4, +8, +12
pub static EXC_HANDLER: [u32; 10] = [
    0xd2a12001, // movz x1, #0x900, lsl #16
    0xd5384000, // mrs x0, spsr_el1
    0xb9000020, // str w0, [x1]
    0xd5385200, // mrs x0, esr_el1
    0xb9000420, // str w0, [x1, #4]
    0xd5384020, // mrs x0, elr_el1
    0xb9000820, // str w0, [x1, #8]
    0xd5386000, // mrs x0, far_el1
    0xb9000c20, // str w0, [x1, #12]
    0x14000000, // b .
];

/// dirtylog: loop { mask = [RAM+0x800]; for page i in 1..16 with bit i of mask set: write 0xaa to RAM+i*0x1000; MMIO store "round done" }
pub static DIRTY: [u32; 51] = [
    0xd2a80001, // movz x1, #0x4000, lsl #16
    0xb9480022, // ldr w2, [x1, #0x800]
    0x52801543, // movz w3, #0xaa
    0x36080062, // tbz w2, #1, #12
    0x91400424, // add x4, x1, #1, lsl #12
    0xb9000083, // str w3, [x4]
    0x36100062, // tbz w2, #2, #12
    0x91400824, // add x4, x1, #2, lsl #12
    0xb9000083, // str w3, [x4]
    0x36180062, // tbz w2, #3, #12
    0x91400c24, // add x4, x1, #3, lsl #12
    0xb9000083, // str w3, [x4]
    0x36200062, // tbz w2, #4, #12
    0x91401024, // add x4, x1, #4, lsl #12
    0xb9000083, // str w3, [x4]
    0x36280062, // tbz w2, #5, #12
    0x91401424, // add x4, x1, #5, lsl #12
    0xb9000083, // str w3, [x4]
    0x36300062, // tbz w2, #6, #12
    0x91401824, // add x4, x1, #6, lsl #12
    0xb9000083, // str w3, [x4]
    0x36380062, // tbz w2, #7, #12
    0x91401c24, // add x4, x1, #7, lsl #12
    0xb9000083, // str w3, [x4]
    0x36400062, // tbz w2, #8, #12
    0x91402024, // add x4, x1, #8, lsl #12
    0xb9000083, // str w3, [x4]
    0x36480062, // tbz w2, #9, #12
    0x91402424, // add x4, x1, #9, lsl #12
    0xb9000083, // str w3, [x4]
    0x36500062, // tbz w2, #10, #12
    0x91402824, // add x4, x1, #10, lsl #12
    0xb9000083, // str w3, [x4]
    0x36580062, // tbz w2, #11, #12
    0x91402c24, // add x4, x1, #11, lsl #12
    0xb9000083, // str w3, [x4]
    0x36600062, // tbz w2, #12, #12
    0x91403024, // add x4, x1, #12, lsl #12
    0xb9000083, // str w3, [x4]
    0x36680062, // tbz w2, #13, #12
    0x91403424, // add x4, x1, #13, lsl #12
    0xb9000083, // str w3, [x4]
    0x36700062, // tbz w2, #14, #12
    0x91403824, // add x4, x1, #14, lsl #12
    0xb9000083, // str w3, [x4]
    0x36780062, // tbz w2, #15, #12
    0x91403c24, // add x4, x1, #15, lsl #12
    0xb9000083, // str w3, [x4]
    0xd2a12005, // movz x5, #0x900, lsl #16
    0xb90000a3, // str w3, [x5]
    0x17ffffce, // b #-200
];

/// vtimerimask: arm CNTV (ENABLE|IMASK) ~1 ms out, spin until ISTATUS, report 0x11 by MMIO, MMIO read (host gate), unmask (ENABLE), report 0x22
pub static VTIMER_IMASK: [u32; 17] = [
    0xd53be044, // mrs x4, cntvct_el0
    0xd53be005, // mrs x5, cntfrq_el0
    0x8b452884, // add x4, x4, x5, lsr #10
    0xd51be344, // msr cntv_cval_el0, x4
    0xd2800066, // movz x6, #3
    0xd51be326, // msr cntv_ctl_el0, x6
    0xd53be327, // mrs x7, cntv_ctl_el0
    0x3617ffe7, // tbz w7, #2, #-4
    0xd2a12001, // movz x1, #0x900, lsl #16
    0x52800222, // movz w2, #0x11
    0xb9000c22, // str w2, [x1, #12]
    0xb9401023, // ldr w3, [x1, #16]
    0xd2800026, // movz x6, #1
    0xd51be326, // msr cntv_ctl_el0, x6
    0x52800442, // movz w2, #0x22
    0xb9000c22, // str w2, [x1, #12]
    0x14000000, // b .
];

/// vtimerrun: arm CNTV ~1 ms out, spin until ISTATUS, report 0x11; re-arm ~1 ms out, spin ~5 ms (timer expires mid-run, never rearmed), report 0x22
pub static VTIMER_RUN: [u32; 22] = [
    0xd53be005, // mrs x5, CNTFRQ_EL0
    0xd34afca5, // lsr x5, x5, #10
    0xd53be044, // mrs x4, CNTVCT_EL0
    0x8b050084, // add x4, x4, x5
    0xd51be344, // msr CNTV_CVAL_EL0, x4
    0xd2800026, // mov x6, #1
    0xd51be326, // msr CNTV_CTL_EL0, x6
    0xd53be327, // mrs x7, CNTV_CTL_EL0
    0x3617ffe7, // tbz w7, #2, #-4
    0xd2a12001, // mov x1, #150994944
    0x52800222, // mov w2, #17
    0xb9000c22, // str w2, [x1, #12]
    0xd53be044, // mrs x4, CNTVCT_EL0
    0x8b050084, // add x4, x4, x5
    0xd51be344, // msr CNTV_CVAL_EL0, x4
    0x8b050889, // add x9, x4, x5, lsl #2
    0xd53be047, // mrs x7, CNTVCT_EL0
    0xeb0900ff, // cmp x7, x9
    0x54ffffc3, // b.lo #-8
    0x52800442, // mov w2, #34
    0xb9000c22, // str w2, [x1, #12]
    0x14000000, // b .
];

/// sgi1r: enable system registers, write ICC_SGI1R_EL1 (INTID 3 to the vCPU with Aff0=1; traps via HCR_EL2.IMO), report 0x5a
pub static SGI1R: [u32; 9] = [
    0xd2800020, // movz x0, #1
    0xd518cca0, // msr ICC_SRE_EL1, x0
    0xd2800043, // movz x3, #2
    0xf2a06003, // movk x3, #0x300, lsl #16
    0xd518cba3, // msr ICC_SGI1R_EL1, x3
    0xd2a12001, // movz x1, #0x900, lsl #16
    0x52800b42, // movz w2, #0x5a
    0xb9000c22, // str w2, [x1, #12]
    0x14000000, // b .
];

/// s1ptwaf prologue (MMU off): report ID_AA64MMFR1.HAFDBS by MMIO, then program MAIR/TCR/TTBR0 from x1..x3 (host-set),
/// turn the stage-1 MMU on and branch to x5. x9 = MMIO base on exit, for the code the host places at x5.
pub static S1PTW_PRE: [u32; 13] = [
    0xd5380720, // mrs x0, ID_AA64MMFR1_EL1
    0xd3400c00, // ubfx x0, x0, #0, #4
    0xd2a12009, // movz x9, #0x900, lsl #16
    0xb9000120, // str w0, [x9]
    0xd518a201, // msr MAIR_EL1, x1
    0xd5182042, // msr TCR_EL1, x2
    0xd5182003, // msr TTBR0_EL1, x3
    0xd5033fdf, // isb
    0xd5381004, // mrs x4, SCTLR_EL1
    0xb2400084, // orr x4, x4, #1
    0xd5181004, // msr SCTLR_EL1, x4
    0xd5033fdf, // isb
    0xd61f00a0, // br x5
];

/// s1ptwaf code page executed through the AF=0 L3 entry: report 0x5a
pub static S1PTW_EXEC: [u32; 3] = [
    0x52800b42, // movz w2, #0x5a
    0xb9000122, // str w2, [x9]
    0x14000000, // b .
];

/// s1ptwaf data case: load through the AF=0 L3 entry (x7), report the loaded value
pub static S1PTW_LOAD: [u32; 3] = [
    0xb94000e6, // ldr w6, [x7]
    0xb9000126, // str w6, [x9]
    0x14000000, // b .
];

/// s1ptwhd: store through a clean writable L3 entry (x7), read it back, report the value
pub static S1PTW_STORE: [u32; 5] = [
    0x52800b46, // movz w6, #0x5a
    0xb90000e6, // str w6, [x7]
    0xb94000e8, // ldr w8, [x7]
    0xb9000128, // str w8, [x9]
    0x14000000, // b .
];

/// asidvcpu: load from the VA in x7 and report it, forever
pub static LOAD_LOOP: [u32; 3] = [
    0xb94000e6, // ldr w6, [x7]
    0xb9000126, // str w6, [x9]
    0x17fffffe, // b #-8
];

/// s1ptwro prologue (MMU off): like S1PTW_PRE plus VBAR_EL1 = x6 (host-set); no HAFDBS report.
pub static S1PTWRO_PRE: [u32; 12] = [
    0xd2a12009, // movz x9, #0x900, lsl #16
    0xd518a201, // msr MAIR_EL1, x1
    0xd5182042, // msr TCR_EL1, x2
    0xd5182003, // msr TTBR0_EL1, x3
    0xd518c006, // msr VBAR_EL1, x6
    0xd5033fdf, // isb
    0xd5381004, // mrs x4, SCTLR_EL1
    0xb2400084, // orr x4, x4, #1
    0xd5181004, // msr SCTLR_EL1, x4
    0xd5033fdf, // isb
    0xd61f00a0, // br x5
    0xd503201f, // nop
];

/// s1ptwro vector stub at VBAR+0x200 (current EL, SPx, sync): report ESR_EL1
pub static S1PTWRO_VEC: [u32; 3] = [
    0xd5385202, // mrs x2, ESR_EL1
    0xb9000122, // str w2, [x9]
    0x14000000, // b .
];
/// excmte guest (MMU on, Tagged RAM, x9 = MMIO base from S1PTWRO_PRE): report ID_AA64PFR1.MTE, enable ATA + sync tag checks, set GCR_EL1, tag a granule with STG, matching access, mismatched access (tag check fault handled by EXCMTE_VEC), TCO suppresses it, then an injected UNDEF (TIDCP trap), then (after the host re-pinned the same frame) a matching access again, then (host fork) a write to the CoW-shared tagged page and a matching access
pub static EXCMTE: [u32; 46] = [
    0xd5380420, // mrs x0, ID_AA64PFR1_EL1
    0xd3482c00, // ubfx x0, x0, #8, #4
    0xb9000120, // str w0, [x9]
    0xd5381004, // mrs x4, sctlr_el1
    0xb2550084, // orr x4, x4, #(1 << 43)
    0xb2580084, // orr x4, x4, #(1 << 40)
    0xd5181004, // msr sctlr_el1, x4
    0xd5033fdf, // isb
    0xd2802040, // mov x0, #0x102
    0xd51810c0, // msr S3_0_C1_C0_6, x0
    0xd2a8000a, // movz x10, #0x4000, lsl #16
    0xf298000a, // movk x10, #0xc000
    0xd2800067, // mov x7, #3
    0xd3481ce7, // lsl x7, x7, #56
    0xaa070140, // orr x0, x10, x7
    0xd9200800, // stg x0, [x0]
    0x52800ee2, // mov w2, #0x77
    0xb9000002, // str w2, [x0]
    0xb9400003, // ldr w3, [x0]
    0x52800222, // mov w2, #0x11
    0xb9000522, // str w2, [x9, #4]
    0xd28000a7, // mov x7, #5
    0xd3481ce7, // lsl x7, x7, #56
    0xaa070141, // orr x1, x10, x7
    0xb9400023, // ldr w3, [x1]
    0xd503419f, // msr tco, #1
    0xb9400023, // ldr w3, [x1]
    0xd503409f, // msr tco, #0
    0x52800442, // mov w2, #0x22
    0xb9000d22, // str w2, [x9, #12]
    0xd538f005, // mrs x5, S3_0_C15_C0_0
    0x52800b42, // mov w2, #0x5a
    0xb9001522, // str w2, [x9, #20]
    0x52800662, // mov w2, #0x33
    0xb9001922, // str w2, [x9, #24]
    0xb9400003, // ldr w3, [x0]
    0x52800cc2, // mov w2, #0x66
    0xb9001d22, // str w2, [x9, #28]
    0x52800882, // mov w2, #0x44
    0xb9002122, // str w2, [x9, #32]
    0x52800aa2, // mov w2, #0x55
    0xb9000002, // str w2, [x0]
    0xb9400003, // ldr w3, [x0]
    0x52801102, // mov w2, #0x88
    0xb9002522, // str w2, [x9, #36]
    0x14000000, // b .
];

/// excmte vector at VBAR+0x200: report ESR_EL1 (+8) and PSTATE.TCO (+16), skip the instruction
pub static EXCMTE_VEC: [u32; 10] = [
    0xd538520d, // mrs x13, esr_el1
    0xb900092d, // str w13, [x9, #8]
    0xd53b42ee, // mrs x14, tco
    0xd359fdce, // lsr x14, x14, #25
    0x120001ce, // and w14, w14, #1
    0xb900112e, // str w14, [x9, #16]
    0xd538402f, // mrs x15, elr_el1
    0x910011ef, // add x15, x15, #4
    0xd518402f, // msr elr_el1, x15
    0xd69f03e0, // eret
];

/// exitbench HVC: 100000 x PSCI_VERSION over HVC (handled in the kernel, no userspace exit), then one MMIO write to end
pub static HVCBENCH: [u32; 9] = [
    0xd2a12001, // movz x1, #0x900, lsl #16
    0x5290d404, // movz w4, #0x86a0
    0x72a00024, // movk w4, #1, lsl #16
    0xd2b08000, // movz x0, #0x8400, lsl #16
    0xd4000002, // hvc #0
    0xf1000484, // subs x4, x4, #1
    0x54ffffa1, // b.ne #-12
    0xb9000022, // str w2, [x1]
    0x14000000, // b .
];

/// exitbench MMIO: store to an unbacked IPA forever (every KVM_RUN returns one MMIO write exit)
pub static MMIOBENCH: [u32; 3] = [
    0xd2a12001, // movz x1, #0x900, lsl #16
    0xb9000022, // str w2, [x1]
    0x17ffffff, // b #-4
];

