//! The file-system TYPE registry and the generic Serve-based mount (lane fsregistry).
//!
//! One global table of every type mount(2)/fsopen(2) can name; `/proc/filesystems` is generated
//! from it. A type carries its mount-API parameter table (`fscore::mountapi::TypeEntry`) and
//! optional mount / umount / remount entry points; `sys_mount`, `sys_umount2`, `fsopen` and the
//! remount paths resolve the type here and name no file-system crate.
//!
//! Lifetime: `get` pins the type (a `TypeRef`), a mounted volume keeps the pin until it is
//! unmounted, and `unregister` refuses (EBUSY) while any pin is held. Everything is built in
//! today; a module registers its type at init and unregisters it at exit, and the pin count is
//! what makes unload safe.
//!
//! `serve_mount` / `serve_unmount` are the one mount path of every file system that runs on
//! `fscore::serve` over a port: port, `Serve`, write fence, mount-table entry, fast path.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use spin::Mutex;

use crate::syscall::MountCall;
use vfs_server as vfs;

/// Not backed by a block device: listed `nodev` in /proc/filesystems.
pub const NODEV: u32 = 1;
/// Mountable by name but not listed in /proc/filesystems (parameter-only entries).
pub const HIDDEN: u32 = 2;

/// mount(2) of this type (the caller resolved the type; `c` has the decoded arguments).
pub type MountFn = fn(&MountCall<'_>) -> isize;
/// umount(2) of the mount at `target`; None = no mount of this type there.
pub type UmountFn = fn(target: &str, umount_flags: usize) -> Option<isize>;
/// Remount of the mount at `prefix` (served on `port`): `ro`, the mount(2) flags word (None from
/// fsconfig) and the option string, fetched lazily. None = nothing of this type to remount there.
pub type RemountFn = fn(prefix: &str, port: u32, ro: bool, flags: Option<usize>, data: &dyn Fn() -> Result<alloc::string::String, isize>) -> Option<isize>;

/// Option-only reconfigure (fsconfig FSCONFIG_CMD_RECONFIGURE without a ro/rw change) of the mount at
/// `prefix`; None = nothing of this type there.
pub type ReconfFn = fn(prefix: &str, data: &dyn Fn() -> Result<alloc::string::String, isize>) -> Option<isize>;

pub struct FsTypeDef {
    pub name: &'static str,
    pub flags: u32,
    /// Mount-API parameter table and flags (fsopen/fsconfig, strict option checks).
    pub entry: &'static fscore::mountapi::TypeEntry,
    pub mount: Option<MountFn>,
    pub umount: Option<UmountFn>,
    pub remount: Option<RemountFn>,
    pub reconf: Option<ReconfFn>,
    /// A loadable module's type: `mount_module` builds the superblock through it.
    pub module: Option<Arc<dyn fscore::FsType>>,
}

struct Slot {
    def: FsTypeDef,
    /// `TypeRef`s alive (a lookup in progress or a mounted volume).
    pins: AtomicU32,
}

static TYPES: Mutex<Vec<Arc<Slot>>> = Mutex::new(Vec::new());

/// A pinned type. The pin is released on drop.
pub struct TypeRef(Arc<Slot>);

impl TypeRef {
    pub fn def(&self) -> &FsTypeDef { &self.0.def }
    pub fn name(&self) -> &'static str { self.0.def.name }
}
impl Clone for TypeRef {
    fn clone(&self) -> TypeRef { self.0.pins.fetch_add(1, Ordering::AcqRel); TypeRef(self.0.clone()) }
}
impl Drop for TypeRef {
    fn drop(&mut self) { self.0.pins.fetch_sub(1, Ordering::AcqRel); }
}

/// Register a type; EEXIST (-17) when the name is taken.
pub fn register(def: FsTypeDef) -> Result<(), isize> {
    let mut g = TYPES.lock();
    if g.iter().any(|s| s.def.name == def.name) { return Err(-17); }
    g.push(Arc::new(Slot { def, pins: AtomicU32::new(0) }));
    Ok(())
}

/// Remove a type; EBUSY (-16) while a lookup or a mounted volume holds it, ENOENT (-2) if unknown.
pub fn unregister(name: &str) -> Result<(), isize> {
    let mut g = TYPES.lock();
    let i = g.iter().position(|s| s.def.name == name).ok_or(-2isize)?;
    if g[i].pins.load(Ordering::Acquire) != 0 { return Err(-16); }
    g.remove(i);
    Ok(())
}

/// True while a lookup or a mounted volume holds the type (a module type must not unload then).
pub fn is_pinned(name: &str) -> bool {
    TYPES.lock().iter().find(|s| s.def.name == name).map_or(false, |s| s.pins.load(Ordering::Acquire) != 0)
}

/// Look a type up by name (`fuse.<subtype>` is the `fuse` type) and pin it.
pub fn get(name: &str) -> Option<TypeRef> {
    let base = if name.starts_with("fuse.") { "fuse" } else { name };
    let g = TYPES.lock();
    let s = g.iter().find(|s| s.def.name == base)?;
    s.pins.fetch_add(1, Ordering::AcqRel);
    Some(TypeRef(s.clone()))
}

/// `get`, and on a miss for a type that has an `fs` alias, load its module and retry once (lane fsautoload).
/// Call only after the caller's mount capability check: the load is requested on behalf of that caller.
/// ENODEV stays the caller's answer when nothing loads (unknown name, no alias, blacklisted, kmod=0).
pub fn get_or_load(name: &str) -> Option<TypeRef> {
    if let Some(t) = get(name) { return Some(t); }
    let base = if name.starts_with("fuse.") { "fuse" } else { name };
    // A concurrent rmmod can drop the module between our load and the pin (the type is unpinned until `get`
    // succeeds): reload a few times instead of failing with ENODEV while the module is autoloadable.
    for _ in 0..8 {
        if !crate::kmod::autoload::fs_hook(base) { return None; }
        if let Some(t) = get(name) { return Some(t); }
    }
    None
}

/// Visit every registered type (registration order).
pub fn for_each(f: &mut dyn FnMut(&FsTypeDef)) {
    let v: Vec<Arc<Slot>> = TYPES.lock().clone();
    for s in v.iter() { f(&s.def); }
}

/// `/proc/filesystems` in the Linux format: `nodev\t<name>\n` or `\t<name>\n`.
pub fn proc_filesystems() -> alloc::string::String {
    let mut s = alloc::string::String::new();
    for_each(&mut |d| {
        if d.flags & HIDDEN != 0 { return; }
        if d.flags & NODEV != 0 { s.push_str("nodev"); }
        s.push('\t');
        s.push_str(d.name);
        s.push('\n');
    });
    s
}

#[no_mangle]
pub extern "C" fn arch_fs_report(buf: *mut u8, cap: usize) -> usize {
    if buf.is_null() || cap == 0 { return 0; }
    let s = proc_filesystems();
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, n); }
    n
}

