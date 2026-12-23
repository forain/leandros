//! Clusters that are given back and used again: by a directory after a file, by a file after a directory, within one batch and over
//! several, with files that lost their name while open. Every file is filled with bytes of its own, so that a byte of another
//! file, or of a directory, shows wherever it turns up: after every commit and after a power cut at any write.
mod common;
use common::rwsim::*;
use common::*;
use fat_core::Error;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

fn volumes() -> Vec<(&'static str, bool, usize, Vec<u8>)> {
    vec![
        ("fat12", false, 512, empty_fat(12, 512, 1, 400)),
        ("fat16", false, 512, empty_fat(16, 512, 2, 4200)),
        ("fat16-2k", false, 2048, empty_fat(16, 2048, 1, 4300)),
        ("fat32", false, 512, empty_fat(32, 512, 1, 66000)),
        ("exfat", true, 512, empty_exfat(512, 1, 600)),
        ("exfat-4k", true, 512, empty_exfat(512, 8, 300)),
        ("exfat-sec4k", true, 4096, empty_exfat(4096, 1, 300)),
    ]
}

/// Rounds of a random test: FATCORE_SEEDS for a long run.
fn seeds(n: u64) -> u64 {
    std::env::var("FATCORE_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(n)
}

/// Fill the volume with one file until `left` clusters are free.
fn fill(v: &mut Vfs, left: u64) {
    let cs = v.fs.cluster_size();
    let f = v.create("/big").unwrap();
    let n = v.fs.free_clusters().unwrap() - left;
    // its content does not matter: only the size is set, and the gap filled
    v.fs.truncate(f, n * cs, 0).unwrap();
    v.sync().unwrap();
    assert_eq!(v.fs.free_clusters().unwrap(), left);
}

#[test]
fn a_directory_that_never_was_on_the_device_leaves_nothing_behind() {
    for (tag, x, ss, img) in volumes() {
        for left in [3, 4] {
            // the directory's cluster goes to a file
            let mut v = Vfs::open(img.clone(), ss, x);
            fill(&mut v, left);
            let cs = v.fs.cluster_size() as usize;
            let f = v.create("/f").unwrap();
            v.sync().unwrap();
            v.mkdir("/d").unwrap();
            v.create("/d/one").unwrap();
            v.unlink("/d/one").unwrap();
            v.rmdir("/d").unwrap();
            let d = pattern(11, left as usize * cs);
            assert_eq!(v.write(f, 0, &d).unwrap(), d.len(), "{}", tag);
            v.sync().unwrap();
            assert!(v.read(f).unwrap() == d, "{} left {}: a directory sector is in the file", tag, left);
            // and to another directory, with other entries
            v.fs.truncate(f, 0, 0).unwrap();
            v.sync().unwrap();
            // (the root may need one of the clusters)
            for i in 0..left - 2 {
                v.mkdir("/d").unwrap();
                v.create("/d/one").unwrap();
                v.unlink("/d/one").unwrap();
                v.rmdir("/d").unwrap();
                v.mkdir(&format!("/e{}", i)).unwrap();
                assert_eq!(v.tree().unwrap().len(), 3 + i as usize, "{}", tag);
            }
            v.sync().unwrap();
            let img = v.umount();
            check_image(&img, x).unwrap_or_else(|e| panic!("{}: {}", tag, e));
            fsck(&img, x, &work(&format!("reuse-dir-{}", tag)));
        }
    }
}

#[test]
fn a_directory_grown_and_removed_in_one_batch() {
    for (tag, x, ss, img) in volumes() {
        let mut v = Vfs::open(img, ss, x);
        let f = v.create("/f").unwrap();
        v.mkdir("/d").unwrap();
        fill(&mut v, 8);
        let cs = v.fs.cluster_size() as usize;
        // more entries than the first cluster holds
        let n = cs / 32 + 4;
        for i in 0..n {
            v.create(&format!("/d/N{}", i)).unwrap();
        }
        for i in 0..n {
            v.unlink(&format!("/d/N{}", i)).unwrap();
        }
        v.rmdir("/d").unwrap();
        let d = pattern(12, 8 * cs);
        assert_eq!(v.write(f, 0, &d).unwrap(), d.len(), "{}", tag);
        v.sync().unwrap();
        assert!(v.read(f).unwrap() == d, "{}", tag);
        let img = v.umount();
        check_image(&img, x).unwrap_or_else(|e| panic!("{}: {}", tag, e));
    }
}

/// An operation that fails after it had taken a cluster for a directory: the next owner of the cluster is another directory.
#[test]
fn an_undone_directory_growth_leaves_nothing_behind() {
    for (tag, x, ss, img) in volumes() {
        let mut v = Vfs::open(img, ss, x);
        v.mkdir("/d").unwrap();
        let cs = v.fs.cluster_size() as usize;
        // entries up to one slot before the end of the cluster, so that a long name begins in it and needs more than one cluster
        let slots = cs / 32 - if x { 0 } else { 2 };
        let per = if x { 3 } else { 1 };
        for i in 0..slots / per {
            v.create(&format!("/d/N{}", i)).unwrap();
        }
        fill(&mut v, 1);
        let long = format!("/d/{}", "n".repeat(250));
        let r = v.create(&long);
        if r.is_ok() {
            v.unlink(&long).unwrap();
        } else {
            assert_eq!(r.unwrap_err(), Error::NoSpace, "{}", tag);
            v.mkdir("/e").unwrap();
        }
        v.sync().unwrap();
        let img = v.umount();
        check_image(&img, x).unwrap_or_else(|e| panic!("{}: {}", tag, e));
        fsck(&img, x, &work(&format!("reuse-undo-{}", tag)));
    }
}

#[test]
fn an_unlinked_file_can_be_cut_and_grown() {
    for (tag, x, ss, img) in volumes() {
        for order in 0..3 {
            let mut v = Vfs::open(img.clone(), ss, x);
            let cs = v.fs.cluster_size();
            let f = v.create("/f").unwrap();
            // in pieces, so that exFAT has a chain too
            let g = v.create("/g").unwrap();
            for i in 0..4u64 {
                v.write(f, i * cs, &vec![0x11; cs as usize]).unwrap();
                v.write(g, i * cs, &vec![0x22; cs as usize]).unwrap();
            }
            v.sync().unwrap();
            v.fs.get(f).unwrap();
            if order == 0 {
                v.fs.truncate(f, cs + 1, 0).unwrap();
            }
            v.unlink("/f").unwrap();
            if order == 1 {
                v.sync().unwrap();
            }
            if order != 0 {
                v.fs.truncate(f, cs + 1, 0).unwrap();
            }
            let d = vec![0x33; 6 * cs as usize];
            assert_eq!(v.write(f, cs + 1, &d), Ok(d.len()), "{} {}", tag, order);
            v.fs.truncate(f, 9 * cs, 0).unwrap();
            v.sync().unwrap();
            let b = v.read(f).unwrap();
            let (a, z) = (cs as usize + 1, 7 * cs as usize + 1);
            assert!(b[..a].iter().all(|c| *c == 0x11) && b[a..z].iter().all(|c| *c == 0x33) && b[z..].iter().all(|c| *c == 0), "{}", tag);
            assert_eq!(v.read(g).unwrap(), vec![0x22; 4 * cs as usize]);
            v.fs.put(f);
            let img = v.umount();
            let r = check_image(&img, x).unwrap_or_else(|e| panic!("{}: {}", tag, e));
            assert!(!r.dirty && r.lost == 0);
            fsck(&img, x, &work(&format!("reuse-orphan-{}", tag)));
        }
    }
}

// ── random operations ──────────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Model {
    t: Tree,
    /// Open files without a name: inode, content, byte.
    orphans: Vec<(u64, Vec<u8>, u8)>,
    /// Byte the newest file is filled with (1..=255).
    id: u8,
    ids: BTreeMap<String, u8>,
    touched: BTreeSet<String>,
}

