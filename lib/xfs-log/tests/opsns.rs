//! Host tests of the name operations (lane xfsw6, src/ops_ns.rs). Need a V5 image without parent pointers
//! (XFS_NS_IMG, default ~/xfsimg/dg.img made by tests/xfs/dirimg.sh); skip loudly without one. Nothing is ever
//! written to the base image: the writer works on an in-memory overlay, crash images are private sparse copies
//! under a scratch directory that is removed afterwards. The Linux side (mount of an image FILE, xfs_repair, the
//! same script and tree) is tests/xfs/xfsns-test.sh.
use std::fs::File;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::RwLock;
use xfs_core::inode::S_IFIFO;
use xfs_log::ops_ns::*;
use xfs_log::ops_ns::{link, rename, rmdir, unlink};
use xfs_log::*;

mod common;
use common::nsmodel::*;
use common::sim::*;

/// Tests with a deliberately broken variant take the write side: the break is process wide.
static GATE: RwLock<()> = RwLock::new(());

fn base() -> Option<String> {
    let p = std::env::var("XFS_NS_IMG").unwrap_or_else(|_| format!("{}/xfsimg/dg.img", std::env::var("HOME").unwrap_or_default()));
    if std::path::Path::new(&p).exists() {
        Some(p)
    } else {
        eprintln!("SKIP: no image {} (set XFS_NS_IMG)", p);
        None
    }
}
fn dir() -> String {
    // one directory per test (a thread of the harness is named after its test)
    format!("{}/xfsns-test-{}-{}", std::env::temp_dir().display(), std::process::id(), std::thread::current().name().unwrap_or("t").replace("::", "_"))
}
fn scratch(name: &str) -> String {
    let d = dir();
    std::fs::create_dir_all(&d).unwrap();
    format!("{}/{}", d, name)
}
fn cleanup() {
    let _ = std::fs::remove_dir_all(dir());
}
fn open_xl(img: &str) -> (XLog<SimDev>, u64) {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let root = sb.rootino;
    let mut xl = XLog::open(SimDev::new(f), sb).expect("open log");
    let w = mkdir(&mut xl, &CFG, root, b"w", 0o755, &CR, None, nowk(0)).expect("mkdir /w");
    (xl, w)
}

fn script_lines() -> Vec<String> {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/ns-script.txt")).unwrap().lines().map(String::from).collect()
}

/// Run the script; every line must give the errno of the OURS column (`=> LINUX/OURS`). Returns how many lines ran.
fn run_script(xl: &mut XLog<SimDev>, w: u64) -> usize {
    let mut n = 0;
    for (step, line) in script_lines().iter().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') || l == "dump" {
            continue;
        }
        let l = l.strip_prefix("R:").unwrap_or(l);
        if let Some(a) = l.strip_prefix("setnlink ") {
            let w2: Vec<&str> = a.split_whitespace().collect();
            let ino = resolve(xl, w, w2[0]).unwrap();
            let mut tp = xl.trans_alloc(8192).unwrap();
            xl.inode_mut(&mut tp, ino).unwrap()[16..20].copy_from_slice(&w2[1].parse::<u32>().unwrap().to_be_bytes());
            xl.log_inode(&mut tp, ino).unwrap();
            xl.trans_commit(tp).unwrap();
            continue;
        }
        let want = expect_of(l).1;
        let got = match exec(xl, w, step as u64 + 1, l) {
            Ok(()) => "OK".to_string(),
            Err(e) => errname(&e).to_string(),
        };
        assert_eq!(got, want, "script line {}: {}", step + 1, l);
        n += 1;
    }
    n
}

#[test]
fn errno_table_and_refusals_before_dirty() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let (mut xl, w) = open_xl(&b);
    let n = run_script(&mut xl, w);
    assert!(n > 150, "only {} script lines ran", n);
    reclaim_unlinked(&mut xl).unwrap();
    xl.unmount().unwrap();
    eprintln!("errno table: {} lines", n);
}

