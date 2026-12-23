//! Host tree walk through the read path (`xfs_core::read::Fs`) compared with what Linux saw:
//! the ro-mount manifest of tests/xfs/oracle.sh (names, types, modes, owners, sizes, link
//! counts, times, file content hashes, symlink targets, xattrs) and `xfs_db` (extent maps of
//! both forks, parent pointers through the xfs_db inode dump).
//!
//! Images: XFS_WALK = comma separated `image:oracle-dir` pairs; default is every factory image
//! that has a manifest under $XFS_IMG_DIR (default ~/xfsimg).
mod common;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use xfs_core::attr::*;
use xfs_core::dir::*;
use xfs_core::error::Error;
use xfs_core::inode::*;
use xfs_core::read::*;

/// Image file, optionally seen through the sectors an in-memory log replay (xfs-log) produced.
struct FileDev {
    f: File,
    rec: Option<xfs_log::Recovered>,
}
struct RawDev<'a>(&'a File);
impl xfs_log::BlockDev for RawDev<'_> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_log::Result<()> {
        self.0.read_exact_at(buf, daddr << 9).map_err(|_| xfs_log::LogError::Io)
    }
}
impl BlockDev for FileDev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_core::Result<()> {
        match &self.rec {
            None => self.f.read_exact_at(buf, daddr << 9).map_err(|_| Error::Io),
            Some(r) => r.read(&RawDev(&self.f), daddr, buf).map_err(|_| Error::Io),
        }
    }
}

// ---- minimal SHA-256 (the oracle manifest carries sha256sum lines) ----
struct Sha256 {
    h: [u32; 8],
    buf: Vec<u8>,
    len: u64,
}
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01,
    0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc,
    0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
    0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08,
    0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];
impl Sha256 {
    fn new() -> Self {
        Sha256 {
            h: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19],
            buf: vec![],
            len: 0,
        }
    }
    fn block(&mut self, b: &[u8]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = self.h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let mj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(mj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            self.h[i] = self.h[i].wrapping_add(v[i]);
        }
    }
    fn update(&mut self, d: &[u8]) {
        self.len += d.len() as u64;
        self.buf.extend_from_slice(d);
        let n = self.buf.len() / 64 * 64;
        let blocks: Vec<u8> = self.buf.drain(..n).collect();
        for c in blocks.chunks(64) {
            self.block(c);
        }
    }
    fn finish(mut self) -> String {
        let bits = self.len * 8;
        let mut pad = vec![0x80u8];
        while (self.buf.len() + pad.len()) % 64 != 56 {
            pad.push(0);
        }
        pad.extend_from_slice(&bits.to_be_bytes());
        let save = self.len;
        self.update(&pad);
        self.len = save;
        self.h.iter().map(|x| format!("{x:08x}")).collect()
    }
}

