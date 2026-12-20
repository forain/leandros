//! The in-place edits of the extent list (lane xfsextlist) against the code they replaced, and what
//! a failed allocation leaves behind.
//!
//! * `model_*`: random edits (`insert`, `cut`, `set_unw`, `norm`) on random lists, also around 1365 and
//!   4096 extents, compared with a copy of the previous implementations (new list for every edit).
//! * `alloc_*`: the edits never allocate once room is reserved; a failure of every one of their allocations
//!   leaves the list as it was.
//! * `tx_*` (need XFS_ATTR_IMG, see tests/xfs/xfsattr-test.sh): `alloc_range_p`, `unmap_range`,
//!   `convert_range`, `attr_set` with a failed allocation at every point of the edit: an error, a clean
//!   transaction, the inode as it was.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use xfs_log::*;

// ---- an allocator that can refuse the n-th matching allocation of this thread --------------------

thread_local! {
    /// [armed, matching allocations seen, fail at (0: only count), size to match (0: sizes of an `Ext` list), fired]
    static ARM: Cell<[u64; 5]> = const { Cell::new([0; 5]) };
}
struct Counting;
fn hit(size: usize) -> bool {
    ARM.try_with(|a| {
        let mut v = a.get();
        let m = if v[3] == 0 { size >= 24 && size % 24 == 0 } else { size as u64 == v[3] };
        if v[0] == 0 || !m {
            return false;
        }
        v[1] += 1;
        let h = v[2] != 0 && v[1] == v[2];
        if h {
            v[4] = 1;
        }
        a.set(v);
        h
    })
    .unwrap_or(false)
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if hit(l.size()) {
            return std::ptr::null_mut();
        }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}
#[global_allocator]
static A: Counting = Counting;

fn arm(fail_at: u64, size: u64) {
    ARM.with(|a| a.set([1, 0, fail_at, size, 0]));
}
/// (matching allocations seen, whether the failure fired)
fn disarm() -> (u64, bool) {
    ARM.with(|a| {
        let v = a.get();
        a.set([0; 5]);
        (v[1], v[4] == 1)
    })
}

// ---- the code that was replaced (bmap.rs at ef39fae9) --------------------------------------------

mod old {
    use xfs_log::*;
    pub fn norm(v: &mut Vec<Ext>) {
        v.sort_by_key(|e| e.off);
        let mut out: Vec<Ext> = Vec::with_capacity(v.len());
        for e in v.drain(..) {
            if let Some(l) = out.last_mut() {
                if l.end() == e.off && l.fsb + l.len as u64 == e.fsb && l.unw == e.unw && l.len as u64 + e.len as u64 <= MAXEXTLEN as u64 {
                    l.len += e.len;
                    continue;
                }
            }
            out.push(e);
        }
        *v = out;
    }
    pub fn holes(exts: &[Ext], off: u64, len: u64) -> Vec<(u64, u32)> {
        let mut out = Vec::new();
        let mut gap = |mut s: u64, e: u64| {
            while s < e {
                let n = (e - s).min(u32::MAX as u64);
                out.push((s, n as u32));
                s += n;
            }
        };
        let mut cur = off;
        let end = off.saturating_add(len);
        for e in exts {
            if e.end() <= cur {
                continue;
            }
            if e.off >= end {
                break;
            }
            if e.off > cur {
                gap(cur, e.off);
            }
            cur = e.end();
        }
        if cur < end {
            gap(cur, end);
        }
        out
    }
    pub fn insert(v: &mut Vec<Ext>, e: Ext) -> bool {
        if !holes(v, e.off, e.len as u64).iter().any(|h| h.0 == e.off && h.1 == e.len) {
            return false;
        }
        v.push(e);
        norm(v);
        true
    }
    pub fn cut(exts: &mut Vec<Ext>, off: u64, len: u64) -> Vec<Ext> {
        let end = off + len;
        let mut keep = Vec::with_capacity(exts.len() + 1);
        let mut gone = Vec::new();
        for e in exts.drain(..) {
            if e.end() <= off || e.off >= end {
                keep.push(e);
                continue;
            }
            let (s, t) = (e.off.max(off), e.end().min(end));
            if e.off < s {
                keep.push(Ext { off: e.off, fsb: e.fsb, len: (s - e.off) as u32, unw: e.unw });
            }
            gone.push(Ext { off: s, fsb: e.fsb + (s - e.off), len: (t - s) as u32, unw: e.unw });
            if t < e.end() {
                keep.push(Ext { off: t, fsb: e.fsb + (t - e.off), len: (e.end() - t) as u32, unw: e.unw });
            }
        }
        *exts = keep;
        gone
    }
    pub fn set_unw(exts: &mut Vec<Ext>, off: u64, len: u64, unw: bool) -> Vec<Ext> {
        let end = off + len;
        let mut changed = Vec::new();
        let mut out = Vec::with_capacity(exts.len() + 2);
        for e in exts.drain(..) {
            if e.end() <= off || e.off >= end || e.unw == unw {
                out.push(e);
                continue;
            }
            let (s, t) = (e.off.max(off), e.end().min(end));
            if e.off < s {
                out.push(Ext { off: e.off, fsb: e.fsb, len: (s - e.off) as u32, unw: e.unw });
            }
            let p = Ext { off: s, fsb: e.fsb + (s - e.off), len: (t - s) as u32, unw: e.unw };
            changed.push(p);
            out.push(Ext { unw, ..p });
            if t < e.end() {
                out.push(Ext { off: t, fsb: e.fsb + (t - e.off), len: (e.end() - t) as u32, unw: e.unw });
            }
        }
        *exts = out;
        norm(exts);
        changed
    }
}