/// A `mountapi` entry for `name` (built-in tables).
fn entry(name: &str) -> &'static fscore::mountapi::TypeEntry {
    fscore::mountapi::builtin(name).expect("fstype: no mountapi table")
}

fn def(name: &'static str, flags: u32, mount: Option<MountFn>, umount: Option<UmountFn>, remount: Option<RemountFn>) -> FsTypeDef {
    FsTypeDef { name, flags, entry: entry(name), mount, umount, remount, reconf: None, module: None }
}

/// Register the built-in types. Called once at boot, before the first mount.
pub fn init() {
    use crate::syscall as sc;
    // Order = the order umount(2) tries the types (memfs, fuse, xfs, f2fs) and /proc/filesystems lists them.
    let mut tmpfs = def("tmpfs", NODEV, Some(sc::mount_tmpfs), Some(sc::umount_tmpfs), Some(sc::remount_tmpfs));
    tmpfs.reconf = Some(sc::reconf_tmpfs);
    let _ = register(tmpfs);
    #[cfg(feature = "drv-fuse-fs")]
    let _ = register(def("fuse", NODEV, Some(sc::mount_fuse), Some(sc::umount_fuse), None));
    let _ = register(def("fuseblk", HIDDEN, None, None, None));
    #[cfg(feature = "drv-xfs-fs")]
    let _ = register(def("xfs", 0, Some(sc::mount_xfs), Some(umount_serve), None));
    let _ = register(def("f2fs", 0, Some(sc::mount_f2fs), Some(sc::umount_f2fs), Some(sc::remount_f2fs)));
    for n in ["proc", "sysfs", "devtmpfs", "devpts", "mqueue", "cgroup2"] {
        // Alias-mounted trees: do_mount's alias path serves them; listed here for /proc/filesystems and fsopen.
        let _ = register(def(n, NODEV, None, None, None));
    }
    #[cfg(feature = "drv-overlay-fs")]
    let _ = register(def("overlay", NODEV, Some(sc::mount_overlay), Some(sc::umount_overlay), None));
}

