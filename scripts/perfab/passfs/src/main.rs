//! passfs: a FUSE file system that hands every request on to a directory, for the `fuse` rows of perfab.
//!
//!   passfs DIRECTORY MOUNTPOINT      (root; serves until it is unmounted)
//!
//! The same static binary runs in the Linux guest and in LeandrOS, so the difference between the two is the kernel's side of
//! FUSE. It is no general tool: files are found by path, so a file with two names has two inodes, and there are no extended
//! attributes and locks. Protocol 7.31, two threads, attributes and names valid for a second, as libfuse does by default.
use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IoSlice, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, DirEntryExt, FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

const THREADS: usize = 2;
const MAX_WRITE: usize = 1 << 20;
const IN: usize = 40; // struct fuse_in_header
const ENOENT: i32 = 2;
const EIO: i32 = 5;
const EBADF: i32 = 9;
const EINVAL: i32 = 22;
const ENOSYS: i32 = 38;

extern "C" {
    fn mount(src: *const i8, dst: *const i8, fs: *const i8, flags: u64, data: *const i8) -> i32;
    fn umask(mask: u32) -> u32;
}

type Res = Result<Vec<u8>, i32>;

fn no(e: io::Error) -> i32 { e.raw_os_error().unwrap_or(EIO) }
fn u32_at(b: &[u8], o: usize) -> Result<u32, i32> { Ok(u32::from_ne_bytes(b.get(o..o + 4).ok_or(EINVAL)?.try_into().unwrap())) }
fn u64_at(b: &[u8], o: usize) -> Result<u64, i32> { Ok(u64::from_ne_bytes(b.get(o..o + 8).ok_or(EINVAL)?.try_into().unwrap())) }
/// The names at the end of a request, each with a 0 behind it.
fn names(b: &[u8], o: usize) -> Result<Vec<&OsStr>, i32> {
    Ok(b.get(o..).ok_or(EINVAL)?.split(|&c| c == 0).filter(|s| !s.is_empty()).map(OsStr::from_bytes).collect())
}
fn name(b: &[u8], o: usize) -> Result<&OsStr, i32> { names(b, o)?.first().copied().ok_or(EINVAL) }

struct Node { path: PathBuf, looked_up: u64 }

/// By number and by path; 1 is the root.
struct Nodes { by_id: HashMap<u64, Node>, by_path: HashMap<PathBuf, u64>, next: u64 }

impl Nodes {
    fn path(&self, id: u64) -> Result<PathBuf, i32> { self.by_id.get(&id).map(|n| n.path.clone()).ok_or(ENOENT) }
    fn child(&self, id: u64, name: &OsStr) -> Result<PathBuf, i32> { Ok(self.path(id)?.join(name)) }
    fn look_up(&mut self, path: PathBuf) -> u64 {
        if let Some(&id) = self.by_path.get(&path) {
            if let Some(n) = self.by_id.get_mut(&id) { n.looked_up += 1; }
            return id;
        }
        let id = self.next;
        self.next += 1;
        self.by_path.insert(path.clone(), id);
        self.by_id.insert(id, Node { path, looked_up: 1 });
        id
    }
    fn forget(&mut self, id: u64, n: u64) {
        let Some(node) = self.by_id.get_mut(&id) else { return };
        node.looked_up = node.looked_up.saturating_sub(n);
        if node.looked_up == 0 && id != 1 {
            let path = self.by_id.remove(&id).unwrap().path;
            if self.by_path.get(&path) == Some(&id) { self.by_path.remove(&path); }
        }
    }
    /// The name is gone; a file of that name made later is another one.
    fn gone(&mut self, path: &Path) { self.by_path.remove(path); }
    fn moved(&mut self, from: &Path, to: &Path) {
        self.gone(to);
        let ids: Vec<(PathBuf, u64)> = self.by_path.iter().filter(|(p, _)| p.starts_with(from)).map(|(p, &i)| (p.clone(), i)).collect();
        for (old, id) in ids {
            let rest = old.strip_prefix(from).unwrap();
            let new = if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) };
            self.by_path.remove(&old);
            if let Some(n) = self.by_id.get_mut(&id) { n.path = new.clone(); }
            self.by_path.insert(new, id);
        }
    }
}

