//! What adjtimex steers the clock with: a frequency, an offset that is worked
//! off slowly (the PLL of ADJ_OFFSET, the fixed 500 us a second of adjtime), the
//! length of a tick, leap seconds, and the values that are only kept for others
//! to read. The rules are those of Linux (kernel/time/ntp.c, RFC 1589).
//!
//! Linux hands out a part of the offset at each second of the wall clock. Here
//! one timer does, and only while there is something to hand out: `Ntp::wake`
//! says when, `Ntp::advance` does it. A timer that comes late has slewed for too
//! long; the next second makes up for it.
//!
//! No clock is read and nothing is set here: `sched/clock-tests` runs this file
//! on the host.

pub const NS: i64 = 1_000_000_000;

// struct timex as 64-bit words, the same on both architectures.
pub const WORDS: usize = 26;
const MODES: usize = 0;
const OFFSET: usize = 1;
const FREQ: usize = 2;
const MAXERROR: usize = 3;
const ESTERROR: usize = 4;
const STATUS: usize = 5;
const CONSTANT: usize = 6;
const PRECISION: usize = 7;
const TOLERANCE: usize = 8;
const TIME_SEC: usize = 9;
const TIME_USEC: usize = 10;
const TICK: usize = 11;
/// ppsfreq, jitter, shift, stabil, jitcnt, calcnt, errcnt, stbcnt: no PPS.
const PPS: core::ops::Range<usize> = 12..20;
const TAI: usize = 20;
pub type Timex = [i64; WORDS];

pub const ADJ_OFFSET: u32 = 0x0001;
pub const ADJ_FREQUENCY: u32 = 0x0002;
pub const ADJ_MAXERROR: u32 = 0x0004;
pub const ADJ_ESTERROR: u32 = 0x0008;
pub const ADJ_STATUS: u32 = 0x0010;
pub const ADJ_TIMECONST: u32 = 0x0020;
pub const ADJ_TAI: u32 = 0x0080;
pub const ADJ_SETOFFSET: u32 = 0x0100;
pub const ADJ_MICRO: u32 = 0x1000;
pub const ADJ_NANO: u32 = 0x2000;
pub const ADJ_TICK: u32 = 0x4000;
/// The two calls of adjtime(3): 0x8001 sets, 0xa001 reads.
const ADJ_ADJTIME: u32 = 0x8000;
const ADJ_SINGLESHOT: u32 = 0x0001;
const ADJ_READONLY: u32 = 0x2000;

pub const STA_PLL: i32 = 0x0001;
pub const STA_FLL: i32 = 0x0008;
pub const STA_INS: i32 = 0x0010;
pub const STA_DEL: i32 = 0x0020;
pub const STA_UNSYNC: i32 = 0x0040;
pub const STA_FREQHOLD: i32 = 0x0080;
const STA_CLOCKERR: i32 = 0x1000;
pub const STA_NANO: i32 = 0x2000;
const STA_MODE: i32 = 0x4000;
/// The bits a caller cannot set.
const STA_RONLY: i32 = 0xff00;

pub const TIME_OK: i32 = 0;
pub const TIME_INS: i32 = 1;
pub const TIME_DEL: i32 = 2;
pub const TIME_OOP: i32 = 3;
pub const TIME_WAIT: i32 = 4;
pub const TIME_ERROR: i32 = 5;

const SHIFT_PLL: i64 = 2;
const SHIFT_FLL: i64 = 2;
const MAXTC: i64 = 10;
/// Seconds between two offsets: below, the PLL; above, the FLL.
const MINSEC: i64 = 256;
const MAXSEC: i64 = 2048;
/// ns: the largest offset that is worked off.
const MAXPHASE: i64 = 500_000_000;
/// ns << 32 per second in one unit of `timex.freq` (2^-16 ppm).
const PPM_SCALE: i64 = 1000 << 16;
const MAXFREQ: i64 = 500_000 << 32;
/// us: from here on nobody knows the time.
const PHASE_LIMIT: i64 = (MAXPHASE / 1000) << 5;
/// ns << 32 in a second: with the longest tick and frequency below `clock::RATE_MAX`.
const MAXSLEW: i64 = 140_000_000 << 32;
/// us that adjtime works off in a second.
const MAX_ADJUST: i64 = 500;
const MAX_TAI: i64 = 100_000;
const DAY: i64 = 86_400;
const NEVER: i64 = i64::MAX;

const EPERM: isize = -1;
const EINVAL: isize = -22;

