//! Local APIC model (xAPIC + x2APIC), pure logic, no hardware access.
//! Sources: Intel SDM Vol. 3 ch. 11 (APIC), AMD APM Vol. 2 ch. 16. The KVM_GET/SET_LAPIC layout is the
//! 1024-byte `kvm_lapic_state`: the 4 KiB xAPIC register page truncated to its first 1 KiB, one register
//! per 16 bytes at its MMIO offset (little-endian dword at the start of each slot).
//!
//! Time is injected (`Now`), so tests use a mocked clock. The count-down timer runs on a 1 GHz bus clock
//! (one count per ns, before the divider); TSC-deadline compares against the guest TSC.

// ---- register offsets (xAPIC MMIO; x2APIC MSR = 0x800 + off >> 4) ----
pub const ID: u32 = 0x20;
pub const VERSION: u32 = 0x30;
pub const TPR: u32 = 0x80;
pub const APR: u32 = 0x90;
pub const PPR: u32 = 0xA0;
pub const EOI: u32 = 0xB0;
pub const RRD: u32 = 0xC0;
pub const LDR: u32 = 0xD0;
pub const DFR: u32 = 0xE0;
pub const SVR: u32 = 0xF0;
pub const ISR: u32 = 0x100; // 8 regs, 0x100..=0x170
pub const TMR: u32 = 0x180;
pub const IRR: u32 = 0x200;
pub const ESR: u32 = 0x280;
pub const LVT_CMCI: u32 = 0x2F0;
pub const ICR_LO: u32 = 0x300;
pub const ICR_HI: u32 = 0x310;
pub const LVT_TIMER: u32 = 0x320;
pub const LVT_THERMAL: u32 = 0x330;
pub const LVT_PERF: u32 = 0x340;
pub const LVT_LINT0: u32 = 0x350;
pub const LVT_LINT1: u32 = 0x360;
pub const LVT_ERROR: u32 = 0x370;
pub const TMICT: u32 = 0x380;
pub const TMCCT: u32 = 0x390;
pub const TDCR: u32 = 0x3E0;
pub const SELF_IPI: u32 = 0x3F0; // x2APIC only

pub const MSR_X2APIC_BASE: u32 = 0x800;
pub const MSR_X2APIC_LAST: u32 = 0x8FF;
pub const MSR_APIC_BASE: u32 = 0x1B;
pub const MSR_TSC_DEADLINE: u32 = 0x6E0;

pub const BASE_BSP: u64 = 1 << 8;
pub const BASE_EXTD: u64 = 1 << 10;
pub const BASE_EN: u64 = 1 << 11;
pub const BASE_DEFAULT_ADDR: u64 = 0xFEE0_0000;

/// Version 0x14 (integrated APIC), max LVT entry 5 (six LVTs). No directed-EOI bit.
/// Version 0x14, 6 LVT entries, bit 24 = EOI-broadcast suppression supported (SVR bit 12; what Linux KVM reports).
pub const VER_VALUE: u32 = 0x0105_0014;
pub const VER_DIRECTED_EOI: u32 = 1 << 24;
pub const SVR_EOI_SUPPRESS: u32 = 1 << 12;
pub const SVR_ENABLE: u32 = 1 << 8;
pub const LVT_MASKED: u32 = 1 << 16;
pub const ESR_SEND_ILLEGAL_VECTOR: u32 = 1 << 5;
pub const ESR_RECV_ILLEGAL_VECTOR: u32 = 1 << 6;

// delivery modes
pub const DM_FIXED: u8 = 0;
pub const DM_LOWEST: u8 = 1;
pub const DM_SMI: u8 = 2;
pub const DM_NMI: u8 = 4;
pub const DM_INIT: u8 = 5;
pub const DM_SIPI: u8 = 6;
pub const DM_EXTINT: u8 = 7;

// timer modes (LVT timer bits 18:17)
pub const TIMER_ONESHOT: u32 = 0;
pub const TIMER_PERIODIC: u32 = 1;
pub const TIMER_TSCDEADLINE: u32 = 2;

pub const STATE_SIZE: usize = 1024;

/// A register access the architecture rejects: #GP for MSR/x2APIC accesses, ignored for xAPIC MMIO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault;

/// Mocked or real clock sample: monotonic ns and the guest-visible TSC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Now {
    pub ns: u64,
    pub tsc: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApicMode {
    Disabled,
    XApic,
    X2Apic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpState {
    Runnable,
    Uninitialized,
    InitReceived,
    Halted,
}

/// An interrupt-command decoded from an ICR write or an MSI message, ready for routing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ipi {
    pub vector: u8,
    pub mode: u8,
    pub logical: bool,
    /// ICR bit 14 (level assert); MSI data bit 14.
    pub assert: bool,
    pub level_trigger: bool,
    /// 0 none, 1 self, 2 all including self, 3 all excluding self.
    pub shorthand: u8,
    pub dest: u32,
    /// The sender used the x2APIC (32-bit destination) format.
    pub x2apic: bool,
}

