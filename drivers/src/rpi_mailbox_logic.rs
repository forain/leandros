//! State of the VideoCore property mailbox, without MMIO, locks or a clock of its own, so that host tests
//! drive it against a simulated mailbox (`drivers/rpi-misc-tests`). `rpi_mailbox` owns the one [`Link`],
//! calls it under a short lock and waits outside that lock.
//!
//! - One message at a time, as Linux (`raspberrypi.c`, `transaction_lock`). Whoever calls [`Link::pump`]
//!   completes the message of any waiter, so nobody depends on the sender running.
//! - Every message has its own buffer. After a timeout the firmware may still answer, so that buffer is
//!   not used again until its doorbell came back: a late reply can neither be taken for the reply to
//!   another request nor overwrite one.
//! - The first timeout declares the firmware dead. From then on calls are refused at once; a probe that
//!   nobody waits for goes out rarely, and only once the firmware has taken everything sent before.
//!   Any late reply brings the link back.
//! - The last [`HISTORY`] answered messages are kept, to be logged when the firmware stops answering.

pub const WORDS: usize = 64;
/// Buffers; number 0 is only used for the probe.
pub const SLOTS: usize = 8;
const PROBE: usize = 0;

pub const FULL: u32 = 1 << 31;
pub const EMPTY: u32 = 1 << 30;

/// Messages in MAIL1 that the firmware has not taken (the low byte is the count).
fn untaken(st1: u32) -> bool { st1 & (FULL | 0xff) != 0 }

pub const SEC: u64 = 1_000_000_000;
pub const PROBE_MIN_NS: u64 = SEC;
pub const PROBE_MAX_NS: u64 = 60 * SEC;
/// A buffer whose reply never came is used again after this long, if no other is free and the firmware answers.
pub const RECLAIM_NS: u64 = 60 * SEC;

/// GET_FIRMWARE_REV: changes nothing, however often it is answered.
pub const PROBE_MSG: [u32; 7] = [28, 0, 1, 4, 0, 0, 0];

pub trait Port {
    fn now_ns(&mut self) -> u64;
    /// MAIL0 (firmware to ARM) and MAIL1 (ARM to firmware) status.
    fn st0(&mut self) -> u32;
    fn st1(&mut self) -> u32;
    fn read(&mut self) -> u32;
    fn write(&mut self, v: u32);
    fn doorbell(&self, slot: usize) -> u32;
    /// Store a message where the firmware reads it.
    fn put(&mut self, slot: usize, words: &[u32]);
    /// The firmware has overwritten the request code.
    fn answered(&mut self, slot: usize) -> bool;
    fn get(&mut self, slot: usize, out: &mut [u32; WORDS]);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Free,
    /// Sent, the caller waits.
    Wait,
    /// Answered, not yet collected.
    Done,
    /// Timed out, the caller does not know yet.
    Expired,
    /// Nobody waits any more, the firmware may still write to it.
    Lost(u64),
}

#[derive(Clone, Copy)]
struct Flight { slot: usize, tag: u32, at: u64, limit: u64 }

struct Dead { since: u64, refused: u32, next_probe: u64, backoff: u64 }

/// How many answered messages are kept.
pub const HISTORY: usize = 8;

/// One answered message: its first tag, when it was sent and how long the reply took.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answered { pub tag: u32, pub at: u64, pub took: u64 }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    Died { tag: u32, st0: u32, st1: u32, ms: u64 },
    Back { ms: u64, refused: u32 },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Start {
    Sent(usize),
    /// Another message is on its way: pump and try again.
    Wait,
    /// The firmware is dead, or every buffer is still in its hands.
    Refused,
}

pub struct Link {
    slots: [Slot; SLOTS],
    flight: Option<Flight>,
    busy_since: Option<u64>,
    dead: Option<Dead>,
    history: [Answered; HISTORY],
    /// Messages answered since boot; the next one goes into `history[answered % HISTORY]`.
    answered: usize,
}

