//! A remote file system that forgets its inodes (drop_caches, too many of them) between two steps of one call by path: the call
//! looks the name up again and does not give ESTALE. When the server itself says that a file is gone, it does.
use fscore::fast::FastFs;
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::collections::BTreeSet;
use std::sync::{atomic::{AtomicU32, Ordering::SeqCst}, Arc, Mutex, OnceLock, Weak};

struct H;
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { unsafe { core::ffi::CStr::from_ptr(p as *const _).to_bytes() } }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}
fn call(sv: &Serve, tag: u64, args: &[u64]) -> i64 {
    let mut m = Message::empty();
    m.tag = tag;
    for (i, a) in args.iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&a.to_le_bytes()); }
    i64::from_le_bytes(sv.handle(&H, &m, 1).data[..8].try_into().unwrap())
}

struct Direct;
impl FastFs for Direct {
    fn pread(&self, _: u32, _: u64, _: *mut u8, _: usize, _: u64, _: u32) -> Option<isize> { None }
    fn remote(&self) -> bool { true }
}
static DIRECT: Direct = Direct;

/// It knows the inodes that a lookup gave out, and forgets all of them before each of the next `drops` requests that name one.
/// `silent`: without a word to the caches, as when the server lost them.
struct Far { ram: Arc<RamFs>, known: Mutex<BTreeSet<u64>>, drops: AtomicU32, asked: AtomicU32, silent: bool, sv: OnceLock<Weak<Serve>> }
impl Far {
    fn at(&self, i: Ino) -> R<()> {
        if i == self.ram.root() { return Ok(()); }
        self.asked.fetch_add(1, SeqCst);
        let mut k = self.known.lock().unwrap();
        if self.drops.fetch_update(SeqCst, SeqCst, |d| d.checked_sub(1)).is_ok() {
            k.clear();
            if !self.silent { self.sv.get().unwrap().upgrade().unwrap().bump_ns_gen(); }
        }
        if k.contains(&i.0) { Ok(()) } else { Err(ESTALE) }
    }
    fn learn(&self, e: R<Entry>) -> R<Entry> { if let Ok(e) = &e { self.known.lock().unwrap().insert(e.ino.0); } e }
}
impl SuperOps for Far {
    fn info(&self) -> FsInfo { let mut i = self.ram.info(); i.features = FsFeatures(i.features.0 | FsFeatures::REMOTE); i }
    fn root(&self) -> Ino { self.ram.root() }
    fn statfs(&self) -> R<StatFs> { self.ram.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.ram.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.at(i)?; self.ram.iget(i, g) }
    fn trait_mutations(&self) -> bool { true }
}
impl InodeOps for Far {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.at(d)?; self.learn(self.ram.lookup(d, n, cx)) }
    fn getattr(&self, i: Ino) -> R<Attr> { self.at(i)?; self.ram.getattr(i) }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.at(i)?; self.ram.setattr(i, s, cx) }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.at(d)?; self.ram.readdir(d, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.at(i)?; self.ram.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.at(d)?; self.learn(self.ram.create(d, n, k, m, cx)) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.at(i)?; self.at(d)?; self.learn(self.ram.link(i, d, n, cx)) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> { self.at(d)?; self.ram.unlink(d, n, r, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.at(od)?; self.at(nd)?; self.ram.rename(od, on, nd, nn, f, cx) }
    fn remote_access(&self, i: Ino, _: u32, _: &Cx) -> R<()> { self.at(i) }
}
impl FileOps for Far {
    fn open(&self, i: Ino, _: u32, _: &Cx) -> R<(Fh, OpenFlags)> { self.at(i)?; Ok(Default::default()) }
    fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.ram.fsync(i, f, d) }
}
impl AddressSpaceOps for Far {}