#[test]
fn read_only_and_features_refuse_everything_before_dirty() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let (mut xl, w) = open_xl(&b);
    let f = create_file(&mut xl, &CFG, w, b"f", 0o644, &CR, None, nowk(1)).unwrap();
    let ro = NsCfg { read_only: true };
    let before = (xl.dev.journal.len(), xl.cil_len(), xl.ail_len());
    let now = nowk(2);
    let errs: Vec<LogError> = vec![
        create_file(&mut xl, &ro, w, b"x", 0o644, &CR, None, now).unwrap_err(),
        mkdir(&mut xl, &ro, w, b"x", 0o755, &CR, None, now).unwrap_err(),
        mknod(&mut xl, &ro, w, b"x", S_IFIFO | 0o644, (0, 0), &CR, now).unwrap_err(),
        symlink(&mut xl, &ro, w, b"x", b"t", &CR, now).unwrap_err(),
        tmpfile(&mut xl, &ro, w, 0o600, &CR, now).unwrap_err(),
        link(&mut xl, &ro, w, b"x", f, now).unwrap_err(),
        unlink(&mut xl, &ro, w, b"f", now).unwrap_err(),
        rmdir(&mut xl, &ro, w, b"f", now).unwrap_err(),
        rename(&mut xl, &ro, w, b"f", w, b"g", 0, now).unwrap_err(),
        setattr(&mut xl, &ro, f, &SetAttr { mode: Some(0o600), ..Default::default() }, now).unwrap_err(),
        xattr_set(&mut xl, &ro, f, b"user.a", b"v", 0, now).unwrap_err(),
        xattr_remove(&mut xl, &ro, f, b"user.a", now).unwrap_err(),
        acl_set(&mut xl, &ro, f, false, None, now).unwrap_err(),
        release(&mut xl, &ro, f).unwrap_err(),
    ];
    for e in &errs {
        assert_eq!(errno(e), 30, "{:?}", e);
    }
    assert_eq!(before, (xl.dev.journal.len(), xl.cil_len(), xl.ail_len()));
    // a volume with parent pointers: EOPNOTSUPP
    let pp = format!("{}/xfsimg/xs.img", std::env::var("HOME").unwrap_or_default());
    if std::path::Path::new(&pp).exists() {
        let f2 = File::open(&pp).unwrap();
        let sb = open_sb(&f2);
        if sb.features_incompat & xfs_core::feature::INCOMPAT_PARENT != 0 {
            let root = sb.rootino;
            let mut x2 = XLog::open(SimDev::new(f2), sb).unwrap();
            let b2 = (x2.dev.journal.len(), x2.cil_len());
            for e in [mkdir(&mut x2, &CFG, root, b"w", 0o755, &CR, None, now).unwrap_err(), create_file(&mut x2, &CFG, root, b"w", 0o644, &CR, None, now).unwrap_err()] {
                assert_eq!(errno(&e), 95);
            }
            assert_eq!(b2, (x2.dev.journal.len(), x2.cil_len()));
        }
    }
}

#[test]
fn acl_disk_format_is_linux() {
    // the value Linux wrote for u::rw-,u:1000:rw-,g::r--,g:50:r--,m::rw-,o::r-- (xfs_db dump)
    let want: Vec<u8> = [
        "00000006", "00000001ffffffff00060000", "00000002000003e800060000", "00000004ffffffff00040000", "000000080000003200040000", "00000010ffffffff00060000", "00000020ffffffff00040000",
    ]
    .iter()
    .flat_map(|h| (0..h.len() / 2).map(move |i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap()))
    .collect();
    let acl = parse_acl("u::rw-,u:1000:rw-,g::r--,g:50:r--,m::rw-,o::r--");
    assert_eq!(acl_to_disk(&acl), want);
    assert_eq!(acl_from_disk(&want).unwrap(), acl);
    assert!(acl_from_disk(&want[..want.len() - 1]).is_err());
}

#[test]
fn random_workloads_end_in_the_model_state() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let mut n = 0;
    for seed in 1..=8u64 {
        let cfg = Cfgw { ops: 120, scen: (seed % 3 == 0) as u32, unmount: true };
        let r = workload(&b, seed, &cfg);
        let img = scratch(&format!("final{}.img", seed));
        let o = copy_sparse(&b, &img);
        apply_journal(&o, &r.journal);
        let t = walk(&o, None, "w").unwrap_or_else(|e| panic!("seed {}: {}", seed, e));
        // everything released and unmounted: the last model state, and exactly base + reachable allocated
        assert_eq!(t.hash(), *r.hashes.last().unwrap(), "seed {}", seed);
        let want: std::collections::BTreeSet<u64> = r.base.iter().chain(t.reach().iter()).copied().collect();
        assert_eq!(t.alloc, want, "seed {}: leaked or lost inodes", seed);
        let _ = std::fs::remove_file(&img);
        n += 1;
    }
    cleanup();
    eprintln!("{} random workloads", n);
}

