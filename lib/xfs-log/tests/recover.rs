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
use xfs_log::reflink::free_staging;
use xfs_log::*;

#[path = "common/sim.rs"]
mod sim;
use sim::*;
#[path = "common/datagen.rs"]
mod datagen;
use datagen::*;

type Ov = BTreeMap<u64, [u8; 512]>;

/// `end` takes volumes with shared blocks too; the mounts of the tests without them pass the plain gate.
const SHARED: rwgate::Allow = rwgate::Allow { parent: false, reflink: true };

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
    mount_with(base, sb, ov, rwgate::Allow::default())
}

fn mount_with(base: &File, sb: &Superblock, ov: Ov, allow: rwgate::Allow) -> std::result::Result<(XLog<SimDev>, Done), String> {
    let mut dev = SimDev::new(base.try_clone().unwrap());
    dev.ov = ov;
    match plan_with(&dev, &Limits::default(), allow).map_err(|r| r.message())? {
        Some(p) => p.run(dev).map_err(|e| format!("recovery: {e:?}")),
        None => {
            let sb2 = rwgate::rw_gate_with(&dev, allow).map_err(|r| r.message())?;
            assert_eq!(sb2.uuid, sb.uuid);
            let mut xl = XLog::open(dev, sb2).map_err(|e| format!("open: {e:?}"))?;
            // (as the server does: a recovery that was cut after it ended the old log leaves them)
            let staging = if allow.reflink { free_staging(&mut xl).map_err(|e| format!("staging: {e:?}"))? } else { 0 };
            Ok((xl, Done { staging, ..Done::default() }))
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
    rwgate::rw_gate_with(&xl.dev, SHARED).map_err(|r| r.message())?;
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

/// What Linux leaves of shared blocks when it stops: intents that change reference counts (each type, over many runs of blocks), reverse
/// mappings of shared blocks, and staging extents. This writer logs none of them, so they are put into the log here. Each volume is
/// recovered, the recovery is cut everywhere and recovered again: the files read the same, the trees agree, and the space is back.
#[test]
fn what_linux_leaves_of_shared_blocks() {
    use xfs_core::allocfmt::{rmap_pack, OWN_COW, REFC_COW};
    use xfs_log::items::{LI_CUI, LI_RUI};
    use xfs_log::space::*;
    use xfs_log::write::Key;
    let _g = alone();
    let Some((base, sb)) = image() else { return };
    set_recover_break(0);
    let agb_fsb = |ag: u32, b: u32| (ag as u64) << sb.agblklog | b as u64;
    let item = |ty: u16, id: u64, recs: &[Vec<u8>]| {
        let mut v = Vec::new();
        v.extend_from_slice(&ty.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&(recs.len() as u32).to_le_bytes());
        v.extend_from_slice(&id.to_le_bytes());
        recs.iter().for_each(|r| v.extend_from_slice(r));
        v
    };
    let mut again = 0;
    for case in ["dec", "inc", "last", "cow-alloc", "cow-free", "staging", "order"] {
        let mut xl = XLog::open(SimDev::new(base.try_clone().unwrap()), sb.clone()).unwrap();
        let mut io = DataIo::new(&xl);
        let bs = io.bs;
        let now = (1_700_000_000, 0);
        let i: Vec<u64> = (0..2).map(|n| xfs_log::ns::create(&mut xl, sb.rootino, format!("f{n}").as_bytes(), 0o100644, 0, 0, None, now).unwrap()).collect();
        let d = tagged(0, 1, 0, 60 * bs);
        io.write(&mut xl, i[0], 0, &d).unwrap();
        io.fsync(&mut xl, i[0], false).unwrap();
        // every other block has one mapping more
        for b in (0..60).step_by(2) {
            let o = (b * bs) as u64;
            io.clone_range(&mut xl, i[0], o, i[1], o, bs as u64).unwrap();
        }
        let want = disk_content(&xl, i[1]).unwrap();
        xl.log_force().unwrap();
        let free = free_blocks(&xl);
        let e = load_ro(&xl, i[0]).unwrap().0.exts[0];
        assert!(e.len >= 60);
        let (ag, at) = (sb.fsb_agno(e.fsb), sb.fsb_agbno(e.fsb));
        let id = xl.new_intent_id();
        let cu = |b: u32, n: u32, ty: u32| {
            let mut v = agb_fsb(ag, b).to_le_bytes().to_vec();
            v.extend_from_slice(&n.to_le_bytes());
            v.extend_from_slice(&ty.to_le_bytes());
            v
        };
        let mut tp = xl.trans_alloc_blocks(120_000, 200, Resv::Free).unwrap();
        let mut intents: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut a = Alloc::new(&mut xl, &mut tp);
        a.xl.lock_ag(a.tp, ag).unwrap();
        // the counts one off, and the intent that puts them right: 60 runs of one block
        let off = |a: &mut Alloc<SimDev>, up: bool| {
            for b in 0..60u32 {
                let have = 2 - b % 2;
                match (up, have) {
                    (true, n) => a.refc_set(ag, at + b, 1, n, n + 1).unwrap(),
                    (false, 2) => a.refc_set(ag, at + b, 1, 2, 1).unwrap(),
                    _ => {}
                }
            }
        };
        let get = |a: &mut Alloc<SimDev>, n: u32| {
            // (apart from each other: neighbours would be one record)
            let r = Req { minlen: n, maxlen: n, near: Some(at + 1000 * n), exact: true, owner: Owner::None };
            a.alloc_in_ag(ag, &r).unwrap().unwrap()
        };
        match case {
            "dec" => {
                off(&mut a, true);
                intents.push((id, item(LI_CUI, id, &[cu(at, 7, 2), cu(at + 7, 53, 2)])));
            }
            "inc" => {
                off(&mut a, false);
                let r: Vec<_> = (0..30).map(|b| cu(at + 2 * b, 1, 1)).collect();
                intents.push((id, item(LI_CUI, id, &r)));
            }
            // blocks that lose their last mapping are freed
            "last" => {
                let x = get(&mut a, 9);
                intents.push((id, item(LI_CUI, id, &[cu(x.agbno, 9, 2)])));
            }
            "cow-alloc" => {
                let x = get(&mut a, 9);
                a.rmap_map(ag, x.agbno, 9, OWN_COW, 0).unwrap();
                intents.push((id, item(LI_CUI, id, &[cu(x.agbno, 9, 3)])));
            }
            "cow-free" => {
                let x = get(&mut a, 9);
                a.refc_staging(x, true).unwrap();
                let id2 = a.xl.new_intent_id();
                let mut efi = agb_fsb(ag, x.agbno).to_le_bytes().to_vec();
                efi.extend_from_slice(&9u32.to_le_bytes());
                efi.extend_from_slice(&0u32.to_le_bytes());
                intents.push((id2, item(xfs_log::items::LI_EFI, id2, &[efi])));
                intents.push((id, item(LI_CUI, id, &[cu(x.agbno, 9, 4)])));
            }
            "staging" => {
                for n in [9, 1, 30] {
                    let x = get(&mut a, n);
                    a.rmap_map(ag, x.agbno, n, OWN_COW, 0).unwrap();
                    a.refc_staging(x, true).unwrap();
                }
            }
            // the count comes first in the log, but the blocks may be freed only without their reverse mapping
            _ => {
                let x = get(&mut a, 9);
                a.rmap_map_shared(ag, x.agbno, 9, i[1], rmap_pack(200, 0)).unwrap();
                intents.push((id, item(LI_CUI, id, &[cu(x.agbno, 9, 2)])));
                let id2 = a.xl.new_intent_id();
                let mut r = i[1].to_le_bytes().to_vec();
                r.extend_from_slice(&agb_fsb(ag, x.agbno).to_le_bytes());
                r.extend_from_slice(&200u64.to_le_bytes());
                r.extend_from_slice(&9u32.to_le_bytes());
                r.extend_from_slice(&4u32.to_le_bytes());
                intents.push((id2, item(LI_RUI, id2, &[r])));
            }
        }
        drop(a);
        let n = intents.len() as u32;
        for (id, v) in intents {
            xl.log_raw(&mut tp, Key::Intent(id), vec![v]).unwrap();
        }
        xl.trans_commit(tp).unwrap();
        xl.log_force().unwrap();
        let ov = xl.dev.ov.clone();
        drop(xl);
        // not without the option
        let e = mount(&base, &sb, ov.clone()).err().unwrap();
        println!("{case}: refused without the option: {e}");
        let check = |xl: &XLog<SimDev>, what: &str| {
            assert!(disk_content(xl, i[0]).unwrap() == d && disk_content(xl, i[1]).unwrap() == want, "{what}: contents");
            for ag in 0..sb.agcount {
                let v = AgView::read(&CacheDev(xl), &xl.sb, ag).unwrap();
                v.verify().unwrap_or_else(|e| panic!("{what}: AG {ag}: {e}"));
                assert!(v.refc.iter().all(|r| r.0 & REFC_COW == 0), "{what}: a staging extent is left");
            }
            assert_eq!(free_blocks(xl), free, "{what}: free blocks");
        };
        let (xl, done) = mount_with(&base, &sb, ov.clone(), SHARED).unwrap_or_else(|e| panic!("{case}: {e}"));
        check(&xl, case);
        assert_eq!(done.intents as u32, n, "{case}");
        assert_eq!(done.staging, match case { "cow-alloc" => 1, "staging" => 3, _ => 0 }, "{case}");
        let j = xl.dev.journal.clone();
        end(&base, xl, Some(case)).unwrap_or_else(|e| panic!("{case}: {e}"));
        let log = (sb.fsb_daddr(sb.logstart), sb.fsb_daddr(sb.logstart) + sb.logblocks as u64 * (bs as u64 / 512));
        for k in 0..=j.len() {
            for mode in 0..3u32 {
                let what = format!("{case}: the recovery cut at {k} of {} mode {mode}", j.len());
                let mut rng = Rng((k as u64 * 3 + mode as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
                let mut o2 = ov.clone();
                o2.extend(crash_ov(&j, k, mode, &mut rng, log, 8));
                let (xl, _) = mount_with(&base, &sb, o2, SHARED).unwrap_or_else(|e| panic!("{what}: {e}"));
                check(&xl, &what);
                again += 1;
                end(&base, xl, (again % 25 == 0).then_some("shared")).unwrap_or_else(|e| panic!("{what}: {e}"));
            }
        }
    }
    println!("shared blocks: {again} cut recoveries recovered");
}
