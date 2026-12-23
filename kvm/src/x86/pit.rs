//! The 8254 interval timer, pure logic on an injected clock (monotonic ns). Channel 0 is the tick source of GSI 0, channel 2
//! the PC speaker behind port 0x61. The layout of KVM_GET/SET_PIT2 is Linux's `kvm_pit_state2`. BCD counting is stored only.

pub const HZ: u64 = 1_193_182;
pub const STATE_SIZE: usize = 72;
pub const STATE2_SIZE: usize = 112;
pub const FLAG_HPET_LEGACY: u32 = 1;
pub const FLAG_SPEAKER_ON: u32 = 2;
/// Shortest period of the tick, as Linux's `min_timer_period_us`: a guest cannot keep the host busy with it.
pub const MIN_PERIOD_NS: u64 = 200_000;
/// Lost ticks that are made up for.
const MAX_PENDING: u64 = 0x1_0000;

#[derive(Clone, Copy, Debug, Default)]
struct Chan {
    count: u32,
    latch: Option<u16>,
    status: Option<u8>,
    /// Which byte comes next: 1 low only, 2 high only, 3 low of two, 4 high of two.
    read: u8,
    write: u8,
    write_low: u8,
    access: u8,
    mode: u8,
    bcd: bool,
    gate: bool,
    start: u64,
}

impl Chan {
    /// 1..=0x10000, also for whatever userspace stored.
    fn n(&self) -> u64 { if self.count == 0 || self.count > 0x10000 { 0x10000 } else { self.count as u64 } }
    fn elapsed(&self, now: u64) -> u64 { (now.saturating_sub(self.start) as u128 * HZ as u128 / 1_000_000_000) as u64 }
    fn counter(&self, now: u64) -> u16 {
        let (d, n) = (self.elapsed(now), self.n());
        (match self.mode { 0 | 1 | 4 | 5 => n.wrapping_sub(d), 3 => n - (2 * (d % n)) % n, _ => n - d % n }) as u16
    }
    fn out(&self, now: u64) -> bool {
        let (d, n) = (self.elapsed(now), self.n());
        match self.mode { 0 => d >= n, 1 => d < n, 2 => d == 0 || d % n != n - 1, 3 => d % n < (n + 1) / 2, _ => d != n }
    }
    fn load(&mut self, v: u32, now: u64) { self.count = if v == 0 { 0x10000 } else { v }; self.start = now; }
}

#[derive(Clone, Debug)]
pub struct Pit {
    ch: [Chan; 3],
    flags: u32,
    /// Port 0x61 is the PIT's (KVM_PIT_SPEAKER_DUMMY).
    pub speaker: bool,
    /// KVM_REINJECT_CONTROL: a tick waits until the guest has taken the one before.
    pub reinject: bool,
    next: Option<u64>,
    period: u64,
    pending: u64,
    acked: bool,
}

impl Pit {
    pub fn new(speaker: bool, now: u64) -> Pit {
        let c = |gate| Chan { count: 0x10000, mode: 3, gate, start: now, ..Chan::default() };
        Pit { ch: [c(true), c(true), c(false)], flags: 0, speaker, reinject: true, next: None, period: 0, pending: 0, acked: true }
    }

    /// Forget lost ticks: the timer was set anew, or its interrupt was unmasked.
    pub fn reset_reinject(&mut self) { self.pending = 0; self.acked = true; }
    /// The guest is done with the last tick.
    pub fn ack(&mut self) { self.acked = true; }

    fn load(&mut self, c: usize, v: u32, now: u64) {
        self.ch[c].load(v, now);
        if c == 0 { self.arm(now); }
    }
    fn arm(&mut self, now: u64) {
        self.reset_reinject();
        let ns = (self.ch[0].n() * 1_000_000_000 / HZ).max(MIN_PERIOD_NS);
        (self.next, self.period) = match self.ch[0].mode {
            _ if self.flags & FLAG_HPET_LEGACY != 0 => (None, 0),
            0 | 1 | 4 => (Some(now.saturating_add(ns)), 0),
            2 | 3 => (Some(now.saturating_add(ns)), ns),
            _ => (None, 0),
        };
    }

    /// Take the ticks that are due at `now`. True = pulse GSI 0 once.
    pub fn poll(&mut self, now: u64) -> bool {
        if let Some(t) = self.next.filter(|&t| now >= t) {
            let n = if self.period != 0 { (now - t) / self.period + 1 } else { 1 };
            self.next = if self.period != 0 { Some(t.saturating_add(n.saturating_mul(self.period))) } else { None };
            self.pending = if self.reinject { self.pending.saturating_add(n).min(MAX_PENDING) } else { 1 };
        }
        if self.pending == 0 || (self.reinject && !self.acked) { return false; }
        self.pending -= 1;
        self.acked = false;
        true
    }
    /// When [`Pit::poll`] has to run next. An acknowledge can make it due earlier.
    pub fn deadline(&self) -> Option<u64> {
        if self.pending != 0 && (!self.reinject || self.acked) { Some(0) } else { self.next }
    }

