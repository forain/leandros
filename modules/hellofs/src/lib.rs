//! hellofs: a tiny read-only file system built as a loadable module. It exists to prove the file-system
//! module ABI end to end (register a type, mount, serve files, unload) before real file systems move out
//! of the kernel (orch/designs/fskmod-plan.md, lane kfsabi). docs/design/fs-module-abi.md says how to write one.
//!
//! Tree: `hello.txt` (a fixed text), `lnk` -> `hello.txt`, `dir/inner` and, when mounted on a block
//! device (`mount -t hellofs -o ro /dev/vdX /mnt`), `block0`: the device's first sector, read through
//! `kapi_blk_raw_read`.
#![no_std]
extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use fscore::*;
use kmod_fs::abi::{sys_fs, KBlkInfo, KFST_RDONLY_ONLY};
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

struct HelloType;
static TYPE: HelloType = HelloType;

impl FsType for HelloType {
    fn name(&self) -> &'static str { "hellofs" }
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(KFST_RDONLY_ONLY) }
    fn params(&self) -> &'static [FsParam] { &[] }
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
        for (k, _) in &ctx.params { if k != "ro" && k != "rw" && k != "secret" { return Err(EINVAL); } }
        kinfo!("hellofs: mounted (dev {:?})", dev);
        Ok(Arc::new(HelloFs { dev, ss }))
    }
}

static REG: spin::Mutex<Option<shim::Registration>> = spin::Mutex::new(None);

fn init() -> i32 {
    let free = unsafe { sys_fs::kapi_free_bytes() };
    if free == 0 { kerr!("hellofs: kapi_free_bytes is 0"); return -5; }
    match shim::register(kmod_rt::owner(), &TYPE) {
        Ok(r) => { *REG.lock() = Some(r); kinfo!("hellofs: type registered"); 0 }
        Err(e) => { kerr!("hellofs: register failed {}", e); e }
    }
}

fn exit() {
    if let Some(r) = REG.lock().take() {
        match shim::unregister(r) {
            Ok(()) => kinfo!("hellofs: type unregistered"),
            Err((e, _)) => kerr!("hellofs: unregister failed {}", e),
        }
    }
}
