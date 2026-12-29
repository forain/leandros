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
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

use crate::syscall::MountCall;
use vfs_server as vfs;

/// Not backed by a block device: listed `nodev` in /proc/filesystems.
pub const NODEV: u32 = 1;

/// mount(2) of this type (the caller resolved the type; `c` has the decoded arguments).
pub type MountFn = fn(&MountCall<'_>) -> isize;
/// umount(2) of the mount `e` at `target`, the one the caller has looked at: another one there stays. None = it is not of this
/// type, or it is gone.
pub type UmountFn = fn(target: &str, e: &vfs::MountEntry, umount_flags: usize) -> Option<isize>;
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
    /// Its module is being unloaded: lookups no longer find the type. Changed under the lock of `TYPES`.
    sealed: AtomicBool,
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
    g.push(Arc::new(Slot { def, pins: AtomicU32::new(0), sealed: AtomicBool::new(false) }));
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

/// Hide a type from lookups before its module goes, so that nothing pins it from here on. False while something holds it.
pub fn seal(name: &str) -> bool {
    let g = TYPES.lock();
    let Some(s) = g.iter().find(|s| s.def.name == name) else { return true };
    if s.pins.load(Ordering::Acquire) != 0 { return false; }
    s.sealed.store(true, Ordering::Release);
    true
}

/// The unload was refused: lookups find the type again.
pub fn unseal(name: &str) {
    if let Some(s) = TYPES.lock().iter().find(|s| s.def.name == name) { s.sealed.store(false, Ordering::Release); }
}

/// The type of `fuse.<subtype>` and `fuseblk.<subtype>` is the part before the dot.
fn base_name(name: &str) -> &str {
    match name.split_once('.') { Some((b @ ("fuse" | "fuseblk"), _)) => b, _ => name }
}

/// Look a type up by name (without its subtype) and pin it.
pub fn get(name: &str) -> Option<TypeRef> {
    let base = base_name(name);
    let g = TYPES.lock();
    let s = g.iter().find(|s| s.def.name == base && !s.sealed.load(Ordering::Acquire))?;
    s.pins.fetch_add(1, Ordering::AcqRel);
    Some(TypeRef(s.clone()))
}

/// `get`, and on a miss for a type that has an `fs` alias, load its module and retry once (lane fsautoload).
/// Call only after the caller's mount capability check: the load is requested on behalf of that caller.
/// ENODEV stays the caller's answer when nothing loads (unknown name, no alias, blacklisted, kmod=0).
pub fn get_or_load(name: &str) -> Option<TypeRef> {
    if let Some(t) = get(name) { return Some(t); }
    let base = base_name(name);
    // A concurrent rmmod can drop the module between our load and the pin (the type is unpinned until `get`
    // succeeds): reload a few times instead of failing with ENODEV while the module is autoloadable.
    // modprobe can also succeed without the type (a blacklisted alias, an `install` line): it is asked once.
    for _ in 0..if crate::kmod::helper::on() { 1 } else { 8 } {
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
    let _ = register(def("fuse", NODEV, Some(sc::mount_fuse), Some(sc::umount_fuse), Some(sc::remount_fuse)));
    // FUSE on a block device, which the mount claims; umount(2) goes through `fuse`. The module registers its own.
    #[cfg(feature = "drv-fuse-fs")]
    let _ = register(def("fuseblk", 0, Some(sc::mount_fuse), None, Some(sc::remount_fuse)));
    #[cfg(feature = "drv-xfs-fs")]
    let _ = register(def("xfs", 0, Some(sc::mount_xfs), Some(umount_serve), Some(remount_serve)));
    // FAT12/16/32 and exFAT, read-only (lane fatread): both types are served by `fat-server` through the module-style mount.
    #[cfg(feature = "drv-fat-fs")]
    {
        let _ = register(def("vfat", 0, Some(sc::mount_vfat), Some(umount_serve), Some(remount_serve)));
        let _ = register(def("exfat", 0, Some(sc::mount_exfat), Some(umount_serve), Some(remount_serve)));
    }
    // ext4, ext3 and ext2, read-only: one server, mounted like the FAT types.
    #[cfg(feature = "drv-ext4-fs")]
    for n in ["ext4", "ext3", "ext2"] {
        let _ = register(def(n, 0, Some(sc::mount_ext), Some(umount_serve), Some(remount_serve)));
    }
    #[cfg(feature = "drv-nfs-fs")]
    {
        let _ = register(def("nfs", NODEV, Some(sc::mount_nfs), Some(umount_serve), Some(remount_serve)));
        let _ = register(def("nfs4", NODEV, Some(sc::mount_nfs4), Some(umount_serve), Some(remount_serve)));
    }
    #[cfg(feature = "drv-f2fs-fs")]
    let _ = register(def("f2fs", 0, Some(sc::mount_f2fs), Some(sc::umount_f2fs), Some(sc::remount_f2fs)));
    for n in ["proc", "sysfs", "devtmpfs", "devpts", "mqueue", "cgroup2"] {
        // Alias-mounted trees: do_mount's alias path serves them; listed here for /proc/filesystems and fsopen.
        let _ = register(def(n, NODEV, None, None, None));
    }
    #[cfg(feature = "drv-overlay-fs")]
    let _ = register(def("overlay", NODEV, Some(sc::mount_overlay), Some(sc::umount_overlay), Some(remount_serve)));
}

// ── generic Serve mount ──────────────────────────────────────────────────────────────────────

struct ServeMnt {
    port: u32,
    dev: Option<usize>,
    fenced: bool,
    serve: Arc<fscore::serve::Serve>,
    /// The mount is marked in `fscore::detach` as "being finished" until this is dropped: sync(2) waits for that, and a reboot when it
    /// has a device. The number of the mark, 0: none.
    ending: core::sync::atomic::AtomicU64,
    /// Keeps the type pinned while the volume is mounted.
    _ty: TypeRef,
}
impl ServeMnt {
    fn who(&self) -> fscore::detach::Who { fscore::detach::Who::of(self.dev, self.port, is_remote(&self.serve)) }
    /// The mount leaves the lists. Called under the lock of the list it leaves, so that the device never looks free.
    fn ending(&self) {
        if self.ending.load(Ordering::Acquire) != 0 { return; }
        let nr = fscore::detach::finalizing_begin(self.who());
        if self.ending.compare_exchange(0, nr, Ordering::AcqRel, Ordering::Acquire).is_err() { fscore::detach::finalizing_end(nr); }
    }
}
impl Drop for ServeMnt {
    fn drop(&mut self) { let nr = *self.ending.get_mut(); if nr != 0 { fscore::detach::finalizing_end(nr); } }
}

static MOUNTS: Mutex<Vec<Arc<ServeMnt>>> = Mutex::new(Vec::new());
/// Is the server a process (FUSE)?
fn is_remote(sv: &fscore::serve::Serve) -> bool { sv.info.features.has(fscore::FsFeatures::REMOTE) }

/// A lazily unmounted (MNT_DETACH) Serve mount in the `fscore::detach` registry: gone from the path tree and
/// /proc/mounts, alive (port, server, device fence, type/module pin) until the last open file and mapping goes. The
/// page-cache key range is saved at detach time.
struct ServeDetached(Arc<ServeMnt>, Option<(u64, u64)>);
impl fscore::detach::Detached for ServeDetached {
    fn port(&self) -> u32 { self.0.port }
    fn dev(&self) -> Option<usize> { self.0.dev }
    fn busy(&self) -> bool {
        self.0.serve.syncing() || self.in_use()
    }
    fn in_use(&self) -> bool {
        // A teardown that has begun and was handed over ends whoever opened a file in its last moment, as it does when it is not
        // interrupted: sync(2) waits for it.
        self.0.ending.load(Ordering::Acquire) == 0 && (self.0.serve.open_files() != 0 || crate::syscall::mmap_files_on_port(self.0.port))
    }
    fn by_last_user(&self) -> bool { !is_remote(&self.0.serve) }
    fn finalize(self: Arc<Self>) {
        let apart = if is_remote(&self.0.serve) { Apart::new() } else { None };
        if is_remote(&self.0.serve) && apart.is_none() { fscore::detach::register(self); return crate::fsdetach::retry_reap(); }
        // A file opened just now keeps the mount after all.
        if self.0.ending.load(Ordering::Acquire) == 0 && !self.0.serve.shut_unless(|| crate::syscall::mmap_files_on_port(self.0.port)) {
            fscore::detach::register(self);
            return crate::fsdetach::kick_reap();
        }
        // What is written may wait for the daemon: not in the task that reaps for everybody.
        let Some(apart) = apart else { return self.finish() };
        self.0.ending();
        apart.run(move || { self.finish(); kmod_fs::adapter::reap_deferred(); });
    }
}
impl ServeDetached {
    fn finish_apart(self: Arc<Self>) { unmount_apart(move || { self.finish(); kmod_fs::adapter::reap_deferred(); }); }
    fn finish(self: Arc<Self>) { if !serve_finalize(&self.0, self.1) { self.hand_over(); } }
    /// The caller is being killed while others are still inside the mount: the rest is the reaper's, as after MNT_DETACH.
    /// The device stays fenced and marked until it is through. Allocates nothing of its own.
    fn hand_over(self: Arc<Self>) {
        self.0.ending();
        fscore::detach::register(self);
        crate::fsdetach::kick_reap();
    }
}

/// True when a Serve-mounted volume or a `fuseblk` mount sits on block-device entry `dev`. Lock order: MOUNTS -> detach registry -> finalizing.
pub fn dev_mounted(dev: usize) -> bool {
    #[cfg(feature = "drv-fuse-fs")]
    if fuse_server::dev_mounted(dev) { return true; }
    MOUNTS.lock().iter().any(|m| m.dev == Some(dev)) || fscore::detach::dev_busy(dev)
}

/// [`dev_mounted`] with a file system of the kernel. Not with `fuseblk`: there the daemon looks after the device.
pub fn dev_mounted_here(dev: usize) -> bool {
    MOUNTS.lock().iter().any(|m| m.dev == Some(dev) && !is_remote(&m.serve)) || fscore::detach::dev_busy_here(dev)
}

/// A further mount and the end of a volume exclude each other: whether another mount shows the volume is decided and acted on
/// under this. Taken before `MOUNTS`.
static SHARE: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

/// May a mounted device of this type be mounted a second time? f2fs always (as when it is built in); the others with `fs.sharedmnt=1`
/// on the kernel command line, else that is EBUSY.
pub(crate) fn shares(name: &str) -> bool {
    name == "f2fs" || vfs::alias::is_volume(name) && crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "fs.sharedmnt=1")
}
/// Has the volume on `dev` a further mount?
fn shown_elsewhere(dev: Option<usize>) -> bool { dev.is_some_and(|d| vfs::alias::any_f2fs_mount_of(drivers::blkdev::dev_path(d).as_bytes())) }

/// A second mount of a device, at `ns_mp` (as the caller's namespace spells it): the mount point shows the volume that is mounted (Linux
/// `get_tree_bdev` takes the superblock that is there). None: the device is not mounted here, so mount it. EBUSY when that is of
/// another type, does not share, is about to end, or is read-only where this one is not (or the other way round).
pub(crate) fn mount_further(ty: &TypeRef, dev: usize, ns_mp: &[u8], fl: vfs_server::MountFlags) -> Option<Result<(), i32>> {
    let _finish = sched::ksync::MustFinish::new();
    let _one = SHARE.lock();
    let m = MOUNTS.lock().iter().find(|m| m.dev == Some(dev)).cloned()?;
    let busy = Some(Err(-16));
    if is_remote(&m.serve) || m._ty.name() != ty.name() || !shares(ty.name()) || ns_mp == b"/" { return busy; }
    // (A mount namespace of its own shows the instance it made, no other one.)
    if vfs::mnt::is_sb_path(ns_mp) { return busy; }
    let Some(e) = vfs::mounts().find(|e| e.port == m.port) else { return busy };
    if e.rdonly != fl.rdonly || ns_mp == e.prefix.as_bytes() { return busy; }
    // By a door of its own, not by the path of the first mount: neither shows what is mounted on the other.
    let Some(door) = vfs::open_door(m.port) else { return busy };
    let r = vfs::alias::add(ns_mp, door.as_bytes(), ty.name(), drivers::blkdev::dev_path(dev).as_bytes());
    match r {
        Ok(()) => { if !fl.nosuid { vfs::alias::set_suid(ns_mp, true); } vfs::door_ready(door.as_bytes()); }
        Err(_) => vfs::close_door(door.as_bytes()),
    }
    Some(r)
}

/// The first mount of the volume on `port`, at `mp`, goes, and a further one takes its place. None: there is no other.
/// Some(0): this mount is gone, the volume is not. EBUSY: something is mounted in it, or it is the root. ENOMEM: nothing happened.
fn leave_shared(mp: &str, port: u32, dev: usize) -> Option<isize> {
    use vfs::mnt::{MNT_NODEV, MNT_NOEXEC, MNT_NOSUID, MNT_RDONLY};
    let _finish = sched::ksync::MustFinish::new();
    let _one = SHARE.lock();
    if !MOUNTS.lock().iter().any(|m| m.port == port) { return None; }
    let device = drivers::blkdev::dev_path(dev).as_bytes();
    let mut others = vfs::alias::f2fs_mounts_of(device).into_iter().peekable();
    others.peek()?;
    if mp == "/" || vfs::mounts().any(|e| e.prefix != mp && vfs::alias::under(e.prefix.as_bytes(), mp.as_bytes())) || vfs::alias::any_mountpoint_below(mp.as_bytes()) { return Some(-16); }
    let ro = vfs::mounts().find(|e| e.port == port).is_some_and(|e| e.rdonly);
    let mut nomem = false;
    for to in others {
        // The volume's flags become those of the mount that takes over.
        let moved = vfs::alias::promote(mp.as_bytes(), device, &to, |new, had, suid| {
            // Read-only on this mount alone (a bind remount): the volume has no such state to take over.
            if had & MNT_RDONLY != 0 && !ro { return false; }
            let Ok(n) = core::str::from_utf8(new) else { return false };
            let n: &'static str = crate::syscall::mount_point_static(n);
            let fl = vfs_server::MountFlags { rdonly: ro, nosuid: !suid || had & MNT_NOSUID != 0, nodev: had & MNT_NODEV != 0, noexec: had & MNT_NOEXEC != 0 };
            if let Err(e) = vfs::rename_mount(mp, port, n, fl) { nomem |= e == -12; return false; }
            vfs::set_mount_atime_mode(port, had);
            true
        });
        if moved { return Some(0); }
    }
    // None took over: if one is still there, the volume stays.
    if shown_elsewhere(Some(dev)) { Some(if nomem { -12 } else { -16 }) } else { None }
}

/// Before the server is shut down and the page-cache range dropped: syncs and flusher rounds still running on the mount end,
/// and the dirty pages of a writable `Back` mount go to its server (the unmount of a mount that was never synced must not lose
/// them). Other mounts have their own handlers: no double flush.
///
/// False: the caller is being killed and somebody else's sync was still inside: nothing was written, so the server must not be
/// shut down. The teardown goes to the reaper ([`ServeDetached::hand_over`]).
#[must_use]
fn sync_before_shutdown(sv: &fscore::serve::Serve) -> bool {
    let Some(r) = sv.umount_sync() else { return false };
    if let Err(e) = r { crate::serial_print_str(&alloc::format!("[FS] {}@{}: sync at unmount failed: {:?}\n", sv.info.name, sv.pfx(), e)); }
    true
}

/// Final teardown of a Serve mount: server shutdown (sync), pages dropped, port closed, fence lifted. Dropping the
/// `ServeMnt` afterwards releases the type (module) pin. False: not done, see [`sync_before_shutdown`].
#[must_use]
fn serve_finalize(m: &ServeMnt, range: Option<(u64, u64)>) -> bool {
    fscore::fast::detach(m.port);
    fscore::serve::unregister(m.port);
    vfs_server::close_doors(m.port);
    if !sync_before_shutdown(&m.serve) { return false; }
    m.serve.shutdown();
    if let Some((lo, hi)) = range { mm::pagecache::drop_range(lo, hi); }
    ipc::port::close(m.port);
    if m.fenced { if let Some(d) = m.dev { drivers::blkdev::unfence(d); } }
    true
}

/// Finish the detached mounts nothing holds any more (every filesystem). Sleepable callers only.
pub(crate) fn reap_detached() { fscore::detach::reap(); crate::loopdisk::reap(); }

fn serve_dispatch(msg: &ipc::Message, caller: u32, port: u32) -> ipc::Message {
    let r = match fscore::serve::get(port) {
        Some(sv) => sv.handle(&vfs_server::FSCORE_HOST, msg, caller),
        None => fscore::serve::ended_reply(msg),
    };
    fscore::detach::kick(); // never finalize inline: dispatch may sit under a lock
    r
}

/// Fast path of every Serve mount: reads go to the file system's `read_user` (page cache in the
/// kernel; a hit never reaches the type's code). Read-only types keep the default EBADF pwrite.
/// `map`: demand-paged mmap allowed. `remote`: a REMOTE file system (FUSE) answers from a daemon: reads/writes go through
/// its own `read_file`/`write_file` with the caller's credentials, and a mapping or a running image keeps an open handle of its
/// own (a page fault sleeps for the daemon).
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
            let cx = remote_cx(sched::current_pid() as u32);
            return match sv.fs.read_fault(fscore::Ino(ino), fh, pos, dst, len, &cx) { Ok(n) => n as isize, Err(e) => e.neg() as isize };
        }
        Self::read_fid(port, file_id, dst, len, pos, sched::current_pid() as u32)
    }
    fn can_map(&self) -> bool { self.map }
    fn can_exec(&self) -> bool { self.map }
    fn remote(&self) -> bool { self.remote }
    fn hold_open(&self, port: u32, file_id: u64, flags: u32, pid: u32) -> Option<u64> {
        if !self.remote { return None; }
        fscore::serve::get(port)?.dup_file(file_id, flags, &remote_cx(pid))
    }
    fn open_flags(&self, port: u32, file_id: u64) -> u32 { fscore::serve::get(port).map_or(0, |sv| sv.file_oflags(file_id)) }
    fn fsync_file(&self, port: u32, file_id: u64, datasync: bool) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        match sv.file_info(file_id) {
            Some((_, false, ..)) => match sv.fsync_fid(file_id, datasync) { Ok(()) => 0, Err(e) => e.neg() as isize },
            _ => -9,
        }
    }
    // A file system that asks for it (`wants_page_mkwrite`) is called, sleeping, before a clean shared page becomes writable:
    // its blocks are allocated or reserved here and an error (ENOSPC) is the store's SIGBUS. Every other one is not asked.
    fn page_mkwrite_gate(&self, port: u32, _ino: u64, _pgoff: u64) -> u8 {
        // A remote one (FUSE) makes the store wait while the mount has its share of dirty pages.
        if self.remote { return if fscore::kstore::remote_store_asks(port) { 2 } else { 0 }; }
        match fscore::serve::get(port) {
            // Being torn down, like its page faults; or read-only (a mapping older than the remount): the store must not dirty
            // a page nobody will write. SIGBUS.
            None => 1,
            Some(sv) if sv.is_ro() => 1,
            Some(sv) => if sv.fs.wants_page_mkwrite() { 2 } else { 0 },
        }
    }
    fn page_mkwrite_sleep(&self, port: u32, ino: u64, pgoff: u64) -> isize {
        if self.remote { return fscore::kstore::remote_store(port); }
        let Some(sv) = fscore::serve::get(port) else { return -5 };
        let Some(_ch) = sv.changing() else { return -30 }; // a mapping that outlived the remount or the reboot's finalise
        match sv.fs.page_mkwrite(fscore::Ino(ino), pgoff, &fscore::Cx::root()) { Ok(()) => 0, Err(e) => e.neg() as isize }
    }
    fn map_direct(&self, port: u32, file_id: u64) {
        let Some(sv) = fscore::serve::get(port) else { return };
        if let Some((ino, false, ..)) = sv.file_info(file_id) { sv.fs.map_direct(fscore::Ino(ino)); }
    }
    fn flush_file(&self, port: u32, file_id: u64) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        match sv.file_info(file_id) {
            Some((ino, false, ..)) => { sv.fs.flush_pages(fscore::Ino(ino)); 0 }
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

/// What a remote file system is told of the caller `pid`.
pub(crate) fn remote_cx(pid: u32) -> fscore::Cx { let c = vfs_server::cred_of(pid); fscore::Cx { pid, fsuid: c.euid, fsgid: c.egid, ..fscore::Cx::default() } }

impl ServeFast {
    /// pread(2) on a REMOTE file system: `read_file` (its own page cache and readahead) on the open handle.
    fn remote_pread(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, pid: u32) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        let Some((ino, dir, fh, _, flags)) = sv.file_info(file_id) else { return -9 };
        if dir { return -21; }
        let r = if flags & 0o40000 != 0 { sv.fs.read_file_odirect(fscore::Ino(ino), fh, pos, dst, len, &remote_cx(pid)) }
                else { sv.fs.read_file(fscore::Ino(ino), fh, pos, dst, len, &remote_cx(pid)) };
        match r { Ok(n) => n as isize, Err(e) => e.neg() as isize }
    }

    /// pwrite(2) on a REMOTE file system: set-id bits dropped first, O_APPEND through `append_write`, then `write_file`.
    fn remote_pwrite(port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool, pid: u32) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        if sv.is_ro() { return -30; }
        let Some((ino, dir, fh, _, flags)) = sv.file_info(file_id) else { return -9 };
        if dir { return -21; }
        if flags & 3 == 0 { return -9; }
        let cx = remote_cx(pid);
        if len > 0 {
            if let Err(e) = sv.kill_priv_at_w(ino, &vfs_server::cred_of(pid), &cx, sched::monotonic_ns(), append || flags & 0o2000 != 0, pos) { return e.neg() as isize; }
        }
        let r = if append { sv.append_write(ino, fh, src, len, &cx).map(|x| x.0) }
                else if flags & 0o40000 != 0 { sv.fs.write_file_odirect(fscore::Ino(ino), fh, pos, src, len, &cx) }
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
                let cx = if sv.info.features.has(fscore::FsFeatures::HANDLE_READ) { remote_cx(pid) } else { fscore::Cx::default() };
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
    ty: &TypeRef, dev: Option<usize>, mp: &'static str, fl: vfs_server::MountFlags, fence: bool,
    build: impl FnOnce(u32) -> Result<Arc<dyn fscore::Fs>, i32>,
) -> Result<u32, i32> {
    serve_mount_ex(ty, dev, mp, fl, fence, |p| build(p).map(|fs| ServeBuilt { fs, ro: None, fence: None }))
}

