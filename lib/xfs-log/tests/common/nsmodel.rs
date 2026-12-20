//! Shared by tests/opsns.rs and examples/xfsns.rs (lane xfsw6): the script interpreter for the
//! name operations of `ops_ns`, the namespace model, the seeded random workload, the tree reader
//! (xfs-core on an image plus our replay) and the state check after a crash.
#![allow(dead_code)]
use super::sim::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::rc::Rc;
use xfs_core::dir::*;
use xfs_core::inode::*;
use xfs_core::read::Fs;
use xfs_core::sb::Superblock;
use xfs_log::ops_ns::*;
use xfs_log::ops_ns::{link, rename, rmdir, unlink};
use xfs_log::*;

pub const T0: i64 = 1_700_000_000;
pub fn nowk(k: u64) -> Now {
    (T0 + k as i64, (k * 7919 % 1_000_000_000) as u32)
}
pub const CR: Creds = Creds { uid: 0, gid: 0, umask: 0o022 };
pub const CFG: NsCfg = NsCfg { read_only: false };

pub fn errname(e: &LogError) -> &'static str {
    match errno(e) {
        1 => "EPERM",
        2 => "ENOENT",
        5 => "EIO",
        7 => "E2BIG",
        11 => "EAGAIN",
        12 => "ENOMEM",
        13 => "EACCES",
        16 => "EBUSY",
        17 => "EEXIST",
        18 => "EXDEV",
        20 => "ENOTDIR",
        21 => "EISDIR",
        22 => "EINVAL",
        28 => "ENOSPC",
        30 => "EROFS",
        31 => "EMLINK",
        34 => "ERANGE",
        36 => "ENAMETOOLONG",
        39 => "ENOTEMPTY",
        61 => "ENODATA",
        95 => "EOPNOTSUPP",
        117 => "EUCLEAN",
        _ => "E?",
    }
}

// ---- images ----

pub struct Raw<'a>(pub &'a File);
impl BlockDev for Raw<'_> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        buf.fill(0);
        self.0.read_at(buf, daddr * 512).map_err(|_| LogError::Io)?;
        Ok(())
    }
}
pub struct View {
    pub f: File,
    pub rec: Option<Rc<Recovered>>,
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
pub fn open_sb(f: &File) -> Superblock {
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    Superblock::open(&b).expect("superblock").0
}
pub fn copy_sparse(src: &str, dst: &str) -> File {
    let _ = std::fs::remove_file(dst);
    assert!(std::process::Command::new("cp").args(["--sparse=always", src, dst]).status().unwrap().success());
    std::fs::OpenOptions::new().read(true).write(true).open(dst).unwrap()
}
pub fn apply_journal(out: &File, journal: &[Ev]) {
    for e in journal {
        if let Ev::W { daddr, data, .. } = e {
            out.write_all_at(data, daddr * 512).unwrap();
        }
    }
    out.sync_all().unwrap();
}

// ---- the tree as an image shows it ----

#[derive(Clone, Debug, PartialEq)]
pub struct Ent {
    pub path: String,
    pub ino: u64,
    pub ft: u8,
    pub nlink: u32,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub blocks: u64,
    pub mt: (i64, u32),
    pub ct: (i64, u32),
    pub rdev: (u32, u32),
    pub tgt: Vec<u8>,
    pub xa: Vec<(String, Vec<u8>)>,
}
fn hex(b: &[u8]) -> String {
    if b.is_empty() {
        "-".into()
    } else {
        b.iter().map(|x| format!("{:02x}", x)).collect()
    }
}
impl Ent {
    /// `full`: also size, blocks and the times (what Linux's stat gives).
    pub fn line(&self, full: bool) -> String {
        let xa: Vec<String> = self.xa.iter().map(|(n, v)| format!("{}={}", n, hex(v))).collect();
        let mut s = format!(
            "{} ino={} mode={:o} nlink={} uid={} gid={} rdev={}:{} tgt={} xa={}",
            self.path,
            self.ino,
            self.mode,
            self.nlink,
            self.uid,
            self.gid,
            self.rdev.0,
            self.rdev.1,
            hex(&self.tgt),
            if xa.is_empty() { "-".to_string() } else { xa.join(",") }
        );
        if full {
            s += &format!(" size={} blocks={} mt={}.{:09} ct={}.{:09}", self.size, self.blocks, self.mt.0, self.mt.1, self.ct.0, self.ct.1);
        }
        s
    }
}
#[derive(Default)]
pub struct Tree {
    pub ents: BTreeMap<String, Ent>,
    pub alloc: BTreeSet<u64>,
}
impl Tree {
    pub fn lines(&self, full: bool) -> Vec<String> {
        self.ents.values().map(|e| e.line(full)).collect()
    }
    pub fn hash(&self) -> u64 {
        hash_lines(&self.lines(false))
    }
    pub fn reach(&self) -> BTreeSet<u64> {
        self.ents.values().map(|e| e.ino).collect()
    }
}
pub fn hash_lines(l: &[String]) -> u64 {
    l.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, s| s.bytes().chain([b'\n']).fold(h, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)))
}

fn xa_name(a: &xfs_core::read::AttrEnt) -> (String, Vec<u8>) {
    let n = String::from_utf8_lossy(&a.name).to_string();
    if a.flags & xfs_core::attr::ATTR_ROOT != 0 {
        (format!("trusted.{}", n), a.value.clone())
    } else if a.flags & xfs_core::attr::ATTR_SECURE != 0 {
        (format!("security.{}", n), a.value.clone())
    } else {
        (format!("user.{}", n), a.value.clone())
    }
}

