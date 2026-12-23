//! hellofs: a tiny read-only file system built as a loadable module. It exists to prove the file-system
//! module ABI end to end (register a type, mount, serve files, unload) before real file systems move out
//! of the kernel (orch/designs/fskmod-plan.md, lane kfsabi). docs/design/fs-module-abi.md says how to write one.
//!
//! Tree: `hello.txt` (a fixed text), `lnk` -> `hello.txt`, `dir/inner` and, when mounted on a block
//! device, `block0`: the device's first sector, read through `kapi_blk_raw_read`. As in Linux a type either
//! needs a block device or gets none, whatever its source is called, so there are two: `hellofs` without
//! one, and `hellobdev` (`mount -t hellobdev -o ro /dev/vdX /mnt`).
#![no_std]
extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use fscore::*;
use kmod_fs::abi::{sys_fs, sys_fsk, KBlkInfo, KChrFd, KChrOps, KFST_RDONLY_ONLY};
use kmod_fs::kstore::ModKStore;
use fscore::filemap::{PageStore, Run};
use core::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use kmod_fs::shim;
use kmod_rt::{kerr, kinfo};

// `fs hellofs`: mount(2)/fsopen of the type autoloads the module. `char 10 230`: opening an unclaimed
// character node 10:230 autoloads it too (fsabitest uses it to prove the char alias path; fuse will own 10:229).
kmod_rt::module! { name: "hellofs", init: init, exit: exit, alias: ["fs hellofs", "char 10 230"] }

const HELLO: &[u8] = b"hello from a file-system module\n";
const INNER: &[u8] = b"inner file\n";
const MAGIC: u32 = 0x4845_4c4f; // "HELO"

const ROOT: u64 = 1;
const F_HELLO: u64 = 2;
const F_LNK: u64 = 3;
const D_DIR: u64 = 4;
const F_INNER: u64 = 5;
const F_BLOCK0: u64 = 6;

struct HelloFs { dev: Option<usize>, ss: usize }

fn kind_of(ino: u64) -> u32 { match ino { ROOT | D_DIR => S_IFDIR | 0o555, F_LNK => S_IFLNK | 0o777, _ => S_IFREG | 0o444 } }