/// A crash after every journal event: our replay alone (unlinked inodes may still be there), and our replay plus
/// the reclaim of the unlinked lists (nothing may be left).
fn crash_matrix(b: &str, seed: u64, ops: usize, scen: u32, step: usize) -> usize {
    let r = workload(b, seed, &Cfgw { ops, scen, unmount: false });
    let total = r.journal.len();
    let img = scratch(&format!("c{}.img", seed));
    let out = scratch(&format!("r{}.img", seed));
    let mut cuts = 0;
    let mut k = 0;
    while k <= total {
        crash_img(b, &r, &img, k, (k % 3) as u32, 1000 + k as u64);
        let acked = acked_at(&r, k);
        let f = File::open(&img).unwrap();
        // 1. in-memory replay only
        let rec = recover(&Raw(&f), &open_sb(&f)).unwrap_or_else(|e| panic!("seed {} k {}: replay {:?}", seed, k, e));
        let t = walk(&f, Some(std::rc::Rc::new(rec)), "w").unwrap_or_else(|e| panic!("seed {} k {} replay tree: {}", seed, k, e));
        check_state(&t, &r, acked, false).unwrap_or_else(|e| panic!("seed {} k {}/{} (replay): {}", seed, k, total, e));
        // 2. replay written home, unlinked lists reclaimed by us, unmounted
        recover_and_reclaim(&img, &out).unwrap_or_else(|e| panic!("seed {} k {} reclaim: {}", seed, k, e));
        let f2 = File::open(&out).unwrap();
        let t2 = walk(&f2, None, "w").unwrap_or_else(|e| panic!("seed {} k {} reclaimed tree: {}", seed, k, e));
        check_state(&t2, &r, acked, true).unwrap_or_else(|e| panic!("seed {} k {}/{} (reclaim): {}", seed, k, total, e));
        cuts += 1;
        k += step;
    }
    let _ = std::fs::remove_file(&img);
    let _ = std::fs::remove_file(&out);
    cuts
}

#[test]
fn crash_at_every_log_write() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let mut cuts = 0;
    for seed in [11u64, 12] {
        cuts += crash_matrix(&b, seed, 160, 0, 1);
    }
    // a directory past the block form, sampled
    cuts += crash_matrix(&b, 13, 330, 1, 5);
    cleanup();
    eprintln!("{} crash cuts", cuts);
    assert!(cuts > 150, "{} cuts", cuts);
}

fn expect_panic<F: FnOnce()>(f: F) -> bool {
    std::panic::set_hook(Box::new(|_| {}));
    let r = catch_unwind(AssertUnwindSafe(f));
    let _ = std::panic::take_hook();
    r.is_err()
}

#[test]
fn negative_control_unlinked_list_skipped() {
    let _g = GATE.write().unwrap();
    let Some(b) = base() else { return };
    let leaked = |brk: u32| -> usize {
        set_ns_break(brk);
        let (mut xl, w) = open_xl(&b);
        let f = create_file(&mut xl, &CFG, w, b"f", 0o644, &CR, None, nowk(1)).unwrap();
        let (_, last) = unlink(&mut xl, &CFG, w, b"f", nowk(2)).unwrap();
        assert!(last);
        let _ = f;
        xl.log_force().unwrap();
        let img = scratch("neg1.img");
        let o = copy_sparse(&b, &img);
        apply_journal(&o, &xl.dev.journal);
        let out = scratch("neg1r.img");
        recover_and_reclaim(&img, &out).unwrap();
        let t = walk(&File::open(&out).unwrap(), None, "w").unwrap();
        set_ns_break(0);
        let base_alloc = {
            let fs = xfs_core::read::Fs::open(View { f: File::open(&b).unwrap(), rec: None }).unwrap();
            let mut s = std::collections::BTreeSet::new();
            for ag in 0..open_sb(&o).agcount {
                s.extend(fs.allocated_inodes(ag).unwrap());
            }
            s
        };
        t.alloc.difference(&base_alloc).filter(|i| !t.reach().contains(i)).count()
    };
    assert_eq!(leaked(0), 0, "the unbroken writer leaks");
    assert_eq!(leaked(NS_BREAK_SKIP_UNLINKED), 1, "the negative control must leak the inode (the test would catch a missing unlinked list)");
    // and the random workload dies on it (release finds the inode off the list)
    set_ns_break(NS_BREAK_SKIP_UNLINKED);
    let died = expect_panic(|| {
        workload(&b, 5, &Cfgw { ops: 120, scen: 0, unmount: true });
    });
    set_ns_break(0);
    assert!(died, "the workload did not notice the missing unlinked list");
    cleanup();
}

#[test]
fn negative_control_refusal_after_dirty() {
    let _g = GATE.write().unwrap();
    let Some(b) = base() else { return };
    let run = |brk: u32| -> bool {
        set_ns_break(brk);
        let r = expect_panic(|| {
            let (mut xl, w) = open_xl(&b);
            exec(&mut xl, w, 1, "mkdir /d").unwrap();
            let d = resolve(&xl, w, "/d").unwrap();
            let mut tp = xl.trans_alloc(8192).unwrap();
            xl.inode_mut(&mut tp, d).unwrap()[16..20].copy_from_slice(&MAXLINK.to_be_bytes());
            xl.log_inode(&mut tp, d).unwrap();
            xl.trans_commit(tp).unwrap();
            let e = exec(&mut xl, w, 2, "mkdir /d/x").unwrap_err();
            assert_eq!(errno(&e), 31);
        });
        set_ns_break(0);
        r
    };
    assert!(!run(0), "EMLINK is refused cleanly");
    assert!(run(NS_BREAK_LATE_REFUSAL), "the test must see a refusal that dirtied the log");
}