// ── generic Serve mount ──────────────────────────────────────────────────────────────────────

struct ServeMnt {
    port: u32,
    mp: &'static str,
    dev: Option<usize>,
    fenced: bool,
    serve: Arc<fscore::serve::Serve>,
    /// Keeps the type pinned while the volume is mounted.
    _ty: TypeRef,
}

static MOUNTS: Mutex<Vec<Arc<ServeMnt>>> = Mutex::new(Vec::new());
/// Lazily unmounted (MNT_DETACH) Serve mounts: gone from the path tree and /proc/mounts, alive (port, server, device fence,
/// type/module pin) until the last open file and mapping goes. The page-cache key range is saved at detach time.
static DETACHED: Mutex<Vec<(Arc<ServeMnt>, Option<(u64, u64)>)>> = Mutex::new(Vec::new());
static DETACHED_N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// True when a Serve-mounted volume sits on block-device entry `dev`.
pub fn dev_mounted(dev: usize) -> bool {
    MOUNTS.lock().iter().any(|m| m.dev == Some(dev)) || DETACHED.lock().iter().any(|m| m.0.dev == Some(dev)) || FINALIZING.lock().contains(&dev)
}
/// Devices whose mount left MOUNTS/DETACHED but whose server still syncs and holds the fence. Lock order: MOUNTS -> DETACHED -> FINALIZING.
static FINALIZING: Mutex<Vec<usize>> = Mutex::new(Vec::new());
fn finalizing_end(dev: Option<usize>) {
    if let Some(d) = dev { let mut f = FINALIZING.lock(); if let Some(i) = f.iter().position(|x| *x == d) { f.remove(i); } }
}

/// Final teardown of a Serve mount: server shutdown (sync), pages dropped, port closed, fence lifted. Dropping the
/// `ServeMnt` afterwards releases the type (module) pin.
fn serve_finalize(m: &ServeMnt, range: Option<(u64, u64)>) {
    fscore::fast::detach(m.port);
    fscore::serve::unregister(m.port);
    m.serve.shutdown();
    if let Some((lo, hi)) = range { mm::pagecache::drop_range(lo, hi); }
    ipc::port::close(m.port);
    if m.fenced { if let Some(d) = m.dev { drivers::blkdev::unfence(d); } }
}

/// Set by the paths that cannot sleep (munmap / exec teardown under the address-space spin, fast-path close); the
/// reaper task (or the next sleepable `reap_detached`) does the actual teardown.
static REAP_PENDING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static REAP_WQ: sched::ksync::KWaitQueue = sched::ksync::KWaitQueue::new();
static REAPER_STARTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Ask for a deferred `reap_detached` from a context that must not sleep.
pub(crate) fn kick_reap() {
    if DETACHED_N.load(Ordering::Relaxed) != 0 || kmod_fs::adapter::deferred_pending() != 0 {
        REAP_PENDING.store(true, Ordering::Release);
        REAP_WQ.wake_one();
    }
}

fn reaper() -> ! {
    extern "C" {
        fn arch_interrupt_save() -> usize;
        fn arch_interrupt_restore(flags: usize);
    }
    loop {
        REAP_WQ.wait_event(|| REAP_PENDING.load(Ordering::Acquire));
        if REAP_PENDING.swap(false, Ordering::AcqRel) {
            let f = unsafe { arch_interrupt_save() };
            reap_detached();
            unsafe { arch_interrupt_restore(f) };
            kmod_fs::adapter::reap_deferred();
        }
    }
}

pub(crate) fn start_reaper() {
    if REAPER_STARTED.swap(true, Ordering::AcqRel) { return; }
    fscore::serve::set_release_hook(kick_reap);
    if sched::spawn(reaper, 0).map(|p| sched::set_comm(p, b"serve-reap")).is_none() {
        REAPER_STARTED.store(false, Ordering::Release);
    }
}