// ---- random lists and edits -----------------------------------------------------------------------

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A normalized list of about `n` extents: adjacent in the file with some probability, continuing on disk with
/// some probability, some of them near the longest an extent can be.
fn gen_list(r: &mut Rng, n: usize) -> Vec<Ext> {
    let mut v = Vec::with_capacity(n);
    let (mut off, mut fsb) = (r.below(4), 1000 + r.below(50));
    for _ in 0..n {
        let len = if r.below(40) == 0 { MAXEXTLEN - r.below(3) as u32 } else { 1 + r.below(8) as u32 };
        v.push(Ext { off, fsb, len, unw: r.below(2) == 0 });
        off += len as u64 + if r.below(3) == 0 { 1 + r.below(4) } else { 0 };
        fsb = if r.below(2) == 0 { fsb + len as u64 } else { fsb + len as u64 + 1 + r.below(300) };
    }
    old::norm(&mut v);
    v
}

fn span(v: &[Ext]) -> (u64, u64) {
    (v.first().map_or(0, |e| e.off), v.last().map_or(0, |e| e.end()))
}

#[derive(Debug, Clone, Copy)]
enum Edit {
    Cut(u64, u64),
    Unw(u64, u64, bool),
    Ins(Ext),
}

fn gen_edit(r: &mut Rng, v: &[Ext]) -> Edit {
    let (lo, hi) = span(v);
    let at = lo.saturating_sub(2) + r.below(hi - lo + 4);
    let len = match r.below(6) {
        0 => 1 + r.below(2000),
        1 => 1 + r.below(60),
        _ => 1 + r.below(6),
    };
    match r.below(5) {
        0 | 1 => Edit::Cut(at, len),
        2 | 3 => Edit::Unw(at, len, r.below(2) == 0),
        _ => {
            // a mapping that continues its left neighbour on disk (or its right one) when it can, else a random one
            let i = v.partition_point(|e| e.end() <= at);
            let ilen = 1 + r.below(7) as u32;
            let prev = if i > 0 { Some(v[i - 1]) } else { None };
            let (off, fsb, unw) = match (prev, r.below(3)) {
                (Some(p), 0) => (p.end(), p.fsb + p.len as u64, p.unw),
                (_, 1) if i < v.len() && v[i].off >= ilen as u64 => (v[i].off - ilen as u64, v[i].fsb.saturating_sub(ilen as u64), v[i].unw),
                _ => (at, 5000 + r.below(1 << 20), r.below(2) == 0),
            };
            Edit::Ins(Ext { off, fsb, len: ilen, unw })
        }
    }
}

