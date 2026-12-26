//! Every interleaving of the adaptive spin of `IoMutex` (sched/src/iospin.rs, included verbatim) with the release of the
//! owner, a second spinner and a queued sleeper.
//!
//! The lock around it is a model of `KRawMutex`: its sections under the internal spinlock are single steps, but for the
//! release, which reads the count of spinners in one step and writes the owner in a later one (the owner is read without the
//! spinlock, so that shows). A thread is the list of answers its code has had so far: to find its next step the code runs
//! again from the start with those answers and is left at the first question that has none yet. So a state is a plain value,
//! and the search visits each one once.
#![cfg(test)]

#[path = "../../src/iospin.rs"]
mod iospin;

use std::cell::RefCell;
use std::collections::HashSet;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

/// What a spinner that gives up does about the lock.
#[derive(Clone, Copy, PartialEq, Debug)]
enum GiveUp {
    /// The kernel's `pass_on`.
    PassOn,
    /// Nothing, as before 2026-12-25: it goes on to queue, with preemption on.
    Nothing,
    /// `pass_on`, but only if a look at the owner without the spinlock finds the lock free.
    LookFirst,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    PreemptOff, PreemptOn, CountIn, CountOut, Owner, Running, Now, TryLock, PassOn,
    /// `lock_class`: take the free lock (1) or queue (0).
    LockOrQueue,
    /// Sleep until the lock is granted.
    Sleep,
    Enter, Leave,
    /// The release: take the spinlock and read the count; write the owner and drop the spinlock.
    ReleaseLook, ReleaseWrite(bool),
}

const BUDGET: u64 = 2;
const MAX_STEALS: u8 = 2;

#[derive(Clone, PartialEq, Eq, Hash, Default, Debug)]
struct State {
    owner: u32,
    queue: Vec<u32>,
    count: u8,
    steals: u8,
    /// The holder of the internal spinlock (0 = free), if it holds it for more than one step.
    spinlock: u32,
    inside: u8,
    preempt_off: Vec<bool>,
    answers: Vec<Vec<u64>>,
}

/// One thread's code, asking its questions.
struct Thread<'a> { me: u32, answers: &'a [u64], at: RefCell<usize>, give_up: GiveUp }

impl Thread<'_> {
    fn ask(&self, op: Op) -> u64 {
        let i = *self.at.borrow();
        *self.at.borrow_mut() += 1;
        match self.answers.get(i) { Some(a) => *a, None => resume_unwind(Box::new(op)) }
    }
    fn use_and_release(&self) {
        self.ask(Op::Enter);
        self.ask(Op::Leave);
        let spinners = self.ask(Op::ReleaseLook) != 0;
        self.ask(Op::ReleaseWrite(spinners));
    }
    fn run(&self) {
        match self.me {
            OWNER => {}
            SLEEPER => { self.ask(Op::Sleep); }
            _ => if !iospin::spin(self, BUDGET) && self.ask(Op::LockOrQueue) == 0 { self.ask(Op::Sleep); }
        }
        self.use_and_release();
    }
}

impl iospin::Spin for Thread<'_> {
    fn preempt_disable(&self) { self.ask(Op::PreemptOff); }
    fn preempt_enable(&self) { self.ask(Op::PreemptOn); }
    fn count_in(&self) { self.ask(Op::CountIn); }
    fn count_out(&self) { self.ask(Op::CountOut); }
    fn owner(&self) -> u32 { self.ask(Op::Owner) as u32 }
    fn running_elsewhere(&self, _: u32) -> bool { self.ask(Op::Running) != 0 }
    fn try_lock(&self) -> bool { self.ask(Op::TryLock) != 0 }
    fn pass_on(&self) {
        match self.give_up {
            GiveUp::PassOn => { self.ask(Op::PassOn); }
            GiveUp::Nothing => {}
            GiveUp::LookFirst => if self.ask(Op::Owner) == 0 { self.ask(Op::PassOn); }
        }
    }
    fn now(&self) -> u64 { self.ask(Op::Now) }
}

// Threads, by what `owner` holds for them.
const OWNER: u32 = 1;
const SLEEPER: u32 = 2;

impl State {
    fn new(threads: usize) -> State {
        State { owner: OWNER, queue: vec![SLEEPER], preempt_off: vec![false; threads], answers: vec![Vec::new(); threads], ..State::default() }
    }