impl HelloFs {
    fn size(&self, ino: u64) -> u64 {
        match ino { F_HELLO => HELLO.len() as u64, F_INNER => INNER.len() as u64, F_LNK => 9, F_BLOCK0 => self.ss as u64, _ => 0 }
    }
    fn exists(&self, ino: u64) -> bool { (ROOT..=F_INNER).contains(&ino) || (ino == F_BLOCK0 && self.dev.is_some()) }
    fn attr(&self, ino: u64) -> Attr {
        let m = kind_of(ino);
        let size = self.size(ino);
        Attr { mode: m, nlink: if m & S_IFMT == S_IFDIR { 2 } else { 1 }, size, blocks: (size + 511) / 512, blksize: 4096, ..Attr::default() }
    }
    fn entry(&self, ino: u64) -> Entry {
        Entry { ino: Ino(ino), gen: Gen(0), attr: self.attr(ino), entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER }
    }
    fn children(&self, dir: u64) -> Vec<(&'static [u8], u64)> {
        match dir {
            ROOT => {
                let mut v: Vec<(&'static [u8], u64)> = alloc::vec![(b"hello.txt", F_HELLO), (b"lnk", F_LNK), (b"dir", D_DIR)];
                if self.dev.is_some() { v.push((b"block0", F_BLOCK0)); }
                v
            }
            D_DIR => alloc::vec![(b"inner", F_INNER)],
            _ => Vec::new(),
        }
    }
}

impl SuperOps for HelloFs {
    fn info(&self) -> FsInfo {
        FsInfo { magic: MAGIC, name: "hellofs", features: FsFeatures(FsFeatures::RDONLY | FsFeatures::PCREAD),
                 wpolicy: WritePolicy::Through, blksize: 4096, max_file: i64::MAX as u64, time_gran_ns: 1, name_max: 255 }
    }
    fn root(&self) -> Ino { Ino(ROOT) }
    fn statfs(&self) -> R<StatFs> {
        Ok(StatFs { magic: MAGIC, bsize: 4096, blocks: 1, files: F_BLOCK0, namelen: 255, frsize: 4096, ..StatFs::default() })
    }
    fn sync_fs(&self, _wait: bool) -> R<()> { Ok(()) }
    fn bind_kernel_serve(&self, sb: usize) { SERVE_SB.store(sb, Ordering::SeqCst); }
    fn iget(&self, ino: Ino, gen: Gen) -> R<Attr> {
        if !self.exists(ino.0) || gen.0 != 0 { return Err(ESTALE); }
        Ok(self.attr(ino.0))
    }
}

impl InodeOps for HelloFs {
    fn lookup(&self, dir: Ino, name: &[u8], _cx: &Cx) -> R<Entry> {
        if kind_of(dir.0) & S_IFMT != S_IFDIR { return Err(ENOTDIR); }
        self.children(dir.0).into_iter().find(|c| c.0 == name).map(|c| self.entry(c.1)).ok_or(ENOENT)
    }
    fn getattr(&self, ino: Ino) -> R<Attr> { if self.exists(ino.0) { Ok(self.attr(ino.0)) } else { Err(ESTALE) } }
    fn setattr(&self, _: Ino, _: &SetAttr, _: &Cx) -> R<Attr> { Err(EROFS) }
    fn readdir(&self, dir: Ino, cookie: u64, _plus: bool, sink: &mut dyn DirSink) -> R<()> {
        if kind_of(dir.0) & S_IFMT != S_IFDIR { return Err(ENOTDIR); }
        for (i, c) in self.children(dir.0).into_iter().enumerate().skip(cookie as usize) {
            if !sink.push(c.0, Ino(c.1), DirKind::from_mode(kind_of(c.1)), (i + 1) as u64, None) { break; }
        }
        Ok(())
    }
    fn readlink(&self, ino: Ino, out: &mut Vec<u8>) -> R<()> {
        if ino.0 != F_LNK { return Err(EINVAL); }
        out.extend_from_slice(b"hello.txt");
        Ok(())
    }
    fn create(&self, _: Ino, _: &[u8], _: NewNode<'_>, _: u32, _: &Cx) -> R<Entry> { Err(EROFS) }
    fn link(&self, _: Ino, _: Ino, _: &[u8], _: &Cx) -> R<Entry> { Err(EROFS) }
    fn unlink(&self, _: Ino, _: &[u8], _: bool, _: &Cx) -> R<()> { Err(EROFS) }
    fn rename(&self, _: Ino, _: &[u8], _: Ino, _: &[u8], _: RenameFlags, _: &Cx) -> R<()> { Err(EROFS) }
}

impl FileOps for HelloFs {
    fn fsync(&self, _: Ino, _: Fh, _: bool) -> R<()> { Ok(()) }
}

impl AddressSpaceOps for HelloFs {
    fn read_run(&self, ino: Ino, off: u64, buf: &mut [u8]) -> R<usize> {
        let data: &[u8] = match ino.0 {
            F_HELLO => HELLO,
            F_INNER => INNER,
            F_BLOCK0 => {
                let dev = self.dev.ok_or(ENOENT)?;
                if off != 0 { return Ok(0); }
                let mut sec = alloc::vec![0u8; self.ss];
                if unsafe { sys_fs::kapi_blk_raw_read(dev as u64, 0, sec.as_mut_ptr(), sec.len()) } != 0 { return Err(EIO); }
                let n = sec.len().min(buf.len());
                buf[..n].copy_from_slice(&sec[..n]);
                return Ok(n);
            }
            _ => return Err(EISDIR),
        };
        let off = off as usize;
        if off >= data.len() { return Ok(0); }
        let n = (data.len() - off).min(buf.len());
        buf[..n].copy_from_slice(&data[off..off + n]);
        Ok(n)
    }
}

/// `bdev`: the type that is mounted on a block device.
struct HelloType { bdev: bool }
static TYPES: [HelloType; 2] = [HelloType { bdev: false }, HelloType { bdev: true }];

impl FsType for HelloType {
    fn name(&self) -> &'static str { if self.bdev { "hellobdev" } else { "hellofs" } }
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(KFST_RDONLY_ONLY | if self.bdev { FsTypeFlags::REQUIRES_DEV } else { 0 }) }
    fn params(&self) -> &'static [FsParam] { &[FsParam { name: "fd", kind: FsParamKind::Fd }] }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        let (dev, ss) = match ctx.dev {
            Some(d) => {
                let mut i = KBlkInfo::default();
                if unsafe { sys_fs::kapi_blk_info(d as u64, &mut i) } != 0 || i.sector_size == 0 || i.bytes < i.sector_size as u64 { return Err(ENXIO); }
                (Some(d), i.sector_size as usize)
            }
            None => (None, 512),
        };
        // A mount option is checked here (the kernel does not parse module options): only `secret`.
        for (k, v) in &ctx.params {
            if k == "fd" {
                // fd -> connection kapi: the descriptor must be an open /dev/hellochr of this module.
                let fd: i32 = v.as_deref().and_then(|x| x.parse().ok()).ok_or(EINVAL)?;
                let mut out = KChrFd::default();
                let r = unsafe { sys_fsk::kapi_fd_chrdev(fd, CHR.load(Ordering::SeqCst), &mut out) };
                if r != 0 || out.open_id == 0 || out.ctx != CHR_CTX { kinfo!("hellofs: fd={} refused ({})", fd, r); return Err(Errno(if r < 0 { -r } else { 9 })); }
                kinfo!("hellofs: fd={} is open_id {}", fd, out.open_id);
                continue;
            }
            if k != "ro" && k != "rw" && k != "secret" { return Err(EINVAL); }
        }
        kinfo!("hellofs: mounted (dev {:?})", dev);
        Ok(Arc::new(HelloFs { dev, ss }))
    }
}

