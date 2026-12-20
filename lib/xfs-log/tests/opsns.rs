//! Host tests of the name operations (lane xfsw6, src/ops_ns.rs). Need a V5 image without parent pointers
//! (XFS_NS_IMG, default ~/xfsimg/dg.img made by tests/xfs/dirimg.sh); skip loudly without one. Nothing is ever
//! written to the base image: the writer works on an in-memory overlay, crash images are private sparse copies
//! under a scratch directory that is removed afterwards. The Linux side (mount of an image FILE, xfs_repair, the
//! same script and tree) is tests/xfs/xfsns-test.sh.
use std::fs::File;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::RwLock;
use xfs_core::inode::{S_IFIFO, S_IFMT};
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
