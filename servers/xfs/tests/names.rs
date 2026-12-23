//! The names of a read-write mount under load: many threads create, rename, link, remove, look up, list, open and sync on one
//! mount at once, through the trait calls the kernel makes.
//!
//! Needs an image that passes the read-write gate: XFS_RWGATE_DIR (tests/xfs/rwgateimg.sh, `ok.img`) or XFS_NAMES_IMG (`mkimg.sh
//! xg`). It is only read. Run by tests/xfs/xfsnames-test.sh; without an image the tests say SKIP.
use fscore::{sa, Cx, DirKind, DirSink, Entry, Errno, Fs, Gen, Ino, NewNode, RenameFlags, SetAttr, XattrNs, ENOENT, ESTALE};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use xfs_log::ops_ns::{set_ns_break, NS_BREAK_NO_ACL, NS_BREAK_NO_FREE, NS_BREAK_NO_FREE_ONCE};
use xfs_server::{get_tree_ex, host, Knobs};

fn image() -> Option<PathBuf> {
    let p = std::env::var("XFS_NAMES_IMG").map(PathBuf::from).or_else(|_| std::env::var("XFS_RWGATE_DIR").map(|d| PathBuf::from(d).join("ok.img")));
    if p.is_err() { eprintln!("SKIP: neither XFS_NAMES_IMG nor XFS_RWGATE_DIR set"); }
    p.ok()
}

struct Mnt { fs: Arc<dyn Fs>, dev: usize, img: PathBuf }