enum Handle { File(Arc<File>), Dir(Arc<Vec<(Vec<u8>, u64, u32)>>) }

struct Fs { dev: File, nodes: Mutex<Nodes>, handles: Mutex<(HashMap<u64, Handle>, u64)> }

fn attr(o: &mut Vec<u8>, m: &fs::Metadata) {
    for v in [m.ino(), m.size(), m.blocks(), m.atime() as u64, m.mtime() as u64, m.ctime() as u64] { o.extend(v.to_ne_bytes()); }
    let rdev = m.rdev() as u32; // (the small encoding: nothing here has a large device number)
    for v in [m.atime_nsec() as u32, m.mtime_nsec() as u32, m.ctime_nsec() as u32, m.mode(), m.nlink() as u32, m.uid(), m.gid(), rdev, 4096, 0] {
        o.extend(v.to_ne_bytes());
    }
}

impl Fs {
    fn entry(&self, path: PathBuf) -> Res {
        let m = fs::symlink_metadata(&path).map_err(no)?;
        let id = self.nodes.lock().unwrap().look_up(path);
        let mut o = Vec::with_capacity(144);
        for v in [id, 0, 1, 1, 0] { o.extend(v.to_ne_bytes()); } // number, generation, a second for name and attributes
        attr(&mut o, &m);
        Ok(o)
    }
    fn attr_out(&self, m: &fs::Metadata) -> Res {
        let mut o = Vec::with_capacity(104);
        for v in [1u64, 0] { o.extend(v.to_ne_bytes()); }
        attr(&mut o, m);
        Ok(o)
    }
    fn keep(&self, h: Handle) -> Vec<u8> {
        let mut t = self.handles.lock().unwrap();
        t.1 += 1;
        let fh = t.1;
        t.0.insert(fh, h);
        [fh, 0].iter().flat_map(|v| v.to_ne_bytes()).collect()
    }
    fn file(&self, fh: u64) -> Result<Arc<File>, i32> {
        match self.handles.lock().unwrap().0.get(&fh) { Some(Handle::File(f)) => Ok(f.clone()), _ => Err(EBADF) }
    }
    fn path(&self, id: u64) -> Result<PathBuf, i32> { self.nodes.lock().unwrap().path(id) }
    fn child(&self, id: u64, name: &OsStr) -> Result<PathBuf, i32> { self.nodes.lock().unwrap().child(id, name) }

    fn open(path: &Path, flags: u32, create: Option<u32>) -> Result<File, i32> {
        const O_CREAT: u32 = 0o100;
        const O_EXCL: u32 = 0o200;
        const O_NOCTTY: u32 = 0o400;
        let mut o = OpenOptions::new();
        let write = flags & 3 != 0;
        o.read(flags & 3 != 1).write(write);
        if let Some(mode) = create { o.create(true).mode(mode); }
        // The kernel sends the offset of every write, so O_APPEND (0o2000) must not reach the file. O_TRUNC is as given.
        o.custom_flags((flags & !(3 | O_CREAT | O_EXCL | O_NOCTTY | 0o2000)) as i32);
        if create.is_some() && !write { return OpenOptions::new().write(true).create(true).mode(create.unwrap()).open(path)
            .and_then(|_| OpenOptions::new().read(true).open(path)).map_err(no); }
        o.open(path).map_err(no)
    }

