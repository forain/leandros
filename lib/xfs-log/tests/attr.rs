//! Attribute writer tests (lane xfsattr1) on an image made by tests/xfs/attrimg.sh. Nothing is written to the image: the
//! simulated device keeps the writes in memory. Needs XFS_ATTR_IMG (tests/xfs/xfsattr-test.sh sets it); skips loudly
//! otherwise. The Linux side of the proof is the crash matrix script.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_core::util::be64;
use xfs_log::*;

mod common;
#[path = "common/datagen.rs"]
#[allow(dead_code)]
mod datagen;
use common::sim;
use common::sim::*;

const NOW: (i64, u32) = (1_700_000_000, 5);

fn setup() -> Option<(XLog<SimDev>, Vec<u64>, usize)> {
    let p = match std::env::var("XFS_ATTR_IMG") {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: XFS_ATTR_IMG not set (run tests/xfs/xfsattr-test.sh)");
            return None;
        }
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    let bs = sb.blocksize as usize;
    let root = sb.rootino;
    let xl = XLog::open(SimDev::new(f), sb).unwrap();
    // regular files without attributes
    let free: Vec<u64> = (root + 1..root + 90)
        .filter(|&i| {
            xl.inode_view(i).map_or(false, |ip| ip[0] == b'I' && ip[1] == b'N' && ip[4] == 3 && ip[2] == 0x81 && ip[5] == 2) && attr_load(&xl, i).map_or(false, |c| c.form == AForm::None)
        })
        .collect();
    assert!(free.len() >= 4, "not enough clean files in the image");
    Some((xl, free, bs))
}

fn val(n: usize, s: u8) -> Vec<u8> {
    (0..n).map(|i| s.wrapping_add((i * 13 + i / 7) as u8)).collect()
}

#[test]
fn forms_convert_both_ways() {
    let Some((mut xl, f, bs)) = setup() else { return };
    let ino = f[0];
    attr_set(&mut xl, ino, NS_USER, b"a", b"1", SetMode::Any, NOW).unwrap();
    assert_eq!(attr_load(&xl, ino).unwrap().form, AForm::Sf);
    attr_set(&mut xl, ino, NS_ROOT, b"t", &val(200, 1), SetMode::Create, NOW).unwrap();
    attr_set(&mut xl, ino, NS_SECURE, b"s", b"", SetMode::Any, NOW).unwrap();
    assert_eq!(attr_load(&xl, ino).unwrap().form, AForm::Sf);
    // a value over 255 bytes forces the leaf
    let big = val(300, 2);
    attr_set(&mut xl, ino, NS_USER, b"big", &big, SetMode::Any, NOW).unwrap();
    let c = attr_load(&xl, ino).unwrap();
    assert_eq!(c.form, AForm::Leaf);
    assert_eq!(c.ents.len(), 4);
    // a remote value, the biggest one allowed
    let rem = val(65536, 3);
    attr_set(&mut xl, ino, NS_USER, b"rem", &rem, SetMode::Any, NOW).unwrap();
    let c = attr_load(&xl, ino).unwrap();
    assert!(c.ents.iter().any(|e| e.name == b"rem" && e.is_remote()));
    assert_eq!(attr_get(&xl, ino, NS_USER, b"rem").unwrap().unwrap(), rem);
    assert_eq!(attr_get(&xl, ino, NS_USER, b"big").unwrap().unwrap(), big);
    assert_eq!(attr_get(&xl, ino, NS_SECURE, b"s").unwrap().unwrap(), b"");
    assert_eq!(attr_get(&xl, ino, NS_ROOT, b"a").unwrap(), None);
    // replace the remote value by a smaller remote one, then by a local one
    attr_set(&mut xl, ino, NS_USER, b"rem", &val(bs * 3, 4), SetMode::Replace, NOW).unwrap();
    assert_eq!(attr_get(&xl, ino, NS_USER, b"rem").unwrap().unwrap(), val(bs * 3, 4));
    attr_set(&mut xl, ino, NS_USER, b"rem", b"tiny", SetMode::Replace, NOW).unwrap();
    // removal brings it back to the short form once the 300 byte value goes
    attr_remove(&mut xl, ino, NS_USER, b"big", NOW).unwrap();
    assert_eq!(attr_load(&xl, ino).unwrap().form, AForm::Sf);
    for (ns, n) in [(NS_USER, &b"a"[..]), (NS_ROOT, b"t"), (NS_SECURE, b"s"), (NS_USER, b"rem")] {
        attr_remove(&mut xl, ino, ns, n, NOW).unwrap();
    }
    let c = attr_load(&xl, ino).unwrap();
    assert_eq!((c.form, c.ents.len(), c.exts.len()), (AForm::None, 0, 0));
    let ip = xl.inode_view(ino).unwrap();
    assert_eq!(u64::from_be_bytes(ip[64..72].try_into().unwrap()), 0, "di_nblocks after the fork is gone");
    xl.unmount().unwrap();
}

