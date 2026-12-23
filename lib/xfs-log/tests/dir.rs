//! Directory writer and namespace tests (lane xfsdir) on a no-parent-pointer 4 KiB-block image
//! (tests/xfs/dirimg.sh). Nothing is written to the image: the simulated device keeps the writes in
//! memory. Needs XFS_DIR_IMG (tests/xfs/xfsdir-test.sh sets it); skips loudly otherwise. The Linux
//! side of the proof is the crash matrix script.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::*;

mod common;
use common::sim::*;

fn setup() -> Option<(XLog<SimDev>, u64)> {
    let p = match std::env::var("XFS_DIR_IMG") {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: XFS_DIR_IMG not set (run tests/xfs/xfsdir-test.sh)");
            return None;
        }
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    let root = sb.rootino;
    Some((XLog::open(SimDev::new(f), sb).unwrap(), root))
}

const NOW: (i64, u32) = (1_700_000_000, 5);
fn name(i: usize) -> Vec<u8> {
    format!("entry_{:05}_{}", i, "n".repeat(i % 30)).into_bytes()
}

#[test]
fn forms_grow_and_shrink() {
    let Some((mut xl, root)) = setup() else { return };
    let d = create(&mut xl, root, b"forms", 0o040755, 0, 0, None, NOW).unwrap();
    assert_eq!(Dir::load(&xl, d).unwrap().form, Form::Sf);
    let mut seen = vec![Form::Sf];
    let mut files = Vec::new();
    for i in 0..300 {
        let ino = create(&mut xl, d, &name(i), 0o100644, 0, 0, None, NOW).unwrap();
        files.push((name(i), ino));
        let f = Dir::load(&xl, d).unwrap().form;
        if *seen.last().unwrap() != f {
            seen.push(f);
        }
    }
    assert_eq!(seen, vec![Form::Sf, Form::Block, Form::Leaf]);
    let mut got: Vec<(Vec<u8>, u64)> = readdir(&xl, d).unwrap().into_iter().map(|e| (e.name, e.ino)).collect();
    got.sort();
    files.sort();
    assert_eq!(got, files);
    // every name resolves, by hash lookup through the model and through the log's own view of the inode
    for (n, i) in &files {
        assert_eq!(dir_lookup(&xl, d, n).unwrap().unwrap().ino, *i);
    }
    // remove them all in a scattered order: the directory shrinks back to the short form and gives its blocks back
    let order: Vec<usize> = (0..300).map(|i| (i * 7) % 300).collect();
    for i in order {
        let (n, ino) = &files[i];
        assert_eq!(unlink(&mut xl, d, n, NOW).unwrap(), (*ino, true));
        inactivate(&mut xl, *ino).unwrap();
    }
    let dd = Dir::load(&xl, d).unwrap();
    assert_eq!((dd.form, dd.count(&xl).unwrap()), (Form::Sf, 0));
    let (fk, size) = load_ro_local(&xl, d);
    assert_eq!((fk, size), (0, 6));
    assert_eq!(rmdir(&mut xl, root, b"forms", NOW).unwrap(), d);
    inactivate(&mut xl, d).unwrap();
    xl.unmount().unwrap();
}

/// (extent count, size) of a directory inode as the log's cache sees it.
fn load_ro_local(xl: &XLog<SimDev>, ino: u64) -> (u64, u64) {
    let ip = xl.inode_view(ino).unwrap();
    let n = u32::from_be_bytes(ip[76..80].try_into().unwrap()) as u64;
    (n, u64::from_be_bytes(ip[56..64].try_into().unwrap()))
}

/// The names of `d` as the log's cache has them.
fn names(xl: &XLog<SimDev>, d: u64) -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = readdir(xl, d).unwrap().into_iter().map(|e| e.name).collect();
    v.sort();
    v
}

