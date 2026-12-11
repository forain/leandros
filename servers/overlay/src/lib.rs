//! overlayfs on the fscore traits (lane ovl1; design-overlay.md, fscommon.md row 20).
//!
//! Read side of a merged tree over stacked [`Layer`]s: lookup with whiteouts (chr 0:0) and opaque directories,
//! merged readdir (dedupe, whiteouts hidden, `d_type` of the top copy, stable cookies), attributes from the top copy,
//! reads delegated to the layer that holds the data, `trusted/user.overlay.*` hidden. Every mutation is EROFS
//! (copy-up and the namespace operations are lane ovl2). Layer operations run with the mounter's credentials.
#![cfg_attr(not(test), no_std)]
extern crate alloc;

pub mod opts;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use fscore::stack::Layer;
use fscore::*;

pub use opts::{parse as parse_opts, OvlOpts};

/// `OVERLAYFS_SUPER_MAGIC`.
pub const OVL_MAGIC: u32 = 0x794c_7630;

struct Node {
    /// Layers the directory/file exists in and is merged over, top first: (layer index, real ino).
    stack: Vec<(u16, Ino)>,
    parent: u64,
}

struct Ent { name: Vec<u8>, ino: u64, kind: DirKind }

struct OFile { li: u16, rino: Ino, fh: Fh }

#[derive(Default)]
struct St {
    nodes: BTreeMap<u64, Arc<Node>>,
    snaps: BTreeMap<u64, Arc<Vec<Ent>>>,
    files: BTreeMap<u64, OFile>,
    next_fh: u64,
}

pub struct OvlFs {
    /// Top first: the upper layer (if any), then the lowers.
    layers: Vec<Layer>,
    has_upper: bool,
    userxattr: bool,
    samefs: bool,
    /// The mounter's credentials: every layer access runs as them.
    cx: Cx,
    st: Mutex<St>,
}

impl OvlFs {
    /// `layers`: top first. `has_upper`: `layers[0]` is the upper layer (writes are EROFS until ovl2).
    pub fn new(layers: Vec<Layer>, has_upper: bool, userxattr: bool, mounter: Cx) -> R<Arc<OvlFs>> {
        if layers.is_empty() { return Err(EINVAL); }
        let samefs = layers.iter().all(|l| Arc::ptr_eq(&l.fs, &layers[0].fs));
        let fs = Arc::new(OvlFs { layers, has_upper, userxattr, samefs, cx: mounter, st: Mutex::new(St::default()) });
        let top = fs.layers[0].root;
        let rino = fs.tag(0, top);
        let stack: Vec<(u16, Ino)> = fs.layers.iter().enumerate().map(|(i, l)| (i as u16, l.root)).collect();
        fs.st.lock().nodes.insert(rino, Arc::new(Node { stack, parent: rino }));
        Ok(fs)
    }

    /// The overlay inode number of real inode `real` of layer `li` (stable, equal in stat and readdir).
    fn tag(&self, li: u16, real: Ino) -> u64 { if self.samefs { real.0 } else { real.0 | ((li as u64 + 1) << 56) } }

    fn node(&self, ino: u64) -> R<Arc<Node>> { self.st.lock().nodes.get(&ino).cloned().ok_or(ESTALE) }

    fn opaque_ns(&self) -> XattrNs { if self.userxattr { XattrNs::User } else { XattrNs::Trusted } }

    fn is_opaque(&self, li: u16, ino: Ino) -> bool {
        let mut v = Vec::new();
        self.layers[li as usize].fs.xattr_get(ino, self.opaque_ns(), b"overlay.opaque", &mut v).is_ok() && v.first() == Some(&b'y')
    }

    fn top(&self, n: &Node) -> (usize, Ino) { (n.stack[0].0 as usize, n.stack[0].1) }

    fn private(ns: XattrNs, name: &[u8]) -> bool { matches!(ns, XattrNs::User | XattrNs::Trusted) && name.starts_with(b"overlay.") }
}

fn is_whiteout(a: &Attr) -> bool { a.kind() == S_IFCHR && a.rdev == 0 }

impl SuperOps for OvlFs {
    fn info(&self) -> FsInfo {
        FsInfo { magic: OVL_MAGIC, name: "overlay", features: FsFeatures(FsFeatures::RDONLY | FsFeatures::XATTR | FsFeatures::PCREAD),
            wpolicy: WritePolicy::Through, blksize: 4096, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: 255 }
    }
    fn root(&self) -> Ino { Ino(self.tag(0, self.layers[0].root)) }
    fn statfs(&self) -> R<StatFs> {
        // The upper layer's numbers; read-only overlays report the lowest layer (Linux).
        let l = if self.has_upper { &self.layers[0] } else { self.layers.last().unwrap() };
        let mut s = l.fs.statfs()?;
        s.magic = OVL_MAGIC;
        Ok(s)
    }
    fn sync_fs(&self, _wait: bool) -> R<()> { Ok(()) }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        let n = self.node(ino.0)?;
        let (li, r) = self.top(&n);
        let a = self.layers[li].fs.getattr(r).map_err(|e| if e == ENOENT { ESTALE } else { e })?;
        if gen.0 != 0 && a.gen != gen.0 { return Err(ESTALE); }
        Ok(a)
    }
    fn trait_mutations(&self) -> bool { true }
}

