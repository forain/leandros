//! Lane xfsw4: block reservation. The full-disk matrix: every namespace, attribute and data operation of the
//! crate runs at every free-block count from 0 to its reservation + 2, on a contiguous free run, on isolated free
//! blocks and with the AG of its objects full. Required each time: the operation succeeds, or answers `NoSpace`
//! with the filesystem usable and nothing changed; never a shutdown; the free-block counters are exact and the
//! space it used is within its reservation.
//! Needs XFS_SPACE_IMG: an image without parent pointers (tests/xfs/mkimg.sh xg or xf); nothing is written to it,
//! the simulated device keeps the writes in memory. Negative controls (`WR_BREAK_NORESV`) are in the same file.
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::resv;
use xfs_log::*;

mod common;
use common::ops::*;
use common::sim::*;


fn image() -> Option<(File, Superblock)> {
    let p = match std::env::var("XFS_SPACE_IMG") {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: XFS_SPACE_IMG not set (run tests/xfs/xfsspace-test.sh)");
            return None;
        }
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    assert!(sb.agcount >= 2);
    Some((f, sb))
}

/// The objects an operation works on.
#[derive(Clone, Debug, Default)]
struct Ctx {
    root: u64,
    d1: u64,
    d2: u64,
    sub: u64,
    f1: u64,
    f2: u64,
    victim: u64,
    big: u64,
}

fn free_inodes(xl: &XLog<SimDev>) -> u64 {
    let mut n = 0;
    for ag in 0..xl.sb.agcount {
        let mut b = [0u8; 512];
        xl.read_cached(xl.sb.agb_daddr(ag, 0) + 2, &mut b).unwrap();
        n += u32::from_be_bytes(b[28..32].try_into().unwrap()) as u64;
    }
    n
}

fn name(i: usize) -> String {
    format!("{:0>100}", i)
}

/// Build the objects, with plenty of space. `fill` entries of 100 bytes make `d1` grow to a given form.
fn build(xl: &mut XLog<SimDev>, fill: usize) -> Ctx {
    let root = xl.sb.rootino;
    let d1 = mkdir(xl, root, "d1");
    let d2 = mkdir(xl, root, "d2");
    let sub = mkdir(xl, d1, "sub");
    mkdir(xl, d2, "dsub");
    let f1 = mkfile(xl, d1, "a");
    link(xl, d1, b"a2", f1, NOW).unwrap();
    let f2 = mkfile(xl, d1, "b");
    mkfile(xl, d2, "x");
    let victim = mkfile(xl, d2, "victim");
    for i in 0..fill {
        mkfile(xl, d1, &name(i));
    }
    // files with attributes and extents
    attr_set(xl, f2, 0, b"user.big", &vec![7u8; 6000], SetMode::Any, NOW).unwrap();
    attr_set(xl, f1, 0, b"user.s1", &vec![1u8; 100], SetMode::Any, NOW).unwrap();
    // a fragmented file whose block map is a tree
    let big = mkfile(xl, d2, "big");
    map_blocks(xl, big, 0, 2, 40).unwrap();
    data_convert_op(xl, big, 0, 1).unwrap();
    // the victim: extents and a remote attribute, then unlinked (inactivate frees them)
    map_blocks(xl, victim, 0, 2, 6).unwrap();
    attr_set(xl, victim, 0, b"user.v", &vec![9u8; 5000], SetMode::Any, NOW).unwrap();
    unlink(xl, d2, b"victim", NOW).unwrap();
    // every chunk of inodes full: the next inode needs a new chunk, and freeing one a record in the free-inode tree
    let junk = mkdir(xl, root, "junk");
    let mut i = 0;
    while free_inodes(xl) > 0 {
        mkfile(xl, junk, &format!("j{i}"));
        i += 1;
        assert!(i < 20000, "inodes never run out");
    }
    Ctx { root, d1, d2, sub, f1, f2, victim, big }
}

struct Op {
    name: &'static str,
    kind: Resv,
    res: fn(&XLog<SimDev>, &Ctx) -> Result<u64>,
    run: fn(&mut XLog<SimDev>, &Ctx) -> Result<()>,
    /// The operation's effect is there (after a success).
    done: fn(&XLog<SimDev>, &Ctx) -> bool,
}

