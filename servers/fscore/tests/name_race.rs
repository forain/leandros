//! A file created right after another thread removed the name: it is there for everyone, whatever step the removal is at.
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::{Arc, Mutex};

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

type Then = Box<dyn FnOnce() + Send>;
/// A RamFs that does something else between its own removal of a name and the answer to who asked for it.
struct Late { ram: Arc<RamFs>, then: Mutex<Option<Then>> }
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
    fn getattr(&self, i: Ino) -> R<Attr> { self.ram.getattr(i) }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.ram.setattr(i, s, cx) }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.ram.readdir(d, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.ram.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.ram.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> {
        self.ram.unlink(d, n, r, cx)?;
        let then = self.then.lock().unwrap().take();
        if let Some(f) = then { f(); }
        Ok(())
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.ram.rename(od, on, nd, nn, f, cx) }
}
impl FileOps for Late { fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.ram.fsync(i, f, d) } }
impl AddressSpaceOps for Late {}

#[test]
fn a_name_made_again_during_its_removal_is_found() {
    let (x, y) = (std::ffi::CString::new("/mnt/x").unwrap(), std::ffi::CString::new("/mnt/y").unwrap());
    let (xp, yp) = (x.as_ptr() as u64, y.as_ptr() as u64);
    for (rmdir, how) in [(false, VFS_OPEN), (false, VFS_LINK), (false, VFS_MKDIR), (true, VFS_MKDIR), (true, VFS_OPEN)] {
        let fs = Arc::new(Late { ram: RamFs::new(), then: Mutex::new(None) });
        let sv = Serve::new(fs.clone(), "/mnt");
        let make = move |sv: &Serve, how: u64| match how {
            VFS_OPEN => { let fd = call(sv, VFS_OPEN, &[xp, 0o302, 0o644]); assert!(fd >= 0); call(sv, VFS_CLOSE, &[fd as u64]) }
            VFS_LINK => call(sv, VFS_LINK, &[yp, xp, 0]),
            _ => call(sv, VFS_MKDIR, &[xp, 0o755]),
        };
        let fd = call(&sv, VFS_OPEN, &[yp, 0o302, 0o644]);
        assert!(fd >= 0, "{fd}");
        assert_eq!(call(&sv, VFS_CLOSE, &[fd as u64]), 0);
        assert_eq!(make(&sv, if rmdir { VFS_MKDIR } else { VFS_OPEN }), 0);
        let other = sv.clone();
        *fs.then.lock().unwrap() = Some(Box::new(move || assert_eq!(make(&other, how), 0)));
        let gone = if rmdir { VFS_RMDIR } else { VFS_UNLINK };
        assert_eq!(call(&sv, gone, &[xp]), 0);
        assert!(fs.then.lock().unwrap().is_none(), "the name was not made again");
        let mut st = [0u8; 256];
        assert_eq!(call(&sv, VFS_LSTAT, &[xp, st.as_mut_ptr() as u64]), 0, "rmdir {rmdir}, then {how:#x}");
        // Removed for good, it stays away.
        assert_eq!(call(&sv, if how == VFS_MKDIR { VFS_RMDIR } else { VFS_UNLINK }, &[xp]), 0);
        assert_eq!(call(&sv, VFS_LSTAT, &[xp, st.as_mut_ptr() as u64]), -2);
    }
}