/// One moment on the three clocks, ns.
#[derive(Clone, Copy, Debug)]
pub struct Now { pub mono: u64, pub raw: u64, pub real: u64 }

impl Now { fn secs(&self) -> i64 { (self.real / NS as u64) as i64 } }

#[derive(Clone, Copy, Debug)]
pub struct Ntp {
    status: i32,
    state: i32,
    /// ns << 32 per second.
    freq: i64,
    constant: i64,
    /// ns << 32 that the PLL still hands out.
    offset: i64,
    /// us that adjtime still hands out.
    adjust: i64,
    /// us; 10000 is the rate of the counter.
    tick: i64,
    maxerror: i64,
    /// The monotonic second `maxerror` was true at. It grows from there.
    max_at: u64,
    esterror: i64,
    /// The wall-clock second of the last ADJ_OFFSET.
    reftime: i64,
    /// The wall-clock second at which a leap second is due.
    next_leap: i64,
    pub tai: i32,
    /// ns << 32 of the parts so far that the clock has not made up yet; below 0
    /// if a late timer made it do too much.
    owed: i64,
    /// What is handed out now, ns << 32 per second, since `from` (raw ns),
    /// until `due` (monotonic ns).
    slew: i64,
    from: u64,
    due: u64,
}

/// Linux shift_right: toward 0 for both signs.
fn shr(x: i64, s: i64) -> i64 { if x < 0 { -(-x >> s) } else { x >> s } }

impl Ntp {
    pub const fn new() -> Self {
        Ntp {
            status: STA_UNSYNC, state: TIME_OK, freq: 0, constant: 2, offset: 0, adjust: 0, tick: 10_000,
            maxerror: PHASE_LIMIT, max_at: 0, esterror: PHASE_LIMIT, reftime: 0, next_leap: NEVER, tai: 0,
            owed: 0, slew: 0, from: 0, due: u64::MAX,
        }
    }

    /// What the clock gains now, ns << 32 per second.
    pub fn rate(&self) -> i64 { ((self.tick * 100_000 - NS) << 32) + self.freq + self.slew }

    /// Do what is due at `now`. The answer is a leap second: the seconds by
    /// which the wall clock has to be set forward.
    pub fn advance(&mut self, now: Now) -> i32 {
        if self.slew != 0 && now.mono >= self.due { self.second(now); }
        self.leap(now.secs())
    }

    /// When `advance` has something to do again, monotonic ns.
    pub fn wake(&self, now: Now) -> Option<u64> {
        let leap = match self.state {
            // On to TIME_INS or TIME_DEL.
            TIME_OK if self.status & (STA_INS | STA_DEL) != 0 => now.mono + NS as u64,
            // An hour at most: the wall clock may be set in between.
            TIME_INS | TIME_DEL if self.next_leap != NEVER =>
                now.mono + ((self.next_leap as u64).saturating_mul(NS as u64)).saturating_sub(now.real).min(3600 * NS as u64),
            TIME_OOP => now.mono + ((self.next_leap as u64).saturating_mul(NS as u64)).saturating_sub(now.real).min(2 * NS as u64),
            _ => u64::MAX,
        };
        let w = leap.min(if self.slew != 0 { self.due } else { u64::MAX });
        if w == u64::MAX { None } else { Some(w) }
    }

    /// The end of a second of slewing, or the begin of the first.
    fn second(&mut self, now: Now) {
        let ran = now.raw.saturating_sub(self.from) as i128;
        let done = self.slew as i128 * ran / NS as i128;
        // Less than a nanosecond goes at once, else it would take hours.
        let part = if self.offset.abs() < 1 << 32 { self.offset } else { shr(self.offset, SHIFT_PLL + self.constant) };
        self.offset -= part;
        let us = self.adjust.clamp(-MAX_ADJUST, MAX_ADJUST);
        self.adjust -= us;
        let owed = self.owed as i128 - done + part as i128 + ((us as i128 * 1000) << 32);
        self.owed = owed.clamp(-((NS as i128) << 32), (NS as i128) << 32) as i64;
        if self.offset == 0 && self.adjust == 0 && self.owed.abs() < 1 << 32 { return self.stop(); }
        self.slew = self.owed.clamp(-MAXSLEW, MAXSLEW);
        // Something is left for later: go on.
        if self.slew == 0 { self.slew = 1; }
        self.from = now.raw;
        self.due = now.mono + NS as u64;
    }

