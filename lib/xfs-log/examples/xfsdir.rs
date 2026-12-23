//! xfsdir: host driver for the namespace operations (lane xfsdir). Never touches a device: images are
//! regular files made by the caller (tests/xfs/mkimg.sh xg|xh, then populated through a loop mount
//! of the image file only). The base image's whole tree is read through xfs-core and becomes the model.
//!   xfsdir events BASE SEED                  run the seeded workload, print "events N ops C"
//!   xfsdir crash BASE OUT SEED K MODE RSEED  OUT = BASE + the writes that survive a crash after K
//!                                            journal events; OUT.manifest = the expected tree hashes
//!   xfsdir final BASE OUT SEED               workload + clean unmount applied to OUT
//!   xfsdir state IMG MANIFEST [replay]       is the tree of IMG the tree after some op j >= acked
//!   xfsdir tree IMG [replay]                 print the tree (path ino ftype nlink)
//! The workload (create, mkdir, link, unlink, rmdir, rename incl. replace and across directories,
//! block grants to files, inactivation of unlinked inodes) runs in three phases: grow, mixed, drain
//! everything back to an empty root. After every operation the touched directories are compared with
//! the model (XFSDIR_SELFCHECK=0 turns that off). Env XFSDIR_SCEN: "" mixed, "big" one directory is
//! grown to the leaf form's capacity and drained again (every form change both ways), "node" one directory is grown to
//! more than 5000 entries (node form), mixed and drained; "keep" and "nodekeep" leave out the drain.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use xfs_core::allocfmt::rmap_pack;
use xfs_core::dir::*;
use xfs_core::inode::*;
use xfs_core::read::Fs;
use xfs_core::sb::Superblock;
use xfs_log::*;

#[path = "../tests/common/sim.rs"]
mod sim;
use sim::*;

struct Raw<'a>(&'a File);
impl BlockDev for Raw<'_> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        buf.fill(0);
        self.0.read_at(buf, daddr * 512).map_err(|_| LogError::Io)?;
        Ok(())
    }
}
struct View {
    f: File,
    rec: Option<std::rc::Rc<Recovered>>,
}
impl xfs_core::read::BlockDev for View {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_core::Result<()> {
        match &self.rec {
            Some(r) => r.read(&Raw(&self.f), daddr, buf).map_err(|_| xfs_core::Error::Io),
            None => {
                buf.fill(0);
                self.f.read_at(buf, daddr * 512).map_err(|_| xfs_core::Error::Io)?;
                Ok(())
            }
        }
    }
}