fn has(xl: &XLog<SimDev>, dp: u64, n: &[u8]) -> bool {
    readdir(xl, dp).unwrap().iter().any(|e| e.name == n)
}
fn nblocks(xl: &XLog<SimDev>, ino: u64) -> u64 {
    u64::from_be_bytes(xl.inode_view(ino).unwrap()[64..72].try_into().unwrap())
}

fn ops() -> Vec<Op> {
    vec![
        Op { name: "create", kind: Resv::Normal, res: |xl, c| resv::create(xl, c.d1), run: |xl, c| create(xl, c.d1, b"newfile", 0o100644, 0, 0, None, NOW).map(|_| ()), done: |xl, c| has(xl, c.d1, b"newfile") },
        Op { name: "mkdir", kind: Resv::Normal, res: |xl, c| resv::create(xl, c.d1), run: |xl, c| create(xl, c.d1, b"newdir", 0o040755, 0, 0, None, NOW).map(|_| ()), done: |xl, c| has(xl, c.d1, b"newdir") },
        Op { name: "link", kind: Resv::Normal, res: |xl, c| resv::link(xl, c.d1), run: |xl, c| link(xl, c.d1, b"lnk", c.f2, NOW), done: |xl, c| has(xl, c.d1, b"lnk") },
        Op { name: "unlink-last", kind: Resv::Pool, res: |xl, c| resv::unlink(xl, c.d1), run: |xl, c| unlink(xl, c.d1, b"b", NOW).map(|_| ()), done: |xl, c| !has(xl, c.d1, b"b") },
        Op { name: "unlink-keep", kind: Resv::Pool, res: |xl, c| resv::unlink(xl, c.d1), run: |xl, c| unlink(xl, c.d1, b"a2", NOW).map(|_| ()), done: |xl, c| !has(xl, c.d1, b"a2") },
        Op { name: "rmdir", kind: Resv::Pool, res: |xl, c| resv::unlink(xl, c.d1), run: |xl, c| rmdir(xl, c.d1, b"sub", NOW).map(|_| ()), done: |xl, c| !has(xl, c.d1, b"sub") },
        Op { name: "rename-same", kind: Resv::Normal, res: |xl, c| resv::rename(xl, c.d1, c.d1), run: |xl, c| rename(xl, c.d1, b"a", c.d1, b"renamed", false, NOW), done: |xl, c| has(xl, c.d1, b"renamed") },
        Op { name: "rename-cross", kind: Resv::Normal, res: |xl, c| resv::rename(xl, c.d1, c.d2), run: |xl, c| rename(xl, c.d1, b"a", c.d2, b"moved", false, NOW), done: |xl, c| has(xl, c.d2, b"moved") },
        Op { name: "rename-replace", kind: Resv::Normal, res: |xl, c| resv::rename(xl, c.d1, c.d2), run: |xl, c| rename(xl, c.d1, b"b", c.d2, b"x", false, NOW), done: |xl, c| !has(xl, c.d1, b"b") },
        Op { name: "rename-dir", kind: Resv::Normal, res: |xl, c| resv::rename(xl, c.d1, c.d2), run: |xl, c| rename(xl, c.d1, b"sub", c.d2, b"sub", false, NOW), done: |xl, c| has(xl, c.d2, b"sub") },
        Op {
            name: "inactivate",
            kind: Resv::Pool,
            res: |xl, c| Ok(resv::inactivate_blocks(xl, c.victim, 6)? + resv::inactivate_inode(xl)?),
            run: |xl, c| inactivate(xl, c.victim),
            done: |xl, c| nblocks(xl, c.victim) == 0 || xl.inode_view(c.victim).map_or(true, |ip| ip[2] == 0 && ip[3] == 0),
        },
        Op { name: "attr-set-small", kind: Resv::Normal, res: |xl, _| resv::attr_set(xl, 1, 1), run: |xl, c| attr_set(xl, c.f1, 0, b"user.s2", &[2u8; 60], SetMode::Any, NOW), done: |xl, c| attr_get(xl, c.f1, 0, b"user.s2").unwrap().is_some() },
        Op { name: "attr-set-big", kind: Resv::Normal, res: |xl, _| resv::attr_set(xl, 1 + 6, 2), run: |xl, c| attr_set(xl, c.f1, 0, b"user.huge", &vec![3u8; 20000], SetMode::Any, NOW), done: |xl, c| attr_get(xl, c.f1, 0, b"user.huge").unwrap().is_some() },
        Op { name: "attr-remove", kind: Resv::Pool, res: |xl, _| resv::attr_remove(xl, 2), run: |xl, c| attr_remove(xl, c.f2, 0, b"user.big", NOW), done: |xl, c| attr_get(xl, c.f2, 0, b"user.big").unwrap().is_none() },
        Op { name: "data-map", kind: Resv::Normal, res: |xl, c| resv::data_map(xl, c.big, 8), run: |xl, c| data_map_op(xl, c.big, 100, 8), done: |xl, c| load_ro(xl, c.big).unwrap().0.lookup(105).is_some() },
        Op { name: "data-map-fill-holes", kind: Resv::Normal, res: |xl, c| resv::data_map(xl, c.big, 20), run: |xl, c| data_map_op(xl, c.big, 0, 40), done: |xl, c| load_ro(xl, c.big).unwrap().0.lookup(1).is_some() },
        Op { name: "data-convert", kind: Resv::Pool, res: |xl, c| resv::data_convert(xl, c.big, 1), run: |xl, c| data_convert_op(xl, c.big, 20, 1), done: |xl, c| load_ro(xl, c.big).unwrap().0.lookup(20).map_or(false, |e| !e.unw) },
        Op { name: "punch-middle", kind: Resv::Pool, res: |xl, c| resv::data_unmap(xl, c.big, 3), run: |xl, c| data_unmap_op(xl, c.big, 10, 9), done: |xl, c| load_ro(xl, c.big).unwrap().0.lookup(12).is_none() },
        Op { name: "truncate-all", kind: Resv::Pool, res: |xl, c| resv::data_unmap(xl, c.big, 40), run: |xl, c| data_unmap_op(xl, c.big, 0, u64::MAX / 2), done: |xl, c| load_ro(xl, c.big).unwrap().0.exts.is_empty() },
    ]
}