#[test]
fn full_disk() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let (mut xl, w) = open_xl(&b);
    for l in ["mkdir /d", "create /d/a", "create /d/b", "mkdir /d/sub", "create /d/sub/x", "symlink /d/ln t", "setxattr /d/a user.k v", "setxattr /d/a user.big @9000", "create /big"] {
        exec(&mut xl, w, 1, l).unwrap_or_else(|e| panic!("{}: {:?}", l, e));
    }
    let big = resolve(&xl, w, "/big").unwrap();
    let pool = xfs_log::resv::pool_blocks(&xl.sb);
    let free = fill_fs(&mut xl, big, 0, pool + 5);
    eprintln!("full disk: {} blocks left", free);
    // creating things: ENOSPC and nothing dirty (exec asserts the second); never anything else
    for (i, l) in ["create /d/n1", "mkdir /d/n2", "symlinkn /d/n3 900", "symlink /d/n4 t", "mknod /d/n5 p", "tmplink /d/n6", "link /d/a /d/n7", "setxattr /d/a user.k2 @9000"].iter().enumerate() {
        let r = exec(&mut xl, w, 10 + i as u64, l);
        match r {
            Ok(()) => {}
            Err(e) => assert_eq!(errname(&e), "ENOSPC", "{}", l),
        }
    }
    // giving space back must work on a full disk (the reserve pool)
    for (i, l) in ["unlink /d/b", "removexattr /d/a user.big", "rmdir /d/sub/../sub", "rename /d/a /d/a2", "unlink /d/ln"].iter().enumerate() {
        let r = exec(&mut xl, w, 30 + i as u64, l);
        if l.starts_with("rmdir") {
            assert_eq!(r.map_err(|e| errname(&e)), Err("ENOTEMPTY"));
        } else if l.starts_with("rename") {
            // a new name can need a directory block (as for Linux): ENOSPC is an answer, nothing dirty
            if let Err(e) = r {
                assert_eq!(errname(&e), "ENOSPC");
            }
        } else {
            r.unwrap_or_else(|e| panic!("{} on a full disk: {:?}", l, e));
        }
    }
    exec(&mut xl, w, 40, "unlink /d/sub/x").unwrap();
    exec(&mut xl, w, 41, "rmdir /d/sub").unwrap();
    reclaim_unlinked(&mut xl).expect("reclaim on a full disk");
    // free the big file: creating works again
    exec(&mut xl, w, 50, "unlink /big").unwrap();
    reclaim_unlinked(&mut xl).unwrap();
    exec(&mut xl, w, 51, "create /d/after").unwrap();
    exec(&mut xl, w, 52, "symlinkn /d/after2 900").unwrap();
    xl.unmount().unwrap();
}

/// What a mounted server reads between a change and its way home: the target of a new link (in the inode and in
/// a block) and whether an inode number is in use, before anything was written to the device.
#[test]
fn links_and_inode_numbers_are_read_from_the_log() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let (mut xl, w) = open_xl(&b);
    let writes = xl.dev.journal.len();
    for (i, len) in [1usize, 40, 336, 337, 600, 1023].into_iter().enumerate() {
        let t: Vec<u8> = (0..len).map(|k| b'a' + (k % 26) as u8).collect();
        let name = format!("l{i}");
        let ino = symlink(&mut xl, &CFG, w, name.as_bytes(), &t, &CR, nowk(1)).unwrap();
        assert_eq!(xfs_log::ops_ns::readlink(&xl, ino).unwrap(), t, "target of {len} bytes");
        assert!(inode_allocated(&xl, ino).unwrap());
    }
    assert_eq!(errno(&xfs_log::ops_ns::readlink(&xl, w).unwrap_err()), 22);
    // enough files for a new inode chunk, then all of them gone again
    let inos: Vec<u64> = (0..200).map(|i| create_file(&mut xl, &CFG, w, format!("f{i}").as_bytes(), 0o644, &CR, None, nowk(2)).unwrap()).collect();
    assert!(inos.iter().all(|&i| inode_allocated(&xl, i).unwrap()));
    for (i, &ino) in inos.iter().enumerate() {
        assert_eq!(unlink(&mut xl, &CFG, w, format!("f{i}").as_bytes(), nowk(3)).unwrap(), (ino, true));
        assert!(inode_allocated(&xl, ino).unwrap(), "an unlinked inode stays in use until it is released");
        release(&mut xl, &CFG, ino).unwrap();
        assert!(!inode_allocated(&xl, ino).unwrap());
    }
    assert!(!inode_allocated(&xl, u64::MAX >> 1).unwrap());
    eprintln!("log-view reads after {} device writes", xl.dev.journal.len() - writes);
}

