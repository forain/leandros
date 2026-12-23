//! The writer: random operations against a model, power cuts at every write, a full disk, a failing device. The volumes are made
//! in memory by common/rwsim.rs; fsck.fat and fsck.exfat judge the results.
mod common;
use common::rwsim::*;
use common::*;
use fat_core::rw::{Config, RwFs, ROOT};
use fat_core::Error;
use std::collections::BTreeSet;

/// (name, exFAT, sector, image).
fn volumes(small: bool) -> Vec<(&'static str, bool, usize, Vec<u8>)> {
    let f = |a: u32, b: u32| if small { a } else { b };
    vec![
        ("fat12", false, 512, empty_fat(12, 512, 1, f(400, 3000))),
        ("fat16", false, 512, empty_fat(16, 512, 2, 5000)),
        ("fat16-2k", false, 2048, empty_fat(16, 2048, 1, 4300)),
        ("fat32", false, 512, empty_fat(32, 512, 1, 66000)),
        ("exfat", true, 512, empty_exfat(512, 1, f(600, 5000))),
        ("exfat-4k", true, 512, empty_exfat(512, 8, f(300, 2000))),
        ("exfat-sec4k", true, 4096, empty_exfat(4096, 1, 700)),
    ]
}

fn finish(tag: &str, v: Vfs, exfat: bool, want: &Tree) {
    let img = v.umount();
    let r = check_image(&img, exfat).unwrap_or_else(|e| panic!("{}: {}", tag, e));
    assert!(!r.dirty && r.lost == 0 && r.twice.is_empty(), "{}", tag);
    let got = parse(&img, exfat).unwrap();
    assert!(&got == want, "{}: {}", tag, diff_trees(want, &got));
    fsck(&img, exfat, &work(&format!("rw-{}", tag)));
}

#[test]
fn builders_make_valid_volumes() {
    for (tag, x, _, img) in volumes(false) {
        check_image(&img, x).unwrap_or_else(|e| panic!("{}: {}", tag, e));
        fsck(&img, x, &work(&format!("rw-empty-{}", tag)));
    }
}

#[test]
fn basics() {
    for (tag, x, ss, img) in volumes(false) {
        let mut v = Vfs::open(img, ss, x);
        let mut want = Tree::new();
        v.mkdir("/Dir One").unwrap();
        want.insert("/Dir One".into(), None);
        let f = v.create("/Dir One/A long file name.text").unwrap();
        let d = pattern(1, 100_003);
        assert_eq!(v.write(f, 0, &d).unwrap(), d.len());
        want.insert("/Dir One/A long file name.text".into(), Some(d.clone()));
        assert_eq!(v.create("/dir one/a LONG file NAME.text").unwrap_err(), Error::Exists);
        assert_eq!(v.create("/bad:name").unwrap_err(), Error::BadName);
        assert_eq!(v.rmdir("/Dir One").unwrap_err(), Error::NotEmpty);
        assert_eq!(v.unlink("/Dir One").unwrap_err(), Error::IsDir);
        // a hole at the end reads as zeros, before and after
        let g = v.create("/hole").unwrap();
        v.write(g, 0, b"abc").unwrap();
        v.fs.truncate(g, 5000, 0).unwrap();
        v.write(g, 9000, b"xyz").unwrap();
        let mut h = vec![0u8; 9003];
        h[..3].copy_from_slice(b"abc");
        h[9000..].copy_from_slice(b"xyz");
        assert_eq!(v.read(g).unwrap(), h);
        want.insert("/hole".into(), Some(h));
        // names that differ in the case only
        v.rename("/hole", "/HOLE").unwrap();
        let h = want.remove("/hole").unwrap();
        want.insert("/HOLE".into(), h);
        // replacing
        let a = v.create("/new").unwrap();
        v.write(a, 0, b"new").unwrap();
        v.rename("/new", "/Dir One/A long file name.text").unwrap();
        want.insert("/Dir One/A long file name.text".into(), Some(b"new".to_vec()));
        assert_eq!(v.walk("/Dir One/A long file name.text").unwrap(), a);
        // a directory into itself, a directory to another parent
        v.mkdir("/d").unwrap();
        v.mkdir("/d/e").unwrap();
        assert_eq!(v.rename("/d", "/d/e/f").unwrap_err(), Error::BadName);
        v.sync().unwrap();
        v.rename("/d/e", "/Dir One/moved").unwrap();
        want.insert("/d".into(), None);
        want.insert("/Dir One/moved".into(), None);
        assert!(v.tree().unwrap() == want, "{}: {}", tag, diff_trees(&want, &v.tree().unwrap()));
        finish(&format!("basics-{}", tag), v, x, &want);
    }
}

