//! A simulated DP sink for `SimHw` (lane lapmulti-dp): DPCD 0x000..0x6FF with
//! the link-training state machine, failure injection and an AUX write log.
//! Compiled into the kernel (QEMU `i915.pipeb_test=dp1|dp2` on the register
//! simulator) and into drivers/i915-tests.
//!
//! The sink looks at what the PHY does (through the simulator's raw
//! registers): DP_TP_CTL pattern, DDI_BUF_CTL enable/lanes/TRANS_SELECT, so a
//! driver that selects the wrong buffer level or pattern fails training.

use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::{Ref, RefCell, RefMut};

use super::sim::AuxSink;

pub struct SimSink {
    /// DDI port the sink hangs off (1 = B, 2 = C).
    pub port: u32,
    pub dpcd: [u8; 0x700],
    /// Clock recovery never passes at these rate codes.
    pub cr_fail_rates: Vec<u8>,
    /// Channel EQ never passes at these rate codes.
    pub eq_fail_rates: Vec<u8>,
    /// Lanes (bit mask) that never lock.
    pub dead_lanes: u8,
    /// Lowest (voltage swing, pre-emphasis) at which CR passes / EQ passes.
    pub cr_need: (u8, u8),
    pub eq_need: (u8, u8),
    /// EQ-phase status reads that report failure before one can pass; u32::MAX: never.
    pub eq_fail_reads: u32,
    /// The next N AUX transactions reply DEFER.
    pub defer: u32,
    /// Every native AUX write (address, data), in order.
    pub writes: Vec<(u32, Vec<u8>)>,
    /// Lane-set bytes (0x103..) the driver wrote, in order.
    pub lane_sets: Vec<u8>,
    /// The link currently carries a trained, healthy stream.
    pub trained: bool,
    /// Complete trainings seen.
    pub trainings: u32,
    eq_reads: u32,
}

impl SimSink {
    /// A sink with `max_rate` (DPCD rate code), `lanes` lanes, enhanced framing,
    /// TPS3 and 100 us AUX read interval; trains at v0p0.
    pub fn new(port: u32, max_rate: u8, lanes: u8) -> SimSink {
        let mut dpcd = [0u8; 0x700];
        dpcd[0] = 0x12;
        dpcd[1] = max_rate;
        dpcd[2] = lanes | 0x80 | 0x40;
        dpcd[0x200] = 1;
        SimSink { port, dpcd, cr_fail_rates: Vec::new(), eq_fail_rates: Vec::new(), dead_lanes: 0, cr_need: (0, 0), eq_need: (0, 0), eq_fail_reads: 0, defer: 0,
                  writes: Vec::new(), lane_sets: Vec::new(), trained: false, trainings: 0, eq_reads: 0 }
    }

    pub fn into_handle(self) -> SinkHandle { SinkHandle(Rc::new(RefCell::new(self))) }

    /// A link loss as a short HPD pulse would report it.
    pub fn lose_link(&mut self) { self.trained = false; self.dpcd[0x201] |= 0x02; }

    /// Make the sink a branch device (dongle/hub, DOWNSTREAMPORT_PRESENT) with `n` sinks behind it.
    pub fn set_branch(&mut self, n: u8) { self.dpcd[5] |= 1; self.dpcd[0x200] = (n & 0x3f) | (n & 0x40) << 1; }

    /// A sink plugged into / unplugged from behind the branch device; the dongle reports it
    /// with a short HPD pulse (the caller raises the pulse).
    pub fn set_sink_count(&mut self, n: u8) { self.dpcd[0x200] = (n & 0x3f) | (n & 0x40) << 1; }

    fn lanes(&self) -> usize { (self.dpcd[0x101] & 0x1f) as usize }

