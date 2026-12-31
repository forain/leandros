//! `rpi_mailbox_logic.rs` against a simulated firmware: it takes doorbells in order, answers in the message's
//! buffer after a delay, and can stop taking, stop answering, or lose a message.
use super::mbox_logic::*;
use std::collections::VecDeque;

const MS: u64 = 1_000_000;
const BASE: u32 = 0xC100_0000;
const OK: u32 = 0x8000_0000;

struct Fw {
    now: u64,
    mail0: VecDeque<u32>,
    mail1: VecDeque<u32>,
    mem: [[u32; WORDS]; SLOTS],
    /// Taken, answered at the given time.
    work: Option<(u32, u64)>,
    delay: u64,
    /// Does not take messages.
    stopped: bool,
    /// Takes messages and never answers.
    mute: bool,
    writes: usize,
    /// Slots whose doorbell the firmware still has.
    owned: [u32; SLOTS],
}

impl Fw {
    fn new() -> Self {
        Fw { now: 5 * SEC, mail0: VecDeque::new(), mail1: VecDeque::new(), mem: [[0; WORDS]; SLOTS], work: None, delay: MS / 10,
             stopped: false, mute: false, writes: 0, owned: [0; SLOTS] }
    }
    fn slot(v: u32) -> usize { ((v & !0xf) - BASE) as usize / (WORDS * 4) }
    /// At least `ns` long, in steps in which it either takes a message or answers one.
    fn run(&mut self, ns: u64) {
        let end = self.now + ns;
        while self.now < end { self.step((end - self.now).min(MS / 10)); }
    }
    fn step(&mut self, ns: u64) {
        self.now += ns;
        loop {
            if let Some((v, at)) = self.work {
                if self.now < at || self.stopped { return; }
                let i = Self::slot(v);
                self.mem[i][1] = OK;
                self.mem[i][4] = OK | 4;
                self.mem[i][5] = !self.mem[i][2]; // the reply names its request
                self.owned[i] -= 1;
                self.mail0.push_back(v);
                self.work = None;
            }
            if self.stopped { return; }
            let Some(v) = self.mail1.pop_front() else { return };
            if self.mute { self.owned[Self::slot(v)] -= 1 } else { self.work = Some((v, self.now + self.delay)) }
        }
    }
}

impl Port for Fw {
    fn now_ns(&mut self) -> u64 { self.now }
    fn st0(&mut self) -> u32 { if self.mail0.is_empty() { EMPTY } else { self.mail0.len() as u32 } }
    fn st1(&mut self) -> u32 { match self.mail1.len() { 0 => EMPTY, 8 => FULL | 8, n => n as u32 } }
    fn read(&mut self) -> u32 { self.mail0.pop_front().expect("read of an empty mailbox") }
    fn write(&mut self, v: u32) {
        assert!(self.mail1.len() < 8, "doorbell written to a full queue");
        self.writes += 1;
        self.owned[Self::slot(v)] += 1;
        self.mail1.push_back(v);
    }
    fn doorbell(&self, slot: usize) -> u32 { (BASE + (slot * WORDS * 4) as u32) | 8 }
    fn put(&mut self, slot: usize, words: &[u32]) {
        assert!(slot == 0 || self.owned[slot] == 0, "buffer {slot} reused while the firmware may write to it");
        self.mem[slot][..words.len()].copy_from_slice(words);
    }
    fn answered(&mut self, slot: usize) -> bool { self.mem[slot][1] != 0 }
    fn get(&mut self, slot: usize, out: &mut [u32; WORDS]) { *out = self.mem[slot] }
}

fn msg(tag: u32) -> [u32; 7] { [28, 0, tag, 4, 0, 0, 0] }

