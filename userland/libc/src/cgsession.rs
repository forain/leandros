//! Session cgroup membership, shared by /bin/login and greeter-launch.

use crate::io::{chown, close, dup3, mkdir, open, read, write, O_WRONLY};
use crate::process::{execve, exit, fork, getpid, wait4};

/// CG6: put the calling process (a login, the greeter launcher) into its own delegated cgroup,
/// `/user.slice/user-<uid>.slice/session-<pid>.scope`. The user slice is
/// owned by the user (so it can mkdir siblings and move its own processes),
/// controllers are enabled for it, and the session leaf is created owned by
/// the user too. Needs root; every step is best effort (a failure leaves the
/// session in the root cgroup, as before).
pub unsafe fn join(uid: u32, gid: u32) {
    if uid == 0 { return; }
    let mut slice = [0u8; 96];
    let mut n = 0usize;
    let push = |b: &mut [u8; 96], n: &mut usize, s: &[u8]| { b[*n..*n + s.len()].copy_from_slice(s); *n += s.len(); };
    let push_u = |b: &mut [u8; 96], n: &mut usize, mut v: u32| {
        let mut t = [0u8; 10]; let mut i = 10;
        if v == 0 { i -= 1; t[i] = b'0'; }
        while v > 0 { i -= 1; t[i] = b'0' + (v % 10) as u8; v /= 10; }
        b[*n..*n + 10 - i].copy_from_slice(&t[i..]); *n += 10 - i;
    };
    push(&mut slice, &mut n, b"/sys/fs/cgroup/user.slice/user-");
    push_u(&mut slice, &mut n, uid);
    push(&mut slice, &mut n, b".slice");
    let slice_len = n;
    let first = mkdir(slice.as_ptr(), 0o755) == 0;
    if first {
        chown(slice.as_ptr(), uid, gid);
        let mut f = slice; let mut m = slice_len;
        push(&mut f, &mut m, b"/cgroup.subtree_control");
        let fd = open(f.as_ptr(), O_WRONLY, 0);
        if fd >= 0 { let c = b"+cpu +io +memory +pids"; write(fd, c.as_ptr(), c.len()); close(fd); }
    }
    push(&mut slice, &mut n, b"/session-");
    push_u(&mut slice, &mut n, getpid() as u32);
    push(&mut slice, &mut n, b".scope");
    if mkdir(slice.as_ptr(), 0o755) != 0 { return; }
    chown(slice.as_ptr(), uid, gid);
    let mut f = slice; let mut m = n;
    push(&mut f, &mut m, b"/cgroup.procs");
    let fd = open(f.as_ptr(), O_WRONLY, 0);
    if fd >= 0 { write(fd, b"0".as_ptr(), 1); close(fd); }
}

/// Start a login session of `uid` for the calling process and all it will
/// start: writes `/proc/self/loginuid`, as pam_loginuid does. False when that
/// failed; the session then gets no input devices of its terminal.
pub unsafe fn new_login(uid: u32) -> bool {
    let mut t = [0u8; 10];
    let (mut i, mut v) = (t.len(), uid);
    loop { i -= 1; t[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    let fd = open(b"/proc/self/loginuid\0".as_ptr(), O_WRONLY, 0);
    if fd < 0 { return false; }
    let n = write(fd, t[i..].as_ptr(), t.len() - i);
    close(fd);
    n == (t.len() - i) as isize
}

/// The socket of a login's seat process.
pub struct Seat {
    path: [u8; 32],
    len: usize,
}

impl Seat {
    pub fn path(&self) -> &[u8] { &self.path[..self.len] }
}

/// Start the seat process of this login session (`/usr/libexec/leandros-seat`),
/// which opens the devices of the terminal `/dev/tty<vt>` for a compositor started
/// in it, and return its socket, for `SEATD_SOCK`. After [`new_login`], as root,
/// and before [`join`]: it is no part of the user's cgroup. It ends with the calling
/// process. None when it did not start; a compositor then opens the devices itself.
pub unsafe fn start_seat(vt: u8) -> Option<Seat> {
    const PIDFD_OPEN: usize = 434; // both architectures
    if !(1..=9).contains(&vt) { return None; }
    let me = crate::syscall::syscall2(PIDFD_OPEN, getpid() as usize, 0) as i32;
    if me < 0 { return None; }
    let pid = fork();
    if pid == 0 {
        if me != 0 { dup3(me, 0, 0); }
        let bin = b"/usr/libexec/leandros-seat\0";
        let num = [b'0' + vt, 0];
        let argv = [bin.as_ptr(), b"text\0".as_ptr(), num.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null()];
        execve(bin.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    close(me);
    if pid < 0 { return None; }
    let mut status = 0i32;
    loop {
        let r = wait4(pid, &mut status, 0, core::ptr::null_mut());
        if r == pid { break; }
        if r < 0 && crate::errno::get_errno() != 4 { return None; } // EINTR
    }
    if status != 0 { return None; }
    let dir = b"/run/leandros-seat/";
    let mut s = Seat { path: [0; 32], len: dir.len() };
    s.path[..dir.len()].copy_from_slice(dir);
    let fd = open(b"/proc/self/sessionid\0".as_ptr(), 0, 0);
    if fd < 0 { return None; }
    let n = read(fd, s.path[dir.len()..].as_mut_ptr(), s.path.len() - dir.len());
    close(fd);
    let id = s.path[dir.len()..dir.len() + n.max(0) as usize].iter().take_while(|b| b.is_ascii_digit()).count();
    if id == 0 { return None; }
    s.len += id;
    Some(s)
}