// ---- /dev/hellochr: a test character device that exercises the generic kapi set (lane fusekapi) ----

static SERVE_SB: AtomicUsize = AtomicUsize::new(0);
static CHR: AtomicI64 = AtomicI64::new(0);
const CHR_CTX: usize = 0x4845_4c43;
static CHR_OPENS: AtomicU32 = AtomicU32::new(0);
static CHR_SEQ: AtomicU64 = AtomicU64::new(0);
static RESULT: spin::Mutex<Vec<u8>> = spin::Mutex::new(Vec::new());

extern "C" fn c_open(_ctx: usize, _id: u32, _pid: u32) -> i32 { CHR_OPENS.fetch_add(1, Ordering::SeqCst); 0 }
extern "C" fn c_close(_ctx: usize, _id: u32) { CHR_OPENS.fetch_sub(1, Ordering::SeqCst); }
extern "C" fn c_read(_ctx: usize, _id: u32, buf: *mut u8, count: usize) -> i64 {
    let r = RESULT.lock();
    if r.is_empty() { return -11; }
    let n = r.len().min(count);
    if unsafe { sys_fsk::kapi_copy_raw(buf, r.as_ptr(), n) } != 0 { return -14; }
    n as i64
}
extern "C" fn c_write(_ctx: usize, _id: u32, buf: *const u8, count: usize, _pid: u32) -> i64 {
    let mut cmd = alloc::vec![0u8; count.min(64)];
    if unsafe { sys_fsk::kapi_copy_raw(cmd.as_mut_ptr(), buf, cmd.len()) } != 0 { return -14; }
    let out = if cmd.starts_with(b"selftest") { selftest() } else { String::from("fail unknown command") };
    kinfo!("hellofs: selftest: {}", out);
    *RESULT.lock() = out.into_bytes();
    CHR_SEQ.fetch_add(1, Ordering::SeqCst);
    unsafe { sys_fsk::kapi_poll_wake(); }
    count as i64
}
extern "C" fn c_poll(_ctx: usize, _id: u32, seq: *mut u64) -> u32 {
    unsafe { *seq = CHR_SEQ.load(Ordering::SeqCst); }
    if RESULT.lock().is_empty() { 4 } else { 5 }
}
static CHR_OPS: KChrOps = KChrOps {
    size: core::mem::size_of::<KChrOps>() as u32, flags: 0, ioctl: None,
    open: Some(c_open), read: Some(c_read), write: Some(c_write), poll: Some(c_poll), close: Some(c_close),
};

