//! Login uid and session id of a task, as Linux's audit keeps them:
//! `/proc/<pid>/loginuid` and `/proc/<pid>/sessionid`.
//!
//! A program that starts a login (login, sshd, greetd's session worker) writes
//! the user's uid to its own `loginuid` and thereby gets a new session id. Both
//! are inherited by fork and clone and kept across setsid, exec, a change of
//! credentials and the death of the parent, so they say which login a process
//! comes from whatever it did since.

use crate::RUN_QUEUE;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// No login: what the kernel's own tasks, init and its services have.
pub const UNSET: u32 = u32::MAX;
/// `(loginuid, sessionid)` of such a task.
pub const NONE: (u32, u32) = (UNSET, UNSET);

const CAP_AUDIT_CONTROL: u32 = 30;

static LAST_SESSION: AtomicU32 = AtomicU32::new(0);

static KEPT: AtomicBool = AtomicBool::new(false);

/// Does this system's userland keep login ids: has a privileged process
/// written one since boot? False with login programs that do not know them.
pub fn kept() -> bool { KEPT.load(Ordering::SeqCst) }

/// `(loginuid, sessionid)` of task `pid`; None when there is none.
pub fn of(pid: u32) -> Option<(u32, u32)> { RUN_QUEUE.lock().find_pid(pid).map(|t| t.audit) }

/// The login session task `pid` belongs to, None outside of one.
pub fn session_of(pid: u32) -> Option<u32> { of(pid).map(|a| a.1).filter(|&s| s != UNSET) }

/// Write `uid` to the calling task's `loginuid`: it is in a new session, or in
/// none for [`UNSET`]. Once set it takes CAP_AUDIT_CONTROL in the initial user
/// namespace to change (Linux `audit_set_loginuid`).
///
/// 1 instead of 0 when [`kept`] became true with it.
pub fn set_loginuid(uid: u32) -> isize {
    let right = crate::caps::host_capable(CAP_AUDIT_CONTROL);
    let mut rq = RUN_QUEUE.lock();
    let Some(t) = rq.find_pid_mut(crate::current_pid()) else { return -3 };
    if t.audit.0 != UNSET && !right { return -1; } // EPERM
    let session = if uid == UNSET { UNSET } else {
        let mut n = LAST_SESSION.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        while n == UNSET || n == 0 { n = LAST_SESSION.fetch_add(1, Ordering::Relaxed).wrapping_add(1); }
        n
    };
    t.audit = (uid, session);
    (right && uid != UNSET && !KEPT.swap(true, Ordering::SeqCst)) as isize
}