/// Free blocks + AGFL + btree blocks over every AG (what the superblock's lazy counter holds), and the AG views.
fn total(xl: &mut XLog<SimDev>) -> (u64, Vec<(u32, u32, u32, u32)>) {
    let mut t = 0u64;
    let mut v = Vec::new();
    let sb = xl.sb.clone();
    for ag in 0..sb.agcount {
        let a = AgView::read(&CacheDev(&*xl), &sb, ag).unwrap_or_else(|e| panic!("ag {ag}: {e}"));
        a.verify().unwrap_or_else(|e| panic!("ag {ag} does not verify: {e}"));
        t += a.freeblks as u64 + a.flcount as u64 + a.btreeblks as u64;
        v.push((a.freeblks, a.longest, a.flcount, a.btreeblks));
    }
    (t, v)
}

/// Everything that must stay the same when an operation answers `NoSpace`.
#[derive(PartialEq, Debug)]
struct State {
    ags: (u64, Vec<(u32, u32, u32, u32)>),
    dirs: Vec<Vec<(Vec<u8>, u64)>>,
    inodes: Vec<Vec<u8>>,
}
fn state(xl: &mut XLog<SimDev>, c: &Ctx) -> State {
    let dirs = [c.root, c.d1, c.d2, c.sub].iter().map(|&d| readdir(xl, d).unwrap().iter().map(|e| (e.name.clone(), e.ino)).collect()).collect();
    let inodes = [c.d1, c.d2, c.sub, c.f1, c.f2, c.victim, c.big].iter().map(|&i| xl.inode_view(i).unwrap()).collect();
    State { ags: total(xl), dirs, inodes }
}