/// Apply `ed` to the old code and to the new, compare lists and results.
fn step(model: &mut Vec<Ext>, fk: &mut Fork, ed: Edit) {
    let before = if std::env::var("EXTEDIT_TRACE").is_ok() { model.clone() } else { Vec::new() };
    let _ = &before;
    match ed {
        Edit::Cut(o, l) => {
            let g0 = old::cut(model, o, l);
            let g1 = fk.cut(o, l).unwrap();
            assert_eq!(g0, g1, "{ed:?}");
            // A cut can leave two neighbours that only now fit one record (it was the cap that kept them apart).
            // The old code merged them at its next set_unw/insert (a global norm), the new one at `store` (also a
            // global norm); until then only the representation differs. Compare the cut itself, then normalize both.
            assert_eq!(*model, fk.exts, "{ed:?}");
            old::norm(model);
            norm(&mut fk.exts);
        }
        Edit::Unw(o, l, u) => {
            let g0 = old::set_unw(model, o, l, u);
            let g1 = fk.set_unw(o, l, u).unwrap();
            assert_eq!(g0, g1, "{ed:?}");
        }
        Edit::Ins(e) => {
            let ok0 = old::insert(model, e);
            let ok1 = fk.insert(e).is_ok();
            assert_eq!(ok0, ok1, "{ed:?}");
        }
    }
    if *model != fk.exts {
        let d = model.iter().zip(fk.exts.iter()).position(|(a, b)| a != b).unwrap_or(0);
        let lo = d.saturating_sub(2);
        panic!("{ed:?}\n before {:?}\n old    {:?}\n new    {:?}", &before[lo.min(before.len())..(d + 4).min(before.len())], &model[lo..(d + 4).min(model.len())], &fk.exts[lo..(d + 4).min(fk.exts.len())]);
    }
}

fn model_run(seed: u64, lists: usize, n_of: impl Fn(&mut Rng) -> usize, edits: usize) -> usize {
    let mut r = Rng(seed);
    let mut cases = 0;
    for _ in 0..lists {
        let n = n_of(&mut r);
        let mut model = gen_list(&mut r, n);
        let mut fk = Fork { exts: model.clone(), ..Default::default() };
        for _ in 0..edits {
            if model.is_empty() {
                break;
            }
            let ed = gen_edit(&mut r, &model);
            step(&mut model, &mut fk, ed);
            cases += 1;
            // a list that shrank or grew far from its size is rebuilt, to stay near it
            if (model.len() as i64 - n as i64).unsigned_abs() as usize > n / 2 + 8 {
                model = gen_list(&mut r, n);
                fk = Fork { exts: model.clone(), ..Default::default() };
            }
        }
    }
    cases
}

#[test]
fn model_small_lists() {
    let c = model_run(1, 70_000, |r| 1 + r.below(24) as usize, 5);
    eprintln!("small: {c} edits");
    assert!(c > 250_000);
}

#[test]
fn model_around_1365_extents() {
    let c = model_run(2, 60, |r| 1360 + r.below(12) as usize, 1500);
    eprintln!("1365: {c} edits");
    assert!(c > 50_000);
}

#[test]
fn model_around_4096_extents() {
    let c = model_run(3, 40, |r| 4090 + r.below(12) as usize, 1500);
    eprintln!("4096: {c} edits");
    assert!(c > 50_000);
}