/// Held for reading by every test, for writing by those that turn on a fault (`set_ns_break` is for the whole process).
static FAULTS: RwLock<()> = RwLock::new(());
fn no_faults() -> std::sync::RwLockReadGuard<'static, ()> { FAULTS.read().unwrap_or_else(|e| e.into_inner()) }
struct Fault(#[allow(dead_code)] std::sync::RwLockWriteGuard<'static, ()>);
impl Fault {
    fn new() -> Fault { Fault(FAULTS.write().unwrap_or_else(|e| e.into_inner())) }
    fn set(&self, v: u32) { set_ns_break(v); }
}
impl Drop for Fault { fn drop(&mut self) { set_ns_break(0); } }

fn mount() -> Option<Mnt> {
    let img = image()?;
    let f = File::open(&img).unwrap();
    let mut k = Knobs { rw: true, n_rw_uuid: 1, ..Knobs::DEFAULT };
    f.read_exact_at(&mut k.rw_uuid[0], 32).unwrap();
    let dev = host::add_disk(f);
    let m = get_tree_ex(dev, false, k).unwrap_or_else(|e| panic!("mount: {e}"));
    assert!(!m.ro);
    Some(Mnt { fs: m.fs, dev, img })
}

/// A listing in pieces of `room` entries, as getdents makes it.
struct Sink { v: Vec<(Vec<u8>, u64, u64)>, room: usize }
impl DirSink for Sink {
    fn push(&mut self, name: &[u8], ino: Ino, _: DirKind, next: u64, _: Option<Entry>) -> bool {
        if self.v.len() >= self.room { return false; }
        self.v.push((name.to_vec(), ino.0, next));
        true
    }
}
fn piece(fs: &dyn Fs, dir: Ino, cookie: u64, room: usize) -> Vec<(Vec<u8>, u64, u64)> {
    let mut s = Sink { v: Vec::new(), room };
    fs.readdir(dir, cookie, false, &mut s).unwrap();
    s.v
}
fn list(fs: &dyn Fs, dir: Ino, room: usize) -> Vec<(Vec<u8>, u64)> {
    let (mut v, mut c) = (Vec::new(), 0);
    loop {
        let p = piece(fs, dir, c, room);
        let Some(l) = p.last() else { break };
        c = l.2;
        v.extend(p.into_iter().map(|x| (x.0, x.1)));
    }
    assert_eq!((v[0].0.as_slice(), v[0].1, v[1].0.as_slice()), (&b"."[..], dir.0, &b".."[..]));
    v.split_off(2)
}
fn tree(fs: &dyn Fs, dir: Ino, at: &str, out: &mut BTreeMap<String, (u64, u32, u32, u32)>) {
    for (n, i) in list(fs, dir, 77) {
        let p = format!("{at}/{}", String::from_utf8(n.clone()).unwrap());
        let e = fs.lookup(dir, &n, &Cx::root()).unwrap_or_else(|e| panic!("{p}: {}", e.0));
        assert_eq!(e.ino.0, i, "{p}");
        assert!(out.insert(p.clone(), (i, e.attr.uid, e.attr.mode, e.attr.nlink)).is_none(), "{p} is listed twice");
        if e.attr.is_dir() { tree(fs, e.ino, &p, out); }
    }
}

/// End the mount; what the disk then holds passes xfs_repair and reads back as the same tree.
fn end(m: Mnt) {
    let mut live = BTreeMap::new();
    tree(&*m.fs, m.fs.root(), "", &mut live);
    m.fs.shutdown();
    drop(m.fs);
    let out = std::env::temp_dir().join(format!("xfsnames-{}-{}.img", std::process::id(), m.dev));
    assert!(std::process::Command::new("cp").args(["--sparse=always", "--no-preserve=mode"]).arg(&m.img).arg(&out).status().unwrap().success());
    host::save(m.dev, &File::options().write(true).open(&out).unwrap()).unwrap();
    match std::process::Command::new("xfs_repair").arg("-n").arg(&out).output() {
        Ok(r) => assert!(r.status.success(), "xfs_repair -n {}:\n{}", out.display(), String::from_utf8_lossy(&r.stderr)),
        Err(_) => eprintln!("SKIP: no xfs_repair"),
    }
    let ro = get_tree_ex(host::add_disk(File::open(&out).unwrap()), true, Knobs::DEFAULT).unwrap();
    let mut disk = BTreeMap::new();
    tree(&*ro.fs, ro.fs.root(), "", &mut disk);
    assert!(live == disk, "the volume holds another tree than the mount showed");
    std::fs::remove_file(out).unwrap();
}

fn cx(uid: u32) -> Cx { Cx { fsuid: uid, ..Cx::root() } }
fn mkdir(fs: &dyn Fs, dir: Ino, name: &str) -> Ino { fs.create(dir, name.as_bytes(), NewNode::Dir, 0o755, &cx(0)).unwrap().ino }
fn touch(fs: &dyn Fs, dir: Ino, name: &str, uid: u32) -> Result<Entry, Errno> { fs.create(dir, name.as_bytes(), NewNode::Reg, 0o644, &cx(uid)) }

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
}