    /// Nothing is handed out any more.
    pub fn stop(&mut self) {
        self.adjust = 0;
        self.offset = 0;
        self.owed = 0;
        self.slew = 0;
        self.due = u64::MAX;
    }

    fn leap(&mut self, secs: i64) -> i32 {
        let want = self.status & (STA_INS | STA_DEL);
        match self.state {
            TIME_OK if want & STA_INS != 0 => { self.state = TIME_INS; self.next_leap = secs + DAY - secs % DAY; }
            TIME_OK if want & STA_DEL != 0 => { self.state = TIME_DEL; self.next_leap = secs + DAY - (secs + 1) % DAY; }
            TIME_INS if want & STA_INS == 0 => { self.state = TIME_OK; self.next_leap = NEVER; }
            TIME_DEL if want & STA_DEL == 0 => { self.state = TIME_OK; self.next_leap = NEVER; }
            // 23:59:59 once more, until `next_leap` comes again.
            TIME_INS if secs >= self.next_leap => { self.state = TIME_OOP; self.tai += 1; return -1; }
            TIME_DEL if secs >= self.next_leap => { self.state = TIME_WAIT; self.next_leap = NEVER; self.tai -= 1; return 1; }
            TIME_OOP if secs >= self.next_leap => { self.state = TIME_WAIT; self.next_leap = NEVER; }
            TIME_WAIT if want == 0 => self.state = TIME_OK,
            _ => {}
        }
        0
    }

    /// The wall clock was set: what was to be worked off belongs to the old
    /// time, and how good the new one is nobody has said yet.
    pub fn clear(&mut self) {
        self.stop();
        self.status |= STA_UNSYNC;
        self.maxerror = PHASE_LIMIT;
        self.esterror = PHASE_LIMIT;
        self.next_leap = NEVER;
        if self.state == TIME_OOP { self.state = TIME_WAIT; }
    }

    /// May the caller, `cap`: with CAP_SYS_TIME, ask for this?
    pub fn check(t: &Timex, cap: bool) -> Result<(), isize> {
        let modes = t[MODES] as u32;
        if modes & ADJ_ADJTIME != 0 {
            if modes & ADJ_SINGLESHOT == 0 { return Err(EINVAL); }
            if modes & ADJ_READONLY == 0 && !cap { return Err(EPERM); }
        } else {
            if modes != 0 && !cap { return Err(EPERM); }
            if modes & ADJ_TICK != 0 && !(9_000..=11_000).contains(&t[TICK]) { return Err(EINVAL); }
        }
        if modes & ADJ_SETOFFSET != 0 {
            if !cap { return Err(EPERM); }
            let end = if modes & ADJ_NANO != 0 { NS } else { 1_000_000 };
            if !(0..end).contains(&t[TIME_USEC]) { return Err(EINVAL); }
        }
        if modes & ADJ_FREQUENCY != 0 && t[FREQ].checked_mul(PPM_SCALE).is_none() { return Err(EINVAL); }
        Ok(())
    }

    /// ADJ_SETOFFSET: ns by which the wall clock is to be set forward.
    pub fn step(t: &Timex) -> Option<i64> {
        let modes = t[MODES] as u32;
        if modes & ADJ_SETOFFSET == 0 { return None; }
        let sub = if modes & ADJ_NANO != 0 { t[TIME_USEC] } else { t[TIME_USEC] * 1000 };
        Some(t[TIME_SEC].saturating_mul(NS).saturating_add(sub))
    }

    /// The call itself, after `check`, `advance` and the step. Fills in all but
    /// the time and answers the state of the clock.
    pub fn adjtimex(&mut self, t: &mut Timex, now: Now) -> i32 {
        let modes = t[MODES] as u32;
        self.age(now);
        if modes & ADJ_ADJTIME != 0 {
            let left = self.adjust;
            if modes & ADJ_READONLY == 0 {
                // What a caller can want is far below; Linux takes any number.
                self.adjust = t[OFFSET].clamp(-(NEVER >> 20), NEVER >> 20);
            }
            t[OFFSET] = left;
        } else {
            if modes != 0 { self.set(modes, t, now); }
            let ns = shr(self.offset, 32);
            t[OFFSET] = if self.status & STA_NANO != 0 { ns } else { ns / 1000 };
        }
        // Idle until now: the first part goes out at once.
        if self.slew == 0 && (self.offset != 0 || self.adjust != 0) { self.second(now); }

        let low = |old: i64, v: i32| old & !0xffff_ffff | v as u32 as i64;
        t[FREQ] = self.freq / PPM_SCALE;
        t[MAXERROR] = self.maxerror;
        t[ESTERROR] = self.esterror;
        t[STATUS] = low(t[STATUS], self.status);
        t[CONSTANT] = self.constant;
        t[PRECISION] = 1;
        t[TOLERANCE] = MAXFREQ / PPM_SCALE;
        t[TICK] = self.tick;
        t[PPS].fill(0);
        t[TAI] = low(t[TAI], self.tai);
        if self.status & (STA_UNSYNC | STA_CLOCKERR) != 0 { TIME_ERROR } else { self.state }
    }

