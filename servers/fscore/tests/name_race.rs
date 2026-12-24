//! A file created while another thread makes and removes the same name: it is there for everyone, whatever step the removal is at.
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::{atomic::{AtomicU64, Ordering::SeqCst}, Arc, Mutex};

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

type Step = Box<dyn FnOnce() + Send>;
/// A RamFs that waits in the middle of three calls: before it makes a name, after it removed one, and before it reads a link. Each once.
struct Late { ram: Arc<RamFs>, making: Mutex<Option<Step>>, removed: Mutex<Option<Step>>, reading: Mutex<Option<Step>>,
    /// The number of a removed link that a regular file has by now.
    reused: Arc<AtomicU64> }
fn step(s: &Mutex<Option<Step>>) { let f = s.lock().unwrap().take(); if let Some(f) = f { f(); } }
impl SuperOps for Late {
    fn info(&self) -> FsInfo { self.ram.info() }
    fn root(&self) -> Ino { self.ram.root() }
    fn statfs(&self) -> R<StatFs> { self.ram.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.ram.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.ram.iget(i, g) }
    fn trait_mutations(&self) -> bool { true }
}
impl InodeOps for Late {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.lookup(d, n, cx) }
    fn getattr(&self, i: Ino) -> R<Attr> {
        if i.0 == self.reused.load(SeqCst) { return Ok(Attr { mode: S_IFREG | 0o644, nlink: 1, ..Attr::default() }); }
        self.ram.getattr(i)
    }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.ram.setattr(i, s, cx) }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.ram.readdir(d, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> {
        step(&self.reading);
        if i.0 == self.reused.load(SeqCst) { return Err(EINVAL); }
        self.ram.readlink(i, o)
    }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { step(&self.making); self.ram.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { step(&self.making); self.ram.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> {
        self.ram.unlink(d, n, r, cx)?;
        step(&self.removed);
        Ok(())
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.ram.rename(od, on, nd, nn, f, cx) }
}
impl FileOps for Late { fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.ram.fsync(i, f, d) } }
impl AddressSpaceOps for Late {}

#[test]
fn a_name_made_again_during_its_removal_is_found() {
    use std::sync::mpsc::channel;
    let (x, y) = (std::ffi::CString::new("/mnt/x").unwrap(), std::ffi::CString::new("/mnt/y").unwrap());
    let (xp, yp) = (x.as_ptr() as u64, y.as_ptr() as u64);
    let make = |sv: &Serve, how: u64, p: u64| match how {
        VFS_OPEN => { let fd = call(sv, VFS_OPEN, &[p, 0o302, 0o644]); if fd < 0 { fd } else { call(sv, VFS_CLOSE, &[fd as u64]) } }
        VFS_LINK => call(sv, VFS_LINK, &[yp, p, 0]),
        _ => call(sv, VFS_MKDIR, &[p, 0o755]),
    };
    for (rmdir, how) in [(false, VFS_OPEN), (false, VFS_LINK), (false, VFS_MKDIR), (true, VFS_MKDIR), (true, VFS_OPEN)] {
        let what = format!("rmdir {rmdir}, made again by {how:#x}");
        let fs = Arc::new(Late { ram: RamFs::new(), making: Mutex::new(None), removed: Mutex::new(None), reading: Mutex::new(None), reused: Default::default() });
        let sv = Serve::new(fs.clone(), "/mnt");
        assert_eq!(make(&sv, VFS_OPEN, yp), 0);
        let ((at_make, wait_make), (at_removal, wait_removal), (made, wait_made)) = (channel(), channel(), channel());
        // The one thread has found no such name and is about to make it. The other makes and removes one meanwhile, and has
        // still to tell the caches when the first is through.
        *fs.making.lock().unwrap() = Some(Box::new(move || { at_make.send(()).unwrap(); wait_removal.recv().unwrap(); }));
        *fs.removed.lock().unwrap() = Some(Box::new(move || { at_removal.send(()).unwrap(); wait_made.recv().unwrap(); }));
        std::thread::scope(|s| {
            s.spawn(|| { let r = make(&sv, how, xp); made.send(()).unwrap(); assert_eq!(r, 0, "{what}"); });
            wait_make.recv().unwrap();
            assert_eq!(make(&sv, if rmdir { VFS_MKDIR } else { VFS_OPEN }, xp), 0, "{what}");
            assert_eq!(call(&sv, if rmdir { VFS_RMDIR } else { VFS_UNLINK }, &[xp]), 0, "{what}");
        });
        let mut st = [0u8; 256];
        assert_eq!(call(&sv, VFS_LSTAT, &[xp, st.as_mut_ptr() as u64]), 0, "{what}");
        // Removed for good, it stays away.
        assert_eq!(call(&sv, if how == VFS_MKDIR { VFS_RMDIR } else { VFS_UNLINK }, &[xp]), 0, "{what}");
        assert_eq!(call(&sv, VFS_LSTAT, &[xp, st.as_mut_ptr() as u64]), -2, "{what}");
    }
}

#[test]
fn a_link_replaced_while_it_is_read_gives_the_new_target() {
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let (x, y, old, new) = (c("/mnt/x"), c("/mnt/y"), c("old"), c("newer"));
    let (xp, yp) = (x.as_ptr() as u64, y.as_ptr() as u64);
    let fs = Arc::new(Late { ram: RamFs::new(), making: Mutex::new(None), removed: Mutex::new(None), reading: Mutex::new(None), reused: Default::default() });
    let sv = Serve::new(fs.clone(), "/mnt");
    assert_eq!(call(&sv, VFS_SYMLINK, &[old.as_ptr() as u64, xp]), 0);
    assert_eq!(call(&sv, VFS_SYMLINK, &[new.as_ptr() as u64, yp]), 0);
    let mut b = [0u8; 16];
    let bp = b.as_mut_ptr() as u64;
    let other = sv.clone();
    *fs.reading.lock().unwrap() = Some(Box::new(move || {
        let (x, y) = (std::ffi::CString::new("/mnt/x").unwrap(), std::ffi::CString::new("/mnt/y").unwrap());
        assert_eq!(call(&other, VFS_RENAME, &[y.as_ptr() as u64, x.as_ptr() as u64]), 0);
    }));
    assert_eq!(call(&sv, VFS_READLINK, &[xp, bp, 16]), 5);
    // Removed meanwhile: there is no such name.
    let other = sv.clone();
    *fs.reading.lock().unwrap() = Some(Box::new(move || {
        let x = std::ffi::CString::new("/mnt/x").unwrap();
        assert_eq!(call(&other, VFS_UNLINK, &[x.as_ptr() as u64]), 0);
    }));
    assert_eq!(call(&sv, VFS_READLINK, &[xp, bp, 16]), -2);
}

#[test]
fn a_link_whose_number_went_to_another_file_is_looked_up_again() {
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let (x, y, old, new) = (c("/mnt/x"), c("/mnt/y"), c("old"), c("newer"));
    let (xp, yp) = (x.as_ptr() as u64, y.as_ptr() as u64);
    let mut b = [0u8; 16];
    let bp = b.as_mut_ptr() as u64;
    // The name is another link by then, or a file, which has no target.
    for (tag, link) in [(VFS_READLINK, true), (VFS_READLINK, false), (VFS_STAT, true)] {
        let fs = Arc::new(Late { ram: RamFs::new(), making: Mutex::new(None), removed: Mutex::new(None), reading: Mutex::new(None), reused: Default::default() });
        let sv = Serve::new(fs.clone(), "/mnt");
        assert_eq!(call(&sv, VFS_SYMLINK, &[old.as_ptr() as u64, xp]), 0);
        if link { assert_eq!(call(&sv, VFS_SYMLINK, &[new.as_ptr() as u64, yp]), 0); }
        else { assert_eq!(call(&sv, VFS_MKDIR, &[yp, 0o755]), 0); }
        let was = fs.ram.lookup(fs.ram.root(), b"x", &Cx::root()).unwrap().ino.0;
        let (other, reused) = (sv.clone(), fs.reused.clone());
        *fs.reading.lock().unwrap() = Some(Box::new(move || {
            let (x, y) = (std::ffi::CString::new("/mnt/x").unwrap(), std::ffi::CString::new("/mnt/y").unwrap());
            assert_eq!(call(&other, VFS_UNLINK, &[x.as_ptr() as u64]), 0);
            assert_eq!(call(&other, VFS_RENAME, &[y.as_ptr() as u64, x.as_ptr() as u64]), 0);
            reused.store(was, SeqCst);
        }));
        // (stat follows the new link, whose target is not there)
        let want = match (tag, link) { (VFS_STAT, _) => -2, (_, true) => 5, _ => -22 };
        assert_eq!(call(&sv, tag, &[xp, bp, 16]), want);
    }
}
