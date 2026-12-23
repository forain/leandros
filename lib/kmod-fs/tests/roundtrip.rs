//! Host round trip: a RamFs exported through the module shim's C tables and rebuilt by the kernel
//! adapter. Both halves are plain Rust, so the adapter calls the shim's `extern "C"` thunks directly.
use fscore::testfs::RamFs;
use fscore::*;
use kmod_fs::shim::{ctx_from, export_type, OPS};
use kmod_fs::*;
use std::sync::{Arc, Mutex};

struct RamType(Mutex<Option<Arc<RamFs>>>);
impl FsType for RamType {
    fn name(&self) -> &'static str { "ramtest" }
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(FsTypeFlags::USERNS_MOUNT) }
    fn params(&self) -> &'static [FsParam] { &[FsParam { name: "size", kind: FsParamKind::Size }, FsParam { name: "mode", kind: FsParamKind::Enum(&["a"]) }] }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        if ctx.param("fail").is_some() { return Err(EINVAL); }
        assert_eq!(ctx.source.as_deref(), Some("src0"));
        assert_eq!(ctx.dev, Some(7));
        let f = self.0.lock().unwrap().take().unwrap();
        Ok(f)
    }
}

fn kctx(kv: &[KFsKv], src: &'static str) -> KFsCtx {
    KFsCtx { size: core::mem::size_of::<KFsCtx>() as u32, rdonly: 1, ro_req: 1, _pad: 0, dev: 7, source: src.as_ptr(), source_len: src.len(),
             params: kv.as_ptr(), nparams: kv.len(), log_ctx: 0, log: None }
}

struct Collect(Vec<(Vec<u8>, u64, u64)>, usize);
impl DirSink for Collect {
    fn push(&mut self, name: &[u8], ino: Ino, _k: DirKind, next: u64, _e: Option<Entry>) -> bool {
        if self.0.len() >= self.1 { return false; }
        self.0.push((name.to_vec(), ino.0, next));
        true
    }
}

#[test]
fn slots_cover_the_shim_table() {
    // every name in the macro list is filled by the shim's table (reconfigure included)
    // every slot of the macro list is a non-null function pointer in the shim's table
    let base = &OPS as *const KFsOps as *const usize;
    let words = (core::mem::size_of::<KFsOps>() - 8) / 8;
    assert_eq!(words, KFsOps::SLOT_NAMES.len());
    for (i, n) in KFsOps::SLOT_NAMES.iter().enumerate() {
        assert_ne!(unsafe { *base.add(1 + i) }, 0, "slot {n} not wired in the shim");
    }
    assert_eq!(OPS.size as usize, core::mem::size_of::<KFsOps>());
}