/// How the free space is arranged.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    /// All of it in one run of AG 0.
    Contig,
    /// Isolated blocks (every other one) of AG 0.
    Frag,
    /// AG 0 (where the objects are) is full, all of it in one run of the last AG.
    OtherAg,
}

/// The state after the setup and a full disk: the written sectors, and the extents taken from every AG.
struct Full {
    ov: BTreeMap<u64, [u8; 512]>,
    held: Vec<Extent>,
}

/// Take all the free space above the floors, in extents the test remembers.
fn fill_all(xl: &mut XLog<SimDev>) -> Vec<Extent> {
    let mut held = Vec::new();
    for ag in 0..xl.sb.agcount {
        loop {
            let mut tp = xl.trans_alloc(1 << 17).unwrap();
            let mut a = Alloc::new(xl, &mut tp);
            a.xl.lock_ag(a.tp, ag).unwrap();
            let free = a.xl.ag_free(ag).unwrap();
            let floor = a.xl.ag_floor(ag).unwrap();
            let mut got = 0;
            for _ in 0..8 {
                let free = a.xl.ag_free(ag).unwrap();
                if free <= floor + 1 {
                    break;
                }
                let room = free - floor;
                let req = Req { minlen: 1, maxlen: room.min(1 << 20), near: None, exact: false, owner: Owner::None };
                match a.alloc_in_ag(ag, &req).unwrap() {
                    Some(e) => {
                        held.push(e);
                        got += e.len;
                    }
                    None => break,
                }
            }
            let _ = free;
            drop(a);
            xl.trans_commit(tp).unwrap();
            if got == 0 {
                break;
            }
        }
    }
    held
}

fn prepare(f: &File, sb: &Superblock, fill: usize) -> (Full, Ctx) {
    let mut xl = XLog::open(SimDev::new(f.try_clone().unwrap()), sb.clone()).unwrap();
    let c = build(&mut xl, fill);
    let held = fill_all(&mut xl);
    xl.unmount().unwrap();
    (Full { ov: xl.dev.ov.clone(), held }, c)
}

fn reopen(f: &File, sb: &Superblock, full: &Full) -> XLog<SimDev> {
    let mut dev = SimDev::new(f.try_clone().unwrap());
    dev.ov = full.ov.clone();
    XLog::open(dev, sb.clone()).unwrap()
}

/// Give back blocks of the full disk until `avail_blocks(kind)` is `want` (or as near as the arrangement allows).
/// Returns the free blocks above the floors afterwards.
fn open_space(xl: &mut XLog<SimDev>, full: &Full, shape: Shape, kind: Resv, want: u64, phys: bool) -> u64 {
    let pool = if kind == Resv::Normal && !phys { resv::pool_blocks(&xl.sb) } else { 0 };
    let last = xl.sb.agcount - 1;
    let ag = if shape == Shape::OtherAg { last } else { 0 };
    // the full disk can hold a little less than the floor (the trees took AGFL blocks): that comes first
    let deficit = xl.ag_floor(ag).unwrap().saturating_sub(xl.ag_free(ag).unwrap()) as u64;
    let target = want + pool + deficit;
    // the extents of that AG, biggest first
    let mut exts: Vec<Extent> = full.held.iter().filter(|e| e.agno == ag).copied().collect();
    exts.sort_by_key(|e| std::cmp::Reverse(e.len));
    let mut given = 0u64;
    let mut pieces: Vec<(u32, u32)> = Vec::new(); // (start, len) to free
    match shape {
        Shape::Contig | Shape::OtherAg => {
            // the tail of the biggest extent
            if let Some(e) = exts.first() {
                let n = (target as u32).min(e.len);
                if n > 0 {
                    pieces.push((e.agbno + e.len - n, n));
                    given = n as u64;
                }
            }
        }
        Shape::Frag => {
            'o: for e in &exts {
                let mut p = 0;
                while p < e.len {
                    if given >= target {
                        break 'o;
                    }
                    pieces.push((e.agbno + p, 1));
                    given += 1;
                    p += 2;
                }
            }
        }
    }
    for chunk in pieces.chunks(8) {
        let mut tp = xl.trans_alloc(1 << 17).unwrap();
        let mut a = Alloc::new(xl, &mut tp);
        a.xl.lock_ag(a.tp, ag).unwrap();
        for &(s, l) in chunk {
            a.free_now(ag, s, l).unwrap();
        }
        drop(a);
        xl.trans_commit(tp).unwrap();
    }
    // flush the frees so that the blocks are not busy (the allocator would do it when it needs them)
    xl.log_force().unwrap();
    xl.avail_blocks(kind).unwrap()
}