    fn setattr(&self, id: u64, a: &[u8]) -> Res {
        let (valid, path) = (u32_at(a, 0)?, self.path(id)?);
        let has = |bit: u32| valid & bit != 0;
        if has(1) { fs::set_permissions(&path, fs::Permissions::from_mode(u32_at(a, 68)? & 0o7777)).map_err(no)?; }
        if has(2) || has(4) {
            let (u, g) = (u32_at(a, 76)?, u32_at(a, 80)?);
            std::os::unix::fs::lchown(&path, has(2).then_some(u), has(4).then_some(g)).map_err(no)?;
        }
        let f = if has(64) { Some(self.file(u64_at(a, 8)?)?) } else { None };
        if has(8) {
            let size = u64_at(a, 16)?;
            let r = match &f { Some(f) => f.set_len(size), None => OpenOptions::new().write(true).open(&path).and_then(|f| f.set_len(size)) };
            r.map_err(no)?;
        }
        if has(16) || has(32) {
            let at = |now: bool, s: usize, ns: usize| -> Result<SystemTime, i32> {
                Ok(if now { SystemTime::now() } else { SystemTime::UNIX_EPOCH + Duration::new(u64_at(a, s)? & (i64::MAX as u64 >> 1), u32_at(a, ns)? % 1_000_000_000) })
            };
            let mut t = fs::FileTimes::new();
            if has(16) { t = t.set_accessed(at(has(128), 32, 56)?); }
            if has(32) { t = t.set_modified(at(has(256), 40, 60)?); }
            let r = match &f { Some(f) => f.set_times(t), None => File::open(&path).and_then(|f| f.set_times(t)) };
            r.map_err(no)?;
        }
        let m = match &f { Some(f) => f.metadata(), None => fs::symlink_metadata(&path) };
        self.attr_out(&m.map_err(no)?)
    }

    fn list(&self, id: u64) -> Res {
        let mut v = vec![(b".".to_vec(), id, 4), (b"..".to_vec(), 1, 4)];
        for e in fs::read_dir(self.path(id)?).map_err(no)? {
            let e = e.map_err(no)?;
            let t = e.file_type().map_err(no)?;
            let kind = if t.is_dir() { 4 } else if t.is_symlink() { 10 } else if t.is_file() { 8 } else if t.is_fifo() { 1 } else if t.is_socket() { 12 } else { 0 };
            v.push((e.file_name().as_bytes().to_vec(), e.ino(), kind));
        }
        Ok(self.keep(Handle::Dir(Arc::new(v))))
    }

    fn read_dir(&self, fh: u64, from: u64, room: usize) -> Res {
        let list = match self.handles.lock().unwrap().0.get(&fh) { Some(Handle::Dir(l)) => l.clone(), _ => return Err(EBADF) };
        let mut o = Vec::with_capacity(room);
        for (i, (name, ino, kind)) in list.iter().enumerate().skip(from as usize) {
            let len = (24 + name.len()).next_multiple_of(8);
            if o.len() + len > room { break; }
            let end = o.len() + len;
            for v in [*ino, i as u64 + 1] { o.extend(v.to_ne_bytes()); }
            for v in [name.len() as u32, *kind] { o.extend(v.to_ne_bytes()); }
            o.extend(name);
            o.resize(end, 0);
        }
        Ok(o)
    }

    fn rename(&self, id: u64, a: &[u8], at: usize) -> Res {
        let v = names(a, at)?;
        let [old, new] = v[..] else { return Err(EINVAL) };
        let (from, to) = (self.child(id, old)?, self.child(u64_at(a, 0)?, new)?);
        let mut n = self.nodes.lock().unwrap(); // held over both, or a lookup would give the new name to the old number
        fs::rename(&from, &to).map_err(no)?;
        n.moved(&from, &to);
        Ok(Vec::new())
    }

    fn remove(&self, id: u64, a: &[u8], how: fn(&Path) -> io::Result<()>) -> Res {
        let path = self.child(id, name(a, 0)?)?;
        let mut n = self.nodes.lock().unwrap();
        how(&path).map_err(no)?;
        n.gone(&path);
        Ok(Vec::new())
    }