    /// Status bytes 0x202..0x207 for the current DPCD/PHY state.
    fn status(&mut self, regs: &dyn Fn(u32) -> u32) -> [u8; 6] {
        let mut st = [0u8; 6];
        let pat = self.dpcd[0x102] & 3;
        let lanes = self.lanes().min(4);
        let rate = self.dpcd[0x100];
        if pat == 0 {
            if self.trained {
                for i in 0..lanes { st[i / 2] |= 7 << (4 * (i % 2)); }
                st[2] = 1;
            }
            return st;
        }
        let tp = regs(0x64040 + 0x100 * self.port);
        let buf = regs(0x64000 + 0x100 * self.port);
        let want = match pat { 1 => 0, 2 => 1, _ => 4 };
        let phy = tp >> 31 != 0 && buf >> 31 != 0 && (tp >> 8) & 7 == want && ((buf >> 1) & 7) as usize + 1 == lanes;
        if pat >= 2 { self.eq_reads += 1; }
        let eq_ready = self.eq_fail_reads != u32::MAX && self.eq_reads > self.eq_fail_reads;
        let sel = (buf >> 24) & 0xF;
        let mut all_eq = lanes > 0;
        for i in 0..lanes {
            let b = self.dpcd[0x103 + i];
            let (v, p) = (b & 3, (b >> 3) & 3);
            let idx = super::buf_trans::dp_level_index(v, p);
            let level_ok = phy && idx == Some(sel as usize);
            let cr = level_ok && self.dead_lanes & 1 << i == 0 && !self.cr_fail_rates.contains(&rate)
                && v >= self.cr_need.0 && p >= self.cr_need.1;
            let eq = cr && pat >= 2 && eq_ready && !self.eq_fail_rates.contains(&rate) && v >= self.eq_need.0 && p >= self.eq_need.1;
            all_eq &= eq;
            st[i / 2] |= (cr as u8 | if eq { 6 } else { 0 }) << (4 * (i % 2));
        }
        if pat >= 2 && all_eq { st[2] = 1; self.trained = true; self.trainings += 1; }
        let need = if pat == 1 || !eq_ready { self.cr_need } else { self.eq_need };
        let a = need.0 | need.1 << 2;
        st[4] = a | a << 4;
        st[5] = a | a << 4;
        st
    }
}

impl AuxSink for SimSink {
    fn xfer(&mut self, regs: &dyn Fn(u32) -> u32, tx: &[u8], rx: &mut [u8; 20]) -> Result<usize, &'static str> {
        if self.defer > 0 { self.defer -= 1; rx[0] = 0x20; return Ok(1); }
        if tx.len() < 4 { return Err("sim sink: short request"); }
        let cmd = tx[0] >> 4;
        let addr = (tx[0] as usize & 0xf) << 16 | (tx[1] as usize) << 8 | tx[2] as usize;
        let len = tx[3] as usize + 1;
        if addr + len > self.dpcd.len() { return Err("sim sink: address out of range"); }
        match cmd {
            8 => {
                let data = &tx[4..];
                if data.len() != len { return Err("sim sink: bad write length"); }
                self.writes.push((addr as u32, data.to_vec()));
                for (i, b) in data.iter().enumerate() {
                    let a = addr + i;
                    match a {
                        0x201 => self.dpcd[a] &= !b,
                        0x102 => {
                            self.dpcd[a] = *b;
                            if b & 3 == 1 { self.eq_reads = 0; self.trained = false; }
                        }
                        0x103..=0x106 => { self.dpcd[a] = *b; self.lane_sets.push(*b); }
                        _ => self.dpcd[a] = *b,
                    }
                }
                rx[0] = 0;
                Ok(1)
            }
            9 => {
                if len > 16 { return Err("sim sink: long read"); }
                let mut out = [0u8; 16];
                for i in 0..len { out[i] = self.dpcd[addr + i]; }
                // Link status 0x202..0x207 is live state, also when read as part of 0x200..0x205.
                if addr < 0x208 && addr + len > 0x202 {
                    let st = self.status(regs);
                    for i in 0..len { let a = addr + i; if (0x202..0x208).contains(&a) { out[i] = st[a - 0x202]; } }
                }
                rx[0] = 0;
                rx[1..1 + len].copy_from_slice(&out[..len]);
                Ok(1 + len)
            }
            _ => { rx[0] = 0x10; Ok(1) } // I2C-over-AUX: native NACK (no EDID in the sim sink)
        }
    }
}

/// Shared handle: one end in the `SimHw`, one in the test.
#[derive(Clone)]
pub struct SinkHandle(Rc<RefCell<SimSink>>);

impl SinkHandle {
    pub fn borrow(&self) -> Ref<'_, SimSink> { self.0.borrow() }
    pub fn borrow_mut(&self) -> RefMut<'_, SimSink> { self.0.borrow_mut() }
}

// SAFETY: a handle only lives inside a `SimHw` (single-threaded, behind the
// kernel's spin mutex) and its test; the Rc is never shared across threads.
unsafe impl Send for SinkHandle {}

impl AuxSink for SinkHandle {
    fn xfer(&mut self, regs: &dyn Fn(u32) -> u32, tx: &[u8], rx: &mut [u8; 20]) -> Result<usize, &'static str> {
        self.0.borrow_mut().xfer(regs, tx, rx)
    }
}
