//! VMCB layout (AMD APM Vol. 2 appendix B "Layout of VMCB"), intercept bits, exit codes, and the
//! consistency checks VMRUN applies (APM 15.5.1). Offsets are asserted at compile time.
use core::mem::{offset_of, size_of};

/// Intercept word indices (control area offsets 0x00..0x18, one u32 each).
pub const W_CR: usize = 0;
pub const W_DR: usize = 1;
pub const W_EXC: usize = 2;
pub const W3: usize = 3;
pub const W4: usize = 4;
pub const W5: usize = 5;

/// Word 3 (offset 0x0C): bit k intercepts exit code 0x60 + k.
pub mod w3 {
    pub const INTR: u32 = 1 << 0; pub const NMI: u32 = 1 << 1; pub const SMI: u32 = 1 << 2;
    pub const INIT: u32 = 1 << 3; pub const VINTR: u32 = 1 << 4; pub const SELECTIVE_CR0: u32 = 1 << 5;
    pub const STORE_IDTR: u32 = 1 << 6; pub const STORE_GDTR: u32 = 1 << 7; pub const STORE_LDTR: u32 = 1 << 8;
    pub const STORE_TR: u32 = 1 << 9; pub const LOAD_IDTR: u32 = 1 << 10; pub const LOAD_GDTR: u32 = 1 << 11;
    pub const LOAD_LDTR: u32 = 1 << 12; pub const LOAD_TR: u32 = 1 << 13; pub const RDTSC: u32 = 1 << 14;
    pub const RDPMC: u32 = 1 << 15; pub const PUSHF: u32 = 1 << 16; pub const POPF: u32 = 1 << 17;
    pub const CPUID: u32 = 1 << 18; pub const RSM: u32 = 1 << 19; pub const IRET: u32 = 1 << 20;
    pub const INTN: u32 = 1 << 21; pub const INVD: u32 = 1 << 22; pub const PAUSE: u32 = 1 << 23;
    pub const HLT: u32 = 1 << 24; pub const INVLPG: u32 = 1 << 25; pub const INVLPGA: u32 = 1 << 26;
    pub const IOIO_PROT: u32 = 1 << 27; pub const MSR_PROT: u32 = 1 << 28; pub const TASK_SWITCH: u32 = 1 << 29;
    pub const FERR_FREEZE: u32 = 1 << 30; pub const SHUTDOWN: u32 = 1 << 31;
}
/// Word 4 (offset 0x10): bit k intercepts exit code 0x80 + k; bits 16..31 are the CR0-15 write traps.
pub mod w4 {
    pub const VMRUN: u32 = 1 << 0; pub const VMMCALL: u32 = 1 << 1; pub const VMLOAD: u32 = 1 << 2;
    pub const VMSAVE: u32 = 1 << 3; pub const STGI: u32 = 1 << 4; pub const CLGI: u32 = 1 << 5;
    pub const SKINIT: u32 = 1 << 6; pub const RDTSCP: u32 = 1 << 7; pub const ICEBP: u32 = 1 << 8;
    pub const WBINVD: u32 = 1 << 9; pub const MONITOR: u32 = 1 << 10; pub const MWAIT: u32 = 1 << 11;
    pub const MWAIT_COND: u32 = 1 << 12; pub const XSETBV: u32 = 1 << 13; pub const RDPRU: u32 = 1 << 14;
    pub const EFER_WRITE: u32 = 1 << 15;
    pub const CR_WRITE_TRAP_SHIFT: u32 = 16;
}
/// Word 5 (offset 0x14): bit k intercepts exit code 0xA0 + k.
pub mod w5 {
    pub const INVLPGB: u32 = 1 << 0; pub const ILLEGAL_INVLPGB: u32 = 1 << 1; pub const INVPCID: u32 = 1 << 2;
    pub const MCOMMIT: u32 = 1 << 3; pub const TLBSYNC: u32 = 1 << 4; pub const BUS_LOCK: u32 = 1 << 5;
    pub const IDLE_HLT: u32 = 1 << 6;
}