/// Read the tree below `/sub` (the whole allocated-inode set too). `rec`: through our replay.
pub fn walk(f: &File, rec: Option<Rc<Recovered>>, sub: &str) -> std::result::Result<Tree, String> {
    let sb = open_sb(f);
    let fs = Fs::open(View { f: f.try_clone().unwrap(), rec }).map_err(|e| format!("fs open {:?}", e))?;
    let mut t = Tree::default();
    for ag in 0..sb.agcount {
        t.alloc.extend(fs.allocated_inodes(ag).map_err(|e| format!("allocated inodes {:?}", e))?);
    }
    let rip = fs.iget(sb.rootino).map_err(|e| format!("root {:?}", e))?;
    let top = match fs.lookup(&rip, sub.as_bytes()).map_err(|e| format!("lookup {:?}", e))? {
        Some(e) => e,
        None => return Ok(t),
    };
    let bsz = sb.blocksize as u64 / 512;
    let mk = |path: String, ip: &xfs_core::read::Inode, ft: u8| -> std::result::Result<Ent, String> {
        let d = &ip.d;
        let tgt = if ft == FT_SYMLINK { fs.readlink(ip).map_err(|e| format!("{} readlink {:?}", path, e))? } else { vec![] };
        let rdev = if ft == FT_CHRDEV || ft == FT_BLKDEV { ip.rdev(&sb) } else { (0, 0) };
        let mut xa: Vec<(String, Vec<u8>)> = Vec::new();
        for a in fs.attr_list(ip).map_err(|e| format!("{} attrs {:?}", path, e))? {
            xa.push(xa_name(&a));
            // the ACLs are listed twice, as their system name (user-space format) and as the raw attribute
            if a.flags & xfs_core::attr::ATTR_ROOT != 0 && (a.name == ACL_ACCESS_ATTR || a.name == ACL_DEFAULT_ATTR) {
                let acl = acl_from_disk(&a.value).unwrap_or_default();
                xa.push((if a.name == ACL_ACCESS_ATTR { "system.posix_acl_access" } else { "system.posix_acl_default" }.into(), acl_to_user(&acl)));
            }
        }
        xa.sort();
        Ok(Ent {
            path,
            ino: ip.ino,
            ft,
            nlink: d.nlink,
            mode: d.mode,
            uid: d.uid,
            gid: d.gid,
            size: d.size,
            blocks: d.nblocks * bsz,
            mt: (d.mtime.sec, d.mtime.nsec),
            ct: (d.ctime.sec, d.ctime.nsec),
            rdev,
            tgt,
            xa,
        })
    };
    let tip = fs.iget(top.ino).map_err(|e| format!("iget {:?}", e))?;
    t.ents.insert(format!("/{}", sub), mk(format!("/{}", sub), &tip, FT_DIR)?);
    let mut stack = vec![(format!("/{}", sub), top.ino)];
    let mut seen = BTreeSet::new();
    while let Some((path, ino)) = stack.pop() {
        if !seen.insert(ino) {
            return Err(format!("directory {} reached twice", ino));
        }
        let dp = fs.iget(ino).map_err(|e| format!("iget dir {} {:?}", ino, e))?;
        let mut subdirs = 0;
        for e in fs.readdir(&dp).map_err(|e| format!("readdir {} {:?}", path, e))? {
            if e.name == b"." || e.name == b".." {
                continue;
            }
            let ip = fs.iget(e.ino).map_err(|er| format!("iget {} {:?}", e.ino, er))?;
            let ftm = match ip.d.mode & S_IFMT {
                S_IFDIR => FT_DIR,
                S_IFREG => FT_REG_FILE,
                S_IFLNK => FT_SYMLINK,
                S_IFCHR => FT_CHRDEV,
                S_IFBLK => FT_BLKDEV,
                S_IFIFO => FT_FIFO,
                S_IFSOCK => FT_SOCK,
                _ => 0,
            };
            if ftm != e.ftype {
                return Err(format!("{}/{}: ftype {} does not match the inode mode", path, String::from_utf8_lossy(&e.name), e.ftype));
            }
            let p = format!("{}/{}", path, String::from_utf8_lossy(&e.name));
            if ftm == FT_DIR {
                subdirs += 1;
                stack.push((p.clone(), e.ino));
            }
            if t.ents.insert(p.clone(), mk(p.clone(), &ip, ftm)?).is_some() {
                return Err(format!("{} twice", p));
            }
        }
        if dp.d.nlink != 2 + subdirs {
            return Err(format!("{}: directory link count {} for {} subdirectories", path, dp.d.nlink, subdirs));
        }
    }
    // hard links: the link count of a file is the number of names in the tree plus names outside (none)
    let mut names: BTreeMap<u64, u32> = BTreeMap::new();
    for e in t.ents.values().filter(|e| e.ft != FT_DIR) {
        *names.entry(e.ino).or_default() += 1;
    }
    for e in t.ents.values().filter(|e| e.ft != FT_DIR) {
        if e.nlink != names[&e.ino] {
            return Err(format!("{}: link count {} but {} names", e.path, e.nlink, names[&e.ino]));
        }
    }
    Ok(t)
}

// ---- crash images and our recovery ----

/// Recover `img` in memory, write the result home on a copy `out`, leave a clean log there, free the
/// inodes of the unlinked lists with our own writer, unmount: the image as a mount of this crate leaves it.
/// Returns the number of inodes reclaimed.
pub fn recover_and_reclaim(img: &str, out: &str) -> std::result::Result<u32, String> {
    let f = File::open(img).unwrap();
    let sb = open_sb(&f);
    let rec = recover(&Raw(&f), &sb).map_err(|e| format!("our replay: {:?}", e))?;
    let o = copy_sparse(img, out);
    for (d, s) in &rec.sectors {
        o.write_all_at(&s[..], d * 512).unwrap();
    }
    let mut dev = SimDev::new(File::open(out).unwrap());
    format_clean_log(&mut dev, &sb, rec.head.cycle + 2, 0).map_err(|e| format!("clean log {:?}", e))?;
    apply_journal(&o, &dev.journal);
    let mut xl = XLog::open(SimDev::new(File::open(out).unwrap()), sb).map_err(|e| format!("open after recovery {:?}", e))?;
    let n = reclaim_unlinked(&mut xl).map_err(|e| format!("reclaim {:?}", e))?;
    xl.unmount().map_err(|e| format!("unmount {:?}", e))?;
    apply_journal(&o, &xl.dev.journal);
    Ok(n)
}