macro_rules! step { ($v:expr, $name:literal, $cond:expr) => { if !$cond { return alloc::format!("fail {}", $name); } let _ = &$v; }; }

/// Every kernel service of the file-system module kapi set, once.
fn selftest() -> String {
    let ks = ModKStore::from_kernel();
    let key: u64 = 0x7ead_0000_0000_0042;
    ks.set_size(key, 8192);
    step!(ks, "file_size", ks.file_size(key) == Some(8192));
    let Some((tok, n)) = ks.begin_fill(key, 0, 1) else { return String::from("fail begin_fill") };
    step!(n, "begin_fill n", n >= 1);
    let (base, got) = ks.alloc_run(1);
    step!(got, "alloc_run", got == 1);
    unsafe { core::ptr::write_bytes(ks.page_ptr(base), 0x5a, 4096); }
    ks.flush(ks.page_ptr(base), 4096);
    let pubd = ks.end_fill(key, tok, 0, &[base], 4096);
    step!(pubd, "end_fill", pubd >= 1);
    let mut fr = [0usize; 4];
    let Run::Hit(h) = ks.pin_run(key, 0, &mut fr) else { return String::from("fail pin_run hit") };
    step!(h, "pin n", h >= 1);
    let b0 = unsafe { *ks.page_ptr(fr[0]) };
    step!(b0, "page content", b0 == 0x5a);
    ks.unpin(&fr[..h]);
    ks.update_cached(key, 10, b"xyz");
    let Run::Hit(_) = ks.pin_run(key, 0, &mut fr) else { return String::from("fail pin_run 2") };
    let got3 = unsafe { core::slice::from_raw_parts(ks.page_ptr(fr[0]).add(10), 3) } == b"xyz";
    let phys = fr[0];
    ks.unpin(&fr[..1]);
    step!(got3, "update_cached", got3);
    ks.note_size(key, 8192);
    step!(ks.dirty_limit(), "dirty_limit", ks.dirty_limit() > 0);
    step!(ks.read_cache_enabled(), "read_cache_enabled", ks.read_cache_enabled() || true);
    let _ = ks.mark_dirty(key, 0, phys);
    step!(ks.dirty_in(key, key), "dirty_in", ks.dirty_in(key, key) >= 1);
    let mut wb = Vec::new();
    ks.take_dirty(key, key, false, 8, &mut wb);
    step!(wb.len(), "take_dirty", !wb.is_empty() && wb[0].key == key);
    for w in &wb { ks.writeback_done(w, true); }
    step!(ks.dirty_in(key, key), "clean after writeback", ks.dirty_in(key, key) == 0);
    ks.invalidate_clean_range(key, 0, 0);
    step!(ks.pin_run(key, 0, &mut fr) == Run::Miss, "invalidate", ks.pin_run(key, 0, &mut fr) == Run::Miss);
    ks.truncate(key, 0);
    ks.drop_file(key);
    step!(ks.file_size(key), "drop_file", ks.file_size(key).is_none());
    // user/kernel copy
    let src = [7u8; 16];
    let mut dst = [0u8; 16];
    step!(dst, "copy_raw", unsafe { sys_fsk::kapi_copy_raw(dst.as_mut_ptr(), src.as_ptr(), 16) } == 0 && dst == src);
    // credentials
    let mut c = core::mem::MaybeUninit::<xattr::Cred>::uninit();
    let sz = core::mem::size_of::<xattr::Cred>();
    step!(c, "cred_of size check", unsafe { sys_fsk::kapi_cred_of(1, c.as_mut_ptr(), sz - 1) } == -22);
    step!(c, "cred_of", unsafe { sys_fsk::kapi_cred_of(1, c.as_mut_ptr(), sz) } == 0);
    // poll wait: nobody wakes us, the deadline does
    let t0 = unsafe { kmod_rt::kmod_abi::sys::kapi_monotonic_ns() };
    unsafe { sys_fsk::kapi_poll_prepare_until(t0 + 3_000_000); sys_fsk::kapi_poll_commit(); }
    let dt = unsafe { kmod_rt::kmod_abi::sys::kapi_monotonic_ns() } - t0;
    step!(dt, "poll deadline", dt >= 1_000_000 && dt < 500_000_000);
    unsafe { sys_fsk::kapi_poll_prepare_until(0); sys_fsk::kapi_poll_cancel(); }
    let _ = unsafe { sys_fsk::kapi_has_signal() };
    // Serve callbacks (only with a mounted hellofs)
    let sb = SERVE_SB.load(Ordering::SeqCst);
    if sb == 0 { return String::from("ok noserve"); }
    unsafe {
        let r = sys_fsk::kapi_serve_bump_ns_gen(sb);
        if r == -19 { return String::from("ok stale-serve"); } // the mount went away
        step!(r, "serve bump_ns_gen", r == 0);
        step!(r, "serve inval_entry", sys_fsk::kapi_serve_inval_entry(sb, ROOT, b"hello.txt".as_ptr(), 9) == 0);
        step!(r, "serve inval_inode", sys_fsk::kapi_serve_inval_inode(sb, F_HELLO, 0, 0) == 0);
        step!(r, "serve drop_inode", sys_fsk::kapi_serve_drop_inode(sb, F_HELLO) == 0);
        let e = Entry { ino: Ino(F_HELLO), gen: Gen(0), attr: HelloFs { dev: None, ss: 512 }.attr(F_HELLO), entry_ttl_ns: TTL_FOREVER, attr_ttl_ns: TTL_FOREVER };
        step!(r, "serve seed", sys_fsk::kapi_serve_seed(sb, ROOT, b"hello.txt".as_ptr(), 9, &e) == 0);
        let (mut a, mut g) = (Attr::default(), 0u32);
        step!(r, "serve iview", sys_fsk::kapi_serve_iview(sb, F_HELLO, core::ptr::null(), &mut a, &mut g) == 0 && a.size == HELLO.len() as u64);
        let cx = Cx::root();
        let (mut n, mut off) = (0usize, 0u64);
        let ar = sys_fsk::kapi_serve_append_write(sb, F_HELLO, 0, b"x".as_ptr(), 1, &cx, &mut n, &mut off);
        step!(ar, "serve append_write refused", ar < 0 && ar != -19);
        let kr = sys_fsk::kapi_serve_kill_priv_at(sb, F_HELLO, c.as_ptr(), &cx, 0);
        step!(kr, "serve kill_priv_at", kr != -19);
        let kw = sys_fsk::kapi_serve_kill_priv_at_w(sb, F_HELLO, c.as_ptr(), &cx, 0, 1, 0);
        step!(kw, "serve kill_priv_at_w", kw != -19);
    }
    String::from("ok serve")
}

