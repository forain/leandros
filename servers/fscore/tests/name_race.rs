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
/// A RamFs that waits in the middle of four calls: before it makes a name, after it removed one, before it reads a link, and after
/// it renamed. Each once.
struct Late { ram: Arc<RamFs>, making: Mutex<Option<Step>>, removed: Mutex<Option<Step>>, reading: Mutex<Option<Step>>, renamed: Mutex<Option<Step>>,
    /// The same for a read of an ACL, before and after which the file may be gone, and for the open of a file that was just made.
    acl: Mutex<Option<Step>>, opening: Mutex<Option<Step>>,
    /// The number of a removed link that a regular file has by now.
    reused: Arc<AtomicU64>,
    /// The number of a removed link, and the link that has it by now.
    other: Arc<(AtomicU64, AtomicU64)> }
impl Late {
    fn new() -> Late {
        let none = || Mutex::new(None);
        Late { ram: RamFs::new(), making: none(), removed: none(), reading: none(), renamed: none(), acl: none(), opening: none(), reused: Default::default(), other: Default::default() }
    }
}
impl Late {
    fn now(&self, i: Ino) -> Ino { if i.0 == self.other.0.load(SeqCst) { Ino(self.other.1.load(SeqCst)) } else { i } }
}
fn step(s: &Mutex<Option<Step>>) { let f = s.lock().unwrap().take(); if let Some(f) = f { f(); } }
impl SuperOps for Late {
    fn info(&self) -> FsInfo { let mut i = self.ram.info(); i.features = FsFeatures(i.features.0 | FsFeatures::ACL); i }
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
        self.ram.readlink(self.now(i), o)
    }
    fn readlink_gen(&self, i: Ino, gen: u32, o: &mut Vec<u8>) -> R<()> {
        step(&self.reading);
        if i.0 == self.reused.load(SeqCst) { return Err(EINVAL); }
        self.ram.readlink_gen(self.now(i), gen, o)
    }
    fn xattr_get(&self, i: Ino, _: XattrNs, _: &[u8], _: &mut Vec<u8>) -> R<usize> {
        step(&self.acl);
        self.ram.getattr(i).and(Err(ENODATA))
    }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { step(&self.making); self.ram.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { step(&self.making); self.ram.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> {
        self.ram.unlink(d, n, r, cx)?;
        step(&self.removed);
        Ok(())
    }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> {
        self.ram.rename(od, on, nd, nn, f, cx)?;
        step(&self.renamed);
        Ok(())
    }
}
impl FileOps for Late {
    fn open_gen(&self, i: Ino, _: u32, _: Option<u32>, _: &Cx) -> R<(Fh, OpenFlags)> {
        step(&self.opening);
        self.ram.getattr(i).map(|_| Default::default())
    }
    fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.ram.fsync(i, f, d) }
}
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
        let fs = Arc::new(Late::new());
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
    let fs = Arc::new(Late::new());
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
        let fs = Arc::new(Late::new());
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

#[test]
fn a_link_whose_number_went_to_another_link_is_looked_up_again() {
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let (x, y, z, old, new, wrong, dir) = (c("/mnt/x"), c("/mnt/y"), c("/mnt/z"), c("old"), c("newer"), c("wrong-one"), c("/mnt/newer"));
    let [xp, yp, zp] = [&x, &y, &z].map(|s| s.as_ptr() as u64);
    let mut b = [0u8; 256];
    let bp = b.as_mut_ptr() as u64;
    for (tag, want) in [(VFS_READLINK, 5), (VFS_STAT, 0)] {
        let fs = Arc::new(Late::new());
        let sv = Serve::new(fs.clone(), "/mnt");
        for (t, p) in [(&old, xp), (&new, yp), (&wrong, zp)] { assert_eq!(call(&sv, VFS_SYMLINK, &[t.as_ptr() as u64, p]), 0); }
        assert_eq!(call(&sv, VFS_MKDIR, &[dir.as_ptr() as u64, 0o755]), 0);
        let ino = |n: &[u8]| fs.ram.lookup(fs.ram.root(), n, &Cx::root()).unwrap().ino.0;
        let (was, is) = (ino(b"x"), ino(b"z"));
        let (sv2, other) = (sv.clone(), fs.other.clone());
        *fs.reading.lock().unwrap() = Some(Box::new(move || {
            let (x, y) = (std::ffi::CString::new("/mnt/x").unwrap(), std::ffi::CString::new("/mnt/y").unwrap());
            assert_eq!(call(&sv2, VFS_RENAME, &[y.as_ptr() as u64, x.as_ptr() as u64]), 0);
            other.1.store(is, SeqCst);
            other.0.store(was, SeqCst);
        }));
        assert_eq!(call(&sv, tag, &[xp, bp, 16]), want);
    }
}

