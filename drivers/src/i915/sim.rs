//! Register simulator for the extra-pipe sequencer (lane lapmulti-hdmi).
//!
//! `SimHw` is a `DispHw` backed by a register file with just enough hardware
//! behaviour for the HDMI/DP sequences: power wells (request -> state), the
//! DPLL lock, TRANSCONF state, DDI_BUF_CTL idle, the pipe frame counter on a
//! virtual 60 Hz clock, and the DDB latch rule (no live pipe's latched range
//! may overlap another's at any PLANE_SURF write). Every register write and
//! every non-register event is appended to `trace` as text, which the host
//! tests compare with checked-in golden files.
//!
//! Single-threaded (RefCell); the kernel wraps it in a spin mutex. Compiled
//! into the kernel (QEMU `i915.pipeb_stub=2`) and into drivers/i915-tests.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use super::disphw::{DispHw, Pw};

/// Failure injection bits for `SimHw::fail`.
pub const F_PLL_NOLOCK: u32 = 1;
pub const F_TRANS_NOSTATE: u32 = 2;
pub const F_PW_NOSTATE: u32 = 4;
pub const F_WM_NONE: u32 = 8;
pub const F_DDI_NOIDLE: u32 = 16;

/// A simulated DP sink behind an AUX channel (`sim_sink.rs`). `regs` reads
/// the simulator's raw registers so the sink can check what the PHY is doing
/// (DP_TP_CTL pattern, DDI_BUF_CTL level and lanes).
pub trait AuxSink: Send {
    fn xfer(&mut self, regs: &dyn Fn(u32) -> u32, tx: &[u8], rx: &mut [u8; 20]) -> Result<usize, &'static str>;
}

const PWR_WELL_CTL2: u32 = 0x45404;
const DPLL_STATUS: u32 = 0x6C060;
const FRAME_NS: u64 = 16_666_667;

fn pw_idx(p: Pw) -> usize { match p { Pw::Pw2 => 0, Pw::DdiBIo => 1, Pw::DdiCIo => 2 } }
/// Request bit in PWR_WELL_CTL2 (state is the bit below it).
fn pw_req(p: Pw) -> u32 { match p { Pw::Pw2 => 1 << 31, Pw::DdiBIo => 1 << 5, Pw::DdiCIo => 1 << 7 } }

struct St {
    regs: BTreeMap<u32, u32>,
    trace: Vec<String>,
    log: Vec<String>,
    viol: Vec<String>,
    t_ns: u64,
    refs: [u32; 3],
    /// per pipe (A, B, C): time the transcoder came on, frame count then
    on_t: [u64; 3],
    base: [u32; 3],
    /// per pipe: latched plane + cursor DDB ranges of a live plane
    latched: [Option<((u32, u32), (u32, u32))>; 3],
    sagv_on: bool,
    sinks: [Option<Box<dyn AuxSink>>; 3],
}

pub struct SimHw {
    st: RefCell<St>,
    pub fail: Cell<u32>,
    pub a_width: Cell<u32>,
    /// Called with the new pipe A cursor DDB range, like `kms::ddb_reconfigure` tells `cursor`.
    pub on_cursor_ddb: Cell<Option<fn((u32, u32))>>,
}

fn range(v: u32) -> (u32, u32) {
    if v == 0 { (0, 0) } else { (v & 0x7FF, ((v >> 16) & 0x7FF) + 1) }
}

impl SimHw {
    /// A laptop-like start: pipe A (eDP, DPLL0, DDI-A) lit with the whole
    /// DDB [0,860) + cursor [860,892), everything else off.
    pub fn new() -> Self {
        let mut regs = BTreeMap::new();
        regs.insert(0x6C058, 0x0000_0001); // DPLL_CTRL1: DPLL0 override
        regs.insert(0x6C05C, 0);
        regs.insert(0x64000, 1 << 31);     // DDI_BUF_CTL_A
        regs.insert(0x46010, 1 << 31);     // LCPLL1_CTL (DPLL0)
        regs.insert(0x7F008, 1 << 31);     // TRANSCONF_EDP
        regs.insert(0x70180, 1 << 31);     // PLANE_CTL_1_A
        regs.insert(0x7019C, 0x0010_0000); // PLANE_SURF_1_A
        regs.insert(0x7027C, super::ddb::ddb_entry(0, 860));
        regs.insert(0x7017C, super::ddb::ddb_entry(860, 892));
        let mut st = St { regs, trace: Vec::new(), log: Vec::new(), viol: Vec::new(), t_ns: 1_000_000_000,
                          refs: [0; 3], on_t: [0; 3], base: [0; 3], latched: [None; 3], sagv_on: true, sinks: [None, None, None] };
        st.latched[0] = Some(((0, 860), (860, 892)));
        SimHw { st: RefCell::new(st), fail: Cell::new(0), a_width: Cell::new(1920), on_cursor_ddb: Cell::new(None) }
    }