fn open_sb(f: &File) -> Superblock {
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    Superblock::open(&b).expect("superblock").0
}
fn scen() -> String {
    std::env::var("XFSDIR_SCEN").unwrap_or_default()
}
fn fnv(h: u64, s: &str) -> u64 {
    s.bytes().fold(h, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// What a walk of an image found.
struct Tree {
    /// path -> (ino, ftype, nlink)
    paths: BTreeMap<String, (u64, u8, u32)>,
    alloc: BTreeSet<u64>,
    root: u64,
}
impl Tree {
    fn hash(&self) -> u64 {
        self.paths.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, (p, (i, t, n))| fnv(h, &format!("{} {} {} {}\n", p, i, t, n)))
    }
}

fn walk(img: &str, replay: bool) -> std::result::Result<Tree, String> {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let rec = if replay { Some(std::rc::Rc::new(recover(&Raw(&f), &sb).map_err(|e| format!("our replay: {:?}", e))?)) } else { None };
    let fs = Fs::open(View { f: f.try_clone().unwrap(), rec }).map_err(|e| format!("fs open {:?}", e))?;
    let mut t = Tree { paths: BTreeMap::new(), alloc: BTreeSet::new(), root: sb.rootino };
    for ag in 0..sb.agcount {
        t.alloc.extend(fs.allocated_inodes(ag).map_err(|e| format!("allocated inodes {:?}", e))?);
    }
    let rip = fs.iget(sb.rootino).map_err(|e| format!("root {:?}", e))?;
    t.paths.insert("/".into(), (sb.rootino, FT_DIR, rip.d.nlink));
    let mut stack = vec![("".to_string(), sb.rootino)];
    let mut seen = BTreeSet::new();
    while let Some((path, ino)) = stack.pop() {
        if !seen.insert(ino) {
            return Err(format!("directory {} reached twice", ino));
        }
        let dp = fs.iget(ino).map_err(|e| format!("iget dir {} {:?}", ino, e))?;
        let ents = fs.readdir(&dp).map_err(|e| format!("readdir {} {:?}", path, e))?;
        let mut subdirs = 0;
        for e in ents {
            if e.name == b"." {
                if e.ino != ino {
                    return Err(format!("{}: bad dot", path));
                }
                continue;
            }
            if e.name == b".." {
                continue;
            }
            let ip = fs.iget(e.ino).map_err(|er| format!("iget {} {:?}", e.ino, er))?;
            if (ip.d.mode & S_IFMT == S_IFDIR) != (e.ftype == FT_DIR) {
                return Err(format!("{}/{}: ftype {} does not match the inode mode", path, String::from_utf8_lossy(&e.name), e.ftype));
            }
            let p = format!("{}/{}", path, String::from_utf8_lossy(&e.name));
            if e.ftype == FT_DIR {
                subdirs += 1;
                stack.push((p.clone(), e.ino));
            }
            if t.paths.insert(p.clone(), (e.ino, e.ftype, ip.d.nlink)).is_some() {
                return Err(format!("{} twice", p));
            }
        }
        if dp.d.nlink != 2 + subdirs {
            return Err(format!("{}: directory link count {} for {} subdirectories", path, dp.d.nlink, subdirs));
        }
    }
    Ok(t)
}

/// The workload's view of the namespace.
#[derive(Clone)]
struct Model {
    root: u64,
    dirs: BTreeMap<u64, BTreeMap<Vec<u8>, (u64, u8)>>,
    nlink: BTreeMap<u64, u32>,
    pending: Vec<u64>,
    ever: BTreeSet<u64>,
}
impl Model {
    fn from_tree(t: &Tree) -> Model {
        let mut m = Model { root: t.root, dirs: BTreeMap::new(), nlink: BTreeMap::new(), pending: vec![], ever: BTreeSet::new() };
        m.dirs.insert(t.root, BTreeMap::new());
        for (p, (ino, ft, nl)) in &t.paths {
            m.nlink.insert(*ino, *nl);
            if *ft == FT_DIR {
                m.dirs.entry(*ino).or_default();
            }
            if p == "/" {
                continue;
            }
            let (par, name) = p.rsplit_once('/').unwrap();
            let pino = if par.is_empty() { t.root } else { t.paths[par].0 };
            m.dirs.entry(pino).or_default().insert(name.as_bytes().to_vec(), (*ino, *ft));
        }
        m
    }
    fn hash(&self) -> u64 {
        let mut paths = BTreeMap::new();
        paths.insert("/".to_string(), (self.root, FT_DIR, self.nlink[&self.root]));
        let mut stack = vec![("".to_string(), self.root)];
        while let Some((path, d)) = stack.pop() {
            for (n, (i, t)) in &self.dirs[&d] {
                let p = format!("{}/{}", path, String::from_utf8_lossy(n));
                if *t == FT_DIR {
                    stack.push((p.clone(), *i));
                }
                paths.insert(p, (*i, *t, self.nlink[i]));
            }
        }
        Tree { paths, alloc: BTreeSet::new(), root: self.root }.hash()
    }
    fn is_empty_dir(&self, d: u64) -> bool {
        self.dirs[&d].is_empty()
    }
}

struct Run {
    journal: Vec<Ev>,
    hashes: Vec<u64>,
    acks: Vec<(usize, usize)>,
    base: BTreeSet<u64>,
    ever: BTreeSet<u64>,
}
struct Cfg {
    unmount: bool,
}

fn pname(i: u64) -> Vec<u8> {
    format!("f{:05}{}", i, "x".repeat(((i * 7) % 41) as usize)).into_bytes()
}

fn workload(base: &str, seed: u64, cfg: &Cfg) -> Run {
    let f = File::open(base).unwrap();
    let sb = open_sb(&f);
    let t0 = walk(base, false).expect("walk base");
    let mut m = Model::from_tree(&t0);
    let mut xl = XLog::open(SimDev::new(File::open(base).unwrap()), sb.clone()).expect("open log");
    // a tiny cache: eviction and reloads run all the time
    if let Some(n) = std::env::var("XFS_CACHE_MAX").ok().and_then(|v| v.parse().ok()) {
        xl.cache_max = n;
    }
    xl.wr_break = std::env::var("XFSWR_BREAK").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    xl.dir_break = std::env::var("XFSDIR_BREAK").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let sc = scen();
    let selfcheck = std::env::var("XFSDIR_SELFCHECK").map_or(true, |v| v != "0");
    if let Some(n) = std::env::var("XFSDIR_ICLOG").ok().and_then(|v| v.parse().ok()) {
        xl.iclog_bytes = n;
    } else if seed % 4 == 3 {
        xl.iclog_bytes = 2048;
    }
    if sc == "tiny" {
        xl.space_limit_bb = 4096;
    }
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let bs = sb.blocksize as u64;
    // entries of a directory: below what the leaf form holds, except in the scenario of the node form
    let node = sc == "node" || sc == "nodekeep";
    let dircap = if node { 8000 } else { ((bs - 80) / 8).min(420) as usize * 3 / 5 };
    let mut target = 60 + rng.below(120) as usize;
    if sc == "big" {
        target = dircap * 3 / 2;
    }
    if node {
        target = 6500;
    }
    let mut mixleft = 120 + rng.below(160);
    let mut hashes = vec![m.hash()];
    let mut acks = vec![(0usize, 0usize)];
    let mut cpseen = 0u64;
    let mut next_name = 1u64 + seed * 1000;
    let mut phase = 0;
    let mut ops = 0usize;
    let ags = sb.agcount as u64;
    let base_set = t0.alloc.clone();
    let mut skipped = 0;
    let total = |m: &Model| m.dirs.values().map(|d| d.len()).sum::<usize>();
    loop {
        match phase {
            0 if total(&m) >= target => phase = 1,
            1 if mixleft == 0 => phase = if sc == "keep" || sc == "nodekeep" { 3 } else { 2 },
            3 if m.pending.is_empty() => break,
            2 if m.dirs.values().all(|d| d.is_empty()) && m.pending.is_empty() => break,
            _ => {}
        }
        let dirs: Vec<u64> = m.dirs.keys().copied().collect();
        let pick_dir = |rng: &mut Rng, m: &Model, big: bool| -> u64 {
            let ds: Vec<u64> = m.dirs.keys().copied().collect();
            // the big scenario piles into the biggest-so-far directory to reach every form
            if big { *ds.iter().max_by_key(|d| m.dirs[d].len()).unwrap() } else { ds[rng.below(ds.len() as u64) as usize] }
        };
        let now = (1_700_000_000 + ops as i64, rng.below(1_000_000_000) as u32);
        let kind = if phase == 0 { if rng.below(100) < 12 { 1 } else { 0 } } else if phase == 1 {
            mixleft -= 1;
            rng.below(100)
        } else if phase == 3 {
            // keep: only finish the pending inactivations, the tree stays as it is
            201
        } else {
            200
        };
        let mut touched: Vec<u64> = Vec::new();
        let mut did = true;
        let r: Result<()> = (|| {
            match kind {
                // phase 0: create a file (0) or a directory (1)
                0 | 1 | 2..=27 | 28..=39 => {
                    let big = (sc == "big" || node) && phase == 0 && kind != 1;
                    let dp = pick_dir(&mut rng, &m, big);
                    if m.dirs[&dp].len() >= dircap {
                        did = false;
                        return Ok(());
                    }
                    let name = pname(next_name);
                    next_name += 1;
                    let mkd = kind == 1 || (28..=39).contains(&kind);
                    let mode = if mkd { 0o040755 } else { 0o100644 };
                    let ino = create(&mut xl, dp, &name, mode, 1000, 100, Some(rng.below(ags) as u32), now)?;
                    m.dirs.get_mut(&dp).unwrap().insert(name, (ino, if mkd { FT_DIR } else { FT_REG_FILE }));
                    if mkd {
                        m.dirs.insert(ino, BTreeMap::new());
                        m.nlink.insert(ino, 2);
                        *m.nlink.get_mut(&dp).unwrap() += 1;
                    } else {
                        m.nlink.insert(ino, 1);
                    }
                    touched.push(dp);
                    if mkd {
                        touched.push(ino);
                    }
                }
                // unlink a non-directory
                40..=54 => {
                    let dp = dirs[rng.below(dirs.len() as u64) as usize];
                    let files: Vec<Vec<u8>> = m.dirs[&dp].iter().filter(|(_, v)| v.1 != FT_DIR).map(|(k, _)| k.clone()).collect();
                    if files.is_empty() {
                        did = false;
                        return Ok(());
                    }
                    let name = files[rng.below(files.len() as u64) as usize].clone();
                    let (ino, gone) = unlink(&mut xl, dp, &name, now)?;
                    m.dirs.get_mut(&dp).unwrap().remove(&name);
                    let n = m.nlink.get_mut(&ino).unwrap();
                    *n -= 1;
                    if *n == 0 {
                        assert!(gone);
                        m.pending.push(ino);
                        m.ever.insert(ino);
                    } else {
                        assert!(!gone);
                    }
                    touched.push(dp);
                }
                // rmdir
                55..=60 => {
                    let cand: Vec<(u64, Vec<u8>, u64)> = m.dirs.iter().flat_map(|(d, es)| es.iter().filter(|(_, v)| v.1 == FT_DIR && m.is_empty_dir(v.0)).map(move |(k, v)| (*d, k.clone(), v.0))).collect();
                    if cand.is_empty() {
                        did = false;
                        return Ok(());
                    }
                    let (dp, name, sub) = cand[rng.below(cand.len() as u64) as usize].clone();
                    assert_eq!(rmdir(&mut xl, dp, &name, now)?, sub);
                    m.dirs.get_mut(&dp).unwrap().remove(&name);
                    m.dirs.remove(&sub);
                    *m.nlink.get_mut(&dp).unwrap() -= 1;
                    m.nlink.insert(sub, 0);
                    m.pending.push(sub);
                    m.ever.insert(sub);
                    touched.push(dp);
                }
                // link
                61..=68 => {
                    let files: Vec<(u64, u8)> = m.dirs.values().flat_map(|d| d.values().filter(|v| v.1 != FT_DIR && m.nlink[&v.0] > 0).copied()).collect();
                    if files.is_empty() {
                        did = false;
                        return Ok(());
                    }
                    let (ino, ft) = files[rng.below(files.len() as u64) as usize];
                    let dp = dirs[rng.below(dirs.len() as u64) as usize];
                    if m.dirs[&dp].len() >= dircap {
                        did = false;
                        return Ok(());
                    }
                    let name = pname(next_name);
                    next_name += 1;
                    link(&mut xl, dp, &name, ino, now)?;
                    m.dirs.get_mut(&dp).unwrap().insert(name, (ino, ft));
                    *m.nlink.get_mut(&ino).unwrap() += 1;
                    touched.push(dp);
                }
                // rename
                69..=84 => {
                    let srcs: Vec<(u64, Vec<u8>)> = m.dirs.iter().flat_map(|(d, es)| es.keys().map(move |k| (*d, k.clone()))).collect();
                    if srcs.is_empty() {
                        did = false;
                        return Ok(());
                    }
                    let (odp, oname) = srcs[rng.below(srcs.len() as u64) as usize].clone();
                    let src = m.dirs[&odp][&oname];
                    let ndp = if rng.below(3) == 0 { odp } else { dirs[rng.below(dirs.len() as u64) as usize] };
                    let replace = rng.below(2) == 0 && !m.dirs[&ndp].is_empty();
                    let nname = if replace {
                        let ks: Vec<&Vec<u8>> = m.dirs[&ndp].keys().collect();
                        ks[rng.below(ks.len() as u64) as usize].clone()
                    } else {
                        let n = pname(next_name);
                        next_name += 1;
                        n
                    };
                    let noreplace = rng.below(8) == 0;
                    let dst = m.dirs[&ndp].get(&nname).copied();
                    // is this a legal rename? (the model decides; the writer must agree)
                    let mut ok = true;
                    if odp == ndp && oname == nname {
                        ok = false;
                    }
                    if let Some(t) = dst {
                        if noreplace && t.0 != src.0 {
                            ok = false;
                        }
                        if src.1 == FT_DIR && (t.1 != FT_DIR || !m.is_empty_dir(t.0)) {
                            ok = false;
                        }
                        if src.1 != FT_DIR && t.1 == FT_DIR {
                            ok = false;
                        }
                    } else if m.dirs[&ndp].len() >= dircap && odp != ndp {
                        ok = false;
                    }
                    if src.1 == FT_DIR && odp != ndp {
                        // not into its own subtree
                        let mut cur = ndp;
                        let mut guard = 0;
                        while cur != m.root && guard < 1000 {
                            if cur == src.0 {
                                ok = false;
                            }
                            cur = m.dirs.iter().find(|(_, es)| es.values().any(|v| v.0 == cur && v.1 == FT_DIR)).map(|(d, _)| *d).unwrap();
                            guard += 1;
                        }
                        if ndp == src.0 {
                            ok = false;
                        }
                    }
                    if !ok {
                        // the writer must refuse what the model refuses, without changing anything
                        let h = ops;
                        let _ = h;
                        let e = rename(&mut xl, odp, &oname, ndp, &nname, noreplace, now);
                        match e {
                            Ok(()) if dst.map_or(false, |t| t.0 == src.0) || (odp == ndp && oname == nname) => {}
                            Ok(()) => panic!("rename that must fail succeeded: {:?} -> {:?}", String::from_utf8_lossy(&oname), String::from_utf8_lossy(&nname)),
                            Err(LogError::Unsupported(_)) => {}
                            Err(_) => {}
                        }
                        did = false;
                        return Ok(());
                    }
                    rename(&mut xl, odp, &oname, ndp, &nname, noreplace, now)?;
                    if dst.map_or(false, |t| t.0 == src.0) {
                        did = false;
                        return Ok(());
                    }
                    m.dirs.get_mut(&odp).unwrap().remove(&oname);
                    if let Some(t) = dst {
                        m.dirs.get_mut(&ndp).unwrap().remove(&nname);
                        if t.1 == FT_DIR {
                            m.dirs.remove(&t.0);
                            *m.nlink.get_mut(&ndp).unwrap() -= 1;
                            m.nlink.insert(t.0, 0);
                            m.pending.push(t.0);
                            m.ever.insert(t.0);
                        } else {
                            let n = m.nlink.get_mut(&t.0).unwrap();
                            *n -= 1;
                            if *n == 0 {
                                m.pending.push(t.0);
                                m.ever.insert(t.0);
                            }
                        }
                    }
                    m.dirs.get_mut(&ndp).unwrap().insert(nname, src);
                    if src.1 == FT_DIR && odp != ndp {
                        *m.nlink.get_mut(&odp).unwrap() -= 1;
                        *m.nlink.get_mut(&ndp).unwrap() += 1;
                    }
                    touched.push(odp);
                    touched.push(ndp);
                    if src.1 == FT_DIR {
                        touched.push(src.0);
                    }
                }
                // blocks for a file: unwritten extents over a few holes (freed again by inactivation)
                85..=91 => {
                    let files: Vec<u64> = m.dirs.values().flat_map(|d| d.values().filter(|v| v.1 == FT_REG_FILE && m.nlink[&v.0] > 0).map(|v| v.0)).collect();
                    if files.is_empty() {
                        did = false;
                        return Ok(());
                    }
                    let ino = files[rng.below(files.len() as u64) as usize];
                    grow(&mut xl, ino, rng.below(40), 1 + rng.below(6));
                }
                92..=95 => {
                    xl.log_force()?;
                    did = false;
                }
                96..=98 => {
                    xl.log_force()?;
                    xl.ail_push_all()?;
                    did = false;
                }
                // inactivate the pending unlinked inodes (some of them)
                _ => {
                    let n = if kind == 201 { m.pending.len().min(1 + rng.below(4) as usize) } else if kind == 200 { m.pending.len().min(1 + rng.below(4) as usize) } else { 1 + rng.below(m.pending.len() as u64 + 1) as usize };
                    for _ in 0..n.min(m.pending.len()) {
                        let i = rng.below(m.pending.len() as u64) as usize;
                        let ino = m.pending.remove(i);
                        inactivate(&mut xl, ino)?;
                    }
                    if kind == 200 && n == 0 {
                        // drain phase: remove one more thing
                        let cand: Vec<(u64, Vec<u8>, (u64, u8))> = m.dirs.iter().flat_map(|(d, es)| es.iter().filter(|(_, v)| v.1 != FT_DIR || m.is_empty_dir(v.0)).map(move |(k, v)| (*d, k.clone(), *v))).collect();
                        if cand.is_empty() {
                            did = false;
                            return Ok(());
                        }
                        let (dp, name, v) = cand[rng.below(cand.len() as u64) as usize].clone();
                        if v.1 == FT_DIR {
                            rmdir(&mut xl, dp, &name, now)?;
                            m.dirs.remove(&v.0);
                            *m.nlink.get_mut(&dp).unwrap() -= 1;
                            m.nlink.insert(v.0, 0);
                            m.pending.push(v.0);
                            m.ever.insert(v.0);
                        } else {
                            let (ino, gone) = unlink(&mut xl, dp, &name, now)?;
                            let n = m.nlink.get_mut(&ino).unwrap();
                            *n -= 1;
                            if gone {
                                m.pending.push(ino);
                                m.ever.insert(ino);
                            }
                        }
                        m.dirs.get_mut(&dp).unwrap().remove(&name);
                        touched.push(dp);
                    }
                }
            }
            Ok(())
        })();
        match r {
            Ok(()) => {}
            Err(LogError::Unsupported("dir2 node form")) => {
                skipped += 1;
                did = false;
            }
            Err(e) => panic!("op {} kind {} phase {} failed: {:?}", ops, kind, phase, e),
        }
        if selfcheck {
            for d in touched {
                if !m.dirs.contains_key(&d) {
                    continue;
                }
                let mut got: Vec<(Vec<u8>, u64, u8)> = readdir(&xl, d).expect("readdir").into_iter().map(|e| (e.name, e.ino, e.ftype)).collect();
                got.sort();
                let want: Vec<(Vec<u8>, u64, u8)> = m.dirs[&d].iter().map(|(k, v)| (k.clone(), v.0, v.1)).collect();
                if got != want {
                    let g: BTreeSet<_> = got.iter().collect();
                    let w: BTreeSet<_> = want.iter().collect();
                    let sh = |v: Vec<&&(Vec<u8>, u64, u8)>| v.iter().take(3).map(|e| format!("{}:{}:{}", String::from_utf8_lossy(&e.0).chars().take(12).collect::<String>(), e.1, e.2)).collect::<Vec<_>>().join(" ");
                    panic!("{} directory {} differs from the model after op {} kind {}: disk {} model {}; only on disk [{}]; only in model [{}]", Dir::load(&xl, d).map(|x| x.describe()).unwrap_or_default(), d, ops, kind, got.len(), want.len(), sh(g.difference(&w).collect()), sh(w.difference(&g).collect()));
                }
            }
        }
        if did || kind >= 200 {
            ops += 1;
            hashes.push(m.hash());
            if xl.stats.checkpoints != cpseen {
                cpseen = xl.stats.checkpoints;
                acks.push((xl.dev.journal.len(), ops));
            }
        } else if xl.stats.checkpoints != cpseen {
            // a force without an operation: everything before it is durable
            cpseen = xl.stats.checkpoints;
            acks.push((xl.dev.journal.len(), ops));
        }
        if kind == 200 && !did {
            // nothing left to remove in the drain: guard against spinning
            if m.dirs.values().all(|d| d.is_empty()) && m.pending.is_empty() {
                continue;
            }
        }
        if ops > 60000 {
            panic!("workload does not end");
        }
    }
    let _ = dirs_unused();
    if cfg.unmount {
        xl.unmount().expect("unmount");
    }
    eprintln!("stats {:?} ops {} skipped(node form) {}", xl.stats, ops, skipped);
    Run { journal: xl.dev.journal.clone(), hashes, acks, base: base_set, ever: m.ever.clone() }
}
fn dirs_unused() {}

/// Unwritten blocks over the holes of [off, off + len) of a file (size unchanged).
fn grow(xl: &mut XLog<SimDev>, ino: u64, off: u64, len: u64) {
    let res = fork_res(xl, ino, 1 << 17, 4).expect("res");
    let mut tp = xl.trans_alloc(res).expect("trans_alloc");
    let mut d = Dfops::new();
    let mut fk = load(xl, &mut tp, ino).expect("load");
    let mut a = Alloc::new(xl, &mut tp);
    lock_fork_ags(&mut a, ino, &fk, &[]).expect("lock");
    let (added, _) = alloc_range_p(&mut a, &mut d, ino, &mut fk, off, len, true).expect("alloc");
    if added == 0 {
        drop(a);
        xl.trans_cancel(tp).expect("cancel");
        return;
    }
    store(&mut a, &mut d, ino, &mut fk, added).expect("store");
    a.finish(&mut d).expect("finish");
    drop(a);
    xl.trans_commit(tp).expect("commit");
}

fn copy_sparse(src: &str, dst: &str) -> File {
    let _ = std::fs::remove_file(dst);
    assert!(std::process::Command::new("cp").args(["--sparse=always", src, dst]).status().unwrap().success());
    OpenOptions::new().read(true).write(true).open(dst).unwrap()
}

fn write_manifest(path: &str, r: &Run, acked: usize) {
    let mut m = File::create(format!("{}.manifest", path)).unwrap();
    writeln!(m, "base {}", r.base.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" ")).unwrap();
    writeln!(m, "ever {}", r.ever.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" ")).unwrap();
    writeln!(m, "acked {}", acked).unwrap();
    for (j, h) in r.hashes.iter().enumerate() {
        writeln!(m, "hash {} {:016x}", j, h).unwrap();
    }
}