impl InodeOps for OvlFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        let dn = self.node(dir.0)?;
        let mut hit: Vec<(u16, Ino)> = Vec::new();
        let mut top: Option<(u16, Entry)> = None;
        for &(li, rino) in &dn.stack {
            match self.layers[li as usize].fs.lookup(rino, name, &self.cx) {
                Err(e) if e == ENOENT => continue,
                Err(e) => return Err(e),
                Ok(e) => {
                    let a = e.attr;
                    if is_whiteout(&a) { break; }
                    if top.is_none() {
                        top = Some((li, e));
                        hit.push((li, e.ino));
                        // A non-directory, or an opaque directory, ends the merge.
                        if a.kind() != S_IFDIR || self.is_opaque(li, e.ino) { break; }
                    } else {
                        // Lower copies merge only while they are directories; anything else is hidden.
                        if a.kind() != S_IFDIR { break; }
                        hit.push((li, e.ino));
                        if self.is_opaque(li, e.ino) { break; }
                    }
                }
            }
        }
        let (li, mut e) = top.ok_or(ENOENT)?;
        let ino = self.tag(li, e.ino);
        self.st.lock().nodes.entry(ino).or_insert_with(|| Arc::new(Node { stack: hit, parent: dir.0 }));
        e.ino = Ino(ino);
        e.entry_ttl_ns = TTL_FOREVER;
        e.attr_ttl_ns = TTL_FOREVER;
        Ok(e)
    }
    fn getattr(&self, ino: Ino) -> R<Attr> {
        let n = self.node(ino.0)?;
        let (li, r) = self.top(&n);
        self.layers[li].fs.getattr(r)
    }
    fn setattr(&self, _ino: Ino, _sa: &SetAttr, _cx: &Cx) -> R<Attr> { Err(EROFS) }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        let snap = {
            let cached = if cookie == 0 { None } else { self.st.lock().snaps.get(&dir.0).cloned() };
            match cached { Some(s) => s, None => { let s = Arc::new(self.build_snapshot(dir.0)?); self.st.lock().snaps.insert(dir.0, s.clone()); s } }
        };
        for (i, e) in snap.iter().enumerate().skip(cookie as usize) {
            if !sink.push(&e.name, Ino(e.ino), e.kind, i as u64 + 1, None) { break; }
        }
        Ok(())
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let n = self.node(ino.0)?;
        let (li, r) = self.top(&n);
        self.layers[li].fs.readlink(r, out)
    }
    fn create(&self, _d: Ino, _n: &[u8], _nn: NewNode<'_>, _m: u32, _cx: &Cx) -> R<Entry> { Err(EROFS) }
    fn link(&self, _i: Ino, _d: Ino, _n: &[u8], _cx: &Cx) -> R<Entry> { Err(EROFS) }
    fn unlink(&self, _d: Ino, _n: &[u8], _rmdir: bool, _cx: &Cx) -> R<()> { Err(EROFS) }
    fn rename(&self, _od: Ino, _on: &[u8], _nd: Ino, _nn: &[u8], _f: RenameFlags, _cx: &Cx) -> R<()> { Err(EROFS) }
    fn xattr_get(&self, ino: Ino, ns: XattrNs, name: &[u8], out: &mut Vec<u8>) -> R<usize> {
        if Self::private(ns, name) { return Err(EOPNOTSUPP); }
        let n = self.node(ino.0)?;
        let (li, r) = self.top(&n);
        self.layers[li].fs.xattr_get(r, ns, name, out)
    }
    fn xattr_set(&self, _i: Ino, ns: XattrNs, name: &[u8], _v: &[u8], _f: u32) -> R<()> {
        if Self::private(ns, name) { Err(EOPNOTSUPP) } else { Err(EROFS) }
    }
    fn xattr_list(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        let n = self.node(ino.0)?;
        let (li, r) = self.top(&n);
        let mut raw = Vec::new();
        self.layers[li].fs.xattr_list(r, &mut raw)?;
        for nm in raw.split(|&b| b == 0).filter(|n| !n.is_empty()) {
            if nm.starts_with(b"trusted.overlay.") || nm.starts_with(b"user.overlay.") { continue; }
            out.extend_from_slice(nm);
            out.push(0);
        }
        Ok(())
    }
    fn xattr_remove(&self, _i: Ino, ns: XattrNs, name: &[u8]) -> R<()> {
        if Self::private(ns, name) { Err(EOPNOTSUPP) } else { Err(EROFS) }
    }
}

