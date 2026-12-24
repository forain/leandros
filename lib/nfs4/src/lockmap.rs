//! What is locked in one file: the pure bookkeeping of `client::locks`.
//!
//! Ranges are `[start, end)`; an `end` of `u64::MAX` is the end of the file, however long it gets.
use alloc::vec::Vec;

/// Levels: 0 = no lock, 1 = shared, 2 = exclusive.
pub const SHARED: u8 = 1;
pub const EXCLUSIVE: u8 = 2;

/// What the server holds for us there: at least `min` and at most `max`. They differ after a request whose answer nobody got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seg { pub start: u64, pub end: u64, pub min: u8, pub max: u8 }

/// Room `change` needs for a list of `n`.
pub const fn room(n: usize) -> usize { 2 * n + 3 }

fn push(out: &mut Vec<Seg>, s: Seg) {
    if s.max == 0 || s.start >= s.end { return; }
    if let Some(l) = out.last_mut().filter(|l| l.end == s.start && (l.min, l.max) == (s.min, s.max)) { l.end = s.end; return; }
    out.push(s);
}

/// `held` (sorted, disjoint) with `f(min, max)` applied to `[start, end)`, into the empty `out`, which has [`room`].
pub fn change(held: &[Seg], out: &mut Vec<Seg>, start: u64, end: u64, f: impl Fn(u8, u8) -> (u8, u8)) {
    let new = |start, end, (min, max)| Seg { start, end, min, max };
    let mut at = start;
    for s in held {
        if s.end <= start { push(out, *s); continue; }
        if s.start >= end {
            push(out, new(at, end, f(0, 0)));
            at = end;
            push(out, *s);
            continue;
        }
        push(out, Seg { end: start, ..*s });
        let (a, b) = (s.start.max(start), s.end.min(end));
        push(out, new(at, a, f(0, 0)));
        push(out, new(a, b, f(s.min, s.max)));
        at = b;
        push(out, Seg { start: end, ..*s });
    }
    push(out, new(at, end, f(0, 0)));
}

/// Sort ranges and join those that touch.
pub fn join(v: &mut Vec<(u64, u64)>) {
    v.sort_unstable();
    let mut n = 0;
    for i in 0..v.len() {
        let r = v[i];
        if n > 0 && r.0 <= v[n - 1].1 { v[n - 1].1 = v[n - 1].1.max(r.1); } else { v[n] = r; n += 1; }
    }
    v.truncate(n);
}

/// What the programs of this machine have locked in a file.
#[derive(Clone, Debug, Default)]
pub struct Cover { ex: Vec<(u64, u64)>, any: Vec<(u64, u64)> }
impl Cover {
    /// From single locks (start, end, exclusive) in any order; `None` without memory.
    pub fn new(locks: &[(u64, u64, bool)]) -> Option<Cover> {
        let mut c = Cover::default();
        c.any.try_reserve_exact(locks.len()).ok()?;
        c.any.extend(locks.iter().map(|l| (l.0, l.1)));
        c.ex.try_reserve_exact(locks.iter().filter(|l| l.2).count()).ok()?;
        c.ex.extend(locks.iter().filter(|l| l.2).map(|l| (l.0, l.1)));
        join(&mut c.any);
        join(&mut c.ex);
        Some(c)
    }
    pub fn is_empty(&self) -> bool { self.any.is_empty() }
}

/// Is `x` in one of the ranges, and where does that change?
fn at(v: &[(u64, u64)], x: u64) -> (bool, u64) {
    let i = v.partition_point(|r| r.1 <= x);
    match v.get(i) { Some(r) if r.0 <= x => (true, r.1), Some(r) => (false, r.0), None => (false, u64::MAX) }
}

/// The first part of `[from, end)` for which the server must be asked, and the level to ask for.
/// `Some(level)`: a new lock of that level is wanted there besides those of `local`; the parts where less than needed is certain.
/// `None`: nothing new; the parts where the server may hold more than `local` needs (level 0: unlock).
pub fn step(held: &[Seg], local: &Cover, from: u64, end: u64, new: Option<u8>) -> Option<(u64, u64, u8)> {
    let mut x = from;
    let mut cur: Option<(u64, u64, u8)> = None;
    while x < end {
        let i = held.partition_point(|s| s.end <= x);
        let (min, max, n) = match held.get(i) { Some(s) if s.start <= x => (s.min, s.max, s.end), Some(s) => (0, 0, s.start), None => (0, 0, u64::MAX) };
        let ((ex, a), (any, b)) = (at(&local.ex, x), at(&local.any, x));
        let next = n.min(a).min(b).min(end);
        let level = new.unwrap_or(0).max(if ex { EXCLUSIVE } else if any { SHARED } else { 0 });
        let ask = if new.is_some() { min < level } else { max > level };
        match &mut cur {
            Some(c) if ask && c.2 == level => c.1 = next,
            Some(_) => return cur,
            None => if ask { cur = Some((x, next, level)); }
        }
        x = next;
    }
    cur
}