/// Exit codes (APM Vol. 2 appendix C).
pub mod exit {
    pub const READ_CR0: u64 = 0x00;
    pub const WRITE_CR0: u64 = 0x10;
    pub const READ_DR0: u64 = 0x20;
    pub const WRITE_DR0: u64 = 0x30;
    /// Exception vector n: 0x40 + n.
    pub const EXCP_BASE: u64 = 0x40;
    pub const INTR: u64 = 0x60; pub const NMI: u64 = 0x61; pub const SMI: u64 = 0x62; pub const INIT: u64 = 0x63;
    pub const VINTR: u64 = 0x64; pub const CR0_SEL_WRITE: u64 = 0x65;
    pub const IDTR_READ: u64 = 0x66; pub const GDTR_READ: u64 = 0x67; pub const LDTR_READ: u64 = 0x68; pub const TR_READ: u64 = 0x69;
    pub const IDTR_WRITE: u64 = 0x6a; pub const GDTR_WRITE: u64 = 0x6b; pub const LDTR_WRITE: u64 = 0x6c; pub const TR_WRITE: u64 = 0x6d;
    pub const RDTSC: u64 = 0x6e; pub const RDPMC: u64 = 0x6f; pub const PUSHF: u64 = 0x70; pub const POPF: u64 = 0x71;
    pub const CPUID: u64 = 0x72; pub const RSM: u64 = 0x73; pub const IRET: u64 = 0x74; pub const SWINT: u64 = 0x75;
    pub const INVD: u64 = 0x76; pub const PAUSE: u64 = 0x77; pub const HLT: u64 = 0x78; pub const INVLPG: u64 = 0x79;
    pub const INVLPGA: u64 = 0x7a; pub const IOIO: u64 = 0x7b; pub const MSR: u64 = 0x7c; pub const TASK_SWITCH: u64 = 0x7d;
    pub const FERR_FREEZE: u64 = 0x7e; pub const SHUTDOWN: u64 = 0x7f;
    pub const VMRUN: u64 = 0x80; pub const VMMCALL: u64 = 0x81; pub const VMLOAD: u64 = 0x82; pub const VMSAVE: u64 = 0x83;
    pub const STGI: u64 = 0x84; pub const CLGI: u64 = 0x85; pub const SKINIT: u64 = 0x86; pub const RDTSCP: u64 = 0x87;
    pub const ICEBP: u64 = 0x88; pub const WBINVD: u64 = 0x89; pub const MONITOR: u64 = 0x8a; pub const MWAIT: u64 = 0x8b;
    pub const MWAIT_COND: u64 = 0x8c; pub const XSETBV: u64 = 0x8d; pub const RDPRU: u64 = 0x8e; pub const EFER_WRITE_TRAP: u64 = 0x8f;
    /// CRn write trap (after the write): 0x90 + n.
    pub const CR_WRITE_TRAP_BASE: u64 = 0x90;
    pub const INVLPGB: u64 = 0xa0; pub const ILLEGAL_INVLPGB: u64 = 0xa1; pub const INVPCID: u64 = 0xa2;
    pub const MCOMMIT: u64 = 0xa3; pub const TLBSYNC: u64 = 0xa4; pub const BUS_LOCK: u64 = 0xa5; pub const IDLE_HLT: u64 = 0xa6;
    pub const NPF: u64 = 0x400;
    pub const AVIC_INCOMPLETE_IPI: u64 = 0x401;
    pub const AVIC_UNACCELERATED_ACCESS: u64 = 0x402;
    pub const VMGEXIT: u64 = 0x403;
    pub const INVALID: u64 = u64::MAX;
    pub const BUSY: u64 = u64::MAX - 1;
    pub const IDLE_REQUIRED: u64 = u64::MAX - 2;
    pub const INVALID_PMC: u64 = u64::MAX - 3;
}