/// What `build` of [`serve_mount_ex`] returns: the superblock object and, when the file system decides it only
/// while it builds (xfs: a read-write mount that passed its gate), the `ro` and `fence` values to use instead of the
/// caller's. `fence: Some(false)` = the file system owns the device's write fence itself (raised before it read the
/// volume, lifted by its own shutdown): the generic mount neither raises nor lifts one.
pub struct ServeBuilt { pub fs: Arc<dyn fscore::Fs>, pub ro: Option<bool>, pub fence: Option<bool> }

/// `serve_mount` with a `build` that can override `ro` and `fence` (see [`ServeBuilt`]).
pub fn serve_mount_ex(
    ty: &TypeRef, dev: Option<usize>, mp: &'static str, fl: vfs_server::MountFlags, fence: bool,
    build: impl FnOnce(u32) -> Result<ServeBuilt, i32>,
) -> Result<u32, i32> {
    let devstr: &'static str = match dev { Some(d) => drivers::blkdev::dev_path(d), None => "none" };
    if let Some(d) = dev {
        if dev_mounted(d) { return Err(-16); } // EBUSY
        vfs_server::pin_mounting(devstr);
    }
    let r = serve_mount_pinned(ty, dev, devstr, mp, fl, fence, build);
    if dev.is_some() { vfs_server::unpin_mounting(devstr); }
    r
}