/// The owner of a file says which name it was made for, so every look at it can tell whether it is the right one.
#[test]
fn changes_lookups_lists_and_opens_at_once() {
    let _g = no_faults();
    let Some(m) = mount() else { return };
    let fs = &*m.fs;
    const CHANGERS: usize = 4;
    const FILES: usize = 24;
    const LARGE: usize = 1200;
    let rounds: usize = std::env::var("XFS_NAMES_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(2500);
    let root = fs.root();
    let dirs = [mkdir(fs, root, "a"), mkdir(fs, root, "b"), mkdir(fs, root, "large")];
    for d in 0..3 { for i in 0..40 { touch(fs, dirs[d], &format!("keep{i}"), 7).unwrap(); } }
    for i in 0..LARGE { touch(fs, dirs[2], &format!("many{i}"), 8).unwrap(); }
    let uid = |t: usize, k: usize| (1000 + t * 100 + k) as u32;
    let name = |t: usize, k: usize| format!("f{t}_{k}");
    let stop = AtomicBool::new(false);
    let (seen, held, stale) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    // on a busy machine the readers may hardly run in that time: the changes go on until they have seen enough
    let enough = || seen.load(Ordering::Relaxed) > 200 && held.load(Ordering::Relaxed) > 100;
    let enough = &enough;
    std::thread::scope(|s| {
        let changers: Vec<_> = (0..CHANGERS).map(|t| s.spawn(move || {
            // each thread changes its own names, so it knows what must work; the directories are everybody's
            let mut r = Rng(0x9e37 + t as u64);
            let mut at: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); FILES];
            for i in 0..rounds * 40 {
                if i >= rounds && enough() { break; }
                let k = r.next(FILES);
                let (n, d) = (name(t, k), r.next(3));
                let has: Vec<usize> = at[k].iter().copied().collect();
                match (has.len(), r.next(4)) {
                    (0, _) => { assert_eq!(touch(fs, dirs[d], &n, uid(t, k)).unwrap().attr.uid, uid(t, k)); at[k].insert(d); }
                    (_, 0) => { fs.unlink(dirs[has[0]], n.as_bytes(), false, &cx(0)).unwrap(); at[k].remove(&has[0]); }
                    (_, 1) if !at[k].contains(&d) => {
                        let e = fs.lookup(dirs[has[0]], n.as_bytes(), &cx(0)).unwrap();
                        assert!(fs.pin_inode(e.ino, e.gen).unwrap());
                        let e = fs.link(e.ino, dirs[d], n.as_bytes(), &cx(0));
                        fs.unpin_inode(e.as_ref().unwrap().ino);
                        assert_eq!(e.unwrap().attr.nlink as usize, has.len() + 1);
                        at[k].insert(d);
                    }
                    (1, 2) if has[0] != d => {
                        fs.rename(dirs[has[0]], n.as_bytes(), dirs[d], n.as_bytes(), RenameFlags(0), &cx(0)).unwrap();
                        at[k] = BTreeSet::from([d]);
                    }
                    (2.., _) => { for d in has { fs.unlink(dirs[d], n.as_bytes(), false, &cx(0)).unwrap(); } at[k].clear(); }
                    // a new file over the old name
                    _ => {
                        let tmp = format!("tmp{t}");
                        touch(fs, dirs[d], &tmp, uid(t, k)).unwrap();
                        fs.rename(dirs[d], tmp.as_bytes(), dirs[has[0]], n.as_bytes(), RenameFlags(0), &cx(0)).unwrap();
                    }
                }
                assert_eq!(host::sections(), 0);
            }
        })).collect();
        for w in 0..3u64 {
            let (stop, seen, held, stale) = (&stop, &seen, &held, &stale);
            s.spawn(move || {
                let mut r = Rng(0xabcd + w);
                while !stop.load(Ordering::Relaxed) {
                    let (t, k, d) = (r.next(CHANGERS), r.next(FILES), r.next(3));
                    // a name nobody touches is always there
                    let keep = format!("keep{}", r.next(40));
                    assert_eq!(fs.lookup(dirs[d], keep.as_bytes(), &cx(0)).map(|e| e.attr.uid).map_err(|e| e.0), Ok(7), "{keep}");
                    assert_eq!(fs.lookup(dirs[2], format!("many{}", r.next(LARGE)).as_bytes(), &cx(0)).map(|e| e.attr.uid).map_err(|e| e.0), Ok(8));
                    let e = match fs.lookup(dirs[d], name(t, k).as_bytes(), &cx(0)) {
                        Ok(e) => e,
                        Err(e) => { assert_eq!(e, ENOENT); continue; }
                    };
                    assert_eq!(e.attr.uid, uid(t, k), "the name leads to another file");
                    seen.fetch_add(1, Ordering::Relaxed);
                    // time for the file to go and its number to be given out again
                    if r.next(3) == 0 { std::thread::sleep(std::time::Duration::from_millis(r.next(20) as u64)); }
                    if r.next(2) == 0 {
                        // changes by number: with a pin the number cannot become another file
                        match fs.pin_inode(e.ino, e.gen) {
                            Ok(p) => {
                                assert!(p);
                                let a = fs.setattr(e.ino, &SetAttr { mask: sa::MODE, mode: 0o600 + r.next(8) as u32, ..SetAttr::default() }, &cx(0)).unwrap();
                                assert_eq!(a.uid, uid(t, k), "setattr on another file");
                                fs.xattr_set(e.ino, XattrNs::User, b"who", &uid(t, k).to_le_bytes(), 0).unwrap();
                                fs.unpin_inode(e.ino);
                            }
                            Err(x) => { assert_eq!(x, ESTALE); stale.fetch_add(1, Ordering::Relaxed); }
                        }
                    } else {
                        match fs.open_gen(e.ino, 0, Some(e.gen.0), &cx(0)) {
                            Ok((fh, _)) => {
                                for _ in 0..4 {
                                    assert_eq!(fs.getattr(e.ino).unwrap().uid, uid(t, k), "an open file became another one");
                                    std::thread::yield_now();
                                }
                                fs.release(e.ino, fh);
                                held.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(x) => { assert_eq!(x, ESTALE); stale.fetch_add(1, Ordering::Relaxed); }
                        }
                    }
                    assert_eq!(host::sections(), 0);
                }
            });
        }
        let stop = &stop;
        s.spawn(move || {
            let mut r = Rng(77);
            while !stop.load(Ordering::Relaxed) {
                for d in 0..3 {
                    let l = list(fs, dirs[d], 1 + r.next(200));
                    let names: BTreeSet<&[u8]> = l.iter().map(|x| x.0.as_slice()).collect();
                    // (a name made again behind the place the listing had reached can come twice, one that stays cannot)
                    let stay = |n: &[u8]| n.starts_with(b"keep") || n.starts_with(b"many");
                    assert_eq!(names.iter().filter(|n| stay(n)).count(), l.iter().filter(|x| stay(&x.0)).count(), "a name is listed twice");
                    for i in 0..40 { assert!(names.contains(format!("keep{i}").as_bytes()), "keep{i} is not listed"); }
                    if d == 2 { for i in 0..LARGE { assert!(names.contains(format!("many{i}").as_bytes()), "many{i} is not listed"); } }
                }
            }
        });
        s.spawn(move || {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                fs.sync_fs(n % 3 == 0).unwrap();
                n += 1;
                if n % 16 == 0 { fs.drop_block_caches(); }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        let r: Vec<_> = changers.into_iter().map(|h| h.join()).collect();
        stop.store(true, Ordering::Relaxed);
        for x in r { if let Err(p) = x { std::panic::resume_unwind(p); } }
    });
    let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
    eprintln!("found {} opened {} too late {}", n(&seen), n(&held), n(&stale));
    assert!(n(&seen) > 100 && n(&held) > 50);
    // nothing is open any more: every unlinked file can go
    m.fs.finish().unwrap();
    end(m);
}

/// `rm -r` of a directory that is large at first: every entry is met although the directory changes its form on the way.
#[test]
fn remove_what_is_listed() {
    let _g = no_faults();
    let Some(m) = mount() else { return };
    let fs = &*m.fs;
    let d = mkdir(fs, fs.root(), "d");
    const N: usize = 1500;
    for i in 0..N { touch(fs, d, &format!("entry{i}"), 1).unwrap(); }
    assert_eq!(list(fs, d, 33).len(), N);
    // places nobody gave out
    for c in [1 << 62 | 3, 1 << 62 | 0xffff_ffff_ffff, u64::MAX >> 1, 5 << 32 | 700, 9] { let _ = piece(fs, d, c, 10); }
    assert_eq!(piece(fs, d, 9 << 32 | (N as u64 + 1), 10).len(), 1, "an index of a listing that is gone counts the entries");
    let (mut c, mut gone) = (0, 0);
    loop {
        let p = piece(fs, d, c, 50);
        let Some(l) = p.last() else { break };
        c = l.2;
        for (n, _, _) in p {
            if n == b"." || n == b".." { continue; }
            match fs.unlink(d, &n, false, &cx(0)) { Ok(()) => gone += 1, Err(e) => assert_eq!(e, ENOENT) }
        }
    }
    assert_eq!(gone, N);
    fs.unlink(fs.root(), b"d", true, &cx(0)).unwrap();
    end(m);
}

/// A change made while the log is forced is in the log after the time an unsynced change may wait.
#[test]
fn a_change_beside_a_sync_reaches_the_log() {
    let _g = no_faults();
    let Some(m) = mount() else { return };
    let fs = &*m.fs;
    let f = touch(fs, fs.root(), "f", 1).unwrap();
    for i in 0..400u32 {
        let go = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| { go.wait(); fs.setattr(f.ino, &SetAttr { mask: sa::MODE, mode: i & 0o777, ..SetAttr::default() }, &cx(0)).unwrap(); });
            go.wait();
            fs.sync_fs(true).unwrap();
        });
        for _ in 0..8 { fs.sync_fs(false).unwrap(); }
        let w = host::writes(m.dev);
        fs.sync_fs(true).unwrap();
        assert_eq!(host::writes(m.dev), w, "round {i}: the change was left out of the log");
    }
    end(m);
}

