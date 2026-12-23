//! Review of lane xfsextlist: the extent list edits against a model that shares no code with them, and the
//! memory of `store`.
//!
//! * `point_model_*`: the history of edits is kept; what a file block holds is found by going through the
//!   history backwards for that block alone. Compared at every border of every edit, one block to each side.
//! * `store_*` (need XFS_ATTR_IMG): on a tree of 132000 extents no transaction asks for memory that grows with
//!   the file after its first change, and a refusal before it leaves the inode alone.
//! * `shattered_*`, `writeback_*` (need XFS_DATA_IMG, tests/xfs/xfsdata-test.sh): short results of the
//!   allocator, and a write error in a later batch of a writeback.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::ops_data::*;
use xfs_log::*;

mod common;
use common::sim::*;

// ---- an allocator that refuses the n-th request of at least MIN bytes of this thread -----------------

thread_local! {
    /// [armed, smallest size, requests seen, fail at (0: only count), fired]
    static ARM: Cell<[usize; 5]> = const { Cell::new([0; 5]) };
}
struct Refusing;
/// Lists of numbers and records only: the log's byte buffers (alignment 1) have fixed sizes and are its own matter.
fn hit(size: usize, align: usize) -> bool {
    ARM.try_with(|a| {
        let mut v = a.get();
        if v[0] == 0 || size < v[1] || align < 4 {
            return false;
        }
        v[2] += 1;
        let h = v[2] == v[3];
        if h {
            v[4] = 1;
        }
        a.set(v);
        if h && std::env::var_os("EXT_TRACE").is_some() {
            a.set([0; 5]);
            eprintln!("refused {size}: {}", std::backtrace::Backtrace::force_capture());
            a.set(v);
        }
        h
    })
    .unwrap_or(false)
}
unsafe impl GlobalAlloc for Refusing {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if hit(l.size(), l.align()) {
            return std::ptr::null_mut();
        }
        System.alloc(l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if hit(n, l.align()) {
            return std::ptr::null_mut();
        }
        System.realloc(p, l, n)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}
#[global_allocator]
static A: Refusing = Refusing;

fn arm(min: usize, fail_at: usize) {
    ARM.with(|a| a.set([1, min, 0, fail_at, 0]));
}
fn seen() -> usize {
    ARM.with(|a| a.get()[2])
}
/// (requests seen, whether one was refused)
fn disarm() -> (usize, bool) {
    ARM.with(|a| {
        let v = a.get();
        a.set([0; 5]);
        (v[2], v[4] == 1)
    })
}

// ---- the point model --------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum Ev {
    Map(Ext),
    Cut(u64, u64),
    Unw(u64, u64, bool),
}

/// What file block `b` holds after `h`: (disk block, unwritten).
fn at(h: &[Ev], b: u64) -> Option<(u64, bool)> {
    let mut st: Option<bool> = None;
    for e in h.iter().rev() {
        match *e {
            Ev::Map(x) if b >= x.off && b < x.off + x.len as u64 => return Some((x.fsb + (b - x.off), st.unwrap_or(x.unw))),
            Ev::Cut(o, n) if b >= o && b - o < n => return None,
            Ev::Unw(o, n, u) if st.is_none() && b >= o && b - o < n => st = Some(u),
            _ => {}
        }
    }
    None
}

fn look(v: &[Ext], b: u64) -> Option<(u64, bool)> {
    let mut f = v.iter().filter(|e| b >= e.off && b - e.off < e.len as u64);
    let r = f.next().map(|e| (e.fsb + (b - e.off), e.unw));
    assert!(f.next().is_none(), "block {b} is mapped twice");
    r
}

fn sorted(v: &[Ext]) {
    assert!(v.iter().all(|e| e.len > 0 && e.len <= MAXEXTLEN), "length {v:?}");
    assert!(v.windows(2).all(|w| w[0].off + w[0].len as u64 <= w[1].off), "order {v:?}");
}

/// No two neighbours could share a record, unless their lengths do not fit one.
fn merged(v: &[Ext]) {
    for w in v.windows(2) {
        let one = w[0].off + w[0].len as u64 == w[1].off && w[0].fsb + w[0].len as u64 == w[1].fsb && w[0].unw == w[1].unw;
        assert!(!one || w[0].len as u64 + w[1].len as u64 > MAXEXTLEN as u64, "left apart {w:?}");
    }
}