/// More than 5000 entries: leaf form, node form and back, a scattered mix on the way, every name found by its hash, and no
/// block left behind.
#[test]
fn node_form_grows_and_shrinks() {
    let Some((mut xl, root)) = setup() else { return };
    let d = create(&mut xl, root, b"big", 0o040755, 0, 0, None, NOW).unwrap();
    let f = create(&mut xl, root, b"file", 0o100644, 0, 0, None, NOW).unwrap();
    let mut rng = Rng(77);
    let mut live: Vec<Vec<u8>> = Vec::new();
    let mut seen = vec![Form::Sf];
    let mut form = |xl: &XLog<SimDev>| {
        let f = Dir::load(xl, d).unwrap().form;
        if *seen.last().unwrap() != f {
            seen.push(f);
        }
        seen.clone()
    };
    let check = |xl: &XLog<SimDev>, live: &[Vec<u8>]| {
        let mut w = live.to_vec();
        w.sort();
        assert_eq!(names(xl, d), w);
        assert_eq!(Dir::load(xl, d).unwrap().count(xl).unwrap(), w.len());
    };
    for i in 0..5200 {
        link(&mut xl, d, &name(i), f, NOW).unwrap();
        live.push(name(i));
        form(&xl);
        if i % 650 == 0 {
            check(&xl, &live);
        }
    }
    assert_eq!(form(&xl), vec![Form::Sf, Form::Block, Form::Leaf, Form::Node]);
    check(&xl, &live);
    for n in &live {
        assert_eq!(dir_lookup(&xl, d, n).unwrap().unwrap().ino, f);
    }
    assert!(dir_lookup(&xl, d, b"not there").unwrap().is_none());
    assert_eq!(link(&mut xl, d, &name(9), f, NOW), Err(LogError::Exists));
    assert_eq!(rmdir(&mut xl, root, b"big", NOW), Err(LogError::NotEmpty));
    // a mix: names go, come back, and change
    for i in 0..1500 {
        let k = rng.below(live.len() as u64) as usize;
        match i % 3 {
            0 => assert_eq!(unlink(&mut xl, d, &live.swap_remove(k), NOW).unwrap(), (f, false)),
            1 => {
                live.push(name(10_000 + i));
                link(&mut xl, d, &name(10_000 + i), f, NOW).unwrap();
            }
            _ => {
                // (two names of one inode: rename(2) does nothing then, so the target is new)
                let n = name(20_000 + i);
                rename(&mut xl, d, &live[k], root, b"out", false, NOW).unwrap();
                rename(&mut xl, root, b"out", d, &n, false, NOW).unwrap();
                live[k] = n;
            }
        }
        if i % 250 == 0 {
            check(&xl, &live);
        }
    }
    check(&xl, &live);
    while !live.is_empty() {
        let k = rng.below(live.len() as u64) as usize;
        unlink(&mut xl, d, &live.swap_remove(k), NOW).unwrap();
        form(&xl);
        if live.len() % 650 == 0 {
            check(&xl, &live);
        }
    }
    // (the block form on the way down is only met when the last entries happen to share a data block)
    let fs = form(&xl);
    assert_eq!(fs[..5], [Form::Sf, Form::Block, Form::Leaf, Form::Node, Form::Leaf]);
    assert!(matches!(fs[5..], [Form::Sf] | [Form::Block, Form::Sf]), "{fs:?}");
    assert_eq!(load_ro_local(&xl, d), (0, 6));
    assert!(!xl.is_shutdown());
    assert_eq!(rmdir(&mut xl, root, b"big", NOW).unwrap(), d);
    inactivate(&mut xl, d).unwrap();
    xl.unmount().unwrap();
}

/// 1000 names with one hash: the run spans leaf blocks, and each name is found, refused twice and removed alone.
#[test]
fn node_form_with_equal_hashes() {
    let Some((mut xl, root)) = setup() else { return };
    let d = create(&mut xl, root, b"same", 0o040755, 0, 0, None, NOW).unwrap();
    let f = create(&mut xl, root, b"file", 0o100644, 0, 0, None, NOW).unwrap();
    // bit 0 of the third byte of a group and bit 7 of the fourth fall on the same bit of the hash
    let nm = |i: usize| -> Vec<u8> { (0..10).flat_map(|k| if i >> k & 1 == 0 { *b"nab\x61" } else { *b"nac\xe1" }).collect() };
    let n = 1000;
    for i in 0..n {
        assert_eq!(xfs_core::dir::hashname(&nm(i)), xfs_core::dir::hashname(&nm(0)));
        link(&mut xl, d, &nm(i), f, NOW).unwrap();
        // others around them
        link(&mut xl, d, &name(i), f, NOW).unwrap();
    }
    assert_eq!(Dir::load(&xl, d).unwrap().form, Form::Node);
    for i in 0..n {
        assert_eq!(link(&mut xl, d, &nm(i), f, NOW), Err(LogError::Exists));
    }
    for i in (0..n).map(|i| i * 7 % n) {
        unlink(&mut xl, d, &nm(i), NOW).unwrap();
        assert!(dir_lookup(&xl, d, &nm(i)).unwrap().is_none());
    }
    let mut w: Vec<Vec<u8>> = (0..n).map(name).collect();
    w.sort();
    assert_eq!(names(&xl, d), w);
    xl.unmount().unwrap();
}

/// A subdirectory that is itself in the node form moves: its ".." follows.
#[test]
fn node_form_directory_moves() {
    let Some((mut xl, root)) = setup() else { return };
    let d = create(&mut xl, root, b"big", 0o040755, 0, 0, None, NOW).unwrap();
    let to = create(&mut xl, root, b"to", 0o040755, 0, 0, None, NOW).unwrap();
    let f = create(&mut xl, root, b"file", 0o100644, 0, 0, None, NOW).unwrap();
    for i in 0..1200 {
        link(&mut xl, d, &name(i), f, NOW).unwrap();
    }
    assert_eq!(Dir::load(&xl, d).unwrap().form, Form::Node);
    rename(&mut xl, root, b"big", to, b"big", false, NOW).unwrap();
    assert_eq!(dir_lookup(&xl, d, b"..").unwrap().unwrap().ino, to);
    assert_eq!(names(&xl, d).len(), 1200);
    xl.unmount().unwrap();
}