/// An unlinked file lives as long as it is open, and its number is another file only for those who come later.
#[test]
fn unlinked_and_open() {
    let _g = no_faults();
    let Some(m) = mount() else { return };
    let fs = &*m.fs;
    let f = touch(fs, fs.root(), "f", 5).unwrap();
    let (fh, _) = fs.open_gen(f.ino, 0, Some(f.gen.0), &cx(0)).unwrap();
    fs.unlink(fs.root(), b"f", false, &cx(0)).unwrap();
    assert_eq!(fs.getattr(f.ino).unwrap().nlink, 0);
    assert_eq!(fs.finish().map_err(|e| e.0), Err(fscore::EBUSY.0));
    assert!(fs.pin_inode(f.ino, f.gen).unwrap());
    assert_eq!(host::sections(), 1);
    fs.release(f.ino, fh);
    assert_eq!(fs.getattr(f.ino).unwrap().uid, 5, "a pin holds it too");
    fs.unpin_inode(f.ino);
    assert_eq!(host::sections(), 0);
    assert_eq!(fs.pin_inode(f.ino, f.gen).map_err(|e| e.0), Err(ESTALE.0));
    assert_eq!(fs.open_gen(f.ino, 0, Some(f.gen.0), &cx(0)).map(|_| ()).map_err(|e| e.0), Err(ESTALE.0));
    assert_eq!(host::sections(), 0);
    let g = touch(fs, fs.root(), "g", 6).unwrap();
    if g.ino == f.ino { assert!(g.gen != f.gen && fs.pin_inode(f.ino, f.gen) == Err(ESTALE) && fs.pin_inode(g.ino, Gen(g.gen.0)) == Ok(true)); fs.unpin_inode(g.ino); }
    fs.finish().unwrap();
    end(m);
}