/// `unit`: 1 for small lists; large ones get extents at the length limit.
fn point_run(seed: u64, rounds: usize, edits: usize, big: bool) -> (usize, usize) {
    let mut r = Rng(seed | 1);
    let (mut n, mut limits) = (0, 0);
    for _ in 0..rounds {
        let mut h: Vec<Ev> = Vec::new();
        let mut fk = Fork::default();
        let mut marks: Vec<u64> = vec![0];
        // the disk follows the file at a fixed distance, so that neighbours continue each other; a second
        // distance gives borders that do not
        let span = if big { 5u64 << 21 } else { 48 };
        let max = MAXEXTLEN as u64;
        for _ in 0..edits {
            let pos = |r: &mut Rng, marks: &[u64]| match r.below(3) {
                0 => marks[r.below(marks.len() as u64) as usize],
                1 => (marks[r.below(marks.len() as u64) as usize] + r.below(3)).saturating_sub(1),
                _ => r.below(span),
            };
            let o = pos(&mut r, &marks);
            let len = match r.below(8) {
                0 if big => max,
                1 if big => max - r.below(3),
                2 if big => max / 2 + r.below(3),
                3 => r.below(span) + 1,
                4 => u64::MAX - r.below(4),
                _ => r.below(6),
            };
            let before = fk.exts.clone();
            match r.below(6) {
                0..=2 => {
                    // through the hole finder, as the allocator does it
                    let end = o.saturating_add(len).min(span * 2);
                    let Some((s, l)) = fk.next_hole(o, end) else {
                        for &m in marks.iter().filter(|&&m| m >= o && m < end) {
                            assert!(at(&h, m).is_some());
                        }
                        continue;
                    };
                    assert!(s >= o && l > 0 && s + l as u64 <= end && at(&h, s).is_none() && at(&h, s + l as u64 - 1).is_none());
                    assert!(s == o || at(&h, s - 1).is_some());
                    let e = Ext { off: s, fsb: s + if r.below(5) == 0 { 1 << 30 } else { 1 << 24 }, len: l.min(MAXEXTLEN), unw: r.below(2) == 0 };
                    fk.insert(e).unwrap();
                    h.push(Ev::Map(e));
                    marks.extend([s, s + e.len as u64]);
                    // the same range again, and one that only touches its last block
                    let keep = fk.exts.clone();
                    assert!(fk.insert(e).is_err() && fk.insert(Ext { off: s + e.len as u64 - 1, len: 3, ..e }).is_err() && fk.insert(Ext { len: 0, ..e }).is_err());
                    assert_eq!(keep, fk.exts);
                }
                3 => {
                    let g = fk.cut(o, len).unwrap();
                    sorted(&g);
                    let want: u64 = before.iter().map(|e| (e.off + e.len as u64).min(o.saturating_add(len)).saturating_sub(e.off.max(o))).sum();
                    assert_eq!(g.iter().map(|e| e.len as u64).sum::<u64>(), want);
                    for e in &g {
                        assert!(look(&before, e.off) == Some((e.fsb, e.unw)) && look(&before, e.off + e.len as u64 - 1) == Some((e.fsb + e.len as u64 - 1, e.unw)));
                    }
                    h.push(Ev::Cut(o, len));
                    marks.extend([o, o.saturating_add(len).min(span * 4)]);
                }
                _ => {
                    let u = r.below(2) == 0;
                    let g = fk.set_unw(o, len, u).unwrap();
                    sorted(&g);
                    let want: u64 = before.iter().filter(|e| e.unw != u).map(|e| (e.off + e.len as u64).min(o.saturating_add(len)).saturating_sub(e.off.max(o))).sum();
                    assert!(g.iter().all(|e| e.unw != u) && g.iter().map(|e| e.len as u64).sum::<u64>() == want);
                    h.push(Ev::Unw(o, len, u));
                    marks.extend([o, o.saturating_add(len).min(span * 4)]);
                }
            }
            n += 1;
            sorted(&fk.exts);
            limits += usize::from(fk.exts.iter().any(|e| e.len == MAXEXTLEN));
            let mut v = fk.exts.clone();
            norm(&mut v);
            merged(&v);
            for &m in &marks {
                for b in [m.saturating_sub(1), m, m + 1] {
                    let w = at(&h, b);
                    assert_eq!(look(&fk.exts, b), w, "block {b} after {h:?}\n {:?}", fk.exts);
                    assert_eq!(look(&v, b), w, "block {b} after norm");
                    assert_eq!(fk.lookup(b).map(|e| (e.fsb + (b - e.off), e.unw)), w);
                }
            }
            if fk.exts.len() > 60 || marks.len() > 120 {
                break;
            }
        }
    }
    (n, limits)
}