/// `int_ctl` (offset 0x60) bits.
pub mod int_ctl {
    pub const V_TPR_MASK: u32 = 0xff;
    pub const V_IRQ: u32 = 1 << 8;
    pub const V_GIF: u32 = 1 << 9;
    pub const V_NMI: u32 = 1 << 11;
    pub const V_NMI_MASK: u32 = 1 << 12;
    pub const V_INTR_PRIO_SHIFT: u32 = 16;
    pub const V_INTR_PRIO_MASK: u32 = 0xf << 16;
    pub const V_IGN_TPR: u32 = 1 << 20;
    pub const V_INTR_MASKING: u32 = 1 << 24;
    pub const V_GIF_ENABLE: u32 = 1 << 25;
    pub const V_NMI_ENABLE: u32 = 1 << 26;
    pub const AVIC_ENABLE: u32 = 1 << 31;
}
/// `int_state` (offset 0x68) bits.
pub const INT_STATE_SHADOW: u64 = 1 << 0;
pub const INT_STATE_GUEST_MASK: u64 = 1 << 1;
/// `nested_ctl` (offset 0x90) bits.
pub const NESTED_CTL_NP_ENABLE: u64 = 1 << 0;
pub const NESTED_CTL_SEV: u64 = 1 << 1;
pub const NESTED_CTL_SEV_ES: u64 = 1 << 2;
/// `virt_ext` (offset 0xB8) bits.
pub const VIRT_EXT_LBR: u64 = 1 << 0;
pub const VIRT_EXT_VMLOAD_VMSAVE: u64 = 1 << 1;
/// `tlb_ctl` (offset 0x5C) values.
pub mod tlb_ctl {
    pub const DO_NOTHING: u8 = 0;
    pub const FLUSH_ALL_ASID: u8 = 1;
    pub const FLUSH_ASID: u8 = 3;
    pub const FLUSH_ASID_LOCAL: u8 = 7;
}
/// VMCB clean bits (offset 0xC0).
pub mod clean {
    pub const I: u32 = 1 << 0; pub const IOPM: u32 = 1 << 1; pub const ASID: u32 = 1 << 2;
    pub const TPR: u32 = 1 << 3; pub const NP: u32 = 1 << 4; pub const CRX: u32 = 1 << 5;
    pub const DRX: u32 = 1 << 6; pub const DT: u32 = 1 << 7; pub const SEG: u32 = 1 << 8;
    pub const CR2: u32 = 1 << 9; pub const LBR: u32 = 1 << 10; pub const AVIC: u32 = 1 << 11;
    pub const CET: u32 = 1 << 12;
    /// Every bit this layout defines.
    pub const ALL: u32 = (1 << 13) - 1;
}
/// Exit info 1 of an NPF (APM 15.25.6): error-code bits.
pub mod npf {
    pub const PRESENT: u64 = 1 << 0;
    pub const WRITE: u64 = 1 << 1;
    pub const USER: u64 = 1 << 2;
    pub const RSVD: u64 = 1 << 3;
    pub const FETCH: u64 = 1 << 4;
    /// Fault on the final guest physical address (vs. on a guest page-table walk access).
    pub const GPA: u64 = 1 << 32;
    pub const GPT: u64 = 1 << 33;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmcbSeg { pub selector: u16, pub attrib: u16, pub limit: u32, pub base: u64 }

/// Control area, offsets 0x000..0x400.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VmcbControl {
    pub intercepts: [u32; 6],           // 0x000: CR, DR, exceptions, word3, word4, word5
    pub reserved_1: [u32; 9],           // 0x018
    pub pause_filter_thresh: u16,       // 0x03C
    pub pause_filter_count: u16,        // 0x03E
    pub iopm_base_pa: u64,              // 0x040
    pub msrpm_base_pa: u64,             // 0x048
    pub tsc_offset: u64,                // 0x050
    pub asid: u32,                      // 0x058
    pub tlb_ctl: u8,                    // 0x05C
    pub reserved_2: [u8; 3],            // 0x05D
    pub int_ctl: u32,                   // 0x060
    pub int_vector: u32,                // 0x064
    pub int_state: u32,                 // 0x068
    pub reserved_3: u32,                // 0x06C
    pub exit_code: u64,                 // 0x070
    pub exit_info_1: u64,               // 0x078
    pub exit_info_2: u64,               // 0x080
    pub exit_int_info: u32,             // 0x088
    pub exit_int_info_err: u32,         // 0x08C
    pub nested_ctl: u64,                // 0x090
    pub avic_vapic_bar: u64,            // 0x098
    pub ghcb_gpa: u64,                  // 0x0A0
    pub event_inj: u32,                 // 0x0A8
    pub event_inj_err: u32,             // 0x0AC
    pub nested_cr3: u64,                // 0x0B0
    pub virt_ext: u64,                  // 0x0B8
    pub clean: u32,                     // 0x0C0
    pub reserved_5: u32,                // 0x0C4
    pub next_rip: u64,                  // 0x0C8
    pub insn_len: u8,                   // 0x0D0
    pub insn_bytes: [u8; 15],           // 0x0D1
    pub avic_backing_page: u64,         // 0x0E0
    pub reserved_6: [u8; 8],            // 0x0E8
    pub avic_logical_id: u64,           // 0x0F0
    pub avic_physical_id: u64,          // 0x0F8
    pub reserved_7: [u8; 8],            // 0x100
    pub vmsa_pa: u64,                   // 0x108
    pub reserved_8: [u8; 16],           // 0x110
    pub bus_lock_counter: u16,          // 0x120
    pub reserved_9: [u8; 22],           // 0x122
    pub allowed_sev_features: u64,      // 0x138
    pub guest_sev_features: u64,        // 0x140
    pub reserved_10: [u8; 664],         // 0x148
    pub reserved_sw: [u8; 32],          // 0x3E0
}

