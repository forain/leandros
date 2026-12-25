//! xfsattr: host driver for the attribute writer (lane xfsattr1). Never touches a device: images are
//! regular files made by the caller (tests/xfs/attrimg.sh, populated through a loop mount of the image
//! file only). Every inode of the base image's tree is a target; the attributes Linux made become the
//! model.
//!   xfsattr events BASE SEED                  run the seeded workload, print "events N ops C"
//!   xfsattr crash BASE OUT SEED K MODE RSEED  OUT = BASE + the writes that survive a crash after K
//!                                             journal events; OUT.manifest = the expected state hashes
//!   xfsattr final BASE OUT SEED               workload + clean unmount applied to OUT
//!   xfsattr state IMG MANIFEST [replay]       is the state of IMG the state after some op j >= acked
//!   xfsattr dump IMG [replay]                 print "path<TAB>ns.name<TAB>0xhex" of every attribute
//!   xfsattr info IMG [replay]                 per inode: attribute fork format, forkoff, entries (debug)
//!   xfsattr fill BASE OUT LEFT                OUT = BASE with its free space taken by unwritten blocks of
//!                                             one file but about LEFT blocks, cleanly unmounted (scenario
//!                                             `full`: sets run into NoSpace, which must change nothing)
//! The workload sets (any/create/replace) and removes attributes of all three namespaces with values from
//! empty to 64 KiB (short form, leaf, remote values, every conversion), grows data forks of files (the data
//! fork shares the inode with the attribute fork), forces the log and pushes the AIL, then drains every
//! attribute away (the fork is removed, blocks freed). After every operation the touched inode is compared
//! with the model through the writer's own loader (XFSATTR_SELFCHECK=0 turns that off); a refusal
//! (`Unsupported`: the da-node form, an attribute fork that cannot grow) must leave the inode as it was.
//! Env XFSATTR_BREAK = attr_brk bits of the writer (deliberately broken variants, see write.rs).
//! XFSATTR_SCEN: `tiny` (a small log), `full` (base made by `fill`: no data fork growth, NoSpace is a
//! refusal), `repl` (most sets replace an existing attribute with a value of another size and form), `node` (several leaves),
//! `btree` (two inodes take turns with values outside the leaf: more extents than the inode can list).
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use xfs_core::dir::*;
use xfs_core::inode::*;
use xfs_core::read::Fs;
use xfs_core::sb::Superblock;
use xfs_core::util::be16;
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
fn fnv(h: u64, s: &str) -> u64 {
    s.bytes().fold(h, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}
fn hex(v: &[u8]) -> String {
    let mut s = String::from("0x");
    for b in v {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

type Attrs = BTreeMap<(u8, Vec<u8>), Vec<u8>>;
/// (file block, blocks, unwritten) of the data fork.
type Exts = Vec<(u64, u32, bool)>;

/// What a walk of an image found: paths, and per target inode its attributes and data extents.
struct State {
    paths: BTreeMap<u64, String>,
    attrs: BTreeMap<u64, Attrs>,
    exts: BTreeMap<u64, Exts>,
}
impl State {
    fn hash(&self, with_exts: bool) -> u64 {
        hash_of(&self.attrs, &self.exts, with_exts)
    }
}
/// `with_exts` false: attributes only (Linux frees the unwritten blocks past EOF of files when it mounts, which the data fork
/// growth of the workload creates, so the extent lists of an image Linux touched are not comparable).
fn hash_of(attrs: &BTreeMap<u64, Attrs>, exts: &BTreeMap<u64, Exts>, with_exts: bool) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for (ino, a) in attrs {
        h = fnv(h, &format!("I{}\n", ino));
        for ((ns, n), v) in a {
            h = fnv(h, &format!("{} {} {}\n", ns, hex(n), hex(v)));
        }
        if let (true, Some(e)) = (with_exts, exts.get(ino)) {
            h = fnv(h, &format!("E{:?}\n", e));
        }
    }
    h
}

fn open_fs(img: &str, replay: bool) -> std::result::Result<(Fs<View>, Superblock), String> {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let rec = if replay { Some(std::rc::Rc::new(recover(&Raw(&f), &sb).map_err(|e| format!("our replay: {:?}", e))?)) } else { None };
    let fs = Fs::open(View { f: f.try_clone().unwrap(), rec }).map_err(|e| format!("fs open {:?}", e))?;
    Ok((fs, sb))
}

fn read_inode(fs: &Fs<View>, ino: u64) -> std::result::Result<(Attrs, Exts), String> {
    let ip = fs.iget(ino).map_err(|e| format!("iget {} {:?}", ino, e))?;
    let mut a = Attrs::new();
    for e in fs.attr_list(&ip).map_err(|e| format!("attr_list {} {:?}", ino, e))? {
        if a.insert((e.flags & (ATTR_ROOT | ATTR_SECURE), e.name.clone()), e.value).is_some() {
            return Err(format!("inode {}: attribute listed twice", ino));
        }
    }
    let ex = match fs.fork_map(&ip, false) {
        Ok(m) => m.recs.iter().map(|r| (r.startoff, r.blockcount, r.unwritten)).collect(),
        Err(_) => vec![],
    };
    Ok((a, ex))
}
const ATTR_ROOT: u8 = xfs_core::attr::ATTR_ROOT;
const ATTR_SECURE: u8 = xfs_core::attr::ATTR_SECURE;

/// Every inode reachable from the root, with one path each.
fn walk(img: &str, replay: bool) -> std::result::Result<State, String> {
    let (fs, sb) = open_fs(img, replay)?;
    let mut st = State { paths: BTreeMap::new(), attrs: BTreeMap::new(), exts: BTreeMap::new() };
    let mut stack = vec![("".to_string(), sb.rootino)];
    st.paths.insert(sb.rootino, "/".into());
    while let Some((path, ino)) = stack.pop() {
        let dp = fs.iget(ino).map_err(|e| format!("iget dir {} {:?}", ino, e))?;
        for e in fs.readdir(&dp).map_err(|e| format!("readdir {} {:?}", path, e))? {
            if e.name == b"." || e.name == b".." {
                continue;
            }
            let p = format!("{}/{}", path, String::from_utf8_lossy(&e.name));
            if st.paths.insert(e.ino, p.clone()).is_some() {
                continue;
            }
            if e.ftype == FT_DIR {
                stack.push((p, e.ino));
            }
        }
    }
    for ino in st.paths.keys().copied().collect::<Vec<_>>() {
        let (a, e) = read_inode(&fs, ino)?;
        st.attrs.insert(ino, a);
        st.exts.insert(ino, e);
    }
    Ok(st)
}

struct Run {
    journal: Vec<Ev>,
    hashes: Vec<(u64, u64)>,
    acks: Vec<(usize, usize)>,
    targets: Vec<u64>,
}
struct Cfg {
    unmount: bool,
}

fn val(rng: &mut Rng, bs: u64, len: usize) -> Vec<u8> {
    let s = rng.next() as u8;
    let _ = bs;
    (0..len).map(|i| s.wrapping_add((i * 7 + i / 251) as u8)).collect()
}
fn pick_len(rng: &mut Rng, bs: u64) -> usize {
    let r = rng.below(100);
    let bs = bs as usize;
    match r {
        0..=34 => rng.below(41) as usize,
        35..=59 => 41 + rng.below(215) as usize,
        60..=79 => 256 + rng.below((bs / 2).saturating_sub(256).max(1) as u64) as usize,
        80..=94 => bs / 2 + rng.below(3 * bs as u64) as usize,
        95..=98 => 4 * bs + rng.below(16000) as usize,
        _ => 65536 - rng.below(2) as usize,
    }
}
fn pick_name(rng: &mut Rng) -> Vec<u8> {
    let i = rng.below(14);
    match i {
        0..=9 => format!("a{}", i).into_bytes(),
        10 => format!("long.{}", "n".repeat(190 + rng.below(50) as usize)).into_bytes(),
        11 => b"x".to_vec(),
        12 => b"dotted.name.with.dots".to_vec(),
        _ => format!("k{}", "y".repeat(rng.below(30) as usize)).into_bytes(),
    }
}
fn pick_ns(rng: &mut Rng) -> u8 {
    match rng.below(10) {
        0..=6 => 0,
        7..=8 => ATTR_ROOT,
        _ => ATTR_SECURE,
    }
}

/// Linux allows user attributes on regular files and directories only.
fn fix_ns(xl: &XLog<SimDev>, ino: u64, ns: u8) -> u8 {
    let m = be16(&xl.inode_view(ino).unwrap(), 2) & S_IFMT;
    if ns == 0 && m != S_IFREG && m != S_IFDIR { ATTR_ROOT } else { ns }
}
fn exts_of(xl: &XLog<SimDev>, ino: u64) -> Exts {
    let ip = xl.inode_view(ino).unwrap();
    if ip[5] != FMT_EXTENTS && ip[5] != FMT_BTREE {
        return vec![];
    }
    load_ro(xl, ino).map(|(f, _)| f.exts.iter().map(|e| (e.off, e.len, e.unw)).collect()).unwrap_or_default()
}

fn workload(base: &str, seed: u64, cfg: &Cfg) -> Run {
    let f = File::open(base).unwrap();
    let sb = open_sb(&f);
    let t0 = walk(base, false).expect("walk base");
    let targets: Vec<u64> = t0.paths.keys().copied().collect();
    let mut model: BTreeMap<u64, Attrs> = t0.attrs.clone();
    let mut xl = XLog::open(SimDev::new(File::open(base).unwrap()), sb.clone()).expect("open log");
    // a tiny cache: eviction and reloads run all the time
    if let Some(n) = std::env::var("XFS_CACHE_MAX").ok().and_then(|v| v.parse().ok()) {
        xl.cache_max = n;
    }
    xl.wr_break = std::env::var("XFSWR_BREAK").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    xl.attr_brk = std::env::var("XFSATTR_BREAK").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let selfcheck = std::env::var("XFSATTR_SELFCHECK").map_or(true, |v| v != "0");
    let scen = std::env::var("XFSATTR_SCEN").unwrap_or_default();
    if let Some(n) = std::env::var("XFSATTR_ICLOG").ok().and_then(|v| v.parse().ok()) {
        xl.iclog_bytes = n;
    } else if seed % 4 == 3 {
        xl.iclog_bytes = 2048;
    }
    if scen == "tiny" {
        xl.space_limit_bb = 4096;
    }
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let bs = sb.blocksize as u64;
    // inodes the writer refuses to change (a btree format attribute fork made by Linux) are left alone
    let frozen: BTreeSet<u64> = targets.iter().copied().filter(|&i| matches!(attr_check(&xl, i), Err(LogError::Unsupported(_)))).collect();
    let live: Vec<u64> = targets.iter().copied().filter(|i| !frozen.contains(i)).collect();
    for i in &frozen {
        model.get_mut(i).unwrap().clear();
        model.get_mut(i).unwrap().extend(t0.attrs[i].clone());
    }
    let mut exts: BTreeMap<u64, Exts> = targets.iter().map(|&i| (i, exts_of(&xl, i))).collect();
    let mut hashes = vec![(hash_of(&model, &exts, true), hash_of(&model, &exts, false))];
    let mut acks = vec![(0usize, 0usize)];
    let mut cpseen = 0u64;
    let mut ops = 0usize;
    let mut skipped = 0usize;
    let mut mixleft = 150 + rng.below(250);
    let mut stats = [0usize; 7]; // set, remove, refused, grown, forms seen sf/leaf, NoSpace
    let mut drain = false;
    let mut iters = 0usize;
    let (mut bulk_left, mut bulk_ino) = (0usize, 0u64);
    // XFSATTR_NOATTR=1: only the data fork growth and log forces (a baseline without attribute changes)
    let noattr = std::env::var("XFSATTR_NOATTR").is_ok();
    // a bias towards a few busy inodes makes leaves fill up and forks convert
    let busy: Vec<u64> = (0..3).map(|_| live[rng.below(live.len() as u64) as usize]).collect();
    loop {
        if !drain && mixleft == 0 {
            drain = true;
            if noattr {
                break;
            }
        }
        if drain && model.iter().all(|(i, a)| a.is_empty() || frozen.contains(i)) {
            break;
        }
        let ino = if bulk_left > 0 { if scen == "btree" { busy[bulk_left % 2] } else { bulk_ino } } else if !drain && rng.below(100) < 45 { busy[rng.below(3) as usize] } else { live[rng.below(live.len() as u64) as usize] };
        let now = (1_700_000_000 + ops as i64, rng.below(1_000_000_000) as u32);
        let kind = if bulk_left > 0 { bulk_left -= 1; 200 } else if drain { if rng.below(100) < 90 { 60 } else { 88 } } else { mixleft -= 1; rng.below(100) };
        let kind = if noattr && kind < 80 { 80 + kind % 8 } else { kind };
        // a full filesystem: no data fork growth (its bmbt could not split), the attributes fight over the last blocks
        let kind = if scen == "full" && (80..=87).contains(&kind) { kind % 50 } else { kind };
        let mut did = true;
        let mut touched = Some(ino);
        let mut refused = false;
        let r: Result<()> = (|| {
            match kind {
                0..=49 => {
                    // set
                    let have: Vec<(u8, Vec<u8>)> = model[&ino].keys().cloned().collect();
                    let repl = scen == "repl" && !have.is_empty() && rng.below(10) < 8;
                    let (ns, name) = if repl { have[rng.below(have.len() as u64) as usize].clone() } else { (fix_ns(&xl, ino, pick_ns(&mut rng)), pick_name(&mut rng)) };
                    let len = pick_len(&mut rng, bs);
                    let v = val(&mut rng, bs, len);
                    let exists = model[&ino].contains_key(&(ns, name.clone()));
                    let mode = match rng.below(10) {
                        _ if repl => SetMode::Replace,
                        0..=1 => SetMode::Create,
                        2..=3 => SetMode::Replace,
                        _ => SetMode::Any,
                    };
                    let r = attr_set(&mut xl, ino, ns, &name, &v, mode, now);
                    match (mode, exists, &r) {
                        (SetMode::Create, true, Err(LogError::Exists)) | (SetMode::Replace, false, Err(LogError::NotFound)) => {
                            did = false;
                            return Ok(());
                        }
                        (SetMode::Create, true, _) | (SetMode::Replace, false, _) => panic!("set mode {:?} exists {} gave {:?}", mode, exists, r),
                        _ => {}
                    }
                    match r {
                        Ok(()) => {
                            model.get_mut(&ino).unwrap().insert((ns, name), v);
                            stats[0] += 1;
                        }
                        Err(LogError::Unsupported(_)) => refused = true,
                        Err(LogError::NoSpace) if scen == "full" => {
                            refused = true;
                            stats[6] += 1;
                        }
                        Err(e) => return Err(e),
                    }
                }
                50..=79 => {
                    // remove (an existing one most of the time)
                    let have: Vec<(u8, Vec<u8>)> = model[&ino].keys().cloned().collect();
                    let (ns, name) = if !have.is_empty() && rng.below(10) < 9 { have[rng.below(have.len() as u64) as usize].clone() } else { (fix_ns(&xl, ino, pick_ns(&mut rng)), pick_name(&mut rng)) };
                    let exists = model[&ino].contains_key(&(ns, name.clone()));
                    match attr_remove(&mut xl, ino, ns, &name, now) {
                        Ok(()) => {
                            assert!(exists, "removed an attribute that the model does not have");
                            model.get_mut(&ino).unwrap().remove(&(ns, name));
                            stats[1] += 1;
                        }
                        Err(LogError::NotFound) => {
                            assert!(!exists, "NotFound for an attribute the model has");
                            did = false;
                        }
                        Err(LogError::Unsupported(_)) => refused = true,
                        // the fill took the reserve pool too: a removal's promise (a pool operation) is refused, unchanged
                        Err(LogError::NoSpace) if scen == "full" => {
                            refused = true;
                            stats[6] += 1;
                        }
                        Err(e) => return Err(e),
                    }
                }
                80..=87 => {
                    // blocks for a file: the data fork changes next to the attribute fork
                    let ip = xl.inode_view(ino)?;
                    if be16(&ip, 2) & S_IFMT != S_IFREG {
                        did = false;
                        return Ok(());
                    }
                    grow(&mut xl, ino, rng.below(60), 1 + rng.below(4));
                    stats[3] += 1;
                }
                88..=91 => {
                    xl.log_force()?;
                    did = false;
                    touched = None;
                }
                92..=94 => {
                    xl.log_force()?;
                    xl.ail_push_all()?;
                    did = false;
                    touched = None;
                }
                200 => {
                    // one set of a run of small sets on one inode: fills a short form, converts to a leaf
                    let name = format!("s{}", bulk_left).into_bytes();
                    let l = if scen == "btree" { bs as usize + rng.below(bs) as usize } else { rng.below(30) as usize };
                    let v = val(&mut rng, bs, l);
                    let ns = fix_ns(&xl, ino, 0);
                    match attr_set(&mut xl, ino, ns, &name, &v, SetMode::Any, now) {
                        Ok(()) => {
                            model.get_mut(&ino).unwrap().insert((ns, name), v);
                        }
                        Err(LogError::Unsupported(_)) => {
                            refused = true;
                            bulk_left = 0;
                        }
                        Err(LogError::NoSpace) if scen == "full" => {
                            refused = true;
                            bulk_left = 0;
                            stats[6] += 1;
                        }
                        Err(e) => return Err(e),
                    }
                }
                _ => {
                    // start a run of small sets (each its own operation)
                    bulk_left = 4 + rng.below(12) as usize;
                    bulk_ino = ino;
                    // enough for several leaves under a node (the names are s0, s1, ..: later runs replace)
                    if scen == "node" {
                        bulk_left += 250;
                        bulk_ino = busy[0];
                    }
                    if scen == "btree" {
                        bulk_left += 100;
                    }
                    did = false;
                    touched = None;
                }
            }
            Ok(())
        })();
        match r {
            Ok(()) => {}
            Err(e) => panic!("op {} kind {} ino {} failed: {:?}", ops, kind, ino, e),
        }
        if std::env::var("XFSATTR_TRACE").is_ok() {
            eprintln!("op {} kind {} ino {} refused {} bmap {:?}", ops, kind, ino, refused, load_ro(&xl, 80).map(|f| f.0.exts.len()).map_err(|e| format!("{:?}", e)));
        }
        if refused {
            skipped += 1;
            stats[2] += 1;
            did = false;
        }
        if let Some(t) = touched {
            if let Ok(ip) = xl.inode_view(t) {
                if ip[82] != 0 {
                    stats[4 + (ip[83] == FMT_EXTENTS) as usize] += 1;
                }
            }
            exts.insert(t, exts_of(&xl, t));
            if selfcheck {
                let got = attr_list(&xl, t).unwrap_or_else(|e| panic!("attr_list {} after op {} kind {}: {:?}", t, ops, kind, e));
                let got: Attrs = got.into_iter().map(|a| ((a.flags, a.name), a.value)).collect();
                if got != model[&t] {
                    let g: BTreeSet<_> = got.iter().map(|(k, v)| (k.clone(), v.len())).collect();
                    let w: BTreeSet<_> = model[&t].iter().map(|(k, v)| (k.clone(), v.len())).collect();
                    panic!("inode {} differs from the model after op {} kind {} (refused {}): disk {} model {}; only on disk {:?}; only in model {:?}", t, ops, kind, refused, got.len(), model[&t].len(), g.difference(&w).take(3).collect::<Vec<_>>(), w.difference(&g).take(3).collect::<Vec<_>>());
                }
            }
        }
        if did {
            ops += 1;
            hashes.push((hash_of(&model, &exts, true), hash_of(&model, &exts, false)));
            if std::env::var("XFSATTR_DUMPJ").ok().and_then(|v| v.parse::<usize>().ok()) == Some(ops) {
                let mut lines = Vec::new();
                for (ino, at) in &model {
                    for ((ns, n), v) in at {
                        let pre = match *ns { 0 => "user", ATTR_ROOT => "trusted", _ => "security" };
                        lines.push(format!("{}\t{}.{}\t{}", t0.paths[ino], pre, String::from_utf8_lossy(n), hex(v)));
                    }
                    lines.push(format!("{}\tEXTENTS\t{:?}", t0.paths[ino], exts[ino]));
                }
                lines.sort();
                std::fs::write(std::env::var("XFSATTR_DUMPF").unwrap(), lines.join("\n") + "\n").unwrap();
            }
            if xl.stats.checkpoints != cpseen {
                // a checkpoint seen after an operation may have been pushed before that operation's own commit
                // (reservation pushes the CIL): it is only known to hold the operations before it
                cpseen = xl.stats.checkpoints;
                acks.push((xl.dev.journal.len(), ops - 1));
            }
        } else if xl.stats.checkpoints != cpseen {
            cpseen = xl.stats.checkpoints;
            acks.push((xl.dev.journal.len(), ops));
        }
        iters += 1;
        if iters > 60000 {
            let stuck: Vec<_> = model.iter().filter(|(i, a)| !a.is_empty() && !frozen.contains(i)).map(|(i, a)| (*i, a.len(), attr_load(&xl, *i).map(|c| c.form))).collect();
            panic!("workload does not end: ops {} left {:?}", ops, stuck);
        }
        if ops > 30000 {
            panic!("workload does not end");
        }
    }
    if cfg.unmount {
        xl.unmount().expect("unmount");
    }
    eprintln!("stats {:?} ops {} set {} remove {} refused {} grown {} sf-seen {} leaf-seen {} nospace {}", xl.stats, ops, stats[0], stats[1], stats[2], stats[3], stats[4], stats[5], stats[6]);
    let _ = skipped;
    Run { journal: xl.dev.journal.clone(), hashes, acks, targets }
}

/// Unwritten blocks over the holes of [off, off + len) of a file (size unchanged).
fn grow(xl: &mut XLog<SimDev>, ino: u64, off: u64, len: u64) {
    let res = fork_res(xl, ino, 1 << 17, 4).unwrap_or_else(|e| panic!("res ino {} {:?}", ino, e));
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
    writeln!(m, "targets {}", r.targets.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" ")).unwrap();
    writeln!(m, "acked {}", acked).unwrap();
    for (j, h) in r.hashes.iter().enumerate() {
        writeln!(m, "hash {} {:016x} {:016x}", j, h.0, h.1).unwrap();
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
        Some("fill") => {
            // xfsattr fill BASE OUT LEFT: the free space taken by one regular file (unwritten blocks), cleanly unmounted
            let f = File::open(&a[2]).unwrap();
            let sb = open_sb(&f);
            let t0 = walk(&a[2], false).expect("walk base");
            let mut xl = XLog::open(SimDev::new(f.try_clone().unwrap()), sb.clone()).expect("log");
            let filler = *t0
                .paths
                .keys()
                .find(|&&i| {
                    let ip = xl.inode_view(i).unwrap();
                    be16(&ip, 2) & S_IFMT == S_IFREG && ip[5] == FMT_EXTENTS && t0.attrs[&i].is_empty()
                })
                .expect("a regular file without attributes");
            // the reserve pool stays free (removals are pool operations and must work on a full disk), the rest is taken
            let pool = xfs_log::resv::pool_blocks(&xl.sb);
            let left = fill_fs(&mut xl, filler, 1 << 20, num(4) + pool);
            xl.unmount().expect("unmount");
            let out = copy_sparse(&a[2], &a[3]);
            for e in &xl.dev.journal {
                if let Ev::W { daddr, data, .. } = e {
                    out.write_all_at(data, daddr * 512).unwrap();
                }
            }
            out.sync_all().unwrap();
            println!("fill ino {} free {}", filler, left);
        }
        Some("one") => {
            // xfsattr one BASE OUT INO LEN: one attribute of LEN bytes, the log forced, no home writes (Linux must replay it)
            let f = File::open(&a[2]).unwrap();
            let sb = open_sb(&f);
            let mut xl = XLog::open(SimDev::new(f.try_clone().unwrap()), sb.clone()).expect("log");
            let mut rng = Rng(5);
            let v = val(&mut rng, 0, num(5) as usize);
            attr_set(&mut xl, num(4), 0, b"one", &v, SetMode::Any, (1_700_000_000, 1)).expect("set");
            xl.log_force().unwrap();
            if std::env::var("XFSATTR_HOME").is_ok() {
                xl.ail_push_all().unwrap();
            }
            let out = copy_sparse(&a[2], &a[3]);
            let mut rng = Rng(7);
            let l0 = sb.fsb_daddr(sb.logstart);
            crash_image_unit(&out, &xl.dev.journal, xl.dev.journal.len(), 0, &mut rng, (l0, l0 + sb.logblocks as u64 * (sb.blocksize as u64 / 512)), (sb.blocksize / 512) as usize);
            out.sync_all().unwrap();
        }
        Some("dump") => match walk(&a[2], a.get(3).map(String::as_str) == Some("replay")) {
            Ok(st) => {
                let mut lines = Vec::new();
                for (ino, at) in &st.attrs {
                    for ((ns, n), v) in at {
                        let pre = match *ns {
                            0 => "user",
                            ATTR_ROOT => "trusted",
                            _ => "security",
                        };
                        lines.push(format!("{}\t{}.{}\t{}", st.paths[ino], pre, String::from_utf8_lossy(n), hex(v)));
                    }
                }
                if std::env::var("XFSATTR_EXTS").is_ok() {
                    for (ino, e) in &st.exts {
                        lines.push(format!("{}\tEXTENTS\t{:?}", st.paths[ino], e));
                    }
                }
                lines.sort();
                for l in lines {
                    println!("{}", l);
                }
            }
            Err(e) => {
                println!("DUMP-FAILED {}", e);
                std::process::exit(1);
            }
        },
        Some("info") => {
            let f = File::open(&a[2]).unwrap();
            let xl = XLog::open(SimDev::new(f.try_clone().unwrap()), open_sb(&f)).expect("log");
            let st = walk(&a[2], a.get(3).map(String::as_str) == Some("replay")).expect("walk");
            for (ino, p) in &st.paths {
                let ip = xl.inode_view(*ino).unwrap();
                let c = attr_load(&xl, *ino);
                println!("{} {} fo={} afmt={} nattr={} form={:?}", ino, p, ip[82], ip[83], st.attrs[ino].len(), c.as_ref().map(|c| c.form));
            }
        }
        Some("state") => {
            let txt = std::fs::read_to_string(&a[3]).unwrap();
            let (mut acked, mut hashes) = (0usize, Vec::<(u64, u64)>::new());
            for l in txt.lines() {
                let mut w = l.split_whitespace();
                match w.next() {
                    Some("acked") => acked = w.next().unwrap().parse().unwrap(),
                    Some("hash") => {
                        w.next();
                        let h1 = u64::from_str_radix(w.next().unwrap(), 16).unwrap();
                        hashes.push((h1, u64::from_str_radix(w.next().unwrap(), 16).unwrap()));
                    }
                    _ => {}
                }
            }
            let total = hashes.len() - 1;
            let fail = |why: String| -> ! {
                println!("STATE j=none acked={} total={} MISMATCH {}", acked, total, why);
                std::process::exit(1)
            };
            let replay = a.get(4).map(String::as_str) == Some("replay");
            let st = match walk(&a[2], replay) {
                Ok(t) => t,
                Err(e) => fail(e),
            };
            let h = st.hash(replay);
            let js: Vec<usize> = (acked..=total).filter(|&j| if replay { hashes[j].0 == h } else { hashes[j].1 == h }).collect();
            if js.is_empty() {
                fail(format!("the attributes are no state since op {}", acked));
            }
            println!("STATE j={} acked={} total={} inodes={} attrs={} OK", js[0], acked, total, st.attrs.len(), st.attrs.values().map(|a| a.len()).sum::<usize>());
        }
        _ => eprintln!("usage: see the header of examples/xfsattr.rs"),
    }
}