/// One caller, as `rpi_mailbox::call`. Returns the outcome, the time it took and what was logged.
fn call(l: &mut Link, fw: &mut Fw, sim: &mut Sim, tag: u32) -> (Result<u32, ()>, u64, Vec<Event>) {
    let (t0, mut slot, mut out, mut log) = (fw.now, None, [0; WORDS], vec![]);
    loop {
        let mut p = SimPort { p: &mut *fw, s: &mut *sim };
        log.extend(l.pump(&mut p));
        match slot {
            None => {
                let (r, e) = l.start(&mut p, &msg(tag), SEC);
                log.extend(e);
                match r {
                    Start::Sent(i) => slot = Some(i),
                    Start::Wait if fw.now - t0 < 2 * SEC => {}
                    _ => return (Err(()), fw.now - t0, log),
                }
            }
            Some(i) => match l.collect(&mut p, i, &mut out, false) {
                Some(true) => return (Ok(out[5]), fw.now - t0, log),
                Some(false) => return (Err(()), fw.now - t0, log),
                None => {}
            },
        }
        fw.run(MS / 10);
    }
}

fn setup() -> (Link, Fw, Sim) { (Link::new(), Fw::new(), Sim::off()) }

#[test]
fn replies_belong_to_their_requests() {
    let (mut l, mut fw, mut s) = setup();
    for tag in 1..1000 {
        let (r, t, log) = call(&mut l, &mut fw, &mut s, tag);
        assert_eq!(r, Ok(!tag));
        assert!(t < MS && log.is_empty());
    }
}

/// The failure of the board: messages are no longer taken. One wait, one line, and nothing piles up.
#[test]
fn a_stopped_firmware_costs_one_wait_and_one_line() {
    let (mut l, mut fw, mut s) = setup();
    fw.stopped = true;
    let (r, t, log) = call(&mut l, &mut fw, &mut s, 0x30046);
    assert!(r.is_err() && t >= SEC && t < SEC + 10 * MS);
    assert_eq!(log, [Event::Died { tag: 0x30046, st0: EMPTY, st1: 1, ms: 1000 }]);
    let writes = fw.writes;
    for tag in 0..3000 {
        let (r, t, log) = call(&mut l, &mut fw, &mut s, tag);
        assert!(r.is_err() && t == 0 && log.is_empty() && l.is_dead());
        fw.run(100 * MS);
    }
    assert_eq!(fw.writes, writes, "sent into a queue that is not emptied");
    // Back: the late reply to the first message is not the reply to this one.
    fw.stopped = false;
    fw.run(MS);
    let (r, _, log) = call(&mut l, &mut fw, &mut s, 77);
    assert_eq!(r, Ok(!77));
    assert!(matches!(log[..], [Event::Back { refused: 3000, .. }]));
    assert!(!l.is_dead());
}

/// Messages are taken but not answered: only a probe can find out, and probes get rare.
#[test]
fn probes_are_rare_and_find_a_firmware_that_is_back() {
    let (mut l, mut fw, mut s) = setup();
    fw.mute = true;
    assert!(call(&mut l, &mut fw, &mut s, 1).0.is_err());
    let writes = fw.writes;
    for _ in 0..36_000 {
        assert_eq!(call(&mut l, &mut fw, &mut s, 2).1, 0);
        fw.run(100 * MS);
    }
    let probes = fw.writes - writes;
    assert!((55..=66).contains(&probes), "{probes} probes in an hour");
    fw.mute = false;
    let mut waited = 0;
    while call(&mut l, &mut fw, &mut s, 3).0.is_err() {
        fw.run(100 * MS);
        waited += 100 * MS;
        assert!(waited <= PROBE_MAX_NS + SEC);
    }
    assert_eq!(call(&mut l, &mut fw, &mut s, 4).0, Ok(!4));
}

/// What is logged when the firmware stops: the last answered messages, oldest first, without the unanswered
/// one and without probes.
#[test]
fn the_last_answered_messages_are_kept() {
    let (mut l, mut fw, mut s) = setup();
    assert_eq!(l.history(), (0, [None; HISTORY]));
    for tag in 1..=3 { assert!(call(&mut l, &mut fw, &mut s, tag).0.is_ok()); }
    let (n, h) = l.history();
    assert_eq!(n, 3);
    assert_eq!(h.iter().flatten().map(|a| a.tag).collect::<Vec<_>>(), [1, 2, 3]);
    for tag in 4..=20 { assert!(call(&mut l, &mut fw, &mut s, tag).0.is_ok()); }
    fw.delay = 3 * MS;
    assert!(call(&mut l, &mut fw, &mut s, 21).0.is_ok());
    fw.stopped = true;
    assert!(call(&mut l, &mut fw, &mut s, 0x30046).0.is_err());
    for _ in 0..100 { let _ = call(&mut l, &mut fw, &mut s, 22); fw.run(100 * MS); }
    let (n, h) = l.history();
    assert_eq!(n, 21);
    let h: Vec<Answered> = h.iter().flatten().copied().collect();
    assert_eq!(h.iter().map(|a| a.tag).collect::<Vec<_>>(), (14..=21).collect::<Vec<_>>());
    assert!(h[7].took >= 3 * MS && h[7].took < 4 * MS && h[6].took < MS);
    assert!(h.windows(2).all(|w| w[0].at < w[1].at));
}