const NAMES: [&str; 7] = ["A", "B", "c.txt", "a longer name.text", "a longer nome.text", "D", "e"];
const BIG: &str = "/big";

impl Model {
    fn some(&self, r: &mut Rng, dir: bool) -> Option<String> {
        let v: Vec<&String> = self.t.iter().filter(|(p, d)| d.is_none() == dir && *p != BIG).map(|(p, _)| p).collect();
        v.get(r.below(v.len().max(1) as u64) as usize).map(|p| p.to_string())
    }
    fn path(&self, r: &mut Rng) -> String {
        let d = if r.below(3) == 0 { None } else { self.some(r, true).filter(|d| d.matches('/').count() < 3) };
        format!("{}/{}", d.unwrap_or_default(), NAMES[r.below(NAMES.len() as u64) as usize])
    }
    /// The entry `p` finds, whatever its case.
    fn has(&self, p: &str) -> Option<String> {
        self.t.keys().find(|k| k.eq_ignore_ascii_case(p)).cloned()
    }
    fn kids(&self, p: &str) -> bool {
        self.t.keys().any(|k| k.starts_with(&format!("{}/", p)))
    }
}

/// "No space" is only true when there is none.
fn full(v: &mut Vfs, bytes: u64, ctx: &str) {
    let need = bytes.div_ceil(v.fs.cluster_size());
    let free = v.fs.free_clusters().unwrap();
    assert!(free < need, "{}: no space for {} clusters, {} are free", ctx, need, free);
}