/// Room for one entry in `MOUNTS`, kept for a mount that is being made.
struct Place;
/// How many there are. It grows only under the lock of `MOUNTS`, whose table always has room for that many more.
static PLACES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
impl Place {
    fn take() -> Result<Place, i32> {
        loop {
            let n = PLACES.load(Ordering::Relaxed) + 1;
            let _g = fscore::room::lock_room(&MOUNTS, n)?;
            if PLACES.load(Ordering::Relaxed) >= n { continue; } // others came first
            PLACES.fetch_add(1, Ordering::Relaxed);
            return Ok(Place);
        }
    }
}
impl Drop for Place { fn drop(&mut self) { PLACES.fetch_sub(1, Ordering::Relaxed); } }

fn serve_mount_pinned(
    ty: &TypeRef, dev: Option<usize>, devstr: &'static str, mp: &'static str, fl: vfs_server::MountFlags, fence: bool,
    build: impl FnOnce(u32) -> Result<ServeBuilt, i32>,
) -> Result<u32, i32> {
    // Places in both tables first: once the volume is open, nothing here is refused.
    let slot = vfs_server::mount_slot()?;
    let place = Place::take()?;
    let room = fscore::serve::Room::take()?;
    let port = ipc::port::create(0).ok_or(-12)?; // ENOMEM
    let built = match build(port) {
        Ok(f) => f,
        Err(e) => { ipc::port::close(port); return Err(e); }
    };
    let (fs, ro, fence) = (built.fs, built.ro.unwrap_or(fl.rdonly), built.fence.unwrap_or(fence));
    let remote = fs.info().features.has(fscore::FsFeatures::REMOTE);
    let fs_wpolicy_back = fs.info().wpolicy == fscore::WritePolicy::Back;
    let fs_rdonly = fs.info().features.has(fscore::FsFeatures::RDONLY);
    // Not an overlay: it has no medium of its own to finish, and a call that sleeps for a FUSE layer must not hold its umount.
    let local_rw = !remote && !ro && !fs_rdonly && ty.name() != "overlay" && fs.info().wpolicy != fscore::WritePolicy::Memory;
    let direct = fs.direct_open();
    let fs_for_bind = fs.clone();
    let sv = fscore::serve::Serve::in_room(room, fs, mp);
    if local_rw { sv.set_local_rw(); }
    // An overlay with an upper layer, or a FUSE mount, mounted read-only: the server can write, so a remount can end it.
    if ro && !fs_rdonly && (remote || ty.name() == "overlay") { sv.set_ro(true); }
    fs_for_bind.bind_serve(Arc::downgrade(&sv) as alloc::sync::Weak<dyn core::any::Any + Send + Sync>);
    // `direct_open` (xfs): the port handler is plain `Serve::handle`, so the VFS may open/stat/close without a message (knob
    // `xfs.direct=0` = old path).
    // serve.fastw=0: pwrite/fstat of this mount's files take the message path again (A/B knob).
    if !remote && !crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "serve.fastw=0") { sv.set_fastw(true); }
    if direct && !crate::boot_cmdline().unwrap_or("").split_ascii_whitespace().any(|t| t == "xfs.direct=0") { sv.set_direct(true); }
    fscore::serve::register(port, sv.clone());
    // The fence goes up before the port is reachable: from here on nobody else can write the device.
    let fenced = fence && dev.is_some();
    if fenced { drivers::blkdev::fence_ro(dev.unwrap()); }
    let m = Arc::new(ServeMnt { port, dev, fenced, serve: sv, ending: core::sync::atomic::AtomicU64::new(0), _ty: ty.clone() });
    ipc::port::register_kernel_handler(port, serve_dispatch);
    // A mount on a hidden superblock root (an overlay of a mount namespace) has the device number its mount nodes print.
    vfs_server::register_mount_dev(slot, mp, port, devstr, ty.name(), vfs_server::mnt::sb_dev_of_path(mp.as_bytes()), vfs_server::MountFlags { rdonly: ro, ..fl });
    if let Some(sb) = vfs_server::mount_sb_by_port(port) { fscore::fast::attach(port, sb, if remote { &SERVE_FAST_REMOTE } else { &SERVE_FAST }); }
    // Last, because from here on an umount finds it: one that came before `register_mount` would leave a dead mount registered for good.
    { let mut t = MOUNTS.lock(); t.push(m); drop(place); } // in the room `place` stands for; given back under the same lock
    if remote { start_remote_flusher(); }
    // Writable local Back mounts (a server whose `writepages` writes the device) have their own flusher thread: a FUSE daemon
    // that does not answer must not stop them, nor a stuck disk the FUSE mounts.
    if local_rw && fs_wpolicy_back { start_local_flusher(); }
    Ok(port)
}

