//! The CPU times of `/proc/stat` (sched/src/cpusplit.rs, included verbatim) on a model of a CPU whose true times are known.
#![cfg(test)]

#[path = "../../src/cpusplit.rs"]
mod cpusplit;

use cpusplit::{nap_begin, nap_sum, ran, Shown};

const MS: u64 = 1_000_000;

/// How the kernel counts: now, or as it did before (stolen time stayed in naps and in system calls, and user time was what
/// is left of the busy time since boot after all system time since boot).
#[derive(Clone, Copy, PartialEq)]
enum Count { Now, Before }

struct Cpu {
    count: Count,
    now: u64,
    steal: u64,
    /// As the kernel counts them.
    idle: u64,
    user: u64,
    sys: u64,
    /// The dispatch that is on: its begin, the stolen time then, system call time so far, and whether a call is on since when.
    on: Option<(u64, u64, u64, Option<u64>)>,
    shown: Shown,
    before: (u64, u64),
    last: [u64; 4],
}

impl Cpu {
    fn new(count: Count) -> Cpu {
        Cpu { count, now: 0, steal: 0, idle: 0, user: 0, sys: 0, on: None, shown: Shown::NEW, before: (0, 0), last: [0; 4] }
    }
    fn pass(&mut self, ns: u64, stolen: u64) { self.now += ns + stolen; self.steal += stolen; }
    /// A nap; the host lets the CPU wait for `stolen` at its end.
    fn nap(&mut self, ns: u64, stolen: u64) {
        let (t0, v) = (self.now, nap_begin(self.idle, self.now, self.steal));
        self.pass(ns, stolen);
        self.idle = match self.count { Count::Now => nap_sum(v, self.now, self.steal), Count::Before => self.idle + self.now - t0 };
    }
    fn dispatch(&mut self) { self.on = Some((self.now, self.steal, 0, None)); }
    fn user(&mut self, ns: u64, stolen: u64) { self.pass(ns, stolen); }
    fn enter(&mut self) { self.on.as_mut().unwrap().3 = Some(self.now); }
    fn exit(&mut self) {
        let now = self.now;
        let on = self.on.as_mut().unwrap();
        on.2 += now - on.3.take().unwrap();
    }
    /// The counted sums with the dispatch that is on.
    fn live(&self) -> (u64, u64) {
        let Some((t0, steal0, sys, call)) = self.on else { return (self.user, self.sys) };
        let (wall, stolen, sys) = (self.now - t0, self.steal - steal0, sys + call.map_or(0, |t| self.now - t));
        let (u, s) = match self.count { Count::Now => ran(wall, stolen, sys), Count::Before => (0, sys.min(wall - stolen)) };
        (self.user + u, self.sys + s)
    }
    fn switch_out(&mut self) { (self.user, self.sys) = self.live(); self.on = None; }
    /// One look at `/proc/stat`.
    fn look(&mut self) -> [u64; 4] {
        let up = self.now / (10 * MS);
        let v = match self.count {
            Count::Now => { let (u, s) = self.live(); self.shown.look(up, self.idle, self.steal, u, s) }
            Count::Before => {
                let idle = (self.idle / (10 * MS)).min(up);
                let steal = (self.steal / (10 * MS)).min(up - idle);
                let (busy0, user0) = self.before;
                let busy = (up - idle - steal).max(busy0);
                let user = busy.saturating_sub(self.sys / (10 * MS)).max(user0).min(user0 + (busy - busy0));
                self.before = (busy, user);
                [user, busy - user, idle, steal]
            }
        };
        if self.count == Count::Now { for i in 0..4 { assert!(v[i] >= self.last[i], "went back: {:?} -> {v:?}", self.last); } }
        self.last = v;
        v
    }
    /// What a second of this added, in 10 ms turns: `[user, system, idle, steal]`.
    fn second(&mut self, mut turn: impl FnMut(&mut Cpu)) -> [u64; 4] {
        let a = self.look();
        for _ in 0..100 { self.dispatch(); turn(self); self.switch_out(); }
        let b = self.look();
        core::array::from_fn(|i| b[i] - a[i])
    }
}

fn near(got: [u64; 4], want: [u64; 4]) { for i in 0..4 { assert!(got[i].abs_diff(want[i]) <= 2, "{got:?}, not {want:?}"); } }