fn seed() -> u64 {
    let s = std::env::var("EXT_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(0x5eed_2025);
    eprintln!("EXT_SEED={s}");
    s
}

#[test]
fn point_model_small() {
    let (n, _) = point_run(seed(), 6000, 40, false);
    eprintln!("{n} edits");
    assert!(n > 100_000);
}

#[test]
fn point_model_at_the_length_limit() {
    let (n, full) = point_run(seed() ^ 0xabcdef, 6000, 40, true);
    eprintln!("{n} edits, {full} lists with an extent of the longest length");
    assert!(n > 100_000 && full > 1000);
}

// ---- the memory of a store --------------------------------------------------------------------------

fn open(var: &str) -> Option<XLog<SimDev>> {
    let Ok(p) = std::env::var(var) else {
        eprintln!("SKIP: {var} not set");
        return None;
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    Some(XLog::open(SimDev::new(f), sb).unwrap())
}

fn new_file(xl: &mut XLog<SimDev>, name: &str) -> u64 {
    let root = xl.sb.rootino;
    create(xl, root, name.as_bytes(), 0o100644, 0, 0, None, (1_700_000_000, 5)).unwrap()
}

type Op = dyn Fn(&mut Alloc<SimDev>, &mut Dfops, &mut Fork) -> Result<i64>;

/// Empty regular files of the image (its directories may have a form `create` refuses).
fn empty_file(xl: &XLog<SimDev>, n: usize) -> u64 {
    let root = xl.sb.rootino;
    (root + 1..root + 90)
        .filter(|&i| {
            let ok = xl.inode_view(i).map_or(false, |ip| ip[0] == b'I' && ip[1] == b'N' && ip[4] == 3 && ip[2] == 0x81 && ip[5] == 2);
            ok && load_ro(xl, i).map_or(false, |f| f.0.exts.is_empty())
        })
        .nth(n)
        .expect("no empty file in the image")
}

/// `op` and the store after it, every request of at least `min` bytes refused in turn. A refusal must
/// come before the first change. Returns the number of refusals.
fn store_sweep(xl: &mut XLog<SimDev>, ino: u64, min: usize, what: &str, op: &Op) -> usize {
    let before = (xl.inode_view(ino).unwrap().to_vec(), load_ro(xl, ino).unwrap().0.exts);
    let res = fork_res(xl, ino, 1 << 17, 80).unwrap();
    // no freed block waits for the log: an allocation in `op` then does not write a checkpoint (whose memory is
    // the log writer's matter)
    xl.log_force().unwrap();
    for k in 1.. {
        let mut tp = xl.trans_alloc(res).unwrap();
        let mut d = Dfops::new();
        arm(min, k);
        let r = (|| -> Result<(Fork, i64)> {
            let mut fk = load(xl, &mut tp, ino)?;
            let mut a = Alloc::new(xl, &mut tp);
            lock_fork_ags(&mut a, ino, &fk, &[(0, u64::MAX)])?;
            let delta = op(&mut a, &mut d, &mut fk)?;
            Ok((fk, delta))
        })();
        match r {
            Err(e) => {
                let (_, fired) = disarm();
                assert!(fired && e == LogError::NoMemory, "{what}: {e:?}");
                assert!(!tp.is_dirty(), "{what}: refusal {k} on a changed transaction");
                xl.trans_cancel(tp).unwrap();
                assert!(before == (xl.inode_view(ino).unwrap().to_vec(), load_ro(xl, ino).unwrap().0.exts), "{what}: refusal {k} changed the inode");
            }
            Ok((mut fk, delta)) => {
                let n0 = seen();
                // not refused any more: only counted
                arm(min, 0);
                let mut a = Alloc::new(xl, &mut tp);
                let s = store(&mut a, &mut d, ino, &mut fk, delta);
                let (inside, _) = disarm();
                s.unwrap();
                assert_eq!(inside, 0, "{what}: the store asked for memory {inside} times on a changed transaction");
                assert!(n0 < k, "{what}: a refusal was swallowed");
                // what was written is the list, and the counters agree with it
                a.finish(&mut d).unwrap();
                drop(a);
                xl.trans_commit(tp).unwrap();
                let mut now = load_ro(xl, ino).unwrap().0;
                // (a load lists the blocks depth first, a store level by level)
                now.bmbt.sort();
                fk.bmbt.sort();
                assert!(now.exts == fk.exts && now.shape == fk.shape && now.bmbt == fk.bmbt, "{what}: read back");
                return k - 1;
            }
        }
    }
    unreachable!()
}

/// Every other block of [0, 2n) of a preallocated range is written: 2n extents.
fn comb(xl: &mut XLog<SimDev>, io: &mut DataIo, ino: u64, n: u64) {
    let (m, e) = io.map_prefix(xl, ino, 0, 2 * n, false);
    assert!(m == 2 * n && e.is_none(), "{m} {e:?}");
    let v: Vec<(u64, u64)> = (0..n).map(|i| (2 * i, 1)).collect();
    io.convert_size(xl, ino, &v, 0, false).unwrap();
}

#[test]
fn store_of_a_large_tree_takes_no_memory_after_the_first_change() {
    let Some(mut xl) = open("XFS_ATTR_IMG") else { return };
    let mut io = DataIo::new(&xl);
    let ino = empty_file(&xl, 0);
    comb(&mut xl, &mut io, ino, 66_000);
    let fk = load_ro(&xl, ino).unwrap().0;
    let leaves = fk.shape[0].len();
    eprintln!("{} extents, {} leaves, {} levels", fk.exts.len(), leaves, fk.shape.len());
    assert!(fk.exts.len() >= 130_000);
    // every list as long as the leaves is above this, the short lists of the space and log code are below
    let min = leaves * 8;
    assert!(min > 16384, "the tree is too small for the test: {min}");
    let mut total = 0;
    total += store_sweep(&mut xl, ino, min, "convert", &move |a, _d, fk| convert_range(a, ino, fk, 8001, 1, false).map(|_| 0));
    total += store_sweep(&mut xl, ino, min, "32 converts", &move |a, _d, fk| {
        for i in 0..32 {
            convert_range(a, ino, fk, 401 + 600 * i, 1, false)?;
        }
        Ok(0)
    });
    total += store_sweep(&mut xl, ino, min, "unmap", &move |a, d, fk| unmap_range(a, d, ino, fk, 5000, 40));
    total += store_sweep(&mut xl, ino, min, "map", &move |a, d, fk| alloc_range_n(a, d, ino, fk, 5000, 40, true, 32).map(|r| r.0));
    total += store_sweep(&mut xl, ino, min, "map past the end", &move |a, d, fk| alloc_range_n(a, d, ino, fk, 140_000, 32, true, 32).map(|r| r.0));
    eprintln!("{total} refusals");
    assert!(total >= 10);
    // the blocks of the inode, and every record of the tree, are read again from the log's replay by the crash suites
    io.unmap_blocks(&mut xl, ino, 0, 1 << 40).unwrap();
    assert!(load_ro(&xl, ino).unwrap().0.exts.is_empty());
    xl.unmount().unwrap();
}

/// Across the borders where the form or the height changes: what is read back is what was stored.
#[test]
fn store_at_the_form_and_height_borders() {
    let Some(mut xl) = open("XFS_ATTR_IMG") else { return };
    let ino = empty_file(&xl, 1);
    const NOTHING: usize = usize::MAX;
    let mut heights = std::collections::BTreeSet::new();
    for i in 0..60u64 {
        store_sweep(&mut xl, ino, NOTHING, "grow", &move |a, d, fk| {
            let mut n = 0;
            for j in 0..32 {
                n += alloc_range_n(a, d, ino, fk, (i * 32 + j) * 3, 1, j % 2 == 0, 1)?.0;
            }
            Ok(n)
        });
        heights.insert(load_ro(&xl, ino).unwrap().0.shape.len());
    }
    for i in (0..60u64).rev() {
        store_sweep(&mut xl, ino, NOTHING, "shrink", &move |a, d, fk| unmap_range(a, d, ino, fk, i * 96, 96));
        heights.insert(load_ro(&xl, ino).unwrap().0.shape.len());
    }
    eprintln!("heights {heights:?}");
    assert!(heights.len() >= 3);
    xl.unmount().unwrap();
}

// ---- short results ----------------------------------------------------------------------------------

/// Free space of single blocks: one call of the allocator stops at its cap and says so, a call that takes up
/// from there gets the rest, and fallocate leaves no hole behind its success.
#[test]
fn shattered_space_past_the_cap_of_one_call() {
    let Some(mut xl) = open("XFS_DATA_IMG") else { return };
    let mut io = DataIo::new(&xl);
    let (a, b, c) = (new_file(&mut xl, "fill"), new_file(&mut xl, "b"), new_file(&mut xl, "c"));
    let bs = io.bs as u64;
    assert_eq!(io.fallocate(&mut xl, a, FALLOC_KEEP_SIZE, 0, 1 << 40), Err(LogError::NoSpace));
    for i in 0..30_000u64 {
        io.punch(&mut xl, a, (100 + i * 2) * bs, bs).unwrap();
    }
    let want = 12_000u64;
    io.fallocate(&mut xl, b, 0, 0, want * bs).unwrap();
    let e = load_ro(&xl, b).unwrap().0;
    eprintln!("fallocate: {} extents", e.exts.len());
    assert!(e.hole_blocks(0, want) == 0 && e.exts.len() > ALLOC_EXT_CAP, "{} extents", e.exts.len());
    assert_eq!(io.size(&xl, b).unwrap(), want * bs);
    io.punch(&mut xl, b, 0, want * bs).unwrap();
    xl.log_force().unwrap();
    // the call itself: what it made, and that it is not all
    let mut tp = xl.trans_alloc(1 << 17).unwrap();
    let mut d = Dfops::new();
    let mut fk = load(&mut xl, &mut tp, c).unwrap();
    let mut al = Alloc::new(&mut xl, &mut tp);
    lock_fork_ags(&mut al, c, &fk, &[]).unwrap();
    let (n1, part) = alloc_range_n(&mut al, &mut d, c, &mut fk, 0, want, true, usize::MAX).unwrap();
    assert!(part && n1 < want as i64 && fk.hole_blocks(0, want) as i64 == want as i64 - n1, "{n1} {part}");
    let (n2, part) = alloc_range_n(&mut al, &mut d, c, &mut fk, 0, want, true, usize::MAX).unwrap();
    assert!(!part && n1 + n2 == want as i64 && fk.hole_blocks(0, want) == 0);
    // (a transaction too large for the log: it ends here)
}

/// A write error in a later batch: an error, the size stays, nothing that was not written is clean; the next
/// fsync brings everything.
#[test]
fn writeback_failing_in_a_later_batch_keeps_the_rest_dirty() {
    let Some(xl0) = open("XFS_DATA_IMG") else { return };
    drop(xl0);
    for sparse in [false, true] {
        for fail in [0usize, 1, 2] {
            let mut xl = open("XFS_DATA_IMG").unwrap();
            let mut io = DataIo::new(&xl);
            let ino = new_file(&mut xl, "wb");
            let bs = io.bs;
            let pages = 2500u64;
            let data: Vec<u8> = (0..pages as usize * bs).map(|i| (i / 7 % 251) as u8 + 1).collect();
            if sparse {
                for p in 0..pages as usize {
                    io.write(&mut xl, ino, (p * 2 * bs) as u64, &data[p * bs..(p + 1) * bs]).unwrap();
                }
            } else {
                assert_eq!(io.write(&mut xl, ino, 0, &data).unwrap(), data.len());
            }
            let sz = io.size(&xl, ino).unwrap();
            let whole = io.read(&xl, ino, 0, sz as usize).unwrap();
            xl.log_force().unwrap();
            let per = if sparse { 1100 } else { 1 };
            // the data write number: one per run; log writes come in between, so look for a batch that fails
            let at = xl.dev.nwrites + fail * per;
            xl.dev.fail_write = Some(at);
            let r = io.writeback(&mut xl, ino);
            xl.dev.fail_write = None;
            assert!(r.is_err(), "sparse {sparse} fail {fail}");
            if xl.is_shutdown() {
                // the refused write was the log's
                continue;
            }
            let (fk, dsz) = load_ro(&xl, ino).unwrap();
            assert_eq!(dsz, 0, "the size went ahead of the data");
            let dirty = io.dirty_blocks(ino);
            for e in fk.exts.iter().filter(|e| e.unw) {
                for p in (e.off..e.end()).filter(|&p| p * (bs as u64) < sz) {
                    assert!(dirty.binary_search(&p).is_ok(), "page {p} is clean over an unwritten extent");
                }
            }
            eprintln!("sparse {sparse} fail {fail}: {} of {pages} pages still dirty", dirty.len());
            assert!(!dirty.is_empty());
            assert_eq!(io.read(&xl, ino, 0, sz as usize).unwrap(), whole);
            io.fsync(&mut xl, ino, false).unwrap();
            assert!(!io.has_dirty(ino));
            let mut io2 = DataIo::new(&xl);
            assert!(io2.size(&xl, ino).unwrap() == sz && io2.read(&xl, ino, 0, sz as usize).unwrap() == whole, "the disk");
        }
    }
}

/// The device as it is now, as an image file for `xfs_repair -n` (XFS_EXT_OUT, tests/xfs/xfsext-test.sh).
fn dump(xl: &XLog<SimDev>, var: &str, name: &str) {
    let (Ok(base), Ok(dir)) = (std::env::var(var), std::env::var("XFS_EXT_OUT")) else { return };
    let out = format!("{dir}/{name}.img");
    let st = std::process::Command::new("cp").args(["--sparse=always", &base, &out]).status().unwrap();
    assert!(st.success());
    let f = std::fs::OpenOptions::new().write(true).open(&out).unwrap();
    for (d, s) in &xl.dev.ov {
        f.write_all_at(s, d * 512).unwrap();
    }
}

/// The log space of a change follows the change, not the file: a tree of three levels that grew by one, extent
/// by extent, is changed with a reservation far below its size, loses its levels again, and the file is
/// removed in chains of bounded length. The commits check the reservation (an overrun shuts the volume down).
#[test]
fn a_huge_file_is_changed_with_bounded_log_space() {
    let Some(mut xl) = open("XFS_ATTR_IMG") else { return };
    let mut io = DataIo::new(&xl);
    // (the directories of a 1 KiB volume have blocks of 4 KiB, which `create` refuses: a file mkfs made)
    let ino = empty_file(&xl, 0);
    comb(&mut xl, &mut io, ino, 66_000);
    let fk = load_ro(&xl, ino).unwrap().0;
    let tree = fk.bmbt.len() as u32 * (xl.sb.blocksize + 256);
    assert!(fk.shape.len() >= 3, "{} levels", fk.shape.len());
    // one place, and the most scattered change a transaction makes
    for (extra, most) in [(4, 8), (2 * STEP_EXTS, 2)] {
        let res = fork_res(&xl, ino, 0, extra).unwrap();
        eprintln!("{} extents, tree {} KiB, reserved for {extra} edits: {} KiB", fk.exts.len(), tree >> 10, res >> 10);
        assert!(res < tree / most, "{res} of {tree}");
    }
    let far: Vec<(u64, u64)> = (0..STEP_EXTS as u64).map(|i| (4001 * i + 1, 1)).collect();
    io.convert_size(&mut xl, ino, &far, 0, false).unwrap();
    xl.unmount().unwrap();
    dump(&xl, "XFS_ATTR_IMG", "huge");

    let mut xl = {
        let sb = xl.sb.clone();
        XLog::open(xl.dev, sb).unwrap()
    };
    let mut io = DataIo::new(&xl);
    io.unmap_blocks(&mut xl, ino, 90_000, 1 << 40).unwrap();
    let left = load_ro(&xl, ino).unwrap().0;
    assert!(left.exts.len() > 80_000 && left.shape.len() >= 3);
    // down to a few extents: the tree loses its levels
    let few: Vec<Ext> = left.exts.iter().filter(|e| e.off < 20).map(|e| Ext { len: e.len.min((20 - e.off) as u32), ..*e }).collect();
    io.unmap_blocks(&mut xl, ino, 20, 1 << 40).unwrap();
    let left = load_ro(&xl, ino).unwrap().0;
    assert!(!xl.is_shutdown() && left.exts == few && left.shape.len() < 3, "{} extents, {} levels", left.exts.len(), left.shape.len());
    xl.unmount().unwrap();
    dump(&xl, "XFS_ATTR_IMG", "short");
}

/// rm of a file with many extents: freed in chains of bounded size, and everything comes back.
#[test]
fn a_file_of_many_extents_is_removed() {
    let Some(mut xl) = open("XFS_DATA_IMG") else { return };
    let mut io = DataIo::new(&xl);
    let ino = new_file(&mut xl, "many");
    let before = xfs_log::rwgate::live_counters(&xl).unwrap().2;
    comb(&mut xl, &mut io, ino, 20_000);
    let root = xl.sb.rootino;
    let (gone, last) = unlink(&mut xl, root, b"many", (1_700_000_001, 0)).unwrap();
    assert!(gone == ino && last);
    inactivate(&mut xl, ino).unwrap();
    assert!(!xl.is_shutdown());
    xl.unmount().unwrap();
    dump(&xl, "XFS_DATA_IMG", "gone");
    let after = xfs_log::rwgate::live_counters(&xl).unwrap().2;
    // (an inode chunk may stay)
    assert!(before - after.min(before) < 64, "{before} free blocks before, {after} after");
}
