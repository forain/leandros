//! A checkpoint that writes without the volume's lock, and what may come between its phases: a synchronous checkpoint after a commit
//! whose outcome is not known, and an unmount after a failed read.
use super::*;
use crate::{checkpoint_mutex_held, cp_seq, durable, write_checkpoint, CpOut, CpWhy};

/// A checkpoint as `sync` makes it where the caller may sleep.
fn unlocked(port: u32) -> bool { checkpoint_mutex_held(cp_seq(port).unwrap(), port, None, CpWhy::Sync, &mut CpOut::default()).is_ok() }

const FILES: u8 = 5;
/// Every file gets two blocks of `v`, and there is a new one, `n<v>`.
fn change(f: &F2fsFs, v: u8) {
    for k in 0..FILES {
        let i = lk(f, f.root(), &format!("f{k}")).unwrap_or_else(|| mk(f, f.root(), &format!("f{k}"), false));
        let h = f.open(i, 2, &cx()).unwrap().0;
        let b = vec![v; 2 * BLOCK_SIZE];
        assert_eq!(f.write_file(i, h, 0, b.as_ptr(), b.len(), &cx()), Ok(b.len()));
        f.release(i, h);
    }
    mk(f, f.root(), &format!("n{v}"), false);
}
/// 0: the volume has all of the changes up to `v`, and maybe some of the later ones.
fn holds(f: &F2fsFs, v: u8) -> i32 {
    for n in 1..=v { if lk(f, f.root(), &format!("n{n}")).is_none() { std::eprintln!("n{n} is lost"); return 2; } }
    for k in 0..FILES {
        let Some(i) = lk(f, f.root(), &format!("f{k}")) else { return 3 };
        let b = read_all(f, i);
        if b.len() != 2 * BLOCK_SIZE || b.iter().any(|x| !(v..=4).contains(x)) { std::eprintln!("f{k}: {} bytes, {:?}, promised {v}", b.len(), b.first()); return 4; }
    }
    0
}

pub(super) fn run() {
    let mut bad = Vec::new();
    for opts in ["", "lxcp"] {
        for next in [Next::Locked, Next::Emergency, Next::Later] {
            if in_child(|| { unknown_commit(opts, next); 0 }) != 0 { bad.push(format!("unknown commit, then {next:?}, \"{opts}\"")); }
        }
        for at in [0, 3] { if in_child(|| { sync_waits(opts, at); 0 }) != 0 { bad.push(format!("sync at write {at}, \"{opts}\"")); } }
        if in_child(|| { sync_after_failure(opts); 0 }) != 0 { bad.push(format!("sync after a failed checkpoint, \"{opts}\"")); }
        for at in [0, 3] { if in_child(|| { unmount_waits(opts, at); 0 }) != 0 { bad.push(format!("unmount at write {at}, \"{opts}\"")); } }
    }
    for fault in [Fault::Write(0), Fault::Write(1), Fault::Commit] {
        if in_child(|| { failed_seal(fault); 0 }) != 0 { bad.push(format!("seal of a failed checkpoint, {fault:?}")); }
    }
    if in_child(|| { few_reads(); 0 }) != 0 { bad.push("SIT reads".into()); }
    for opts in ["", "lxcp"] { if in_child(|| { laps(opts); 0 }) != 0 { bad.push(format!("times of the first phase, \"{opts}\"")); } }
    assert!(bad.is_empty(), "{bad:?}");
}

/// A checkpoint on a volume whose SIT is not in the cache reads only the blocks of it that it needs, not all of them as a scan does.
fn few_reads() {
    use core::sync::atomic::Ordering::Relaxed;
    let tmp = Tmp::new();
    let (_disk, f, port) = mount_opts(tmp.mkfs_size("1G"), "");
    let sit_reads = |v: u8, scan: bool| {
        change(&f, v);
        let (sit, all) = {
            let mut m = lock_vol(port).unwrap();
            m.cache.drop_clean();
            (m.sb.sit_blkaddr as usize..m.sb.nat_blkaddr as usize, (m.sb.seg_cnt_main as usize).div_ceil(crate::SIT_PER_BLK))
        };
        SCAN_SIT.store(scan, Relaxed);
        *READS.lock().unwrap() = Some(Vec::new());
        assert!(unlocked(port));
        let r = READS.lock().unwrap().take().unwrap();
        SCAN_SIT.store(true, Relaxed);
        let n = r.iter().filter(|b| sit.contains(b)).count();
        std::eprintln!("checkpoint, scan {scan}: {} blocks read, {n} of them in the SIT, which has {all}", r.len());
        (n, all)
    };
    sit_reads(1, true);
    // (dirty SIT blocks stay in the cache)
    let (scan, _) = sit_reads(2, true);
    let (kept, all) = sit_reads(3, false);
    assert!(kept < all / 2 && kept < scan);
    assert!(SCANS.load(Relaxed) >= 2);
}