/// Finish the detached mounts whose last open file and mapping are gone. Sleeps (sync, port close): sleepable callers only.
pub(crate) fn reap_detached() {
    if DETACHED_N.load(Ordering::Relaxed) == 0 { return; }
    let done: Vec<(Arc<ServeMnt>, Option<(u64, u64)>)> = {
        let mut g = DETACHED.lock();
        let mut out = Vec::new();
        let mut fin = FINALIZING.lock();
        g.retain(|m| if m.0.serve.open_files() == 0 && !crate::syscall::mmap_files_on_port(m.0.port) {
            if let Some(d) = m.0.dev { fin.push(d); }
            out.push(m.clone()); false } else { true });
        DETACHED_N.store(g.len(), Ordering::Relaxed);
        out
    };
    for (m, r) in done { serve_finalize(&m, r); finalizing_end(m.dev); }
}

fn serve_dispatch(msg: &ipc::Message, caller: u32, port: u32) -> ipc::Message {
    let r = match fscore::serve::get(port) {
        Some(sv) => sv.handle(&vfs_server::FSCORE_HOST, msg, caller),
        None => { let mut m = ipc::Message::empty(); m.data[0..8].copy_from_slice(&((-5i64) as u64).to_le_bytes()); m }
    };
    reap_detached();
    r
}

/// Fast path of every Serve mount: reads go to the file system's `read_user` (page cache in the
/// kernel; a hit never reaches the type's code). Read-only types keep the default EBADF pwrite.
/// `map`: demand-paged mmap allowed. `remote`: a REMOTE file system (FUSE) answers from a daemon: reads/writes go through
/// its own `read_file`/`write_file` with the caller's credentials, a mapping keeps an open handle of its own (a page fault
/// sleeps for the daemon) and an executable image is not demand-paged.
struct ServeFast { map: bool, remote: bool }
static SERVE_FAST: ServeFast = ServeFast { map: true, remote: false };
static SERVE_FAST_REMOTE: ServeFast = ServeFast { map: true, remote: true };