    pub fn trace(&self) -> Vec<String> { self.st.borrow().trace.clone() }
    pub fn trace_text(&self) -> String { let mut s = String::new(); for l in self.st.borrow().trace.iter() { s.push_str(l); s.push('\n'); } s }
    pub fn clear_trace(&self) { self.st.borrow_mut().trace.clear(); }
    pub fn violations(&self) -> Vec<String> { self.st.borrow().viol.clone() }
    pub fn logs(&self) -> Vec<String> { self.st.borrow().log.clone() }
    /// Raw register value without the derived bits.
    pub fn raw(&self, reg: u32) -> u32 { *self.st.borrow().regs.get(&reg).unwrap_or(&0) }
    pub fn sagv_on(&self) -> bool { self.st.borrow().sagv_on }
    pub fn latched(&self, pipe: usize) -> Option<((u32, u32), (u32, u32))> { self.st.borrow().latched[pipe] }
    /// Put a sink behind AUX channel `ch` (1 = B, 2 = C).
    pub fn set_sink(&self, ch: u8, s: Box<dyn AuxSink>) { self.st.borrow_mut().sinks[ch as usize] = Some(s); }
    pub fn set_reg(&self, reg: u32, v: u32) { self.st.borrow_mut().regs.insert(reg, v); }

    fn frames(st: &St, pipe: usize) -> u32 {
        let conf = *st.regs.get(&(0x70008 + 0x1000 * pipe as u32)).unwrap_or(&0);
        if conf >> 31 != 0 { st.base[pipe].wrapping_add(((st.t_ns - st.on_t[pipe]) / FRAME_NS) as u32) } else { st.base[pipe] }
    }

    fn rd(&self, reg: u32) -> u32 {
        let st = self.st.borrow();
        let raw = *st.regs.get(&reg).unwrap_or(&0);
        let f = self.fail.get();
        match reg {
            PWR_WELL_CTL2 => {
                if f & F_PW_NOSTATE != 0 { return raw; }
                let mut v = raw;
                for p in [Pw::Pw2, Pw::DdiBIo, Pw::DdiCIo] { if raw & pw_req(p) != 0 { v |= pw_req(p) >> 1; } }
                v
            }
            DPLL_STATUS => {
                let mut v = raw;
                if f & F_PLL_NOLOCK == 0 {
                    for (id, ctl) in [(1u32, 0x46014u32), (2, 0x46040), (3, 0x46060)] {
                        if st.regs.get(&ctl).copied().unwrap_or(0) >> 31 != 0 { v |= 1 << (8 * id); }
                    }
                }
                v
            }
            0x70008 | 0x71008 | 0x72008 => {
                if f & F_TRANS_NOSTATE != 0 { return raw & !(1 << 30); }
                if raw >> 31 != 0 { raw | 1 << 30 } else { raw & !(1 << 30) }
            }
            0x64000 | 0x64100 | 0x64200 => {
                if raw >> 31 == 0 && f & F_DDI_NOIDLE == 0 { raw | 1 << 7 } else { raw & !(1 << 7) }
            }
            // DP_TP_STATUS: IDLE_DONE (25) once the idle pattern is on the wire
            0x64144 | 0x64244 => {
                let ctl = *st.regs.get(&(reg - 4)).unwrap_or(&0);
                if ctl >> 31 != 0 && (ctl >> 8) & 7 == 2 { raw | 1 << 25 } else { raw & !(1 << 25) }
            }
            0x70040 | 0x71040 | 0x72040 => Self::frames(&st, ((reg - 0x70040) >> 12) as usize),
            0x701AC | 0x711AC | 0x721AC => *st.regs.get(&(reg - 0x10)).unwrap_or(&0),
            _ => raw,
        }
    }

    fn latch(st: &mut St, pipe: usize) {
        let b = 0x1000 * pipe as u32;
        let ctl = *st.regs.get(&(0x70180 + b)).unwrap_or(&0);
        if ctl >> 31 == 0 { st.latched[pipe] = None; return; }
        let p = range(*st.regs.get(&(0x7027C + b)).unwrap_or(&0));
        let c = range(*st.regs.get(&(0x7017C + b)).unwrap_or(&0));
        st.latched[pipe] = Some((p, c));
        for o in 0..3 {
            if o == pipe { continue; }
            if let Some((op, oc)) = st.latched[o] {
                for a in [p, c] { for z in [op, oc] {
                    if super::ddb::overlaps(a, z) {
                        st.viol.push(format!("ddb: pipe {} {:?} overlaps live pipe {} {:?} at latch", pipe, a, o, z));
                    }
                } }
            }
        }
    }
}

impl DispHw for SimHw {
    fn r(&self, reg: u32) -> u32 { self.rd(reg) }

    fn w(&self, reg: u32, v: u32) {
        let mut st = self.st.borrow_mut();
        st.trace.push(format!("W {:05x} {:08x}", reg, v));
        let old = *st.regs.get(&reg).unwrap_or(&0);
        if matches!(reg, 0x70008 | 0x71008 | 0x72008) && (old ^ v) >> 31 != 0 {
            let pipe = ((reg - 0x70008) >> 12) as usize;
            st.base[pipe] = Self::frames(&st, pipe);
            st.on_t[pipe] = st.t_ns;
        }
        // IIR bits clear on write-1
        let v = if matches!(reg, 0x44408 | 0x44418 | 0x44428) { old & !v } else { v };
        st.regs.insert(reg, v);
        if matches!(reg, 0x7019C | 0x7119C | 0x7219C) { Self::latch(&mut st, ((reg - 0x7019C) >> 12) as usize); }
    }