/// Every part of the first phase has its time, and the total is their sum. (The clock here goes on with every look at it, and there is
/// no CPU time.)
fn laps(opts: &str) {
    use core::sync::atomic::Ordering::Relaxed;
    let tmp = Tmp::new();
    let (disk, f, port) = mount_opts(tmp.mkfs(), opts);
    // (the checkpoint area is in front of the SIT)
    let sit = lock_vol(port).unwrap().sb.sit_blkaddr as usize * BLOCK_SIZE;
    let blocks = || crate::vfs_server::F2FS_CP1_BLOCKS.each_ref().map(|b| b.load(Relaxed));
    let mut max = [0; 6];
    for v in 1..4 {
        change(&f, v);
        for p in &crate::vfs_server::F2FS_CP1 { p[0][0].store(0, Relaxed); }
        disk.record();
        assert!(unlocked(port));
        let [n, most] = blocks();
        // Each block that was copied went to its place outside the checkpoint area, and nothing else did.
        let home = disk.recorded().0.iter().filter(|w| w.0 >= sit).count() as u64;
        assert!(n > 0 && n == home && most >= n, "{n}, on the disk {home}, {most}");
        let last = crate::vfs_server::F2FS_CP1.each_ref().map(|p| p[0][0].load(Relaxed));
        assert!(last.iter().all(|&ns| ns > 0), "{last:?}");
        assert_eq!(last[5], last[..5].iter().sum::<u64>());
        for (k, p) in crate::vfs_server::F2FS_CP1.iter().enumerate() {
            let m = p[0][1].load(Relaxed);
            assert!(m >= last[k] && m >= max[k]);
            max[k] = m;
        }
    }
}

/// Which checkpoint comes after the one whose commit is not known: a synchronous one before that one has the lock again, the same
/// without memory, or one after it has ended.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Next { Locked, Emergency, Later }

/// The commit of an unlocked checkpoint lands but is reported as failed, then `next` runs, then one more. A power cut at every write
/// leaves a sound volume that can be written, with everything that was promised.
fn unknown_commit(opts: &str, next: Next) {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_opts(tmp.mkfs(), opts);
    let dev = lock_vol(port).unwrap().dev;
    change(&f, 1);
    f.sync_fs(true).unwrap();
    change(&f, 2);
    let base = disk.image();
    disk.record();
    durable::test_faults(dev, false, 1);
    let done = std::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0));
    let (d, g) = (done.clone(), F2fsFs::new(port, false));
    let third = move || {
        change(&g, 3);
        let mut ms = lock_vol(port).unwrap();
        assert!(if next == Next::Emergency { durable::cp_emergency(&mut ms, false) } else { write_checkpoint(&mut ms, false) });
        d.store(disk.written(), core::sync::atomic::Ordering::Relaxed);
    };
    if next == Next::Later {
        assert!(!unlocked(port), "the fault was not injected");
        assert!(lock_vol(port).unwrap().dur.commit_unknown);
        third();
    } else {
        *IN_GAP.lock().unwrap() = Some(Box::new(third));
        assert!(!unlocked(port), "the fault was not injected");
    }
    let b = done.load(core::sync::atomic::Ordering::Relaxed);
    assert!(b != 0);
    let late = lock_vol(port).unwrap().dur.commit_unknown;
    change(&f, 4);
    f.sync_fs(true).unwrap();
    let c = disk.written();
    let (log, flushes) = disk.recorded();
    let (mut bad, mut n_cuts, mut x) = (Vec::new(), 0, 0x9E37_79B9u32);
    // (all of them pass for the others too; each takes a mount and an fsck)
    for n in (0..=log.len()).step_by(if next == Next::Locked { 1 } else { 4 }) {
        for some in 0..3 {
            let img = lxcptest::cut(&base, &log, &flushes, n, || match some { 0 => true, 1 => false, _ => { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x & 1 != 0 } });
            let v = if n >= c { 4 } else if n >= b { 3 } else { 1 };
            let out = tmp.0.join("after");
            let r = in_child(|| {
                let (disk, f, port) = mount_opts(img.clone(), opts);
                if lock_vol(port).unwrap().read_only { return if holds(&f, v) == 0 { 1 } else { 6 }; }
                let r = holds(&f, v);
                if r != 0 { return r; }
                mk(&f, f.root(), "later", false);
                if f.sync_fs(true).is_err() || !crate::unmount("/m", port) { return 5; }
                std::fs::write(&out, disk.image()).unwrap();
                0
            });
            n_cuts += 1;
            if r != 0 { bad.push((n, some, r)); continue; }
            let what = format!("\"{opts}\", cut {n}/{some}");
            let r = in_child(|| {
                if opts == "lxcp" { lxcptest::sound(&tmp, &img, &what); }
                tmp.fsck(&std::fs::read(&out).unwrap(), &what);
                0
            });
            if r != 0 { bad.push((n, some, r)); }
        }
    }
    let ro = bad.iter().filter(|b| b.2 == 1).count();
    std::eprintln!("unknown commit, then {next:?}, \"{opts}\": {} writes, the second was done at {b}, the third at {c}; {n_cuts} cuts, {} bad ({ro} read-only): {:?}", log.len(), bad.len(), &bad[..bad.len().min(12)]);
    assert!(bad.is_empty());
    assert!(!late, "a commit that was resolved long ago is unknown again");
}