impl fscore::fast::FastFs for ServeFast {
    fn pread(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, pid: u32) -> Option<isize> {
        if self.remote { return Some(Self::remote_pread(port, file_id, dst, len, pos, pid)); }
        Some(Self::read_fid(port, file_id, dst, len, pos, pid))
    }
    fn ino_of(&self, port: u32, file_id: u64) -> Option<u64> {
        match fscore::serve::get(port)?.file(file_id) { Some((ino, false)) => Some(ino), _ => None }
    }
    fn real_target(&self, port: u32, file_id: u64, shared: bool) -> Option<Result<Option<fscore::stack::RealTarget>, isize>> {
        let sv = fscore::serve::get(port)?;
        if sv.info.name != "overlay" { return None; }
        // A layer with no redirect target (legacy tmpfs, no fscore inode): a shared write cannot be redirected and must not be silently lost.
        Some(match sv.map_target(file_id, shared) {
            Ok(None) if shared => Err(-19),
            r => r.map_err(|e| e.neg() as isize),
        })
    }
    fn fault_page(&self, port: u32, ino: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        match fscore::serve::get(port) { Some(sv) => sv.read_at(ino, pos, dst, len), None => -9 }
    }
    fn exec_read(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        if self.remote {
            // A mapping's page fault (FUSE module, =m): a DIRECT_IO file still fills the page cache (read_fault).
            let Some(sv) = fscore::serve::get(port) else { return -9 };
            let Some((ino, false, fh, ..)) = sv.file_info(file_id) else { return -9 };
            let cx = Self::remote_cx(sched::current_pid() as u32);
            return match sv.fs.read_fault(fscore::Ino(ino), fh, pos, dst, len, &cx) { Ok(n) => n as isize, Err(e) => e.neg() as isize };
        }
        Self::read_fid(port, file_id, dst, len, pos, sched::current_pid() as u32)
    }
    fn can_map(&self) -> bool { self.map }
    fn can_exec(&self) -> bool { self.map && !self.remote }
    fn remote(&self) -> bool { self.remote }
    fn hold_open(&self, port: u32, file_id: u64, flags: u32, pid: u32) -> Option<u64> {
        if !self.remote { return None; }
        fscore::serve::get(port)?.dup_file(file_id, flags, &Self::remote_cx(pid))
    }
    fn open_flags(&self, port: u32, file_id: u64) -> u32 { fscore::serve::get(port).map_or(0, |sv| sv.file_oflags(file_id)) }
    fn fsync_file(&self, port: u32, file_id: u64, datasync: bool) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        match sv.file_info(file_id) {
            Some((ino, false, fh, ..)) => match sv.fs.fsync(fscore::Ino(ino), fh, datasync) { Ok(()) => 0, Err(e) => e.neg() as isize },
            _ => -9,
        }
    }
    fn flush_file(&self, port: u32, file_id: u64) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        match sv.file_info(file_id) {
            Some((ino, false, fh, ..)) => match sv.fs.flush(fscore::Ino(ino), fh) { Ok(()) => 0, Err(e) => e.neg() as isize },
            _ => -9,
        }
    }
    fn close(&self, port: u32, file_id: u64) {
        if let Some(sv) = fscore::serve::get(port) { sv.close(file_id); } // Serve::close runs the release hook (kick_reap)
    }
    // A writable type writes through `Serve::pwrite_fid` (the message handler's sequence: chattr gate, setid kill, O_APPEND); read-only keeps EBADF.
    // A REMOTE one (FUSE) writes through the file system's `write_file` with the caller's credentials, as the built-in FUSE backend did.
    fn pwrite(&self, port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool, pid: u32) -> Option<isize> {
        if self.remote { return Some(Self::remote_pwrite(port, file_id, src, len, pos, append, pid)); }
        match fscore::serve::get(port) {
            Some(sv) if !sv.info.features.has(fscore::FsFeatures::RDONLY) => {
                // `serve.fastw` (on by default): the Serve write path without the message round trip; None = message path.
                sv.pwrite_fid(pid, &vfs_server::cred_of(pid), file_id, src, len, pos, append, sched::monotonic_ns())
            }
            _ => Some(-9),
        }
    }
}

impl ServeFast {
    fn remote_cx(pid: u32) -> fscore::Cx { let c = vfs_server::cred_of(pid); fscore::Cx { pid, fsuid: c.euid, fsgid: c.egid, ..fscore::Cx::default() } }

    /// pread(2) on a REMOTE file system: `read_file` (its own page cache and readahead) on the open handle.
    fn remote_pread(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, pid: u32) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        let Some((ino, dir, fh, ..)) = sv.file_info(file_id) else { return -9 };
        if dir { return -21; }
        match sv.fs.read_file(fscore::Ino(ino), fh, pos, dst, len, &Self::remote_cx(pid)) { Ok(n) => n as isize, Err(e) => e.neg() as isize }
    }

    /// pwrite(2) on a REMOTE file system: set-id bits dropped first, O_APPEND through `append_write`, then `write_file`.
    fn remote_pwrite(port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool, pid: u32) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        if sv.is_ro() { return -30; }
        let Some((ino, dir, fh, _, flags)) = sv.file_info(file_id) else { return -9 };
        if dir { return -21; }
        if flags & 3 == 0 { return -9; }
        let cx = Self::remote_cx(pid);
        if len > 0 {
            if let Err(e) = sv.kill_priv_at_w(ino, &vfs_server::cred_of(pid), &cx, sched::monotonic_ns(), append || flags & 0o2000 != 0, pos) { return e.neg() as isize; }
        }
        let r = if append { sv.append_write(ino, fh, src, len, &cx).map(|x| x.0) }
                else { sv.fs.write_file(fscore::Ino(ino), fh, pos, src, len, &cx) };
        sv.drop_inode(ino);
        match r { Ok(n) => n as isize, Err(e) => e.neg() as isize }
    }

    fn read_fid(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, pid: u32) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        match sv.file(file_id) {
            Some((_, true)) => -21, // EISDIR
            Some((ino, false)) => {
                // Handle reads (synth trees) see the reader; every other filesystem ignores the context.
                let cx = if sv.info.features.has(fscore::FsFeatures::HANDLE_READ) { Self::remote_cx(pid) } else { fscore::Cx::default() };
                sv.read_fid(file_id, ino, pos, dst, len, &cx)
            }
            None => -9, // EBADF
        }
    }
}