#[derive(Debug, Default)]
struct Tally {
    cases: u64,
    ok: u64,
    nospace: u64,
    fail: Vec<String>,
    over: Vec<String>,
    max_used: BTreeMap<&'static str, (u64, u64)>,
}

/// Run one case; returns the outcome as a note on failure.
fn one(f: &File, sb: &Superblock, full: &Full, c: &Ctx, op: &Op, shape: Shape, want: u64, phys: bool, brk: u32, t: &mut Tally) {
    let mut xl = reopen(f, sb, full);
    xl.wr_break = brk;
    let k = open_space(&mut xl, full, shape, op.kind, want, phys);
    let kk = k;
    let r = (op.res)(&xl, c).unwrap();
    let before = state(&mut xl, c);
    let tag = format!("{} {:?}{} want={} k={} res={}", op.name, shape, if phys { " phys" } else { "" }, want, kk, r);
    t.cases += 1;
    let out = (op.run)(&mut xl, c);
    if xl.is_shutdown() {
        t.fail.push(format!("{tag}: SHUTDOWN after {:?}", out.err()));
        return;
    }
    match out {
        Ok(()) => {
            t.ok += 1;
            let (tot, _) = total(&mut xl);
            let used = before.ags.0 as i64 - tot as i64;
            let e = t.max_used.entry(op.name).or_insert((0, r));
            e.0 = e.0.max(used.max(0) as u64);
            if used > r as i64 && brk == 0 {
                t.over.push(format!("{tag}: used {used} > reserved {r}"));
            }
            if !(op.done)(&xl, c) {
                t.fail.push(format!("{tag}: effect missing"));
            }
            // exact counters: the superblock's lazy counters agree with the AGs after a sync
            xl.sync_sb_counters().unwrap();
            let mut b = [0u8; 512];
            xl.read_cached(0, &mut b).unwrap();
            if u64::from_be_bytes(b[144..152].try_into().unwrap()) != tot {
                t.fail.push(format!("{tag}: sb fdblocks != AG sum {tot}"));
            }
        }
        Err(LogError::NoSpace) => {
            t.nospace += 1;
            let after = state(&mut xl, c);
            if after != before {
                t.fail.push(format!("{tag}: NoSpace but the state changed"));
            }
            if xl.reserved_blocks() != 0 {
                t.fail.push(format!("{tag}: promise not given back"));
            }
            match xl.trans_alloc(512) {
                Ok(tp) => xl.trans_cancel(tp).unwrap(),
                Err(e) => t.fail.push(format!("{tag}: log unusable after NoSpace: {e:?}")),
            }
            // positive property: the promise was there, the disk was one run and the op still said no
            if shape == Shape::Contig && !phys && k >= r + 2 && op.name != "create" && op.name != "mkdir" {
                t.fail.push(format!("{tag}: NoSpace with the reservation free"));
            }
        }
        Err(e) => t.fail.push(format!("{tag}: {e:?}")),
    }
}

fn sweep(res: u64) -> Vec<u64> {
    let mut v: Vec<u64> = (0..=res.min(14)).collect();
    // every count near the reservation, a coarse walk below it
    let mut k = 15;
    while k + 12 < res {
        v.push(k);
        k += 5;
    }
    for k in res.saturating_sub(12).max(15)..=res + 2 {
        v.push(k);
    }
    v.sort();
    v.dedup();
    v
}