/// Every step committed to disk, then a crash at every write event in all three ways of losing cached writes: a
/// rename that replaces (a file, an open file, one of several links, a directory from another parent), attributes
/// from short form to leaf to remote values and back, ACLs and chmod, remote symlinks and their inactivation.
#[test]
fn crash_directed() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let (mut xl, w) = open_xl(&b);
    xl.log_force().unwrap();
    let img = scratch("cd.img");
    let out = scratch("cdr.img");
    let snap = |xl: &XLog<SimDev>| {
        let o = copy_sparse(&b, &img);
        apply_journal(&o, &xl.dev.journal);
        let rec = recover(&Raw(&o), &open_sb(&o)).unwrap();
        walk(&o, Some(std::rc::Rc::new(rec)), "w").unwrap()
    };
    let base_alloc = {
        let f = File::open(&b).unwrap();
        let fs = xfs_core::read::Fs::open(View { f: f.try_clone().unwrap(), rec: None }).unwrap();
        (0..open_sb(&f).agcount).flat_map(|ag| fs.allocated_inodes(ag).unwrap()).collect::<std::collections::BTreeSet<u64>>()
    };
    let t = snap(&xl);
    let first = xl.dev.journal.len();
    let mut r = Run { journal: vec![], hashes: vec![t.hash()], acks: vec![(first, 0)], base: base_alloc, ever: t.alloc.clone() };
    let script = [
        "mkdir /a", "mkdir /b", "create /a/f", "create /b/g", "link /b/g /b/g2", "create /b/h",
        "rename /a/f /b/g", "rename /b/g /b/h", "rename /b/h /b/g2", "reclaim",
        "mkdir /a/d", "mkdir /a/d/in", "mkdir /b/e", "rename /a/d /b/e", "rename /b/e/in /a/in", "reclaim",
        "symlinkn /a/s 1000", "symlinkn /a/s2 900", "rename /a/s /a/s2", "unlink /a/s2", "reclaim", "symlinkn /a/s3 330",
        "create /x", "setxattr /x user.a @30", "setxattr /x user.b @200", "setxattr /x user.c @1500", "setxattr /x user.d @9000",
        "setxattr /x user.c @7000", "setxattr /x user.d @20", "setxattr /x user.a @6000 replace", "removexattr /x user.c", "removexattr /x user.a",
        "removexattr /x user.b", "removexattr /x user.d", "setxattr /x user.z @20000", "unlink /x", "reclaim",
        "setdacl /a u::rwx,u:7:rwx,g::r-x,m::rwx,o::r-x", "tmplink /a/t 640", "create /a/c 640", "mkdir /a/m 750", "setacl /a/c u::rw-,g::r--,o::---",
        "setacl /a/t u::rw-,u:9:rwx,g::r--,m::rwx,o::---",
    ];
    for (i, l) in script.iter().enumerate() {
        exec(&mut xl, w, i as u64 + 1, l).unwrap_or_else(|e| panic!("{}: {:?}", l, e));
        xl.log_force().unwrap();
        if i % 5 == 4 {
            xl.ail_push_all().unwrap();
        }
        let t = snap(&xl);
        r.ever.extend(t.alloc.iter());
        r.hashes.push(t.hash());
        r.acks.push((xl.dev.journal.len(), r.hashes.len() - 1));
    }
    r.journal = xl.dev.journal.clone();
    let mut cuts = 0;
    for k in first..=r.journal.len() {
        for mode in 0..3u32 {
            crash_img(&b, &r, &img, k, mode, 7 + k as u64 * 3 + mode as u64);
            let acked = acked_at(&r, k);
            let f = File::open(&img).unwrap();
            let rec = recover(&Raw(&f), &open_sb(&f)).unwrap_or_else(|e| panic!("k {} mode {}: replay {:?}", k, mode, e));
            let t = walk(&f, Some(std::rc::Rc::new(rec)), "w").unwrap_or_else(|e| panic!("k {} mode {}: tree {}", k, mode, e));
            check_state(&t, &r, acked, false).unwrap_or_else(|e| panic!("k {} mode {} (replay): {}", k, mode, e));
            recover_and_reclaim(&img, &out).unwrap_or_else(|e| panic!("k {} mode {} reclaim: {}", k, mode, e));
            let t = walk(&File::open(&out).unwrap(), None, "w").unwrap_or_else(|e| panic!("k {} mode {}: reclaimed tree {}", k, mode, e));
            check_state(&t, &r, acked, true).unwrap_or_else(|e| panic!("k {} mode {} (reclaim): {}", k, mode, e));
            cuts += 1;
        }
    }
    cleanup();
    eprintln!("{} directed crash cuts, {} steps", cuts, script.len());
    assert!(cuts > 200, "{} cuts", cuts);
}

