//! The user side of seccomp's listener descriptor: installing a filter with one, and its ioctls. The queue itself is
//! `sched::seccomp_notify`.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::any::Any;

use sched::ksync::MustFinish;
use sched::seccomp::{filter_flags_ok, set_mode_filter, SeccompData, FLAG_NEW_LISTENER, FLAG_WAIT_KILLABLE_RECV};
use sched::seccomp_notify::{self as notify, Listener};
use sched::uaccess::{copy_from_user, copy_to_user, read_user};

use vfs_server as vfs;

use crate::syscall::{close_opened, epoll_forget, ERESTARTSYS};

const _: () = assert!(ERESTARTSYS == -notify::ERESTARTSYS);

/// `struct seccomp_notif`
#[repr(C)]
#[derive(Clone, Copy)]
struct Notif { id: u64, pid: u32, flags: u32, data: SeccompData }
/// `struct seccomp_notif_resp`
#[repr(C)]
#[derive(Clone, Copy)]
struct Resp { id: u64, val: i64, error: i32, flags: u32 }
/// `struct seccomp_notif_addfd`
#[repr(C)]
#[derive(Clone, Copy)]
struct AddFd { id: u64, flags: u32, srcfd: u32, newfd: u32, newfd_flags: u32 }

const NOTIF: usize = core::mem::size_of::<Notif>();
const ADDFD: usize = core::mem::size_of::<AddFd>();
const _: () = assert!(NOTIF == 80 && core::mem::size_of::<Resp>() == 24 && ADDFD == 24);

/// `struct seccomp_notif_sizes`: notification, answer, `struct seccomp_data`.
pub const SIZES: [u16; 3] = [80, 24, 64];

/// The ioctls' type byte, '!'.
pub const IOC_TYPE: usize = 0x21;
const RECV: u32 = 0xc050_2100;
const SEND: u32 = 0xc018_2101;
const ID_VALID: u32 = 0x4008_2102;
/// With the direction it had by mistake at first; Linux still takes it.
const ID_VALID_OLD: u32 = 0x8008_2102;
/// Without direction and size: the structure may grow.
const ADDFD_NR: u32 = 0x2103;
const SET_FLAGS: u32 = 0x4008_2104;

const ADDFD_SETFD: u32 = 1;
const ADDFD_SEND: u32 = 2;
const O_CLOEXEC: u32 = 0x8_0000;

const EFAULT: isize = -14;
const EINVAL: isize = -22;

pub fn init() { notify::set_install(install); }

/// The calling thread gets the file a holder passed.
fn install(file: Box<dyn Any + Send>, newfd: Option<u32>, cloexec: bool) -> isize {
    let Ok(file) = file.downcast::<net_server::PassedFile>() else { return EINVAL };
    // (No second number is needed for that, whose close would take the caller's POSIX locks on the file.)
    if let Some(n) = newfd { epoll_forget(n as usize); }
    file.install(sched::current_tgid(), newfd.map(|n| n as usize), cloexec)
}

/// seccomp(SECCOMP_SET_MODE_FILTER). With `FLAG_NEW_LISTENER` the result is the descriptor.
pub fn set_filter(flags: u32, fprog: usize) -> isize {
    if flags & FLAG_NEW_LISTENER == 0 { return set_mode_filter(flags, fprog, None); }
    if !filter_flags_ok(flags) { return EINVAL; }
    let _end = MustFinish::new();
    let Some(l) = notify::create(flags & FLAG_WAIT_KILLABLE_RECV != 0) else { return -12 };
    let me = sched::current_pid();
    // The descriptor first: a filter cannot be taken back.
    let fd = vfs::install_seccomp(me, l.id());
    if fd < 0 { notify::put(l.id()); return fd; }
    let r = set_mode_filter(flags, fprog, Some(l.clone()));
    if r == 0 { return fd; }
    if let Some(now) = vfs::seccomp_of_fd(me, fd as usize) {
        let same = Arc::ptr_eq(&now, &l);
        notify::put(now.id());
        if same { close_opened(fd as usize); }
    }
    r
}

/// An ioctl on listener `l`, whose descriptor reference (`vfs::seccomp_of_fd`) it drops.
pub fn ioctl(l: Arc<Listener>, cmd: u32, arg: usize) -> isize {
    let _end = MustFinish::new();
    let r = match cmd {
        RECV => recv(&l, arg),
        SEND => send(&l, arg),
        ID_VALID | ID_VALID_OLD => match read_user::<u64>(arg) {
            Some(id) => if l.valid(id) { 0 } else { -2 },
            None => EFAULT,
        },
        // SECCOMP_USER_NOTIF_FD_SYNC_WAKE_UP only asks the scheduler for the same CPU.
        SET_FLAGS => if arg as u64 & !1 != 0 { EINVAL } else { 0 },
        _ if cmd & 0xffff == ADDFD_NR => add_fd(&l, arg, (cmd >> 16 & 0x3fff) as usize),
        _ => EINVAL,
    };
    notify::put(l.id());
    r
}

fn recv(l: &Listener, arg: usize) -> isize {
    let Some(old) = read_user::<[u8; NOTIF]>(arg) else { return EFAULT };
    if old.iter().any(|&b| b != 0) { return EINVAL; }
    let (id, tid, data) = match l.recv() { Ok(c) => c, Err(e) => return e };
    let n = Notif { id, pid: sched::pidns::out(tid), flags: 0, data };
    if unsafe { copy_to_user(arg, &n as *const Notif as *const u8, NOTIF) } != 0 {
        l.unrecv(id);
        return EFAULT;
    }
    0
}

fn send(l: &Listener, arg: usize) -> isize {
    let Some(r) = read_user::<Resp>(arg) else { return EFAULT };
    if r.flags & !notify::FLAG_CONTINUE != 0 { return EINVAL; }
    if r.flags & notify::FLAG_CONTINUE != 0 && (r.error != 0 || r.val != 0) { return EINVAL; }
    l.answer(r.id, r.val, r.error, r.flags)
}

fn add_fd(l: &Listener, arg: usize, size: usize) -> isize {
    if !(ADDFD..4096).contains(&size) { return EINVAL; }
    let Some(a) = read_user::<AddFd>(arg) else { return EFAULT };
    // A later version's fields must be zero.
    let mut at = ADDFD;
    while at < size {
        let mut b = [0u8; 64];
        let n = (size - at).min(b.len());
        if unsafe { copy_from_user(b.as_mut_ptr(), arg + at, n) } != 0 { return EFAULT; }
        if b.iter().any(|&b| b != 0) { return -7; } // E2BIG
        at += n;
    }
    if a.newfd_flags & !O_CLOEXEC != 0 || a.flags & !(ADDFD_SETFD | ADDFD_SEND) != 0 { return EINVAL; }
    let newfd = (a.flags & ADDFD_SETFD != 0).then_some(a.newfd);
    if a.newfd != 0 && newfd.is_none() { return EINVAL; }
    let Some(f) = net_server::PassedFile::take(sched::current_pid(), a.srcfd as usize) else { return -9 };
    l.add_fd(a.id, Box::new(f), newfd, a.newfd_flags & O_CLOEXEC != 0, a.flags & ADDFD_SEND != 0)
}
