//! Recovery of a dirty log to the disk (src/recover.rs), on the host. A run of file operations is cut anywhere, recovered, and the
//! recovery itself is cut anywhere and recovered again: every file must read as one of the versions the first cut allows, the log
//! must be clean after the unmount, and `xfs_repair -n` (when installed) must find nothing. Two deliberate faults must be caught.
//! Needs XFS_DATA_IMG (tests/xfs/mkimg.sh xg), which is only read. tests/xfs/xfsrecover-test.sh runs it.
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use xfs_core::sb::Superblock;
use xfs_log::ops_data::*;
use xfs_log::ops_ns::{Creds, NsCfg};
use xfs_log::recover::*;
use xfs_log::*;

#[path = "common/sim.rs"]
mod sim;
use sim::*;
#[path = "common/datagen.rs"]
mod datagen;
use datagen::*;

type Ov = BTreeMap<u64, [u8; 512]>;

/// The faults are for the whole process: one test at a time.
static ONE: Mutex<()> = Mutex::new(());
fn alone() -> MutexGuard<'static, ()> {
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn image() -> Option<(File, Superblock)> {
    let Ok(p) = std::env::var("XFS_DATA_IMG") else {
        eprintln!("SKIP: XFS_DATA_IMG not set (run tests/xfs/xfsrecover-test.sh)");
        return None;
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    Some((f, sb))
}

fn env(name: &str, or: u64) -> u64 {
    std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(or)
}

/// Mount the volume `ov` over `base`: recover it when it is dirty, else open it.
fn mount(base: &File, sb: &Superblock, ov: Ov) -> std::result::Result<(XLog<SimDev>, Done), String> {
    let mut dev = SimDev::new(base.try_clone().unwrap());
    dev.ov = ov;
    match plan(&dev, &Limits::default()).map_err(|r| r.message())? {
        Some(p) => p.run(dev).map_err(|e| format!("recovery: {e:?}")),
        None => {
            let sb2 = rwgate::rw_gate(&dev).map_err(|r| r.message())?;
            assert_eq!(sb2.uuid, sb.uuid);
            XLog::open(dev, sb2).map(|x| (x, Done::default())).map_err(|e| format!("open: {e:?}"))
        }
    }
}

fn files(run: &Run, xl: &XLog<SimDev>, k: usize) -> std::result::Result<(), String> {
    for (f, ino) in run.inos.iter().enumerate() {
        let d = disk_content(xl, *ino).map_err(|e| format!("read f{f}: {e:?}"))?;
        verdict(run, f, k, d.len() as u64, &d)?;
    }
    Ok(())
}

/// The volume `ov` over `base` as an image file.
fn save(base: &File, ov: &Ov, p: &std::path::Path) {
    let src = format!("/proc/{}/fd/{}", std::process::id(), std::os::fd::AsRawFd::as_raw_fd(base));
    assert!(std::process::Command::new("cp").args(["--sparse=always", "--no-preserve=mode", &src]).arg(p).status().unwrap().success());
    let f = File::options().write(true).open(p).unwrap();
    for (d, s) in ov {
        f.write_all_at(s, d * 512).unwrap();
    }
}

/// End the mount; the disk it leaves is clean and passes the gate. `repair`: by xfs_repair's word too.
fn end(base: &File, mut xl: XLog<SimDev>, repair: Option<&str>) -> std::result::Result<(), String> {
    xl.unmount().map_err(|e| format!("unmount: {e:?}"))?;
    rwgate::rw_gate(&xl.dev).map_err(|r| r.message())?;
    let Some(name) = repair else { return Ok(()) };
    let p = std::env::temp_dir().join(format!("xfsrecover-{}-{name}.img", std::process::id()));
    save(base, &xl.dev.ov, &p);
    let r = match std::process::Command::new("xfs_repair").arg("-n").arg(&p).output() {
        Ok(r) if !r.status.success() => Err(format!("xfs_repair -n: {}", String::from_utf8_lossy(&r.stderr))),
        Ok(_) => Ok(()),
        Err(_) => {
            eprintln!("SKIP: no xfs_repair");
            Ok(())
        }
    };
    std::fs::remove_file(p).unwrap();
    r
}

#[derive(Default, Debug)]
struct Seen {
    cuts: usize,
    dirty: usize,
    with_intents: usize,
    unlinked: u32,
    again: usize,
    /// Recoveries without a transaction after them.
    counted: usize,
}

/// Cut `run` at every `stride`th event, recover, and cut each recovery `twice` times. The first failure ends it.
fn matrix(run: &Run, base: &File, sb: &Superblock, stride: usize, twice: usize, repair_every: usize, seen: &mut Seen) -> std::result::Result<(), String> {
    let mut k = run.setup_len + stride / 2;
    while k <= run.journal.len() {
        for mode in 0..3u32 {
            let mut rng = Rng((k as u64 * 3 + mode as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let ov = crash_ov(&run.journal, k, mode, &mut rng, run.log, 8);
            let at = |e: String| format!("cut {k} mode {mode}: {e}");
            seen.cuts += 1;
            let (xl, d) = mount(base, sb, ov.clone()).map_err(at)?;
            files(run, &xl, k).map_err(at)?;
            // an unmount without a change writes nothing: what the recovery left has to be right
            if xl.tx_count() == 0 {
                let (mut b, n) = ([0u8; 512], rwgate::live_counters(&xl).unwrap());
                xl.dev.read(0, &mut b).unwrap();
                let sb: Vec<u64> = b[128..152].chunks(8).map(|c| u64::from_be_bytes(c.try_into().unwrap())).collect();
                if sb != [n.0, n.1, n.2] {
                    return Err(at(format!("the superblock counts {sb:?}, the AG headers {n:?}")));
                }
                seen.counted += 1;
            }
            seen.dirty += (d.transactions != 0) as usize;
            seen.with_intents += (d.intents != 0) as usize;
            seen.unlinked += d.unlinked;
            let j = xl.dev.journal.clone();
            let name = format!("{k}-{mode}");
            end(base, xl, (seen.cuts % repair_every == 0).then_some(name.as_str())).map_err(at)?;
            for _ in 0..twice.min(j.len()) {
                let k2 = rng.below(j.len() as u64 + 1) as usize;
                let m2 = rng.below(3) as u32;
                let mut o2 = ov.clone();
                o2.extend(crash_ov(&j, k2, m2, &mut rng, run.log, 8));
                let at2 = |e: String| format!("cut {k} mode {mode}, the recovery cut at {k2} of {} mode {m2}: {e}", j.len());
                // for Linux (xfsrecover-test.sh --linux): the volume before it is recovered again
                if let (Ok(dir), true) = (std::env::var("XFS_RECOVER_KEEP"), seen.again % 40 == 0) {
                    save(base, &o2, &std::path::Path::new(&dir).join(format!("cut-{}.img", seen.again)));
                }
                let (xl, _) = mount(base, sb, o2).map_err(at2)?;
                files(run, &xl, k).map_err(at2)?;
                seen.again += 1;
                let name = format!("{k}-{mode}-{k2}");
                end(base, xl, (seen.again % repair_every == 0).then_some(name.as_str())).map_err(at2)?;
            }
        }
        k += stride;
    }
    Ok(())
}

#[test]
fn recovery_from_any_cut_of_the_run_and_of_itself() {
    let _g = alone();
    let Some((base, sb)) = image() else { return };
    set_recover_break(0);
    let mut seen = Seen::default();
    for seed in 1..=env("XFS_DATA_SEEDS", 4) {
        for (name, stride) in [("small", 3), ("steps", 5), ("btree", 41), ("full", 23)] {
            let run = run_shape(&base, &sb, seed, DBrk::default(), shape(name));
            assert!(run.err.is_none(), "{name} seed {seed}: {:?}", run.err);
            if let Err(e) = matrix(&run, &base, &sb, stride, 3, 25, &mut seen) {
                panic!("{name} seed {seed}: {e}");
            }
        }
    }
    println!("recovery: {seen:?}");
    assert!(seen.dirty > 0 && seen.with_intents > 0 && seen.again > 0 && seen.counted > 0, "the runs never needed what this tests: {seen:?}");
}

/// Both faults must be found; for the forgotten operations it takes xfs_repair.
#[test]
fn faults_are_caught() {
    let _g = alone();
    let Some((base, sb)) = image() else { return };
    let have = std::process::Command::new("xfs_repair").arg("-V").output().is_ok();
    for (brk, every) in [(RECOVER_BREAK_LOG_FIRST, usize::MAX), (RECOVER_BREAK_DROP_INTENTS, 1)] {
        if brk == RECOVER_BREAK_DROP_INTENTS && !have {
            eprintln!("SKIP: no xfs_repair");
            continue;
        }
        let mut caught = false;
        for seed in 1..=6 {
            let run = run_shape(&base, &sb, seed, DBrk::default(), STEPS);
            set_recover_break(brk);
            let twice = if brk == RECOVER_BREAK_LOG_FIRST { 8 } else { 0 };
            caught = matrix(&run, &base, &sb, 7, twice, every, &mut Seen::default()).is_err();
            set_recover_break(0);
            if caught {
                break;
            }
        }
        assert!(caught, "fault {brk} was not noticed");
    }
}

/// Files without a name when the machine stopped are gone after the recovery, and their space is back.
#[test]
fn unlinked_inodes_are_freed() {
    let _g = alone();
    let Some((base, sb)) = image() else { return };
    set_recover_break(0);
    let cfg = NsCfg { read_only: false };
    let cr = Creds { uid: 0, gid: 0, umask: 0 };
    let mut xl = XLog::open(SimDev::new(base.try_clone().unwrap()), sb.clone()).unwrap();
    let free = free_blocks(&xl);
    let mut io = DataIo::new(&xl);
    for i in 0..5u64 {
        let ino = ops_ns::tmpfile(&mut xl, &cfg, sb.rootino, 0o600, &cr, (1_700_000_000, 0)).unwrap();
        io.write(&mut xl, ino, 0, &vec![7u8; 4096 * (i as usize + 1)]).unwrap();
        io.fsync(&mut xl, ino, false).unwrap();
    }
    let ov = xl.dev.ov.clone();
    drop(xl);
    let (xl, d) = mount(&base, &sb, ov).unwrap();
    assert_eq!(d.unlinked, 5);
    // (inode chunks may stay allocated)
    assert!(free - free_blocks(&xl) <= 32, "{free} blocks were free, now {}", free_blocks(&xl));
    end(&base, xl, Some("unlinked")).unwrap();
}