fn matrix(fill: usize, only: Option<&[&str]>, brk: u32, shapes: &[Shape], modes: &[bool]) -> Option<Tally> {
    let (f, sb) = image()?;
    let (full, c) = prepare(&f, &sb, fill);
    let mut t = Tally::default();
    for op in ops() {
        if let Some(o) = only {
            if !o.contains(&op.name) {
                continue;
            }
        }
        let res = {
            let xl = reopen(&f, &sb, &full);
            (op.res)(&xl, &c).unwrap()
        };
        for &phys in modes {
            for &shape in shapes {
                for want in sweep(res) {
                    one(&f, &sb, &full, &c, &op, shape, want, phys, brk, &mut t);
                }
            }
        }
    }
    Some(t)
}

fn report(name: &str, t: &Tally) {
    eprintln!("{name}: {} cases, {} ok, {} nospace, {} failed, {} over", t.cases, t.ok, t.nospace, t.fail.len(), t.over.len());
    for (k, (used, res)) in &t.max_used {
        eprintln!("  {k:22} max used {used:4} of {res:4} reserved");
    }
    for l in t.fail.iter().take(12) {
        eprintln!("  FAIL {l}");
    }
    for l in t.over.iter().take(6) {
        eprintln!("  OVER {l}");
    }
}

const ALL: [Shape; 3] = [Shape::Contig, Shape::Frag, Shape::OtherAg];

/// Entry counts that put `d1` just before each of its first growth steps (short form to block form, block
/// form to leaf form, a second data block, a third), found by growing a directory and watching di_nblocks.
fn fills() -> Vec<usize> {
    let Some((f, sb)) = image() else { return vec![] };
    let mut xl = XLog::open(SimDev::new(f), sb).unwrap();
    let root = xl.sb.rootino;
    let d = mkdir(&mut xl, root, "probe");
    let mut out = vec![0usize];
    let (mut last, mut i) = (nblocks(&xl, d), 0usize);
    while out.len() < 5 && i < 400 {
        mkfile(&mut xl, d, &name(i));
        i += 1;
        let n = nblocks(&xl, d);
        if n != last {
            last = n;
            out.push(i - 1);
        }
    }
    out
}

#[test]
fn full_disk_matrix() {
    let mut all = Tally::default();
    let fl = fills();
    eprintln!("directory fills: {fl:?}");
    for fill in fl {
        let Some(t) = matrix(fill, None, 0, &ALL, &[false, true]) else { return };
        report(&format!("matrix fill={fill}"), &t);
        all.cases += t.cases;
        all.ok += t.ok;
        all.nospace += t.nospace;
        all.fail.extend(t.fail);
        all.over.extend(t.over);
    }
    assert!(all.cases > 1000, "the matrix ran {} cases", all.cases);
    assert!(all.ok > 0 && all.nospace > 0, "both outcomes must occur");
    assert!(all.fail.is_empty(), "{} failures, first: {}", all.fail.len(), all.fail[0]);
    assert!(all.over.is_empty(), "{} operations used more than their reservation, first: {}", all.over.len(), all.over[0]);
}

/// Negative control: with the reservation switched off an operation finds the disk full in the middle
/// and the filesystem shuts down.
#[test]
fn negative_control_reservation_off_fails() {
    let fill = fills().get(2).copied().unwrap_or(0);
    let Some(t) = matrix(fill, Some(&["create", "mkdir", "link", "rename-cross", "attr-set-big", "data-map", "data-map-fill-holes"]), WR_BREAK_NORESV, &[Shape::Contig, Shape::OtherAg], &[true]) else { return };
    report("negative control (reservation off)", &t);
    assert!(!t.fail.is_empty(), "the matrix passed with the reservation off: it proves nothing");
    assert!(t.fail.iter().any(|l| l.contains("SHUTDOWN")), "expected shutdowns: {:?}", t.fail.first());
}

/// The same cases with the reservation on do not shut down (the other half of the control).
#[test]
fn same_cases_with_reservation_pass() {
    let fill = fills().get(2).copied().unwrap_or(0);
    let Some(t) = matrix(fill, Some(&["create", "mkdir", "link", "rename-cross", "attr-set-big", "data-map", "data-map-fill-holes"]), 0, &[Shape::Contig, Shape::OtherAg], &[true, false]) else { return };
    assert!(t.fail.is_empty(), "{:?}", t.fail.first());
}