/// Write-back of REMOTE file systems (FUSE): the dirty pages of shared mappings and of writeback-cache files go to
/// the daemon every few seconds (Linux's periodic flusher), and the open handles that unmapped files kept alive
/// are released here (munmap cannot sleep for the daemon). It never waits for a daemon: one that does not answer must not
/// keep the others from their data. Runs with interrupts masked like a syscall.
fn remote_flusher() -> ! {
    extern "C" {
        fn arch_interrupt_save() -> usize;
        fn arch_interrupt_restore(flags: usize);
    }
    let mut next_sync = sched::monotonic_ns() + 5_000_000_000;
    let mut was_dirty = false;
    // Mounts whose daemon had no room for all of it: the rest goes out as it answers.
    let mut more: Vec<u32> = Vec::new();
    loop {
        let short = sched::oom::wb::sleep(1, 100_000_000);
        let f = unsafe { arch_interrupt_save() };
        crate::syscall::drain_map_holds();
        let again = |sv: &fscore::serve::Serve| sv.fs.sync_fs(false) == Err(fscore::EAGAIN);
        more.retain(|p| fscore::serve::get(*p).map_or(false, |sv| again(&sv)));
        if let Some(round) = short {
            // Memory is short: everything dirty goes to the daemons now, before a process is ended for it.
            let before = mm::pagecache::dirty_pages();
            for sv in fscore::serve::all() {
                if sv.info.features.has(fscore::FsFeatures::REMOTE) { let _ = sv.fs.sync_fs(false); }
            }
            sched::oom::wb::served(1, round, before.saturating_sub(mm::pagecache::dirty_pages()), false);
        }
        // Every 5 s; only dirty pages that were already dirty at the previous round (Linux writes pages older than
        // dirty_expire, not each one at once: a writeback-cache file's data waits for its close / fsync / this age).
        if sched::monotonic_ns() >= next_sync {
            next_sync = sched::monotonic_ns() + 5_000_000_000;
            let dirty = mm::pagecache::dirty_pages() != 0;
            if dirty && was_dirty {
                for sv in fscore::serve::all().filter(|sv| sv.info.features.has(fscore::FsFeatures::REMOTE)) {
                    if again(&sv) && !more.contains(&sv.port()) { more.push(sv.port()); }
                }
            }
            was_dirty = dirty;
        }
        unsafe { arch_interrupt_restore(f) };
    }
}