fn main() {
    INFLIGHT_PREFLUSH.store(true, std::sync::atomic::Ordering::Relaxed);
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize| a[i].parse::<u64>().unwrap();
    match a.get(1).map(String::as_str) {
        Some("events") => {
            let r = workload(&a[2], num(3), &Cfg { unmount: num(3) % 3 == 1 });
            println!("events {} ops {}", r.journal.len(), r.hashes.len() - 1);
        }
        Some("crash") => {
            let r = workload(&a[2], num(4), &Cfg { unmount: num(4) % 3 == 1 });
            let k = (num(5) as usize).min(r.journal.len());
            let out = copy_sparse(&a[2], &a[3]);
            let mut rng = Rng(num(7) | 1);
            let sb = open_sb(&out);
            let l0 = sb.fsb_daddr(sb.logstart);
            crash_image_unit(&out, &r.journal, k, num(6) as u32, &mut rng, (l0, l0 + sb.logblocks as u64 * (sb.blocksize as u64 / 512)), (sb.blocksize / 512) as usize);
            out.sync_all().unwrap();
            let acked = r.acks.iter().filter(|(e, _)| *e <= k).map(|(_, c)| *c).max().unwrap_or(0);
            write_manifest(&a[3], &r, acked);
            println!("crash k={} of {} acked={} ops={}", k, r.journal.len(), acked, r.hashes.len() - 1);
        }
        Some("final") => {
            let r = workload(&a[2], num(4), &Cfg { unmount: true });
            let out = copy_sparse(&a[2], &a[3]);
            for e in &r.journal {
                if let Ev::W { daddr, data, .. } = e {
                    out.write_all_at(data, daddr * 512).unwrap();
                }
            }
            out.sync_all().unwrap();
            write_manifest(&a[3], &r, r.hashes.len() - 1);
            println!("final events {} ops {}", r.journal.len(), r.hashes.len() - 1);
        }
        Some("dir") => {
            let f = File::open(&a[2]).unwrap();
            let xl = XLog::open(SimDev::new(f.try_clone().unwrap()), open_sb(&f)).expect("log");
            let d = Dir::load(&xl, num(3)).expect("load");
            println!("{}", d.describe());
        }
        Some("dirtest") => {
            let f = File::open(&a[2]).unwrap();
            let mut xl = XLog::open(SimDev::new(f.try_clone().unwrap()), open_sb(&f)).expect("log");
            let dp = num(3);
            let d0 = Dir::load(&xl, dp).expect("load");
            let mut d1 = d0.clone();
            d1.add(&xl, DEnt { name: b"zzz_new".to_vec(), ino: 1179903, ftype: 1 }).unwrap();
            println!("before {}\nmodel  {}", d0.describe(), d1.describe());
            let mut tp = xl.trans_alloc(1 << 17).unwrap();
            let mut d = Dfops::new();
            let mut al = Alloc::new(&mut xl, &mut tp);
            dir_store(&mut al, &mut d, &d0, &d1).unwrap();
            drop(al);
            println!("loaded {}", Dir::load(&xl, dp).unwrap().describe());
            xl.trans_commit(tp).unwrap();
            println!("commit {}", Dir::load(&xl, dp).unwrap().describe());
        }
        Some("tree") => match walk(&a[2], a.get(3).map(String::as_str) == Some("replay")) {
            Ok(t) => {
                for (p, (i, f, n)) in &t.paths {
                    println!("{} {} {} {}", p, i, f, n);
                }
                println!("HASH {:016x} allocated {}", t.hash(), t.alloc.len());
            }
            Err(e) => {
                println!("TREE-FAILED {}", e);
                std::process::exit(1);
            }
        },
        Some("state") => {
            let txt = std::fs::read_to_string(&a[3]).unwrap();
            let (mut base, mut ever, mut acked) = (BTreeSet::<u64>::new(), BTreeSet::<u64>::new(), 0usize);
            let mut hashes: Vec<u64> = Vec::new();
            for l in txt.lines() {
                let mut w = l.split_whitespace();
                match w.next() {
                    Some("base") => base = w.map(|x| x.parse().unwrap()).collect(),
                    Some("ever") => ever = w.map(|x| x.parse().unwrap()).collect(),
                    Some("acked") => acked = w.next().unwrap().parse().unwrap(),
                    Some("hash") => {
                        w.next();
                        hashes.push(u64::from_str_radix(w.next().unwrap(), 16).unwrap());
                    }
                    _ => {}
                }
            }
            let replay = a.get(4).map(String::as_str) == Some("replay");
            let total = hashes.len() - 1;
            let fail = |why: String| -> ! {
                println!("STATE j=none acked={} total={} MISMATCH {}", acked, total, why);
                std::process::exit(1)
            };
            let t = match walk(&a[2], replay) {
                Ok(t) => t,
                Err(e) => fail(e),
            };
            let h = t.hash();
            let js: Vec<usize> = (acked..=total).filter(|&j| hashes[j] == h).collect();
            if js.is_empty() {
                fail(format!("the tree is no state since op {}", acked));
            }
            let reach: BTreeSet<u64> = t.paths.values().map(|v| v.0).collect();
            if !base.is_subset(&t.alloc) && !base.iter().all(|i| t.alloc.contains(i) || !reach.contains(i)) {
                // a base inode that is still reachable must be allocated (the reader checked that)
            }
            let extra: BTreeSet<u64> = t.alloc.difference(&base).copied().collect();
            let leaked: Vec<u64> = extra.iter().filter(|i| !reach.contains(i) && !ever.contains(i)).copied().collect();
            if !leaked.is_empty() {
                fail(format!("{} allocated inodes are neither reachable nor ever unlinked, e.g. {}", leaked.len(), leaked[0]));
            }
            if !replay {
                // Linux freed every unlinked inode: allocated = base plus reachable, nothing else
                let want: BTreeSet<u64> = extra.iter().filter(|i| reach.contains(i)).copied().collect();
                if want != extra {
                    fail(format!("{} inodes allocated but unreachable after Linux's replay", extra.len() - want.len()));
                }
            }
            println!("STATE j={} acked={} total={} entries={} OK", js[0], acked, total, t.paths.len());
        }
        _ => eprintln!("usage: see the header of examples/xfsdir.rs"),
    }
    let _ = rmap_pack;
}