#[test]
fn a_file_replaced_before_its_acl_is_read_is_looked_up_again() {
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let (x, y) = (c("/mnt/x"), c("/mnt/y"));
    let mut st = [0u8; 256];
    for (left, want) in [(true, 0), (false, -2)] {
        let fs = Arc::new(Late::new());
        for n in [b"x", b"y"] { fs.ram.create(fs.ram.root(), n, NewNode::Reg, 0o644, &Cx::root()).unwrap(); }
        let sv = Serve::new(fs.clone(), "/mnt");
        // (the ACL of the root is not the one that waits)
        assert_eq!(call(&sv, VFS_STAT, &[y.as_ptr() as u64, st.as_mut_ptr() as u64]), 0);
        let ram = fs.ram.clone();
        *fs.acl.lock().unwrap() = Some(Box::new(move || {
            let (r, cx) = (ram.root(), Cx::root());
            if left { ram.rename(r, b"y", r, b"x", RenameFlags(0), &cx).unwrap(); } else { ram.unlink(r, b"x", false, &cx).unwrap(); }
        }));
        assert_eq!(call(&sv, VFS_STAT, &[x.as_ptr() as u64, st.as_mut_ptr() as u64]), want);
    }
}

/// open(O_CREAT|O_EXCL) of a name that is removed between the two steps of the call: the caller has a new file, not ESTALE.
#[test]
fn a_new_file_removed_before_it_is_opened_is_made_again() {
    let x = std::ffi::CString::new("/mnt/x").unwrap();
    for flags in [0o302u64, 0o102] {
        let fs = Arc::new(Late::new());
        let sv = Serve::new(fs.clone(), "/mnt");
        let sv2 = sv.clone();
        *fs.opening.lock().unwrap() = Some(Box::new(move || {
            let x = std::ffi::CString::new("/mnt/x").unwrap();
            assert_eq!(call(&sv2, VFS_UNLINK, &[x.as_ptr() as u64]), 0);
        }));
        assert!(call(&sv, VFS_OPEN, &[x.as_ptr() as u64, flags, 0o644]) >= 0, "{flags:#o}");
        let mut st = [0u8; 256];
        assert_eq!(call(&sv, VFS_LSTAT, &[x.as_ptr() as u64, st.as_mut_ptr() as u64]), 0);
        assert_eq!(call(&sv, VFS_OPEN, &[x.as_ptr() as u64, 0o302, 0o644]), -17);
    }
}