fn change(v: &mut Vfs, r: &mut Rng, ino: u64, d: &mut Vec<u8>, id: u8, ctx: &str) {
    let cs = v.fs.cluster_size();
    if r.below(3) > 0 {
        let off = if r.below(5) > 0 { d.len() as u64 } else { r.below(d.len() as u64 + 2 * cs) };
        let b = vec![id; 1 + r.below(4 * cs) as usize];
        match v.write(ino, off, &b) {
            Ok(n) => {
                let end = off as usize + n;
                d.resize(end.max(d.len()), 0);
                d[off as usize..end].fill(id);
            }
            Err(Error::NoSpace) => full(v, off + 1, ctx),
            Err(e) => panic!("{}: write: {}", ctx, e),
        }
    } else {
        let n = if r.below(3) == 0 { 0 } else { r.below(d.len() as u64 + cs) };
        let t = v.tick();
        match v.fs.truncate(ino, n, t) {
            Ok(()) => d.resize(n as usize, 0),
            Err(Error::NoSpace) => full(v, n, ctx),
            Err(e) => panic!("{}: truncate: {}", ctx, e),
        }
    }
}

fn step(v: &mut Vfs, m: &mut Model, r: &mut Rng, ctx: &str) {
    match r.below(100) {
        k @ 0..=39 => {
            let p = m.path(r);
            let is_dir = k >= 22;
            let old = m.has(&p);
            match if is_dir { v.mkdir(&p) } else { v.create(&p) } {
                Ok(_) => {
                    assert!(old.is_none(), "{}: {} was there", ctx, p);
                    m.id = m.id % 255 + 1;
                    m.ids.insert(p.clone(), m.id);
                    m.t.insert(p.clone(), (!is_dir).then(Vec::new));
                    m.touched.insert(p);
                }
                Err(Error::Exists) => assert!(old.is_some(), "{}: {} is not there", ctx, p),
                Err(Error::NoSpace) => {}
                Err(e) => panic!("{}: create {}: {}", ctx, p, e),
            }
        }
        40..=61 => {
            let Some(p) = m.some(r, false) else { return };
            let (i, id) = (v.walk(&p).unwrap(), m.ids[&p]);
            change(v, r, i, m.t.get_mut(&p).unwrap().as_mut().unwrap(), id, ctx);
            m.touched.insert(p);
        }
        62..=73 => {
            let Some(p) = m.some(r, false) else { return };
            let i = v.walk(&p).unwrap();
            let open = r.below(3) == 0;
            if open {
                v.fs.get(i).unwrap();
            }
            v.unlink(&p).unwrap();
            let d = m.t.remove(&p).unwrap().unwrap();
            if open {
                m.orphans.push((i, d, m.ids[&p]));
            }
            m.touched.insert(p);
        }
        74..=83 => {
            let Some(p) = m.some(r, true) else { return };
            let kids = m.kids(&p);
            // a directory can be open too
            let i = v.walk(&p).unwrap();
            let open = !kids && r.below(4) == 0;
            if open {
                v.fs.get(i).unwrap();
            }
            match v.rmdir(&p) {
                Ok(()) => {
                    assert!(!kids, "{}: {}", ctx, p);
                    m.t.remove(&p);
                    m.touched.insert(p);
                }
                Err(e) => assert!(kids && e == Error::NotEmpty, "{}: rmdir {}: {}", ctx, p, e),
            }
            if open {
                if r.below(2) == 0 {
                    let _ = v.fs.commit(false);
                }
                v.fs.put(i);
            }
        }
        84..=93 => {
            let dir = r.below(3) == 0;
            let Some(a) = m.some(r, dir) else { return };
            let b = m.path(r);
            let hit = m.has(&b).filter(|h| *h != a);
            let old = hit.as_ref().filter(|h| m.t[*h].is_some()).map(|h| v.walk(h).unwrap());
            if let Some(i) = old {
                v.fs.get(i).unwrap();
            }
            match v.rename(&a, &b) {
                Ok(()) => {
                    // a replaced name keeps its spelling
                    let to = hit.unwrap_or_else(|| b.clone());
                    if a != to {
                        let gone = m.t.remove(&to).flatten();
                        if let Some(i) = old {
                            m.orphans.push((i, gone.unwrap(), m.ids[&to]));
                        }
                        let sub: Vec<String> = m.t.keys().filter(|k| **k == a || k.starts_with(&format!("{}/", a))).cloned().collect();
                        for k in sub {
                            let n = format!("{}{}", to, &k[a.len()..]);
                            let (d, id) = (m.t.remove(&k).unwrap(), m.ids[&k]);
                            m.t.insert(n.clone(), d);
                            m.ids.insert(n, id);
                        }
                    }
                    m.touched.extend([a, to]);
                }
                Err(Error::BadName | Error::NotEmpty | Error::IsDir | Error::NotDir | Error::NoSpace) => {
                    if let Some(i) = old {
                        v.fs.put(i);
                    }
                }
                Err(e) => panic!("{}: rename {} {}: {}", ctx, a, b, e),
            }
        }
        _ => {
            if m.orphans.is_empty() {
                return;
            }
            let k = r.below(m.orphans.len() as u64) as usize;
            if r.below(3) == 0 || m.orphans.len() > 3 {
                v.fs.put(m.orphans.swap_remove(k).0);
            } else {
                let (i, d, id) = &mut m.orphans[k];
                change(v, r, *i, d, *id, ctx);
            }
        }
    }
}