    fn wait(&self, reg: u32, mask: u32, val: u32, timeout_us: u64) -> Result<u64, u32> {
        let mut us = 0u64;
        loop {
            let v = self.rd(reg);
            if v & mask == val { return Ok(us); }
            if us >= timeout_us { return Err(v); }
            self.st.borrow_mut().t_ns += 1000;
            us += 1;
        }
    }

    fn udelay(&self, us: u64) { self.st.borrow_mut().t_ns += us * 1000; }
    fn now_ns(&self) -> u64 { self.st.borrow().t_ns }
    fn aux(&self, ch: u8, tx: &[u8], rx: &mut [u8; 20]) -> Result<usize, &'static str> {
        let mut st = self.st.borrow_mut();
        if tx.len() >= 4 {
            let addr = (tx[0] as u32 & 0xf) << 16 | (tx[1] as u32) << 8 | tx[2] as u32;
            let mut l = format!("A {} {:05x}", if tx[0] >> 4 & 1 != 0 { "R" } else { "W" }, addr);
            if tx[0] >> 4 & 1 == 0 { for b in &tx[4..] { l.push_str(&format!(" {:02x}", b)); } } else { l.push_str(&format!(" len {}", tx[3] as u32 + 1)); }
            st.trace.push(l);
        }
        let St { regs, sinks, .. } = &mut *st;
        let Some(Some(sink)) = sinks.get_mut(ch as usize) else { return Err("sim: no sink") };
        sink.xfer(&|r| *regs.get(&r).unwrap_or(&0), tx, rx)
    }

    fn pw_get(&self, pw: Pw) -> bool {
        {
            let mut st = self.st.borrow_mut();
            st.trace.push(format!("E pw_get {}", pw.name()));
            let i = pw_idx(pw);
            st.refs[i] += 1;
            if st.refs[i] == 1 { let o = *st.regs.get(&PWR_WELL_CTL2).unwrap_or(&0); st.regs.insert(PWR_WELL_CTL2, o | pw_req(pw)); }
        }
        let want = pw_req(pw) >> 1;
        self.wait(PWR_WELL_CTL2, want, want, 1000).is_ok()
    }

    fn pw_put(&self, pw: Pw) {
        let mut st = self.st.borrow_mut();
        st.trace.push(format!("E pw_put {}", pw.name()));
        let i = pw_idx(pw);
        st.refs[i] = st.refs[i].saturating_sub(1);
        if st.refs[i] == 0 { let o = *st.regs.get(&PWR_WELL_CTL2).unwrap_or(&0); st.regs.insert(PWR_WELL_CTL2, o & !pw_req(pw)); }
    }

    fn pw_refs(&self, pw: Pw) -> u32 { self.st.borrow().refs[pw_idx(pw)] }
    fn a_width(&self) -> u32 { self.a_width.get() }

    fn a_wm(&self, blocks: u32) -> Option<[u32; 9]> { self.plane_wm(148_500, 2200, self.a_width.get(), blocks) }

    fn plane_wm(&self, _clock_khz: u32, _htotal: u32, width: u32, blocks: u32) -> Option<[u32; 9]> {
        if self.fail.get() & F_WM_NONE != 0 { return None; }
        let need = (width * 4 + 511) / 512 + 2;
        if blocks < need { return None; }
        let mut w = [0u32; 9];
        w[0] = 1 << 31 | need;
        Some(w)
    }

    fn ddb_reconfigure_a(&self, plane: (u32, u32), cursor: (u32, u32), wm: Option<[u32; 9]>) -> bool {
        let mut st = self.st.borrow_mut();
        st.trace.push(format!("E ddb_a plane [{},{}) cursor [{},{}) wm0 {:08x}", plane.0, plane.1, cursor.0, cursor.1, wm.map_or(0, |w| w[0])));
        st.regs.insert(0x7027C, super::ddb::ddb_entry(plane.0, plane.1));
        st.regs.insert(0x7017C, super::ddb::ddb_entry(cursor.0, cursor.1));
        Self::latch(&mut st, 0);
        drop(st);
        if let Some(f) = self.on_cursor_ddb.get() { f(cursor); }
        true
    }

    fn sagv_off(&self) -> bool {
        let mut st = self.st.borrow_mut();
        st.trace.push(String::from("E sagv_off"));
        let was = st.sagv_on;
        st.sagv_on = false;
        was
    }
    fn sagv_restore(&self) { let mut st = self.st.borrow_mut(); st.trace.push(String::from("E sagv_restore")); st.sagv_on = true; }
    fn log(&self, s: &str) { self.st.borrow_mut().log.push(String::from(s)); }
}