/// A mount with `d/f` and the link `d/l` to `f`.
fn mount(silent: bool) -> (Arc<Far>, Arc<Serve>) {
    static PORT: AtomicU32 = AtomicU32::new(900);
    let port = PORT.fetch_add(1, SeqCst);
    let fs = Arc::new(Far { ram: RamFs::new(), known: Mutex::default(), drops: AtomicU32::new(0), asked: AtomicU32::new(0), silent, sv: OnceLock::new() });
    let (r, cx) = (&fs.ram, Cx::root());
    let d = r.create(r.root(), b"d", NewNode::Dir, 0o755, &cx).unwrap().ino;
    r.create(d, b"f", NewNode::Reg, 0o644, &cx).unwrap();
    r.create(d, b"l", NewNode::Symlink(b"f"), 0o777, &cx).unwrap();
    let sv = Serve::new(fs.clone(), "/mnt");
    fs.sv.set(Arc::downgrade(&sv)).ok().unwrap();
    assert!(fscore::fast::reserve());
    fscore::fast::attach(port, SbId(port), &DIRECT);
    fscore::serve::register(port, sv.clone());
    (fs, sv)
}

type Try = fn(&Serve, &dyn Fn(&str) -> u64) -> i64;
const TRIES: &[(&str, Try)] = &[
    ("stat", |sv, p| { let mut st = [0u8; 256]; call(sv, VFS_STAT, &[p("/mnt/d/f"), st.as_mut_ptr() as u64]) }),
    ("stat through a link", |sv, p| { let mut st = [0u8; 256]; call(sv, VFS_STAT, &[p("/mnt/d/l"), st.as_mut_ptr() as u64]) }),
    ("open", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/d/f"), 0, 0]).min(0)),
    ("open through a link", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/d/l"), 2, 0]).min(0)),
    ("open to create, there", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/d/f"), 0o102, 0o644]).min(0)),
    ("open to create, new", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/d/n"), 0o302, 0o644]).min(0)),
    ("access", |sv, p| call(sv, VFS_ACCESS, &[p("/mnt/d/f"), 4, 0])),
    ("readlink", |sv, p| { let mut b = [0u8; 8]; call(sv, VFS_READLINK, &[p("/mnt/d/l"), b.as_mut_ptr() as u64, 8]).min(0) }),
    ("chmod", |sv, p| call(sv, VFS_CHMOD, &[p("/mnt/d/f"), 0o600])),
    ("mkdir", |sv, p| call(sv, VFS_MKDIR, &[p("/mnt/d/n"), 0o755])),
    ("unlink", |sv, p| call(sv, VFS_UNLINK, &[p("/mnt/d/f")])),
    ("rename", |sv, p| call(sv, VFS_RENAME, &[p("/mnt/d/f"), p("/mnt/d/n")])),
];
fn run(sv: &Serve, f: Try) -> i64 {
    let keep = std::cell::RefCell::new(Vec::new());
    f(sv, &|s| { let c = std::ffi::CString::new(s).unwrap(); let p = c.as_ptr() as u64; keep.borrow_mut().push(c); p })
}

#[test]
fn inodes_forgotten_in_the_middle_of_a_call_are_looked_up_again() {
    let mut bad = Vec::new();
    for (what, f) in TRIES {
        for drops in 0..12 {
            let (fs, sv) = mount(false);
            fs.drops.store(drops, SeqCst);
            let r = run(&sv, *f);
            if r != 0 { bad.push(format!("{what}, forgotten {drops} times: {r}")); }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The same without a word to the caches is a server that no longer has the file: ESTALE after few requests, not a hundred tries.
#[test]
fn a_file_the_server_lost_is_stale() {
    for (what, f) in TRIES {
        let (fs, sv) = mount(true);
        fs.drops.store(u32::MAX, SeqCst);
        assert_eq!(run(&sv, *f), ESTALE.neg(), "{what}");
        assert!(fs.asked.load(SeqCst) < 20, "{what}: {} requests", fs.asked.load(SeqCst));
    }
}