/// A rename that has changed the file system and is held up before it tells the caches: every call by a path through the replaced
/// name works on what the name is now, and none gives ESTALE.
#[test]
fn a_name_replaced_by_a_rename_still_under_way_is_found() {
    const O_TMPFILE: u64 = 0o20200000;
    type Try = fn(&Serve, &dyn Fn(&str) -> u64) -> i64;
    let opened = |sv: &Serve, fd: i64| if fd < 0 { fd } else { call(sv, VFS_CLOSE, &[fd as u64]) };
    // `link` leads to `file`, `dlink` to `sub`, `gone` to a missing name; `dir` is a directory with `in`.
    let tries: &[(&str, &str, Try)] = &[
        ("open", "link", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/link"), 0, 0])),
        ("open to create", "link", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/link"), 0o102, 0o644])),
        ("open_direct", "link", |sv, _| sv.open_direct(&H, b"/mnt/link", 0, 1).unwrap_or(-4096)),
        ("stat_direct", "link", |sv, _| sv.stat_direct(&H, b"/mnt/link", true, 1, 0).unwrap_or(-4096)),
        ("stat", "link", |sv, p| { let mut st = [0u8; 256]; call(sv, VFS_STAT, &[p("/mnt/link"), st.as_mut_ptr() as u64]) }),
        ("chmod", "link", |sv, p| call(sv, VFS_CHMOD, &[p("/mnt/link"), 0o600])),
        ("truncate", "link", |sv, p| call(sv, VFS_TRUNCATE, &[p("/mnt/link"), 0])),
        ("getxattr", "link", |sv, p| { let r = call(sv, VFS_GETXATTR, &[p("/mnt/link"), p("user.none"), 0, 0]); if r == -116 { r } else { 0 } }),
        ("open below a link", "dlink", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/dlink/in"), 0, 0])),
        ("O_TMPFILE below a link", "dlink", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/dlink"), O_TMPFILE | 2, 0o600])),
        ("resolve_dir", "dlink", |sv, _| match sv.resolve_dir(&H, b"/mnt/dlink", 1) { Ok(_) => 0, Err(e) => e.map_or(-4096, |e| -(e.0 as i64)) }),
        ("create through a link", "gone", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/gone"), 0o102, 0o644])),
        ("open in a directory", "dir", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/dir/in"), 0, 0])),
        ("create in a directory", "dir", |sv, p| call(sv, VFS_OPEN, &[p("/mnt/dir/new"), 0o302, 0o644])),
        ("mkdir in a directory", "dir", |sv, p| call(sv, VFS_MKDIR, &[p("/mnt/dir/new"), 0o755])),
        ("open_direct in a directory", "dir", |sv, _| sv.open_direct(&H, b"/mnt/dir/in", 0, 1).unwrap_or(-4096)),
    ];
    let mut bad = Vec::new();
    for &(what, name, f) in tries {
        let keep = std::cell::RefCell::new(Vec::new());
        let p = |s: &str| { let c = std::ffi::CString::new(s).unwrap(); let a = c.as_ptr() as u64; keep.borrow_mut().push(c); a };
        let fs = Arc::new(Late::new());
        let sv = Serve::new(fs.clone(), "/mnt");
        let file = |n: &str| assert_eq!(opened(&sv, call(&sv, VFS_OPEN, &[p(n), 0o302, 0o644])), 0);
        file("/mnt/file");
        for d in ["/mnt/sub", "/mnt/dir", "/mnt/dir2"] { assert_eq!(call(&sv, VFS_MKDIR, &[p(d), 0o755]), 0); }
        file("/mnt/sub/in");
        file("/mnt/dir2/in");
        for (l, t) in [("link", "file"), ("dlink", "sub"), ("gone", "missing")] {
            for l in [format!("/mnt/{l}"), format!("/mnt/{l}2")] { assert_eq!(call(&sv, VFS_SYMLINK, &[p(t), p(&l)]), 0); }
        }
        // In the caches before the rename.
        let mut st = [0u8; 256];
        let full = format!("/mnt/{name}");
        for _ in 0..3 { for tag in [VFS_LSTAT, VFS_STAT] { call(&sv, tag, &[p(&full), st.as_mut_ptr() as u64]); } }
        let got = Arc::new(Mutex::new(None));
        let (other, g) = (sv.clone(), got.clone());
        *fs.renamed.lock().unwrap() = Some(Box::new(move || {
            let keep = std::cell::RefCell::new(Vec::new());
            let r = f(&other, &|s| { let c = std::ffi::CString::new(s).unwrap(); let a = c.as_ptr() as u64; keep.borrow_mut().push(c); a });
            *g.lock().unwrap() = Some(r);
        }));
        assert_eq!(call(&sv, VFS_RENAME, &[p(&format!("{full}2")), p(&full)]), 0, "{what}");
        let r = got.lock().unwrap().take().unwrap();
        // (-4096: a direct call leaves it to the message)
        if r < 0 && r != -4096 { bad.push((what, r)); }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