/// A read fails while a checkpoint writes (at its write `at`), and the volume is unmounted: not before those writes have ended, for
/// they could land on the next mount.
fn unmount_waits(opts: &str, at: usize) {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_opts(tmp.mkfs(), opts);
    let dev = lock_vol(port).unwrap().dev;
    change(&f, 1);
    f.sync_fs(true).unwrap();
    change(&f, 2);
    let end = std::sync::Arc::new(std::sync::Mutex::new(None));
    let e = end.clone();
    *AT_WRITE.lock().unwrap() = Some((at, Box::new(move || {
        crate::io_err_mark(dev);
        let t = std::thread::spawn(move || { kernel_like(); crate::unmount("/m", port) });
        for _ in 0..300 { if t.is_finished() { break; } std::thread::sleep(std::time::Duration::from_millis(1)); }
        let early = t.is_finished();
        if early { crate::mount_with_opts(dev, "/m", 0, false, "").expect("mount"); disk.record(); }
        *e.lock().unwrap() = Some((t, early));
    })));
    let ok = unlocked(port);
    let (t, early) = end.lock().unwrap().take().unwrap();
    assert!(!early, "unmounted while a checkpoint wrote; {} of its blocks landed on the next mount, its result is {ok}", disk.written());
    assert!(!ok);
    assert!(t.join().unwrap());
    let r = after_crash(&disk.image(), |f| holds(f, 1));
    assert_eq!(r, 0);
}

/// A caller that may not sleep asks for a checkpoint while one writes (at its write `at`). It has the answer when that one is on the
/// disk, not before. (The threads of these tests are such callers.)
fn sync_waits(opts: &str, at: usize) {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_opts(tmp.mkfs(), opts);
    change(&f, 1);
    f.sync_fs(true).unwrap();
    change(&f, 2);
    let asked = std::sync::Arc::new(std::sync::Mutex::new(None));
    let a = asked.clone();
    *AT_WRITE.lock().unwrap() = Some((at, Box::new(move || {
        let t = std::thread::spawn(move || { kernel_like(); crate::checkpoint_unlocked(port, None, CpWhy::Sync) });
        for _ in 0..300 { if t.is_finished() { break; } std::thread::sleep(std::time::Duration::from_millis(1)); }
        *a.lock().unwrap() = Some((t.is_finished(), disk.image(), t));
    })));
    assert!(unlocked(port));
    let (early, img, t) = asked.lock().unwrap().take().unwrap();
    assert!(t.join().unwrap().is_ok());
    assert!(!early || after_crash(&img, |f| holds(f, 2)) == 0, "the sync was done before its data was on the disk");
    assert_eq!(after_crash(&disk.image(), |f| holds(f, 2)), 0);
}