/// The reply comes after the caller has left, while another request uses the mailbox.
#[test]
fn a_late_reply_is_not_taken_for_another() {
    let (mut l, mut fw, _) = setup();
    fw.delay = 300 * MS;
    let (Start::Sent(a), None) = l.start(&mut fw, &msg(10), SEC) else { panic!() };
    // An interrupt cannot wait that long.
    assert_eq!(l.collect(&mut fw, a, &mut [0; WORDS], true), Some(false));
    assert_eq!(l.start(&mut fw, &msg(11), SEC).0, Start::Wait);
    for _ in 0..4 { fw.run(100 * MS); }
    assert_eq!(l.pump(&mut fw), None);
    let (Start::Sent(b), None) = l.start(&mut fw, &msg(11), SEC) else { panic!() };
    let mut out = [0; WORDS];
    assert_eq!(l.collect(&mut fw, b, &mut out, false), None);
    for _ in 0..4 { fw.run(100 * MS); }
    l.pump(&mut fw);
    assert_eq!(l.collect(&mut fw, b, &mut out, false), Some(true));
    assert_eq!(out[5], !11);
}

/// Whoever looks at the mailbox completes the message of the others: a waiter that spins on the CPU of a
/// sleeping sender gets its turn.
#[test]
fn any_caller_completes_the_message_on_its_way() {
    let (mut l, mut fw, mut s) = setup();
    let (Start::Sent(a), None) = l.start(&mut fw, &msg(20), SEC) else { panic!() };
    assert_eq!(call(&mut l, &mut fw, &mut s, 21).0, Ok(!21));
    let mut out = [0; WORDS];
    assert_eq!(l.collect(&mut fw, a, &mut out, false), Some(true));
    assert_eq!(out[5], !20);
}

/// Left over from the kernel before a kexec: replies to unknown addresses, one to an address in use whose
/// request is not answered yet, and messages the firmware has yet to take.
#[test]
fn leftovers_of_a_kexec() {
    let (mut l, mut fw, mut s) = setup();
    fw.mail0.extend([0, 0xC200_0008, fw.doorbell(1), fw.doorbell(0)]);
    assert_eq!(call(&mut l, &mut fw, &mut s, 30).0, Ok(!30));
    let (Start::Sent(a), None) = l.start(&mut fw, &msg(31), SEC) else { panic!() };
    fw.mail0.push_back(fw.doorbell(a));
    l.pump(&mut fw);
    assert_eq!(l.collect(&mut fw, a, &mut [0; WORDS], false), None);
    fw.run(MS);
    l.pump(&mut fw);
    assert_eq!(l.collect(&mut fw, a, &mut [0; WORDS], false), Some(true));

    for _ in 0..3 { fw.write(fw.doorbell(0)); }
    assert_eq!(l.start(&mut fw, &msg(32), SEC), (Start::Wait, None));
    assert_eq!(call(&mut l, &mut fw, &mut s, 32).0, Ok(!32));

    // Full for good.
    let (mut l, mut fw, mut s) = setup();
    fw.stopped = true;
    for _ in 0..8 { fw.write(fw.doorbell(0)); }
    let (r, t, log) = call(&mut l, &mut fw, &mut s, 33);
    assert!(r.is_err() && t < SEC + 10 * MS && matches!(log[..], [Event::Died { tag: 33, .. }]));
}