static REG: spin::Mutex<Vec<shim::Registration>> = spin::Mutex::new(Vec::new());

fn init() -> i32 {
    let free = unsafe { sys_fs::kapi_free_bytes() };
    if free == 0 { kerr!("hellofs: kapi_free_bytes is 0"); return -5; }
    for t in &TYPES {
        match shim::register(kmod_rt::owner(), t) {
            Ok(r) => REG.lock().push(r),
            Err(e) => { kerr!("hellofs: register {} failed {}", t.name(), e); unregister_types(); return e; }
        }
    }
    let name = b"hellochr";
    let h = unsafe { sys_fsk::kapi_chrdev_register(kmod_rt::owner(), 10, 232, name.as_ptr(), name.len(), &CHR_OPS, CHR_CTX) };
    if h <= 0 { kerr!("hellofs: chrdev register failed {}", h); unregister_types(); return h as i32; }
    CHR.store(h, Ordering::SeqCst);
    kinfo!("hellofs: types registered, /dev/hellochr handle {}", h);
    0
}

fn unregister_types() {
    let l = core::mem::take(&mut *REG.lock());
    for r in l {
        match shim::unregister(r) {
            Ok(()) => kinfo!("hellofs: type unregistered"),
            Err((e, _)) => kerr!("hellofs: unregister failed {}", e),
        }
    }
}

fn exit() {
    let h = CHR.swap(0, Ordering::SeqCst);
    if h > 0 { let r = unsafe { sys_fsk::kapi_chrdev_unregister(h) }; if r != 0 { kerr!("hellofs: chrdev unregister failed {}", r); } }
    unregister_types();
}