impl Link {
    pub const fn new() -> Self {
        Link { slots: [Slot::Free; SLOTS], flight: None, busy_since: None, dead: None,
               history: [Answered { tag: 0, at: 0, took: 0 }; HISTORY], answered: 0 }
    }

    pub fn is_dead(&self) -> bool { self.dead.is_some() }

    /// The number of messages answered since boot and the last of them, oldest first (`None` fills the end).
    /// Probes are not counted.
    pub fn history(&self) -> (usize, [Option<Answered>; HISTORY]) {
        let n = self.answered.min(HISTORY);
        let mut out = [None; HISTORY];
        for (k, o) in out.iter_mut().take(n).enumerate() {
            *o = Some(self.history[(self.answered - n + k) % HISTORY]);
        }
        (self.answered, out)
    }

    fn die(&mut self, p: &mut impl Port, tag: u32, now: u64, since: u64) -> Event {
        self.dead = Some(Dead { since, refused: 0, next_probe: now + PROBE_MIN_NS, backoff: PROBE_MIN_NS });
        self.busy_since = None;
        Event::Died { tag, st0: p.st0(), st1: p.st1(), ms: (now - since) / 1_000_000 }
    }

    /// Take in replies, then look whether the message on its way is overdue. Never waits.
    pub fn pump(&mut self, p: &mut impl Port) -> Option<Event> {
        let mut alive = false;
        // Bounded: a window that reads all zeroes says "not empty" for ever.
        for _ in 0..64 {
            if p.st0() & EMPTY != 0 { break; }
            let v = p.read();
            // Anything else is another channel, or a reply to the kernel before a kexec.
            let Some(i) = (0..SLOTS).find(|&i| p.doorbell(i) == v) else { continue };
            let next = match self.slots[i] {
                Slot::Wait | Slot::Expired => Slot::Done,
                Slot::Lost(_) => Slot::Free,
                Slot::Free | Slot::Done => continue,
            };
            // The kernel before a kexec may have used the same address: with the request code
            // untouched this is its reply, and ours is still to come.
            if !p.answered(i) { continue; }
            self.slots[i] = next;
            if let Some(f) = self.flight.filter(|f| f.slot == i) {
                self.history[self.answered % HISTORY] = Answered { tag: f.tag, at: f.at, took: p.now_ns().saturating_sub(f.at) };
                self.answered = self.answered.wrapping_add(1);
                self.flight = None;
            }
            alive = true;
        }
        let now = p.now_ns();
        if alive {
            self.busy_since = None;
            if let Some(d) = self.dead.take() {
                return Some(Event::Back { ms: now.saturating_sub(d.since) / 1_000_000, refused: d.refused });
            }
        }
        let f = self.flight?;
        if now.saturating_sub(f.at) < f.limit { return None; }
        self.flight = None;
        if self.slots[f.slot] == Slot::Wait { self.slots[f.slot] = Slot::Expired; }
        Some(self.die(p, f.tag, now, f.at))
    }

    /// Send `words` if it is their turn. Call [`Link::pump`] first. `limit`: how long the firmware may take.
    pub fn start(&mut self, p: &mut impl Port, words: &[u32], limit: u64) -> (Start, Option<Event>) {
        let now = p.now_ns();
        let st1 = p.st1();
        if let Some(d) = &mut self.dead {
            d.refused = d.refused.saturating_add(1);
            if now >= d.next_probe && !untaken(st1) {
                d.next_probe = now + d.backoff;
                d.backoff = (d.backoff * 2).min(PROBE_MAX_NS);
                self.slots[PROBE] = Slot::Lost(now);
                p.put(PROBE, &PROBE_MSG);
                p.write(p.doorbell(PROBE));
            }
            return (Start::Refused, None);
        }
        if self.flight.is_some() { return (Start::Wait, None); }
        let tag = words.get(2).copied().unwrap_or(0);
        // Not ours, since only one is on its way: left by the kernel before a kexec, perhaps with the same
        // buffer address, so the firmware must be done with them first.
        if untaken(st1) {
            let since = *self.busy_since.get_or_insert(now);
            if now.saturating_sub(since) < limit { return (Start::Wait, None); }
            return (Start::Refused, Some(self.die(p, tag, now, since)));
        }
        self.busy_since = None;
        let free = (PROBE + 1..SLOTS).find(|&i| self.slots[i] == Slot::Free).or_else(|| {
            (PROBE + 1..SLOTS).find(|&i| matches!(self.slots[i], Slot::Lost(t) if now.saturating_sub(t) >= RECLAIM_NS))
        });
        let Some(i) = free else { return (Start::Refused, None) };
        p.put(i, words);
        self.slots[i] = Slot::Wait;
        self.flight = Some(Flight { slot: i, tag, at: now, limit });
        p.write(p.doorbell(i));
        (Start::Sent(i), None)
    }

