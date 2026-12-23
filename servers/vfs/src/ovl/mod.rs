//! Overlay support inside the VFS (design-overlay.md section 2).
//!
//! This lane (O1) provides only the layer-independent plumbing:
//!   * `real`   - helpers that operate on the REAL layers with kernel buffers,
//!   * the per-mount pseudo-pid (`OVL_PID_BASE | mount id`) and its credential
//!     override, consulted by `cred_of()` before the scheduler is asked,
//!   * an in-guest selftest (`/proc/sys/fs/ovl_selftest`).
//!
//! Nothing here knows about the mount table: a mount is just a `u32` id.

pub mod real;
pub mod vfsfs;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use spin::Mutex;

/// Linux `FILESYSTEM_MAX_STACK_DEPTH`: an overlay whose lower layer is on an overlay is the deepest there is.
pub const MAX_DEPTH: u8 = 2;

/// Pseudo-pids live far above any scheduler pid (pid_max is 4194304).
pub const OVL_PID_BASE: u32 = fscore::types::CX_STACK_PID;
const OVL_PID_MASK: u32 = 0xF000_0000;

/// Credentials captured at mount time, keyed by pseudo-pid.
static CREDS: Mutex<BTreeMap<u32, Arc<xattr::Cred>>> = Mutex::new(BTreeMap::new());

/// The pseudo-pid that real operations of overlay mount `mnt_id` run as.
/// 28 bits of mount id: a number that comes round again must not take over the credential of a mount still alive.
pub fn pseudo_pid(mnt_id: u32) -> u32 { OVL_PID_BASE | (mnt_id & !OVL_PID_MASK) }

pub fn is_pseudo_pid(pid: u32) -> bool { pid & OVL_PID_MASK == OVL_PID_BASE }

/// Record the mounter's credentials for mount `mnt_id`; returns the pseudo-pid.
pub fn register(mnt_id: u32, cred: xattr::Cred) -> u32 {
    let pid = record(mnt_id, cred);
    // Every file open through the mount is one descriptor of the pseudo-pid: the files of all its users together must not
    // run into one process's default limit. The users' own limits still apply to them.
    crate::set_fd_limit(pid, usize::MAX);
    pid
}

fn record(mnt_id: u32, mut cred: xattr::Cred) -> u32 {
    let pid = pseudo_pid(mnt_id);
    cred.acl_raw = true;
    let cred = Arc::new(cred);
    CREDS.lock().insert(pid, cred);
    pid
}

/// A mounter's credential with another task's file ids (Linux `ovl_setup_cred_for_create`): what is created as this
/// pseudo-pid is that task's from the start.
pub struct Creator(u32);
/// Mount ids from here to the self-test's are those of creators.
const CREATOR_BASE: u32 = 0x0800_0000;
const CREATOR_IDS: u32 = 0x0400_0000;
static CREATORS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
impl Creator {
    /// EOVERFLOW (75): the ids do not exist in the mounter's user namespace.
    pub fn new(mounter: u32, uid: u32, gid: u32) -> Result<Creator, i32> {
        let c = crate::cred_of(mounter);
        if !c.view.maps_k(0, uid) || !c.view.maps_k(1, gid) { return Err(75); }
        let mut n = xattr::Cred::new(uid, gid);
        (n.groups, n.ngroups) = (c.groups, c.ngroups);
        let id = CREATOR_BASE + CREATORS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) % CREATOR_IDS;
        // It has one descriptor at a time: no descriptor limit to set, which would go through every process's table.
        record(id, n.with_ns(c.view, c.caps));
        Ok(Creator(id))
    }
    pub fn pid(&self) -> u32 { pseudo_pid(self.0) }
}
impl Drop for Creator { fn drop(&mut self) { unregister(self.0); } }

/// May the mounter behind `pseudo` make device nodes (CAP_MKNOD in the initial user namespace)?
pub(crate) fn may_mknod(pseudo: u32) -> bool {
    CREDS.lock().get(&pseudo).map_or(false, |c| c.view.ns == 0 && c.caps >> 27 & 1 != 0)
}

/// Forget mount `mnt_id`: drop the credential and tear down the pseudo-pid's
/// transient fd table (closing anything a real op left open).
pub fn unregister(mnt_id: u32) {
    let pid = pseudo_pid(mnt_id);
    CREDS.lock().remove(&pid);
    let _ = crate::handle_close_all_pub(pid);
}

/// The override consulted by `cred_of`. One load when no thread runs with a borrowed credential.
///
/// Two cases: `pid` is itself a pseudo-pid (the VFS handlers run as it), or
/// `pid` is a thread currently inside a real op (`enter`): the fs servers
/// (f2fs) are called through the IPC port with `sched::current_pid()` as the
/// caller, not the pseudo-pid, so the thread borrows the mounter's cred
/// for the duration of the call.
#[inline]
pub fn cred_override(pid: u32) -> Option<xattr::Cred> {
    // The credential of a mount that is gone is nobody's: the caller of this function takes an unknown pid for root.
    if is_pseudo_pid(pid) { return Some(CREDS.lock().get(&pid).map_or_else(nobody, |c| **c)); }
    sched::fsctx::borrowed_cred(pid)
}

/// RAII window during which the current thread's `cred_of` answers another credential. Re-entrant (restores the previous
/// one). A thread killed inside the window leaves it before it is reaped (`must_finish_begin`), so what `prev` counts is given
/// back. The credential is kept with the task (`sched::fsctx`), not here by its number: whatever becomes of the thread, the
/// next owner of its tid must not find it.
pub struct Guard { prev: Option<Arc<xattr::Cred>> }

/// The current thread runs as the mounter registered for `pseudo`; as nobody when that mount is gone.
pub fn enter(pseudo: u32) -> Guard {
    let cred = CREDS.lock().get(&pseudo).cloned();
    borrow(cred.unwrap_or_else(|| NOBODY.call_once(|| Arc::new(nobody())).clone()))
}

/// The current thread runs as host root (the kernel's own open of an exec target, which must not need read permission
/// for the caller).
pub fn enter_root() -> Guard { borrow(ROOT.call_once(|| Arc::new(xattr::Cred::ROOT)).clone()) }

fn borrow(cred: Arc<xattr::Cred>) -> Guard {
    sched::ksync::must_finish_begin();
    Guard { prev: sched::fsctx::borrow_cred(Some(cred)) }
}

static ROOT: spin::Once<Arc<xattr::Cred>> = spin::Once::new();
static NOBODY: spin::Once<Arc<xattr::Cred>> = spin::Once::new();
fn nobody() -> xattr::Cred { xattr::Cred::new(65534, 65534) }

impl Drop for Guard {
    fn drop(&mut self) {
        drop(sched::fsctx::borrow_cred(self.prev.take()));
        sched::ksync::must_finish_end();
    }
}

/// Selftest body for `/proc/sys/fs/ovl_selftest`: appends "PASS name" or
/// "FAIL name detail" lines to `out`.
pub fn selftest(out: &mut alloc::vec::Vec<u8>) { real::selftest(out) }