#[test]
fn ramfs_roundtrip() {
    let ram = RamFs::new();
    let cx = Cx::root();
    let root = Ino(1);
    let mut names = vec![];
    for i in 0..5 {
        let n = format!("file{}", i);
        let e = ram.create(root, n.as_bytes(), NewNode::Reg, 0o644, &cx).unwrap();
        names.push((n, e.ino));
    }
    ram.create(root, b"lnk", NewNode::Symlink(b"target/path"), 0o777, &cx).unwrap();
    ram.xattr_set(names[0].1, XattrNs::User, b"k", b"value", 0).unwrap();
    let ty: &'static RamType = Box::leak(Box::new(RamType(Mutex::new(Some(ram.clone())))));
    let ty_dyn: &'static dyn FsType = ty;

    let mut params = vec![];
    let tops = export_type(ty_dyn, &mut params);
    assert_eq!(&tops.name[..7], b"ramtest");
    assert_eq!(tops.nparams, 2);
    assert_eq!(params[1].kind, KFSP_STR);
    assert_eq!(tops.flags, FsTypeFlags::USERNS_MOUNT);

    // get_tree through the table; tctx is what register() would store
    let tctx = Box::into_raw(Box::new(ty_dyn)) as usize;
    let kv = [KFsKv { key: b"fail".as_ptr(), klen: 4, val: core::ptr::null(), vlen: 0, has_val: 0, _pad: 0 }];
    let c = kctx(&kv, "src0");
    let mut out = KSb { ops: core::ptr::null(), sb: 0 };
    assert_eq!((tops.get_tree)(tctx, &c, &mut out), -22);
    let c = kctx(&[], "src0");
    assert_eq!((tops.get_tree)(tctx, &c, &mut out), 0);
    let fs = ModFs::new("ramtest", out, None).unwrap();

    assert_eq!(fs.root(), Ino(1));
    assert_eq!(fs.info().name, "ramtest");
    assert_eq!(fs.info().features, ram.info().features);
    assert_eq!(fs.statfs().unwrap(), ram.statfs().unwrap());
    // lookup + Entry/Attr mirror equality, ENOENT
    let e = fs.lookup(root, b"file3", &cx).unwrap();
    assert_eq!(e, ram.lookup(root, b"file3", &cx).unwrap());
    assert_eq!(fs.getattr(e.ino).unwrap(), ram.getattr(e.ino).unwrap());
    assert_eq!(fs.iget(e.ino, Gen(e.gen.0)).unwrap(), e.attr);
    assert_eq!(fs.lookup(root, b"nope", &cx), Err(ENOENT));
    // readdir resumes by cookie, 2 entries per call
    let mut all = vec![];
    let mut cookie = 0;
    loop {
        let mut s = Collect(vec![], 2);
        fs.readdir(root, cookie, false, &mut s).unwrap();
        if s.0.is_empty() { break; }
        cookie = s.0.last().unwrap().2;
        all.extend(s.0.into_iter().map(|x| x.0));
    }
    let mut want = vec![];
    cookie = 0;
    loop {
        let mut s = Collect(vec![], 1000);
        ram.readdir(root, cookie, false, &mut s).unwrap();
        if s.0.is_empty() { break; }
        cookie = s.0.last().unwrap().2;
        want.extend(s.0.into_iter().map(|x| x.0));
    }
    assert_eq!(all, want);
    assert!(all.iter().any(|n| n == b"lnk"));
    // readlink, xattr get/list
    let l = fs.lookup(root, b"lnk", &cx).unwrap();
    let mut v = vec![];
    fs.readlink(l.ino, &mut v).unwrap();
    assert_eq!(v, b"target/path");
    let mut xv = vec![];
    assert_eq!(fs.xattr_get(names[0].1, XattrNs::User, b"k", &mut xv), Ok(5));
    assert_eq!(xv, b"value");
    assert_eq!(fs.xattr_get(names[0].1, XattrNs::User, b"zz", &mut xv), Err(ENODATA));
    let mut xl = vec![];
    fs.xattr_list(names[0].1, &mut xl).unwrap();
    assert_eq!(xl, b"user.k\0");
    // open default, release, fsync, mutations refused, read_run unsupported on RamFs
    let (fh, _) = fs.open(e.ino, 0, &cx).unwrap();
    fs.release(e.ino, fh);
    fs.fsync(e.ino, fh, false).unwrap();
    // ABI v2: mutations go through the table (the adapter and shim thunks both carry them)
    let x = fs.create(root, b"x", NewNode::Reg, 0o644, &cx).unwrap();
    assert_eq!(fs.lookup(root, b"x", &cx).unwrap().ino, x.ino);
    let d = fs.create(root, b"d", NewNode::Dir, 0o755, &cx).unwrap();
    let s2 = fs.create(d.ino, b"sl", NewNode::Symlink(b"to/x"), 0o777, &cx).unwrap();
    let mut v = vec![];
    fs.readlink(s2.ino, &mut v).unwrap();
    assert_eq!(v, b"to/x");
    fs.link(x.ino, d.ino, b"x2", &cx).unwrap();
    fs.rename(root, b"x", d.ino, b"x3", RenameFlags(0), &cx).unwrap();
    assert_eq!(fs.lookup(root, b"x", &cx), Err(ENOENT));
    fs.xattr_set(x.ino, XattrNs::User, b"a", b"bb", 0).unwrap();
    let mut xv = vec![];
    assert_eq!(fs.xattr_get(x.ino, XattrNs::User, b"a", &mut xv), Ok(2));
    let seen = SetAttr::default().if_same(&fs.getattr(x.ino).unwrap());
    let other = SetAttr { ctime_ns: seen.ctime_ns ^ 1, ..seen };
    assert_eq!(fs.xattr_change(x.ino, XattrNs::User, b"a", Some(b"c"), 0, &other), Err(EAGAIN));
    assert_eq!(fs.xattr_change(x.ino, XattrNs::User, b"a", None, 0, &other), Err(EAGAIN));
    fs.xattr_change(x.ino, XattrNs::User, b"a", Some(b"ccc"), 0, &seen).unwrap();
    assert_eq!(fs.xattr_get(x.ino, XattrNs::User, b"a", &mut xv), Ok(3));
    fs.xattr_change(x.ino, XattrNs::User, b"a", Some(b"bb"), 0, &SetAttr::default()).unwrap();
    fs.xattr_change(x.ino, XattrNs::User, b"a", None, 0, &seen).unwrap();
    assert_eq!(fs.xattr_get(x.ino, XattrNs::User, b"a", &mut xv), Err(ENODATA));
    let sa = SetAttr { mask: sa::MODE, mode: 0o600, ..Default::default() };
    assert_eq!(fs.setattr(x.ino, &sa, &cx).unwrap().mode & 0o7777, 0o600);
    assert_eq!(fs.unlink(d.ino, b"x2", false, &cx), Ok(()));
    assert_eq!(fs.unlink(root, b"d", true, &cx), Err(ENOTEMPTY));
    // a v1 table (size ends before the first v2 slot) keeps mutations at EROFS
    let mut v1 = OPS;
    v1.size = core::mem::offset_of!(KFsOps, shutdown) as u32;
    let cp1 = kmod_fs::adapter::copy_ops(&v1);
    assert!(cp1.create.is_none() && cp1.write_file.is_none() && cp1.read_run.is_some());
    let mut buf = [0u8; 4096];
    assert_eq!(fs.read_run(e.ino, 0, &mut buf), Err(EOPNOTSUPP));
    assert!(fs.trait_mutations()); // RamFs reports trait mutations since fscore.pattr
    // a shorter (older) table leaves the later slots empty
    let mut small = OPS;
    small.size = core::mem::offset_of!(KFsOps, read_run) as u32;
    let cp = kmod_fs::adapter::copy_ops(&small);
    assert!(cp.read_run.is_none() && cp.fsync.is_some());
    // ctx_from round trip
    let kv = [KFsKv { key: b"a".as_ptr(), klen: 1, val: b"b".as_ptr(), vlen: 1, has_val: 1, _pad: 0 }];
    let x = ctx_from(&kctx(&kv, "src0"), "t");
    assert_eq!((x.fstype.as_str(), x.params.len(), x.rdonly, x.ro_req, x.dev), ("t", 1, true, Some(true), Some(7)));
    drop(fs); // kill_sb frees the superblock handle
}