#[test]
fn mode_errors() {
    let Some((mut xl, f, _)) = setup() else { return };
    let ino = f[1];
    assert_eq!(attr_remove(&mut xl, ino, NS_USER, b"x", NOW), Err(LogError::NotFound));
    assert_eq!(attr_set(&mut xl, ino, NS_USER, b"x", b"1", SetMode::Replace, NOW), Err(LogError::NotFound));
    attr_set(&mut xl, ino, NS_USER, b"x", b"1", SetMode::Create, NOW).unwrap();
    assert_eq!(attr_set(&mut xl, ino, NS_USER, b"x", b"2", SetMode::Create, NOW), Err(LogError::Exists));
    // the same name in another namespace is another attribute
    attr_set(&mut xl, ino, NS_ROOT, b"x", b"3", SetMode::Create, NOW).unwrap();
    assert_eq!(attr_get(&xl, ino, NS_USER, b"x").unwrap().unwrap(), b"1");
    assert!(matches!(attr_set(&mut xl, ino, NS_USER, b"", b"1", SetMode::Any, NOW), Err(LogError::Invalid(_))));
    assert!(matches!(attr_set(&mut xl, ino, NS_USER, &[b'n'; 256], b"1", SetMode::Any, NOW), Err(LogError::Invalid(_))));
    assert!(matches!(attr_set(&mut xl, ino, NS_USER, b"v", &vec![0u8; 65537], SetMode::Any, NOW), Err(LogError::Invalid(_))));
    assert!(matches!(attr_set(&mut xl, ino, 0x80, b"v", b"", SetMode::Any, NOW), Err(LogError::Invalid(_))));
}

/// More attributes than one block holds: the node form grows, is listed, shrinks and goes away again. (Blocks below 4 KiB: refused, and
/// nothing changes.)
#[test]
fn node_form_grows_and_goes() {
    let Some((mut xl, f, bs)) = setup() else { return };
    let ino = f[2];
    let blocks0 = be64(&xl.inode_view(ino).unwrap(), 64);
    let mut rng = Rng(5);
    type Model = std::collections::BTreeMap<Vec<u8>, Vec<u8>>;
    let mut model = Model::new();
    let same = |xl: &XLog<SimDev>, model: &Model| {
        let mut l: Vec<_> = attr_list(xl, ino).unwrap().into_iter().map(|a| (a.name, a.value)).collect();
        l.sort();
        assert!(l.iter().map(|(n, v)| (n, v)).eq(model.iter()), "{} attributes, not {}", l.len(), model.len());
    };
    let set = |xl: &mut XLog<SimDev>, n: &[u8], v: &[u8], mode| {
        let before = xl.inode_view(ino).unwrap();
        let r = attr_set(xl, ino, NS_USER, n, v, mode, NOW);
        assert!(r.is_ok() || xl.inode_view(ino).unwrap() == before, "a refused set changed the inode");
        r
    };
    for n in 0..700u32 {
        let name = format!("name_{n:05}").into_bytes();
        // some of them outside the leaf
        let v = val(if n % 90 == 0 { 9000 } else { rng.below(60) as usize }, n as u8);
        match set(&mut xl, &name, &v, SetMode::Create) {
            Ok(()) => drop(model.insert(name, v)),
            Err(e) if bs < 4096 => {
                assert_eq!(e, LogError::Unsupported("attr da-node form"));
                same(&xl, &model);
                xl.unmount().unwrap();
                return;
            }
            Err(e) => panic!("{n}: {e:?}"),
        }
    }
    same(&xl, &model);
    assert!(attr_load(&xl, ino).is_err(), "still one block");
    let names: Vec<Vec<u8>> = model.keys().cloned().collect();
    assert_eq!(set(&mut xl, &names[3], b"x", SetMode::Create), Err(LogError::Exists));
    assert_eq!(set(&mut xl, b"none", b"x", SetMode::Replace), Err(LogError::NotFound));
    assert_eq!(attr_remove(&mut xl, ino, NS_USER, b"none", NOW), Err(LogError::NotFound));
    assert_eq!(attr_get(&xl, ino, NS_ROOT, &names[3]).unwrap(), None);
    // other values, in and out of the leaves; the log is forced in between
    for i in 0..300 {
        let n = &names[rng.below(700) as usize];
        let v = val(if i % 40 == 0 { 5000 } else { rng.below(300) as usize }, i as u8);
        set(&mut xl, n, &v, SetMode::Replace).unwrap();
        model.insert(n.clone(), v);
        if i % 60 == 0 {
            xl.log_force().unwrap();
            same(&xl, &model);
        }
    }
    same(&xl, &model);
    let mut left = names;
    while !left.is_empty() {
        let n = left.swap_remove(rng.below(left.len() as u64) as usize);
        attr_remove(&mut xl, ino, NS_USER, &n, NOW).unwrap();
        model.remove(&n);
        if left.len() % 50 == 0 {
            same(&xl, &model);
        }
    }
    let ip = xl.inode_view(ino).unwrap();
    assert_eq!((ip[82], be64(&ip, 64)), (0, blocks0), "blocks or the fork stayed");
    xl.unmount().unwrap();
}