/// An unlinked inode that cannot be freed is not forgotten, whoever unlinked it.
#[test]
fn what_cannot_be_freed_is_tried_again() {
    let fault = Fault::new();
    let Some(m) = mount() else { return };
    let fs = &*m.fs;
    touch(fs, fs.root(), "f", 5).unwrap();
    fault.set(NS_BREAK_NO_FREE);
    fs.unlink(fs.root(), b"f", false, &cx(0)).unwrap();
    assert_eq!(fs.finish().map_err(|e| e.0), Err(fscore::EBUSY.0));
    fault.set(0);
    fs.finish().unwrap();
    // a creation that fails at its last step and cannot take the inode back
    for (name, node) in [("g", NewNode::Reg), ("h", NewNode::Dir)] {
        fault.set(NS_BREAK_NO_ACL);
        assert!(fs.create(fs.root(), name.as_bytes(), node, 0o755, &cx(0)).is_err());
        assert_eq!(fs.lookup(fs.root(), name.as_bytes(), &cx(0)).map(|_| ()).map_err(|e| e.0), Err(ENOENT.0));
        assert_eq!(fs.finish().map_err(|e| e.0), Err(fscore::EBUSY.0), "{name}: nobody knows of the inode");
        fault.set(0);
        fs.finish().unwrap();
    }
    assert_eq!(host::sections(), 0);
    end(m);
}