/// Run `f` with interrupts masked, as a syscall runs (file-system code expects it; a kernel thread starts with them on).
pub(crate) fn masked<R>(f: impl FnOnce() -> R) -> R {
    extern "C" {
        fn arch_interrupt_save() -> usize;
        fn arch_interrupt_restore(flags: usize);
    }
    let s = unsafe { arch_interrupt_save() };
    let r = f();
    unsafe { arch_interrupt_restore(s) };
    r
}

/// The periodic flusher of the writable local `Back` mounts.
fn local_flusher() -> ! {
    let mut st: Vec<(u32, fscore::syncer::FlushState)> = Vec::new();
    loop {
        match sched::oom::wb::sleep(0, 500_000_000) {
            // Memory is short: write what is dirty now, before a process is ended for it.
            Some(round) => {
                let n = masked(|| local_back().map(|sv| sv.flush_now(fscore::syncer::FLUSH_MAX_PAGES)).sum::<usize>());
                sched::oom::wb::served(0, round, n, false);
            }
            None => masked(|| flush_local_back(&mut st, sched::monotonic_ns())),
        }
    }
}

/// Start it (first writable local `Back` mount; a remount read-write of one must call this too).
pub(crate) fn start_local_flusher() {
    static STARTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, Ordering::AcqRel) { return; }
    if sched::spawn(local_flusher, 0).map(|p| sched::set_comm(p, b"fs-flush")).is_none() {
        STARTED.store(false, Ordering::Release);
    }
}

/// The `Serve`s of this registry, lazily unmounted ones included (they are still written to). f2fs and tmpfs mounts are
/// registered elsewhere; a detached f2fs is left out here.
fn live_serves() -> impl Iterator<Item = Arc<fscore::serve::Serve>> {
    fscore::room::gather(|| MOUNTS.lock(), |t| t.len(), |t, l| for m in t.iter() { l.push(m.serve.clone()); }).into_iter()
        .chain(fscore::detach::ports().filter_map(fscore::serve::get).filter(|sv| !crate::f2fsfs::serves(sv.info.name)))
}

/// sync(2) of the remote mounts that write back themselves (NFS): as on Linux it returns when the server has the data, or when the
/// caller is killed. `syscall::sync_all` only starts them, because a suspend or a reboot must not wait for a server without a limit.
pub fn sync_own() {
    for sv in live_serves().filter(|sv| sv.info.features.has(fscore::FsFeatures::OWN_SYNC)) { let _ = sv.sync(); }
}

fn local_back() -> impl Iterator<Item = Arc<fscore::serve::Serve>> {
    live_serves().filter(|sv| sv.info.wpolicy == fscore::WritePolicy::Back && !sv.info.features.has(fscore::FsFeatures::REMOTE))
}