/// Attributes in more extents than the inode can list: the fork goes to the btree format, as one leaf and as a tree of blocks,
/// is edited there, and all of it goes away again. Two files take turns, so that the runs of neither one join.
#[test]
fn an_attribute_fork_in_many_extents() {
    let Some((mut xl, f, bs)) = setup() else { return };
    let two = [f[0], f[1]];
    let blocks0 = two.map(|i| be64(&xl.inode_view(i).unwrap(), 64));
    let count = |xl: &XLog<SimDev>, i: u64| {
        let ip = xl.inode_view(i).unwrap();
        (ip[83], u32::from_be_bytes(ip[76..80].try_into().unwrap()))
    };
    // values outside the leaf, each a run of its own
    let name = |n: u32| format!("remote_{n:04}").into_bytes();
    let n = if xl.sb.inodesize > 512 { 150 } else if bs < 4096 { 26 } else { 60 };
    for k in 0..n {
        for i in two {
            attr_set(&mut xl, i, NS_USER, &name(k), &val(2 * bs, k as u8), SetMode::Create, NOW).unwrap_or_else(|e| panic!("{k}: {e:?}"));
        }
    }
    for i in two {
        let (fmt, exts) = count(&xl, i);
        assert!(fmt == 3 && exts >= n, "format {fmt}, {exts} extents: not the case to test");
        if n <= 60 {
            assert_eq!(attr_load(&xl, i).unwrap().form, AForm::Leaf);
        }
    }
    xl.log_force().unwrap();
    // small ones: one leaf no longer holds them (blocks below 4 KiB have no more than that)
    let small = |k: u32| format!("small_{k:05}").into_bytes();
    let more = if bs < 4096 { 0 } else { 900 };
    for k in 0..more {
        for i in two {
            attr_set(&mut xl, i, NS_ROOT, &small(k), &val(40, k as u8), SetMode::Create, NOW).unwrap();
        }
    }
    for i in two {
        assert_eq!(attr_list(&xl, i).unwrap().len(), (n + more) as usize);
        for k in 0..n {
            assert_eq!(attr_get(&xl, i, NS_USER, &name(k)).unwrap().unwrap(), val(2 * bs, k as u8));
        }
        assert_eq!(count(&xl, i).0, 3);
    }
    xl.unmount().unwrap();
    repair_clean(&xl, &std::env::var("XFS_ATTR_IMG").unwrap(), &format!("attrbt{bs}"));

    let Some((mut xl, _, _)) = setup().map(|(x, f, b)| (XLog::open(SimDev { ov: xl.dev.ov, ..SimDev::new(x.dev.base) }, x.sb).unwrap(), f, b)) else { return };
    // the first one loses them one by one, the second one is deleted as a whole
    let mut rng = Rng(9);
    let mut left: Vec<(u8, Vec<u8>)> = (0..n).map(|k| (NS_USER, name(k))).chain((0..more).map(|k| (NS_ROOT, small(k)))).collect();
    while !left.is_empty() {
        let (ns, a) = left.swap_remove(rng.below(left.len() as u64) as usize);
        attr_remove(&mut xl, two[0], ns, &a, NOW).unwrap();
        if left.len() % 97 == 0 {
            assert_eq!(attr_list(&xl, two[0]).unwrap().len(), left.len());
        }
    }
    let ip = xl.inode_view(two[0]).unwrap();
    assert_eq!((ip[82], be64(&ip, 64)), (0, blocks0[0]), "blocks or the fork stayed");
    let free = free_blocks(&xl);
    let held = be64(&xl.inode_view(two[1]).unwrap(), 64) - blocks0[1];
    let root = xl.sb.rootino;
    if xl.sb.dirblklog != 0 {
        return; // names there are not written
    }
    let dir = Dir::load(&xl, root).unwrap();
    let last = (0..24).map(|k| format!("f{k:02}").into_bytes()).find(|x| dir.lookup(&xl, x).unwrap().is_some_and(|e| e.ino == two[1])).unwrap();
    assert_eq!(unlink(&mut xl, root, &last, NOW).unwrap(), (two[1], true));
    inactivate(&mut xl, two[1]).unwrap();
    assert!(free_blocks(&xl) >= free + held, "the blocks of the deleted file did not come back");
    xl.unmount().unwrap();
    repair_clean(&xl, &std::env::var("XFS_ATTR_IMG").unwrap(), &format!("attrbtgone{bs}"));
}