/// Five minutes of short work and naps on a busy host, then a second of system calls and a second of computing with some
/// stolen time in both: what `/bin/proctest`'s stat_split looks at.
fn busy_host(count: Count) -> [[u64; 4]; 2] {
    let mut c = Cpu::new(count);
    for _ in 0..30_000 {
        c.nap(7 * MS, MS);
        c.dispatch();
        c.enter();
        c.pass(MS, MS / 2);
        c.exit();
        c.user(MS / 2, 0);
        c.switch_out();
    }
    let s = c.second(|c| { c.enter(); c.pass(8 * MS, 2 * MS); c.exit(); });
    [s, c.second(|c| c.user(8 * MS, 2 * MS))]
}

#[test]
fn stolen_time_is_in_no_other_figure() {
    let [calls, computing] = busy_host(Count::Now);
    near(calls, [0, 80, 0, 20]);
    near(computing, [80, 0, 0, 20]);
}

/// The model does show the fault that the test on the farm found: "computing 1 s: user +0 system +79".
#[test]
fn the_model_finds_the_fault() {
    let [_, computing] = busy_host(Count::Before);
    assert_eq!(computing[0], 0);
    assert!(computing[1] >= 78, "{computing:?}");
}

/// A dispatch that stays in the kernel for 3 s, looked at in the middle, and a second of computing after it.
fn long_call(count: Count) -> [[u64; 4]; 2] {
    let mut c = Cpu::new(count);
    c.second(|c| c.user(10 * MS, 0));
    let a = c.look();
    c.dispatch();
    c.enter();
    for _ in 0..30 { c.pass(100 * MS, 0); c.look(); }
    c.exit();
    c.switch_out();
    let b = c.look();
    [core::array::from_fn(|i| b[i] - a[i]), c.second(|c| c.user(10 * MS, 0))]
}

#[test]
fn a_long_stretch_in_the_kernel_is_system_time_at_once_and_leaves_nothing_behind() {
    let [call, computing] = long_call(Count::Now);
    near(call, [0, 300, 0, 0]);
    near(computing, [100, 0, 0, 0]);
    let [call, computing] = long_call(Count::Before);
    assert!(call[0] > 290 && computing[0] == 0, "the fault before: {call:?} {computing:?}");
}

/// Looks far more often than once a jiffy lose nothing, and a mixed load keeps its ratio.
#[test]
fn many_looks_do_not_change_the_split() {
    let mut c = Cpu::new(Count::Now);
    for _ in 0..10_000 {
        c.dispatch();
        c.user(3 * MS / 4, 0);
        c.look();
        c.enter();
        c.pass(MS / 4, 0);
        c.look();
        c.exit();
        c.switch_out();
        c.look();
    }
    let v = c.look();
    assert!(v[0].abs_diff(750) <= 8 && v[0] + v[1] == 1000, "{v:?}");
}

/// A sum that was read too high once (another CPU's clock, a torn look) costs that much and no more, and nothing goes back.
#[test]
fn a_wrong_look_is_not_carried_on() {
    let mut s = Shown::NEW;
    s.look(100, 0, 0, 1000 * MS, 0);
    s.look(110, 0, 0, 1000 * MS, 500 * MS);
    assert_eq!(s.look(210, 0, 0, 2000 * MS, 100 * MS), [200, 10, 0, 0]);
    // Idle time falls when it turns out that the end of a nap was stolen.
    assert_eq!(s.look(310, 1000 * MS, 0, 2000 * MS, 100 * MS), [200, 10, 100, 0]);
    let v = s.look(320, 900 * MS, 200 * MS, 2000 * MS, 100 * MS);
    assert_eq!(v, [200, 10, 100, 20]);
    assert_eq!(s.look(300, 0, 0, 0, 0), v);
}

#[test]
fn a_dispatch_is_divided_without_its_stolen_time() {
    assert_eq!(ran(10, 0, 4), (6, 4));
    assert_eq!(ran(100, 50, 40), (30, 20));
    assert_eq!(ran(100, 50, 100), (0, 50));
    assert_eq!((ran(10, 20, 10), ran(0, 0, 0), ran(0, 5, 5), ran(10, 0, 11)), ((0, 0), (0, 0), (0, 0), (0, 10)));
    assert_eq!(ran(u64::MAX, 1, u64::MAX), (0, u64::MAX - 1));
}

#[test]
fn a_running_nap_can_be_read() {
    let v = nap_begin(500, 2000, 300);
    assert_eq!((nap_sum(v, 2000, 300), nap_sum(v, 2600, 300), nap_sum(v, 2600, 400)), (500, 1100, 1000));
    // Its first nap, by a clock that is a little behind.
    assert_eq!(nap_sum(nap_begin(0, 2000, 0), 1990, 0), 0);
}