/// One round of the periodic flusher for the writable local `Back` mounts: each mount writes the pages that stayed dirty a
/// whole period (or too many of them), then its server forces its log (`sync_fs(false)`). Read-only, REMOTE (FUSE, above)
/// and non-`Back` mounts are skipped; nothing here takes a lock across a server call.
fn flush_local_back(st: &mut Vec<(u32, fscore::syncer::FlushState)>, now: u64) {
    let mut seen = fscore::room::Long::with_room(0);
    for sv in local_back() {
        let p = sv.port();
        seen.push(p);
        let i = match st.iter().position(|e| e.0 == p) { Some(i) => i, None => { st.push((p, fscore::syncer::FlushState::new(now))); st.len() - 1 } };
        sv.flush_tick(&mut st[i].1, now);
    }
    st.retain(|(p, _)| seen.iter().any(|s| s == p));
}

/// Mounts the reboot path finishes: generic `Serve` mounts that are writable now, lazily unmounted ones too. FUSE (its daemon),
/// overlay (its upper layer is a mount of its own), memory-backed mounts and f2fs (own `shutdown_all`) are not here.
fn finalizable() -> Vec<Arc<fscore::serve::Serve>> {
    live_serves()
        .filter(|sv| !sv.is_ro() && sv.info.wpolicy != fscore::WritePolicy::Memory
            && (!sv.info.features.has(fscore::FsFeatures::REMOTE) || sv.info.features.has(fscore::FsFeatures::OWN_SYNC)) && !sv.info.features.has(fscore::FsFeatures::RDONLY) && sv.info.name != "overlay")
        .collect()
}

/// The block device the mount on `port` is on.
fn dev_of_port(port: u32) -> Option<usize> {
    MOUNTS.lock().iter().find(|m| m.port == port).map_or_else(|| fscore::detach::dev_of(port), |m| m.dev)
}

struct FinMount(Arc<fscore::serve::Serve>);
impl fscore::syncer::FinalJob for FinMount {
    fn name(&self) -> alloc::string::String { alloc::format!("{}@{}", self.0.info.name, self.0.pfx()) }
    fn run(&self) -> fscore::R<()> { masked(|| self.0.finalize()) }
}

/// Reboot, poweroff and kexec: every writable served mount stops taking mutations, is written back and told to finish
/// (`SuperOps::finish`). One thread per mount; the mounts together get `FINALIZE_LIMIT_NS`, a mount that does not answer
/// is abandoned so it cannot hold the reboot. Returns (mount, outcome) per mount.
pub fn finalize_serve_mounts() -> Vec<(alloc::string::String, fscore::syncer::Outcome)> {
    // An unmount already under way has left the lists: let it finish within the same limit.
    let t0 = sched::monotonic_ns();
    let left = || fscore::syncer::FINALIZE_LIMIT_NS.saturating_sub(sched::monotonic_ns().saturating_sub(t0));
    while fscore::detach::finalizing() && left() > fscore::syncer::FINALIZE_LIMIT_NS / 2 { sched::kthread::msleep(5); }
    // What is mounted from loop devices first, one after the other from the newest on: its last writes go to files of the others.
    let mut out = Vec::new();
    let loops = crate::loopdisk::newest_first();
    let on = |sv: &fscore::serve::Serve| dev_of_port(sv.port()).filter(|d| loops.contains(d));
    for &d in &loops {
        if crate::f2fsfs::dev_mounted(d) { crate::f2fsfs::shutdown_on(Some(d)); }
        out.extend(finalize_now(finalizable().into_iter().filter(|sv| on(sv) == Some(d)).collect(), left()));
    }
    out.extend(finalize_now(finalizable().into_iter().filter(|sv| on(sv).is_none()).collect(), left()));
    out
}

fn finalize_now(mounts: Vec<Arc<fscore::serve::Serve>>, limit: u64) -> Vec<(alloc::string::String, fscore::syncer::Outcome)> {
    let jobs: Vec<Arc<dyn fscore::syncer::FinalJob>> = mounts.into_iter().map(|sv| Arc::new(FinMount(sv)) as Arc<dyn fscore::syncer::FinalJob>).collect();
    if jobs.is_empty() { return Vec::new(); }
    fscore::syncer::finalize_all(
        jobs,
        &|body| sched::kthread::spawn("fs-final", body).map(|t| alloc::boxed::Box::new(move |ns| t.join_timeout(ns)) as fscore::syncer::Waiter),
        &|| sched::monotonic_ns(),
        limit,
    )
}

/// `RemountFn` of the generic Serve types: going read-only writes everything back and has the server finish (the same steps
/// as an unmount, the mount stays); EBUSY with a file open for writing or mapped shared and writable, and any error leaves the mount read-write. Back to
/// read-write goes only a mount whose server can write and that had no medium to finish (an overlay with an upper layer, FUSE), or that
/// can open its medium again (`SuperOps::reconfigure`). Any other is EROFS, so that the caller is not told of a change that did not happen.
pub(crate) fn remount_serve(_prefix: &str, port: u32, ro: bool, flags: Option<usize>, data: &dyn Fn() -> Result<alloc::string::String, isize>) -> Option<isize> {
    let sv = fscore::serve::get(port)?;
    // remount,bind means the one mount, never the file system (container tools do that to their root).
    if flags.unwrap_or(0) & 4096 != 0 { return Some(0); }
    // A FUSE mount of a block device (`fuseblk`) has none either: the daemon writes the device.
    let no_medium = MOUNTS.lock().iter().any(|m| m.port == port && (m.dev.is_none() || is_remote(&m.serve)));
    if !ro {
        if !sv.is_ro() { return Some(0); }
        // A server that made its medium read-only with `finish` starts to write again itself, if it knows how (f2fs as a module).
        // The write fence of its own mount does not count here.
        if !no_medium && !sv.info.features.has(fscore::FsFeatures::RDONLY) && !dev_of_port(port).is_some_and(drivers::blkdev::read_only_disk) {
            return Some(match sv.back_to_rw() { Ok(()) => { show_ro(port, false); 0 } Err(e) => e.neg() as isize });
        }
        if !no_medium || sv.info.features.has(fscore::FsFeatures::RDONLY) || dev_of_port(port).is_some_and(drivers::blkdev::read_only) { return Some(-30); }
        sv.set_ro(false);
        show_ro(port, false);
        return Some(0);
    }
    // A server that can only read: the mount table may still say rw.
    if sv.is_ro() { show_ro(port, true); return Some(0); }
    crate::syscall::drain_map_holds(); // handles of files that are unmapped by now are no writers
    // `f2fs_ro=force`, as `remount_f2fs`: writers lose their access, a store through a mapping is a SIGBUS.
    if sv.info.name == "f2fs" && data().is_ok_and(|d| d.split(',').any(|o| o == "f2fs_ro=force")) {
        let r = sv.finalize();
        show_ro(port, sv.is_ro());
        return Some(match r { Ok(()) => 0, Err(e) => e.neg() as isize });
    }
    Some(match sv.prepare_ro() { Ok(()) => { show_ro(port, true); 0 } Err(e) => e.neg() as isize })
}
/// The state of the volume on `port` in the mount table, for all its mounts.
fn show_ro(port: u32, ro: bool) {
    let _one = SHARE.lock();
    vfs_server::set_mount_rdonly_by_port(port, ro);
    if dev_of_port(port).is_some() { if let Some(e) = vfs::mounts().find(|e| e.port == port) { vfs::alias::set_f2fs_rdonly(e.device.as_bytes(), ro); } }
}