#[test]
fn unlinked_files_live_until_closed() {
    for (tag, x, ss, img) in volumes(true) {
        let mut v = Vfs::open(img, ss, x);
        let free = v.fs.free_clusters().unwrap();
        let f = v.create("/f").unwrap();
        let d = pattern(5, 20_000);
        v.write(f, 0, &d).unwrap();
        v.sync().unwrap();
        v.fs.get(f).unwrap();
        v.unlink("/f").unwrap();
        v.sync().unwrap();
        let g = v.create("/g").unwrap();
        assert_ne!(f, g);
        v.write(g, 0, &pattern(6, 20_000)).unwrap();
        assert_eq!(v.read(f).unwrap(), d, "{}", tag);
        // the volume stays marked dirty as long as the clusters belong to nobody
        v.sync().unwrap();
        v.fs.mark_clean(false).unwrap();
        assert!(check_image(&v.dev.image(), x).unwrap().dirty);
        v.fs.put(f);
        v.unlink("/g").unwrap();
        v.sync().unwrap();
        assert_eq!(v.fs.free_clusters().unwrap(), free);
        finish(&format!("orphan-{}", tag), v, x, &Tree::new());
    }
}

fn names() -> Vec<String> {
    let mut n: Vec<String> = ["a", "B.TXT", "b2.txt", "long file name.text", "long file nome.text", "Ünï.dat", ".hidden", "x.y.z", "LONGFI~1.TEX"].iter().map(|s| s.to_string()).collect();
    n.push("n".repeat(120));
    n
}