    /// The answer to one request, or `None` for those that get none.
    fn answer(&self, op: u32, id: u64, a: &[u8]) -> Option<Res> {
        Some(match op {
            1 => name(a, 0).and_then(|n| self.child(id, n)).and_then(|p| self.entry(p)),
            2 => { if let Ok(n) = u64_at(a, 0) { self.nodes.lock().unwrap().forget(id, n); } return None; }
            42 => { // BATCH_FORGET: a count, then (node, how often)
                let mut n = self.nodes.lock().unwrap();
                for e in a.get(8..).unwrap_or(&[]).chunks_exact(16) { n.forget(u64_at(e, 0).unwrap(), u64_at(e, 8).unwrap()); }
                return None;
            }
            36 => return None, // INTERRUPT: nothing here waits for long
            // By descriptor when there is one: the name may be gone.
            3 => (|| -> Res {
                let m = if u32_at(a, 0)? & 1 != 0 { self.file(u64_at(a, 8)?)?.metadata() } else { fs::symlink_metadata(self.path(id)?) };
                self.attr_out(&m.map_err(no)?)
            })(),
            4 => self.setattr(id, a),
            5 => self.path(id).and_then(|p| fs::read_link(p).map_err(no)).map(|t| t.as_os_str().as_bytes().to_vec()),
            6 => names(a, 0).and_then(|v| {
                let [new, target] = v[..] else { return Err(EINVAL) };
                let p = self.child(id, new)?;
                std::os::unix::fs::symlink(target, &p).map_err(no)?;
                self.entry(p)
            }),
            9 => (|| -> Res {
                let p = self.child(id, name(a, 8)?)?;
                fs::DirBuilder::new().mode(u32_at(a, 0)? & 0o7777).create(&p).map_err(no)?;
                self.entry(p)
            })(),
            10 => self.remove(id, a, |p| fs::remove_file(p)),
            11 => self.remove(id, a, |p| fs::remove_dir(p)),
            12 => self.rename(id, a, 8),
            45 => if u32_at(a, 8) == Ok(0) { self.rename(id, a, 16) } else { Err(EINVAL) },
            13 => (|| -> Res {
                let p = self.child(id, name(a, 8)?)?;
                fs::hard_link(self.path(u64_at(a, 0)?)?, &p).map_err(no)?;
                self.entry(p)
            })(),
            14 => (|| -> Res { Ok(self.keep(Handle::File(Arc::new(Self::open(&self.path(id)?, u32_at(a, 0)?, None)?)))) })(),
            35 => (|| -> Res {
                let p = self.child(id, name(a, 16)?)?;
                let f = Self::open(&p, u32_at(a, 0)?, Some(u32_at(a, 4)? & 0o7777))?;
                let mut o = self.entry(p)?;
                o.extend(self.keep(Handle::File(Arc::new(f))));
                Ok(o)
            })(),
            15 => (|| -> Res {
                let mut o = vec![0; (u32_at(a, 16)? as usize).min(MAX_WRITE)];
                let (f, off, mut n) = (self.file(u64_at(a, 0)?)?, u64_at(a, 8)?, 0);
                while n < o.len() {
                    match f.read_at(&mut o[n..], off + n as u64).map_err(no)? { 0 => break, r => n += r }
                }
                o.truncate(n);
                Ok(o)
            })(),
            16 => (|| -> Res {
                let size = u32_at(a, 16)?;
                let data = a.get(40..40 + size as usize).ok_or(EINVAL)?;
                self.file(u64_at(a, 0)?)?.write_all_at(data, u64_at(a, 8)?).map_err(no)?;
                Ok([size, 0].iter().flat_map(|v| v.to_ne_bytes()).collect())
            })(),
            17 => { // STATFS: enough for a caller that only wants some space to be there
                let mut o = Vec::new();
                for v in [1u64 << 20, 1 << 19, 1 << 19, 1 << 20, 1 << 19] { o.extend(v.to_ne_bytes()); }
                for v in [4096u32, 255, 4096, 0, 0, 0, 0, 0, 0, 0] { o.extend(v.to_ne_bytes()); }
                Ok(o)
            }
            18 | 29 => { if let Ok(fh) = u64_at(a, 0) { self.handles.lock().unwrap().0.remove(&fh); } Ok(Vec::new()) }
            20 => u64_at(a, 0).and_then(|fh| self.file(fh)).and_then(|f| f.sync_all().map_err(no)).map(|_| Vec::new()),
            25 | 30 => Ok(Vec::new()),
            26 => (|| -> Res {
                let ahead = u32_at(a, 8)?;
                let flags = u32_at(a, 12)? & (1 | 1 << 5 | 1 << 18 | 1 << 22); // ASYNC_READ, BIG_WRITES, PARALLEL_DIROPS, MAX_PAGES
                let mut o = Vec::new();
                for v in [7, 31, ahead, flags, 12 | 9 << 16, MAX_WRITE as u32, 1, (MAX_WRITE / 4096) as u32] { o.extend(v.to_ne_bytes()); }
                o.resize(64, 0);
                Ok(o)
            })(),
            27 => self.list(id),
            28 => (|| -> Res { self.read_dir(u64_at(a, 0)?, u64_at(a, 8)?, u32_at(a, 16)? as usize) })(),
            38 => Ok(Vec::new()),
            _ => Err(ENOSYS),
        })
    }

