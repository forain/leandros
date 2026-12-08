//! Directory writer and namespace tests (lane xfsdir) on a no-parent-pointer 4 KiB-block image
//! (tests/xfs/dirimg.sh). Nothing is written to the image: the simulated device keeps the writes in
//! memory. Needs XFS_TEST_IMG (tests/xfs/xfsdir-test.sh sets it); skips loudly otherwise. The Linux
//! side of the proof is the crash matrix script.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::*;

mod common;
use common::sim::*;

fn setup() -> Option<(XLog<SimDev>, u64)> {
    let p = match std::env::var("XFS_TEST_IMG") {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: XFS_TEST_IMG not set (run tests/xfs/xfsdir-test.sh)");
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
    assert_eq!((dd.form, dd.count()), (Form::Sf, 0));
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

#[test]
fn node_form_is_refused_before_anything_changes() {
    let Some((mut xl, root)) = setup() else { return };
    let d = create(&mut xl, root, b"big", 0o040755, 0, 0, None, NOW).unwrap();
    let mut n = 0;
    let err = loop {
        match create(&mut xl, d, &name(n), 0o100644, 0, 0, None, NOW) {
            Ok(_) => n += 1,
            Err(e) => break e,
        }
        assert!(n < 2000, "no refusal");
    };
    assert_eq!(err, LogError::Unsupported("dir2 node form"));
    assert!(n > 150, "refused far too early: {}", n);
    // nothing was dirtied: the log works on, the directory holds exactly what was created
    assert!(!xl.is_shutdown());
    assert_eq!(readdir(&xl, d).unwrap().len(), n);
    let (v, _) = (unlink(&mut xl, d, &name(0), NOW).unwrap(), ());
    inactivate(&mut xl, v.0).unwrap();
    // and it can take one more now
    create(&mut xl, d, &name(n), 0o100644, 0, 0, None, NOW).unwrap();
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