/// State save area, offsets 0x400..0x1000 (offsets below are relative to the area; absolute = +0x400).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VmcbSave {
    pub es: VmcbSeg,                    // 0x000
    pub cs: VmcbSeg,                    // 0x010
    pub ss: VmcbSeg,                    // 0x020
    pub ds: VmcbSeg,                    // 0x030
    pub fs: VmcbSeg,                    // 0x040
    pub gs: VmcbSeg,                    // 0x050
    pub gdtr: VmcbSeg,                  // 0x060 (selector/attrib unused)
    pub ldtr: VmcbSeg,                  // 0x070
    pub idtr: VmcbSeg,                  // 0x080 (selector/attrib unused)
    pub tr: VmcbSeg,                    // 0x090
    pub reserved_1: [u8; 43],           // 0x0A0
    pub cpl: u8,                        // 0x0CB
    pub reserved_2: [u8; 4],            // 0x0CC
    pub efer: u64,                      // 0x0D0
    pub reserved_3: [u8; 112],          // 0x0D8
    pub cr4: u64,                       // 0x148
    pub cr3: u64,                       // 0x150
    pub cr0: u64,                       // 0x158
    pub dr7: u64,                       // 0x160
    pub dr6: u64,                       // 0x168
    pub rflags: u64,                    // 0x170
    pub rip: u64,                       // 0x178
    pub reserved_4: [u8; 88],           // 0x180
    pub rsp: u64,                       // 0x1D8
    pub s_cet: u64,                     // 0x1E0
    pub ssp: u64,                       // 0x1E8
    pub isst_addr: u64,                 // 0x1F0
    pub rax: u64,                       // 0x1F8
    pub star: u64,                      // 0x200
    pub lstar: u64,                     // 0x208
    pub cstar: u64,                     // 0x210
    pub sfmask: u64,                    // 0x218
    pub kernel_gs_base: u64,            // 0x220
    pub sysenter_cs: u64,               // 0x228
    pub sysenter_esp: u64,              // 0x230
    pub sysenter_eip: u64,              // 0x238
    pub cr2: u64,                       // 0x240
    pub reserved_5: [u8; 32],           // 0x248
    pub g_pat: u64,                     // 0x268
    pub dbgctl: u64,                    // 0x270
    pub br_from: u64,                   // 0x278
    pub br_to: u64,                     // 0x280
    pub last_excp_from: u64,            // 0x288
    pub last_excp_to: u64,              // 0x290
    pub reserved_7: [u8; 72],           // 0x298
    pub spec_ctrl: u32,                 // 0x2E0
    pub reserved_tail: [u8; 0xC00 - 0x2E4], // 0x2E4: SEV-ES-only registers, unused without SEV
}

#[repr(C, align(4096))]
#[derive(Clone, Copy)]
pub struct Vmcb {
    pub control: VmcbControl,
    pub save: VmcbSave,
}

impl Vmcb {
    pub const fn zeroed() -> Vmcb { unsafe { core::mem::zeroed() } }
}

pub const SAVE_OFF: usize = 0x400;