    /// The reply to the message sent in slot `i`: `None` = not yet, `Some(false)` = timed out. After `Some`
    /// the slot is no longer the caller's. `give_up`: the caller cannot wait any longer.
    pub fn collect(&mut self, p: &mut impl Port, i: usize, out: &mut [u32; WORDS], give_up: bool) -> Option<bool> {
        match self.slots[i] {
            Slot::Done => {
                p.get(i, out);
                self.slots[i] = Slot::Free;
                Some(true)
            }
            Slot::Wait if !give_up => None,
            _ => {
                self.slots[i] = Slot::Lost(p.now_ns());
                Some(false)
            }
        }
    }
}

/// `mbox.dead=<start s>[,<length s>][,take]`: the firmware seems to stop `start` seconds after boot, for
/// `length` seconds or for good. Doorbells stay in the queue, as seen on the board, and reach the firmware
/// afterwards; with `take` they vanish, so that only a probe can find out that it is back.
pub struct Sim { from: u64, until: u64, take: bool, held: [u32; 8], n: usize }

impl Sim {
    pub const fn off() -> Self { Sim { from: u64::MAX, until: u64::MAX, take: false, held: [0; 8], n: 0 } }

    pub fn parse(v: &str, now: u64) -> Option<Self> {
        let mut s = Sim::off();
        let mut it = v.split(',');
        let secs = |t: &str| t.parse::<u32>().ok().map(|n| n as u64 * SEC);
        s.from = now + secs(it.next()?)?;
        for t in it {
            if t == "take" { s.take = true } else { s.until = s.from + secs(t)? }
        }
        Some(s)
    }
}

/// A port with the simulated failure in front of it.
pub struct SimPort<'a, P: Port> { pub p: &'a mut P, pub s: &'a mut Sim }

impl<P: Port> SimPort<'_, P> {
    fn silent(&mut self) -> bool {
        if self.s.from == u64::MAX { return false; }
        let now = self.p.now_ns();
        if now >= self.s.from && now < self.s.until { return true; }
        let mut k = 0;
        while k < self.s.n && self.p.st1() & FULL == 0 {
            self.p.write(self.s.held[k]);
            k += 1;
        }
        self.s.held.copy_within(k.., 0);
        self.s.n -= k;
        false
    }
}

impl<P: Port> Port for SimPort<'_, P> {
    fn now_ns(&mut self) -> u64 { self.p.now_ns() }
    fn st0(&mut self) -> u32 { if self.silent() { EMPTY } else { self.p.st0() } }
    fn st1(&mut self) -> u32 {
        if !self.silent() { return self.p.st1(); }
        match self.s.n { 0 => EMPTY, 8 => FULL | 8, n => n as u32 }
    }
    fn read(&mut self) -> u32 { self.p.read() }
    fn write(&mut self, v: u32) {
        if !self.silent() { return self.p.write(v); }
        if !self.s.take && self.s.n < 8 {
            self.s.held[self.s.n] = v;
            self.s.n += 1;
        }
    }
    fn doorbell(&self, slot: usize) -> u32 { self.p.doorbell(slot) }
    fn put(&mut self, slot: usize, words: &[u32]) { self.p.put(slot, words) }
    fn answered(&mut self, slot: usize) -> bool { self.p.answered(slot) }
    fn get(&mut self, slot: usize, out: &mut [u32; WORDS]) { self.p.get(slot, out) }
}