#[cfg(test)]
mod tests {
    use super::*;
    const END: u64 = u64::MAX;
    fn seg(start: u64, end: u64, min: u8, max: u8) -> Seg { Seg { start, end, min, max } }
    fn set(h: &[Seg], a: u64, b: u64, l: u8) -> Vec<Seg> {
        let mut v = Vec::with_capacity(room(h.len()));
        let cap = v.capacity();
        change(h, &mut v, a, b, |_, _| (l, l));
        assert_eq!(v.capacity(), cap);
        v
    }

    #[test]
    fn changes() {
        let h = set(&[], 10, 20, 1);
        assert_eq!(h, [seg(10, 20, 1, 1)]);
        let h = set(&h, 30, END, 2);
        let h2 = set(&h, 15, 35, 2);
        assert_eq!(h2, [seg(10, 15, 1, 1), seg(15, END, 2, 2)]);
        assert_eq!(set(&h, 12, 14, 0), [seg(10, 12, 1, 1), seg(14, 20, 1, 1), seg(30, END, 2, 2)]);
        assert_eq!(set(&h, 0, END, 0), []);
        assert_eq!(set(&h, 20, 30, 1), [seg(10, 30, 1, 1), seg(30, END, 2, 2)]);
        let mut v = Vec::with_capacity(room(2));
        // An unlock whose answer was lost.
        change(&h, &mut v, 0, 40, |_, max| (0, max));
        assert_eq!(v, [seg(10, 20, 0, 1), seg(30, 40, 0, 2), seg(40, END, 2, 2)]);
    }

    #[test]
    fn steps() {
        let none = Cover::default();
        assert_eq!(step(&[], &none, 0, 10, Some(1)), Some((0, 10, 1)));
        assert_eq!(step(&[seg(0, 100, 2, 2)], &none, 0, 10, Some(1)), None);
        // One request over a range of which parts are shared already.
        assert_eq!(step(&[seg(0, 10, 1, 1), seg(20, 30, 1, 1)], &none, 0, 40, Some(2)), Some((0, 40, 2)));
        // Another program's exclusive lock is not weakened.
        let c = Cover::new(&[(10, 20, true), (15, 30, false)]).unwrap();
        let h = [seg(10, 20, 2, 2), seg(20, 30, 1, 1)];
        assert_eq!(step(&h, &c, 0, 40, Some(1)), Some((0, 10, 1)));
        assert_eq!(step(&h, &c, 10, 40, Some(1)), Some((30, 40, 1)));
        assert_eq!(step(&h, &c, 0, END, None), None);
        // Give back what nobody needs any more.
        let h = [seg(0, 50, 2, 2)];
        assert_eq!(step(&h, &c, 0, END, None), Some((0, 10, 0)));
        assert_eq!(step(&h, &c, 10, END, None), Some((20, 30, 1)));
        assert_eq!(step(&h, &c, 30, END, None), Some((30, 50, 0)));
        // Not certain: locking asks again, unlocking too.
        let h = [seg(0, 5, 0, 1)];
        assert_eq!(step(&h, &none, 0, 5, Some(1)), Some((0, 5, 1)));
        assert_eq!(step(&h, &none, 0, 5, None), Some((0, 5, 0)));
    }

    /// Any sequence of locks and unlocks ends with exactly the union of the local locks, compared byte by byte.
    #[test]
    fn follows_the_local_locks() {
        let mut r = 12345u32;
        let mut rnd = |n: u32| { r = r.wrapping_mul(1_103_515_245).wrapping_add(12_345); (r >> 16) % n };
        let (mut held, mut locks): (Vec<Seg>, Vec<(u64, u64, bool)>) = (Vec::new(), Vec::new());
        for _ in 0..3000 {
            if rnd(2) == 0 && locks.len() < 12 {
                let (a, n, x) = (rnd(60) as u64, 1 + rnd(20) as u64, rnd(3) == 0);
                if locks.iter().any(|l| l.0 < a + n && a < l.1 && (x || l.2)) { continue; }
                let c = Cover::new(&locks).unwrap();
                let mut from = a;
                while let Some((s, e, l)) = step(&held, &c, from, a + n, Some(1 + x as u8)) { held = set(&held, s, e, l); from = e; }
                locks.push((a, a + n, x));
            } else if !locks.is_empty() {
                locks.swap_remove(rnd(locks.len() as u32) as usize);
                let c = Cover::new(&locks).unwrap();
                let mut from = 0;
                while let Some((s, e, l)) = step(&held, &c, from, END, None) { held = set(&held, s, e, l); from = e; }
            }
            for x in 0..90 {
                let want = locks.iter().filter(|l| l.0 <= x && x < l.1).map(|l| 1 + l.2 as u8).max().unwrap_or(0);
                let have = held.iter().find(|s| s.start <= x && x < s.end).map_or(0, |s| s.max);
                assert_eq!(have, want, "byte {x}: {held:?} {locks:?}");
            }
        }
    }
}
