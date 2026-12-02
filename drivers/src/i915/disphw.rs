//! Display hardware access trait (lane lapmulti-hdmi, design D2/§6.1).
//!
//! The extra-pipe sequencer (`extpipe.rs`) runs unchanged on the real MMIO,
//! on the register simulator (`sim.rs`, QEMU `i915.pipeb_stub=2` and host
//! `cargo test`) and behind `Guard`, which refuses writes to anything that
//! belongs to the laptop panel (pipe A, transcoder EDP, DDI-A, DPLL0, PW1/PW2
//! request bits) and MMIO to powered-down wells.
//!
//! No kernel dependencies: this file is also compiled by drivers/i915-tests.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

/// The power wells the extra pipes take (power.rs `Dom` minus DDI-D).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pw { Pw2, DdiBIo, DdiCIo }

impl Pw {
    /// The IO well of DDI port 1 (B) / 2 (C).
    pub fn ddi_io(port: u32) -> Option<Pw> {
        match port { 1 => Some(Pw::DdiBIo), 2 => Some(Pw::DdiCIo), _ => None }
    }
    pub const fn name(self) -> &'static str {
        match self { Pw::Pw2 => "PW2", Pw::DdiBIo => "DDI_B_IO", Pw::DdiCIo => "DDI_C_IO" }
    }
}

pub trait DispHw {
    fn r(&self, reg: u32) -> u32;
    fn w(&self, reg: u32, v: u32);
    /// Poll `(reg & mask) == val`; Ok(elapsed us) or Err(last value).
    fn wait(&self, reg: u32, mask: u32, val: u32, timeout_us: u64) -> Result<u64, u32>;
    fn udelay(&self, us: u64);
    fn now_ns(&self) -> u64;
    /// One native AUX transaction on channel `ch` (1 = B, 2 = C): `tx` is
    /// header + data, `rx` the reply; returns the reply length. DEFER is the
    /// caller's business.
    fn aux(&self, ch: u8, tx: &[u8], rx: &mut [u8; 20]) -> Result<usize, &'static str>;
    /// Take / drop a reference on a power well. `pw_get` returns false when
    /// the well's state bit did not come up (the reference is still held).
    fn pw_get(&self, pw: Pw) -> bool;
    fn pw_put(&self, pw: Pw);
    fn pw_refs(&self, pw: Pw) -> u32;
    /// Pipe A's hdisplay (0: pipe A is off).
    fn a_width(&self) -> u32;
    /// Watermarks of pipe A's plane 1 for `blocks` DDB blocks (None: level 0
    /// does not fit or the latencies are unknown).
    fn a_wm(&self, blocks: u32) -> Option<[u32; 9]>;
    /// Watermarks for an extra pipe's plane 1 (None: level 0 does not fit).
    fn plane_wm(&self, clock_khz: u32, htotal: u32, width: u32, blocks: u32) -> Option<[u32; 9]>;
    /// `kms::ddb_reconfigure`: move pipe A's plane/cursor DDB ranges (the one
    /// allowed pipe-A write), returns once the new ranges latched.
    fn ddb_reconfigure_a(&self, plane: (u32, u32), cursor: (u32, u32), wm: Option<[u32; 9]>) -> bool;
    /// Disable SAGV through pcode. true = we turned it off (restore later).
    fn sagv_off(&self) -> bool;
    fn sagv_restore(&self);
    fn log(&self, s: &str);
}

// ---------------------------------------------------------------------------
// Register ranges that belong to the panel (pipe A / eDP) or to the power code.

pub fn in_edp_range(reg: u32) -> bool {
    matches!(reg,
        0x60000..=0x60FFF       // transcoder A (+DIP, FUNC_CTL, MSA)
        | 0x6F000..=0x6FFFF     // transcoder EDP
        | 0x70000..=0x70FFF     // pipe A, plane 1A..3A, cursor A, WM_A
        | 0x7F000..=0x7FFFF     // TRANSCONF_EDP
        | 0x64000..=0x640FF     // DDI-A (BUF_CTL, DP_TP_CTL/STATUS)
        | 0x64E00..=0x64E5F     // DDI-A buffer translation
        | 0x44400..=0x4440F     // DE_PIPE_A ISR/IMR/IIR/IER
        | 0x45270               // WM_LINETIME_A
        | 0x46140               // TRANS_CLK_SEL_A
        | 0x46000..=0x46013     // CDCLK_CTL, LCPLL1_CTL (DPLL0)
        | 0x45400..=0x4540F)    // PWR_WELL_CTL1..4 (power.rs only)
}

/// Pipe X's transcoder/pipe blocks (X = 1 B, 2 C) need PW2.
pub fn pipe_of_reg(reg: u32) -> Option<u32> {
    match reg {
        0x61000..=0x61FFF | 0x71000..=0x71FFF => Some(1),
        0x62000..=0x62FFF | 0x72000..=0x72FFF => Some(2),
        _ => None,
    }
}