/// Start the write-back task of REMOTE file systems (first remote mount).
pub fn start_remote_flusher() {
    static STARTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, Ordering::AcqRel) { return; }
    if sched::spawn(remote_flusher, 0).map(|p| sched::set_comm(p, b"fuse-flush")).is_none() {
        STARTED.store(false, Ordering::Release);
    }
}

/// True while a Serve mount (live or lazily detached) is served on `port`.
pub fn serve_port_live(port: u32) -> bool {
    MOUNTS.lock().iter().any(|m| m.port == port) || fscore::detach::has(port)
}

/// A thread for the rest of a lazy unmount, which may have to wait for a daemon. Taken before the unmount goes past the point
/// where it can still be tried again later. Dropped without a job it ends.
pub(crate) struct Apart<F: FnOnce() + Send + 'static>(Arc<(sched::ksync::KCompletion, Mutex<Option<F>>)>);
impl<F: FnOnce() + Send + 'static> Apart<F> {
    /// None: no memory, or no room for a thread.
    pub(crate) fn new() -> Option<Self> {
        let job = fscore::room::arc((sched::ksync::KCompletion::new(), Mutex::new(None::<F>))).ok()?;
        let j = job.clone();
        sched::kthread::spawn("fs-umount", move || {
            j.0.wait();
            let rest = j.1.lock().take();
            if let Some(f) = rest {
                masked(f);
                crate::fsdetach::request_reap(); // a loop device that the mount was the last user of
            }
        })?;
        Some(Apart(job))
    }
    pub(crate) fn run(self, rest: F) { *self.0.1.lock() = Some(rest); }
}
impl<F: FnOnce() + Send + 'static> Drop for Apart<F> {
    fn drop(&mut self) { self.0.0.complete_all(); }
}

/// Run the rest of an unmount, which may have to wait for a daemon, in a thread of its own; in this one when there is none.
/// Waits until it is through. A signal that ends the caller ends only its wait: what the mount holds stays taken.
/// For umount(2), which waits for nobody but itself; the reaper takes an [`Apart`].
pub(crate) fn unmount_apart(rest: impl FnOnce() + Send + 'static) {
    use sched::ksync::KCompletion;
    // Whoever takes it runs it.
    let Ok(job) = fscore::room::arc((KCompletion::new(), Mutex::new(None))) else {
        rest();
        return crate::fsdetach::request_reap();
    };
    *job.1.lock() = Some(rest);
    let j = job.clone();
    let body = move || {
        let rest = j.1.lock().take();
        if let Some(f) = rest { masked(f); }
        j.0.complete_all();
        crate::fsdetach::request_reap(); // a loop device that the mount was the last user of
    };
    if sched::kthread::spawn("fs-umount", body).is_none() {
        let rest = job.1.lock().take();
        if let Some(f) = rest { f(); }
        return crate::fsdetach::request_reap();
    }
    while !job.0.wait_timeout(20_000_000) && !sched::signal::ending_signal_pending() {}
}

/// Does the Serve mount served on `port` have an open file or a mapping?
pub fn serve_busy(port: u32) -> bool {
    crate::syscall::drain_map_holds();
    let m = MOUNTS.lock().iter().find(|m| m.port == port).cloned();
    m.map_or(false, |m| m.serve.open_files() > 0 || crate::syscall::mmap_files_on_port(m.port))
}

/// Unmount the Serve mount at `mp` served on `port`. False: another umount was faster. ENOMEM: nothing happened.
fn serve_unmount(mp: &str, port: u32) -> Result<bool, i32> {
    // Once out of the list only this thread knows the mount: a kill of the process lets it finish.
    sched::ksync::must_finish_begin();
    let r = serve_unmount_inner(mp, port);
    sched::ksync::must_finish_end();
    r
}

fn serve_unmount_inner(mp: &str, port: u32) -> Result<bool, i32> {
    let Some(m) = MOUNTS.lock().iter().find(|m| m.port == port).cloned() else { return Ok(false) };
    // What a hand-over needs, before the mount closes.
    if !crate::fsdetach::start_reaper() { return Err(-12); }
    let later = fscore::room::arc(ServeDetached(m.clone(), fscore::fast::key_range_of_port(port)))?;
    // A mount of a daemon or a server is out of the path tree first: nobody is led into one that is half gone, nor finds one there
    // that no list has any more. One caller takes it out, for the others there is no mount. One of a file system in the
    // kernel stays there until its last data is written.
    // (sync(2) looks there and in the list of the detached ones first, then for the unmounts under way.)
    let _mark = fscore::detach::Finalizing::of(m.who());
    // No file is opened from here on; one opened since the caller looked keeps the mount.
    if is_remote(&m.serve) {
        if !m.serve.shut_unless(|| crate::syscall::mmap_files_on_port(port)) { return Err(-16); }
        if !vfs_server::unregister_mount_keep_fast(mp, m.port) { return Ok(false); }
    }
    {
        let _one = m.dev.map(|_| SHARE.lock());
        if !is_remote(&m.serve) && shown_elsewhere(m.dev) { return Err(-16); } // it came since the caller looked
        let mut g = MOUNTS.lock();
        let Some(i) = g.iter().position(|x| Arc::ptr_eq(x, &m)) else { return Ok(false) };
        // The same for the others.
        if !is_remote(&m.serve) && !m.serve.shut_unless(|| crate::syscall::mmap_files_on_port(port)) { return Err(-16); }
        m.ending();
        g.remove(i);
    }
    // Until the daemon has answered DESTROY it writes the device, also when this process is killed.
    if is_remote(&m.serve) && m.dev.is_some() { later.finish_apart(); return Ok(true); }
    fscore::serve::unregister(m.port);
    let synced = sync_before_shutdown(&m.serve);
    if synced {
        m.serve.shutdown();
        if let Some((lo, hi)) = later.1 { mm::pagecache::drop_range(lo, hi); }
    }
    vfs_server::unregister_mount(mp, m.port); // (of the former only the fast path is left)
    if !synced { later.hand_over(); return Ok(true); }
    ipc::port::close(m.port);
    if m.fenced { if let Some(d) = m.dev { drivers::blkdev::unfence(d); } }
    Ok(true)
}