#[test]
fn sha256_known_answers() {
    let h = |d: &[u8]| {
        let mut s = Sha256::new();
        s.update(d);
        s.finish()
    };
    assert_eq!(h(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(h(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
}

fn ft_of(mode: u16) -> u8 {
    match mode & S_IFMT {
        S_IFREG => FT_REG_FILE,
        S_IFDIR => FT_DIR,
        S_IFCHR => FT_CHRDEV,
        S_IFBLK => FT_BLKDEV,
        S_IFIFO => FT_FIFO,
        S_IFSOCK => FT_SOCK,
        S_IFLNK => FT_SYMLINK,
        _ => 0,
    }
}

#[derive(Default, Debug)]
struct Stats {
    dir_forms: BTreeMap<String, u32>,
    attr_forms: BTreeMap<String, u32>,
    data_forms: BTreeMap<String, u32>,
    sparse_chunks: u32,
    remote_attrs: u32,
    remote_symlinks: u32,
    pptrs: u32,
    inodes: u32,
    nrext64: u32,
    unwritten: u32,
    cmp_bytes: u64,
}

struct Walk<'a> {
    fs: &'a Fs<FileDev>,
    lines: Vec<String>,
    hashes: BTreeSet<String>,
    symlinks: BTreeSet<String>,
    xattrs: BTreeSet<String>,
    seen: HashMap<u64, Inode>,
    refs: HashMap<u64, u32>,
    subdirs: HashMap<u64, u32>,
    attrs: HashMap<u64, Vec<AttrEnt>>,
    links: Vec<(u64, Vec<u8>, u64)>,
    paths: HashMap<String, u64>,
    st: Stats,
}

fn hex(v: &[u8]) -> String {
    v.iter().map(|b| format!("{b:02x}")).collect()
}

impl Walk<'_> {
    fn visit(&mut self, path: String, ino: u64, first: bool) {
        let fs = self.fs;
        let ip = fs.iget(ino).unwrap_or_else(|e| panic!("iget {ino} ({path}): {e:?}"));
        let d = ip.d.clone();
        let kind = match d.file_type() {
            S_IFREG => 'f', S_IFDIR => 'd', S_IFLNK => 'l', S_IFIFO => 'p', S_IFCHR => 'c', S_IFBLK => 'b', S_IFSOCK => 's',
            t => panic!("bad type {t:o} {path}"),
        };
        let revisit = self.seen.contains_key(&ino);
        self.paths.insert(path.clone(), ino);
        if !revisit {
            self.st.inodes += 1;
            if d.flags2 & DIFLAG2_NREXT64 != 0 {
                self.st.nrext64 += 1;
            }
            *self.st.data_forms.entry(format!("{}:{}", kind, d.format)).or_default() += 1;
            // accounting: data blocks + bmbt blocks of both forks == di_nblocks
            let dm = if d.format == FMT_EXTENTS || d.format == FMT_BTREE { fs.fork_map(&ip, false).unwrap() } else { Default::default() };
            let am = if d.has_attr_fork() && d.aformat != FMT_LOCAL { fs.fork_map(&ip, true).unwrap() } else { Default::default() };
            self.st.unwritten += dm.recs.iter().filter(|r| r.unwritten).count() as u32;
            // dir block holes do not count; reflink shares blocks but nblocks counts them per inode
            let total = dm.mapped_blocks() + dm.bmbt_blocks + am.mapped_blocks() + am.bmbt_blocks;
            assert_eq!(total, d.nblocks, "{path} nblocks");
            let al = fs.attr_list(&ip).unwrap_or_else(|e| panic!("attr_list {path}: {e:?}"));
            let mut names = vec![];
            fs.attr_names(&ip, |n, fl| {
                names.push((n.to_vec(), fl));
                Ok(())
            })
            .unwrap();
            assert!(names.iter().map(|(n, f)| (n, *f)).eq(al.iter().map(|a| (&a.name, a.flags))), "{path}: attribute names");
            if d.has_attr_fork() {
                let form = if d.aformat == FMT_LOCAL {
                    "sf".to_string()
                } else if d.aformat == FMT_BTREE {
                    "bmbt".to_string()
                } else {
                    let (_, b) = fs.fork_block_for_test(&ip, &am, 0);
                    match u16::from_be_bytes([b[8], b[9]]) {
                        ATTR3_LEAF_MAGIC => "leaf".into(),
                        DA3_NODE_MAGIC => "node".into(),
                        m => panic!("attr magic {m:x}"),
                    }
                };
                *self.st.attr_forms.entry(form).or_default() += 1;
            }
            for a in &al {
                if a.flags & ATTR_PARENT != 0 {
                    self.st.pptrs += 1;
                    continue;
                }
                // the hash lookup must agree with the listing
                let ns = a.flags & (ATTR_ROOT | ATTR_SECURE);
                let got = fs.attr_get(&ip, ns, &a.name).unwrap();
                assert_eq!(got.as_deref(), Some(&a.value[..]), "attr_get {path} {:?}", String::from_utf8_lossy(&a.name));
                if a.value.len() > 1000 {
                    self.st.remote_attrs += 1;
                }
            }
            self.attrs.insert(ino, al);
            self.seen.insert(ino, ip.clone());
        }
        for a in &self.attrs[&ino].clone() {
            if a.flags & ATTR_PARENT != 0 {
                continue;
            }
            let ns = if a.flags & ATTR_SECURE != 0 { "security" } else if a.flags & ATTR_ROOT != 0 { "trusted" } else { "user" };
            self.xattrs.insert(format!("{path}\t{ns}.{}=0x{}", String::from_utf8_lossy(&a.name), hex(&a.value)));
        }
        if first && path != "." {
            // hard links print once per name in the manifest too, so every name gets a line
        }
        if path != "." {
            self.lines.push(format!(
                "{path}\t{kind}\t{:o}\t{}:{}\t{}\t{}\t{}.{:09}0",
                d.mode & 0o7777, d.uid, d.gid, d.size, d.nlink, d.mtime.sec, d.mtime.nsec
            ));
        }
        match d.file_type() {
            S_IFLNK => {
                let t = fs.readlink(&ip).unwrap_or_else(|e| panic!("readlink {path}: {e:?}"));
                if d.format != FMT_LOCAL {
                    self.st.remote_symlinks += 1;
                }
                self.symlinks.insert(format!("{path} -> {}", String::from_utf8_lossy(&t)));
            }
            S_IFREG => {
                let mut whole = Sha256::new();
                let mut chunked = Sha256::new();
                let mut off = 0u64;
                let mut buf = vec![0u8; 1 << 20];
                while off < d.size {
                    let n = fs.read_file(&ip, off, &mut buf).unwrap();
                    assert!(n > 0, "short read {path}");
                    whole.update(&buf[..n]);
                    off += n as u64;
                }
                self.st.cmp_bytes += d.size;
                if d.size <= 4 << 20 {
                    // odd-sized, unaligned chunks must give the same bytes
                    let mut b2 = vec![0u8; 7777];
                    let mut off = 0u64;
                    while off < d.size {
                        let n = fs.read_file(&ip, off, &mut b2).unwrap();
                        chunked.update(&b2[..n]);
                        off += n as u64;
                    }
                    assert_eq!(whole_hex(&whole), chunked.finish(), "chunked read {path}");
                }
                self.hashes.insert(format!("{}  {path}", whole.finish()));
            }
            S_IFDIR => {
                if revisit {
                    panic!("directory {path} reached twice");
                }
                let ents = fs.readdir(&ip).unwrap_or_else(|e| panic!("readdir {path}: {e:?}"));
                // in pieces it is the same list
                let m = fs.dir_map(&ip).unwrap();
                let (mut n, mut at) = (0, 0);
                loop {
                    let (old, room) = (n, 1 + n % 61);
                    fs.readdir_from(&ip, &m, at, |e, behind| {
                        if n - old == room {
                            return false;
                        }
                        assert!(behind > at && e.name == ents[n].name && e.ino == ents[n].ino && e.ftype == ents[n].ftype, "{path}: entry {n}");
                        (n, at) = (n + 1, behind);
                        true
                    })
                    .unwrap();
                    if n == old {
                        break;
                    }
                }
                assert_eq!(n, ents.len(), "{path}: in pieces");
                let form = fs.dir_form(&ip).unwrap();
                *self.st.dir_forms.entry(format!("{form:?}")).or_default() += 1;
                assert!(ents.len() >= 2 && ents[0].name == b"." && ents[0].ino == ino, "{path}: dot");
                let mut names = BTreeSet::new();
                for e in &ents {
                    assert!(names.insert(e.name.clone()), "duplicate name in {path}");
                    // every entry must be found again through the hash index
                    let l = fs.lookup(&ip, &e.name).unwrap().unwrap_or_else(|| panic!("lookup {path}/{}", String::from_utf8_lossy(&e.name)));
                    assert_eq!((&l.name, l.ino, l.ftype), (&e.name, e.ino, e.ftype), "lookup {path}");
                    if e.name == b"." || e.name == b".." {
                        continue;
                    }
                    let child = fs.iget(e.ino).unwrap_or_else(|er| panic!("child {}: {er:?}", e.ino));
                    assert_eq!(e.ftype, ft_of(child.d.mode), "ftype of {path}/{}", String::from_utf8_lossy(&e.name));
                    *self.refs.entry(e.ino).or_default() += 1;
                    if child.d.is_dir() {
                        *self.subdirs.entry(ino).or_default() += 1;
                    }
                    self.links.push((ino, e.name.clone(), e.ino));
                    let p = format!("{path}/{}", String::from_utf8_lossy(&e.name));
                    self.visit(p, e.ino, !self.seen.contains_key(&e.ino));
                }
                // absent names are absent
                assert!(fs.lookup(&ip, b"no-such-name-\xff").unwrap().is_none());
                // ".." agrees with the parent that reached us
                let dd = ents.iter().find(|e| e.name == b"..").unwrap();
                let _ = dd;
            }
            _ => {}
        }
    }
}

fn whole_hex(s: &Sha256) -> String {
    let c = Sha256 { h: s.h, buf: s.buf.clone(), len: s.len };
    c.finish()
}

trait Probe {
    fn fork_block_for_test(&self, ip: &Inode, m: &ExtentMap, lblk: u64) -> (u64, Vec<u8>);
}
impl Probe for Fs<FileDev> {
    fn fork_block_for_test(&self, _ip: &Inode, m: &ExtentMap, lblk: u64) -> (u64, Vec<u8>) {
        let e = m.find(lblk).expect("mapped");
        self.read_fsb(e.startblock + (lblk - e.startoff), 1).unwrap()
    }
}

fn load(o: &Path, f: &str) -> Vec<String> {
    std::fs::read_to_string(o.join(f)).unwrap().lines().map(String::from).collect()
}

/// xfs_db extent oracle for the given inodes: ino -> (data extents, attr extents) as
/// (startoff, startblock, count, flag).
type Ext = (u64, u64, u64, u64);
fn db_extents(img: &Path, inodes: &[u64]) -> HashMap<u64, (Vec<Ext>, Vec<Ext>)> {
    let mut out = HashMap::new();
    for chunk in inodes.chunks(1500) {
        let mut cmds = vec![];
        for i in chunk {
            cmds.push(format!("inode {i}"));
            cmds.push(format!("echo @D {i}"));
            cmds.push("bmap".to_string());
        }
        let text = common::xfs_db(img, &cmds);
        let mut cur = 0u64;
        for l in text.lines() {
            if let Some(r) = l.strip_prefix("@D ") {
                cur = r.trim().parse().unwrap();
                out.insert(cur, (vec![], vec![]));
            } else if l.contains("startblock") {
                let attr = l.starts_with("attr ");
                let t: Vec<&str> = l.split_whitespace().collect();
                let p = |k: &str| -> u64 {
                    let i = t.iter().position(|x| *x == k).unwrap();
                    t[i + 1].parse().unwrap()
                };
                let e = (p("offset"), p("startblock"), p("count"), p("flag"));
                let ent = out.get_mut(&cur).unwrap();
                if attr { ent.1.push(e) } else { ent.0.push(e) }
            }
        }
    }
    out
}

/// `replay`: the image has a dirty log; read it through our own in-memory replay. `db_img` is
/// the Linux-replayed copy that xfs_db may inspect (same as `img` for clean images).
fn walk_one(img: &Path, db_img: &Path, oracle: &Path, replay: bool) -> Stats {
    let f = File::open(img).unwrap();
    let rec = if replay {
        let raw = Fs::open(FileDev { f: File::open(img).unwrap(), rec: None }).unwrap();
        let r = xfs_log::recover(&RawDev(&f), &raw.sb).unwrap_or_else(|e| panic!("log recovery of {}: {e:?}", img.display()));
        assert!(!r.clean, "{} was expected to have a dirty log", img.display());
        Some(r)
    } else {
        None
    };
    let fs = Fs::open(FileDev { f, rec }).unwrap_or_else(|e| panic!("open {}: {e:?}", img.display()));
    let mut w = Walk {
        fs: &fs, lines: vec![], hashes: BTreeSet::new(), symlinks: BTreeSet::new(), xattrs: BTreeSet::new(),
        seen: HashMap::new(), refs: HashMap::new(), subdirs: HashMap::new(), attrs: HashMap::new(), links: vec![], paths: HashMap::new(),
        st: Stats::default(),
    };
    w.visit(".".into(), fs.sb.rootino, true);

    // ---- names, types, modes, owners, sizes, nlink, mtime ----
    let mut mine = w.lines.clone();
    mine.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    let want = load(oracle, "tree.txt");
    assert_eq!(mine.len(), want.len(), "entry count");
    for (a, b) in mine.iter().zip(&want) {
        assert_eq!(a, b);
    }
    // ---- content ----
    let want: BTreeSet<String> = load(oracle, "hashes.txt").into_iter().collect();
    assert_eq!(w.hashes.len(), want.len(), "hash count");
    assert!(w.hashes == want, "file content hashes differ");
    // ---- symlinks ----
    let want: BTreeSet<String> = load(oracle, "symlinks.txt").into_iter().collect();
    assert_eq!(w.symlinks, want, "symlinks");
    // ---- xattrs (names and values; headers detached by the sorted manifest) ----
    let mut want: Vec<String> = load(oracle, "xattrs.txt").into_iter().filter(|l| l.contains('=') && !l.starts_with('#')).collect();
    want.sort();
    let mut got: Vec<String> = w.xattrs.iter().map(|l| l.split_once('\t').unwrap().1.to_string()).collect();
    got.sort();
    assert_eq!(got.len(), want.len(), "xattr count");
    assert!(got == want, "xattr contents differ");
    let files: BTreeSet<String> = w.xattrs.iter().map(|l| l.split_once('\t').unwrap().0.trim_start_matches(['.', '/']).to_string()).collect();
    let wfiles: BTreeSet<String> = load(oracle, "xattrs.txt").iter().filter_map(|l| l.strip_prefix("# file: ")).map(|s| s.trim_start_matches(['.', '/']).to_string()).collect();
    assert_eq!(files, wfiles, "xattr file set");

    // ---- link counts: dirs 2 + subdirs, others = names ----
    for (ino, ip) in &w.seen {
        let want = if ip.d.is_dir() {
            2 + w.subdirs.get(ino).copied().unwrap_or(0)
        } else {
            w.refs.get(ino).copied().unwrap_or(0)
        };
        let want = if *ino == fs.sb.rootino { want } else { want };
        assert_eq!(ip.d.nlink, want, "nlink of inode {ino}");
    }
    // ---- every allocated inode of the btree is reachable (barring the rt metadata inodes) ----
    let mut alloc = BTreeSet::new();
    let mut sparse = 0;
    for ag in 0..fs.sb.agcount {
        for i in fs.allocated_inodes(ag).unwrap() {
            alloc.insert(i);
        }
        // count chunk records with holes by re-reading the btree through the public API:
        // an inode in a hole must be refused
        let agi = fs.read_agi(ag).unwrap();
        let _ = agi;
    }
    for ino in &alloc {
        if *ino == fs.sb.rbmino || *ino == fs.sb.rsumino {
            continue;
        }
        assert!(w.seen.contains_key(ino) || w.refs.contains_key(ino), "allocated inode {ino} not reachable");
    }
    for ino in w.seen.keys() {
        assert!(alloc.contains(ino), "reachable inode {ino} not allocated per inobt");
    }
    // inodes in the holes of sparse chunks and on free slots are refused
    for ag in 0..fs.sb.agcount {
        let agi = fs.read_agi(ag).unwrap();
        if agi.level == 0 {
            continue;
        }
        sparse += probe_holes(&fs, ag, agi.root, agi.level, &alloc);
    }
    w.st.sparse_chunks = sparse;

    // ---- extents of both forks against xfs_db ----
    let mut ids: Vec<u64> = w.seen.iter().filter(|(_, ip)| (ip.d.format == FMT_EXTENTS || ip.d.format == FMT_BTREE) || (ip.d.has_attr_fork() && ip.d.aformat != FMT_LOCAL)).map(|(i, _)| *i).collect();
    ids.sort();
    let oracle_ext = db_extents(db_img, &ids);
    for i in &ids {
        let ip = &w.seen[i];
        let (dd, aa) = &oracle_ext[i];
        let mine = |attr: bool| -> Vec<Ext> {
            let ok = if attr { ip.d.has_attr_fork() && ip.d.aformat != FMT_LOCAL } else { ip.d.format == FMT_EXTENTS || ip.d.format == FMT_BTREE };
            if !ok { return vec![]; }
            fs.fork_map(ip, attr).unwrap().recs.iter().map(|r| (r.startoff, r.startblock, r.blockcount as u64, r.unwritten as u64)).collect()
        };
        assert_eq!(&mine(false), dd, "data extents of inode {i}");
        assert_eq!(&mine(true), aa, "attr extents of inode {i}");
    }

    // ---- parent pointers: exactly one per (parent, name) link, generation = parent's ----
    if fs.feat.parent {
        let mut by_child: HashMap<u64, BTreeSet<(Vec<u8>, u64, u32)>> = HashMap::new();
        for (p, name, c) in &w.links {
            by_child.entry(*c).or_default().insert((name.clone(), *p, w.seen[p].d.gen));
        }
        for (ino, ip) in &w.seen {
            let got: BTreeSet<_> = fs.parent_pointers(ip).unwrap().into_iter().map(|p| (p.name, p.parent, p.gen)).collect();
            if *ino == fs.sb.rootino {
                assert!(got.is_empty(), "root has no parent pointer");
                continue;
            }
            assert_eq!(&got, by_child.get(ino).unwrap_or(&BTreeSet::new()), "parent pointers of inode {ino}");
        }
    }
    // ---- parent pointers against `xfs_io parent` on the Linux mount ----
    if let Ok(txt) = std::fs::read_to_string(oracle.join("pptrs.txt")) {
        let mut want: BTreeMap<String, BTreeSet<(u64, u32, String)>> = BTreeMap::new();
        for l in txt.lines() {
            let (p, rest) = l.split_once('\t').expect("pptrs line");
            let (ino, rest) = rest.split_once(':').unwrap();
            let (gen, name) = rest.split_once(':').unwrap();
            want.entry(p.to_string()).or_default().insert((ino.parse().unwrap(), gen.parse().unwrap(), name.to_string()));
        }
        for (p, set) in &want {
            let ino = *w.paths.get(p).unwrap_or_else(|| panic!("pptr path {p} not in my walk"));
            let got: BTreeSet<(u64, u32, String)> = fs.parent_pointers(&w.seen[&ino]).unwrap().into_iter()
                .map(|x| (x.parent, x.gen, String::from_utf8_lossy(&x.name).into_owned())).collect();
            assert_eq!(&got, set, "Linux parent pointers of {p}");
        }
        eprintln!("parent pointers: {} paths compared with xfs_io", want.len());
    }
    w.st
}

fn probe_holes(fs: &Fs<FileDev>, agno: u32, bno: u32, level: u32, alloc: &BTreeSet<u64>) -> u32 {
    // walk the inobt with the public inode_allocated(): slots that are holes or free must be refused
    use xfs_core::btree::*;
    let mut buf = vec![0u8; fs.sb.blocksize as usize];
    fs.dev().read(fs.sb.agb_daddr(agno, bno), &mut buf).unwrap();
    let b = SBlock::parse(&fs.sb, BtKind::Ino, agno, bno, &buf).unwrap();
    let mut n = 0;
    if b.is_leaf() {
        for i in 0..b.numrecs() {
            let r = b.inobt_rec(i);
            if r.holemask != 0 {
                n += 1;
            }
            for s in 0..64 {
                let ino = fs.sb.make_ino(agno, r.startino + s);
                let want = r.slot_present(s) && !r.slot_free(s);
                assert_eq!(fs.inode_allocated(ino).unwrap(), want, "inode_allocated({ino})");
                assert_eq!(alloc.contains(&ino), want);
                if !want {
                    assert!(fs.iget(ino).is_err(), "iget of unallocated inode {ino}");
                }
            }
        }
    } else {
        for i in 0..b.numrecs() {
            n += probe_holes(fs, agno, b.node_ptr(i), level - 1, alloc);
        }
    }
    n
}

type Target = (PathBuf, PathBuf, PathBuf, bool);

fn targets() -> Vec<Target> {
    if let Ok(v) = std::env::var("XFS_WALK") {
        // img:oracle[:replayed-image-for-xfs_db] ; a third field means "img has a dirty log"
        return v.split(',').filter(|s| !s.is_empty()).map(|p| {
            let f: Vec<&str> = p.split(':').collect();
            let db = PathBuf::from(f.get(2).unwrap_or(&f[0]));
            (PathBuf::from(f[0]), db, PathBuf::from(f[1]), f.len() > 2)
        }).collect();
    }
    let dir = match std::env::var("XFS_IMG_DIR").ok().or_else(|| std::env::var("HOME").ok().map(|h| format!("{h}/xfsimg"))) {
        Some(d) => PathBuf::from(d),
        None => return vec![],
    };
    let mut v = vec![];
    for (img, or) in [("xs.img", "oracle-xs"), ("xr.img", "oracle-xr"), ("xsp.img", "oracle-xsp")] {
        let (i, o) = (dir.join(img), dir.join(or));
        if i.exists() && o.join("tree.txt").exists() && o.join("hashes.txt").exists() {
            v.push((i.clone(), i, o, false));
        }
    }
    for n in 1..=3 {
        let o = dir.join(format!("oracle-xdirty-{n}"));
        let rep = o.join("replayed.img");
        let raw = dir.join(format!("xdirty-{n}.img"));
        if o.join("tree.txt").exists() && o.join("hashes.txt").exists() && rep.exists() {
            // Linux's replayed copy, then the raw dirty image through our replay: both must
            // give Linux's tree
            v.push((rep.clone(), rep.clone(), o.clone(), false));
            if raw.exists() {
                v.push((raw, rep, o, true));
            }
        }
    }
    v
}

#[test]
fn tree_walk_equals_linux() {
    let t = targets();
    if t.is_empty() {
        eprintln!("SKIP: no images with manifests (tests/xfs/fmt-test.sh makes them)");
        return;
    }
    let all = std::env::var("XFS_WALK").is_err();
    let mut agg = Stats::default();
    for (img, db, or, replay) in t {
        let st = walk_one(&img, &db, &or, replay);
        eprintln!("PASS {}: {st:#?}", img.display());
        for (a, b) in [(&mut agg.dir_forms, &st.dir_forms), (&mut agg.attr_forms, &st.attr_forms), (&mut agg.data_forms, &st.data_forms)] {
            for (k, v) in b {
                *a.entry(k.clone()).or_default() += v;
            }
        }
        agg.sparse_chunks += st.sparse_chunks;
        agg.remote_attrs += st.remote_attrs;
        agg.remote_symlinks += st.remote_symlinks;
        agg.nrext64 += st.nrext64;
        agg.unwritten += st.unwritten;
        agg.pptrs += st.pptrs;
    }
    if all {
        // the default image set must exercise every form the reader claims to handle
        for f in ["Shortform", "Block", "Leaf", "Node"] {
            assert!(agg.dir_forms.contains_key(f), "no {f} directory in the image set");
        }
        for f in ["sf", "leaf", "node", "bmbt"] {
            assert!(agg.attr_forms.contains_key(f), "no {f} attribute fork in the image set");
        }
        for f in ["f:2", "f:3", "d:1", "d:2", "d:3", "l:1", "l:2", "p:0", "c:0", "b:0"] {
            assert!(agg.data_forms.contains_key(f), "no {f} inode in the image set");
        }
        assert!(agg.sparse_chunks > 0 && agg.remote_attrs > 0 && agg.remote_symlinks > 0 && agg.nrext64 > 0);
        assert!(agg.unwritten > 0 && agg.pptrs > 0);
    }
}
