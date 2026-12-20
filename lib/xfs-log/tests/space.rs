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
    /// Files of `d2` with mapped blocks, and an attribute.
    spare: Vec<(String, u64)>,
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

/// Build the objects, with plenty of space. `d1` and `d2` get entries of 100 bytes until each is one entry before its
/// growth step number `step` (short form to block form, to leaf form, a second data block, a third); 0: no filling.
fn build(xl: &mut XLog<SimDev>, step: usize) -> Ctx {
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
    let spare: Vec<(String, u64)> = (0..if step == 0 { 12 } else { 0 }).map(|i| {
        let n = format!("spare{i}");
        let ino = mkfile(xl, d2, &n);
        map_blocks(xl, ino, 0, 2, 3).unwrap();
        attr_set(xl, ino, 0, b"user.r", &vec![1u8; 4000], SetMode::Any, NOW).unwrap();
        (n, ino)
    }).collect();
    for d in [d1, d2] {
        let (mut seen, mut i) = (0, 0);
        while seen < step {
            let (before, sf) = (nblocks(xl, d), xl.inode_view(d).unwrap()[5] == 1);
            mkfile(xl, d, &name(i));
            let grew = nblocks(xl, d) != before || sf != (xl.inode_view(d).unwrap()[5] == 1);
            if grew {
                seen += 1;
                if seen == step {
                    // one step back: the next entry of this size grows the directory
                    let (ino, _) = unlink(xl, d, name(i).as_bytes(), NOW).unwrap();
                    inactivate(xl, ino).unwrap();
                }
            }
            i += 1;
            assert!(i < 400, "the directory never grows");
        }
    }
    // every chunk of inodes full: the next inode needs a new chunk, and freeing one a record in the free-inode tree
    let junk = mkdir(xl, root, "junk");
    let mut i = 0;
    while free_inodes(xl) > 0 {
        mkfile(xl, junk, &format!("j{i}"));
        i += 1;
        assert!(i < 20000, "inodes never run out");
    }
    Ctx { root, d1, d2, sub, f1, f2, victim, big, spare }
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

/// A name as long as those that fill the directories: where they stop, it needs the next block.
fn lname(n: &[u8]) -> Vec<u8> {
    let mut v = n.to_vec();
    v.resize(100, b'_');
    v
}

fn ops() -> Vec<Op> {
    vec![
        Op { name: "create", kind: Resv::Normal, res: |xl, c| resv::create(xl, c.d1), run: |xl, c| create(xl, c.d1, &lname(b"newfile"), 0o100644, 0, 0, None, NOW).map(|_| ()), done: |xl, c| has(xl, c.d1, &lname(b"newfile")) },
        Op { name: "mkdir", kind: Resv::Normal, res: |xl, c| resv::create(xl, c.d1), run: |xl, c| create(xl, c.d1, &lname(b"newdir"), 0o040755, 0, 0, None, NOW).map(|_| ()), done: |xl, c| has(xl, c.d1, &lname(b"newdir")) },
        Op { name: "link", kind: Resv::Normal, res: |xl, c| resv::link(xl, c.d1), run: |xl, c| link(xl, c.d1, &lname(b"lnk"), c.f2, NOW), done: |xl, c| has(xl, c.d1, &lname(b"lnk")) },
        Op { name: "unlink-last", kind: Resv::Free, res: |xl, c| resv::unlink(xl, c.d1), run: |xl, c| unlink(xl, c.d1, b"b", NOW).map(|_| ()), done: |xl, c| !has(xl, c.d1, b"b") },
        Op { name: "unlink-keep", kind: Resv::Free, res: |xl, c| resv::unlink(xl, c.d1), run: |xl, c| unlink(xl, c.d1, b"a2", NOW).map(|_| ()), done: |xl, c| !has(xl, c.d1, b"a2") },
        Op { name: "rmdir", kind: Resv::Free, res: |xl, c| resv::unlink(xl, c.d1), run: |xl, c| rmdir(xl, c.d1, b"sub", NOW).map(|_| ()), done: |xl, c| !has(xl, c.d1, b"sub") },
        Op { name: "rename-same", kind: Resv::Normal, res: |xl, c| resv::rename(xl, c.d1, c.d1), run: |xl, c| rename(xl, c.d1, b"a", c.d1, &lname(b"renamed"), false, NOW), done: |xl, c| has(xl, c.d1, &lname(b"renamed")) },
        Op { name: "rename-cross", kind: Resv::Normal, res: |xl, c| resv::rename(xl, c.d1, c.d2), run: |xl, c| rename(xl, c.d1, b"a", c.d2, &lname(b"moved"), false, NOW), done: |xl, c| has(xl, c.d2, &lname(b"moved")) },
        Op { name: "rename-replace", kind: Resv::Normal, res: |xl, c| resv::rename(xl, c.d1, c.d2), run: |xl, c| rename(xl, c.d1, b"b", c.d2, b"x", false, NOW), done: |xl, c| !has(xl, c.d1, b"b") },
        Op { name: "rename-dir", kind: Resv::Normal, res: |xl, c| resv::rename(xl, c.d1, c.d2), run: |xl, c| rename(xl, c.d1, b"sub", c.d2, &lname(b"sub"), false, NOW), done: |xl, c| has(xl, c.d2, &lname(b"sub")) },
        Op {
            name: "inactivate",
            kind: Resv::Free,
            res: |xl, c| Ok(resv::inactivate_blocks(xl, c.victim, 6)? + resv::inactivate_inode(xl)?),
            run: |xl, c| inactivate(xl, c.victim),
            done: |xl, c| nblocks(xl, c.victim) == 0 || xl.inode_view(c.victim).map_or(true, |ip| ip[2] == 0 && ip[3] == 0),
        },
        Op { name: "attr-set-small", kind: Resv::Normal, res: |xl, _| resv::attr_set(xl, 1, 1), run: |xl, c| attr_set(xl, c.f1, 0, b"user.s2", &[2u8; 60], SetMode::Any, NOW), done: |xl, c| attr_get(xl, c.f1, 0, b"user.s2").unwrap().is_some() },
        Op { name: "attr-set-big", kind: Resv::Normal, res: |xl, _| resv::attr_set(xl, 1 + 6, 2), run: |xl, c| attr_set(xl, c.f1, 0, b"user.huge", &vec![3u8; 20000], SetMode::Any, NOW), done: |xl, c| attr_get(xl, c.f1, 0, b"user.huge").unwrap().is_some() },
        Op { name: "attr-remove", kind: Resv::Free, res: |xl, _| resv::attr_remove(xl, 2), run: |xl, c| attr_remove(xl, c.f2, 0, b"user.big", NOW), done: |xl, c| attr_get(xl, c.f2, 0, b"user.big").unwrap().is_none() },
        Op { name: "data-map", kind: Resv::Normal, res: |xl, c| resv::data_map(xl, c.big, 8), run: |xl, c| data_map_op(xl, c.big, 100, 8), done: |xl, c| load_ro(xl, c.big).unwrap().0.lookup(105).is_some() },
        Op { name: "data-map-fill-holes", kind: Resv::Normal, res: |xl, c| resv::data_map(xl, c.big, 20), run: |xl, c| data_map_op(xl, c.big, 0, 40), done: |xl, c| load_ro(xl, c.big).unwrap().0.lookup(1).is_some() },
        Op { name: "data-convert", kind: Resv::Pool, res: |xl, c| resv::data_convert(xl, c.big, 1), run: |xl, c| data_convert_op(xl, c.big, 20, 1), done: |xl, c| load_ro(xl, c.big).unwrap().0.lookup(20).map_or(false, |e| !e.unw) },
        Op { name: "punch-middle", kind: Resv::Free, res: |xl, c| resv::data_unmap(xl, c.big, 3), run: |xl, c| data_unmap_op(xl, c.big, 10, 9), done: |xl, c| load_ro(xl, c.big).unwrap().0.lookup(12).is_none() },
        Op { name: "truncate-all", kind: Resv::Free, res: |xl, c| resv::data_unmap(xl, c.big, 40), run: |xl, c| data_unmap_op(xl, c.big, 0, u64::MAX / 2), done: |xl, c| load_ro(xl, c.big).unwrap().0.exts.is_empty() },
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
            // what the AGFL is short of comes first, or it would come out of the floor
            let _ = a.agfl_fix(ag);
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
    open_pieces(xl, full, shape, kind, want, phys).0
}

/// `open_space`, and the AG and the ranges it gave back.
fn open_pieces(xl: &mut XLog<SimDev>, full: &Full, shape: Shape, kind: Resv, want: u64, phys: bool) -> (u64, u32, Vec<(u32, u32)>) {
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
            // (thousands of isolated blocks split the free-space trees)
            let _ = a.agfl_fix(ag);
            a.free_now(ag, s, l).unwrap();
        }
        drop(a);
        xl.trans_commit(tp).unwrap();
    }
    // flush the frees so that the blocks are not busy (the allocator would do it when it needs them)
    xl.log_force().unwrap();
    (xl.avail_blocks(kind).unwrap(), ag, pieces)
}