    /// The next step of thread `t`; None = it has ended.
    fn next(&self, t: usize, give_up: GiveUp) -> Option<Op> {
        let th = Thread { me: t as u32 + 1, answers: &self.answers[t], at: RefCell::new(0), give_up };
        catch_unwind(AssertUnwindSafe(|| th.run())).err().map(|e| *e.downcast::<Op>().expect("a panic in the code under test"))
    }

    /// The states after thread `t` does `op`: none if it has to wait, two if the answer is open.
    fn step(&self, t: usize, op: Op) -> Vec<State> {
        let me = t as u32 + 1;
        let mut s = self.clone();
        let locks = matches!(op, Op::TryLock | Op::PassOn | Op::LockOrQueue | Op::ReleaseLook);
        if locks && s.spinlock != 0 { return Vec::new(); }
        let a = match op {
            Op::PreemptOff => { s.preempt_off[t] = true; 0 }
            Op::PreemptOn => { s.preempt_off[t] = false; 0 }
            Op::CountIn => { s.count += 1; 0 }
            Op::CountOut => { s.count -= 1; 0 }
            Op::Owner => s.owner as u64,
            Op::Running => {
                let mut off = self.clone();
                off.answers[t].push(0);
                s.answers[t].push(1);
                return vec![s, off];
            }
            // Its own clock: one tick for each look.
            Op::Now => s.answers[t].len() as u64 / 3,
            Op::TryLock => s.take(me),
            Op::PassOn => { if s.owner == 0 { s.grant(); } 0 }
            Op::LockOrQueue => { let got = s.take(me); if got == 0 { s.queue.push(me); } got }
            Op::Sleep => { if s.owner != me { return Vec::new(); } 0 }
            Op::Enter => { s.inside += 1; 0 }
            Op::Leave => { s.inside -= 1; 0 }
            Op::ReleaseLook => { s.spinlock = me; s.count as u64 }
            Op::ReleaseWrite(spinners) => {
                assert_eq!(s.owner, me, "released by another than its owner");
                s.owner = 0;
                s.spinlock = 0;
                if spinners && s.steals < MAX_STEALS && !s.queue.is_empty() { s.steals += 1; } else { s.steals = 0; s.grant(); }
                0
            }
        };
        s.answers[t].push(a);
        vec![s]
    }
    fn take(&mut self, me: u32) -> u64 {
        if self.owner != 0 { return 0; }
        self.owner = me;
        1
    }
    fn grant(&mut self) { if !self.queue.is_empty() { self.owner = self.queue.remove(0); } }

    /// A free lock, a sleeper that waits for it, and every thread that could end that can be switched out for as long as
    /// the scheduler likes.
    fn sleeper_left(&self) -> bool { self.owner == 0 && !self.queue.is_empty() && !self.preempt_off.contains(&true) }
}

/// Visit every state with that many spinners. The number of states, and those in which a sleeper is left on a free lock.
fn explore(spinners: usize, give_up: GiveUp) -> (usize, usize) {
    let first = State::new(2 + spinners);
    let mut seen = HashSet::from([first.clone()]);
    let mut todo = vec![first];
    let mut left = 0;
    while let Some(s) = todo.pop() {
        assert!(s.inside <= 1, "two owners: {s:?}");
        left += s.sleeper_left() as usize;
        let ops: Vec<_> = (0..s.answers.len()).filter_map(|t| s.next(t, give_up).map(|op| (t, op))).collect();
        let after: Vec<_> = ops.iter().flat_map(|&(t, op)| s.step(t, op)).collect();
        if after.is_empty() {
            assert!(ops.is_empty(), "nobody can go on, {ops:?}: {s:?}");
            assert!(s.owner == 0 && s.queue.is_empty() && s.count == 0 && !s.preempt_off.contains(&true), "at the end: {s:?}");
        }
        for n in after { if seen.insert(n.clone()) { todo.push(n); } }
    }
    println!("{spinners} spinner(s), {give_up:?}: {} states, a sleeper left on a free lock in {left}", seen.len());
    (seen.len(), left)
}

#[test]
fn no_sleeper_is_left_on_a_free_lock() {
    for spinners in [1, 2] {
        let (states, left) = explore(spinners, GiveUp::PassOn);
        assert!(states > 100 && left == 0, "{left} of {states}");
    }
}

/// The search does find the fault that `pass_on` is there for, and that a look without the spinlock is not enough.
#[test]
fn the_search_finds_the_fault() {
    assert!(explore(1, GiveUp::Nothing).1 > 0);
    assert!(explore(1, GiveUp::LookFirst).1 > 0);
}