/// An attribute fork of more than 512 blocks grows, keeps every attribute and is freed in steps. After a crash at any of them the
/// recovery frees the rest. XFS_KEEP_CUTS=DIR keeps some of the crash images, for Linux to recover.
#[test]
fn a_fork_over_512_blocks() {
    let Some((mut xl, f, bs)) = setup() else { return };
    if bs < 4096 {
        return;
    }
    let ino = f[0];
    let blocks0 = be64(&xl.inode_view(ino).unwrap(), 64);
    let name = |k: u32| format!("{:0>40}", k.wrapping_mul(0x9e37_79b9)).into_bytes();
    let n = 14_000u32;
    for k in 0..n {
        attr_set(&mut xl, ino, NS_USER, &name(k), &val(400, k as u8), SetMode::Create, NOW).unwrap_or_else(|e| panic!("{k}: {e:?}"));
    }
    let held = be64(&xl.inode_view(ino).unwrap(), 64) - blocks0;
    assert!(held > 3 * 512, "{held} blocks: not the case to test");
    for k in (0..n).step_by(7) {
        assert_eq!(attr_get(&xl, ino, NS_USER, &name(k)).unwrap().unwrap(), val(400, k as u8));
    }
    for k in (0..n).step_by(200) {
        attr_remove(&mut xl, ino, NS_USER, &name(k), NOW).unwrap();
    }
    assert_eq!(attr_list(&xl, ino).unwrap().len(), (n - n / 200) as usize);
    xl.unmount().unwrap();
    let img = std::env::var("XFS_ATTR_IMG").unwrap();
    repair_clean(&xl, &img, &format!("attrbig{bs}"));

    let sb = xl.sb.clone();
    let mut xl = XLog::open(SimDev { ov: xl.dev.ov, ..SimDev::new(xl.dev.base) }, sb.clone()).unwrap();
    let before = xl.dev.ov.clone();
    let free = free_blocks(&xl);
    let dir = Dir::load(&xl, sb.rootino).unwrap();
    let gone = (0..24).map(|k| format!("f{k:02}").into_bytes()).find(|x| dir.lookup(&xl, x).unwrap().is_some_and(|e| e.ino == ino)).unwrap();
    assert_eq!(unlink(&mut xl, sb.rootino, &gone, NOW).unwrap(), (ino, true));
    xl.log_force().unwrap();
    let start = xl.dev.journal.len();
    // (each step reaches the disk by itself)
    let mut steps = 0;
    while shorten_step(&mut xl, ino, steps == 0).unwrap() {
        xl.log_force().unwrap();
        steps += 1;
    }
    assert!(steps > 2, "{steps} steps for {held} blocks");
    inactivate(&mut xl, ino).unwrap();
    assert!(free_blocks(&xl) >= free + held, "the blocks of the deleted file did not come back");
    xl.unmount().unwrap();
    repair_clean(&xl, &img, &format!("attrbiggone{bs}"));

    let log = (sb.fsb_daddr(sb.logstart), sb.fsb_daddr(sb.logstart) + sb.logblocks as u64 * (bs as u64 / 512));
    let (end, keep) = (xl.dev.journal.len(), std::env::var("XFS_KEEP_CUTS").ok());
    let step = ((end - start) / 60).max(1);
    let mut partly = 0;
    for (c, k) in (start..=end).step_by(step).enumerate() {
        let mut rng = Rng((k as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut dev = SimDev::new(xl.dev.base.try_clone().unwrap());
        dev.ov = before.clone();
        dev.ov.extend(datagen::crash_ov(&xl.dev.journal, k, c as u32 % 3, &mut rng, log, 8));
        let part = logged_blocks(&dev, &sb, ino).is_some_and(|b| b > blocks0 && b < blocks0 + held);
        partly += u32::from(part);
        if let Some(d) = keep.as_ref().filter(|_| part || c % 6 == 0) {
            let o = common::nsmodel::copy_sparse(&img, &format!("{d}/cut{k}{}.img", if part { "-part" } else { "" }));
            for (d, s) in &dev.ov {
                o.write_at(s, d * 512).unwrap();
            }
        }
        let mut x = match recover::plan(&dev, &Limits::default()).unwrap_or_else(|e| panic!("cut {k}: {}", e.message())) {
            Some(p) => p.run(dev).unwrap_or_else(|e| panic!("cut {k}: {e:?}")).0,
            None => XLog::open(dev, sb.clone()).unwrap(),
        };
        assert!(free_blocks(&x) >= free + held, "cut {k}: blocks lost");
        x.unmount().unwrap();
        if c % 6 == 0 {
            repair_clean(&x, &img, &format!("attrbigcut{k}"));
        }
    }
    assert!(partly > 0, "no cut of {start}..{end} left the file ({held} blocks) partly freed");
    println!("{partly} cuts left the file partly freed");
}

/// di_nblocks of `ino` as the log leaves it, before the recovery frees anything.
fn logged_blocks(dev: &SimDev, sb: &Superblock, ino: u64) -> Option<u64> {
    let rel = ino & ((1 << (sb.agblklog + sb.inopblog)) - 1);
    let at = sb.agb_daddr(sb.ino_agno(ino), (rel >> sb.inopblog) as u32) + (rel & ((1 << sb.inopblog) - 1)) * sb.inodesize as u64 / 512;
    recover(dev, sb).ok()?.sectors.get(&at).map(|b| be64(&b[..], 64))
}

/// Many tiny attributes: the short form of a big inode holds more of them than one leaf does, so it goes over to a tree of blocks.
#[test]
fn tiny_attributes_outgrow_the_short_form() {
    for (nl, vl) in [(3, 3), (3, 0), (4, 6), (12, 1), (3, 200)] {
        let Some((mut xl, f, bs)) = setup() else { return };
        if bs < 4096 {
            return;
        }
        let ino = f[0];
        let blocks0 = be64(&xl.inode_view(ino).unwrap(), 64);
        let name = |k: u32| format!("{k:0nl$}").into_bytes();
        let mut forms = Vec::new();
        for k in 0..500 {
            attr_set(&mut xl, ino, NS_USER, &name(k), &val(vl, k as u8), SetMode::Create, NOW).unwrap_or_else(|e| panic!("{nl}+{vl}, attribute {k}: {e:?}"));
            let form = attr_load(&xl, ino).map(|c| format!("{:?}", c.form)).unwrap_or("Node".into());
            if forms.last() != Some(&form) {
                forms.push(form);
            }
        }
        eprintln!("{nl}+{vl}: {forms:?}");
        for k in 0..500 {
            assert_eq!(attr_get(&xl, ino, NS_USER, &name(k)).unwrap().unwrap(), val(vl, k as u8));
        }
        if (nl, vl) == (3, 3) {
            xl.unmount().unwrap();
            repair_clean(&xl, &std::env::var("XFS_ATTR_IMG").unwrap(), "attrtiny");
            continue;
        }
        for k in 0..500 {
            attr_remove(&mut xl, ino, NS_USER, &name(k), NOW).unwrap();
        }
        let ip = xl.inode_view(ino).unwrap();
        assert_eq!((ip[82], be64(&ip, 64)), (0, blocks0), "blocks or the fork stayed");
        xl.unmount().unwrap();
    }
}

/// A tree with one entry, as Linux can leave it (the root keeps its only child): the entry goes, and with it the whole fork.
#[test]
fn the_last_entry_of_a_tree() {
    for remote in [false, true] {
        let Some((mut xl, f, bs)) = setup() else { return };
        if bs < 4096 {
            return;
        }
        let ino = f[2];
        let blocks0 = be64(&xl.inode_view(ino).unwrap(), 64);
        let names: Vec<Vec<u8>> = (0..200u32).map(|n| format!("name_{n:05}").into_bytes()).collect();
        for n in &names {
            attr_set(&mut xl, ino, NS_USER, n, &val(60, 1), SetMode::Create, NOW).unwrap();
        }
        let v = val(if remote { 9000 } else { 60 }, 2);
        attr_set(&mut xl, ino, NS_USER, &names[0], &v, SetMode::Replace, NOW).unwrap();
        xl.dir_break = 10;
        for n in &names[1..] {
            attr_remove(&mut xl, ino, NS_USER, n, NOW).unwrap();
        }
        xl.dir_break = 0;
        assert!(attr_load(&xl, ino).is_err(), "no tree any more");
        assert_eq!(attr_get(&xl, ino, NS_USER, &names[0]).unwrap().unwrap(), v);
        attr_remove(&mut xl, ino, NS_USER, &names[0], NOW).unwrap();
        let ip = xl.inode_view(ino).unwrap();
        assert_eq!((ip[82], be64(&ip, 64)), (0, blocks0), "blocks or the fork stayed");
        assert!(attr_list(&xl, ino).unwrap().is_empty());
        xl.log_force().unwrap();
        attr_set(&mut xl, ino, NS_USER, b"again", b"1", SetMode::Create, NOW).unwrap();
        assert_eq!(attr_get(&xl, ino, NS_USER, b"again").unwrap().unwrap(), b"1");
        xl.unmount().unwrap();
    }
}

/// Attributes next to a data fork that grows: the extent list moves to a btree root in the space the attributes left.
#[test]
fn attributes_and_data_fork_share_the_inode() {
    let Some((mut xl, f, _)) = setup() else { return };
    let ino = f[3];
    attr_set(&mut xl, ino, NS_USER, b"a", &val(100, 9), SetMode::Any, NOW).unwrap();
    for i in 0..40u64 {
        let res = fork_res(&xl, ino, 1 << 17, 4).unwrap();
        let mut tp = xl.trans_alloc(res).unwrap();
        let mut d = Dfops::new();
        let mut fk = load(&mut xl, &mut tp, ino).unwrap();
        let mut a = Alloc::new(&mut xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[]).unwrap();
        let (added, _) = alloc_range_p(&mut a, &mut d, ino, &mut fk, i * 3, 1, true).unwrap();
        store(&mut a, &mut d, ino, &mut fk, added).unwrap();
        a.finish(&mut d).unwrap();
        drop(a);
        xl.trans_commit(tp).unwrap();
        // the attribute survives every growth, and grows too
        assert_eq!(attr_get(&xl, ino, NS_USER, b"a").unwrap().unwrap(), val(100, 9));
    }
    attr_set(&mut xl, ino, NS_USER, b"b", &val(120, 1), SetMode::Any, NOW).unwrap();
    let (fk, _) = load_ro(&xl, ino).unwrap();
    assert_eq!(fk.exts.len(), 40);
    assert_eq!(attr_list(&xl, ino).unwrap().len(), 2);
    xl.unmount().unwrap();
}

/// Out of space: a set whose blocks cannot all be allocated gives NoSpace and changes nothing (inode bytes, attributes,
/// free space as the AG headers count it), also when part of it (the new leaf, a first value) was allocated already.
/// What fits after it still works, and the log unmounts.
#[test]
fn no_space_undoes_everything() {
    let Some((mut xl, f, bs)) = setup() else { return };
    let (ino, filler) = (f[0], f[1]);
    let ino2 = f[2];
    // this test is about the allocator running dry in the middle of a change (the undo): the block
    // reservation (tests/space.rs) would refuse before anything is allocated
    xl.wr_break |= WR_BREAK_NORESV;
    attr_set(&mut xl, ino, NS_USER, b"keep", b"v", SetMode::Any, NOW).unwrap();
    attr_set(&mut xl, ino2, NS_USER, b"leaf", &val(300, 6), SetMode::Any, NOW).unwrap();
    assert_eq!(attr_load(&xl, ino2).unwrap().form, AForm::Leaf);
    let left = fill_fs(&mut xl, filler, 1 << 20, 6);
    // the AGFLs and free space btree blocks count as free too, and so do the per-AG floors (blocks the trees can still grow into)
    let floors: u64 = (0..xl.sb.agcount).map(|ag| xl.ag_floor(ag).unwrap() as u64).sum();
    assert!(left <= 256 + floors, "the fill left {} blocks (floors {})", left, floors);
    let check = |xl: &mut XLog<SimDev>, ino: u64, name: &[u8], len: usize| {
        let (ib, al, fb) = (xl.inode_view(ino).unwrap(), attr_list(xl, ino).unwrap(), free_blocks(xl));
        let r = attr_set(xl, ino, NS_USER, name, &val(len, 7), SetMode::Any, NOW);
        assert_eq!(r, Err(LogError::NoSpace), "set of {} bytes", len);
        assert_eq!(xl.inode_view(ino).unwrap(), ib, "NoSpace changed the inode");
        assert_eq!(attr_list(xl, ino).unwrap(), al, "NoSpace changed the attributes");
        assert_eq!(free_blocks(xl), fb, "NoSpace leaked or took blocks");
    };
    // short form -> leaf with a value far bigger than the free space: the leaf block is allocated, then given back
    let huge = ((left as usize + 4) * (bs - 56)).min(MAX_VALUE);
    check(&mut xl, ino, b"huge", huge);
    // an existing leaf: the value alone does not fit
    check(&mut xl, ino2, b"huge", huge);
    // a replace whose new value does not fit keeps the old one
    attr_set(&mut xl, ino2, NS_USER, b"r", &val(2 * bs, 8), SetMode::Any, NOW).unwrap();
    let fb = free_blocks(&xl);
    check(&mut xl, ino2, b"r", huge);
    assert_eq!(attr_get(&xl, ino2, NS_USER, b"r").unwrap().unwrap(), val(2 * bs, 8));
    // what fits still works: a removal gives the blocks back, a small value goes in
    attr_remove(&mut xl, ino2, NS_USER, b"r", NOW).unwrap();
    assert!(free_blocks(&xl) > fb);
    attr_set(&mut xl, ino, NS_USER, b"small", b"s", SetMode::Any, NOW).unwrap();
    // spend the rest one block value at a time until NoSpace, each refusal changing nothing
    let mut n = 0;
    loop {
        let name = format!("one{}", n);
        let fb = free_blocks(&xl);
        let ib = xl.inode_view(ino2).unwrap();
        match attr_set(&mut xl, ino2, NS_USER, name.as_bytes(), &val(bs - 56, n as u8), SetMode::Any, NOW) {
            Ok(()) => n += 1,
            Err(LogError::NoSpace) => {
                assert_eq!((free_blocks(&xl), xl.inode_view(ino2).unwrap()), (fb, ib));
                break;
            }
            Err(e) => panic!("set {}: {:?}", n, e),
        }
        assert!(n < 10_000);
    }
    xl.unmount().unwrap();
}

/// Names with the same hash live side by side in a leaf (hash order, ties kept), each found and removed by its own name;
/// the attribute fork is never smaller than a two-record btree root (40 bytes), short form or leaf.
#[test]
fn hash_collisions_and_fork_minimum() {
    let Some((mut xl, f, _)) = setup() else { return };
    let ino = f[3];
    let lit = xl.inode_view(ino).unwrap().len() - 176;
    let afork = |xl: &XLog<SimDev>| lit - xl.inode_view(ino).unwrap()[82] as usize * 8;
    attr_set(&mut xl, ino, NS_USER, b"a", b"", SetMode::Any, NOW).unwrap();
    assert!(afork(&xl) >= 40, "short form fork of {} bytes", afork(&xl));
    // two names with one hash (searched; the hash is 32 bits)
    let mut seen = std::collections::HashMap::new();
    let mut rng = Rng(77);
    let (n1, n2) = loop {
        let n: Vec<u8> = (0..8).map(|_| b'a' + (rng.next() % 26) as u8).collect();
        let h = xfs_core::dir::hashname(&n);
        if let Some(o) = seen.insert(h, n.clone()) {
            if o != n {
                break (o, n);
            }
        }
    };
    attr_set(&mut xl, ino, NS_USER, b"big", &val(300, 1), SetMode::Any, NOW).unwrap();
    assert_eq!(attr_load(&xl, ino).unwrap().form, AForm::Leaf);
    assert!(afork(&xl) >= 40, "leaf fork of {} bytes", afork(&xl));
    attr_set(&mut xl, ino, NS_USER, &n1, b"one", SetMode::Create, NOW).unwrap();
    attr_set(&mut xl, ino, NS_USER, &n2, b"two", SetMode::Create, NOW).unwrap();
    assert_eq!(attr_set(&mut xl, ino, NS_USER, &n2, b"x", SetMode::Create, NOW), Err(LogError::Exists));
    assert_eq!(attr_get(&xl, ino, NS_USER, &n1).unwrap().unwrap(), b"one");
    assert_eq!(attr_get(&xl, ino, NS_USER, &n2).unwrap().unwrap(), b"two");
    attr_remove(&mut xl, ino, NS_USER, &n1, NOW).unwrap();
    assert_eq!(attr_get(&xl, ino, NS_USER, &n1).unwrap(), None);
    assert_eq!(attr_get(&xl, ino, NS_USER, &n2).unwrap().unwrap(), b"two");
    xl.unmount().unwrap();
}

/// Linux leaves an entry flagged as incomplete when it stops while it replaces a value, and never takes it away: the others in the
/// leaf can still be read and changed.
#[test]
fn a_half_done_entry_does_not_lock_the_leaf() {
    let Some((mut xl, f, _)) = setup() else { return };
    let (ino, sb) = (f[3], xl.sb.clone());
    if sb.blocksize < 4096 {
        return; // no tree of attribute blocks below 4 KiB (attrnode::prepare)
    }
    for (n, l) in [(b"aa", 900usize), (b"bb", 100), (b"cc", 200)] {
        attr_set(&mut xl, ino, NS_USER, n, &val(l, 5), SetMode::Any, NOW).unwrap();
    }
    assert_eq!(attr_load(&xl, ino).unwrap().form, AForm::Leaf);
    let at = sb.fsb_daddr(attr_load(&xl, ino).unwrap().exts[0].fsb);
    xl.unmount().unwrap();
    let mut dev = xl.dev;
    let mut b = vec![0u8; sb.blocksize as usize];
    dev.read(at, &mut b).unwrap();
    let e = (0..3).map(|i| 80 + 8 * i).find(|&o| b[o..o + 4] == xfs_core::dir::hashname(b"bb").to_be_bytes()).unwrap();
    b[e + 6] |= 0x80;
    xfs_core::crc::update_cksum(&mut b, 12);
    dev.write(at, &b, false, false).unwrap();
    let mut xl = XLog::open(dev, sb).unwrap();
    let names = |xl: &XLog<SimDev>| attr_list(xl, ino).unwrap().into_iter().map(|a| a.name).collect::<std::collections::BTreeSet<_>>();
    assert_eq!(names(&xl), [b"aa".to_vec(), b"cc".to_vec()].into());
    assert_eq!(attr_get(&xl, ino, NS_USER, b"bb").unwrap(), None);
    attr_set(&mut xl, ino, NS_USER, b"bb", b"new", SetMode::Create, NOW).unwrap();
    attr_set(&mut xl, ino, NS_USER, b"cc", b"other", SetMode::Replace, NOW).unwrap();
    attr_remove(&mut xl, ino, NS_USER, b"aa", NOW).unwrap();
    assert_eq!(attr_get(&xl, ino, NS_USER, b"bb").unwrap().unwrap(), b"new");
    assert_eq!(attr_get(&xl, ino, NS_USER, b"cc").unwrap().unwrap(), b"other");
    assert_eq!(names(&xl), [b"bb".to_vec(), b"cc".to_vec()].into());
    xl.unmount().unwrap();
    repair_clean(&xl, &std::env::var("XFS_ATTR_IMG").unwrap(), "attrhalf");
}
