//! `session-leandros` -- the LeandrOS session bookkeeping greetd does around a
//! real PAM session: utmpx/wtmp/lastlog records and the per-session cgroup.
//!
//! Authentication, account checks and the environment all come from real
//! Linux-PAM now (/etc/pam.d/greetd). What PAM has no module for on LeandrOS is
//! this, so the greetd patch (0005) calls it right after `pam_open_session`
//! and after `pam_close_session`. It also keeps the session's virtual terminal
//! in graphics mode, which logind does on Linux, or starts the process that does
//! and that opens the devices for the session's compositor (`leandros-seat`).

// A copy of lib/utmpx/utmpx.rs. Keep the two identical.
mod utmpx;
use std::ffi::CStr;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

/// The session has a seat process, which holds the graphics mode.
static SEAT: AtomicBool = AtomicBool::new(false);

/// The greeter's own account is not a login. Returns a variable for the
/// session's environment, if there is one.
pub fn session_open(user: &str) -> Option<String> {
    let c = std::ffi::CString::new(user).ok()?;
    let seat;
    unsafe {
        new_login(&c);
        // The terminal's session is the one just begun. Outside of the user's
        // cgroup, where the user could stop it.
        seat = start_seat();
        if seat.is_none() {
            set_graphics(true);
        }
        join_session_cgroup(&c);
        if user != "cosmic-greeter" {
            let uid = libc::getpwnam(c.as_ptr()).as_ref().map(|p| p.pw_uid).unwrap_or(0);
            utmpx::login(libc::getpid(), b"greetd", user.as_bytes(), b"", uid);
        }
    }
    seat
}

pub fn session_close() {
    // A seat process ends the graphics mode by its own end, right after this process's.
    if !SEAT.load(Ordering::Relaxed) {
        set_graphics(false);
    }
    utmpx::logout_pid(unsafe { libc::getpid() });
}

fn vt() -> u32 {
    std::env::var("XDG_VTNR").ok().and_then(|v| v.parse().ok()).unwrap_or(1)
}

/// The login's seat process (ports/sysbus, `leandros-seat`): it opens the
/// devices for the session's compositor and holds the graphics mode for as long
/// as this process lives. The variable names its socket for libseat. None when it
/// did not start, on an older kernel for one: the compositor then opens its
/// devices itself.
unsafe fn start_seat() -> Option<String> {
    let fd = libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) as i32;
    if fd < 0 {
        return None;
    }
    let me = OwnedFd::from_raw_fd(fd);
    let run = Command::new("/usr/libexec/leandros-seat").args(["graphical", &vt().to_string()]).env_clear()
        .stdin(Stdio::from(me)).stdout(Stdio::null()).status();
    match run {
        Ok(s) if s.success() => {}
        Ok(s) if s.code() == Some(3) => return None, // not turned on (`seat=1` on the kernel command line)
        Ok(s) => {
            eprintln!("greetd: leandros-seat: {s}");
            return None;
        }
        Err(e) => {
            eprintln!("greetd: leandros-seat: {e}");
            return None;
        }
    }
    let id = fs::read_to_string("/proc/self/sessionid").ok()?;
    SEAT.store(true, Ordering::Relaxed);
    Some(format!("SEATD_SOCK=/run/leandros-seat/{}", id.trim()))
}

/// KD_GRAPHICS on the session's VT (XDG_VTNR, 1 as in /etc/profile) for as long
/// as the session lasts: no console text on its screen and none of its keys to
/// the console's login, also before the compositor's first frame and while one
/// restarts. The user's compositor has no right to set it. The kernel ends it
/// when this process (greetd's session worker, root) dies.
fn set_graphics(on: bool) {
    const KDSETMODE: u32 = 0x4B3A;
    const KD_TEXT: libc::c_ulong = 0;
    const KD_GRAPHICS: libc::c_ulong = 1;
    let vt = vt();
    let node = fs::OpenOptions::new().read(true).write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(format!("/dev/tty{vt}"));
    let done = node.and_then(|f| {
        match unsafe { libc::ioctl(f.as_raw_fd(), KDSETMODE as _, if on { KD_GRAPHICS } else { KD_TEXT }) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    });
    if let Err(e) = done {
        eprintln!("greetd: tty{vt}: graphics mode {}: {e}", if on { "on" } else { "off" });
    }
}

/// A login session of its own for this process and the user's session it forks
/// (`/proc/self/loginuid`, as pam_loginuid does). The kernel lets only the
/// login session of the terminal on screen open its keyboard and mouse.
unsafe fn new_login(user: &CStr) {
    let Some(pw) = libc::getpwnam(user.as_ptr()).as_ref() else { return };
    if let Err(e) = fs::write("/proc/self/loginuid", pw.pw_uid.to_string()) {
        eprintln!("greetd: login uid: {e}");
    }
}

/// Put the calling process (greetd's session worker, which forks the user's
/// session) into `/sys/fs/cgroup/user.slice/user-<uid>.slice/session-<pid>.scope`,
/// owned by the user, as /bin/login does. Best effort.
unsafe fn join_session_cgroup(user: &CStr) {
    use std::os::unix::fs::{chown, DirBuilderExt};
    let pw = libc::getpwnam(user.as_ptr());
    if pw.is_null() || (*pw).pw_uid == 0 {
        return;
    }
    let (uid, gid) = ((*pw).pw_uid, (*pw).pw_gid);
    let slice = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice");
    if fs::DirBuilder::new().mode(0o755).create(&slice).is_ok() {
        let _ = chown(&slice, Some(uid), Some(gid));
        let _ = fs::write(format!("{slice}/cgroup.subtree_control"), "+cpu +io +memory +pids");
    }
    let scope = format!("{slice}/session-{}.scope", libc::getpid());
    if fs::DirBuilder::new().mode(0o755).create(&scope).is_ok() {
        let _ = chown(&scope, Some(uid), Some(gid));
        let _ = fs::write(format!("{scope}/cgroup.procs"), "0");
    }
}