/// The log of a mount that ends with an unlinked inode left is not marked clean, and holds every change. One failure is not the end.
#[test]
fn an_inode_left_at_the_end_keeps_the_log_dirty() {
    let fault = Fault::new();
    for (brk, left) in [(0, false), (NS_BREAK_NO_FREE_ONCE, false), (NS_BREAK_NO_FREE, true)] {
        let Some(m) = mount() else { return };
        let f = touch(&*m.fs, m.fs.root(), "f", 5).unwrap();
        m.fs.open_gen(f.ino, 0, Some(f.gen.0), &cx(0)).unwrap();
        touch(&*m.fs, m.fs.root(), "g", 6).unwrap();
        m.fs.unlink(m.fs.root(), b"f", false, &cx(0)).unwrap();
        fault.set(brk);
        m.fs.shutdown();
        fault.set(0);
        assert_eq!(host::sections(), 0);
        drop(m.fs);
        let out = std::env::temp_dir().join(format!("xfsnames-{}-{}.img", std::process::id(), m.dev));
        assert!(std::process::Command::new("cp").args(["--sparse=always", "--no-preserve=mode"]).arg(&m.img).arg(&out).status().unwrap().success());
        host::save(m.dev, &File::options().write(true).open(&out).unwrap()).unwrap();
        let open = |k: Knobs| get_tree_ex(host::add_disk(File::open(&out).unwrap()), true, k);
        assert_eq!(open(Knobs { refuse_dirty: true, ..Knobs::DEFAULT }).is_err(), left);
        let ro = open(Knobs::DEFAULT).unwrap_or_else(|e| panic!("mount: {e}"));
        let names: Vec<_> = list(&*ro.fs, ro.fs.root(), 9).into_iter().map(|x| x.0).collect();
        assert!(names.contains(&b"g".to_vec()) && !names.contains(&b"f".to_vec()));
        std::fs::remove_file(out).unwrap();
    }
}

/// An extended attribute is changed only while owner, group and mode are what the caller's rights were checked with.
#[test]
fn an_attribute_needs_the_checked_owner() {
    let _g = no_faults();
    let Some(m) = mount() else { return };
    let fs = &*m.fs;
    let f = touch(fs, fs.root(), "f", 1).unwrap().ino;
    let now = || SetAttr::default().if_same(&fs.getattr(f).unwrap());
    let get = || { let mut v = Vec::new(); fs.xattr_get(f, XattrNs::User, b"who", &mut v).map(|_| v) };
    let set = |v: &[u8], seen: &SetAttr| fs.xattr_change(f, XattrNs::User, b"who", Some(v), 0, seen);
    let del = |seen: &SetAttr| fs.xattr_change(f, XattrNs::User, b"who", None, 0, seen);
    set(b"one", &now()).unwrap();
    for (mask, uid, gid, mode) in [(sa::UID, 2, 0, 0), (sa::GID, 0, 3, 0), (sa::MODE, 0, 0, 0o600)] {
        let old = now();
        fs.setattr(f, &SetAttr { mask, uid, gid, mode, ..SetAttr::default() }, &cx(0)).unwrap();
        let a = fs.getattr(f).unwrap();
        assert_eq!(set(b"two", &old), Err(Errno(11)));
        assert_eq!(del(&old), Err(Errno(11)));
        let b = fs.getattr(f).unwrap();
        assert_eq!((a.uid, a.gid, a.mode, a.ctime_ns), (b.uid, b.gid, b.mode, b.ctime_ns));
        assert_eq!(get().unwrap(), b"one");
    }
    set(b"two", &now()).unwrap();
    assert_eq!(get().unwrap(), b"two");
    del(&now()).unwrap();
    assert!(get().is_err());
    // without a state to compare, as before
    fs.xattr_set(f, XattrNs::User, b"who", b"three", 0).unwrap();
    fs.xattr_remove(f, XattrNs::User, b"who").unwrap();
    end(m);
}