/// Give back every block the test still holds (they belong to nobody: xfs_repair would report them).
fn release(xl: &mut XLog<SimDev>, held: &[Extent], ag: u32, given: &[(u32, u32)]) {
    let mut given = given.to_vec();
    given.sort();
    for e in held {
        let mut cur = e.agbno;
        let mut left = Vec::new();
        for &(s, l) in given.iter().filter(|g| e.agno == ag && g.0 >= e.agbno && g.0 < e.agbno + e.len) {
            if s > cur {
                left.push((cur, s - cur));
            }
            cur = s + l;
        }
        if cur < e.agbno + e.len {
            left.push((cur, e.agbno + e.len - cur));
        }
        for c in left.chunks(8) {
            let mut tp = xl.trans_alloc(1 << 17).unwrap();
            let mut a = Alloc::new(xl, &mut tp);
            a.xl.lock_ag(a.tp, e.agno).unwrap();
            for &(s, l) in c {
                let _ = a.agfl_fix(e.agno);
                a.free_now(e.agno, s, l).unwrap();
            }
            drop(a);
            xl.trans_commit(tp).unwrap();
        }
    }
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

/// The free-block counts of a sweep that matter for an operation promised `res` blocks.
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

/// Growth steps of the directories the matrix runs at (see `build`).
const STEPS: std::ops::RangeInclusive<usize> = 0..=4;

#[test]
fn full_disk_matrix() {
    let mut all = Tally::default();
    for fill in STEPS {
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

/// Operations that can need a block after they have changed something.
const GROW: [&str; 10] = ["create", "mkdir", "link", "rename-same", "rename-cross", "rename-dir", "attr-set-big", "data-map", "data-map-fill-holes", "data-convert"];

/// Negative control, and how sharp the matrix is: with the reservation switched off and every free-block count from 0
/// up, the highest count at which an operation still fails half way is the block it really needs. The reservation
/// must be above it; and the failures must be there for the namespace operations too, or a reservation that is too
/// small could not be seen.
#[test]
fn negative_control_reservation_off_fails() {
    let mut worst: BTreeMap<&'static str, (u64, u64)> = BTreeMap::new();
    for step in STEPS {
        let Some((f, sb)) = image() else { return };
        let (full, c) = prepare(&f, &sb, step);
        for op in ops().iter().filter(|o| GROW.contains(&o.name)) {
            let res = (op.res)(&reopen(&f, &sb, &full), &c).unwrap();
            for shape in [Shape::Contig, Shape::OtherAg, Shape::Frag] {
                for want in 0..=res.min(48) {
                    let mut xl = reopen(&f, &sb, &full);
                    // the blocks above the floors are exactly `want`; the pool is there only on paper
                    let k = open_space(&mut xl, &full, shape, Resv::Pool, want, true);
                    xl.wr_break = WR_BREAK_NORESV;
                    let r = (op.run)(&mut xl, &c);
                    let e = worst.entry(op.name).or_insert((0, u64::MAX));
                    e.1 = e.1.min(res);
                    if xl.is_shutdown() {
                        e.0 = e.0.max(k + 1);
                    } else if let Err(e) = r {
                        assert!(matches!(e, LogError::NoSpace), "{} {shape:?} {want}: {e:?}", op.name);
                    }
                }
            }
        }
    }
    for (n, (need, res)) in &worst {
        eprintln!("need {n:22} fails half way below {need:3} free blocks, reserves at least {res:3}");
        assert!(need <= res, "{n} reserves {res} but fails half way with {} free", need - 1);
    }
    // (link and a rename inside one directory take at most one block, as their first change: they cannot fail half way)
    for n in ["create", "mkdir", "rename-cross", "rename-dir", "data-map"] {
        assert!(worst[n].0 > 0, "{n} never failed with the reservation off: the matrix proves nothing about it");
    }
}

/// A file whose block map has many full leaves: scattered one-block conversions split every one of them. The promise
/// must cover that, and the operation must work with exactly its promise free. Needs XFS_BMAP_IMG, an image of 1 KiB
/// blocks with files (tests/xfs/allocimg.sh): a tree of this shape takes 75000 extents with 4 KiB blocks.
#[test]
fn scattered_conversions_split_every_leaf() {
    let Ok(p) = std::env::var("XFS_BMAP_IMG") else {
        eprintln!("SKIP: XFS_BMAP_IMG not set (run tests/xfs/xfsspace-test.sh)");
        return;
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    let leaf = (sb.blocksize as u64 - 72) / 16;
    // more leaves than one node holds, so that the tree is edited in place and not rebuilt
    let leaves = 2 * leaf + 10;
    let mut xl = XLog::open(SimDev::new(f.try_clone().unwrap()), sb.clone()).unwrap();
    // an empty file of the image
    let ino = (sb.rootino..sb.rootino + 512)
        .find(|&i| xl.inode_view(i).map_or(false, |ip| ip[0] == b'I' && ip[2] >> 4 == 8 && ip[5] == 2 && ip[64..72] == [0; 8]))
        .expect("an empty file");
    // every extent three unwritten blocks, a hole behind it; written as one list, so that the leaves are full
    let mut tp = xl.trans_alloc(2 << 20).unwrap();
    let mut d = Dfops::new();
    d.roll_bytes = 2 << 20;
    d.batch = 500;
    let mut fk = load(&mut xl, &mut tp, ino).unwrap();
    let mut a = Alloc::new(&mut xl, &mut tp);
    let mut added = 0;
    for i in 0..leaf * leaves {
        added += alloc_range(&mut a, &mut d, ino, &mut fk, i * 4, 3, true).unwrap();
    }
    store(&mut a, &mut d, ino, &mut fk, added).unwrap();
    a.finish(&mut d).unwrap();
    drop(a);
    xl.trans_commit(tp).unwrap();
    let held = fill_all(&mut xl);
    xl.unmount().unwrap();
    let full = Full { ov: xl.dev.ov.clone(), held };
    let cuts = leaf + 20;
    let rs: Vec<(u64, u64)> = (0..cuts).map(|l| ((l * leaf + leaf / 2) * 4 + 1, 1)).collect();
    let mut xl = reopen(&f, &sb, &full);
    let res = resv::data_convert(&xl, ino, cuts).unwrap();
    for want in [res - 1, res] {
        xl = reopen(&f, &sb, &full);
        let k = open_space(&mut xl, &full, Shape::Contig, Resv::Pool, want, true);
        let (b0, _) = total(&mut xl);
        let r = data_convert_ranges(&mut xl, ino, &rs);
        assert!(!xl.is_shutdown(), "{k} free of {res} promised: shutdown {r:?}");
        if k >= res {
            r.unwrap();
            let used = b0 - total(&mut xl).0;
            eprintln!("scattered conversions: {cuts} leaves split, {used} blocks used of {res}");
            assert!(used >= cuts && used <= res, "used {used} of {res}");
        } else {
            assert!(matches!(r, Err(LogError::NoSpace)), "{r:?}");
        }
    }
}

/// The promise comes back exactly once, however a transaction ends, and a huge request is refused without overflow.
#[test]
fn promise_is_returned_once() {
    let Some((f, sb)) = image() else { return };
    let mut xl = XLog::open(SimDev::new(f), sb.clone()).unwrap();
    let ino = mkfile(&mut xl, sb.rootino, "x");
    // another transaction's promise stays through all of it
    let other = xl.trans_alloc_blocks(4096, 1000, Resv::Normal).unwrap();
    let tp = xl.trans_alloc_blocks(4096, 70, Resv::Normal).unwrap();
    assert_eq!(xl.reserved_blocks(), 1070);
    xl.trans_cancel(tp).unwrap();
    assert_eq!(xl.reserved_blocks(), 1000);
    // dropped without commit or cancel: back at the next transaction, before its own check
    let avail = xl.avail_blocks(Resv::Normal).unwrap();
    drop(xl.trans_alloc_blocks(4096, avail - 1000, Resv::Normal).unwrap());
    let tp = xl.trans_alloc_blocks(4096, avail - 1000, Resv::Normal).unwrap();
    assert_eq!(xl.reserved_blocks(), avail);
    assert!(matches!(xl.trans_alloc_blocks(4096, 1, Resv::Normal), Err(LogError::NoSpace)));
    xl.trans_commit(tp).unwrap();
    assert_eq!(xl.reserved_blocks(), 1000);
    // refused for another reason after the check: nothing kept
    assert!(matches!(xl.trans_alloc_blocks(u32::MAX / 2, 5, Resv::Normal), Err(LogError::LogFull)));
    for n in [u64::MAX, u64::MAX - 1000, 1 << 60] {
        assert!(matches!(xl.trans_alloc_blocks(4096, n, Resv::Normal), Err(LogError::NoSpace)));
        assert!(matches!(xl.trans_alloc_blocks(4096, n, Resv::Free), Err(LogError::NoSpace)));
    }
    assert_eq!(xl.reserved_blocks(), 1000);
    // a chain of rolled transactions
    xl.trans_cancel(other).unwrap();
    data_map_op(&mut xl, ino, 0, 5).unwrap();
    data_unmap_op(&mut xl, ino, 1, 2).unwrap();
    assert_eq!(xl.reserved_blocks(), 0);
    // a shutdown in the middle, the half-done transaction dropped: the log answers Shutdown, not NoSpace
    let mut tp = xl.trans_alloc_blocks(4096, 9, Resv::Normal).unwrap();
    xl.inode_mut(&mut tp, ino).unwrap()[60] ^= 1;
    xl.log_inode(&mut tp, ino).unwrap();
    drop(tp);
    assert!(matches!(xl.trans_alloc_blocks(4096, 1, Resv::Normal), Err(LogError::Shutdown(_))));
}

/// What an operation that frees space asks for does not grow with the size of the file: it must fit a full disk.
#[test]
fn freeing_needs_little() {
    let Some((f, sb)) = image() else { return };
    let mut xl = XLog::open(SimDev::new(f), sb.clone()).unwrap();
    let ino = mkfile(&mut xl, sb.rootino, "x");
    for n in [1u64, 1000, 30_000, 1_000_000] {
        let (u, i) = (resv::data_unmap(&xl, ino, n).unwrap(), resv::inactivate_blocks(&xl, ino, n).unwrap());
        assert!(u.max(i) < 64, "{n} extents: unmap asks {u}, inactivate {i} blocks");
    }
}

/// create on a disk whose free blocks are all isolated (no room for an inode chunk anywhere) while the AGFL is one
/// block short: the refill dirties the transaction, the answer is still NoSpace and not a shutdown.
#[test]
fn create_refused_after_an_agfl_refill() {
    let Some((f, sb)) = image() else { return };
    let (full, c) = prepare(&f, &sb, 0);
    let mut xl = reopen(&f, &sb, &full);
    // nothing free but isolated blocks of AG 0, enough for its floor, the pool and the reservation
    let mut held = raw_full(&mut xl, 3);
    held.extend(full.held.iter());
    let want = xl.ag_floor(0).unwrap() as u64 + resv::pool_blocks(&sb) + 200;
    let all = Full { ov: BTreeMap::new(), held };
    open_space(&mut xl, &all, Shape::Frag, Resv::Pool, want, true);
    assert!(xl.avail_blocks(Resv::Normal).unwrap() > resv::create(&xl, c.d1).unwrap());
    // the oldest AGFL block of AG 0 goes back to the free space
    let mut tp = xl.trans_alloc(1 << 17).unwrap();
    let d = sb.agb_daddr(0, 0);
    let (first, cnt) = {
        let b = xl.buf_get(&mut tp, d + 1, 1, BLFT_AGF).unwrap();
        let g = |o: usize| u32::from_be_bytes(b[o..o + 4].try_into().unwrap());
        let (first, cnt) = (g(40), g(48));
        b[40..44].copy_from_slice(&(first + 1).to_be_bytes());
        b[48..52].copy_from_slice(&(cnt - 1).to_be_bytes());
        (first, cnt)
    };
    assert!(cnt > 1 && first < 100);
    xl.log_buf(&mut tp, d + 1, 0, 512).unwrap();
    let mut s = [0u8; 512];
    xl.read_cached(d + 3, &mut s).unwrap();
    let o = 36 + first as usize * 4;
    let blk = u32::from_be_bytes(s[o..o + 4].try_into().unwrap());
    let mut a = Alloc::new(&mut xl, &mut tp);
    a.xl.lock_ag(a.tp, 0).unwrap();
    a.rmap_unmap(0, blk, 1, (-5i64) as u64, 0).unwrap();
    a.free_now(0, blk, 1).unwrap();
    drop(a);
    xl.trans_commit(tp).unwrap();
    let before = total(&mut xl).0;
    let r = create(&mut xl, c.d1, b"n", 0o100644, 0, 0, None, NOW);
    assert!(!xl.is_shutdown(), "shutdown: {r:?}");
    assert!(matches!(r, Err(LogError::NoSpace)), "{r:?}");
    assert_eq!(total(&mut xl).0, before);
    create(&mut xl, c.d1, b"n", 0o100644, 0, 0, None, NOW).unwrap_err();
    assert!(!xl.is_shutdown());
}

// ---- random work on a disk that stays full ----

/// Write what the simulated device holds over a copy of the image, for xfs_repair and a Linux mount.
fn write_out(xl: &XLog<SimDev>, out: &str) {
    let base = std::env::var("XFS_SPACE_IMG").unwrap();
    let _ = std::fs::remove_file(out);
    assert!(std::process::Command::new("cp").args(["--sparse=always", &base, out]).status().unwrap().success());
    let o = std::fs::OpenOptions::new().write(true).open(out).unwrap();
    for (d, s) in &xl.dev.ov {
        o.write_all_at(s, d * 512).unwrap();
    }
    o.sync_all().unwrap();
}

/// Take the free space of every AG down to `keep` blocks, the floors too.
fn raw_full(xl: &mut XLog<SimDev>, keep: u32) -> Vec<Extent> {
    let mut held = Vec::new();
    for ag in 0..xl.sb.agcount {
        loop {
            let free = xl.ag_free(ag).unwrap();
            if free <= keep {
                break;
            }
            let mut tp = xl.trans_alloc(1 << 17).unwrap();
            let mut a = Alloc::new(xl, &mut tp);
            a.xl.lock_ag(a.tp, ag).unwrap();
            let got = a.alloc_in_ag(ag, &Req { minlen: 1, maxlen: free - keep, near: None, exact: false, owner: Owner::None }).unwrap();
            drop(a);
            xl.trans_commit(tp).unwrap();
            match got {
                Some(e) => held.push(e),
                None => break,
            }
        }
    }
    held
}

/// Random namespace, attribute and data operations on a disk that is full all the time (the test takes back what the
/// operations free beyond a few blocks). Never a shutdown, NoSpace changes nothing, the promise is always given back,
/// and unlink, inactivate, truncate and attribute removal never answer NoSpace.
fn soak(seed: u64, iters: usize, shape: Shape) -> Option<String> {
    let (f, sb) = image()?;
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let (full, c) = prepare(&f, &sb, 0);
    let mut xl = reopen(&f, &sb, &full);
    // odd seeds: nearly nothing free above the floors (only the operations that free space run); even seeds: just
    // above the reserve pool, so that every kind runs and is refused in turn
    let (kind, phys) = if seed % 2 == 1 { (Resv::Pool, true) } else { (Resv::Normal, false) };
    let (_, gag, given) = open_pieces(&mut xl, &full, shape, kind, 60 + (seed * 37) % 200, phys);
    let mut more = Vec::new();
    let (mut ok, mut refused) = (0u64, 0u64);
    if seed % 3 == 0 {
        // a disk with less free than the floors (made by something that has none): freeing must work still
        more = raw_full(&mut xl, 48);
    }
    // the file `build` left on the unlinked list goes first
    if let Err(e) = inactivate(&mut xl, c.victim) {
        return Some(format!("seed {seed} {shape:?}: inactivate on the full disk: {e:?}"));
    }
    let dirs = [c.d1, c.d2];
    let mut names: Vec<(usize, String, u64)> = c.spare.iter().map(|(n, i)| (1, n.clone(), *i)).collect();
    let mut seq = 0usize;
    let data = [c.big, c.f1, c.f2];
    for it in 0..iters {
        let (sum0, _) = total(&mut xl);
        let d = rng.below(2) as usize;
        seq += 1;
        let long = if rng.below(2) == 0 { format!("{seq:0>120}") } else { format!("s{seq}") };
        let kind = rng.below(12);
        let mut must = false;
        let pick = if names.is_empty() { None } else { Some(rng.below(names.len() as u64) as usize) };
        let file = data[rng.below(3) as usize];
        let (what, r): (String, Result<()>) = match kind {
            0 | 1 | 2 => (format!("create in {d}"), create(&mut xl, dirs[d], long.as_bytes(), 0o100644, 0, 0, None, NOW).map(|i| names.push((d, long.clone(), i)))),
            3 => (format!("link in {d}"), link(&mut xl, dirs[d], long.as_bytes(), c.f1, NOW).map(|_| names.push((d, long.clone(), c.f1)))),
            4 | 5 => match pick {
                Some(p) => {
                    let (pd, n, ino) = names.swap_remove(p);
                    must = true;
                    let r = unlink(&mut xl, dirs[pd], n.as_bytes(), NOW).and_then(|(_, last)| if last { inactivate(&mut xl, ino) } else { Ok(()) });
                    (format!("unlink {n} ino {ino}"), r)
                }
                None => continue,
            },
            6 => match pick {
                Some(p) => {
                    let (pd, n, ino) = names[p].clone();
                    let r = rename(&mut xl, dirs[pd], n.as_bytes(), dirs[d], long.as_bytes(), false, NOW);
                    if r.is_ok() {
                        names[p] = (d, long.clone(), ino);
                    }
                    ("rename".into(), r)
                }
                None => continue,
            },
            7 => match pick {
                Some(p) if names[p].2 != c.f1 => {
                    let n = rng.below(9000) as usize;
                    (format!("attr set {n}"), attr_set(&mut xl, names[p].2, 0, b"user.r", &vec![1u8; n], SetMode::Any, NOW))
                }
                _ => continue,
            },
            8 => match pick {
                Some(p) => {
                    let r = attr_remove(&mut xl, names[p].2, 0, b"user.r", NOW);
                    must = true;
                    ("attr remove".into(), if matches!(r, Err(LogError::NotFound)) { Ok(()) } else { r })
                }
                None => continue,
            },
            9 => {
                let (o, l) = (rng.below(4000), 1 + rng.below(30));
                (format!("map {o} {l}"), data_map_op(&mut xl, file, o, l))
            }
            10 => {
                let (o, l) = (rng.below(4000), 1 + rng.below(6));
                (format!("convert {o} {l}"), data_convert_op(&mut xl, file, o, l))
            }
            _ => {
                let (o, l) = (rng.below(4000), 1 + rng.below(40));
                must = true;
                (format!("punch {o} {l}"), data_unmap_op(&mut xl, file, o, l))
            }
        };
        if xl.is_shutdown() {
            return Some(format!("seed {seed} {shape:?} op {it} {what}: SHUTDOWN {:?}", r.err()));
        }
        match r {
            Ok(()) => ok += 1,
            Err(LogError::NoSpace) => {
                refused += 1;
                if must {
                    let a = (xl.avail_blocks(Resv::Pool).unwrap(), xl.avail_blocks(Resv::Normal).unwrap());
                    return Some(format!("seed {seed} {shape:?} op {it} {what}: NoSpace from an operation that frees space, avail {a:?}"));
                }
                if total(&mut xl).0 != sum0 {
                    return Some(format!("seed {seed} {shape:?} op {it} {what}: NoSpace but the free space changed"));
                }
            }
            Err(LogError::Unsupported(_)) => {}
            Err(e) => return Some(format!("seed {seed} {shape:?} op {it} {what}: {e:?}")),
        }
        if xl.reserved_blocks() != 0 {
            return Some(format!("seed {seed} {shape:?} op {it} {what}: promise left behind"));
        }
    }
    let end = (xl.avail_blocks(Resv::Pool).unwrap(), xl.avail_blocks(Resv::Normal).unwrap());
    xl.unmount().unwrap();
    if let Ok(dir) = std::env::var("XFS_SPACE_OUT") {
        write_out(&xl, &format!("{dir}/full-seed{seed}-{shape:?}.img"));
        let mut dev = SimDev::new(image()?.0);
        dev.ov = xl.dev.ov.clone();
        let mut xl = XLog::open(dev, sb.clone()).unwrap();
        release(&mut xl, &more, u32::MAX, &[]);
        release(&mut xl, &full.held, gag, &given);
        xl.unmount().unwrap();
        write_out(&xl, &format!("{dir}/done-seed{seed}-{shape:?}.img"));
    }
    eprintln!("soak seed {seed} {shape:?}: {ok} ok, {refused} nospace, avail at the end {end:?}");
    None
}

#[test]
fn full_disk_soak() {
    if image().is_none() {
        return;
    }
    let n: u64 = std::env::var("SOAK_SEEDS").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
    let it: usize = std::env::var("SOAK_OPS").ok().and_then(|v| v.parse().ok()).unwrap_or(600);
    let jobs: Vec<(u64, Shape)> = (1..=n).flat_map(|s| ALL.map(|sh| (s, sh))).collect();
    let bad: Vec<String> = std::thread::scope(|sc| {
        let hs: Vec<_> = jobs.iter().map(|&(s, sh)| sc.spawn(move || soak(s, it, sh))).collect();
        hs.into_iter().filter_map(|h| h.join().unwrap_or_else(|_| Some("panicked".into()))).collect()
    });
    assert!(bad.is_empty(), "{} of {} runs failed:\n{}", bad.len(), jobs.len(), bad.join("\n"));
}