/// The same between the writes of a checkpoint that failed and its last phase: what it could not write is still to be written.
fn sync_after_failure(opts: &str) {
    let tmp = Tmp::new();
    let (disk, f, port) = mount_opts(tmp.mkfs(), opts);
    change(&f, 1);
    f.sync_fs(true).unwrap();
    change(&f, 2);
    let img = std::sync::Arc::new(std::sync::Mutex::new(None));
    let i = img.clone();
    disk.writes_left.store(0, core::sync::atomic::Ordering::Relaxed);
    *IN_GAP.lock().unwrap() = Some(Box::new(move || {
        disk.writes_left.store(usize::MAX, core::sync::atomic::Ordering::Relaxed);
        let r = crate::checkpoint_unlocked(port, None, CpWhy::Sync);
        *i.lock().unwrap() = Some((r, disk.image()));
    }));
    assert!(!unlocked(port), "the fault was not injected");
    let (r, img) = img.lock().unwrap().take().unwrap();
    assert!(r.is_ok());
    assert_eq!(after_crash(&img, |f| holds(f, 2)), 0, "a sync that wrote nothing was a success");
}

/// What fails of a checkpoint: all writes after so many, or only the answer to its commit.
#[derive(Clone, Copy, Debug)]
enum Fault { Write(usize), Commit }

/// A checkpoint in Linux's form writes a block in place that the last fsync record has a CRC of, so it seals that record first. It
/// fails, and before it has the lock again a synchronous one does the same, and there is another such fsync. Then a last checkpoint.
/// Whatever is on the disk after a power cut, no fsync is lost.
fn failed_seal(fault: Fault) {
    use core::sync::atomic::Ordering::Relaxed;
    let tmp = Tmp::new();
    let (disk, f, port) = mount_opts(tmp.mkfs(), "lxcp");
    let dev = lock_vol(port).unwrap().dev;
    let i = mk(&f, f.root(), "db", false);
    let h = f.open(i, 2, &cx()).unwrap().0;
    let put = move |f: &F2fsFs, k: usize, b: u8| { let b = [b; BLOCK_SIZE]; assert_eq!(f.write_file(i, h, (k * BLOCK_SIZE) as u64, b.as_ptr(), b.len(), &cx()), Ok(b.len())); };
    // Block `k` is new in a record, and changed after it.
    let grow = move |f: &F2fsFs, k: usize| {
        let n = durable::RF_COUNT.load(Relaxed);
        put(f, k, b'A');
        f.fsync(i, h, false).unwrap();
        assert_eq!(durable::RF_COUNT.load(Relaxed), n + 1, "the fsync was no record");
        put(f, k, b'B');
        assert!(!lock_vol(port).unwrap().cache.unsealed.is_empty());
    };
    put(&f, 0, b'A');
    f.sync_fs(true).unwrap();
    grow(&f, 1);
    let base = disk.image();
    disk.record();
    match fault { Fault::Write(n) => disk.writes_left.store(n, Relaxed), Fault::Commit => durable::test_faults(dev, false, 1) }
    let second = std::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0));
    let (s, g) = (second.clone(), F2fsFs::new(port, false));
    *IN_GAP.lock().unwrap() = Some(Box::new(move || {
        disk.writes_left.store(usize::MAX, Relaxed);
        assert!(write_checkpoint(&mut lock_vol(port).unwrap(), false));
        grow(&g, 2);
        s.store(disk.written(), Relaxed);
    }));
    assert!(!unlocked(port), "the fault was not injected");
    let b = second.load(Relaxed);
    assert!(b != 0);
    f.sync_fs(true).unwrap();
    let (log, flushes) = disk.recorded();
    let (mut bad, mut n_cuts, mut x) = (Vec::new(), 0, 0x9E37_79B9u32);
    for n in 0..=log.len() {
        for some in 0..8 {
            let img = lxcptest::cut(&base, &log, &flushes, n, || match some { 0 => true, 1 => false, _ => { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x & 1 != 0 } });
            let blocks = if n >= b { 3 } else { 2 };
            let r = in_child(|| {
                let (_, f, port) = mount_opts(img.clone(), "lxcp");
                if lock_vol(port).unwrap().read_only { return 1; }
                let d = read_all(&f, lk(&f, f.root(), "db").unwrap());
                if d.len() < blocks * BLOCK_SIZE { return 2; }
                if d.chunks(BLOCK_SIZE).any(|c| !matches!(c[0], b'A' | b'B') || c.iter().any(|x| *x != c[0])) { return 3; }
                0
            });
            n_cuts += 1;
            if r != 0 { bad.push((n, some, r)); }
        }
    }
    std::eprintln!("failed seal, {fault:?}: {} writes, the second record was done at {b}; {n_cuts} cuts, {} bad: {:?}", log.len(), bad.len(), &bad[..bad.len().min(12)]);
    assert!(bad.is_empty());
}