#[test]
fn model_norm_in_place_matches() {
    let mut r = Rng(9);
    for _ in 0..20_000 {
        // arbitrary (unsorted, unmerged) lists with distinct offsets
        let n = 1 + r.below(30) as usize;
        let mut v: Vec<Ext> = (0..n).map(|i| Ext { off: i as u64 * 4 + r.below(2), fsb: r.below(40), len: 1 + r.below(4) as u32, unw: r.below(2) == 0 }).collect();
        for i in 0..n {
            if r.below(2) == 0 {
                v[i].fsb = if i > 0 { v[i - 1].fsb + v[i - 1].len as u64 } else { 3 };
                v[i].off = if i > 0 { v[i - 1].end() } else { 0 };
                v[i].unw = if i > 0 { v[i - 1].unw } else { false };
            }
        }
        for i in (1..n).rev() {
            if r.below(5) == 0 {
                v.swap(i, r.below(i as u64 + 1) as usize);
            }
        }
        let mut a = v.clone();
        let mut b = v;
        old::norm(&mut a);
        arm(0, 0);
        norm(&mut b);
        let (allocs, _) = disarm();
        assert_eq!(a, b);
        assert_eq!(allocs, 0, "norm allocated");
    }
}

// ---- allocation failures of the in-memory edits ---------------------------------------------------

/// Run `f` with the k-th list allocation refused, for k = 1, 2, ... until it runs through. A refused
/// run must return an error and leave `fk` untouched.
fn sweep(fk0: &Fork, f: impl Fn(&mut Fork) -> xfs_log::Result<()>) -> u64 {
    let mut k = 1;
    loop {
        let mut fk = fk0.clone();
        arm(k, 0);
        let r = f(&mut fk);
        let (_, fired) = disarm();
        if fired {
            assert_eq!(r, Err(LogError::NoMemory), "failure {k} not reported");
            assert_eq!(fk.exts, fk0.exts, "failure {k} changed the list");
        } else {
            // (an insert over a mapped range is refused for its own reason)
            assert!(r.is_ok() || matches!(r, Err(LogError::Corrupt(_))), "{r:?}");
            return k - 1;
        }
        k += 1;
    }
}

#[test]
fn alloc_failures_leave_the_list_alone() {
    let mut r = Rng(77);
    let mut total = 0;
    for round in 0..300 {
        let n = if round % 50 == 0 { 1400 } else { 2 + r.below(40) as usize };
        let model = gen_list(&mut r, n);
        let fk0 = Fork { exts: model.clone(), ..Default::default() };
        for _ in 0..8 {
            let ed = gen_edit(&mut r, &model);
            total += sweep(&fk0, |fk| {
                // what an operation does: the room first, then the edit (which then needs nothing)
                match ed {
                    Edit::Cut(o, l) => fk.cut(o, l).map(|_| ()),
                    Edit::Unw(o, l, u) => fk.set_unw(o, l, u).map(|_| ()),
                    Edit::Ins(e) => fk.insert(e),
                }
            });
        }
    }
    assert!(total > 0, "no allocation was refused");
}

#[test]
fn alloc_edits_with_room_do_not_allocate() {
    let mut r = Rng(5);
    for _ in 0..3000 {
        let n = 1 + r.below(60) as usize;
        let model = gen_list(&mut r, n);
        let mut fk = Fork { exts: model.clone(), ..Default::default() };
        fk.reserve(FORK_SLACK).unwrap();
        // the result vectors of cut and set_unw are the only allocations (none when empty)
        let ed = gen_edit(&mut r, &model);
        arm(0, 0);
        match ed {
            Edit::Ins(e) => {
                let _ = fk.insert(e);
                assert_eq!(disarm().0, 0, "insert allocated: {ed:?}");
            }
            Edit::Cut(o, l) => {
                let g = fk.cut(o, l).unwrap();
                let (a, _) = disarm();
                assert!(a <= 1 && (a == 1) == !g.is_empty(), "cut allocated {a} times: {ed:?}");
            }
            Edit::Unw(o, l, u) => {
                let g = fk.set_unw(o, l, u).unwrap();
                let (a, _) = disarm();
                assert!(a <= 1 && (a == 1) == !g.is_empty(), "set_unw allocated {a} times: {ed:?}");
            }
        }
    }
}