const _: () = {
    assert!(size_of::<VmcbSeg>() == 16);
    assert!(size_of::<VmcbControl>() == 0x400);
    assert!(size_of::<VmcbSave>() == 0xC00);
    assert!(size_of::<Vmcb>() == 4096);
    assert!(offset_of!(Vmcb, save) == SAVE_OFF);
    macro_rules! c { ($f:ident, $o:expr) => { assert!(offset_of!(VmcbControl, $f) == $o); }; }
    c!(intercepts, 0x000); c!(pause_filter_thresh, 0x03C); c!(pause_filter_count, 0x03E);
    c!(iopm_base_pa, 0x040); c!(msrpm_base_pa, 0x048); c!(tsc_offset, 0x050); c!(asid, 0x058);
    c!(tlb_ctl, 0x05C); c!(int_ctl, 0x060); c!(int_vector, 0x064); c!(int_state, 0x068);
    c!(exit_code, 0x070); c!(exit_info_1, 0x078); c!(exit_info_2, 0x080);
    c!(exit_int_info, 0x088); c!(exit_int_info_err, 0x08C); c!(nested_ctl, 0x090);
    c!(avic_vapic_bar, 0x098); c!(ghcb_gpa, 0x0A0); c!(event_inj, 0x0A8); c!(event_inj_err, 0x0AC);
    c!(nested_cr3, 0x0B0); c!(virt_ext, 0x0B8); c!(clean, 0x0C0); c!(next_rip, 0x0C8);
    c!(insn_len, 0x0D0); c!(insn_bytes, 0x0D1); c!(avic_backing_page, 0x0E0);
    c!(avic_logical_id, 0x0F0); c!(avic_physical_id, 0x0F8); c!(vmsa_pa, 0x108);
    c!(bus_lock_counter, 0x120); c!(allowed_sev_features, 0x138); c!(guest_sev_features, 0x140);
    c!(reserved_sw, 0x3E0);
    macro_rules! s { ($f:ident, $o:expr) => { assert!(offset_of!(VmcbSave, $f) == $o); }; }
    s!(es, 0x000); s!(cs, 0x010); s!(ss, 0x020); s!(ds, 0x030); s!(fs, 0x040); s!(gs, 0x050);
    s!(gdtr, 0x060); s!(ldtr, 0x070); s!(idtr, 0x080); s!(tr, 0x090); s!(cpl, 0x0CB); s!(efer, 0x0D0);
    s!(cr4, 0x148); s!(cr3, 0x150); s!(cr0, 0x158); s!(dr7, 0x160); s!(dr6, 0x168);
    s!(rflags, 0x170); s!(rip, 0x178); s!(rsp, 0x1D8); s!(s_cet, 0x1E0); s!(ssp, 0x1E8);
    s!(isst_addr, 0x1F0); s!(rax, 0x1F8); s!(star, 0x200); s!(lstar, 0x208); s!(cstar, 0x210);
    s!(sfmask, 0x218); s!(kernel_gs_base, 0x220); s!(sysenter_cs, 0x228); s!(sysenter_esp, 0x230);
    s!(sysenter_eip, 0x238); s!(cr2, 0x240); s!(g_pat, 0x268); s!(dbgctl, 0x270); s!(br_from, 0x278);
    s!(br_to, 0x280); s!(last_excp_from, 0x288); s!(last_excp_to, 0x290); s!(spec_ctrl, 0x2E0);
};

// ── control-area intercept accessors ────────────────────────────────────────────────────────────

impl VmcbControl {
    pub fn set_intercept(&mut self, word: usize, bits: u32) { self.intercepts[word] |= bits; }
    pub fn clear_intercept(&mut self, word: usize, bits: u32) { self.intercepts[word] &= !bits; }
    pub fn intercepted(&self, word: usize, bits: u32) -> bool { self.intercepts[word] & bits == bits }
    pub fn intercept_cr_read(&mut self, n: u32) { self.intercepts[W_CR] |= 1 << n; }
    pub fn intercept_cr_write(&mut self, n: u32) { self.intercepts[W_CR] |= 1 << (16 + n); }
    pub fn intercept_dr_read(&mut self, n: u32) { self.intercepts[W_DR] |= 1 << n; }
    pub fn intercept_dr_write(&mut self, n: u32) { self.intercepts[W_DR] |= 1 << (16 + n); }
    pub fn intercept_exception(&mut self, vec: u32) { self.intercepts[W_EXC] |= 1 << vec; }
}

/// Exit code for "the guest wrote CRn" (intercept before the write).
pub const fn exit_cr_write(n: u64) -> u64 { exit::WRITE_CR0 + n }

// ── VMRUN consistency checks (APM 15.5.1) ───────────────────────────────────────────────────────