    fn serve(&self) {
        let mut buf = vec![0u8; MAX_WRITE + 4096];
        loop {
            let n = match (&self.dev).read(&mut buf) {
                Ok(n) => n,
                // ENOENT: the request was taken back before it was read
                Err(e) if matches!(e.raw_os_error(), Some(ENOENT | 4 | 11)) => continue,
                Err(_) => return, // ENODEV: unmounted
            };
            let b = &buf[..n];
            let (Ok(op), Ok(unique), Ok(id)) = (u32_at(b, 4), u64_at(b, 8), u64_at(b, 16)) else { return };
            let Some(r) = self.answer(op, id, b.get(IN..).unwrap_or(&[])) else { continue };
            let (err, body) = match r { Ok(v) => (0, v), Err(e) => (-e, Vec::new()) };
            let mut h = [0u8; 16];
            h[..4].copy_from_slice(&(16 + body.len() as u32).to_ne_bytes());
            h[4..8].copy_from_slice(&err.to_ne_bytes());
            h[8..].copy_from_slice(&unique.to_ne_bytes());
            let _ = (&self.dev).write_vectored(&[IoSlice::new(&h), IoSlice::new(&body)]); // refused when the caller was killed
            if op == 38 { return; }
        }
    }
}

fn fail(what: &str) -> ! {
    eprintln!("passfs: {what}: {}", io::Error::last_os_error());
    std::process::exit(1)
}

fn main() {
    let a: Vec<_> = std::env::args_os().collect();
    let [_, dir, at] = &a[..] else { eprintln!("usage: passfs DIRECTORY MOUNTPOINT"); std::process::exit(2) };
    let Ok(root) = fs::canonicalize(dir) else { fail("directory") };
    let Ok(dev) = OpenOptions::new().read(true).write(true).open("/dev/fuse") else { fail("/dev/fuse") };
    let c = |s: &[u8]| CString::new(s).unwrap_or_default();
    let (src, dst, kind) = (c(b"passfs"), c(at.as_bytes()), c(b"fuse.passfs"));
    let data = c(format!("fd={},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other", dev.as_raw_fd()).as_bytes());
    // SAFETY: a call without conditions, and one with four strings that end in 0 and outlive it.
    unsafe { umask(0) }; // the kernel has taken the caller's umask off already
    if unsafe { mount(src.as_ptr().cast(), dst.as_ptr().cast(), kind.as_ptr().cast(), 6, data.as_ptr().cast()) } != 0 { fail("mount") } // nosuid, nodev
    let nodes = Nodes { by_id: HashMap::from([(1, Node { path: root.clone(), looked_up: 1 })]), by_path: HashMap::from([(root, 1)]), next: 2 };
    let fs = Fs { dev, nodes: Mutex::new(nodes), handles: Mutex::new((HashMap::new(), 0)) };
    std::thread::scope(|s| for _ in 0..THREADS { s.spawn(|| fs.serve()); });
}