/// umount(2) with MNT_FORCE of a mount of the file system on `port`, first of all (Linux `umount_begin`).
pub fn umount_begin(port: u32) {
    #[cfg(feature = "drv-fuse-fs")]
    fuse_server::umount_begin(port);
    if let Some(sv) = fscore::serve::get(port) { sv.fs.umount_begin(); }
}

/// `UmountFn` of every Serve-based type. A mount with an open file, a mapping or a task's cwd inside is EBUSY (FUSE and
/// overlay included) unless MNT_DETACH, which removes the mount from the path tree now and
/// keeps the server, device fence and type pin until the last reference drops (`reap_detached`).
pub fn umount_serve(target: &str, e: &vfs::MountEntry, flags: usize) -> Option<isize> {
    // `umount_overlay` gives back the layers too. This function is asked first, by the types registered before it.
    if e.fstype == "overlay" { return None; }
    let port = e.port;
    if !MOUNTS.lock().iter().any(|m| m.port == port) { return None; } // another type's
    umount_serve_port(target, port, flags)
}
/// [`umount_serve`] of the mount served on `port`.
pub fn umount_serve_port(target: &str, port: u32, flags: usize) -> Option<isize> {
    loop {
        match umount_serve_once(target, port, flags, false) {
            // MNT_DETACH knows no EBUSY: a file was opened after the look for users. Now it is seen.
            Some(-16) if flags & 2 != 0 => {}
            r => return r,
        }
    }
}
/// MNT_DETACH of a REMOTE mount on a hidden superblock root, whose last mount node went. Nothing is waited for here (this may be a task that
/// ends): its end waits for the last user, and for the daemon in a thread of its own. The mount started the reaper.
pub(crate) fn detach_remote_port(root: &str, port: u32) { umount_serve_once(root, port, 2, true); }
/// Is the server of the generic mount on `port` somewhere else (NFS, a FUSE daemon)?
pub(crate) fn is_remote_port(port: u32) -> bool { MOUNTS.lock().iter().any(|m| m.port == port && is_remote(&m.serve)) }
/// What takes long in the unmount of the volume on `port`, while it is still there. False: the caller is being killed.
pub(crate) fn sync_for_umount(port: u32) -> bool {
    let Some(sv) = fscore::serve::get(port) else { return true };
    if is_remote(&sv) { sv.fs.sync_fs(true) != Err(fscore::Errno(4)) } else { sv.sync_before_umount().is_ok() }
}
/// `later`: the end is never this caller's, and nobody asks again, so there is no failure for want of memory.
fn umount_serve_once(target: &str, port: u32, flags: usize, later: bool) -> Option<isize> {
    let detach = flags & 2 != 0;
    // The handles unmapped files kept open count as open files. Closing them may wait for a daemon, so not for a lazy umount.
    if !detach { crate::syscall::drain_map_holds(); }
    let (sv, dev) = MOUNTS.lock().iter().find(|m| m.port == port).map(|m| (m.serve.clone(), m.dev))?;
    let used = || sv.open_files() > 0 || crate::syscall::mmap_files_on_port(port);
    let busy = || used() || crate::syscall::cwd_or_root_in(target.as_bytes(), sched::current_mntns(), vfs::mount_made(target, port));
    let remote = is_remote(&sv);
    // A further mount keeps the volume: only this mount point goes, and only what came by it makes that busy.
    if !remote && shown_elsewhere(dev) {
        if !detach && crate::syscall::first_mount_busy(target, port) { return Some(-16); }
        if let Some(r) = leave_shared(target, port, dev?) {
            if r == 0 { if let Some(p) = vfs::mount_prefix_by_port(port) { vfs::inotify_mount_moved(target.as_bytes(), p.as_bytes()); } }
            return Some(r);
        }
    }
    // MNT_FORCE ended the calls that wait for a server (`umount_begin`); a mount in use is EBUSY with it too, as on Linux.
    if !detach && busy() { return Some(-16); }
    // What takes long is written while the mount is still there: a caller who is killed meanwhile leaves it as it was.
    // MNT_DETACH of a mount in use has nothing to wait for: the last user's close brings the sync.
    let keeps = detach && used();
    if !remote && !keeps {
        if sv.sync_before_umount().is_err() { return Some(-4); }
        // Asked again: a file opened meanwhile makes the mount busy, or (below) keeps it after MNT_DETACH.
        if !detach { crate::syscall::drain_map_holds(); if busy() { return Some(-16); } }
    }
    // Lazy: until the last file or mapping goes, or the daemon has what was written, and with a block device (`fuseblk`) has
    // answered DESTROY. A mount with a medium of its own goes this
    // way in any case: it leaves the path tree first, and a file that was opened before that keeps it.
    let held = detach && (keeps || used() || remote && (sv.fs.sync_fs(false) == Err(fscore::EAGAIN) || dev.is_some()) || later);
    if held || detach && !remote {
        if !crate::fsdetach::start_reaper() && !later { return Some(-12); }
        let m = MOUNTS.lock().iter().find(|m| m.port == port).cloned()?;
        let d = ServeDetached(m.clone(), fscore::fast::key_range_of_port(port));
        let d = if later { Arc::new(d) } else { match fscore::room::arc(d) { Ok(d) => d, Err(e) => return Some(e as isize) } };
        let mark = {
            let _one = dev.map(|_| SHARE.lock());
            if !remote && shown_elsewhere(dev) { return Some(-16); } // it came since the look above: once more
            // Move MOUNTS -> DETACHED under one MOUNTS lock (dev_mounted takes MOUNTS then DETACHED): the device never looks free.
            let mut g = MOUNTS.lock();
            let i = g.iter().position(|x| Arc::ptr_eq(x, &m))?;
            // Once out of the list only this thread knows the mount: a kill of the process lets it finish.
            sched::ksync::must_finish_begin();
            let mark = if held { fscore::detach::register(d.clone()); None } else { Some(fscore::detach::Finalizing::of(m.who())) };
            g.remove(i);
            mark
        };
        // Path and /proc/mounts gone, but the fast-path table keeps serving open files and mappings until the final teardown.
        vfs_server::unregister_mount_keep_fast(target, port);
        if target != "/" { vfs::inotify_unmounted(target.as_bytes()); }
        if !held { fscore::detach::Detached::finalize(d); }
        drop(mark);
        sched::ksync::must_finish_end();
        reap_detached(); // the last file may have closed in the meantime
        kmod_fs::adapter::reap_deferred();
        return Some(0);
    }
    if remote && !detach {
        if sv.fs.sync_fs(true) == Err(fscore::Errno(4)) { return Some(-4); }
        if used() { return Some(-16); } // opened while this waited
    }
    let done = match serve_unmount(target, port) { Ok(d) => d, Err(e) => return Some(e as isize) };
    if done {
        if target != "/" { vfs::inotify_unmounted(target.as_bytes()); }
        kmod_fs::adapter::reap_deferred(); // a module callback may have held the last reference (U7)
        Some(0)
    } else { None }
}