/// An access ACL that takes set-gid takes it with the permission bits; one that is refused leaves the mode as it was.
#[test]
fn an_acl_takes_set_gid() {
    let _g = no_faults();
    let Some(m) = mount() else { return };
    let fs = &*m.fs;
    let f = touch(fs, fs.root(), "f", 1).unwrap().ino;
    let acl = |e: &[(u16, u16, u32)]| -> Vec<u8> {
        let mut v = 2u32.to_le_bytes().to_vec();
        for (t, p, id) in e { v.extend(t.to_le_bytes()); v.extend(p.to_le_bytes()); v.extend(id.to_le_bytes()); }
        v
    };
    const NO: u32 = u32::MAX;
    let good = acl(&[(1, 7, NO), (2, 5, 9), (4, 5, NO), (0x10, 5, NO), (0x20, 1, NO)]);
    let twice = acl(&[(1, 7, NO), (2, 5, 9), (2, 4, 9), (4, 5, NO), (0x10, 5, NO), (0x20, 1, NO)]);
    let set = |v: &[u8], more: u32| {
        let mut seen = SetAttr::default().if_same(&fs.getattr(f).unwrap());
        seen.mask |= more;
        fs.xattr_change(f, XattrNs::System, b"posix_acl_access", Some(v), 0, &seen)
    };
    let mode = || fs.getattr(f).unwrap().mode & 0o7777;
    let chmod = |mode: u32| fs.setattr(f, &SetAttr { mask: sa::MODE, mode, ..SetAttr::default() }, &cx(0)).unwrap();
    chmod(0o6755);
    assert!(set(&twice, sa::ACL_SGID).is_err());
    assert_eq!(mode(), 0o6755);
    set(&good, 0).unwrap();
    assert_eq!(mode(), 0o6751, "nobody asked for the bit");
    set(&good, sa::ACL_SGID).unwrap();
    assert_eq!(mode(), 0o4751);
    let mut v = Vec::new();
    fs.xattr_get(f, XattrNs::System, b"posix_acl_access", &mut v).unwrap();
    assert_eq!(v, good);
    end(m);
}

/// The comparison is part of the change: once a chown has returned, no attribute is set for the owner before it.
#[test]
fn a_chown_beside_an_attribute_change() {
    let _g = no_faults();
    let Some(m) = mount() else { return };
    let fs = &*m.fs;
    let f = touch(fs, fs.root(), "f", 1).unwrap().ino;
    let stop = AtomicBool::new(false);
    let (set, refused) = (AtomicU64::new(0), AtomicU64::new(0));
    let get = || { let mut v = Vec::new(); fs.xattr_get(f, XattrNs::User, b"who", &mut v).map(|_| v).unwrap_or_default() };
    std::thread::scope(|s| {
        for t in 0..2u32 {
            let (stop, set, refused) = (&stop, &set, &refused);
            s.spawn(move || {
                let mut n = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    let a = fs.getattr(f).unwrap();
                    n += 1;
                    let v: Vec<u8> = [a.uid, t, n].iter().flat_map(|x| x.to_le_bytes()).collect();
                    match fs.xattr_change(f, XattrNs::User, b"who", Some(&v), 0, &SetAttr::default().if_same(&a)) {
                        Ok(()) => { set.fetch_add(1, Ordering::Relaxed); }
                        Err(e) => { assert_eq!(e, Errno(11)); refused.fetch_add(1, Ordering::Relaxed); }
                    }
                }
            });
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for uid in 2..4000u32 {
                fs.setattr(f, &SetAttr { mask: sa::UID, uid, ..SetAttr::default() }, &cx(0)).unwrap();
                let first = get();
                for _ in 0..4 {
                    std::thread::yield_now();
                    let v = get();
                    if v != first { assert_eq!(u32::from_le_bytes(v[..4].try_into().unwrap()), uid, "set for an earlier owner"); }
                }
            }
        }));
        stop.store(true, Ordering::Relaxed);
        if let Err(p) = r { std::panic::resume_unwind(p); }
    });
    eprintln!("{} set, {} refused", set.load(Ordering::Relaxed), refused.load(Ordering::Relaxed));
    assert!(set.load(Ordering::Relaxed) > 0 && refused.load(Ordering::Relaxed) > 0, "the two never met");
    end(m);
}