/// The device after a commit: exactly the model, no cluster lost or used twice.
fn same_on_device(v: &mut Vfs, m: &Model, x: bool, ctx: &str) {
    let img = v.dev.0.borrow();
    let rep = check_image(&img.img, x).unwrap_or_else(|e| panic!("{}: {}", ctx, e));
    assert!(rep.twice.is_empty(), "{}: {:?}", ctx, rep.twice);
    let t = parse(&img.img, x).unwrap_or_else(|e| panic!("{}: {}", ctx, e));
    assert!(t == m.t, "{} on the device: {}", ctx, diff_trees(&m.t, &t));
    drop(img);
    if m.orphans.is_empty() {
        assert_eq!(rep.lost, 0, "{}", ctx);
    }
    for (i, d, _) in &m.orphans {
        assert!(&v.read(*i).unwrap() == d, "{}: a file without a name changed", ctx);
    }
}

/// A file holds bytes of one file (and zeros where nothing was written), a directory only names that were given.
fn no_foreign_data(t: &Tree, ctx: &str) {
    // fsck.fat gives names to lost clusters
    for (p, d) in t.iter().filter(|(p, _)| *p != BIG && !p.starts_with("/FSCK")) {
        let n = p.rsplit('/').next().unwrap();
        assert!(NAMES.iter().any(|k| k.eq_ignore_ascii_case(n)), "{}: name {:?}", ctx, p);
        let mut b: Vec<u8> = d.iter().flatten().copied().filter(|b| *b != 0).collect();
        b.dedup();
        assert!(b.len() < 2, "{}: {} holds data of {:?}", ctx, p, &b[..b.len().min(8)]);
    }
}

#[test]
fn clusters_change_hands_and_the_device_follows_the_model() {
    for (k, (tag, x, ss, img)) in volumes().into_iter().enumerate() {
        let (seeds, steps) = if tag == "fat32" { (1, 1500) } else { (seeds(6), 2500) };
        for seed in 0..seeds {
            let mut r = Rng::new(9000 + 1000 * k as u64 + seed);
            let mut v = Vfs::open(img.clone(), ss, x);
            fill(&mut v, 12 + 10 * (seed % 10));
            let mut m = Model::default();
            m.t = v.tree().unwrap();
            for i in 0..steps {
                let ctx = format!("{} seed {} step {}", tag, seed, i);
                step(&mut v, &mut m, &mut r, &ctx);
                match r.below(if tag == "fat32" { 60 } else { 15 }) {
                    0 => {
                        v.sync().unwrap();
                        same_on_device(&mut v, &m, x, &ctx);
                    }
                    1 => v.fs.commit(false).unwrap(),
                    2 => {
                        v.fs.drop_dirs();
                    }
                    _ => {}
                }
            }
            for (i, ..) in m.orphans.drain(..) {
                v.fs.put(i);
            }
            let img = v.umount();
            let rep = check_image(&img, x).unwrap_or_else(|e| panic!("{}: {}", tag, e));
            assert!(!rep.dirty && rep.lost == 0, "{}", tag);
            assert!(parse(&img, x).unwrap() == m.t, "{}", tag);
            fsck(&img, x, &work(&format!("reuse-model-{}", tag)));
        }
    }
}