pub const EFER_SCE: u64 = 1 << 0;
pub const EFER_LME: u64 = 1 << 8;
pub const EFER_LMA: u64 = 1 << 10;
pub const EFER_NXE: u64 = 1 << 11;
pub const EFER_SVME: u64 = 1 << 12;
pub const EFER_LMSLE: u64 = 1 << 13;
pub const EFER_FFXSR: u64 = 1 << 14;
pub const EFER_TCE: u64 = 1 << 15;
pub const EFER_AIBRSE: u64 = 1 << 21;
/// EFER bits that are not reserved.
pub const EFER_VALID: u64 = EFER_SCE | EFER_LME | EFER_LMA | EFER_NXE | EFER_SVME | EFER_LMSLE | EFER_FFXSR | EFER_TCE | EFER_AIBRSE;
pub const CR0_PE: u64 = 1 << 0;
pub const CR0_NW: u64 = 1 << 29;
pub const CR0_CD: u64 = 1 << 30;
pub const CR0_PG: u64 = 1 << 31;
pub const CR4_PAE: u64 = 1 << 5;

/// Why VMRUN would fail with VMEXIT_INVALID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    EferSvmeClear,
    EferReserved,
    Cr0CdNw,
    Cr0High,
    Cr3Reserved,
    Cr4High,
    Dr6High,
    Dr7High,
    LongModeNoPae,
    LongModeNoPe,
    CsLAndD,
    VmrunNotIntercepted,
    AsidZero,
    NptBadCr3,
    IopmBad,
    MsrpmBad,
    EventInj,
}

fn pa_ok(pa: u64, maxphys: u32) -> bool { pa & 0xfff == 0 && (maxphys >= 64 || pa >> maxphys == 0) }

/// The first violated rule, or Ok. `maxphys` is the guest-visible/physical address width (CPUID
/// Fn8000_0008 EAX[7:0]); `nasid` the CPU's ASID count (an ASID beyond it is also invalid).
pub fn check(v: &Vmcb, maxphys: u32, nasid: u32) -> Result<(), Invalid> {
    let s = &v.save;
    let c = &v.control;
    if s.efer & EFER_SVME == 0 { return Err(Invalid::EferSvmeClear); }
    if s.efer & !EFER_VALID != 0 { return Err(Invalid::EferReserved); }
    if s.cr0 & CR0_CD == 0 && s.cr0 & CR0_NW != 0 { return Err(Invalid::Cr0CdNw); }
    if s.cr0 >> 32 != 0 { return Err(Invalid::Cr0High); }
    if s.cr4 >> 32 != 0 { return Err(Invalid::Cr4High); }
    if s.dr6 >> 32 != 0 { return Err(Invalid::Dr6High); }
    if s.dr7 >> 32 != 0 { return Err(Invalid::Dr7High); }
    if s.efer & EFER_LME != 0 && s.cr0 & CR0_PG != 0 {
        if s.cr4 & CR4_PAE == 0 { return Err(Invalid::LongModeNoPae); }
        if s.cr0 & CR0_PE == 0 { return Err(Invalid::LongModeNoPe); }
        let (l, d) = (s.cs.attrib & super::seg::ATTR_L != 0, s.cs.attrib & super::seg::ATTR_DB != 0);
        if l && d { return Err(Invalid::CsLAndD); }
    }
    // CR3 MBZ bits above the physical address width (long mode; the PCID/flag bits are below 12).
    if s.efer & EFER_LME != 0 && s.cr0 & CR0_PG != 0 && maxphys < 64 && (s.cr3 >> maxphys) != 0 {
        return Err(Invalid::Cr3Reserved);
    }
    if c.intercepts[W4] & w4::VMRUN == 0 { return Err(Invalid::VmrunNotIntercepted); }
    if c.asid == 0 || c.asid >= nasid.max(1) { return Err(Invalid::AsidZero); }
    if c.nested_ctl & NESTED_CTL_NP_ENABLE != 0 && (c.nested_cr3 >> maxphys.min(63)) != 0 { return Err(Invalid::NptBadCr3); }
    if !pa_ok(c.iopm_base_pa, maxphys) { return Err(Invalid::IopmBad); }
    if !pa_ok(c.msrpm_base_pa, maxphys) { return Err(Invalid::MsrpmBad); }
    if !super::events::legal(c.event_inj) { return Err(Invalid::EventInj); }
    Ok(())
}