/// One random operation on the volume and on the model. Returns the paths it touched.
fn step(v: &mut Vfs, m: &mut Tree, r: &mut Rng, nm: &[String], max: u64) -> Vec<String> {
    let dirs: Vec<String> = std::iter::once(String::new()).chain(m.iter().filter(|(p, d)| d.is_none() && p.matches('/').count() < 3).map(|(p, _)| p.clone())).collect();
    let files: Vec<String> = m.iter().filter(|(_, d)| d.is_some()).map(|(p, _)| p.clone()).collect();
    let fresh = |r: &mut Rng| format!("{}/{}", dirs[r.below(dirs.len() as u64) as usize], nm[r.below(nm.len() as u64) as usize]);
    let same = |a: &str, b: &str| a.to_uppercase() == b.to_uppercase();
    let pick = |r: &mut Rng| files.get(r.below(files.len() as u64) as usize).cloned();
    match r.below(100) {
        0..=24 => {
            let p = fresh(r);
            let old = m.keys().any(|k| same(k, &p));
            match v.create(&p) {
                Ok(_) => {
                    assert!(!old, "{} was there", p);
                    m.insert(p.clone(), Some(vec![]));
                }
                Err(Error::Exists) => {} // also an 8.3 alias
                Err(Error::NoSpace) => {}
                Err(e) => panic!("create {}: {}", p, e),
            }
            vec![p]
        }
        25..=31 => {
            let p = fresh(r);
            match v.mkdir(&p) {
                Ok(_) => {
                    m.insert(p.clone(), None);
                }
                Err(Error::Exists) | Err(Error::NoSpace) => {}
                Err(e) => panic!("mkdir {}: {}", p, e),
            }
            vec![p]
        }
        32..=59 => {
            let Some(p) = pick(r) else { return vec![] };
            let i = v.walk(&p).unwrap();
            let d = m.get_mut(&p).unwrap().as_mut().unwrap();
            let off = if r.below(3) > 0 { d.len() as u64 } else { r.below(d.len() as u64 + max / 2) };
            let b = pattern(r.next(), 1 + r.below(max) as usize);
            match v.write(i, off, &b) {
                Ok(n) => {
                    let end = off as usize + n;
                    if d.len() < end {
                        d.resize(end, 0);
                    }
                    d[off as usize..end].copy_from_slice(&b[..n]);
                }
                Err(Error::NoSpace) => {}
                Err(e) => panic!("write {}: {}", p, e),
            }
            vec![p]
        }
        60..=69 => {
            let Some(p) = pick(r) else { return vec![] };
            let i = v.walk(&p).unwrap();
            let d = m.get_mut(&p).unwrap().as_mut().unwrap();
            let n = if r.below(3) == 0 { 0 } else { r.below(d.len() as u64 + max) };
            let t = v.tick();
            match v.fs.truncate(i, n, t) {
                Ok(()) => d.resize(n as usize, 0),
                Err(Error::NoSpace) => {}
                Err(e) => panic!("truncate {}: {}", p, e),
            }
            vec![p]
        }
        70..=82 => {
            let all: Vec<String> = m.keys().cloned().collect();
            let Some(p) = all.get(r.below(all.len() as u64) as usize).cloned() else { return vec![] };
            if m[&p].is_some() {
                v.unlink(&p).unwrap();
                m.remove(&p);
            } else {
                let kids = m.keys().any(|k| k.starts_with(&format!("{}/", p)));
                match v.rmdir(&p) {
                    Ok(()) => {
                        assert!(!kids);
                        m.remove(&p);
                    }
                    Err(e) => assert!(kids && e == Error::NotEmpty, "rmdir {}: {}", p, e),
                }
            }
            vec![p]
        }
        _ => {
            let all: Vec<String> = m.keys().cloned().collect();
            let Some(a) = all.get(r.below(all.len() as u64) as usize).cloned() else { return vec![] };
            let b = fresh(r);
            // the target may be found under another spelling, or by its 8.3 alias
            let target = v.split(&b).and_then(|(d, n)| v.fs.lookup(d, &n)).ok().map(|x| x.0);
            let hit = target.and_then(|t| all.iter().find(|k| v.walk(k).ok() == Some(t)).cloned());
            match v.rename(&a, &b) {
                Ok(()) => {
                    // a replaced name keeps its spelling, a file renamed over itself takes the new one
                    let to = match &hit {
                        Some(h) if *h != a => h.clone(),
                        _ => b.clone(),
                    };
                    if a != to {
                        m.remove(&to);
                        let sub: Vec<String> = m.keys().filter(|k| **k == a || k.starts_with(&format!("{}/", a))).cloned().collect();
                        for k in sub {
                            let d = m.remove(&k).unwrap();
                            m.insert(format!("{}{}", to, &k[a.len()..]), d);
                        }
                    }
                    vec![a, b, to]
                }
                Err(Error::BadName | Error::NotEmpty | Error::IsDir | Error::NotDir | Error::NoSpace) => vec![a, b],
                Err(e) => panic!("rename {} {}: {}", a, b, e),
            }
        }
    }
}

#[test]
fn random_operations_match_the_model() {
    for (k, (tag, x, ss, img)) in volumes(false).into_iter().enumerate() {
        let mut v = Vfs::open(img, ss, x);
        let mut m = Tree::new();
        let mut r = Rng::new(77 + k as u64);
        let nm = names();
        for i in 0..4000 {
            step(&mut v, &mut m, &mut r, &nm, 9000);
            match r.below(60) {
                0..=2 => v.fs.commit(false).unwrap(),
                3 => v.sync().unwrap(),
                4 => v.fs.mark_clean(true).unwrap(),
                5 => {
                    v.fs.drop_dirs();
                }
                _ => {}
            }
            if i % 400 == 399 {
                let t = v.tree().unwrap();
                assert!(t == m, "{} step {}: {}", tag, i, diff_trees(&m, &t));
                v.sync().unwrap();
                let img = v.dev.image();
                check_image(&img, x).unwrap_or_else(|e| panic!("{} step {}: {}", tag, i, e));
                let t = parse(&img, x).unwrap();
                assert!(t == m, "{} step {} on the device: {}", tag, i, diff_trees(&m, &t));
            }
            if i % 1000 == 999 {
                // mount again
                let img = v.umount();
                v = Vfs::open(img, ss, x);
                assert!(!v.fs.was_dirty());
            }
        }
        finish(&format!("model-{}", tag), v, x, &m);
    }
}