/// DDI port 1/2 register blocks need that port's IO well.
pub fn ddi_of_reg(reg: u32) -> Option<u32> {
    match reg {
        0x64100..=0x641FF => Some(1),
        0x64200..=0x642FF => Some(2),
        0x64E60..=0x64EBF => Some(1),
        0x64EC0..=0x64F1F => Some(2),
        _ => None,
    }
}

const CTRL1: u32 = 0x6C058;
const CTRL2: u32 = 0x6C05C;
/// DPLL_CTRL1 field of DPLL0 (eDP), and DPLL_CTRL2's DDI-A bits.
const CTRL1_DPLL0: u32 = 0x3F;
const CTRL2_DDIA: u32 = 0x7 | 1 << 15;

/// A `DispHw` that refuses what the extra pipes must never do.
pub struct Guard<'a, H: DispHw> {
    pub inner: &'a H,
    pub viol: RefCell<Vec<String>>,
}

impl<'a, H: DispHw> Guard<'a, H> {
    pub fn new(inner: &'a H) -> Self { Guard { inner, viol: RefCell::new(Vec::new()) } }
    pub fn violations(&self) -> Vec<String> { self.viol.borrow().clone() }
    fn bad(&self, s: String) {
        self.inner.log(&format!("extpipe: GUARD {}", s));
        self.viol.borrow_mut().push(s);
    }
    fn powered(&self, reg: u32, what: &str) -> bool {
        if let Some(_p) = pipe_of_reg(reg) {
            if self.inner.pw_refs(Pw::Pw2) == 0 { self.bad(format!("{} 0x{:05x} without PW2", what, reg)); return false; }
        }
        if let Some(p) = ddi_of_reg(reg) {
            let io = Pw::ddi_io(p).unwrap();
            if self.inner.pw_refs(io) == 0 { self.bad(format!("{} 0x{:05x} without {}", what, reg, io.name())); return false; }
        }
        true
    }
}

impl<'a, H: DispHw> DispHw for Guard<'a, H> {
    fn r(&self, reg: u32) -> u32 {
        if !self.powered(reg, "read") { return !0; }
        self.inner.r(reg)
    }
    fn w(&self, reg: u32, v: u32) {
        if in_edp_range(reg) { self.bad(format!("write 0x{:05x} <- 0x{:08x}: panel register", reg, v)); return; }
        if reg == CTRL1 && (v ^ self.inner.r(CTRL1)) & CTRL1_DPLL0 != 0 {
            self.bad(format!("DPLL_CTRL1 0x{:08x} would change DPLL0's field", v)); return;
        }
        if reg == CTRL2 && (v ^ self.inner.r(CTRL2)) & CTRL2_DDIA != 0 {
            self.bad(format!("DPLL_CTRL2 0x{:08x} would change DDI-A's bits", v)); return;
        }
        // DPLL0's enable/config registers
        if reg == 0x46010 { self.bad(format!("write 0x{:05x}: DPLL0", reg)); return; }
        if !self.powered(reg, "write") { return; }
        self.inner.w(reg, v)
    }
    fn wait(&self, reg: u32, mask: u32, val: u32, t: u64) -> Result<u64, u32> {
        if !self.powered(reg, "wait") { return Err(!0); }
        self.inner.wait(reg, mask, val, t)
    }
    fn udelay(&self, us: u64) { self.inner.udelay(us) }
    fn now_ns(&self) -> u64 { self.inner.now_ns() }
    fn aux(&self, ch: u8, tx: &[u8], rx: &mut [u8; 20]) -> Result<usize, &'static str> {
        let io = Pw::ddi_io(ch as u32).ok_or("bad aux channel")?;
        if self.inner.pw_refs(Pw::Pw2) == 0 || self.inner.pw_refs(io) == 0 { self.bad(format!("aux {} without wells", ch)); return Err("no power"); }
        self.inner.aux(ch, tx, rx)
    }
    fn pw_get(&self, pw: Pw) -> bool { self.inner.pw_get(pw) }
    fn pw_put(&self, pw: Pw) { self.inner.pw_put(pw) }
    fn pw_refs(&self, pw: Pw) -> u32 { self.inner.pw_refs(pw) }
    fn a_width(&self) -> u32 { self.inner.a_width() }
    fn a_wm(&self, b: u32) -> Option<[u32; 9]> { self.inner.a_wm(b) }
    fn plane_wm(&self, c: u32, h: u32, w: u32, b: u32) -> Option<[u32; 9]> { self.inner.plane_wm(c, h, w, b) }
    fn ddb_reconfigure_a(&self, p: (u32, u32), c: (u32, u32), wm: Option<[u32; 9]>) -> bool { self.inner.ddb_reconfigure_a(p, c, wm) }
    fn sagv_off(&self) -> bool { self.inner.sagv_off() }
    fn sagv_restore(&self) { self.inner.sagv_restore() }
    fn log(&self, s: &str) { self.inner.log(s) }
}
