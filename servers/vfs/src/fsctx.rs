//! fs_context objects behind the fsopen/fspick/fsmount descriptors (lane mountapi).
//! The configuration itself is `fscore::FsContext`; this table only owns lifetimes.
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use fscore::mountapi::TypeEntry;
use fscore::FsContext;
use spin::Mutex;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// fsopen: collecting parameters.
    Config,
    /// fsopen after FSCONFIG_CMD_CREATE.
    Created,
    /// fsmount result: a detached mount that move_mount attaches.
    Mount,
    /// fspick: reconfigure an existing mount.
    Reconfig,
    /// CMD_CREATE failed: only the log can be read.
    Failed,
    /// The context was consumed by fsmount (a second fsmount is EBUSY).
    Consumed,
    /// An fsmount descriptor while a move_mount is attaching it (one attacher at a time).
    Attaching,
    /// An fsmount descriptor after move_mount attached it.
    Attached,
}

/// Who opened the context: credentials, user namespace and mount namespace at fsopen/fspick.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Owner { pub uid: u32, pub userns: u16, pub mntns: u16 }

pub struct Ctx {
    pub cx: FsContext,
    pub ty: &'static TypeEntry,
    /// The fstype string as named (`fuse.sshfs`).
    pub name: Vec<u8>,
    pub phase: Phase,
    /// fspick: the namespace path of the mount being reconfigured.
    pub target: Vec<u8>,
    /// fsmount: MS_* flag word (ro/nosuid/nodev/noexec/atime bits).
    pub mflags: usize,
    pub refs: u32,
    pub owner: Owner,
    /// FSCONFIG_SET_FD: the file object itself, taken at fsconfig time (key, node).
    pub pins: Vec<(alloc::string::String, crate::VnodeKind)>,
}

static CTX: Mutex<BTreeMap<u32, Ctx>> = Mutex::new(BTreeMap::new());
static NEXT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);
const MAX_CTX: usize = 1024;
/// Contexts one user may hold at once.
const MAX_CTX_PER_USER: usize = 64;

/// Register a context with one reference (the caller's, moved into the fd).
pub fn create(ty: &'static TypeEntry, name: &[u8], phase: Phase, target: Vec<u8>, owner: Owner) -> Result<u32, i32> {
    let mut t = CTX.lock();
    if t.len() >= MAX_CTX || t.values().filter(|c| c.owner.uid == owner.uid).count() >= MAX_CTX_PER_USER { return Err(-24); }
    let id = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let cx = FsContext::new(core::str::from_utf8(name).unwrap_or(ty.name));
    t.insert(id, Ctx { cx, ty, name: name.to_vec(), phase, target, mflags: 0, refs: 1, owner, pins: Vec::new() });
    Ok(id)
}
pub fn get(id: u32) { if let Some(c) = CTX.lock().get_mut(&id) { c.refs += 1; } }
pub fn put(id: u32) {
    let mut t = CTX.lock();
    if let Some(c) = t.get_mut(&id) {
        c.refs = c.refs.saturating_sub(1);
        if c.refs == 0 { t.remove(&id); }
    }
}
pub fn with<R>(id: u32, f: impl FnOnce(&mut Ctx) -> R) -> Option<R> { CTX.lock().get_mut(&id).map(f) }
pub fn count() -> usize { CTX.lock().len() }

/// read(2) on the descriptor: one log message per call, consumed. ENODATA when the log is
/// empty, EMSGSIZE when the buffer cannot hold the next message (it stays queued).
pub fn read_log(id: u32, max: usize) -> Result<Vec<u8>, i32> {
    with(id, |c| match c.cx.log_read(max) {
        None => Err(-61),
        Some(v) if v.is_empty() => Err(-90),
        Some(v) => Ok(v),
    }).unwrap_or(Err(-9))
}