// ---- the script interpreter ----

pub fn resolve(xl: &XLog<SimDev>, root: u64, path: &str) -> Result<u64> {
    let mut cur = root;
    for c in path.split('/').filter(|c| !c.is_empty()) {
        cur = dir_lookup(xl, cur, c.as_bytes())?.ok_or(LogError::NotFound)?.ino;
    }
    Ok(cur)
}
fn split(xl: &XLog<SimDev>, root: u64, path: &str) -> Result<(u64, Vec<u8>)> {
    let p = path.trim_end_matches('/');
    let (d, n) = p.rsplit_once('/').unwrap_or(("", p));
    let dp = resolve(xl, root, d)?;
    if be16v(&xl.inode_view(dp)?) & S_IFMT != S_IFDIR {
        return Err(LogError::NotDir);
    }
    Ok((dp, n.as_bytes().to_vec()))
}
fn be16v(ip: &[u8]) -> u16 {
    u16::from_be_bytes([ip[2], ip[3]])
}
pub fn parse_acl(s: &str) -> Vec<AclEnt> {
    if s == "-" {
        return vec![];
    }
    s.split(',')
        .map(|e| {
            let p: Vec<&str> = e.split(':').collect();
            let tag = match (p[0], p[1].is_empty()) {
                ("u", true) => ACL_USER_OBJ,
                ("u", false) => ACL_USER,
                ("g", true) => ACL_GROUP_OBJ,
                ("g", false) => ACL_GROUP,
                ("m", _) => ACL_MASK,
                _ => ACL_OTHER,
            };
            let perm = (p[2].contains('r') as u16) * 4 + (p[2].contains('w') as u16) * 2 + p[2].contains('x') as u16;
            AclEnt { tag, perm, id: if matches!(tag, ACL_USER | ACL_GROUP) { p[1].parse().unwrap() } else { 0 } }
        })
        .collect()
}
/// "~N" is N letters n.
pub fn expand(s: &str) -> String {
    let mut out = String::new();
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < b.len() {
        if b[i] == '~' && i + 1 < b.len() && b[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            let mut n = 0usize;
            while j < b.len() && b[j].is_ascii_digit() {
                n = n * 10 + b[j].to_digit(10).unwrap() as usize;
                j += 1;
            }
            out.push_str(&"n".repeat(n));
            i = j;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}
pub fn fillval(spec: &str) -> Vec<u8> {
    match spec.strip_prefix('@') {
        Some(n) => (0..n.parse::<usize>().unwrap()).map(|i| b'a' + (i % 23) as u8).collect(),
        None => spec.as_bytes().to_vec(),
    }
}

/// Run one script line. The refusals must leave the log writer untouched: the journal, the CIL and
/// the shutdown state are the same afterwards (asserted).
pub fn exec(xl: &mut XLog<SimDev>, root: u64, step: u64, line: &str) -> Result<()> {
    let line = &expand(line.split("=>").next().unwrap().trim());
    let w: Vec<&str> = line.split_whitespace().collect();
    let now = nowk(step);
    let before = (xl.dev.journal.len(), xl.cil_len(), xl.ail_len(), xl.is_shutdown());
    let r = exec_inner(xl, root, now, &w);
    if r.is_err() {
        let after = (xl.dev.journal.len(), xl.cil_len(), xl.ail_len(), xl.is_shutdown());
        assert_eq!(before, after, "{}: a refused operation changed the log writer ({:?})", line, r);
    }
    r
}
fn exec_inner(xl: &mut XLog<SimDev>, root: u64, now: Now, w: &[&str]) -> Result<()> {
    let oct = |s: &str| u16::from_str_radix(s, 8).unwrap();
    match w[0] {
        "mkdir" | "create" => {
            let (dp, n) = split(xl, root, w[1])?;
            let m = w.get(2).map_or(if w[0] == "mkdir" { 0o755 } else { 0o644 }, |s| oct(s));
            if w[0] == "mkdir" { mkdir(xl, &CFG, dp, &n, m, &CR, None, now) } else { create_file(xl, &CFG, dp, &n, m, &CR, None, now) }.map(|_| ())
        }
        "symlink" | "symlinkn" => {
            let (dp, n) = split(xl, root, w[1])?;
            let t = if w[0] == "symlinkn" { vec![b'x'; w[2].parse().unwrap()] } else { w[2].as_bytes().to_vec() };
            symlink(xl, &CFG, dp, &n, &t, &CR, now).map(|_| ())
        }
        "mknod" => {
            let (dp, n) = split(xl, root, w[1])?;
            let (mode, dev) = match w[2] {
                "c" => (S_IFCHR | 0o666, (w[3].parse().unwrap(), w[4].parse().unwrap())),
                "b" => (S_IFBLK | 0o666, (w[3].parse().unwrap(), w[4].parse().unwrap())),
                "p" => (S_IFIFO | 0o666, (0, 0)),
                "s" => (S_IFSOCK | 0o666, (0, 0)),
                "r" => (S_IFREG | 0o666, (0, 0)),
                "d" => (S_IFDIR | 0o755, (0, 0)),
                "l" => (S_IFLNK | 0o777, (0, 0)),
                "w" => (S_IFCHR | 0o666, (0, 0)),
                _ => panic!("mknod kind"),
            };
            mknod(xl, &CFG, dp, &n, mode, dev, &CR, now).map(|_| ())
        }
        "link" => {
            let src = resolve(xl, root, w[1])?;
            let (dp, n) = split(xl, root, w[2])?;
            link(xl, &CFG, dp, &n, src, now)
        }
        "unlink" => {
            let (dp, n) = split(xl, root, w[1])?;
            unlink(xl, &CFG, dp, &n, now).map(|_| ())
        }
        "rmdir" => {
            let (dp, n) = split(xl, root, w[1])?;
            rmdir(xl, &CFG, dp, &n, now).map(|_| ())
        }
        "rename" => {
            let (odp, on) = split(xl, root, w[1])?;
            let (ndp, nn) = split(xl, root, w[2])?;
            let fl = match w.get(3) {
                Some(&"noreplace") => RENAME_NOREPLACE,
                Some(&"exchange") => RENAME_EXCHANGE,
                Some(&"whiteout") => RENAME_WHITEOUT,
                _ => 0,
            };
            rename(xl, &CFG, odp, &on, ndp, &nn, fl, now)
        }
        "setxattr" => {
            let ino = resolve(xl, root, w[1])?;
            let fl = match w.get(4) {
                Some(&"create") => XATTR_CREATE,
                Some(&"replace") => XATTR_REPLACE,
                _ => 0,
            };
            let name = if w[2].starts_with("@") { vec![b'n'; w[2][1..].parse().unwrap()] } else { w[2].as_bytes().to_vec() };
            xattr_set(xl, &CFG, ino, &name, &fillval(w[3]), fl, now)
        }
        "removexattr" => {
            let ino = resolve(xl, root, w[1])?;
            xattr_remove(xl, &CFG, ino, w[2].as_bytes(), now)
        }
        "chmod" => {
            let ino = resolve(xl, root, w[1])?;
            setattr(xl, &CFG, ino, &SetAttr { mode: Some(oct(w[2])), ..Default::default() }, now)
        }
        "chown" => {
            let ino = resolve(xl, root, w[1])?;
            setattr(xl, &CFG, ino, &SetAttr { uid: Some(w[2].parse().unwrap()), gid: Some(w[3].parse().unwrap()), kill_suid: true, ..Default::default() }, now)
        }
        "utimes" => {
            let ino = resolve(xl, root, w[1])?;
            let t = (w[2].parse().unwrap(), w[3].parse().unwrap());
            setattr(xl, &CFG, ino, &SetAttr { atime: Some(t), mtime: Some(t), ..Default::default() }, now)
        }
        "touch" => {
            let ino = resolve(xl, root, w[1])?;
            setattr(xl, &CFG, ino, &SetAttr { atime: Some(now), mtime: Some(now), ..Default::default() }, now)
        }
        "reclaim" => reclaim_unlinked(xl).map(|_| ()),
        "projinherit" => {
            let ino = resolve(xl, root, w[1])?;
            setattr(xl, &CFG, ino, &SetAttr { projinherit: Some(w[2] == "on"), ..Default::default() }, now)
        }
        "projid" => {
            let ino = resolve(xl, root, w[1])?;
            setattr(xl, &CFG, ino, &SetAttr { projid: Some(w[2].parse().unwrap()), ..Default::default() }, now)
        }
        "setacl" | "setdacl" => {
            let ino = resolve(xl, root, w[1])?;
            let a = parse_acl(w[2]);
            acl_set(xl, &CFG, ino, w[0] == "setdacl", if a.is_empty() { None } else { Some(&a) }, now)
        }
        "tmplink" => {
            let (dp, n) = split(xl, root, w[1])?;
            let ino = tmpfile(xl, &CFG, dp, w.get(2).map_or(0o644, |s| oct(s)), &CR, now)?;
            link_tmpfile(xl, &CFG, dp, &n, ino, now)
        }
        "tmpdrop" => {
            let dp = resolve(xl, root, w[1])?;
            let ino = tmpfile(xl, &CFG, dp, 0o644, &CR, now)?;
            release(xl, &CFG, ino)
        }
        "chattr" => {
            // the flags are set by a transaction of the test (no operation of the layer does it)
            let ino = resolve(xl, root, w[1])?;
            let bit: u16 = match &w[2][1..] {
                "i" => 1 << 3,
                "a" => 1 << 4,
                _ => panic!("chattr flag"),
            };
            let mut tp = xl.trans_alloc(8192)?;
            let ip = xl.inode_mut(&mut tp, ino)?;
            let f = u16::from_be_bytes([ip[90], ip[91]]);
            let f = if w[2].starts_with('+') { f | bit } else { f & !bit };
            ip[90..92].copy_from_slice(&f.to_be_bytes());
            xl.log_inode(&mut tp, ino)?;
            xl.trans_commit(tp)
        }
        c => panic!("unknown script command {}", c),
    }
}

/// Expected result of a script line: (Linux, ours) error names, "OK" for none.
pub fn expect_of(line: &str) -> (String, String) {
    match line.split_once("=>") {
        None => ("OK".into(), "OK".into()),
        Some((_, e)) => match e.trim().split_once('/') {
            Some((l, o)) => (l.trim().into(), o.trim().into()),
            None => (e.trim().into(), e.trim().into()),
        },
    }
}

// ---- the model and the seeded workload ----

#[derive(Clone)]
pub struct Node {
    pub ft: u8,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub rdev: (u32, u32),
    pub tgt: Vec<u8>,
    pub xa: BTreeMap<String, Vec<u8>>,
    pub ents: BTreeMap<Vec<u8>, u64>,
}
#[derive(Clone, Default)]
pub struct Model {
    pub nodes: BTreeMap<u64, Node>,
    pub root: u64,
    /// Allocated but unreachable: unlinked files, removed directories, O_TMPFILEs.
    pub open: BTreeSet<u64>,
    pub tmp: BTreeSet<u64>,
}
impl Model {
    pub fn hash(&self) -> u64 {
        hash_lines(&self.lines())
    }
    pub fn lines(&self) -> Vec<String> {
        let mut out = BTreeMap::new();
        if self.nodes.contains_key(&self.root) {
            let mut stack = vec![("/w".to_string(), self.root)];
            while let Some((p, i)) = stack.pop() {
                let n = &self.nodes[&i];
                let nl = if n.ft == FT_DIR { 2 + n.ents.values().filter(|c| self.nodes[c].ft == FT_DIR).count() as u32 } else { n.nlink };
                let e = Ent {
                    path: p.clone(),
                    ino: i,
                    ft: n.ft,
                    nlink: nl,
                    mode: n.mode,
                    uid: n.uid,
                    gid: n.gid,
                    size: 0,
                    blocks: 0,
                    mt: (0, 0),
                    ct: (0, 0),
                    rdev: n.rdev,
                    tgt: n.tgt.clone(),
                    xa: n.xa.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                };
                out.insert(p.clone(), e.line(false));
                for (name, c) in &n.ents {
                    stack.push((format!("{}/{}", p, String::from_utf8_lossy(name)), *c));
                }
            }
        }
        out.into_values().collect()
    }
}

pub struct Run {
    pub journal: Vec<Ev>,
    pub hashes: Vec<u64>,
    /// (journal length, number of states reached) at every checkpoint
    pub acks: Vec<(usize, usize)>,
    pub base: BTreeSet<u64>,
    pub ever: BTreeSet<u64>,
}

pub struct Cfgw {
    pub ops: usize,
    /// Which workload: 0 mixed, 1 grows one directory past the block form first.
    pub scen: u32,
    pub unmount: bool,
}

fn val(rng: &mut Rng) -> Vec<u8> {
    let n = match rng.below(8) {
        0 => 5000,
        1 => 300,
        _ => 1 + rng.below(40) as usize,
    };
    (0..n).map(|i| b'A' + ((i as u64 + rng.below(3)) % 26) as u8).collect()
}

/// The model's idea of what rename does (Linux's rules); Err(name) when it must be refused.
fn model_rename(m: &mut Model, odp: u64, on: &[u8], ndp: u64, nn: &[u8], noreplace: bool) -> std::result::Result<(), &'static str> {
    let s = m.nodes[&odp].ents.get(on).copied().ok_or("ENOENT")?;
    let t = m.nodes[&ndp].ents.get(nn).copied();
    if odp == ndp && on == nn {
        return if noreplace { Err("EEXIST") } else { Ok(()) };
    }
    let sdir = m.nodes[&s].ft == FT_DIR;
    if let Some(t) = t {
        if noreplace {
            return Err("EEXIST");
        }
        if t == s {
            return Ok(());
        }
        let tdir = m.nodes[&t].ft == FT_DIR;
        if sdir && !tdir {
            return Err("ENOTDIR");
        }
        if sdir && !m.nodes[&t].ents.is_empty() {
            return Err("EEXIST");
        }
        if !sdir && tdir {
            return Err("EISDIR");
        }
    }
    if sdir && odp != ndp {
        let mut cur = ndp;
        loop {
            if cur == s {
                return Err("EINVAL");
            }
            if cur == m.root {
                break;
            }
            cur = m.nodes.iter().find(|(_, n)| n.ents.values().any(|c| *c == cur) && n.ft == FT_DIR).map(|(i, _)| *i).ok_or("EINVAL")?;
        }
    }
    if let Some(t) = t {
        m.nodes.get_mut(&ndp).unwrap().ents.remove(nn);
        if !sdir {
            let n = m.nodes.get_mut(&t).unwrap();
            n.nlink -= 1;
            if n.nlink == 0 {
                m.open.insert(t);
            }
        } else {
            m.open.insert(t);
        }
    }
    m.nodes.get_mut(&odp).unwrap().ents.remove(on);
    m.nodes.get_mut(&ndp).unwrap().ents.insert(nn.to_vec(), s);
    Ok(())
}

pub fn workload(base: &str, seed: u64, cfg: &Cfgw) -> Run {
    let f = File::open(base).unwrap();
    let sb = open_sb(&f);
    let base_alloc = {
        let fs = Fs::open(View { f: f.try_clone().unwrap(), rec: None }).unwrap();
        let mut s = BTreeSet::new();
        for ag in 0..sb.agcount {
            s.extend(fs.allocated_inodes(ag).unwrap());
        }
        s
    };
    let mut xl = XLog::open(SimDev::new(File::open(base).unwrap()), sb.clone()).expect("open log");
    if let Some(n) = std::env::var("XFS_CACHE_MAX").ok().and_then(|v| v.parse().ok()) {
        xl.cache_max = n;
    }
    if seed % 4 == 3 {
        xl.iclog_bytes = 2048;
    }
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut m = Model::default();
    let mut hashes = vec![m.hash()];
    let mut acks = vec![(0usize, 0usize)];
    let mut ever = BTreeSet::new();
    let mut cpseen = xl.stats.checkpoints;
    let mut ctr = 0u64;
    let rootino = sb.rootino;
    // /w
    let w = mkdir(&mut xl, &CFG, rootino, b"w", 0o755, &CR, None, nowk(0)).expect("mkdir /w");
    m.root = w;
    m.nodes.insert(w, Node { ft: FT_DIR, mode: S_IFDIR | 0o755, uid: 0, gid: 0, nlink: 2, rdev: (0, 0), tgt: vec![], xa: BTreeMap::new(), ents: BTreeMap::new() });
    hashes.push(m.hash());
    let mut ops = 1usize;
    let mut step = 1u64;
    let mut pending_big = if cfg.scen == 1 { 300 } else { 0 };
    let mut bigdir = 0u64;
    let reg = |m: &mut Model, ino: u64, ft: u8, mode: u16| {
        m.nodes.insert(ino, Node { ft, mode, uid: 0, gid: 0, nlink: if ft == FT_DIR { 2 } else { 1 }, rdev: (0, 0), tgt: vec![], xa: BTreeMap::new(), ents: BTreeMap::new() });
    };
    while ops < cfg.ops {
        step += 1;
        let now = nowk(step);
        let dirs: Vec<u64> = m.nodes.iter().filter(|(i, n)| n.ft == FT_DIR && !m.open.contains(i)).map(|(i, _)| *i).collect();
        let ents: Vec<(u64, Vec<u8>, u64)> = dirs.iter().flat_map(|d| m.nodes[d].ents.iter().map(move |(n, c)| (*d, n.clone(), *c))).collect();
        let files: Vec<&(u64, Vec<u8>, u64)> = ents.iter().filter(|e| m.nodes[&e.2].ft != FT_DIR).collect();
        let mut did = true;
        let mut mid: Vec<u64> = Vec::new();
        let kind = if pending_big > 0 { 0 } else { rng.below(100) };
        ctr += 1;
        let pick_dir = |rng: &mut Rng| dirs[rng.below(dirs.len() as u64) as usize];
        let nname = |ctr: u64| format!("n{:04}{}", ctr, "x".repeat((ctr * 7 % 37) as usize)).into_bytes();
        // writes that need the log writer to say yes
        let res: std::result::Result<(), LogError> = (|| -> Result<()> {
            match kind {
                0..=17 => {
                    let dp = if pending_big > 0 {
                        if bigdir == 0 {
                            bigdir = mkdir(&mut xl, &CFG, w, b"big", 0o755, &CR, None, now)?;
                            reg(&mut m, bigdir, FT_DIR, S_IFDIR | 0o755);
                            m.nodes.get_mut(&w).unwrap().ents.insert(b"big".to_vec(), bigdir);
                        }
                        pending_big -= 1;
                        bigdir
                    } else {
                        pick_dir(&mut rng)
                    };
                    let n = nname(ctr);
                    let i = create_file(&mut xl, &CFG, dp, &n, 0o644, &CR, None, now)?;
                    reg(&mut m, i, FT_REG_FILE, S_IFREG | 0o644);
                    m.nodes.get_mut(&dp).unwrap().ents.insert(n, i);
                }
                18..=25 if dirs.len() < 12 => {
                    let dp = pick_dir(&mut rng);
                    let n = nname(ctr);
                    let i = mkdir(&mut xl, &CFG, dp, &n, 0o755, &CR, None, now)?;
                    reg(&mut m, i, FT_DIR, S_IFDIR | 0o755);
                    m.nodes.get_mut(&dp).unwrap().ents.insert(n, i);
                }
                26..=31 => {
                    let dp = pick_dir(&mut rng);
                    let n = nname(ctr);
                    let t: Vec<u8> = (0..[5usize, 70, 600, 1023][rng.below(4) as usize]).map(|k| b'a' + (k % 20) as u8).collect();
                    let i = symlink(&mut xl, &CFG, dp, &n, &t, &CR, now)?;
                    reg(&mut m, i, FT_SYMLINK, S_IFLNK | 0o777);
                    m.nodes.get_mut(&i).unwrap().tgt = t;
                    m.nodes.get_mut(&dp).unwrap().ents.insert(n, i);
                }
                32..=36 => {
                    let dp = pick_dir(&mut rng);
                    let n = nname(ctr);
                    let (mode, dev, ft) = match rng.below(4) {
                        0 => (S_IFCHR | 0o666, (rng.below(300) as u32, rng.below(70000) as u32), FT_CHRDEV),
                        1 => (S_IFBLK | 0o660, (rng.below(300) as u32, rng.below(300) as u32), FT_BLKDEV),
                        2 => (S_IFIFO | 0o644, (0, 0), FT_FIFO),
                        _ => (S_IFSOCK | 0o644, (0, 0), FT_SOCK),
                    };
                    let i = mknod(&mut xl, &CFG, dp, &n, mode, dev, &CR, now)?;
                    reg(&mut m, i, ft, (mode & S_IFMT) | ((mode & 0o777) & !0o022));
                    if ft == FT_CHRDEV || ft == FT_BLKDEV {
                        m.nodes.get_mut(&i).unwrap().rdev = dev;
                    }
                    m.nodes.get_mut(&dp).unwrap().ents.insert(n, i);
                }
                37..=40 => {
                    let dp = pick_dir(&mut rng);
                    let i = tmpfile(&mut xl, &CFG, dp, 0o600, &CR, now)?;
                    reg(&mut m, i, FT_REG_FILE, S_IFREG | 0o600);
                    m.nodes.get_mut(&i).unwrap().nlink = 0;
                    m.open.insert(i);
                    m.tmp.insert(i);
                    ever.insert(i);
                }
                41..=45 if !m.tmp.is_empty() => {
                    let i = *m.tmp.iter().nth(rng.below(m.tmp.len() as u64) as usize).unwrap();
                    let dp = pick_dir(&mut rng);
                    let n = nname(ctr);
                    link_tmpfile(&mut xl, &CFG, dp, &n, i, now)?;
                    m.tmp.remove(&i);
                    m.open.remove(&i);
                    m.nodes.get_mut(&i).unwrap().nlink = 1;
                    m.nodes.get_mut(&dp).unwrap().ents.insert(n, i);
                }
                46..=50 if !files.is_empty() => {
                    let s = files[rng.below(files.len() as u64) as usize];
                    let dp = pick_dir(&mut rng);
                    let n = nname(ctr);
                    link(&mut xl, &CFG, dp, &n, s.2, now)?;
                    m.nodes.get_mut(&s.2).unwrap().nlink += 1;
                    m.nodes.get_mut(&dp).unwrap().ents.insert(n, s.2);
                }
                51..=58 if !files.is_empty() => {
                    let s = files[rng.below(files.len() as u64) as usize].clone();
                    let (i, last) = unlink(&mut xl, &CFG, s.0, &s.1, now)?;
                    assert_eq!(i, s.2);
                    m.nodes.get_mut(&s.0).unwrap().ents.remove(&s.1);
                    let n = m.nodes.get_mut(&i).unwrap();
                    n.nlink -= 1;
                    assert_eq!(last, n.nlink == 0);
                    if last {
                        m.open.insert(i);
                        ever.insert(i);
                    }
                }
                59..=62 => {
                    let cands: Vec<&(u64, Vec<u8>, u64)> = ents.iter().filter(|e| m.nodes[&e.2].ft == FT_DIR && m.nodes[&e.2].ents.is_empty()).collect();
                    if cands.is_empty() {
                        return Err(LogError::Invalid("SKIP"));
                    }
                    let s = cands[rng.below(cands.len() as u64) as usize].clone();
                    let i = rmdir(&mut xl, &CFG, s.0, &s.1, now)?;
                    m.nodes.get_mut(&s.0).unwrap().ents.remove(&s.1);
                    m.open.insert(i);
                    ever.insert(i);
                }
                63..=76 if !ents.is_empty() => {
                    let s = ents[rng.below(ents.len() as u64) as usize].clone();
                    let ndp = pick_dir(&mut rng);
                    let nn = if rng.below(2) == 0 { nname(ctr) } else {
                        let c: Vec<&(u64, Vec<u8>, u64)> = ents.iter().filter(|e| e.0 == ndp).collect();
                        if c.is_empty() { nname(ctr) } else { c[rng.below(c.len() as u64) as usize].1.clone() }
                    };
                    let nr = rng.below(4) == 0;
                    let want = model_rename(&mut m.clone(), s.0, &s.1, ndp, &nn, nr);
                    let got = rename(&mut xl, &CFG, s.0, &s.1, ndp, &nn, if nr { RENAME_NOREPLACE } else { 0 }, now);
                    match (&want, &got) {
                        (Ok(()), Ok(())) => {
                            let t = m.nodes[&ndp].ents.get(&nn).copied();
                            model_rename(&mut m, s.0, &s.1, ndp, &nn, nr).unwrap();
                            if let Some(t) = t {
                                if m.open.contains(&t) {
                                    ever.insert(t);
                                }
                            }
                        }
                        (Err(a), Err(b)) => {
                            assert_eq!(*a, errname(b), "rename errno");
                            did = false;
                            return Ok(());
                        }
                        _ => panic!("rename: model {:?} real {:?}", want, got),
                    }
                    return got;
                }
                77..=83 if !ents.is_empty() => {
                    let s = &ents[rng.below(ents.len() as u64) as usize];
                    match rng.below(3) {
                        0 => {
                            let md = [0o600u16, 0o640, 0o755, 0o4755, 0o644, 0o1777][rng.below(6) as usize];
                            setattr(&mut xl, &CFG, s.2, &SetAttr { mode: Some(md), ..Default::default() }, now)?;
                            let n = m.nodes.get_mut(&s.2).unwrap();
                            if let Some(v) = n.xa.get("system.posix_acl_access").cloned() {
                                // the access ACL (it has a mask) first, a state of its own, then the mode
                                let mut acl = acl_from_user(&v).unwrap();
                                for e in acl.iter_mut() {
                                    match e.tag {
                                        ACL_USER_OBJ => e.perm = md >> 6 & 7,
                                        ACL_MASK => e.perm = md >> 3 & 7,
                                        ACL_OTHER => e.perm = md & 7,
                                        _ => {}
                                    }
                                }
                                n.xa.insert("system.posix_acl_access".into(), acl_to_user(&acl));
                                n.xa.insert("trusted.SGI_ACL_FILE".into(), acl_to_disk(&acl));
                                mid.push(m.hash());
                            }
                            let n = m.nodes.get_mut(&s.2).unwrap();
                            n.mode = (n.mode & S_IFMT) | md;
                        }
                        1 => {
                            let (u, g) = (rng.below(2000) as u32, rng.below(100) as u32);
                            setattr(&mut xl, &CFG, s.2, &SetAttr { uid: Some(u), gid: Some(g), ..Default::default() }, now)?;
                            let n = m.nodes.get_mut(&s.2).unwrap();
                            n.uid = u;
                            n.gid = g;
                        }
                        _ => {
                            setattr(&mut xl, &CFG, s.2, &SetAttr { atime: Some((T0 + 5, 7)), mtime: Some((T0 + 6, 8)), ..Default::default() }, now)?;
                        }
                    }
                }
                84..=90 if !ents.is_empty() => {
                    let cands: Vec<&(u64, Vec<u8>, u64)> = ents.iter().filter(|e| matches!(m.nodes[&e.2].ft, FT_REG_FILE | FT_DIR)).collect();
                    if cands.is_empty() {
                        return Err(LogError::Invalid("SKIP"));
                    }
                    let s = cands[rng.below(cands.len() as u64) as usize];
                    let nm_ = ["user.a", "user.b", "user.c", "trusted.t", "security.s"][rng.below(5) as usize];
                    if rng.below(3) == 0 && m.nodes[&s.2].xa.contains_key(nm_) {
                        xattr_remove(&mut xl, &CFG, s.2, nm_.as_bytes(), now)?;
                        m.nodes.get_mut(&s.2).unwrap().xa.remove(nm_);
                    } else {
                        let v = val(&mut rng);
                        let b4 = (xl.dev.journal.len(), xl.cil_len());
                        match xattr_set(&mut xl, &CFG, s.2, nm_.as_bytes(), &v, 0, now) {
                            // an attribute fork the writer cannot lay out (design 2.2): refused, nothing dirty
                            Err(LogError::Invalid("ENOSPC")) => {
                                assert_eq!(b4, (xl.dev.journal.len(), xl.cil_len()), "refused xattr_set dirtied the log");
                                return Err(LogError::Invalid("SKIP"));
                            }
                            r => r?,
                        }
                        m.nodes.get_mut(&s.2).unwrap().xa.insert(nm_.to_string(), v);
                    }
                }
                91 if files.iter().any(|e| m.nodes[&e.2].ft == FT_REG_FILE) => {
                    // an access ACL: the attribute first (a state of its own), then the mode
                    let rf: Vec<&&(u64, Vec<u8>, u64)> = files.iter().filter(|e| m.nodes[&e.2].ft == FT_REG_FILE).collect();
                    let s = rf[rng.below(rf.len() as u64) as usize];
                    let acl = parse_acl("u::rw-,u:1000:r--,g::r--,m::r--,o::---");
                    let md = m.nodes[&s.2].mode;
                    let (nmode, _) = ((md & !0o777) | 0o640, true);
                    acl_set(&mut xl, &CFG, s.2, false, Some(&acl), now)?;
                    let nn = m.nodes.get_mut(&s.2).unwrap();
                    nn.xa.insert("system.posix_acl_access".into(), acl_to_user(&acl));
                    nn.xa.insert("trusted.SGI_ACL_FILE".into(), acl_to_disk(&acl));
                    mid.push(m.hash());
                    m.nodes.get_mut(&s.2).unwrap().mode = nmode;
                }
                92..=93 if !m.open.is_empty() => {
                    let c: Vec<u64> = m.open.iter().copied().collect();
                    let i = c[rng.below(c.len() as u64) as usize];
                    release(&mut xl, &CFG, i)?;
                    m.open.remove(&i);
                    m.tmp.remove(&i);
                    m.nodes.remove(&i);
                }
                94..=96 => {
                    xl.log_force()?;
                    did = false;
                }
                97 => {
                    xl.log_force()?;
                    xl.ail_push_all()?;
                    did = false;
                }
                _ => did = false,
            }
            Ok(())
        })();
        match res {
            Ok(()) => {}
            Err(LogError::Invalid("SKIP")) => did = false,
            Err(e) => panic!("seed {} op {} kind {}: {:?}", seed, ops, kind, e),
        }
        if did {
            ops += 1;
            hashes.extend(mid.drain(..));
            hashes.push(m.hash());
            if rng.below(5) == 0 {
                xl.log_force().expect("force");
            }
            if xl.stats.checkpoints != cpseen {
                cpseen = xl.stats.checkpoints;
                acks.push((xl.dev.journal.len(), hashes.len() - 1));
            }
        } else if xl.stats.checkpoints != cpseen {
            cpseen = xl.stats.checkpoints;
            acks.push((xl.dev.journal.len(), hashes.len() - 1));
        }
    }
    if cfg.unmount {
        // everything is released and the filesystem unmounted clean
        let c: Vec<u64> = m.open.iter().copied().collect();
        for i in c {
            release(&mut xl, &CFG, i).expect("release");
            m.open.remove(&i);
            m.nodes.remove(&i);
        }
        hashes.push(m.hash());
        xl.unmount().expect("unmount");
    }
    Run { journal: xl.dev.journal.clone(), hashes, acks, base: base_alloc, ever }
}

/// A crash image of the run: BASE plus the journal events that survive a crash after `k`.
pub fn crash_img(base: &str, r: &Run, out: &str, k: usize, mode: u32, rseed: u64) {
    let o = copy_sparse(base, out);
    let sb = open_sb(&o);
    let l0 = sb.fsb_daddr(sb.logstart);
    let mut rng = Rng(rseed | 1);
    crash_image_unit(&o, &r.journal, k.min(r.journal.len()), mode, &mut rng, (l0, l0 + sb.logblocks as u64 * (sb.blocksize as u64 / 512)), (sb.blocksize / 512) as usize);
    o.sync_all().unwrap();
}

pub fn acked_at(r: &Run, k: usize) -> usize {
    r.acks.iter().filter(|(e, _)| *e <= k).map(|(_, c)| *c).max().unwrap_or(0)
}

/// Is `t` the state after some operation j >= acked, and is nothing leaked? `reclaimed`: the
/// unlinked lists were processed (Linux's mount, or our `reclaim_unlinked`).
pub fn check_state(t: &Tree, r: &Run, acked: usize, reclaimed: bool) -> std::result::Result<usize, String> {
    let h = t.hash();
    let total = r.hashes.len() - 1;
    let j = (acked..=total).find(|&j| r.hashes[j] == h).ok_or_else(|| format!("the tree is no state since op {} (of {})", acked, total))?;
    let reach = t.reach();
    let extra: BTreeSet<u64> = t.alloc.difference(&r.base).copied().collect();
    let leaked: Vec<u64> = extra.iter().filter(|i| !reach.contains(i) && (reclaimed || !r.ever.contains(i))).copied().collect();
    if !leaked.is_empty() {
        return Err(format!("{} allocated inodes are unreachable{}, e.g. {}", leaked.len(), if reclaimed { " after the unlinked lists were processed" } else { "" }, leaked[0]));
    }
    Ok(j)
}