/// Mount a Serve-based file system. `build(port)` produces the superblock object (the type's
/// `get_tree`); the mount's port is owned by the kernel (pid 0). `fence` raises the block-layer
/// write fence on `dev` for the lifetime of the mount. Returns the port, or a negative errno.
pub fn serve_mount(
    ty: &TypeRef, dev: Option<usize>, mp: &'static str, ro: bool, fence: bool,
    build: impl FnOnce(u32) -> Result<Arc<dyn fscore::Fs>, i32>,
) -> Result<u32, i32> {
    let devstr: &'static str = match dev { Some(d) => drivers::blkdev::dev_path(d), None => "none" };
    if let Some(d) = dev {
        if dev_mounted(d) { return Err(-16); } // EBUSY
        vfs_server::pin_mounting(devstr);
    }
    let r = serve_mount_pinned(ty, dev, devstr, mp, ro, fence, build);
    if dev.is_some() { vfs_server::unpin_mounting(devstr); }
    r
}

fn serve_mount_pinned(
    ty: &TypeRef, dev: Option<usize>, devstr: &'static str, mp: &'static str, ro: bool, fence: bool,
    build: impl FnOnce(u32) -> Result<Arc<dyn fscore::Fs>, i32>,
) -> Result<u32, i32> {
    let port = ipc::port::create(0).ok_or(-12)?; // ENOMEM
    let fs = match build(port) {
        Ok(f) => f,
        Err(e) => { ipc::port::close(port); return Err(e); }
    };
    let remote = fs.info().features.has(fscore::FsFeatures::REMOTE);
    let fs_for_bind = fs.clone();
    let sv = fscore::serve::Serve::new(fs, mp);
    fs_for_bind.bind_serve(Arc::downgrade(&sv) as alloc::sync::Weak<dyn core::any::Any + Send + Sync>);
    // xfs: the port handler is plain `Serve::handle`, so the VFS may open/stat/close without a message (knob `xfs.direct=0` = old path).
    // serve.fastw=0: pwrite/fstat of this mount's files take the message path again (A/B knob).
    if !remote && !crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "serve.fastw=0") { sv.set_fastw(true); }
    if ty.name() == "xfs" && !crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "xfs.direct=0") { sv.set_direct(true); }
    fscore::serve::register(port, sv.clone());
    // The fence goes up before the port is reachable: from here on nobody else can write the device.
    let fenced = fence && dev.is_some();
    if fenced { drivers::blkdev::fence_ro(dev.unwrap()); }
    MOUNTS.lock().push(Arc::new(ServeMnt { port, mp, dev, fenced, serve: sv, _ty: ty.clone() }));
    ipc::port::register_kernel_handler(port, serve_dispatch);
    vfs_server::register_mount(mp, port, devstr, ty.name());
    if ro { vfs_server::set_mount_rdonly_by_port(port, true); }
    if let Some(sb) = vfs_server::mount_sb_by_port(port) { fscore::fast::attach(port, sb, if remote { &SERVE_FAST_REMOTE } else { &SERVE_FAST }); }
    if remote { start_remote_flusher(); }
    Ok(port)
}

/// Write-back of REMOTE file systems (FUSE): the dirty pages of shared mappings and of writeback-cache files go to
/// the daemon every few seconds (Linux's periodic flusher), and the open handles that unmapped files kept alive
/// are released here (munmap cannot sleep for the daemon). Runs with interrupts masked like a syscall.
fn remote_flusher() -> ! {
    extern "C" {
        fn arch_interrupt_save() -> usize;
        fn arch_interrupt_restore(flags: usize);
    }
    let mut next_sync = sched::monotonic_ns() + 5_000_000_000;
    let mut was_dirty = false;
    loop {
        sched::kthread::msleep(100);
        let f = unsafe { arch_interrupt_save() };
        crate::syscall::drain_map_holds();
        // Every 5 s; only dirty pages that were already dirty at the previous round (Linux writes pages older than
        // dirty_expire, not each one at once: a writeback-cache file's data waits for its close / fsync / this age).
        if sched::monotonic_ns() >= next_sync {
            next_sync = sched::monotonic_ns() + 5_000_000_000;
            let dirty = mm::pagecache::dirty_pages() != 0;
            if dirty && was_dirty {
                let mounts: Vec<Arc<fscore::serve::Serve>> = fscore::serve::all().into_iter()
                    .filter(|sv| sv.info.features.has(fscore::FsFeatures::REMOTE)).collect();
                for sv in mounts { let _ = sv.fs.sync_fs(false); }
            }
            was_dirty = dirty;
        }
        unsafe { arch_interrupt_restore(f) };
    }
}