#[test]
fn full_disk() {
    for (tag, x, ss, img) in volumes(true) {
        if tag == "fat32" {
            continue; // the smallest one is too large to fill often; the paths are the same as FAT16's
        }
        let mut v = Vfs::open(img, ss, x);
        let mut m = Tree::new();
        let mut r = Rng::new(9);
        let nm = names();
        let big = v.create("/big").unwrap();
        let mut d = Vec::new();
        loop {
            let b = pattern(r.next(), 70_001);
            match v.write(big, d.len() as u64, &b) {
                Ok(n) => d.extend_from_slice(&b[..n]),
                Err(e) => {
                    assert_eq!(e, Error::NoSpace);
                    break;
                }
            }
        }
        assert_eq!(v.fs.free_clusters().unwrap(), 0);
        // room for a few clusters, given back and taken again and again
        let cs = v.fs.cluster_size();
        d.truncate(d.len() - 40 * cs as usize);
        v.fs.truncate(big, d.len() as u64, 0).unwrap();
        for i in 0..1500 {
            step(&mut v, &mut m, &mut r, &nm, cs * 9);
            if let Some(p) = m.keys().find(|k| k.starts_with("/big")) {
                panic!("{}", p);
            }
            if i % 100 == 99 {
                v.sync().unwrap();
                check_image(&v.dev.image(), x).unwrap_or_else(|e| panic!("{} step {}: {}", tag, i, e));
            }
        }
        m.insert("/big".into(), Some(d));
        finish(&format!("full-{}", tag), v, x, &m);
    }
}

/// The image after a power cut: everything up to the last flush before `at`, and some sectors of what followed.
fn cut(base: &[u8], log: &[Ev], at: usize, ss: usize, r: &mut Rng, mode: u64) -> Vec<u8> {
    let mut img = base.to_vec();
    let last = log[..at].iter().rposition(|e| matches!(e, Ev::Flush)).unwrap_or(0);
    for (i, e) in log[..at].iter().enumerate() {
        let Ev::Write(off, d) = e else { continue };
        for (k, s) in d.chunks(ss).enumerate() {
            let keep = i < last || match mode {
                0 => true,
                1 => i + 1 < at || k == 0,
                _ => r.below(2) == 0,
            };
            if keep {
                let o = *off as usize + k * ss;
                img[o..o + s.len()].copy_from_slice(s);
            }
        }
    }
    img
}

#[test]
fn power_cuts_never_damage_other_files() {
    let mut cuts = 0;
    for (k, (tag, x, ss, img)) in volumes(true).into_iter().enumerate() {
        // FAT32 images are 34 MB: fewer cuts
        let (rounds, every) = if tag == "fat32" { (3, 9) } else { (12, 1) };
        for seed in 0..rounds {
            let mut r = Rng::new(1000 * k as u64 + seed);
            let nm = names();
            let mut v = Vfs::open(img.clone(), ss, x);
            let mut m = Tree::new();
            for _ in 0..60 {
                step(&mut v, &mut m, &mut r, &nm, 3000);
            }
            v.sync().unwrap();
            let base = v.dev.image();
            let before = m.clone();
            v.dev.0.borrow_mut().record = true;
            // two batches; whatever they touch may be in any state, the rest must be as it was
            let mut touched = BTreeSet::new();
            for _ in 0..2 {
                for _ in 0..14 {
                    touched.extend(step(&mut v, &mut m, &mut r, &nm, 3000));
                }
                v.fs.commit(false).unwrap();
            }
            v.sync().unwrap();
            let n = v.dev.0.borrow().log.len();
            for at in (0..=n).step_by(every) {
                for mode in 0..4 {
                    let s = v.dev.0.borrow();
                    let img = cut(&base, &s.log, at, ss, &mut r, mode);
                    drop(s);
                    cuts += 1;
                    let ctx = format!("{} seed {} cut {}/{} mode {}", tag, seed, at, n, mode);
                    let rep = check_image(&img, x).unwrap_or_else(|e| panic!("{}: {}", ctx, e));
                    assert!(rep.twice.is_empty() || rep.dirty, "{}", ctx);
                    for (a, b) in &rep.twice {
                        // only a move shows a file under two names
                        assert!(touched.iter().any(|t| a.starts_with(t.as_str())) && touched.iter().any(|t| b.starts_with(t.as_str())), "{}: {} and {}", ctx, a, b);
                    }
                    let t = parse(&img, x).unwrap_or_else(|e| panic!("{}: {}", ctx, e));
                    for (p, d) in &before {
                        if !touched.iter().any(|t| p == t || p.starts_with(&format!("{}/", t))) {
                            assert!(t.get(p) == Some(d), "{}: {} changed", ctx, p);
                        }
                    }
                }
            }
            // after the sync everything is there
            let s = v.dev.0.borrow();
            let img = cut(&base, &s.log, n, ss, &mut r, 2);
            let t = parse(&img, x).unwrap();
            assert!(t == m, "{} seed {}: {}", tag, seed, diff_trees(&m, &t));
        }
    }
    eprintln!("{} power cuts", cuts);
}