/// A window that reads all zeroes is "not empty" for ever.
#[test]
fn a_window_of_zeroes_does_not_hang() {
    struct Zero(u64);
    impl Port for Zero {
        fn now_ns(&mut self) -> u64 { self.0 += MS; self.0 }
        fn st0(&mut self) -> u32 { 0 }
        fn st1(&mut self) -> u32 { 0 }
        fn read(&mut self) -> u32 { 0 }
        fn write(&mut self, _: u32) {}
        fn doorbell(&self, slot: usize) -> u32 { (BASE + (slot * WORDS * 4) as u32) | 8 }
        fn put(&mut self, _: usize, _: &[u32]) {}
        fn answered(&mut self, _: usize) -> bool { false }
        fn get(&mut self, _: usize, _: &mut [u32; WORDS]) {}
    }
    let (mut l, mut z) = (Link::new(), Zero(0));
    assert!(matches!(l.start(&mut z, &msg(1), SEC).0, Start::Sent(_)));
    let n = (0..2000).take_while(|_| l.pump(&mut z).is_none()).count();
    assert!(n <= 1000 && l.is_dead());
}

#[test]
fn the_test_option() {
    for bad in ["", "x", "5,y", "-1", "5,,"] { assert!(Sim::parse(bad, 0).is_none(), "{bad}"); }
    for (opt, back) in [("2,30", true), ("2,30,take", true), ("2", false)] {
        let (mut l, mut fw, _) = setup();
        let mut s = Sim::parse(opt, fw.now).unwrap();
        let t0 = fw.now;
        let (mut died, mut backs, mut ok_after) = (0, 0, 0);
        while fw.now - t0 < 120 * SEC {
            let at = fw.now - t0;
            let (r, t, log) = call(&mut l, &mut fw, &mut s, 9);
            assert!(t <= SEC + 10 * MS);
            for e in log { match e { Event::Died { .. } => died += 1, Event::Back { .. } => backs += 1 } }
            if at < 2 * SEC - MS { assert!(r.is_ok()); }
            if at > 2 * SEC && at < 32 * SEC { assert!(r.is_err()); }
            if at > 95 * SEC && r.is_ok() { ok_after += 1; }
            fw.run(100 * MS);
        }
        assert_eq!((died, backs, ok_after > 0), (1, back as i32, back), "{opt}");
    }
}

/// Many callers with random patience against a firmware that stops, mutes and is slow at random. `Fw`
/// checks that no buffer is reused too early and the queue never overflows.
#[test]
fn random_callers_and_failures() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move |n: u64| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x % n };
    let (mut answered, mut failed, mut deaths) = (0u32, 0u32, 0u32);
    let (mut l, mut fw, _) = setup();
    let mut who: Vec<Option<(usize, u32, u64)>> = vec![None; 6];
    for step in 0..2_000_000u32 {
        if rnd(20_000) == 0 { fw.stopped = !fw.stopped; }
        if rnd(20_000) == 0 { fw.mute = !fw.mute; }
        if rnd(5_000) == 0 { fw.delay = [MS / 10, MS, 50 * MS, 1500 * MS][rnd(4) as usize]; }
        fw.run(rnd(2 * MS));
        if matches!(l.pump(&mut fw), Some(Event::Died { .. })) { deaths += 1; }
        let c = rnd(6) as usize;
        match who[c] {
            None => {
                let (r, e) = l.start(&mut fw, &msg(step), SEC);
                if e.is_some() { deaths += 1; }
                if let Start::Sent(i) = r { who[c] = Some((i, step, fw.now + 200 * MS + rnd(3) * SEC)); }
            }
            Some((i, tag, until)) => {
                let mut out = [0; WORDS];
                let give_up = fw.now > until;
                if let Some(ok) = l.collect(&mut fw, i, &mut out, give_up) {
                    who[c] = None;
                    if ok { assert_eq!((out[2], out[5]), (tag, !tag)); answered += 1 } else { failed += 1 }
                }
            }
        }
    }
    assert!(answered > 10_000 && failed > 5 && deaths > 5, "{answered} {failed} {deaths}");
    // And it still works.
    (fw.stopped, fw.mute, fw.delay) = (false, false, MS / 10);
    let mut s = Sim::off();
    for _ in 0..1300 { let _ = call(&mut l, &mut fw, &mut s, 5); fw.run(100 * MS); }
    assert_eq!(call(&mut l, &mut fw, &mut s, 6).0, Ok(!6));
}