/// Let fsck repair the volume and return it.
fn repair(img: &[u8], x: bool, dir: &Path) -> Option<Vec<u8>> {
    let tool = if x { "fsck.exfat" } else { "fsck.fat" };
    if !have(tool) {
        return None;
    }
    let p = dir.join("cut");
    std::fs::write(&p, img).unwrap();
    let (rc, out) = run_rc(Command::new(tool).arg(if x { "-y" } else { "-a" }).arg(&p));
    assert!(rc == 0 || rc == 1, "{}: {}", rc, out);
    let (rc, out) = run_rc(Command::new(tool).arg("-n").arg(&p));
    assert_eq!(rc, 0, "after the repair: {}", out);
    Some(std::fs::read(&p).unwrap())
}

#[test]
fn power_cuts_while_clusters_change_hands() {
    let (mut cuts, mut repaired) = (0, 0);
    for (k, (tag, x, ss, img)) in volumes().into_iter().enumerate() {
        let (seeds, every) = if tag == "fat32" { (1, 17) } else { (seeds(10), 1) };
        let dir = work(&format!("reuse-cut-{}", tag));
        // a FAT12 entry can lie in two sectors: nothing helps when they are torn (see rw.rs)
        let whole = if tag == "fat12" {
            let v = fat_core::fat::FatVolume::open(&img[..]).unwrap();
            let g = v.geometry();
            g.fat_off..g.fat_off + 2 * g.fat_bytes()
        } else {
            0..0
        };
        for seed in 0..seeds {
            let mut r = Rng::new(77_000 + 1000 * k as u64 + seed);
            let mut v = Vfs::open(img.clone(), ss, x);
            fill(&mut v, 14 + 6 * (seed % 10));
            let mut m = Model::default();
            m.t = v.tree().unwrap();
            let ctx = format!("{} seed {}", tag, seed);
            for _ in 0..40 {
                step(&mut v, &mut m, &mut r, &ctx);
            }
            v.sync().unwrap();
            m.touched.clear();
            let base = v.dev.image();
            v.dev.0.borrow_mut().record = true;
            // (position in the log, what is safe from there on, what the operations until the next one touched)
            let mut safe = vec![(0usize, m.t.clone(), BTreeSet::new())];
            for i in 0..60 {
                step(&mut v, &mut m, &mut r, &ctx);
                match r.below(12) {
                    0 => v.fs.commit(false).unwrap(),
                    1 => {
                        v.sync().unwrap();
                        safe.last_mut().unwrap().2 = std::mem::take(&mut m.touched);
                        safe.push((v.dev.0.borrow().log.len(), m.t.clone(), BTreeSet::new()));
                        same_on_device(&mut v, &m, x, &format!("{} step {}", ctx, i));
                    }
                    _ => {}
                }
            }
            v.sync().unwrap();
            safe.last_mut().unwrap().2 = std::mem::take(&mut m.touched);
            let n = v.dev.0.borrow().log.len();
            for at in (0..=n).step_by(every) {
                for mode in 0..3 {
                    let c = cut(&base, &v.dev.0.borrow().log, at, ss, &mut r, mode, &whole);
                    cuts += 1;
                    let ctx = format!("{} cut {}/{} mode {}", ctx, at, n, mode);
                    let (_, before, touched) = safe.iter().rev().find(|s| s.0 <= at).unwrap();
                    let judge = |img: &[u8], ctx: &str| {
                        let t = parse(img, x).unwrap_or_else(|e| panic!("{}: {}", ctx, e));
                        no_foreign_data(&t, ctx);
                        for (p, d) in before {
                            if !touched.iter().any(|t| p == t || p.starts_with(&format!("{}/", t))) {
                                assert!(t.get(p) == Some(d), "{}: {} changed", ctx, p);
                            }
                        }
                    };
                    let rep = check_image(&c, x).unwrap_or_else(|e| panic!("{}: {}", ctx, e));
                    for (a, b) in &rep.twice {
                        // only a move shows a file under two names
                        assert!(touched.iter().any(|t| a.starts_with(t.as_str())) && touched.iter().any(|t| b.starts_with(t.as_str())), "{}: {} and {}", ctx, a, b);
                    }
                    judge(&c, &ctx);
                    // the tools' verdict on some of them
                    if r.below(if tag == "fat32" { 10 } else { 40 }) == 0 && rep.twice.is_empty() {
                        if let Some(c) = repair(&c, x, &dir) {
                            repaired += 1;
                            // fsck.exfat leaves lost clusters marked
                            if let Err(e) = check_image(&c, x) {
                                assert!(x && e.contains("lost clusters"), "{} repaired: {}", ctx, e);
                            }
                            judge(&c, &format!("{} repaired", ctx));
                        }
                    }
                }
            }
        }
    }
    eprintln!("{} power cuts, {} volumes repaired", cuts, repaired);
}