#[test]
fn a_failing_device_stops_writing() {
    for (tag, x, ss, img) in volumes(true) {
        for fuse in 0..60 {
            let mut v = Vfs::open(img.clone(), ss, x);
            let f = v.create("/keep").unwrap();
            v.write(f, 0, &pattern(3, 5000)).unwrap();
            v.sync().unwrap();
            v.dev.0.borrow_mut().fuse = Some(fuse);
            let mut failed = false;
            for i in 0..12 {
                let r = v.create(&format!("/file number {}", i)).and_then(|f| v.write(f, 0, &pattern(i, 3000)));
                failed |= r.is_err() || v.fs.commit(i % 2 == 0).is_err();
            }
            if failed && v.fs.is_dead() {
                assert_eq!(v.create("/more").unwrap_err(), Error::ReadOnly, "{}", tag);
                assert_eq!(v.fs.commit(true).unwrap_err(), Error::ReadOnly);
            }
            let img = v.dev.image();
            check_image(&img, x).unwrap_or_else(|e| panic!("{} fuse {}: {}", tag, fuse, e));
            assert_eq!(parse(&img, x).unwrap()["/keep"], Some(pattern(3, 5000)));
        }
    }
}

#[test]
fn many_entries_grow_the_directory() {
    for (tag, x, ss, img) in volumes(false) {
        let mut v = Vfs::open(img, ss, x);
        let mut m = Tree::new();
        v.mkdir("/d").unwrap();
        m.insert("/d".into(), None);
        for i in 0..700 {
            let p = format!("/d/a rather long name for entry {}", i);
            v.create(&p).unwrap();
            m.insert(p, Some(vec![]));
        }
        v.fs.commit(false).unwrap();
        for i in (0..700).filter(|i| i % 3 != 0) {
            let p = format!("/d/a rather long name for entry {}", i);
            v.unlink(&p).unwrap();
            m.remove(&p);
        }
        for i in 0..300 {
            let p = format!("/d/again {}", i);
            v.create(&p).unwrap();
            m.insert(p, Some(vec![]));
        }
        finish(&format!("many-{}", tag), v, x, &m);
    }
    // the fixed root of FAT12/16 cannot grow
    let mut v = Vfs::open(empty_fat(16, 512, 2, 5000), 512, false);
    let mut n = 0;
    let e = loop {
        match v.create(&format!("/F{}", n)) {
            Ok(_) => n += 1,
            Err(e) => break e,
        }
    };
    assert_eq!((e, n), (Error::NoSpace, 512));
    v.unlink("/F9").unwrap();
    v.create("/G").unwrap();
}