    /// The time in the answer: microseconds, or nanoseconds with STA_NANO.
    pub fn set_time(&self, t: &mut Timex, real: u64) {
        let (s, ns) = ((real / NS as u64) as i64, (real % NS as u64) as i64);
        t[TIME_SEC] = s;
        t[TIME_USEC] = if self.status & STA_NANO != 0 { ns } else { ns / 1000 };
    }

    /// Nobody confirmed the time since `max_at`: it may be wrong by 500 us more
    /// for each second.
    fn age(&mut self, now: Now) {
        let s = now.mono / NS as u64;
        let v = self.maxerror.saturating_add((s.saturating_sub(self.max_at) as i64).saturating_mul(500));
        if v > PHASE_LIMIT { self.status |= STA_UNSYNC; }
        self.maxerror = v.min(PHASE_LIMIT);
        self.max_at = s;
    }

    fn set(&mut self, modes: u32, t: &Timex, now: Now) {
        if modes & ADJ_STATUS != 0 {
            let new = t[STATUS] as i32;
            if self.status & STA_PLL != 0 && new & STA_PLL == 0 {
                self.state = TIME_OK;
                self.status = STA_UNSYNC;
                self.next_leap = NEVER;
            }
            if self.status & STA_PLL == 0 && new & STA_PLL != 0 { self.reftime = now.secs(); }
            self.status = self.status & STA_RONLY | new & !STA_RONLY;
        }
        if modes & ADJ_NANO != 0 { self.status |= STA_NANO; }
        if modes & ADJ_MICRO != 0 { self.status &= !STA_NANO; }
        if modes & ADJ_FREQUENCY != 0 { self.freq = (t[FREQ] * PPM_SCALE).clamp(-MAXFREQ, MAXFREQ); }
        if modes & ADJ_MAXERROR != 0 { self.maxerror = t[MAXERROR].clamp(0, PHASE_LIMIT); }
        if modes & ADJ_ESTERROR != 0 { self.esterror = t[ESTERROR].clamp(0, PHASE_LIMIT); }
        if modes & ADJ_TIMECONST != 0 {
            let c = t[CONSTANT].clamp(0, MAXTC);
            self.constant = (if self.status & STA_NANO != 0 { c } else { c + 4 }).min(MAXTC);
        }
        if modes & ADJ_TAI != 0 && (0..=MAX_TAI).contains(&t[CONSTANT]) { self.tai = t[CONSTANT] as i32; }
        if modes & ADJ_OFFSET != 0 { self.pll(t[OFFSET], now); }
        if modes & ADJ_TICK != 0 { self.tick = t[TICK]; }
    }

    /// Linux ntp_update_offset: the offset is worked off, and what it says about
    /// the frequency is taken over.
    fn pll(&mut self, offset: i64, now: Now) {
        if self.status & STA_PLL == 0 { return; }
        let ns = if self.status & STA_NANO != 0 { offset } else { offset.clamp(-1_000_000, 1_000_000) * 1000 };
        let ns = ns.clamp(-MAXPHASE, MAXPHASE);
        let mut secs = if self.status & STA_FREQHOLD != 0 { 0 } else { now.secs() - self.reftime };
        self.reftime = now.secs();
        self.status &= !STA_MODE;
        let mut adj = 0i128;
        if secs >= MINSEC && (self.status & STA_FLL != 0 || secs > MAXSEC) {
            self.status |= STA_MODE;
            adj = ((ns as i128) << (32 - SHIFT_FLL)) / secs as i128;
        }
        // A long pause must not give the PLL a large gain.
        secs = secs.min(1 << (SHIFT_PLL + 1 + self.constant));
        adj += (ns as i128 * secs as i128) << (32 - 2 * (SHIFT_PLL + 2 + self.constant));
        self.freq = (adj + self.freq as i128).clamp(-MAXFREQ as i128, MAXFREQ as i128) as i64;
        self.offset = ns << 32;
    }
}