impl Ipi {
    /// Decode an MSI message (Intel compatibility format; address bits 31:20 = 0xFEE, dest bits 19:12,
    /// destination mode bit 3; the high address dword carries destination bits 31:8, as KVM's
    /// extended-destination-ID convention does).
    pub fn from_msi(addr: u64, data: u32) -> Ipi {
        Ipi {
            vector: data as u8,
            mode: ((data >> 8) & 7) as u8,
            logical: addr & (1 << 3) != 0,
            assert: data & (1 << 14) != 0,
            level_trigger: data & (1 << 15) != 0,
            shorthand: 0,
            dest: (((addr >> 12) & 0xff) as u32) | (((addr >> 32) as u32) << 8),
            x2apic: false,
        }
    }
}

/// Side effect of a register write that the caller must route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    Ipi(Ipi),
    /// EOI of a level-triggered vector: broadcast to the IOAPIC(s).
    IoapicEoi(u8),
    /// EOI of an edge-triggered vector, only reported to an IOAPIC in the kernel.
    EdgeEoi(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerDeadline {
    /// Count-down modes: absolute monotonic ns.
    Ns(u64),
    /// TSC-deadline mode: absolute guest TSC.
    Tsc(u64),
}

#[derive(Clone, Debug)]
pub struct Lapic {
    base: u64,
    id: u32,
    regs: [u32; 256],
    tsc_deadline: u64,
    expiry_ns: Option<u64>,
    period_ns: u64,
    nmi_pending: u8,
    smi_pending: bool,
    init_pending: bool,
    sipi: Option<u8>,
    extint: bool,
    mp: MpState,
    /// The IOAPIC is in the kernel too. It has no EOI register, so directed EOI is not offered.
    ioapic: bool,
}

fn ri(off: u32) -> usize { (off >> 2) as usize }

/// Divide value from TDCR bits 0,1,3 (SDM 11.5.4).
pub fn divider(tdcr: u32) -> u64 {
    let n = (tdcr & 3) | ((tdcr & 8) >> 1);
    if n == 7 { 1 } else { 2u64 << n }
}

pub fn x2apic_ldr(id: u32) -> u32 { ((id >> 4) << 16) | (1 << (id & 15)) }

/// MSR number of a register offset in x2APIC mode.
pub fn msr_of(off: u32) -> u32 { MSR_X2APIC_BASE + (off >> 4) }

impl Lapic {
    pub fn new(id: u32, bsp: bool) -> Lapic {
        let mut l = Lapic {
            base: BASE_DEFAULT_ADDR | BASE_EN | if bsp { BASE_BSP } else { 0 },
            id,
            regs: [0; 256],
            tsc_deadline: 0,
            expiry_ns: None,
            period_ns: 0,
            nmi_pending: 0,
            smi_pending: false,
            init_pending: false,
            sipi: None,
            extint: false,
            mp: if bsp { MpState::Runnable } else { MpState::Uninitialized },
            ioapic: false,
        };
        l.reset_regs();
        l
    }

    /// An IOAPIC in the kernel gets the EOIs (see the field).
    pub fn set_kernel_ioapic(&mut self) { self.ioapic = true; self.regs[ri(VERSION)] = self.version(); }
    fn version(&self) -> u32 { if self.ioapic { VER_VALUE & !VER_DIRECTED_EOI } else { VER_VALUE } }

    fn reset_regs(&mut self) {
        self.regs = [0; 256];
        self.regs[ri(VERSION)] = self.version();
        self.regs[ri(DFR)] = 0xFFFF_FFFF;
        self.regs[ri(SVR)] = 0xFF;
        for l in [LVT_TIMER, LVT_THERMAL, LVT_PERF, LVT_LINT0, LVT_LINT1, LVT_ERROR] {
            self.regs[ri(l)] = LVT_MASKED;
        }
        // The BSP's LINT0 comes out of reset as an unmasked ExtINT (Linux KVM's LINT0_REENABLED quirk): the PIC reaches it.
        if self.base & BASE_BSP != 0 { self.regs[ri(LVT_LINT0)] = (DM_EXTINT as u32) << 8; }
        self.expiry_ns = None;
        self.period_ns = 0;
        self.tsc_deadline = 0;
        self.regs[ri(TDCR)] = 0;
    }

    /// Power-on / RESET: everything including the APIC base.
    pub fn reset(&mut self, bsp: bool) {
        let (id, ioapic) = (self.id, self.ioapic);
        *self = Lapic::new(id, bsp);
        if ioapic { self.set_kernel_ioapic(); }
    }

    /// INIT reset (SDM 10.4.7 table): all registers back to reset values except the ID and the
    /// APIC base; pending events are dropped and the vCPU waits for SIPI.
    pub fn init_reset(&mut self) {
        self.reset_regs();
        self.nmi_pending = 0;
        self.smi_pending = false;
        self.init_pending = false;
        self.sipi = None;
        self.mp = MpState::InitReceived;
    }

    // ---- APIC base / mode ----
    pub fn base(&self) -> u64 { self.base }
    pub fn mmio_addr(&self) -> u64 { self.base & 0xFFFF_FFFF_FFFF_F000 }
    pub fn id(&self) -> u32 { self.id }
    pub fn set_id(&mut self, id: u32) { self.id = id; }
    pub fn mp_state(&self) -> MpState { self.mp }
    pub fn set_mp_state(&mut self, s: MpState) { self.mp = s; }

    pub fn mode(&self) -> ApicMode { mode_of(self.base) }
    pub fn hw_enabled(&self) -> bool { self.base & BASE_EN != 0 }
    pub fn sw_enabled(&self) -> bool { self.regs[ri(SVR)] & SVR_ENABLE != 0 }
    pub fn enabled(&self) -> bool { self.hw_enabled() && self.sw_enabled() }
    fn x2(&self) -> bool { self.mode() == ApicMode::X2Apic }

    /// Guest WRMSR IA32_APIC_BASE. Reserved bits, the invalid EXTD-without-EN combination and the
    /// transitions disabled->x2APIC and x2APIC->xAPIC are #GP (SDM Table 11-5).
    pub fn set_base(&mut self, val: u64) -> Result<(), Fault> {
        // bits 7:0, 9 reserved; bits 63:MAXPHYADDR reserved (checked as bits 63:52 here).
        if val & 0xFF != 0 { return Err(Fault); }
        if val & (1 << 9) != 0 || val >> 52 != 0 { return Err(Fault); }
        let (old, new) = (mode_of(self.base), mode_of(val));
        if val & BASE_EXTD != 0 && val & BASE_EN == 0 { return Err(Fault); }
        if old == ApicMode::Disabled && new == ApicMode::X2Apic { return Err(Fault); }
        if old == ApicMode::X2Apic && new == ApicMode::XApic { return Err(Fault); }
        // the BSP bit is read-only to the guest
        self.base = (val & !BASE_BSP) | (self.base & BASE_BSP);
        if new == ApicMode::X2Apic && old != ApicMode::X2Apic {
            self.regs[ri(LDR)] = x2apic_ldr(self.id);
        }
        Ok(())
    }

    /// Host-initiated (KVM_SET_SREGS) base: no transition checks.
    pub fn set_base_host(&mut self, val: u64) { self.base = val; }

    // ---- priority / IRR / ISR ----
    fn vec_idx(base: u32, v: u8) -> (usize, u32) { (ri(base) + (v as usize >> 5) * 4, 1 << (v & 31)) }
    fn test_vec(&self, base: u32, v: u8) -> bool {
        let (i, m) = Self::vec_idx(base, v);
        self.regs[i] & m != 0
    }
    fn set_vec(&mut self, base: u32, v: u8, on: bool) {
        let (i, m) = Self::vec_idx(base, v);
        if on { self.regs[i] |= m } else { self.regs[i] &= !m }
    }
    fn highest(&self, base: u32) -> Option<u8> {
        for w in (0..8usize).rev() {
            let r = self.regs[ri(base) + w * 4];
            if r != 0 { return Some((w * 32 + 31 - r.leading_zeros() as usize) as u8); }
        }
        None
    }
    pub fn highest_irr(&self) -> Option<u8> { self.highest(IRR) }
    pub fn highest_isr(&self) -> Option<u8> { self.highest(ISR) }
    pub fn irr(&self, v: u8) -> bool { self.test_vec(IRR, v) }
    pub fn isr(&self, v: u8) -> bool { self.test_vec(ISR, v) }
    pub fn tmr(&self, v: u8) -> bool { self.test_vec(TMR, v) }

    pub fn tpr(&self) -> u8 { self.regs[ri(TPR)] as u8 }
    pub fn cr8(&self) -> u8 { self.tpr() >> 4 }
    pub fn set_cr8(&mut self, v: u8) { self.regs[ri(TPR)] = ((v & 0xf) as u32) << 4; }

    /// Processor priority (SDM 11.8.3.1): TPR class vs highest in-service class.
    pub fn ppr(&self) -> u8 {
        let isrv = self.highest_isr().unwrap_or(0);
        let tpr = self.tpr();
        if tpr & 0xf0 >= isrv & 0xf0 { tpr } else { isrv & 0xf0 }
    }

    /// Highest-priority pending vector that beats the PPR class, if the APIC is enabled.
    pub fn pending_vector(&self) -> Option<u8> {
        if !self.enabled() { return None; }
        let v = self.highest_irr()?;
        if v & 0xf0 > self.ppr() & 0xf0 { Some(v) } else { None }
    }

    /// The pending vector that only the TPR holds back: lowering CR8 delivers it (no in-service vector of its class or
    /// above). The hardware's virtual interrupt (V_IRQ with V_INTR_PRIO, V_IGN_TPR clear) is armed with it, so the guest
    /// exits when it writes CR8 low enough, not at its next unrelated exit.
    pub fn tpr_held_vector(&self) -> Option<u8> {
        if !self.enabled() { return None; }
        let v = self.highest_irr()?;
        if v & 0xf0 > self.ppr() & 0xf0 { return None; }
        if v & 0xf0 > self.highest_isr().unwrap_or(0) & 0xf0 { Some(v) } else { None }
    }

    /// Interrupt acknowledge: IRR -> ISR for the deliverable vector.
    pub fn ack(&mut self) -> Option<u8> {
        let v = self.pending_vector()?;
        self.set_vec(IRR, v, false);
        self.set_vec(ISR, v, true);
        Some(v)
    }

    /// Spurious-interrupt vector (SVR 7:0).
    pub fn spurious_vector(&self) -> u8 { self.regs[ri(SVR)] as u8 }

    /// EOI: retire the highest in-service vector; a level-triggered one must be forwarded to the IOAPIC.
    pub fn eoi(&mut self) -> Option<u8> {
        let v = self.highest_isr()?;
        self.set_vec(ISR, v, false);
        // Directed EOI (SVR bit 12): no broadcast, the guest writes the IOAPIC's EOI register itself.
        if self.test_vec(TMR, v) && self.regs[ri(SVR)] & SVR_EOI_SUPPRESS == 0 { Some(v) } else { None }
    }

    // ---- delivery ----
    /// Latch error bits in ESR and, when an error bit is new, deliver the (unmasked) error LVT vector (SDM 11.5.3).
    fn raise_error(&mut self, bits: u32) {
        let new = bits & !self.regs[ri(ESR)];
        self.regs[ri(ESR)] |= bits;
        if new == 0 { return; }
        let l = self.regs[ri(LVT_ERROR)];
        if l & LVT_MASKED != 0 || !self.enabled() || (l >> 8) & 7 != DM_FIXED as u32 { return; }
        let vec = l as u8;
        if vec < 16 {
            // The error vector itself is illegal: only the send-illegal bit is latched, no recursion.
            self.regs[ri(ESR)] |= ESR_SEND_ILLEGAL_VECTOR;
            return;
        }
        self.set_vec(TMR, vec, false);
        self.set_vec(IRR, vec, true);
    }

    /// Accept an interrupt message. Returns false if it was dropped (APIC off, illegal vector, ...).
    /// Lowest-priority is treated as fixed (arbitration is the router's business; see `ppr`).
    pub fn deliver(&mut self, mode: u8, vector: u8, level_trigger: bool, assert: bool) -> bool {
        match mode {
            DM_FIXED | DM_LOWEST => {
                if !self.enabled() { return false; }
                if vector < 16 {
                    self.raise_error(ESR_RECV_ILLEGAL_VECTOR);
                    return false;
                }
                self.set_vec(TMR, vector, level_trigger);
                self.set_vec(IRR, vector, true);
                true
            }
            DM_NMI => {
                if !self.hw_enabled() { return false; }
                self.nmi_pending = (self.nmi_pending + 1).min(2);
                true
            }
            DM_SMI => {
                if !self.hw_enabled() { return false; }
                self.smi_pending = true;
                true
            }
            DM_INIT => {
                // a level de-assert only resets arbitration IDs
                if level_trigger && !assert { return true; }
                self.init_pending = true;
                true
            }
            DM_SIPI => {
                if self.mp == MpState::InitReceived || self.init_pending {
                    self.sipi = Some(vector);
                    true
                } else {
                    false
                }
            }
            DM_EXTINT => {
                // ExtINT comes from the PIC through the vector fetched at ack time, not via IRR.
                self.extint = true;
                true
            }
            _ => false,
        }
    }

    pub fn deliver_ipi(&mut self, i: &Ipi) -> bool { self.deliver(i.mode, i.vector, i.level_trigger, i.assert) }

    pub fn take_nmi(&mut self) -> bool {
        if self.nmi_pending > 0 { self.nmi_pending -= 1; true } else { false }
    }
    pub fn nmi_pending(&self) -> u8 { self.nmi_pending }
    pub fn take_smi(&mut self) -> bool { core::mem::take(&mut self.smi_pending) }
    /// An INIT that waits: a vCPU in SMM takes it after RSM.
    pub fn init_latched(&self) -> bool { self.init_pending }
    pub fn set_init_latched(&mut self, on: bool) { self.init_pending = on; }
    /// Consume a pending INIT: performs the INIT reset and returns true.
    pub fn take_init(&mut self) -> bool {
        if !self.init_pending { return false; }
        let sipi = self.sipi;
        self.init_reset();
        self.sipi = sipi; // INIT+SIPI back to back keep the SIPI
        true
    }
    /// Consume a SIPI: only valid after INIT; the vCPU starts at vector << 12.
    pub fn take_sipi(&mut self) -> Option<u8> {
        if self.mp != MpState::InitReceived { return None; }
        let v = self.sipi.take()?;
        self.mp = MpState::Runnable;
        Some(v)
    }

    /// PIC INTR line state (split irqchip: IRQ_LINE_STATUS / KVM_INTERRUPT).
    pub fn set_extint(&mut self, on: bool) { self.extint = on; }
    pub fn extint_pending(&self) -> bool { self.extint }
    /// Whether the PIC may deliver through this LAPIC: APIC off, or LINT0 unmasked in ExtINT mode.
    pub fn accepts_extint(&self) -> bool {
        if !self.hw_enabled() { return true; }
        let l = self.regs[ri(LVT_LINT0)];
        l & (0x700 | LVT_MASKED) == (DM_EXTINT as u32) << 8
    }

    /// Whether an IPI/MSI destination selects this APIC. `sender_x2` = 32-bit destination format.
    pub fn dest_match(&self, dest: u32, logical: bool, sender_x2: bool) -> bool {
        if !self.hw_enabled() { return false; }
        let bcast = if sender_x2 { 0xFFFF_FFFF } else { 0xFF };
        if dest == bcast { return true; }
        if !logical {
            return if self.x2() { self.id == dest } else { (self.id & 0xff) == dest & 0xff };
        }
        if self.x2() {
            let ldr = x2apic_ldr(self.id);
            return ldr >> 16 == dest >> 16 && (ldr & dest & 0xffff) != 0;
        }
        let ldr = self.regs[ri(LDR)] >> 24;
        let m = dest & 0xff;
        if self.regs[ri(DFR)] >> 28 == 0xF {
            ldr & m != 0 // flat
        } else {
            ldr & 0xf0 == m & 0xf0 && ldr & m & 0xf != 0 // cluster
        }
    }

    // ---- LVT local sources ----
    /// Fire a local vector table entry (LINT0/LINT1/error/...). Returns whether something was delivered.
    pub fn lvt_fire(&mut self, off: u32) -> bool {
        let v = self.regs[ri(off)];
        if v & LVT_MASKED != 0 { return false; }
        let vec = v as u8;
        let mode = ((v >> 8) & 7) as u8;
        if (mode == DM_FIXED) && vec < 16 {
            self.raise_error(ESR_SEND_ILLEGAL_VECTOR);
            return false;
        }
        self.deliver(mode, vec, v & (1 << 15) != 0 && off != LVT_TIMER, true)
    }

    // ---- timer ----
    pub fn timer_mode(&self) -> u32 { (self.regs[ri(LVT_TIMER)] >> 17) & 3 }
    fn timer_masked(&self) -> bool { self.regs[ri(LVT_TIMER)] & LVT_MASKED != 0 }

    fn count_ns(&self) -> u64 { (self.regs[ri(TMICT)] as u64) * divider(self.regs[ri(TDCR)]) }

    fn timer_start(&mut self, now: Now) {
        self.expiry_ns = None;
        self.period_ns = 0;
        let ns = self.count_ns();
        if ns == 0 { return; }
        match self.timer_mode() {
            TIMER_ONESHOT => self.expiry_ns = Some(now.ns.wrapping_add(ns)),
            TIMER_PERIODIC => {
                self.period_ns = ns;
                self.expiry_ns = Some(now.ns.wrapping_add(ns));
            }
            _ => {}
        }
    }

    pub fn tsc_deadline(&self) -> u64 { self.tsc_deadline }
    /// WRMSR IA32_TSC_DEADLINE: ignored (not a fault) outside TSC-deadline mode; 0 disarms.
    pub fn set_tsc_deadline(&mut self, val: u64) {
        if self.timer_mode() == TIMER_TSCDEADLINE { self.tsc_deadline = val; }
    }

    /// Next absolute expiry for the host to arm a timer for (None when idle).
    pub fn timer_deadline(&self) -> Option<TimerDeadline> {
        if self.timer_mode() == TIMER_TSCDEADLINE {
            if self.tsc_deadline != 0 { Some(TimerDeadline::Tsc(self.tsc_deadline)) } else { None }
        } else {
            self.expiry_ns.map(TimerDeadline::Ns)
        }
    }

    /// Current-count register: remaining counts (after the divider) at `now`.
    pub fn ccr(&self, now: Now) -> u32 {
        if self.timer_mode() == TIMER_TSCDEADLINE { return 0; }
        let (Some(exp), div) = (self.expiry_ns, divider(self.regs[ri(TDCR)])) else { return 0 };
        let rem = if now.ns < exp {
            exp - now.ns
        } else if self.period_ns != 0 {
            self.period_ns - (now.ns - exp) % self.period_ns
        } else {
            0
        };
        (rem / div) as u32
    }

    /// Expire the timer if due at `now`. A periodic timer re-arms from its expiry (not from `now`);
    /// missed periods are coalesced into one interrupt. Returns true when the timer fired.
    pub fn poll_timer(&mut self, now: Now) -> bool {
        let fire = if self.timer_mode() == TIMER_TSCDEADLINE {
            if self.tsc_deadline != 0 && now.tsc >= self.tsc_deadline {
                self.tsc_deadline = 0;
                true
            } else {
                false
            }
        } else if let Some(exp) = self.expiry_ns {
            if now.ns >= exp {
                if self.period_ns != 0 {
                    let n = (now.ns - exp) / self.period_ns + 1;
                    self.expiry_ns = Some(exp.wrapping_add(n * self.period_ns));
                } else {
                    self.expiry_ns = None;
                }
                true
            } else {
                false
            }
        } else {
            false
        };
        if fire && !self.timer_masked() { self.lvt_fire(LVT_TIMER); }
        fire
    }

    // ---- register file ----
    fn lvt_write_mask(off: u32) -> u32 {
        match off {
            LVT_TIMER => 0x7_00FF,
            LVT_LINT0 | LVT_LINT1 => 0x1_A7FF,
            LVT_ERROR => 0x1_00FF,
            _ => 0x1_07FF, // CMCI, thermal, perf
        }
    }

    fn is_lvt(off: u32) -> bool {
        // No CMCI entry: VERSION advertises 6 LVT entries, and Linux KVM's page reads 0 there (golden).
        matches!(off, LVT_TIMER | LVT_THERMAL | LVT_PERF | LVT_LINT0 | LVT_LINT1 | LVT_ERROR)
    }

    fn read_internal(&self, off: u32, now: Now) -> u32 {
        match off {
            ID => if self.x2() { self.id } else { self.id << 24 },
            LDR if self.x2() => x2apic_ldr(self.id),
            PPR => self.ppr() as u32,
            APR => 0,
            TMCCT => self.ccr(now),
            _ => self.regs[ri(off)],
        }
    }

    /// Readable xAPIC registers.
    fn xapic_readable(off: u32) -> bool {
        matches!(off, ID | VERSION | TPR | APR | PPR | RRD | LDR | DFR | SVR | ESR | ICR_LO | ICR_HI
            | TMICT | TMCCT | TDCR)
            || Self::is_lvt(off)
            || (0x100..=0x170).contains(&off)
            || (0x180..=0x1F0).contains(&off)
            || (0x200..=0x270).contains(&off)
    }

    /// Readable x2APIC registers (no APR, RRD, DFR, ICR2; EOI and SELF_IPI are write-only).
    fn x2apic_readable(off: u32) -> bool {
        matches!(off, ID | VERSION | TPR | PPR | LDR | SVR | ESR | ICR_LO | TMICT | TMCCT | TDCR)
            || Self::is_lvt(off)
            || (0x100..=0x170).contains(&off)
            || (0x180..=0x1F0).contains(&off)
            || (0x200..=0x270).contains(&off)
    }

    fn x2apic_writable(off: u32) -> bool {
        matches!(off, TPR | EOI | SVR | ESR | ICR_LO | TMICT | TDCR | SELF_IPI) || Self::is_lvt(off)
    }

    /// xAPIC MMIO dword read at a 16-byte aligned offset in the register page.
    pub fn mmio_read(&self, off: u32, now: Now) -> Result<u32, Fault> {
        if self.mode() != ApicMode::XApic || off & 0xF != 0 || !Self::xapic_readable(off) { return Err(Fault); }
        Ok(self.read_internal(off, now))
    }

    pub fn mmio_write(&mut self, off: u32, val: u32, now: Now) -> Result<Effect, Fault> {
        if self.mode() != ApicMode::XApic || off & 0xF != 0 { return Err(Fault); }
        match off {
            ID => { self.id = val >> 24; Ok(Effect::None) }
            LDR => { self.regs[ri(LDR)] = val & 0xFF00_0000; Ok(Effect::None) }
            DFR => { self.regs[ri(DFR)] = val | 0x0FFF_FFFF; Ok(Effect::None) }
            ICR_HI => { self.regs[ri(ICR_HI)] = val & 0xFF00_0000; Ok(Effect::None) }
            ICR_LO => {
                let dest = self.regs[ri(ICR_HI)] >> 24;
                Ok(self.write_icr(val, dest, false))
            }
            SELF_IPI | VERSION | APR | PPR | RRD | TMCCT => Err(Fault),
            _ => self.write_common(off, val, now),
        }
    }

    /// Writes with identical semantics in both modes.
    fn write_common(&mut self, off: u32, val: u32, now: Now) -> Result<Effect, Fault> {
        let x2 = self.x2();
        match off {
            TPR => self.regs[ri(TPR)] = val & 0xff,
            EOI => {
                if x2 && val != 0 { return Err(Fault); }
                let edge = self.highest_isr().filter(|&v| self.ioapic && !self.tmr(v));
                return Ok(match (self.eoi(), edge) { (Some(v), _) => Effect::IoapicEoi(v), (None, Some(v)) => Effect::EdgeEoi(v), _ => Effect::None });
            }
            SVR => {
                self.regs[ri(SVR)] = val & if self.ioapic { 0x3FF } else { 0x13FF };
                if val & SVR_ENABLE == 0 {
                    // software disable forces every LVT mask bit
                    for l in [LVT_TIMER, LVT_THERMAL, LVT_PERF, LVT_LINT0, LVT_LINT1, LVT_ERROR] {
                        self.regs[ri(l)] |= LVT_MASKED;
                    }
                }
            }
            ESR => {
                if x2 && val != 0 { return Err(Fault); }
                self.regs[ri(ESR)] = 0;
            }
            TMICT => {
                self.regs[ri(TMICT)] = val;
                if self.timer_mode() != TIMER_TSCDEADLINE { self.timer_start(now); }
            }
            TDCR => {
                self.regs[ri(TDCR)] = val & 0xB;
                if self.period_ns != 0 { self.period_ns = self.count_ns(); }
            }
            SELF_IPI => {
                if !x2 { return Err(Fault); }
                self.deliver(DM_FIXED, val as u8, false, true);
            }
            o if Self::is_lvt(o) => {
                let mut v = val & Self::lvt_write_mask(o);
                if !self.sw_enabled() { v |= LVT_MASKED; }
                if o == LVT_LINT0 || o == LVT_LINT1 {
                    v |= self.regs[ri(o)] & (1 << 14); // remote IRR is read-only
                }
                if o == LVT_TIMER {
                    let old_mode = self.timer_mode();
                    self.regs[ri(o)] = v;
                    if self.timer_mode() != old_mode {
                        // mode switch disarms the timer and clears the deadline
                        self.expiry_ns = None;
                        self.period_ns = 0;
                        self.tsc_deadline = 0;
                    }
                    return Ok(Effect::None);
                }
                self.regs[ri(o)] = v;
            }
            _ => return Err(Fault),
        }
        Ok(Effect::None)
    }

    fn write_icr(&mut self, lo: u32, dest: u32, x2: bool) -> Effect {
        // delivery status (bit 12) always reads as idle: the send completes synchronously
        self.regs[ri(ICR_LO)] = lo & !(1 << 12);
        let ipi = Ipi {
            vector: lo as u8,
            mode: ((lo >> 8) & 7) as u8,
            logical: lo & (1 << 11) != 0,
            assert: lo & (1 << 14) != 0,
            level_trigger: lo & (1 << 15) != 0,
            shorthand: ((lo >> 18) & 3) as u8,
            dest,
            x2apic: x2,
        };
        Effect::Ipi(ipi)
    }

    /// RDMSR in the x2APIC range (and IA32_APIC_BASE / TSC_DEADLINE).
    pub fn msr_read(&self, msr: u32, now: Now) -> Result<u64, Fault> {
        match msr {
            MSR_APIC_BASE => Ok(self.base),
            MSR_TSC_DEADLINE => Ok(self.tsc_deadline),
            MSR_X2APIC_BASE..=MSR_X2APIC_LAST => {
                if !self.x2() { return Err(Fault); }
                let off = (msr - MSR_X2APIC_BASE) << 4;
                if !Self::x2apic_readable(off) { return Err(Fault); }
                let lo = self.read_internal(off, now) as u64;
                if off == ICR_LO { Ok(lo | (self.regs[ri(ICR_HI)] as u64) << 32) } else { Ok(lo) }
            }
            _ => Err(Fault),
        }
    }

    pub fn msr_write(&mut self, msr: u32, val: u64, now: Now) -> Result<Effect, Fault> {
        match msr {
            MSR_APIC_BASE => self.set_base(val).map(|_| Effect::None),
            MSR_TSC_DEADLINE => { self.set_tsc_deadline(val); Ok(Effect::None) }
            MSR_X2APIC_BASE..=MSR_X2APIC_LAST => {
                if !self.x2() { return Err(Fault); }
                let off = (msr - MSR_X2APIC_BASE) << 4;
                if !Self::x2apic_writable(off) { return Err(Fault); }
                if off == ICR_LO {
                    self.regs[ri(ICR_HI)] = (val >> 32) as u32;
                    return Ok(self.write_icr(val as u32, (val >> 32) as u32, true));
                }
                if val >> 32 != 0 { return Err(Fault); }
                self.write_common(off, val as u32, now)
            }
            _ => Err(Fault),
        }
    }

    // ---- KVM_GET/SET_LAPIC ----
    /// KVM_GET_LAPIC: the register page as KVM lays it out (computed registers filled in).
    pub fn get_state(&self, now: Now) -> [u8; STATE_SIZE] {
        let mut out = [0u8; STATE_SIZE];
        let mut put = |off: u32, v: u32| out[off as usize..off as usize + 4].copy_from_slice(&v.to_le_bytes());
        for i in 0..(STATE_SIZE / 16) as u32 {
            let off = i * 16;
            put(off, self.regs[ri(off)]);
        }
        put(ID, self.read_internal(ID, now));
        put(LDR, self.read_internal(LDR, now));
        put(PPR, self.ppr() as u32);
        put(APR, 0);
        put(TMCCT, self.ccr(now));
        out
    }

    /// KVM_SET_LAPIC: load the page, re-derive the ID, and resume the timer from the stored remaining
    /// count (the page carries TMCCT) at `now`.
    pub fn set_state(&mut self, st: &[u8; STATE_SIZE], now: Now) {
        let rd = |off: u32| u32::from_le_bytes(st[off as usize..off as usize + 4].try_into().unwrap());
        for i in 0..(STATE_SIZE / 16) as u32 {
            let off = i * 16;
            self.regs[ri(off)] = rd(off);
        }
        self.id = if self.x2() { rd(ID) } else { rd(ID) >> 24 };
        self.regs[ri(VERSION)] = self.version();
        if self.ioapic { self.regs[ri(SVR)] &= !SVR_EOI_SUPPRESS; }
        self.regs[ri(PPR)] = 0;
        self.regs[ri(APR)] = 0;
        if self.x2() { self.regs[ri(LDR)] = x2apic_ldr(self.id); }
        let ccr = rd(TMCCT);
        self.regs[ri(TMCCT)] = 0;
        self.expiry_ns = None;
        self.period_ns = 0;
        let mode = self.timer_mode();
        if mode != TIMER_TSCDEADLINE && self.regs[ri(TMICT)] != 0 && ccr != 0 {
            let div = divider(self.regs[ri(TDCR)]);
            self.expiry_ns = Some(now.ns.wrapping_add(ccr as u64 * div));
            if mode == TIMER_PERIODIC { self.period_ns = self.count_ns(); }
        }
    }
}

fn mode_of(base: u64) -> ApicMode {
    match (base & BASE_EN != 0, base & BASE_EXTD != 0) {
        (false, _) => ApicMode::Disabled,
        (true, false) => ApicMode::XApic,
        (true, true) => ApicMode::X2Apic,
    }
}

/// Lowest-priority arbitration for a routed interrupt (SDM 11.6.2.4 lets the platform pick): among candidate
/// (index, PPR) pairs choose the lowest processor priority class; ties go to the first candidate at or after `rr`
/// (a rotating cursor kept by the router), wrapping around.
pub fn pick_lowest(cands: &[(usize, u8)], rr: usize) -> Option<usize> {
    let min = cands.iter().map(|c| c.1 & 0xF0).min()?;
    let tied = cands.iter().filter(|c| c.1 & 0xF0 == min);
    tied.clone().find(|c| c.0 >= rr).or_else(|| tied.clone().next()).map(|c| c.0)
}