fn poke(xl: &mut XLog<SimDev>, ino: u64, f: impl FnOnce(&mut [u8])) {
    let mut tp = xl.trans_alloc(8192).unwrap();
    f(xl.inode_mut(&mut tp, ino).unwrap());
    xl.log_inode(&mut tp, ino).unwrap();
    xl.trans_commit(tp).unwrap();
}

/// Contents no sane writer leaves: refused with an error, the log untouched, no panic and no endless loop.
#[test]
fn damaged_metadata_is_refused_before_dirty() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let (mut xl, w) = open_xl(&b);
    for l in ["mkdir /a", "mkdir /a/b", "mkdir /a/b/c", "mkdir /m", "create /f", "create /g", "mkdir /acl", "create /acl/f"] {
        exec(&mut xl, w, 1, l).unwrap();
    }
    let id = |xl: &XLog<SimDev>, p: &str| resolve(xl, w, p).unwrap();
    // an ACL attribute written raw (trusted.): cut short, wrong count, no entries, permission bits, order
    let d = id(&xl, "/acl");
    let one = |tag: u32, perm: u16| [tag.to_be_bytes().to_vec(), vec![0xff; 4], perm.to_be_bytes().to_vec(), vec![0, 0]].concat();
    let good = [one(1, 7), one(4, 5), one(0x20, 5)].concat();
    let raws = [vec![], vec![0], vec![0, 0, 0], vec![0; 4], vec![0xff; 4], [vec![0, 0, 0, 4], good.clone()].concat(), [vec![0, 0, 0, 3], one(1, 0xffff), one(4, 5), one(0x20, 5)].concat(), [vec![0, 0, 0, 2], one(0x20, 5), one(1, 7)].concat()];
    for raw in raws {
        for n in ["trusted.SGI_ACL_DEFAULT", "trusted.SGI_ACL_FILE"] {
            xattr_set(&mut xl, &CFG, d, n.as_bytes(), &raw, 0, nowk(2)).unwrap();
        }
        for l in ["create /acl/x", "mkdir /acl/x", "tmpdrop /acl", "chmod /acl 0700"] {
            assert_eq!(errname(&exec(&mut xl, w, 3, l).unwrap_err()), "EUCLEAN", "{} with {:?}", l, raw);
        }
        assert_eq!(errno(&xattr_get(&xl, d, b"system.posix_acl_default").unwrap_err()), 117);
    }
    exec(&mut xl, w, 4, "setdacl /acl -").unwrap();
    exec(&mut xl, w, 4, "setacl /acl -").unwrap();
    exec(&mut xl, w, 4, "create /acl/x").unwrap();
    // an entry's inode with no links, or of another type than the entry says
    let f = id(&xl, "/f");
    poke(&mut xl, f, |ip| ip[16..20].fill(0));
    for l in ["unlink /f", "rename /f /f2", "rename /g /f"] {
        assert_eq!(errname(&exec(&mut xl, w, 5, l).unwrap_err()), "EUCLEAN", "{}", l);
    }
    poke(&mut xl, f, |ip| ip[16..20].copy_from_slice(&1u32.to_be_bytes()));
    poke(&mut xl, f, |ip| ip[2..4].copy_from_slice(&(S_IFIFO | 0o644).to_be_bytes()));
    assert_eq!(errname(&exec(&mut xl, w, 6, "unlink /f").unwrap_err()), "EUCLEAN");
    // ".." that goes round: the search for the root ends
    let (a, c) = (id(&xl, "/a"), id(&xl, "/a/b/c"));
    poke(&mut xl, a, |ip| ip[178..182].copy_from_slice(&(c as u32).to_be_bytes()));
    assert_eq!(errname(&exec(&mut xl, w, 7, "rename /m /a/b/c/m").unwrap_err()), "EUCLEAN");
    assert!(!xl.is_shutdown());
}