/// Start the write-back task of REMOTE file systems (first remote mount).
pub fn start_remote_flusher() {
    static STARTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, Ordering::AcqRel) { return; }
    if sched::spawn(remote_flusher, 0).map(|p| sched::set_comm(p, b"fuse-flush")).is_none() {
        STARTED.store(false, Ordering::Release);
    }
}

/// Unmount the Serve mount at `mp`; false when none is mounted there.
pub fn serve_unmount(mp: &str) -> bool {
    let m = {
        let mut g = MOUNTS.lock();
        match g.iter().position(|m| m.mp == mp) {
            Some(i) => { let m = g.remove(i); if let Some(d) = m.dev { FINALIZING.lock().push(d); } m }
            None => return false,
        }
    };
    fscore::serve::unregister(m.port);
    m.serve.shutdown();
    if let Some((lo, hi)) = fscore::fast::key_range_of_port(m.port) { mm::pagecache::drop_range(lo, hi); }
    vfs_server::unregister_mount(mp);
    ipc::port::close(m.port);
    if m.fenced { if let Some(d) = m.dev { drivers::blkdev::unfence(d); } }
    finalizing_end(m.dev);
    true
}

/// `UmountFn` of every Serve-based type. A mount with an open file, a mapping or a task's cwd inside is EBUSY (FUSE and
/// xfs; overlay keeps its own rule) unless MNT_FORCE/MNT_DETACH; MNT_DETACH removes the mount from the path tree now and
/// keeps the server, device fence and type pin until the last reference drops (`reap_detached`).
pub fn umount_serve(target: &str, flags: usize) -> Option<isize> {
    let (force, detach) = (flags & 1 != 0, flags & 2 != 0);
    let check = !force && !detach;
    let mut held = false;
    if check || detach {
        crate::syscall::drain_map_holds();
        let found = MOUNTS.lock().iter().find(|m| m.mp == target).map(|m| (m._ty.name(), m.serve.open_files() > 0 || crate::syscall::mmap_files_on_port(m.port)));
        if let Some((name, open)) = found {
            held = open && name != "overlay" && name != "fuse"; // FUSE tears down at once (its daemon owns the handles)
            if check && name != "overlay" && (open || (name != "fuse" && sched::any_cwd_under_ns(target.as_bytes(), sched::current_mntns()))) { return Some(-16); }
        }
    }
    if detach && !force && held {
        let range;
        {
            // Move MOUNTS -> DETACHED under one MOUNTS lock (dev_mounted takes MOUNTS then DETACHED): the device never looks free.
            let mut g = MOUNTS.lock();
            let m = match g.iter().position(|m| m.mp == target) { Some(i) => g.remove(i), None => return None };
            range = fscore::fast::key_range_of_port(m.port);
            let mut d = DETACHED.lock();
            d.push((m, range));
            DETACHED_N.store(d.len(), Ordering::Relaxed);
        }
        // Path and /proc/mounts gone, but the fast-path table keeps serving open files and mappings until the final teardown.
        vfs_server::unregister_mount_keep_fast(target);
        start_reaper();
        vfs::set_mount_noexec(target.trim_end_matches('/'), false);
        if target != "/" { vfs::inotify_unmounted(target.as_bytes()); }
        reap_detached(); // the last file may have closed in the meantime
        kmod_fs::adapter::reap_deferred();
        return Some(0);
    }
    if serve_unmount(target) {
        vfs::set_mount_noexec(target.trim_end_matches('/'), false);
        if target != "/" { vfs::inotify_unmounted(target.as_bytes()); }
        kmod_fs::adapter::reap_deferred(); // a module callback may have held the last reference (U7)
        Some(0)
    } else { None }
}