/// A node-form directory made by Linux's own code (tests/xfs/dirnodeimg.sh): every name is found, and the directory is
/// drained and filled again.
#[test]
fn node_form_made_by_mkfs() {
    let Ok(p) = std::env::var("XFS_DIRNODE_IMG") else {
        eprintln!("SKIP: XFS_DIRNODE_IMG not set (run tests/xfs/xfsdir-test.sh)");
        return;
    };
    let f = File::open(p).unwrap();
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    let sb = Superblock::open(&b).unwrap().0;
    let mut xl = XLog::open(SimDev::new(f), sb).unwrap();
    let d = dir_lookup(&xl, xl.sb.rootino, b"node").unwrap().unwrap().ino;
    let dd = Dir::load(&xl, d).unwrap();
    assert_eq!(dd.form, Form::Node);
    let ents = dd.list(&xl).unwrap();
    assert!(ents.len() >= 5000, "{} entries", ents.len());
    for e in &ents {
        assert_eq!(dd.lookup(&xl, &e.name).unwrap().as_ref(), Some(e));
    }
    for (i, e) in ents.iter().enumerate() {
        let (ino, gone) = unlink(&mut xl, d, &e.name, NOW).unwrap();
        assert_eq!((ino, gone), (e.ino, true));
        if i % 2 == 0 {
            create(&mut xl, d, &name(i), 0o100644, 0, 0, None, NOW).unwrap();
        }
    }
    let mut w: Vec<Vec<u8>> = (0..ents.len()).step_by(2).map(name).collect();
    w.sort();
    assert_eq!(names(&xl, d), w);
    xl.unmount().unwrap();
}

#[test]
fn refusals() {
    let Some((mut xl, root)) = setup() else { return };
    let a = create(&mut xl, root, b"a", 0o040755, 0, 0, None, NOW).unwrap();
    let b = create(&mut xl, a, b"b", 0o040755, 0, 0, None, NOW).unwrap();
    let f = create(&mut xl, a, b"f", 0o100644, 0, 0, None, NOW).unwrap();
    let g = create(&mut xl, root, b"g", 0o100644, 0, 0, None, NOW).unwrap();
    assert_eq!(create(&mut xl, a, b"f", 0o100644, 0, 0, None, NOW), Err(LogError::Exists));
    assert!(matches!(create(&mut xl, a, b"", 0o100644, 0, 0, None, NOW), Err(LogError::Invalid(_))));
    assert!(matches!(create(&mut xl, a, b"x/y", 0o100644, 0, 0, None, NOW), Err(LogError::Invalid(_))));
    assert!(matches!(create(&mut xl, a, &[b'z'; 256], 0o100644, 0, 0, None, NOW), Err(LogError::Invalid(_))));
    assert_eq!(unlink(&mut xl, root, b"a", NOW), Err(LogError::IsDir));
    assert_eq!(rmdir(&mut xl, root, b"g", NOW), Err(LogError::NotDir));
    assert_eq!(rmdir(&mut xl, root, b"a", NOW), Err(LogError::NotEmpty));
    assert_eq!(unlink(&mut xl, root, b"nope", NOW), Err(LogError::NotFound));
    assert_eq!(link(&mut xl, root, b"dirlink", a, NOW), Err(LogError::IsDir));
    // a directory cannot move below itself, onto a non-empty directory, a file not onto a directory
    assert!(matches!(rename(&mut xl, root, b"a", b, b"a2", false, NOW), Err(LogError::Invalid(_))));
    assert_eq!(rename(&mut xl, root, b"g", root, b"a", false, NOW), Err(LogError::IsDir));
    assert_eq!(rename(&mut xl, a, b"b", root, b"a", false, NOW), Err(LogError::NotEmpty));
    assert_eq!(rename(&mut xl, root, b"g", a, b"f", true, NOW), Err(LogError::Exists));
    // legal ones: a file over a file frees the target's inode, a directory moves and takes ".." along
    rename(&mut xl, root, b"g", a, b"f", false, NOW).unwrap();
    assert_eq!(dir_lookup(&xl, a, b"f").unwrap().unwrap().ino, g);
    assert!(dir_lookup(&xl, root, b"g").unwrap().is_none());
    inactivate(&mut xl, f).unwrap();
    rename(&mut xl, a, b"b", root, b"b", false, NOW).unwrap();
    assert_eq!(dir_lookup(&xl, b, b"..").unwrap().unwrap().ino, root);
    // link counts: root has the base image's sf, blk, lf plus a and b as subdirectories
    let nl = |i: u64| u32::from_be_bytes(xl.inode_view(i).unwrap()[16..20].try_into().unwrap());
    assert_eq!((nl(a), nl(b)), (2, 2));
    assert_eq!(nl(root), 2 + 5);
    xl.unmount().unwrap();
}