/// An inode without the bigtime flag on a filesystem that has the feature (upgraded later): every change of a time
/// converts all of them. Sync, noatime, nodump, nodefrag and project rules as measured on Linux.
#[test]
fn old_time_format_and_inherited_flags() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let (mut xl, w) = open_xl(&b);
    assert!(xl.sb.features_incompat & xfs_core::feature::INCOMPAT_BIGTIME != 0);
    for l in ["create /f", "create /g", "mkdir /d", "mkdir /p", "create /p/f", "mknod /p/q p", "create /o", "mknod /oq p", "symlink /ol x"] {
        exec(&mut xl, w, 1, l).unwrap();
    }
    let ts = |ip: &[u8], o: usize| {
        let big = u64::from_be_bytes(ip[120..128].try_into().unwrap()) & xfs_core::inode::DIFLAG2_BIGTIME != 0;
        let t = xfs_core::inode::Timestamp::decode(u64::from_be_bytes(ip[o..o + 8].try_into().unwrap()), big);
        (big, t.sec, t.nsec)
    };
    for (n, l) in [("/f", "chmod /f 0600"), ("/g", "setxattr /g user.a v")] {
        let i = resolve(&xl, w, n).unwrap();
        poke(&mut xl, i, |ip| {
            ip[127] &= !(xfs_core::inode::DIFLAG2_BIGTIME as u8);
            for (k, o) in [32usize, 40, 48, 144].into_iter().enumerate() {
                let t = xfs_core::inode::Timestamp { sec: -100 + k as i64, nsec: 9 };
                ip[o..o + 8].copy_from_slice(&t.encode(false).to_be_bytes());
            }
        });
        exec(&mut xl, w, 9, l).unwrap();
        let ip = xl.inode_view(i).unwrap();
        let now = nowk(9);
        assert_eq!([ts(&ip, 32), ts(&ip, 40), ts(&ip, 48), ts(&ip, 144)], [(true, -100, 9), (true, -99, 9), (true, now.0, now.1), (true, -97, 9)], "{}", l);
    }
    let fl = |xl: &XLog<SimDev>, p: &str| {
        let ip = xl.inode_view(resolve(xl, w, p).unwrap()).unwrap();
        u16::from_be_bytes([ip[90], ip[91]])
    };
    let want = 1 << 5 | 1 << 6 | 1 << 7 | 1 << 13 | 1 << 14;
    let d = resolve(&xl, w, "/d").unwrap();
    poke(&mut xl, d, |ip| ip[90..92].copy_from_slice(&(want | 1u16 << 10).to_be_bytes()));
    for l in ["create /d/f", "mkdir /d/d", "mknod /d/p p", "symlink /d/l x"] {
        exec(&mut xl, w, 10, l).unwrap();
    }
    assert_eq!([fl(&xl, "/d/f"), fl(&xl, "/d/d"), fl(&xl, "/d/p"), fl(&xl, "/d/l")], [want, want, 0, 0]);
    // a project directory takes (and renames within itself) only its own project, and nodes without one
    let p = resolve(&xl, w, "/p").unwrap();
    poke(&mut xl, p, |ip| {
        ip[20..22].copy_from_slice(&7u16.to_be_bytes());
        ip[90..92].copy_from_slice(&(1u16 << 9).to_be_bytes());
    });
    for (l, e) in [("rename /p/f /p/f2", 18), ("rename /o /p/o", 18), ("rename /ol /p/ol", 18), ("link /o /p/o", 18), ("link /oq /p/oq2", 0), ("rename /oq /p/oq", 0), ("rename /p/q /p/q2", 0), ("create /p/n", 0), ("rename /p/n /p/n2", 0)] {
        assert_eq!(exec(&mut xl, w, 11, l).map_or_else(|e| errno(&e), |_| 0), e, "{}", l);
    }
}