struct Collect(Vec<(Vec<u8>, Ino, DirKind)>, u64);
impl DirSink for Collect {
    fn push(&mut self, name: &[u8], ino: Ino, kind: DirKind, next: u64, _p: Option<Entry>) -> bool {
        self.0.push((name.to_vec(), ino, kind)); self.1 = next; true
    }
    /// Layers batch a bounded number of entries per call (f2fs 1024): the caller resumes at the last cookie.
    fn room(&self) -> usize { 1024 }
}

impl OvlFs {
    /// The merged listing of directory `dir` (overlay ino): `.` `..`, then each layer's names top to bottom.
    fn build_snapshot(&self, dir: u64) -> R<Vec<Ent>> {
        let n = self.node(dir)?;
        let (tli, _) = self.top(&n);
        let _ = tli;
        let mut out: Vec<Ent> = Vec::new();
        out.push(Ent { name: b".".to_vec(), ino: dir, kind: DirKind::Dir });
        out.push(Ent { name: b"..".to_vec(), ino: n.parent, kind: DirKind::Dir });
        let mut seen: alloc::collections::BTreeSet<Vec<u8>> = alloc::collections::BTreeSet::new();
        for &(li, rino) in &n.stack {
            let l = &self.layers[li as usize];
            let mut c = Collect(Vec::new(), 0);
            let mut cookie = 0u64;
            loop {
                let before = c.0.len();
                l.fs.readdir(rino, cookie, false, &mut c)?;
                if c.0.len() == before || c.1 == cookie { break; }
                cookie = c.1;
            }
            for (name, ino, mut kind) in c.0 {
                if name == b"." || name == b".." { continue; }
                if seen.contains(&name) { continue; }
                // A char device (or an fs that does not know d_type) may be a whiteout: ask the layer.
                if matches!(kind, DirKind::Chr | DirKind::Unknown) {
                    match l.fs.lookup(rino, &name, &self.cx) {
                        Ok(e) => { if is_whiteout(&e.attr) { seen.insert(name); continue; } kind = DirKind::from_mode(e.attr.mode); }
                        Err(e) if e == ENOENT => continue,
                        Err(e) => return Err(e),
                    }
                }
                seen.insert(name.clone());
                out.push(Ent { name, ino: self.tag(li, ino), kind });
                if out.len() > 1_000_000 { return Err(ENOMEM); }
            }
        }
        Ok(out)
    }
}

impl FileOps for OvlFs {
    fn open(&self, ino: Ino, flags: u32, _cx: &Cx) -> R<(Fh, OpenFlags)> {
        let n = self.node(ino.0)?;
        let (li, r) = self.top(&n);
        let l = &self.layers[li];
        let a = l.fs.getattr(r)?;
        if a.is_dir() { return Ok((Fh(0), OpenFlags(0))); }
        let (fh, of) = l.fs.open(r, flags, &self.cx)?;
        let mut st = self.st.lock();
        st.next_fh += 1;
        let id = st.next_fh;
        st.files.insert(id, OFile { li: li as u16, rino: r, fh });
        Ok((Fh(id), of))
    }
    fn release(&self, _ino: Ino, fh: Fh) {
        if let Some(f) = self.st.lock().files.remove(&fh.0) { self.layers[f.li as usize].fs.release(f.rino, f.fh); }
    }
    fn fsync(&self, _ino: Ino, _fh: Fh, _datasync: bool) -> R<()> { Ok(()) }
    fn read_user(&self, ino: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> {
        let n = self.node(ino.0)?;
        let (li, r) = self.top(&n);
        self.layers[li].read_at(r, off, dst, len)
    }
    fn read_file(&self, ino: Ino, fh: Fh, off: u64, dst: *mut u8, len: usize, _cx: &Cx) -> R<usize> {
        let f = self.st.lock().files.get(&fh.0).map(|f| (f.li, f.rino));
        match f {
            Some((li, r)) => self.layers[li as usize].read_at(r, off, dst, len),
            None => self.read_user(ino, off, dst, len),
        }
    }
    fn write_file(&self, _i: Ino, _fh: Fh, _o: u64, _s: *const u8, _l: usize, _cx: &Cx) -> R<usize> { Err(EROFS) }
}

impl AddressSpaceOps for OvlFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> { self.read_user(ino, off, buf.as_mut_ptr(), buf.len()) }
}