#[test]
fn images_made_by_other_systems() {
    if !have_all(&["mkfs.vfat", "mkfs.exfat", "mcopy", "mmd", "mdel"]) {
        return;
    }
    let mut all: Vec<(String, bool, usize, Vec<u8>)> = Vec::new();
    for (ft, sec, spc) in [(12, 512, 1), (16, 512, 4), (32, 512, 1)] {
        all.push((format!("mkfs{}", ft), false, sec as usize, std::fs::read(make_fat(&format!("rw-mk{}", ft), ft, sec, spc).path).unwrap()));
    }
    let (_, p, _) = exfat_build::mkimg("rw-mkx", 512, 4096, 16, true);
    all.push(("mkfsx".into(), true, 512, std::fs::read(p).unwrap()));
    for (tag, x, ss, img) in all {
        let mut m = parse(&img, x).unwrap();
        let mut v = Vfs::open(img, ss, x);
        assert!(v.tree().unwrap() == m, "{}", tag);
        let mut r = Rng::new(4);
        // every file: cut, grown, removed or moved
        for (i, p) in m.clone().iter().filter(|(_, d)| d.is_some()).map(|(p, _)| p.clone()).enumerate() {
            let f = v.walk(&p).unwrap();
            match i % 4 {
                0 => {
                    let b = pattern(i as u64, 6000);
                    let d = m.get_mut(&p).unwrap().as_mut().unwrap();
                    v.write(f, d.len() as u64, &b).unwrap();
                    d.extend_from_slice(&b);
                }
                1 => {
                    let d = m.get_mut(&p).unwrap().as_mut().unwrap();
                    let n = r.below(d.len() as u64 + 1);
                    v.fs.truncate(f, n, 0).unwrap();
                    d.truncate(n as usize);
                }
                2 => {
                    v.unlink(&p).unwrap();
                    m.remove(&p);
                }
                _ => {
                    let q = format!("/moved {}", i);
                    v.rename(&p, &q).unwrap();
                    let d = m.remove(&p).unwrap();
                    m.insert(q, d);
                }
            }
        }
        assert!(v.tree().unwrap() == m, "{}: {}", tag, diff_trees(&m, &v.tree().unwrap()));
        finish(&format!("other-{}", tag), v, x, &m);
    }
}

#[test]
fn damaged_volumes_do_not_panic() {
    for (k, (tag, x, ss, img)) in volumes(true).into_iter().enumerate() {
        if tag == "fat32" {
            continue;
        }
        let mut r = Rng::new(500 + k as u64);
        let nm = names();
        let mut v = Vfs::open(img, ss, x);
        let mut m = Tree::new();
        for _ in 0..80 {
            step(&mut v, &mut m, &mut r, &nm, 3000);
        }
        let img = v.umount();
        let used: Vec<usize> = (0..img.len()).filter(|i| img[*i] != 0).take(60_000).collect();
        for _ in 0..300 {
            let mut bad = img.clone();
            for _ in 0..1 + r.below(12) {
                let o = used[r.below(used.len() as u64) as usize];
                bad[o] = r.next() as u8;
            }
            let dev = SimDev::new(bad, ss);
            let Ok(fs) = RwFs::open(dev.clone(), 512, x, Config::default()) else { continue };
            if fs.cluster_size() > 1 << 16 {
                continue;
            }
            let Ok(sec) = std::panic::catch_unwind(|| ss) else { continue };
            dev.0.borrow_mut().sector = sec.min(512);
            let mut v = Vfs { fs, dev, now: 0, lazy: true };
            for _ in 0..40 {
                let all: Vec<String> = m.keys().cloned().collect();
                let p = &all[r.below(all.len() as u64) as usize];
                let q = format!("/{}", nm[r.below(nm.len() as u64) as usize]);
                let _ = match r.below(7) {
                    0 => v.unlink(p),
                    1 => v.rmdir(p),
                    2 => v.rename(p, &q),
                    3 => v.create(&q).map(|_| ()),
                    4 => v.mkdir(&format!("{}/x", p)).map(|_| ()),
                    5 => v.fs.commit(true),
                    _ => match v.walk(p) {
                        Ok(i) => {
                            let off = v.fs.size(i).unwrap_or(0).min(1 << 20);
                            let _ = v.write(i, off, &[7; 3000]);
                            v.fs.truncate(i, 100, 0)
                        }
                        Err(e) => Err(e),
                    },
                };
            }
            let _ = v.fs.stat(ROOT);
            let _ = v.fs.commit(true);
        }
    }
}