/// The disk is full and the directory (or the attribute fork) has to grow: every operation that adds a name, with the
/// directory one entry before each growth step (short form to block, to leaf, the next data block), at free-block
/// counts around its reservation. Success, or ENOSPC with nothing dirty; both must be seen, and every success must have grown
/// it. Then, with the disk filled below the floors of the AGs, everything that gives space back works.
#[test]
fn full_disk_growth() {
    let _g = GATE.read().unwrap();
    let Some(b) = base() else { return };
    let blocks = |xl: &XLog<SimDev>, ino: u64| u64::from_be_bytes(xl.inode_view(ino).unwrap()[64..72].try_into().unwrap());
    let named: String = (0..40).map(|i| format!(",u:{}:rwx", 1000 + i)).collect();
    let mut cases = 0;
    for step in 1..=3 {
        let (mut xl, w) = open_xl(&b);
        for l in ["mkdir /d", "create /d/keep", "link /d/keep /d/keep2", "mkdir /d/sub", "create /d/gone", "mkdir /s", "create /s/f", "mkdir /s/dir", "create /s/x", "setxattr /s/x user.a @150", "create /s/y", "setxattr /s/y user.a @9000", "create /s/z", "setxattr /s/z user.a @9000", "symlinkn /s/l 1000", "mkdir /acl", "create /big"] {
            exec(&mut xl, w, 1, l).unwrap();
        }
        exec(&mut xl, w, 1, &format!("setdacl /acl u::rwx{},g::r-x,m::rwx,o::r-x", named)).unwrap();
        let d = resolve(&xl, w, "/d").unwrap();
        let (mut seen, mut i) = (0, 0);
        while seen < step {
            let before = blocks(&xl, d);
            exec(&mut xl, w, 1, &format!("link /s/f /d/{:0>100}", i)).unwrap();
            if blocks(&xl, d) != before {
                seen += 1;
                if seen == step {
                    exec(&mut xl, w, 1, &format!("unlink /d/{:0>100}", i)).unwrap();
                }
            }
            i += 1;
            assert!(i < 400, "the directory never grows");
        }
        let sb = xl.sb.clone();
        xl.unmount().unwrap();
        let ov = xl.dev.ov.clone();
        let reopen = || {
            let mut dev = SimDev::new(File::open(&b).unwrap());
            dev.ov = ov.clone();
            XLog::open(dev, sb.clone()).unwrap()
        };
        let pool = xfs_log::resv::pool_blocks(&sb);
        // (line, what must have grown)
        let ops = [
            ("create /d/~100", "/d"), ("mkdir /d/~100", "/d"), ("symlinkn /d/~100 900", "/d"), ("mknod /d/~100 p", "/d"), ("link /s/f /d/~100", "/d"), ("rename /s/f /d/~100", "/d"),
            ("rename /s/dir /d/~100", "/d"), ("rename /d/keep /d/~100", "/d"), ("tmplink /d/~100", "/d"), ("setxattr /s/x user.b @300", "/s/x"), ("setxattr /s/x user.c @9000", "/s/x"), ("create /acl/f", ""),
        ];
        for (l, grows) in ops {
            let (mut ok, mut full) = (0, 0);
            for left in (0..40).step_by(8).chain((40..180).step_by(5)) {
                let mut xl = reopen();
                let big = resolve(&xl, w, "/big").unwrap();
                fill_fs(&mut xl, big, 0, pool + left);
                let g = if grows.is_empty() { 0 } else { resolve(&xl, w, grows).unwrap() };
                let before = if g == 0 { 0 } else { blocks(&xl, g) };
                let r = if l.starts_with("tmplink") || l.contains("/acl/") {
                    // two steps: what the first one made goes again when the second is refused
                    let dp = resolve(&xl, w, if g == 0 { "/acl" } else { "/d" }).unwrap();
                    let n = [b'n'; 100];
                    let r = if g == 0 {
                        create_file(&mut xl, &CFG, dp, &n, 0o666, &CR, None, nowk(5)).map(|_| ())
                    } else {
                        tmpfile(&mut xl, &CFG, dp, 0o600, &CR, nowk(5)).and_then(|t| {
                            link_tmpfile(&mut xl, &CFG, dp, &n, t, nowk(5)).map_err(|e| {
                                release(&mut xl, &CFG, t).expect("release on a full disk");
                                e
                            })
                        })
                    };
                    if r.is_err() {
                        assert!(dir_lookup(&xl, dp, &n).unwrap().is_none(), "{}: the refused name is there", l);
                    }
                    assert_eq!(reclaim_unlinked(&mut xl).unwrap(), 0, "{}: an inode was left behind", l);
                    r
                } else {
                    exec(&mut xl, w, 5, l)
                };
                assert!(!xl.is_shutdown(), "{} with {} blocks", l, left);
                match r {
                    Ok(()) => {
                        ok += 1;
                        if g != 0 {
                            assert!(blocks(&xl, g) > before, "step {}: {} did not grow {}", step, l, grows);
                        }
                    }
                    Err(e) => {
                        assert_eq!(errname(&e), "ENOSPC", "{} with {} blocks", l, left);
                        full += 1;
                    }
                }
                cases += 1;
            }
            assert!(ok > 0 && full > 0, "step {}: {}: {} successes, {} ENOSPC", step, l, ok, full);
        }
        // below the floors
        for keep in [16, 30] {
            let mut xl = reopen();
            raw_full(&mut xl, keep);
            assert_eq!(xl.avail_blocks(Resv::Pool).unwrap(), 0);
            for l in ["unlink /d/gone", "unlink /d/keep2", "rmdir /d/sub", "removexattr /s/y user.a", "unlink /s/z", "unlink /s/l", "unlink /s/y", "reclaim"] {
                exec(&mut xl, w, 6, l).unwrap_or_else(|e| panic!("step {} keep {}: {}: {:?}", step, keep, l, e));
            }
            xl.unmount().unwrap();
        }
    }
    eprintln!("{} full-disk growth cases", cases);
}
