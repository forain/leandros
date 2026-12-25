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
        if in_child(|| { unknown_commit(opts); 0 }) != 0 { bad.push(format!("unknown commit, \"{opts}\"")); }
        for at in [0, 3] { if in_child(|| { unmount_waits(opts, at); 0 }) != 0 { bad.push(format!("unmount at write {at}, \"{opts}\"")); } }
    }
    if in_child(|| { few_reads(); 0 }) != 0 { bad.push("SIT reads".into()); }
    assert!(bad.is_empty(), "{bad:?}");
}

/// A checkpoint on a volume whose SIT is not in the cache reads only the blocks of it that it needs, not all of them as a scan does.
fn few_reads() {
    use core::sync::atomic::Ordering::Relaxed;
    let tmp = Tmp::new();
    let (_disk, f, port) = mount_opts(tmp.mkfs_size("1G"), "");
    let mut sit_reads = |v: u8, scan: bool| {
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

/// The commit of an unlocked checkpoint lands but is reported as failed, and before that checkpoint has the lock again a synchronous
/// one runs. Then one more. A power cut at every write leaves a sound volume with everything that was promised.
fn unknown_commit(opts: &str) {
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
    *IN_GAP.lock().unwrap() = Some(Box::new(move || {
        change(&g, 3);
        assert!(write_checkpoint(&mut lock_vol(port).unwrap(), false));
        d.store(disk.written(), core::sync::atomic::Ordering::Relaxed);
    }));
    assert!(!unlocked(port), "the fault was not injected");
    let b = done.load(core::sync::atomic::Ordering::Relaxed);
    assert!(b != 0);
    let late = lock_vol(port).unwrap().dur.commit_unknown;
    change(&f, 4);
    f.sync_fs(true).unwrap();
    let c = disk.written();
    let (log, flushes) = disk.recorded();
    let (mut bad, mut n_cuts, mut ro, mut x) = (Vec::new(), 0, 0, 0x9E37_79B9u32);
    for n in 0..=log.len() {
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
            // Not this test's: without `lxcp` the next try writes over the pack of the one that may be on the disk, also where nothing
            // comes in between. A cut there leaves a volume that is mounted read-only, with everything that was promised.
            if r == 1 && opts.is_empty() && n < b { ro += 1; continue; }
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
    std::eprintln!("unknown commit \"{opts}\": {} writes, the second was done at {b}, the third at {c}; {ro} of {n_cuts} cuts read-only, {} bad: {:?}", log.len(), bad.len(), &bad[..bad.len().min(12)]);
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