    pub fn has_port(&self, port: u16) -> bool { port & !3 == 0x40 || (port == 0x61 && self.speaker) }

    pub fn write(&mut self, port: u16, val: u8, now: u64) {
        match port {
            0x61 => {
                self.flags = self.flags & !FLAG_SPEAKER_ON | if val & 2 != 0 { FLAG_SPEAKER_ON } else { 0 };
                let (c, on) = (&mut self.ch[2], val & 1 != 0);
                if on && !c.gate && matches!(c.mode, 1 | 2 | 3 | 5) { c.start = now; }
                c.gate = on;
            }
            0x43 if val >> 6 == 3 => for i in (0..3).filter(|i| val & 2 << i != 0) {
                let c = &mut self.ch[i];
                if val & 0x20 == 0 && c.latch.is_none() { c.latch = Some(c.counter(now)); }
                if val & 0x10 == 0 && c.status.is_none() {
                    c.status = Some((c.out(now) as u8) << 7 | c.access << 4 | c.mode << 1 | c.bcd as u8);
                }
            },
            0x43 => {
                let c = &mut self.ch[val as usize >> 6];
                match val >> 4 & 3 {
                    0 => if c.latch.is_none() { c.latch = Some(c.counter(now)); },
                    a => {
                        (c.access, c.read, c.write) = (a, a, a);
                        c.latch = None;
                        c.mode = val >> 1 & 7;
                        if c.mode > 5 { c.mode -= 4; }
                        c.bcd = val & 1 != 0;
                    }
                }
            }
            0x40..=0x42 => {
                let i = port as usize & 3;
                let c = &mut self.ch[i];
                let v = match c.write {
                    2 => (val as u32) << 8,
                    3 => { c.write_low = val; c.write = 4; return; }
                    4 => { c.write = 3; (val as u32) << 8 | c.write_low as u32 }
                    _ => val as u32,
                };
                self.load(i, v, now);
            }
            _ => {}
        }
    }

    pub fn read(&mut self, port: u16, now: u64) -> u8 {
        match port {
            0x61 => {
                let c = &self.ch[2];
                // Bit 4 toggles with the memory refresh of old machines; delay loops look at it.
                (self.flags & FLAG_SPEAKER_ON) as u8 | c.gate as u8 | (c.out(now) as u8) << 5 | ((now >> 14 & 1) as u8) << 4
            }
            0x40..=0x42 => {
                let c = &mut self.ch[port as usize & 3];
                if let Some(s) = c.status.take() { return s; }
                let v = c.latch.unwrap_or_else(|| c.counter(now));
                let (b, last) = match c.read {
                    2 => (v >> 8, true),
                    3 => { c.read = 4; (v, false) }
                    4 => { c.read = 3; (v >> 8, true) }
                    _ => (v, true),
                };
                if last { c.latch = None; }
                b as u8
            }
            _ => 0,
        }
    }

    pub fn get_state(&self) -> [u8; STATE2_SIZE] {
        let mut b = [0u8; STATE2_SIZE];
        for (i, c) in self.ch.iter().enumerate() {
            let o = &mut b[i * 24..i * 24 + 24];
            o[0..4].copy_from_slice(&c.count.to_le_bytes());
            o[4..6].copy_from_slice(&c.latch.unwrap_or(0).to_le_bytes());
            // A half-read latch: Linux counts it down with the read state.
            o[6] = if c.latch.is_none() { 0 } else if c.read == 4 { 2 } else { c.access.max(1) };
            o[7] = c.status.is_some() as u8;
            o[8] = c.status.unwrap_or(0);
            o[9] = c.read;
            o[10] = c.write;
            o[11] = c.write_low;
            o[12] = c.access;
            o[13] = c.mode;
            o[14] = c.bcd as u8;
            o[15] = c.gate as u8;
            o[16..24].copy_from_slice(&c.start.to_le_bytes());
        }
        b[72..76].copy_from_slice(&self.flags.to_le_bytes());
        b
    }
    /// KVM_SET_PIT(2): any bytes give a valid timer. The counts start again at `now`, as on Linux. `flags` = None keeps them.
    pub fn set_state(&mut self, b: &[u8; STATE_SIZE], flags: Option<u32>, now: u64) {
        if let Some(f) = flags { self.flags = f & (FLAG_HPET_LEGACY | FLAG_SPEAKER_ON); }
        for (i, c) in self.ch.iter_mut().enumerate() {
            let o = &b[i * 24..i * 24 + 24];
            let mode = o[13] & 7;
            *c = Chan {
                latch: if o[6] != 0 { Some(u16::from_le_bytes([o[4], o[5]])) } else { None },
                status: if o[7] != 0 { Some(o[8]) } else { None },
                read: o[9].min(4), write: o[10].min(4), write_low: o[11], access: o[12] & 3,
                mode: if mode > 5 { mode - 4 } else { mode }, bcd: o[14] != 0, gate: o[15] != 0, ..Chan::default()
            };
            c.load(u32::from_le_bytes([o[0], o[1], o[2], o[3]]).min(0x10000), now);
        }
        self.arm(now);
    }
}
