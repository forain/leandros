//! LeandrOS Init - userspace init program (PID 1)
//!
//! This is the first userspace program that runs and manages the system.
//! It mounts the F2FS root filesystem, pivots root, mounts /etc/fstab, then
//! supervises two logins: the graphical one (greetd -> cosmic-comp ->
//! cosmic-greeter -> COSMIC session) on the display, and a getty on the
//! serial console.

#![no_std]
#![no_main]

extern crate leandros_libc;

use leandros_libc::{
    write, STDOUT_FILENO, getpid, execve, sched_yield, mount, pivot_root, mkdir, chown, chmod,
    open, read, close, dup3, O_RDONLY, O_WRONLY, O_CREAT, O_TRUNC, O_APPEND,
    fork as libc_fork, wait4, setsid, ioctl, usleep, exit, clock_gettime, timespec, unlink,
};
#[path = "../../../lib/utmpx/utmpx.rs"]
mod utmpx;
mod memguard;
mod session;
mod rootspec;
#[path = "../../../lib/batpolicy/batpolicy.rs"]
mod batpolicy;
use leandros_libc::syscall::{nr, syscall0, syscall2, syscall3, syscall4, syscall5};

const O_CLOEXEC: usize = 0x8_0000;

const TIOCSCTTY: usize = 0x540E;

/// `vhangup(2)`: end every descriptor on the caller's controlling terminal.
/// SIGHUP, which it sends to the session leader, is ignored meanwhile.
unsafe fn vhangup() {
    #[cfg(target_arch = "x86_64")]
    const NR_VHANGUP: usize = 153;
    #[cfg(target_arch = "aarch64")]
    const NR_VHANGUP: usize = 58;
    // struct sigaction { handler, flags, restorer, mask }
    let ign: [usize; 4] = [1, 0, 0, 0];
    let mut old: [usize; 4] = [0; 4];
    const SIGHUP: usize = 1;
    syscall4(nr::RT_SIGACTION, SIGHUP, ign.as_ptr() as usize, old.as_mut_ptr() as usize, 8);
    syscall0(NR_VHANGUP);
    syscall4(nr::RT_SIGACTION, SIGHUP, old.as_ptr() as usize, 0, 8);
}

/// Before a login on the serial console: end whatever an earlier session
/// still has open on it. A child takes the terminal and hangs it up; the
/// stdio init and its services have is the system console and stays.
unsafe fn console_hangup() {
    let pid = fork();
    if pid == 0 {
        setsid();
        ioctl(0, TIOCSCTTY, 1);
        vhangup();
        exit(0);
    }
    if pid > 0 {
        let mut st = 0i32;
        wait4(pid, &mut st, 0, core::ptr::null_mut());
    }
}

// ── Text logins on VT 2..6 ───────────────────────────────────────────────────
//
// Each of /dev/tty2../dev/tty6 is a terminal of its own (servers/tty/src/vt.rs,
// "Text sessions"), reachable with Ctrl+Alt+F2..F6 from anything — the COSMIC
// session included. A login runs on each, the way agetty runs on tty2..tty6 on
// a Linux box (systemd's autovt@ starts them on demand; these are tiny, so they
// simply start at boot). Respawned when the session ends, like the serial one.

/// First and last VT that gets a text login.
const VT_LOGIN_FIRST: u8 = 2;
const VT_LOGIN_LAST: u8 = 6;
const VT_LOGINS: usize = (VT_LOGIN_LAST - VT_LOGIN_FIRST + 1) as usize;
/// A VT login that exits within this many seconds of starting, this many times
/// in a row, is not respawned again — a node that cannot be opened must not
/// turn into a fork storm.
const VT_LOGIN_QUICK_SECS: u64 = 2;
const VT_LOGIN_MAX_QUICK: u32 = 5;

/// Pid of the login (later the shell it execs) on each VT; it is also the
/// session id of that VT's session, which `sweep_strays`/`pick_victim` use to
/// leave text sessions alone. 0 = not running.
static mut VT_LOGIN_PID: [i32; VT_LOGINS] = [0; VT_LOGINS];
static mut VT_LOGIN_STARTED: [u64; VT_LOGINS] = [0; VT_LOGINS];
static mut VT_LOGIN_QUICK: [u32; VT_LOGINS] = [0; VT_LOGINS];

/// True when `sid` is the session of a text login on VT 2..6.
unsafe fn is_vt_session(sid: u32) -> bool {
    let pids = &*core::ptr::addr_of!(VT_LOGIN_PID);
    pids.iter().any(|&p| p > 0 && p as u32 == sid)
}

/// Fork a login on `/dev/ttyN`: new session, the VT as its controlling
/// terminal and stdio, then `/bin/login`. Returns the pid, or -1.
unsafe fn spawn_vt_login(n: u8) -> i32 {
    let pid = fork();
    if pid == 0 {
        setsid();
        let path: [u8; 10] = [b'/', b'd', b'e', b'v', b'/', b't', b't', b'y', b'0' + n, 0];
        const O_RDWR: i32 = 2;
        // As agetty does: root's again whatever the last session made of it,
        // then hung up, so nothing of that session shares it with this one.
        chown(path.as_ptr(), 0, 5); // group tty
        chmod(path.as_ptr(), 0o620);
        let old = open(path.as_ptr(), O_RDWR, 0);
        if old < 0 { exit(1); }
        ioctl(old, TIOCSCTTY, 1);
        vhangup();
        close(old);
        let fd = open(path.as_ptr(), O_RDWR, 0);
        if fd < 0 { exit(1); }
        ioctl(fd, TIOCSCTTY, 1);
        for t in 0..3 { if fd != t { dup3(fd, t, 0); } }
        if fd > 2 { close(fd); }
        // agetty's issue line: which terminal this is.
        let banner: [u8; 21] = [b'\r', b'\n', b'L', b'e', b'a', b'n', b'd', b'r', b'O', b'S',
                                b' ', b'(', b't', b't', b'y', b'0' + n, b')', b'\r', b'\n',
                                b'\r', b'\n'];
        write(1, banner.as_ptr(), banner.len());
        let lpath = b"/bin/login\0";
        let argv: [*const u8; 2] = [lpath.as_ptr(), core::ptr::null()];
        let envp: [*const u8; 2] = [b"TERM=linux\0".as_ptr(), core::ptr::null()];
        execve(lpath.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(1);
    }
    pid
}

/// Start (or restart) the login on VT slot `i`, unless it has been failing.
unsafe fn start_vt_login(i: usize) {
    let quick = &mut *core::ptr::addr_of_mut!(VT_LOGIN_QUICK);
    if quick[i] >= VT_LOGIN_MAX_QUICK { return; }
    let pid = spawn_vt_login(VT_LOGIN_FIRST + i as u8);
    (*core::ptr::addr_of_mut!(VT_LOGIN_PID))[i] = if pid > 0 { pid } else { 0 };
    (*core::ptr::addr_of_mut!(VT_LOGIN_STARTED))[i] = monotonic_secs();
}

/// `pid` exited: if it was a VT login, respawn it and return true.
unsafe fn reap_vt_login(pid: i32) -> bool {
    let pids = &mut *core::ptr::addr_of_mut!(VT_LOGIN_PID);
    let i = match pids.iter().position(|&p| p == pid) { Some(i) => i, None => return false };
    pids[i] = 0;
    let quick = &mut *core::ptr::addr_of_mut!(VT_LOGIN_QUICK);
    let ran = monotonic_secs().saturating_sub((*core::ptr::addr_of!(VT_LOGIN_STARTED))[i]);
    if ran < VT_LOGIN_QUICK_SECS { quick[i] += 1; } else { quick[i] = 0; }
    if quick[i] >= VT_LOGIN_MAX_QUICK {
        write_str("text login on tty");
        write_u32((VT_LOGIN_FIRST as usize + i) as u32);
        write_str(" keeps failing; not respawning it\n");
        return true;
    }
    if quick[i] > 0 { usleep(500_000); }
    start_vt_login(i);
    true
}

// ── Shutdown and reboot ──────────────────────────────────────────────────────
//
// init owns the orderly shutdown, as sysvinit/busybox init and
// systemd-shutdown do: SIGTERM (and SIGHUP/SIGCONT) to every process, a grace
// period, SIGKILL to what is left, sync, unmount / remount read-only, then
// reboot(2). The kernel's reboot(2) needs CAP_SYS_BOOT, i.e. root.
//
// Requests arrive on a stream socket, `/run/user/initctl` (sysvinit's control
// FIFO was /run/initctl; here sockets can only live on tmpfs, and /run/user is
// the tmpfs only root may create entries in, so nobody can squat the name).
// Anyone may connect; the request is authorised from the
// peer's SO_PEERCRED: root always, anyone else only if the requesting process
// belongs to a local session init supervises — the graphical login (greetd,
// the greeter and the COSMIC session under it), the serial console login, or a
// text login on tty2..6. That is logind's default polkit policy for
// org.freedesktop.login1.power-off/reboot (`allow_active=yes`: a user at the
// machine may shut it down; nobody else may). login1 (ports/sysbus) runs as
// the session user and forwards PowerOff/Reboot here; /bin/poweroff, /bin/reboot
// and /bin/halt (userland/poweroff) do the same from a shell.
//
// Protocol: one line, "poweroff", "reboot" or "halt"; one line back, "ok" (the
// shutdown begins once the connection is closed) or "denied"/"invalid".
// A fourth request, "session <pid>", changes nothing: "ok" when that process
// belongs to the active local session, else "denied". The polkit service
// (ports/sysbus) asks it for the actions Linux allows with `allow_active`.

const INITCTL_PATH: &[u8] = b"/run/user/initctl\0";

const LINUX_REBOOT_MAGIC1: usize = 0xfee1_dead;
const LINUX_REBOOT_MAGIC2: usize = 672_274_793;
const LINUX_REBOOT_CMD_RESTART: usize = 0x0123_4567;
const LINUX_REBOOT_CMD_HALT: usize = 0xCDEF_0123;
const LINUX_REBOOT_CMD_POWER_OFF: usize = 0x4321_FEDC;
const LINUX_REBOOT_CMD_CAD_OFF: usize = 0;

/// Grace period between SIGTERM and SIGKILL (sysvinit's default is 5 s;
/// systemd waits up to 90 s per unit, which a VM has no use for).
const SHUTDOWN_TERM_GRACE_MS: u64 = 5000;
const SHUTDOWN_KILL_GRACE_MS: u64 = 3000;

#[derive(Clone, Copy, PartialEq)]
enum PowerAction { PowerOff, Reboot, Halt }

impl PowerAction {
    fn name(self) -> &'static str {
        match self { PowerAction::PowerOff => "power-off", PowerAction::Reboot => "reboot", PowerAction::Halt => "halt" }
    }
}

/// Bind and listen on `/run/user/initctl` (non-blocking, mode 0666). -1 on failure.
unsafe fn initctl_listen() -> i32 {
    const AF_UNIX: usize = 1;
    const SOCK_STREAM: usize = 1;
    const SOCK_NONBLOCK: usize = 0x800;
    const AT_FDCWD: usize = -100isize as usize;
    unlink(INITCTL_PATH.as_ptr());
    let fd = syscall3(nr::SOCKET, AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | O_CLOEXEC, 0) as i32;
    if fd < 0 {
        write_str("WARNING: initctl: socket failed; power-off requests unavailable\n");
        return -1;
    }
    let mut addr = [0u8; 110];
    addr[0] = AF_UNIX as u8; // sa_family (little-endian u16)
    let plen = INITCTL_PATH.len(); // includes the NUL
    addr[2..2 + plen].copy_from_slice(INITCTL_PATH);
    let mut r = syscall3(nr::BIND, fd as usize, addr.as_ptr() as usize, 2 + plen);
    if r == 0 { r = syscall2(nr::LISTEN, fd as usize, 8); }
    if r < 0 {
        write_str("WARNING: initctl: bind/listen on /run/user/initctl failed (errno ");
        write_u32((-r) as u32);
        write_str("); power-off requests unavailable\n");
        close(fd);
        return -1;
    }
    syscall4(nr::FCHMODAT, AT_FDCWD, INITCTL_PATH.as_ptr() as usize, 0o666, 0);
    fd
}

/// A connection to the control socket whose request line is not complete yet.
#[derive(Clone, Copy)]
struct CtlClient { fd: i32, pid: u32, uid: u32, have_cred: bool, since: u64, buf: [u8; 32], n: usize }

/// Waiting connections in all, and of one user; root's take the place of another user's.
const CTL_CLIENTS: usize = 8;
const CTL_PER_USER: usize = 2;
/// A client writes its line right after connecting; a slow one gets this long.
const CTL_WAIT_MS: u64 = 500;
static mut CTL_PENDING: [Option<CtlClient>; CTL_CLIENTS] = [None; CTL_CLIENTS];

/// Serve the control socket without ever waiting for a client. Returns the action when an
/// authorised request came in (after answering "ok" and closing the connection).
unsafe fn initctl_poll(ctl: i32, dm_pid: i32, login_pid: i32) -> Option<PowerAction> {
    let pending = &mut *core::ptr::addr_of_mut!(CTL_PENDING);
    for _ in 0..CTL_CLIENTS {
        let Some(c) = ctl_accept(ctl) else { break };
        let same = pending.iter().flatten().filter(|p| p.uid == c.uid).count();
        let slot = match pending.iter().position(|p| p.is_none()) {
            Some(i) if c.uid == 0 || same < CTL_PER_USER => i,
            None if c.uid == 0 => pending.iter().position(|p| p.is_some_and(|p| p.uid != 0)).unwrap_or(0),
            _ => { close(c.fd); continue; }
        };
        if let Some(old) = pending[slot].replace(c) { close(old.fd); }
    }
    for slot in pending.iter_mut() {
        let Some(c) = slot else { continue };
        let mut done = false;
        while c.n < c.buf.len() && !done {
            let r = read(c.fd, c.buf.as_mut_ptr().add(c.n), c.buf.len() - c.n);
            if r < 0 { break; }
            c.n += r as usize;
            done = r == 0 || c.buf[..c.n].contains(&b'\n');
        }
        if done || c.n == c.buf.len() || monotonic_ms().saturating_sub(c.since) >= CTL_WAIT_MS {
            let c = *c;
            *slot = None;
            let action = ctl_request(&c, dm_pid, login_pid);
            if action.is_some() { return action; }
        }
    }
    None
}

unsafe fn ctl_accept(ctl: i32) -> Option<CtlClient> {
    const SOCK_NONBLOCK: usize = 0x800;
    let c = syscall4(nr::ACCEPT4, ctl as usize, 0, 0, SOCK_NONBLOCK | O_CLOEXEC) as i32;
    if c < 0 { return None; }
    // struct ucred { pid_t pid; uid_t uid; gid_t gid; }
    let mut cred = [0u32; 3];
    let mut clen: u32 = 12;
    const SOL_SOCKET: usize = 1;
    const SO_PEERCRED: usize = 17;
    let have_cred = syscall5(nr::GETSOCKOPT, c as usize, SOL_SOCKET, SO_PEERCRED,
                             cred.as_mut_ptr() as usize, &mut clen as *mut u32 as usize) == 0;
    // Without credentials the caller counts as nobody.
    let uid = if have_cred { cred[1] } else { u32::MAX };
    Some(CtlClient { fd: c, pid: cred[0], uid, have_cred, since: monotonic_ms(), buf: [0; 32], n: 0 })
}

/// Answer a request line (possibly incomplete) and close the connection.
unsafe fn ctl_request(client: &CtlClient, dm_pid: i32, login_pid: i32) -> Option<PowerAction> {
    let (c, pid, uid, have_cred) = (client.fd, client.pid, client.uid, client.have_cred);
    let line = &client.buf[..client.n];
    let line = match line.iter().position(|&b| b == b'\n') { Some(i) => &line[..i], None => line };
    if let Some(pid) = line.strip_prefix(b"session ") {
        let yes = !pid.is_empty() && pid.iter().all(|b| b.is_ascii_digit())
            && parse_u32(pid).map_or(false, |p| in_active_session(p, dm_pid, login_pid));
        let answer: &[u8] = if yes { b"ok\n" } else { b"denied\n" };
        write(c, answer.as_ptr(), answer.len());
        close(c);
        return None;
    }
    let action = match line {
        b"poweroff" => Some(PowerAction::PowerOff),
        b"reboot" => Some(PowerAction::Reboot),
        b"halt" => Some(PowerAction::Halt),
        _ => None,
    };
    let action = match action {
        Some(a) => a,
        None => {
            write(c, b"invalid\n".as_ptr(), 8);
            close(c);
            return None;
        }
    };
    let allowed = have_cred && (uid == 0 || in_local_session(pid, dm_pid, login_pid));
    // One write(): piecewise writes let a kernel console line land mid-sentence
    // and break the "<action> requested by pid" text the power tests look for.
    let mut line_buf = [0u8; 160];
    let mut ln = 0usize;
    let mut put = |b: &[u8]| {
        let k = b.len().min(line_buf.len() - ln);
        line_buf[ln..ln + k].copy_from_slice(&b[..k]);
        ln += k;
    };
    let put_u32 = |n: u32, put: &mut dyn FnMut(&[u8])| {
        let mut d = [0u8; 10];
        let mut i = 10usize;
        let mut v = n;
        loop {
            i -= 1;
            d[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 { break; }
        }
        put(&d[i..]);
    };
    put(b"[init] ");
    put(action.name().as_bytes());
    put(b" requested by pid ");
    put_u32(pid, &mut put);
    put(b" (uid ");
    put_u32(uid, &mut put);
    put(if allowed { &b"): authorised\n"[..] } else { &b"): DENIED (not root, not in a local session)\n"[..] });
    write(STDOUT_FILENO, line_buf.as_ptr(), ln);
    if !allowed {
        write(c, b"denied\n".as_ptr(), 7);
        close(c);
        return None;
    }
    write(c, b"ok\n".as_ptr(), 3);
    close(c);
    Some(action)
}

/// True when `pid` descends from a login init supervises: the graphical chain
/// (`dm_pid`), the serial login (`login_pid`), or a VT login — or is in one of
/// those sessions (a process that daemonised away from its parent keeps its
/// session id unless it called setsid itself).
unsafe fn in_local_session(pid: u32, dm_pid: i32, login_pid: i32) -> bool {
    let is_login = |p: u32| -> bool {
        (dm_pid > 0 && p == dm_pid as u32) || (login_pid > 0 && p == login_pid as u32)
            || (*core::ptr::addr_of!(VT_LOGIN_PID)).iter().any(|&v| v > 0 && v as u32 == p)
    };
    let mut p = pid;
    let mut depth = 0;
    while p > 1 && depth < 64 {
        if is_login(p) { return true; }
        let (_state, ppid, _pgid, sid) = match proc_stat(p) { Some(v) => v, None => return false };
        // A login's pid is its session id (it called setsid()).
        if sid > 1 && is_login(sid) { return true; }
        p = ppid;
        depth += 1;
    }
    false
}

/// The VT the graphical login runs on (`XDG_VTNR` in ports/greetd/data/profile).
const DM_VT: u32 = 1;

/// The VT on the screen, or `None` when there are no VTs.
unsafe fn foreground_vt() -> Option<u32> {
    const VT_GETSTATE: usize = 0x5603;
    const O_NOCTTY: i32 = 0o400;
    let fd = open(b"/dev/tty0\0".as_ptr(), O_NOCTTY | O_CLOEXEC as i32, 0);
    if fd < 0 { return None; }
    // struct vt_stat { unsigned short v_active, v_signal, v_state; }
    let mut st = [0u16; 3];
    let r = syscall3(nr::IOCTL, fd as usize, VT_GETSTATE, st.as_mut_ptr() as usize);
    close(fd);
    if r == 0 { Some(st[0] as u32) } else { None }
}

struct ProcFs;

impl session::Procs for ProcFs {
    fn stat(&self, pid: u32) -> Option<(u32, u32)> {
        unsafe { proc_stat(pid) }.map(|(_, ppid, _, sid)| (ppid, sid))
    }

    fn uid(&self, pid: u32) -> Option<u32> {
        unsafe { proc_uid(pid) }
    }

    fn login(&self, pid: u32) -> Option<u32> {
        let mut path = [0u8; 32];
        let mut p = 0;
        for &b in b"/proc/" { path[p] = b; p += 1; }
        p += fmt_u32(&mut path[p..], pid);
        for &b in b"/sessionid\0" { path[p] = b; p += 1; }
        let mut buf = [0u8; 16];
        let n = unsafe { read_file(&path[..p], &mut buf) };
        parse_u32(buf[..n].trim_ascii()).filter(|&id| id != u32::MAX)
    }

    fn any(&self, f: &mut dyn FnMut(u32) -> bool) -> bool {
        let fd = unsafe { open(b"/proc\0".as_ptr(), O_RDONLY, 0) };
        if fd < 0 { return false; }
        #[repr(align(8))]
        struct Buf([u8; 2048]);
        let mut buf = Buf([0; 2048]);
        let mut found = false;
        while !found {
            let n = unsafe { syscall3(nr::GETDENTS64, fd as usize, buf.0.as_mut_ptr() as usize, buf.0.len()) } as isize;
            if n <= 0 { break; }
            let mut rest = &buf.0[..n as usize];
            // struct linux_dirent64 { u64 ino; s64 off; u16 reclen; u8 type; char name[]; }
            while rest.len() > 19 && !found {
                let len = u16::from_ne_bytes([rest[16], rest[17]]) as usize;
                if len <= 19 || len > rest.len() { break; }
                let name = &rest[19..len];
                let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
                rest = &rest[len..];
                found = parse_u32(name).map_or(false, |q| f(q));
            }
        }
        unsafe { close(fd) };
        found
    }
}

/// `session::in_active_session` of this boot.
unsafe fn in_active_session(pid: u32, dm_pid: i32, login_pid: i32) -> bool {
    let seats = session::Seats {
        init: getpid() as u32,
        dm_pid,
        login_pid,
        vt_logins: &*core::ptr::addr_of!(VT_LOGIN_PID),
        first_vt: VT_LOGIN_FIRST as u32,
        dm_vt: DM_VT,
        foreground: foreground_vt(),
    };
    session::in_active_session(&ProcFs, &seats, pid)
}

/// Reap whatever has exited, and report whether anything but init is left
/// (`kill(-1, 0)`: ESRCH once nothing is).
unsafe fn reap_and_count_left() -> bool {
    const WNOHANG: i32 = 1;
    let mut status = 0i32;
    while wait4(-1, &mut status, WNOHANG, core::ptr::null_mut()) > 0 {}
    syscall2(nr::KILL, -1isize as usize, 0) == 0
}

/// Wait up to `ms` for every other process to exit. True if they all did.
unsafe fn wait_all_gone(ms: u64) -> bool {
    let start = monotonic_ms();
    loop {
        if !reap_and_count_left() { return true; }
        if monotonic_ms().saturating_sub(start) >= ms { return false; }
        usleep(50_000);
    }
}

/// SIGUSR2 is the kernel's "power off now" request to init (critical temperature, `hw_protection_poweroff`;
/// sysvinit/busybox use it the same way), SIGINT is Ctrl-Alt-Del. Init has no signal handlers: the signals are blocked
/// from the start (a blocked signal is never dropped for a namespace init) and the main loop polls `rt_sigpending`.
const SIGUSR2_BIT: u64 = 1 << 11;
const SIGINT_BIT: u64 = 1 << 1;

unsafe fn requests_block() {
    const SIG_BLOCK: usize = 0;
    let set: u64 = SIGUSR2_BIT | SIGINT_BIT;
    syscall4(nr::RT_SIGPROCMASK, SIG_BLOCK, &set as *const u64 as usize, 0, 8);
}

unsafe fn requests_unblock() {
    const SIG_UNBLOCK: usize = 1;
    let set: u64 = SIGUSR2_BIT | SIGINT_BIT;
    syscall4(nr::RT_SIGPROCMASK, SIG_UNBLOCK, &set as *const u64 as usize, 0, 8);
}

unsafe fn request_pending(bit: u64) -> bool {
    let mut set: u64 = 0;
    syscall2(nr::RT_SIGPENDING, &mut set as *mut u64 as usize, 8);
    set & bit != 0
}

// ── Critical battery ─────────────────────────────────────────────────────────
//
// What upower does (low 20 %, critical 10 %, action 5 %), done here because init is the one
// process that is always up: with nobody logged in, without a desktop, with sysbus dead. `batpolicy` (lib/batpolicy,
// host-tested) decides; the `leandros-sysbus upower` service runs the same policy to report WarningLevel over D-Bus
// (that is what COSMIC shows its notification for). At the action level the grace period is `batpolicy::GRACE_MS`; a
// charger returning cancels it; the end is the normal orderly shutdown (`shutdown_system`). The kernel watches the same
// readings as a backstop and signals init if the level has been held for 60 s without a shutdown starting.

static mut BAT_POL: batpolicy::Policy = batpolicy::Policy::new(batpolicy::GRACE_MS);
static mut BAT_NEXT_MS: u64 = 0;
const BAT_POLL_MS: u64 = 2_000;

/// Read `/sys/class/power_supply/<dev>/<attr>` into `buf`; the text without the trailing newline.
unsafe fn ps_attr<'a>(dev: &[u8], attr: &[u8], buf: &'a mut [u8; 64]) -> Option<&'a str> {
    let mut path = [0u8; 96];
    let prefix = b"/sys/class/power_supply/";
    let mut n = 0;
    for part in [&prefix[..], dev, &b"/"[..], attr] {
        if n + part.len() >= path.len() { return None; }
        path[n..n + part.len()].copy_from_slice(part);
        n += part.len();
    }
    let got = read_file(&path[..n + 1], buf);
    if got == 0 { return None; }
    core::str::from_utf8(&buf[..got]).ok().map(|t| t.trim())
}

unsafe fn ps_num(dev: &[u8], attr: &[u8]) -> Option<u64> {
    let mut b = [0u8; 64];
    ps_attr(dev, attr, &mut b)?.parse::<u64>().ok()
}

unsafe fn battery_tick(ctl: i32) {
    let now = monotonic_ms();
    if now < BAT_NEXT_MS { return; }
    BAT_NEXT_MS = now + BAT_POLL_MS;
    let mut bats = [batpolicy::Bat { present: false, status: batpolicy::Status::Unknown, capacity: None, full: 0 }; 4];
    let mut n = 0;
    let mut first_pct = 0u32;
    for i in 0..4u8 {
        let name = [b'B', b'A', b'T', b'0' + i];
        let mut b = [0u8; 64];
        if ps_attr(&name, b"present", &mut b) != Some("1") { continue; }
        let mut sb = [0u8; 64];
        let status = batpolicy::Status::parse(ps_attr(&name, b"status", &mut sb).unwrap_or(""));
        let capacity = ps_num(&name, b"capacity").map(|c| c.min(u32::MAX as u64) as u32);
        let full = ps_num(&name, b"energy_full").or_else(|| ps_num(&name, b"charge_full")).unwrap_or(0);
        if n == 0 { first_pct = capacity.unwrap_or(0); }
        bats[n] = batpolicy::Bat { present: true, status, capacity, full };
        n += 1;
    }
    let ac_online = ps_num(b"AC", b"online") == Some(1);
    let sample = batpolicy::Sample { bats: &bats[..n], ac_online, uptime_ms: now };
    let pol = &mut *core::ptr::addr_of_mut!(BAT_POL);
    match pol.step(now, &sample) {
        batpolicy::Event::Armed => {
            write_str("[init] battery at ");
            write_u32(first_pct);
            write_str("% and discharging: power-off in 20 s unless the charger returns\n");
        }
        batpolicy::Event::Cancelled => write_str("[init] battery power-off cancelled (charger back or charge recovered)\n"),
        batpolicy::Event::Fire => {
            write_str("[init] battery critical (");
            write_u32(first_pct);
            write_str("%) and still draining after 20 s: power-off\n");
            shutdown_system(PowerAction::PowerOff, ctl);
        }
        batpolicy::Event::None => {}
    }
}

/// The orderly shutdown. Never returns.
unsafe fn shutdown_system(action: PowerAction, ctl: i32) -> ! {
    const SIGHUP: usize = 1;
    const SIGKILL: usize = 9;
    const SIGTERM: usize = 15;
    const SIGCONT: usize = 18;
    const MS_RDONLY: usize = 1;
    const MS_REMOUNT: usize = 32;
    let t0 = monotonic_ms();
    write_str("\n[init] System is going down for ");
    write_str(action.name());
    write_str(" NOW\n");
    close(ctl);
    unlink(INITCTL_PATH.as_ptr());
    unlink(DM_PID_FILE.as_ptr());

    // 1. SIGTERM everyone (systemd-shutdown also sends SIGCONT so stopped
    //    jobs can act on it, and SIGHUP — what a hung-up terminal sends —
    //    since interactive shells ignore SIGTERM).
    write_str("[init] Sending SIGTERM to remaining processes...\n");
    let nr_kill = |sig: usize| syscall2(nr::KILL, -1isize as usize, sig);
    nr_kill(SIGTERM);
    nr_kill(SIGHUP);
    nr_kill(SIGCONT);
    if !wait_all_gone(SHUTDOWN_TERM_GRACE_MS) {
        // 2. SIGKILL what ignored it.
        write_str("[init] Sending SIGKILL to remaining processes...\n");
        nr_kill(SIGKILL);
        if !wait_all_gone(SHUTDOWN_KILL_GRACE_MS) {
            write_str("[init] WARNING: some processes survived SIGKILL\n");
        }
    }
    write_str("[init] all processes stopped after ");
    write_u32(monotonic_ms().saturating_sub(t0) as u32);
    write_str(" ms\n");

    // 3. sync, then unmount every other f2fs volume and remount / read-only
    //    (each commits a clean-unmount checkpoint). Forced: a file that is
    //    still open or mapped for writing (a process that survived SIGKILL) must not
    //    leave the volume unclean.
    const FORCE_RO: &[u8] = b"f2fs_ro=force\0";
    write_str("[init] Syncing filesystems...\n");
    syscall0(nr::SYNC);
    let count = leandros_libc::devinfo::mounts_count();
    let mut i = if count > 0 { count as usize } else { 0 };
    while i > 0 {
        i -= 1;
        let m = match leandros_libc::devinfo::mounts_info(i) { Some(m) => m, None => continue };
        if m.fstype() != b"f2fs" { continue; }
        let mut path = [0u8; 33];
        let mp = m.mountpoint();
        if mp.is_empty() { continue; } // covered by another mount: the kernel ends that volume itself
        path[..mp.len()].copy_from_slice(mp);
        if mp == b"/" {
            write_str("[init] Remounting / read-only\n");
            if syscall5(nr::MOUNT, 0, path.as_ptr() as usize, 0, MS_REMOUNT | MS_RDONLY, FORCE_RO.as_ptr() as usize) < 0 {
                write_str("[init] WARNING: remount of / read-only failed\n");
            }
        } else {
            write_str("[init] Unmounting ");
            out_bytes(&mp[..mp.len()]);
            write_str("\n");
            if syscall2(nr::UMOUNT2, path.as_ptr() as usize, 0) < 0 {
                syscall5(nr::MOUNT, 0, path.as_ptr() as usize, 0, MS_REMOUNT | MS_RDONLY, FORCE_RO.as_ptr() as usize);
            }
        }
    }

    // 4. Hand the machine to the kernel.
    let cmd = match action {
        PowerAction::PowerOff => LINUX_REBOOT_CMD_POWER_OFF,
        PowerAction::Reboot => LINUX_REBOOT_CMD_RESTART,
        PowerAction::Halt => LINUX_REBOOT_CMD_HALT,
    };
    let r = syscall4(nr::REBOOT, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, cmd, 0);
    // Only reached if the kernel refused; init must never exit.
    write_str("[init] ERROR: reboot(2) failed: ");
    write_u32((-r) as u32);
    write_str("\n");
    loop { usleep(1_000_000); }
}


// ── Console keymap ───────────────────────────────────────────────────────────

/// Run `/bin/loadkmap --vconsole` and wait for it (it is a few hundred
/// ioctls). Its absence is not an error: an image without it keeps the
/// built-in map.
unsafe fn vconsole_setup() {
    let path = b"/bin/loadkmap\0";
    let arg1 = b"--vconsole\0";
    let pid = fork();
    if pid == 0 {
        let argv: [*const u8; 3] = [path.as_ptr(), arg1.as_ptr(), core::ptr::null()];
        let envp: [*const u8; 1] = [core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(0);
    }
    if pid > 0 {
        let mut status = 0i32;
        wait4(pid, &mut status, 0, core::ptr::null_mut());
    }
}

/// What USB the kernel found, printed right above the first login prompt: on
/// a real machine the boot log has scrolled off the console by then, and
/// "is my keyboard even seen?" is the first question. Nothing is printed (and
/// nothing forked) when there are no USB devices, i.e. on every default QEMU
/// boot. Returns whether anything was printed.
unsafe fn usb_summary() -> bool {
    if leandros_libc::devinfo::usbdev_count() <= 0 { return false; }
    let path = b"/bin/lsusb\0";
    let arg1 = b"--summary\0";
    let pid = fork();
    if pid == 0 {
        let argv: [*const u8; 3] = [path.as_ptr(), arg1.as_ptr(), core::ptr::null()];
        let envp: [*const u8; 1] = [core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(0);
    }
    if pid > 0 {
        let mut status = 0i32;
        wait4(pid, &mut status, 0, core::ptr::null_mut());
    }
    true
}

/// After the console was repainted under a waiting login (the failed
/// graphical start clears VT 1): the USB summary again, then the prompt the
/// waiting login printed before the repaint, so the screen ends where the
/// user can type. Only when there are USB devices, i.e. never on a default
/// QEMU boot, whose serial harnesses expect exactly one prompt.
unsafe fn usb_summary_after_repaint(login_pid: i32) {
    if usb_summary() && login_pid > 0 {
        write_str("login: ");
    }
}

// ── Graphical login ──────────────────────────────────────────────────────────
//
// The default login is graphical: greetd drives cosmic-comp in kiosk mode with
// cosmic-greeter as its client, and a successful login hands off to a COSMIC
// session (ports/greetd, ports/cosmic-greeter). init owns that chain the way it
// owns the serial getty: forked once, supervised, respawned when it exits.
//
// The serial getty loop stays. A serial `login:` is what the QEMU driver and
// every test harness talk to, and it is also the recovery path when the
// graphical stack is broken — exactly the arrangement Linux has with a display
// manager on the seat and agetty on ttyS0.

/// The launcher the graphical login runs through. `/bin/greeter-real` exports
/// the render environment (`/bin/greeter-env`) and execs `/bin/greetd`; it is
/// the same script a hand-started greeter uses, so the two paths cannot drift.
const DM_LAUNCHER: &[u8] = b"/bin/greeter-real\0";
const DM_SHELL: &[u8] = b"/bin/sh\0";
/// The daemon itself. Its absence (an image built without the greetd
/// artifacts) means "text login", not an error.
const DM_DAEMON: &[u8] = b"/bin/greetd\0";
const DM_CONFIG: &[u8] = b"/etc/greetd/greetd.conf\0";
/// Opt-out marker: when this file exists the boot lands on the serial/text
/// login only. Persistent across boots (it lives on the root f2fs), so a
/// test image can be switched with one `touch` from a root shell.
const DM_TEXT_LOGIN_MARKER: &[u8] = b"/etc/leandros/text-login\0";
/// Where the greeter chain's stdout/stderr go. greetd runs with `vt = "none"`
/// and passes its own stdio to the greeter and to the session, so this one
/// file carries cosmic-comp, cosmic-greeter, cosmic-session and every applet.
/// It is not the console on purpose: the framebuffer console is what the
/// compositor is about to draw over, and painting thousands of tracing lines
/// into it costs a full-surface memmove per scrolled line.
const DM_LOG: &[u8] = b"/var/log/greetd.log\0";
/// The previous generation, kept when `DM_LOG` reaches `DM_LOG_CAP`.
const DM_LOG_OLD: &[u8] = b"/var/log/greetd.log.1\0";
const DM_LOG_OLD2: &[u8] = b"/var/log/greetd.log.2\0";
const DM_LOG_OLD3: &[u8] = b"/var/log/greetd.log.3\0";
/// Size cap of one log generation. The chain writes through a pipe to a
/// logger child (`run_dm_logger`), which rotates at this size, so the log
/// costs at most two generations of disk however hard something spams it.
/// A cosmic-panel spinning on a dead Wayland connection (virgl, 2026-09-25)
/// wrote 8.4 M lines, over a gigabyte, before the guest died.
const DM_LOG_CAP: usize = 4 << 20;
const DM_PID_FILE: &[u8] = b"/run/greetd-init.pid\0";
/// Respawn spacing and ceiling. A greeter chain that dies at once (a missing
/// library, a compositor that cannot open the GPU) must not become a fork
/// storm on the same console the serial login is trying to use.
///
/// The delay doubles on every death that follows a short run — 3, 6, 12, 24,
/// then 30 s — and drops back to 3 s once a chain has stayed up for
/// `DM_STABLE_SECS`: a greeter that crashed once after an hour is restarted
/// promptly, one that dies on every start is throttled to the cap, and the
/// respawn ceiling counts only consecutive short-lived runs.
const DM_RESPAWN_DELAY_US: u32 = 3_000_000;
const DM_RESPAWN_DELAY_MAX_US: u32 = 30_000_000;
const DM_STABLE_SECS: u64 = 60;
const DM_MAX_RESPAWNS: u32 = 20;
/// greeter-real's "no GPU renderer" refusal (EX_CONFIG); see ports/greetd/data/gpu-env.
const DM_EXIT_NO_GPU: i32 = 78;

#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *const *const u8, _envp: *const *const u8) -> i32 {
    requests_block();
    sched_yield();
    write_str("LeandrOS Init (PID 1) starting...\n");

    write_str("Init PID: ");
    write_u32(getpid() as u32);
    write_str("\n");

    // 1. Mount the F2FS root. `/dev/root` is resolved by the kernel (root= on
    // the command line, else QEMU's vdb, else the one removable f2fs volume).
    // `leandros.live=1` (the release ISO): the medium is never written, see mount_live_root.
    let live = cmdline_has(b"leandros.live=1");
    write_str(if live { "Mounting the live root: /dev/root read-only, changes in memory...\n" }
              else { "Mounting F2FS root /dev/root to /mnt...\n" });
    if !(if live { mount_live_root() } else { mount_root(b"/mnt\0", 0) }) {
        write_str("ERROR: Failed to mount the root filesystem to /mnt!\n");
        root_failed(false);
        // Park without burning a CPU (there is nothing to run without a root).
        loop { usleep(1_000_000); }
    }
    write_str("F2FS mounted successfully at /mnt!\n");

    // 1b. Keep this kernel's modules loadable by name when the disk root has
    // no /lib/modules/<build-id> (see stage_modules).
    stage_modules();

    // 2. Create old_root directory on F2FS mount for pivoting
    mkdir(b"/mnt/old_root\0".as_ptr(), 0o755);

    // 4. Pivot root to F2FS mounted filesystem
    write_str("Pivoting root to /mnt (old root at /mnt/old_root)...\n");
    let pivot_res = pivot_root(b"/mnt\0".as_ptr(), b"/mnt/old_root\0".as_ptr());
    if pivot_res < 0 {
        write_str("ERROR: pivot_root failed!\n");
        root_failed(true);
        loop { sched_yield(); }
    }
    write_str("pivot_root successful! Root is now F2FS.\n");

    // 4a. The live session's own settings, before /etc/fstab is read and before any login.
    if live { live_hook(); }

    // 4b. Mount anything else listed in /etc/fstab (the "/" entry was just
    // handled above by the hardcoded bootstrap mount — fstab can't drive
    // that one since fstab itself lives on the filesystem being mounted).
    mount_from_fstab();

    // 4b'. cgroup2 at /sys/fs/cgroup, as distros do at boot (podman and
    // systemd-style tools look for it). nsdelegate makes a cgroup namespace
    // a delegation boundary. Failure only costs the cgroup tree.
    if mount(b"none\0".as_ptr(), b"/sys/fs/cgroup\0".as_ptr(), b"cgroup2\0".as_ptr(), 0,
             b"nsdelegate\0".as_ptr()) < 0 {
        write_str("WARNING: mounting cgroup2 on /sys/fs/cgroup failed\n");
    } else {
        // Enable every controller cgroupfs implements (cpu io memory pids) for
        // children of the root and of user.slice, as systemd does, so a
        // container runtime's cgroup gets pids.max and friends.
        let ctl = b"+cpu +io +memory +pids";
        if !cg_write(b"/sys/fs/cgroup/cgroup.subtree_control\0", ctl) {
            write_str("WARNING: enabling cgroup controllers failed\n");
        }
        mkdir(b"/sys/fs/cgroup/user.slice\0".as_ptr(), 0o755);
        cg_write(b"/sys/fs/cgroup/user.slice/cgroup.subtree_control\0", ctl);
    }

    // 4c. One XDG runtime directory per account, owned by it, before any login
    // can need one.
    seed_runtime_dirs();

    // 4c''. Pad short /etc/shadow records (older images) to nine fields so PAM's
    // unix_chkpwd (musl getspnam) can read them: no lockout after an upgrade.
    shadow_fix();

    // 4c'. The boot ESP's per-boot hook (userland/espctl): a one-shot trial
    // kernel that got this far makes the fallback entry the default again,
    // and ESP /leandros/authorized_keys is merged into root's keys. Before
    // sshd, which reads those keys.
    esp_boot_hook();

    // 4d. Console keymap: what systemd-vconsole-setup does with
    // /etc/vconsole.conf KEYMAP= before the first getty. /bin/loadkmap reads
    // the file itself and does nothing when there is no KEYMAP= (the kernel's
    // built-in map is Linux's default US one). Before any login, so tty2..6
    // and the serial getty start with the configured layout.
    vconsole_setup();

    spawn_netctl_stamper();
    spawn_dhcp6_duid();
    if daemon_wanted(4) { daemon_start(4); }
    if daemon_wanted(5) { daemon_start(5); }
    start_bthid_early();
    // Service supervisor (runit), before sshd: it owns sshd when /etc/service/sshd is enabled.
    if daemon_wanted(6) {
        write_str("starting runsvdir (/etc/service)\n");
        daemon_start(6);
    }

    // 5. Graphical login, when the image carries one and nothing opted out.
    // /run is on the persistent root, so a pid file from an earlier boot
    // would name whatever process now has that pid (a `kill $(cat ...)` then
    // hits the serial login shell). It names a live greetd or nothing.
    unlink(DM_PID_FILE.as_ptr());
    let graphical = graphical_login_wanted();
    let (mut dm_pid, mut dm_logger) = if graphical { spawn_display_manager() } else { (0, 0) };
    let mut dm_respawns: u32 = 0;
    // greetd exited 78 while the NVIDIA card was still probing: retried once.
    let mut dm_nv_retried = false;
    let mut dm_delay_us: u32 = DM_RESPAWN_DELAY_US;
    let mut dm_started: u64 = monotonic_secs();

    // 6. Supervisor loop. The serial getty is respawned every time it exits so
    // a login shell that exits (or a crashing login) always gets a new console
    // session rather than leaving init with no controlling tty; the graphical
    // login is respawned the same way, with spacing and a ceiling. wait4(-1)
    // also reaps any orphan reparented to init, which is simply ignored.
    // Fresh utmp, BOOT_TIME and RUN_LVL records (wtmp keeps the history).
    utmpx::boot();
    if daemon_wanted(3) { daemon_start(3); }
    write_str("Starting getty loop...\n");
    autorun();
    net_autorun();
    ec2_firstboot();
    autorun_snd();
    autorun_i915();
    // The SSH server (userland/sshd), on 0.0.0.0:22 by default.
    let mut sshd_quick_exits: u32 = 0;
    let mut sshd_started: u64 = monotonic_secs();
    if sshd_wanted() && svc_owns_sshd() {
        write_str("sshd: supervised by runit (/etc/service/sshd)\n");
    } else if sshd_wanted() {
        write_str("starting sshd (/usr/sbin/sshd)\n");
        spawn_sshd();
    }
    let _ = usb_summary();
    let mut login_pid: i32 = spawn_login();
    for i in 0..VT_LOGINS { start_vt_login(i); }
    let mut guard = memguard::MemGuard::new();
    // Power-off/reboot requests (`/run/user/initctl`, see `initctl_poll`). Ctrl-
    // Alt-Del goes to init as SIGINT from now on, as every Linux init asks.
    let ctl = initctl_listen();
    syscall4(nr::REBOOT, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, LINUX_REBOOT_CMD_CAD_OFF, 0);
    // `thermal.test_noinit=1` (test knob): init ignores SIGUSR2 and a critical battery, so the kernel's fallback power-off is exercised.
    let usr2_ignored = cmdline_has(b"thermal.test_noinit=1");
    if usr2_ignored { write_str("[init] thermal.test_noinit=1: ignoring SIGUSR2 and the battery\n"); }
    loop {
        if !usr2_ignored && request_pending(SIGUSR2_BIT) {
            write_str("[init] SIGUSR2 from the kernel (critical temperature or battery): power-off\n");
            shutdown_system(PowerAction::PowerOff, ctl);
        }
        if request_pending(SIGINT_BIT) {
            write_str("[init] Ctrl-Alt-Del: reboot\n");
            shutdown_system(PowerAction::Reboot, ctl);
        }
        if ctl >= 0 {
            if let Some(action) = initctl_poll(ctl, dm_pid, login_pid) {
                shutdown_system(action, ctl);
            }
        }
        if !usr2_ignored { battery_tick(ctl); }
        let mut status = 0i32;
        // WNOHANG and a short sleep instead of a blocking wait4, so the
        // memory-pressure guard gets to run while nothing exits.
        const WNOHANG: i32 = 1;
        let pid = wait4(-1, &mut status, WNOHANG, core::ptr::null_mut());
        if pid == 0 {
            bt_services();
            daemon_tick();
            if dm_pid > 0 { mem_guard(&mut guard, dm_pid, login_pid, dm_logger); }
            usleep(250_000);
            continue;
        }
        utmpx::logout_pid(pid);
        if pid == dm_logger {
            dm_logger = 0;
            continue;
        }
        if pid <= 0 {
            // No children at all (both spawns failed): back off and retry.
            usleep(1_000_000);
            if login_pid <= 0 { login_pid = spawn_login(); }
            continue;
        }
        if reap_vt_login(pid) {
            continue;
        }
        if let Some(k) = daemon_index(pid) {
            daemon_exited(k, status);
            continue;
        }
        if SSHD_PID > 0 && pid == SSHD_PID {
            SSHD_PID = 0;
            let ran = monotonic_secs().saturating_sub(sshd_started);
            if ran >= SSHD_STABLE_SECS { sshd_quick_exits = 0; }
            sshd_quick_exits += 1;
            write_str("sshd exited (status ");
            write_u32(status as u32);
            write_str(") after ");
            write_u32(ran as u32);
            write_str(" s");
            if sshd_quick_exits > SSHD_MAX_QUICK_EXITS {
                write_str("; it keeps failing, not restarting it (see /var/log/sshd.log)\n");
                continue;
            }
            let delay_s = 1u32 << (sshd_quick_exits - 1).min(4);
            write_str(", restarting in ");
            write_u32(delay_s);
            write_str(" s\n");
            usleep(delay_s * 1_000_000);
            if sshd_wanted() {
                sshd_started = monotonic_secs();
                spawn_sshd();
            }
            continue;
        }
        if pid == login_pid {
            write_str("session ended, restarting login\n");
            usleep(1_000_000);
            login_pid = spawn_login();
        } else if dm_pid > 0 && pid == dm_pid {
            dm_pid = 0;
            unlink(DM_PID_FILE.as_ptr());
            // greetd is gone, but its session tree may not be: a greeter
            // whose compositor died spins on the broken Wayland socket
            // forever, at ~180 MiB and a full CPU apiece, and every respawn
            // adds another. systemd would kill the unit's cgroup here; we
            // kill what the kernel has reparented to us (see `sweep_strays`).
            sweep_strays(login_pid, dm_logger);
            // Exit 78 (EX_CONFIG) from /bin/greeter-real: /bin/gpu-env found
            // no hardware GL renderer and refused to start a software-rendered
            // COSMIC. Not a crash — respawning cannot fix it — so say it once,
            // loudly, on the console and keep only the text login.
            if status & 0x7f == 0 && (status >> 8) & 0xff == DM_EXIT_NO_GPU {
                // gpu-env normally waits for a booting NVIDIA card itself;
                // this is the belt and braces: if the kernel still says
                // "probing" now, wait for the verdict and start the graphical
                // login once more instead of giving up for the whole boot.
                if !dm_nv_retried && nvrm_state_is(b"probing") {
                    dm_nv_retried = true;
                    write_str("NVIDIA card still probing: waiting before retrying the graphical login\n");
                    let mut waited = 0u32;
                    while waited < 90_000 && nvrm_state_is(b"probing") {
                        usleep(250_000);
                        waited += 250;
                    }
                    if nvrm_state_is(b"ready") && graphical_login_wanted() {
                        write_str("NVIDIA card ready: restarting the graphical login\n");
                        let (p, l) = spawn_display_manager();
                        dm_pid = p;
                        if l > 0 { dm_logger = l; }
                        dm_started = monotonic_secs();
                        continue;
                    }
                }
                print_no_gpu_banner();
                // The failed graphical start repainted the console over the
                // summary printed before the first login prompt.
                usb_summary_after_repaint(login_pid);
                continue;
            }
            let ran_secs = monotonic_secs().saturating_sub(dm_started);
            // The console (and so the stick's log partition) gets the tail
            // of greetd.log for the first few quick exits: on a PC whose
            // keyboard or screen is dead it is the only way the greeter's
            // own last words reach us (nvrm-boot14).
            if ran_secs < DM_STABLE_SECS && dm_respawns < DM_LOG_TAIL_DUMPS {
                dump_dm_log_tail();
            }
            if ran_secs >= DM_STABLE_SECS {
                dm_respawns = 0;
                dm_delay_us = DM_RESPAWN_DELAY_US;
            }
            dm_respawns += 1;
            if dm_respawns > DM_MAX_RESPAWNS {
                write_str("graphical login exited too many times; leaving the text login only\n");
                usb_summary_after_repaint(login_pid);
                continue;
            }
            write_str("graphical login exited after ");
            write_u32(ran_secs as u32);
            write_str(" s, restarting in ");
            write_u32(dm_delay_us / 1_000_000);
            write_str(" s (");
            write_u32(dm_respawns);
            write_str("/");
            write_u32(DM_MAX_RESPAWNS);
            write_str(")\n");
            usleep(dm_delay_us);
            dm_delay_us = (dm_delay_us.saturating_mul(2)).min(DM_RESPAWN_DELAY_MAX_US);
            if graphical_login_wanted() {
                let (p, l) = spawn_display_manager();
                dm_pid = p;
                if l > 0 { dm_logger = l; }
                dm_started = monotonic_secs();
            }
        }
    }
}

/// CLOCK_MONOTONIC in whole seconds (0 if the clock is unavailable).
unsafe fn monotonic_ms() -> u64 {
    let mut ts = timespec { tv_sec: 0, tv_nsec: 0 };
    if clock_gettime(1, &mut ts) != 0 { return 0; }
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

unsafe fn monotonic_secs() -> u64 {
    let mut ts = timespec { tv_sec: 0, tv_nsec: 0 };
    if clock_gettime(1, &mut ts) != 0 { return 0; }
    ts.tv_sec as u64
}

/// Kill every process the kernel has handed to init that init did not start
/// and that is not part of the serial login's session — the remains of a
/// display-manager tree whose greetd has just exited.
///
/// The kernel reparents orphans to init (POSIX), so once greetd, its session
/// worker and the compositor are gone, the compositor's stranded clients are
/// init's children with a parent pid of init's own. They are found the way
/// `ps` finds anything: `/proc/loadavg`'s last field is the highest pid
/// allocated, `/proc/<pid>/stat` gives ppid and session. The serial login
/// (and a `nohup` job it left behind, which shares its session) is never
/// touched; neither is the login pid itself.
///
/// SIGKILL, not SIGTERM: a greeter spinning on a dead compositor socket is
/// past graceful shutdown, and nothing else in that tree survives greetd on
/// a systemd host either.
// ── Boot-time test autorun ───────────────────────────────────────────────────

/// Pid of the `nvrm.vktest=1` test script, spared by `sweep_strays`.
static mut AUTORUN_PID: i32 = 0;

/// `nvrm.vktest=1` on the kernel command line (the NVIDIA test stick sets it):
/// run `/bin/nvk-autotest` once, in the background, with its output on the
/// console — which is what the stick's persisted boot log records, so the
/// user only boots and reads the log afterwards. Absent flag: nothing.
/// Is `token` (exactly, e.g. `nvrm.vktest=1`) on the kernel command line?
unsafe fn cmdline_has(token: &[u8]) -> bool {
    let mut buf = [0u8; 1024];
    let n = read_file(b"/proc/cmdline\0", &mut buf);
    buf[..n].split(|&c| c == b' ' || c == b'\n' || c == 0).any(|t| t == token)
}

unsafe fn autorun() {
    if !cmdline_has(b"nvrm.vktest=1") {
        return;
    }
    if !exists(b"/bin/nvk-autotest\0") {
        write_str("nvrm.vktest=1: /bin/nvk-autotest is not in this image\n");
        return;
    }
    write_str("nvrm.vktest=1: starting /bin/nvk-autotest in the background\n");
    let pid = fork();
    if pid == 0 {
        let sh = b"/bin/sh\0";
        let script = b"/bin/nvk-autotest\0";
        let argv: [*const u8; 3] = [sh.as_ptr(), script.as_ptr(), core::ptr::null()];
        let path = b"PATH=/bin:/usr/bin\0";
        let home = b"HOME=/root\0";
        let envp: [*const u8; 3] = [path.as_ptr(), home.as_ptr(), core::ptr::null()];
        execve(sh.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    if pid > 0 {
        AUTORUN_PID = pid;
    }
}

// ── Boot ESP hook ────────────────────────────────────────────────────────────

const ESPCTL_PATH: &[u8] = b"/usr/sbin/espctl\0";
/// Longest the hook may hold up the boot (a slow stick takes a few seconds
/// to rewrite limine.conf through its shadow copy).
const ESPCTL_TIMEOUT_MS: u64 = 60_000;

/// Run `/usr/sbin/espctl boot` and wait for it (bounded). Output goes to the
/// console, so it lands in the stick's log too. `espctl=0` on the kernel
/// command line skips it.
unsafe fn esp_boot_hook() {
    if !exists(ESPCTL_PATH) || cmdline_has(b"espctl=0") {
        return;
    }
    let pid = fork();
    if pid == 0 {
        let null = open(b"/dev/null\0".as_ptr(), O_RDONLY, 0);
        if null >= 0 {
            dup3(null, 0, 0);
            if null > 2 { close(null); }
        }
        let arg = b"boot\0";
        let argv: [*const u8; 3] = [ESPCTL_PATH.as_ptr(), arg.as_ptr(), core::ptr::null()];
        let path = b"PATH=/usr/sbin:/usr/bin:/sbin:/bin\0";
        let envp: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
        execve(ESPCTL_PATH.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    if pid < 0 {
        write_str("espctl: fork failed\n");
        return;
    }
    const WNOHANG: i32 = 1;
    let start = monotonic_ms();
    loop {
        let mut status = 0i32;
        let r = wait4(pid, &mut status, WNOHANG, core::ptr::null_mut());
        if r == pid {
            if status != 0 {
                write_str("espctl boot exited with status ");
                write_u32(status as u32);
                write_str("\n");
            }
            return;
        }
        if r < 0 {
            return;
        }
        if monotonic_ms().saturating_sub(start) > ESPCTL_TIMEOUT_MS {
            const SIGKILL: usize = 9;
            syscall2(nr::KILL, pid as usize, SIGKILL);
            wait4(pid, &mut status, 0, core::ptr::null_mut());
            write_str("espctl boot timed out; killed\n");
            return;
        }
        usleep(20_000);
    }
}

/// Run `/usr/sbin/shadowfix` (rewrites only short shadow lines, atomically,
/// idempotent) and wait for it, killing it after 10 s (non-blocking waits only). Missing = nothing to do.
unsafe fn shadow_fix() {
    // Alpine's linux-pam installs unix_chkpwd 2755 root:shadow, on an `apk
    // upgrade` of the live root too (linux-pam-leandros has the right mode).
    // Our shadow is 0600 root:root, so a non-root caller could no longer
    // verify its own password. Restore the image arrangement (setuid root,
    // 4755) every boot; chown first, it clears the setuid bit.
    const CHK: &[u8] = b"/usr/sbin/unix_chkpwd\0";
    if exists(CHK) {
        chown(CHK.as_ptr(), 0, 0);
        chmod(CHK.as_ptr(), 0o4755);
    }
    const PATH: &[u8] = b"/usr/sbin/shadowfix\0";
    if !exists(PATH) {
        return;
    }
    let pid = fork();
    if pid == 0 {
        let argv: [*const u8; 2] = [PATH.as_ptr(), core::ptr::null()];
        let envp: [*const u8; 1] = [core::ptr::null()];
        execve(PATH.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    if pid < 0 {
        return;
    }
    let start = monotonic_ms();
    loop {
        let mut status = 0i32;
        let r = wait4(pid, &mut status, 1, core::ptr::null_mut());
        if r == pid || r < 0 {
            if r == pid && status != 0 {
                write_str("shadowfix exited nonzero\n");
            }
            return;
        }
        if monotonic_ms().saturating_sub(start) > 10_000 {
            // SIGKILL, then reap without ever blocking: a child stuck in an
            // uninterruptible wait must not hold boot. Give it 1 s, then
            // leave the zombie to the supervisor's reaper.
            syscall2(nr::KILL, pid as usize, 9);
            for _ in 0..100 {
                if wait4(pid, &mut status, 1, core::ptr::null_mut()) != 0 {
                    break;
                }
                usleep(10_000);
            }
            write_str("shadowfix timed out; killed\n");
            return;
        }
        usleep(10_000);
    }
}

// ── SSH server ───────────────────────────────────────────────────────────────

/// Pid of `/usr/sbin/sshd` (userland/sshd), spared by `sweep_strays` and
/// respawned by the supervisor loop when it exits.
static mut SSHD_PID: i32 = 0;
const SSHD_PATH: &[u8] = b"/usr/sbin/sshd\0";
/// Debian's opt-out file: its presence keeps sshd from starting at boot.
const SSHD_DISABLE_MARKER: &[u8] = b"/etc/ssh/sshd_not_to_be_run\0";
/// Quick exits (within `SSHD_STABLE_SECS`) tolerated before giving up for
/// this boot; the delay doubles from 1 s each time.
const SSHD_MAX_QUICK_EXITS: u32 = 5;
const SSHD_STABLE_SECS: u64 = 60;

/// Is the SSH server wanted this boot? It is when the image carries it,
/// `/etc/ssh/sshd_not_to_be_run` does not exist and the kernel command line
/// does not say `sshd=0`.
const BTHID_PATH: &[u8] = b"/bin/bthid\0";
const BTD_PATH: &[u8] = b"/bin/btd\0";
static mut BT_STARTED: bool = false;

/// Bluetooth: once the kernel has published /dev/hci0 (it appears only after
/// the controller's vendor init, possibly well after boot), start the host
/// daemon btd and the HID host bthid, so a paired gamepad/keyboard/mouse
/// reconnects with no shell commands. `bt=0` on the command line disables.
unsafe fn bt_services() {
    if BT_STARTED || !exists(b"/dev/hci0\0") { return; }
    BT_STARTED = true;
    if !exists(BTD_PATH) || cmdline_has(b"bt=0") { return; }
    write_str("Bluetooth: /dev/hci0 is up\n");
    // Not when runit owns it.
    if daemon_wanted(0) && DAEMONS[0].pid <= 0 { daemon_start(0); }
    // bthid may already be running (started without /dev/hci0, see
    // `start_bthid_early`).
    if daemon_wanted(1) && DAEMONS[1].pid <= 0 { daemon_start(1); }
}

/// bthid also serves USB sources, so it starts whether or not /dev/hci0 ever
/// appears (`bthid=0` / `bt=0` disable).
unsafe fn start_bthid_early() {
    if daemon_wanted(1) && DAEMONS[1].pid <= 0 {
        write_str("starting bthid\n");
        daemon_start(1);
    }
}

/// Supervised init-spawned daemons: btd, bthid and `netctl watch --stamp`.
/// Their pids are exempt from `sweep_strays` (the graphical login giving up
/// on a GPU-less board used to SIGKILL them) and they are respawned with the
/// sshd backoff when they exit.
#[derive(Clone, Copy)]
struct Daemon { pid: i32, started: u64, quick: u32, respawn_at: u64 }
const NDAEMONS: usize = 7;
const DAEMON_NAMES: [&str; NDAEMONS] = ["btd", "bthid", "netctl watch", "utmpd", "klogpersist", "wdtd", "runsvdir"];
static mut DAEMONS: [Daemon; NDAEMONS] = [Daemon { pid: 0, started: 0, quick: 0, respawn_at: 0 }; NDAEMONS];

unsafe fn daemon_wanted(k: usize) -> bool {
    if svc_owns_daemon(k) { return false; }
    match k {
        0 => exists(BTD_PATH) && exists(b"/dev/hci0\0") && !cmdline_has(b"bt=0"),
        1 => exists(BTHID_PATH) && !cmdline_has(b"bt=0") && !cmdline_has(b"bthid=0"),
        3 => exists(b"/bin/utmpd\0"),
        4 => exists(b"/bin/klogpersist\0") && !cmdline_has(b"klog.persist=0"),
        // /dev/watchdog feeder (lane piwdt): wdtd itself decides (Pi 5 hardware yes, softdog no) and exits 0.
        5 => exists(b"/bin/wdtd\0") && !cmdline_has(b"wdt.user=0"), // never open /dev/watchdog here: opening arms it
        // runit's service supervisor (lane svc): /etc/service is the service tree. `svc=0` keeps it off.
        6 => exists(RUNSVDIR_PATH) && exists(b"/etc/service\0") && !cmdline_has(b"svc=0"),
        _ => exists(b"/dev/netctl\0"),
    }
}

const RUNSVDIR_PATH: &[u8] = b"/usr/sbin/runsvdir\0";

/// Does runit own a service this boot? True when runsvdir is wanted and the service has a run script and no
/// `down` file; init then does not start the daemon itself (an image without runit keeps the built-in path).
unsafe fn svc_owns(run: &[u8], down: &[u8]) -> bool {
    daemon_wanted(6) && exists(run) && !exists(down)
}

unsafe fn svc_owns_sshd() -> bool {
    svc_owns(b"/etc/service/sshd/run\0", b"/etc/service/sshd/down\0")
}

/// The same for the daemons of `DAEMONS` (never for runsvdir itself).
unsafe fn svc_owns_daemon(k: usize) -> bool {
    match k {
        0 => svc_owns(b"/etc/service/btd/run\0", b"/etc/service/btd/down\0"),
        1 => svc_owns(b"/etc/service/bthid/run\0", b"/etc/service/bthid/down\0"),
        2 => svc_owns(b"/etc/service/netctl-watch/run\0", b"/etc/service/netctl-watch/down\0"),
        3 => svc_owns(b"/etc/service/utmpd/run\0", b"/etc/service/utmpd/down\0"),
        4 => svc_owns(b"/etc/service/klogpersist/run\0", b"/etc/service/klogpersist/down\0"),
        5 => svc_owns(b"/etc/service/wdtd/run\0", b"/etc/service/wdtd/down\0"),
        _ => false,
    }
}

unsafe fn daemon_start(k: usize) {
    let pid = match k {
        0 => spawn_daemon(BTD_PATH),
        1 => spawn_daemon(BTHID_PATH),
        3 => spawn_daemon(b"/bin/utmpd\0"),
        4 => spawn_daemon(b"/bin/klogpersist\0"),
        5 => spawn_daemon(b"/bin/wdtd\0"),
        6 => spawn_runsvdir(),
        _ => spawn_netctl_watch(),
    };
    DAEMONS[k].pid = if pid > 0 { pid } else { 0 };
    DAEMONS[k].started = monotonic_secs();
}

unsafe fn daemon_index(pid: i32) -> Option<usize> {
    if pid <= 0 { return None; }
    let mut k = 0;
    while k < NDAEMONS {
        if DAEMONS[k].pid == pid { return Some(k); }
        k += 1;
    }
    None
}

/// A supervised daemon exited: log it and schedule the respawn (no sleeping
/// in the reap path; `daemon_tick` does the respawn).
unsafe fn daemon_exited(k: usize, status: i32) {
    DAEMONS[k].pid = 0;
    // klogpersist exits 0 when disabled by its gating (a log partition exists): not a failure.
    if (k == 4 || k == 5) && status == 0 { return; }
    let ran = monotonic_secs().saturating_sub(DAEMONS[k].started);
    if ran >= SSHD_STABLE_SECS { DAEMONS[k].quick = 0; }
    DAEMONS[k].quick += 1;
    write_str(DAEMON_NAMES[k]);
    write_str(" exited (status ");
    write_u32(status as u32);
    write_str(") after ");
    write_u32(ran as u32);
    write_str(" s");
    if status & 0x7f == 0 && (status >> 8) & 0xff == 127 {
        write_str("; exec failed, not restarting it\n");
        return;
    }
    if DAEMONS[k].quick > SSHD_MAX_QUICK_EXITS {
        write_str("; it keeps failing, not restarting it\n");
        return;
    }
    let delay_s = 1u32 << (DAEMONS[k].quick - 1).min(4);
    write_str(", restarting in ");
    write_u32(delay_s);
    write_str(" s\n");
    DAEMONS[k].respawn_at = monotonic_secs() + delay_s as u64;
}

/// Idle tick: respawn daemons whose backoff has elapsed, when still wanted.
unsafe fn daemon_tick() {
    let mut k = 0;
    while k < NDAEMONS {
        let d = DAEMONS[k];
        if d.pid == 0 && d.respawn_at != 0 && monotonic_secs() >= d.respawn_at && daemon_wanted(k) {
            DAEMONS[k].respawn_at = 0;
            daemon_start(k);
        }
        k += 1;
    }
}

/// Start a plain daemon in its own session, stdin on /dev/null, stdout/stderr
/// on the console. Not restarted.
unsafe fn spawn_daemon(path: &[u8]) -> i32 {
    let pid = fork();
    if pid == 0 {
        setsid();
        let null = open(b"/dev/null\0".as_ptr(), O_RDONLY, 0);
        if null >= 0 {
            dup3(null, 0, 0);
            if null > 2 { close(null); }
        }
        let argv: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
        let env = b"PATH=/usr/sbin:/usr/bin:/sbin:/bin\0";
        let envp: [*const u8; 2] = [env.as_ptr(), core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    pid
}

unsafe fn sshd_wanted() -> bool {
    exists(SSHD_PATH) && !exists(SSHD_DISABLE_MARKER) && !cmdline_has(b"sshd=0")
}

/// Start `/usr/sbin/sshd` in its own session, stdin on /dev/null and stdout/
/// stderr on the console (it logs to /var/log/sshd.log itself; only a fatal
/// start-up error reaches the console).
/// Quiet connect stamper: `netctl watch --stamp` records each successful
/// Wi-Fi connect in the profile's timestamp_s (autoconnect ranking across
/// boots). Only started when the kernel exposes /dev/netctl; not waited for.
unsafe fn spawn_netctl_stamper() {
    if daemon_wanted(2) { daemon_start(2); }
}

/// DHCPv6 DUID persistence (`netctl duid`): hands /var/lib/dhcp6/duid to the net server, or saves
/// the DUID-LL it generated. A one-shot child, not waited for (it may wait for the first NIC).
unsafe fn spawn_dhcp6_duid() {
    if !exists(b"/bin/netctl\0") { return; }
    let pid = fork();
    if pid == 0 {
        setsid();
        let path = b"/bin/netctl\0";
        let a1 = b"duid\0";
        let argv: [*const u8; 3] = [path.as_ptr(), a1.as_ptr(), core::ptr::null()];
        let envp: [*const u8; 1] = [core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
}

/// `runsvdir -P /etc/service`: scans the service tree every few seconds, one `runsv` per service (restarted at
/// most once a second). Own session (-P: each runsv gets its own too), stdin on /dev/null.
unsafe fn spawn_runsvdir() -> i32 {
    let pid = fork();
    if pid == 0 {
        setsid();
        let null = open(b"/dev/null\0".as_ptr(), O_RDONLY, 0);
        if null >= 0 {
            dup3(null, 0, 0);
            if null > 2 { close(null); }
        }
        let a1 = b"-P\0";
        let a2 = b"/etc/service\0";
        let argv: [*const u8; 4] = [RUNSVDIR_PATH.as_ptr(), a1.as_ptr(), a2.as_ptr(), core::ptr::null()];
        let env = b"PATH=/usr/sbin:/usr/bin:/sbin:/bin\0";
        let envp: [*const u8; 2] = [env.as_ptr(), core::ptr::null()];
        execve(RUNSVDIR_PATH.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    pid
}

unsafe fn spawn_netctl_watch() -> i32 {
    let pid = fork();
    if pid == 0 {
        setsid();
        let path = b"/bin/netctl\0";
        let a1 = b"watch\0";
        let a2 = b"--no-snapshot\0";
        let a3 = b"--stamp\0";
        let argv: [*const u8; 5] = [path.as_ptr(), a1.as_ptr(), a2.as_ptr(), a3.as_ptr(), core::ptr::null()];
        let envp: [*const u8; 1] = [core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    pid
}

unsafe fn spawn_sshd() -> i32 {
    let pid = fork();
    if pid == 0 {
        setsid();
        let null = open(b"/dev/null\0".as_ptr(), O_RDONLY, 0);
        if null >= 0 {
            dup3(null, 0, 0);
            if null > 2 { close(null); }
        }
        let argv: [*const u8; 2] = [SSHD_PATH.as_ptr(), core::ptr::null()];
        let path = b"PATH=/usr/sbin:/usr/bin:/sbin:/bin\0";
        let envp: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
        execve(SSHD_PATH.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    if pid < 0 {
        write_str("ERROR: fork failed starting sshd\n");
        return 0;
    }
    SSHD_PID = pid;
    pid
}

/// Pid of the `net.test=1` network self-test, spared by `sweep_strays`.
static mut NET_AUTORUN_PID: i32 = 0;

/// `net.test=1` on the kernel command line: run `/bin/net-autotest` once, in
/// the background, output on the console (= the stick's persisted log). Its
/// own hook, separate from `autorun`, so other boot-time tests can sit next
/// to it without touching each other.
unsafe fn net_autorun() {
    if !cmdline_has(b"net.test=1") {
        return;
    }
    if !exists(b"/bin/net-autotest\0") {
        write_str("net.test=1: /bin/net-autotest is not in this image\n");
        return;
    }
    write_str("net.test=1: starting /bin/net-autotest in the background\n");
    let pid = fork();
    if pid == 0 {
        let sh = b"/bin/sh\0";
        let script = b"/bin/net-autotest\0";
        let argv: [*const u8; 3] = [sh.as_ptr(), script.as_ptr(), core::ptr::null()];
        let path = b"PATH=/bin:/usr/bin\0";
        let home = b"HOME=/root\0";
        let envp: [*const u8; 3] = [path.as_ptr(), home.as_ptr(), core::ptr::null()];
        execve(sh.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    if pid > 0 {
        NET_AUTORUN_PID = pid;
    }
}

/// Pid of `/bin/ec2init`, spared by `sweep_strays`.
static mut EC2INIT_PID: i32 = 0;

/// EC2 first boot (userland/ec2init): started in the background at every boot
/// when the binary is in the image. It exits at once unless the kernel command
/// line (`ec2=1`, `ec2init.endpoint=`) or the DMI vendor says this is EC2, so
/// a machine that is not on EC2 never waits for it; on EC2 it waits for the
/// network itself, then installs the IMDS key and sets the hostname once per
/// instance id.
unsafe fn ec2_firstboot() {
    if !exists(b"/bin/ec2init\0") {
        return;
    }
    let pid = fork();
    if pid == 0 {
        let path = b"/bin/ec2init\0";
        let argv: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
        let envp: [*const u8; 1] = [core::ptr::null()];
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    if pid > 0 {
        EC2INIT_PID = pid;
    }
}

/// Pid of the `snd.test=1` sound self-test, spared by `sweep_strays`.
static mut AUTORUN_SND_PID: i32 = 0;

/// `snd.test=1` on the kernel command line: run `/bin/snd-autotest` (the
/// sound self-test, lane hda) once in the background with its output on the
/// console, like `nvrm.vktest=1` does for the NVK test. Absent flag: nothing.
unsafe fn autorun_snd() {
    if !cmdline_has(b"snd.test=1") {
        return;
    }
    if !exists(b"/bin/snd-autotest\0") {
        write_str("snd.test=1: /bin/snd-autotest is not in this image\n");
        return;
    }
    write_str("snd.test=1: starting /bin/snd-autotest in the background\n");
    let pid = fork();
    if pid == 0 {
        let sh = b"/bin/sh\0";
        let script = b"/bin/snd-autotest\0";
        let argv: [*const u8; 3] = [sh.as_ptr(), script.as_ptr(), core::ptr::null()];
        let path = b"PATH=/bin:/usr/bin\0";
        let home = b"HOME=/root\0";
        let envp: [*const u8; 3] = [path.as_ptr(), home.as_ptr(), core::ptr::null()];
        execve(sh.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    if pid > 0 {
        AUTORUN_SND_PID = pid;
    }
}

/// Pid of the `i915.autotest=1` coherency self-test, spared by `sweep_strays`.
static mut AUTORUN_I915_PID: i32 = 0;

/// `i915.autotest=1` on the kernel command line: run `/bin/i915test coh`
/// (lane gpucoh: CPU<->GPU coherency, cross-engine and cross-process
/// implicit sync on the real i915) once in the background, output on the
/// console. Absent flag: nothing.
unsafe fn autorun_i915() {
    if !cmdline_has(b"i915.autotest=1") {
        return;
    }
    if !exists(b"/bin/i915test\0") {
        write_str("i915.autotest=1: /bin/i915test is not in this image\n");
        return;
    }
    write_str("i915.autotest=1: starting /bin/i915test coh (then /bin/i915gltest if present) in the background\n");
    let pid = fork();
    if pid == 0 {
        let path = b"PATH=/bin:/usr/bin\0";
        let envp: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
        // lane gpuctx: the coherency test first, then the 3D determinism
        // test (i915gltest) in this same child, so both stay spared.
        let c = fork();
        if c == 0 {
            let bin = b"/bin/i915test\0";
            let arg = b"coh\0";
            let argv: [*const u8; 3] = [bin.as_ptr(), arg.as_ptr(), core::ptr::null()];
            execve(bin.as_ptr(), argv.as_ptr(), envp.as_ptr());
            exit(127);
        }
        if c > 0 {
            let mut status = 0i32;
            wait4(c, &mut status, 0, core::ptr::null_mut());
        }
        let gl = b"/bin/i915gltest\0";
        if exists(gl) {
            let c = fork();
            if c == 0 {
                let argv: [*const u8; 2] = [gl.as_ptr(), core::ptr::null()];
                execve(gl.as_ptr(), argv.as_ptr(), envp.as_ptr());
                exit(127);
            }
            if c > 0 {
                let mut status = 0i32;
                wait4(c, &mut status, 0, core::ptr::null_mut());
            }
        }
        // Then Vulkan on ANV (wgpu's default path for the COSMIC UI):
        // nvktest's rendering subtests through the Intel ICD.
        let vk = b"/bin/nvktest\0";
        if exists(vk) && exists(b"/usr/lib/libvulkan_intel.so\0") {
            write_str("i915.autotest=1: nvktest on ANV (--icd /usr/lib/libvulkan_intel.so)\n");
            let icd = b"--icd\0";
            let lib = b"/usr/lib/libvulkan_intel.so\0";
            let argv: [*const u8; 4] = [vk.as_ptr(), icd.as_ptr(), lib.as_ptr(), core::ptr::null()];
            execve(vk.as_ptr(), argv.as_ptr(), envp.as_ptr());
        }
        exit(0);
    }
    if pid > 0 {
        AUTORUN_I915_PID = pid;
    }
}

unsafe fn sweep_strays(login_pid: i32, logger_pid: i32) {
    const SIGKILL: usize = 9;
    let me = getpid() as u32;
    let login_sid = if login_pid > 0 { proc_stat(login_pid as u32).map(|(_, _, _, s)| s) } else { None };
    let mut killed = 0u32;
    // Killing a stray orphans ITS children onto init in turn (greetd gone
    // with the compositor still up: the compositor is a stray, the greeter
    // becomes one only once the compositor is dead), so sweep until a pass
    // finds nothing, with a bounded number of passes.
    let mut pass = 0;
    while pass < 5 {
        let last = proc_last_pid();
        let mut killed_this_pass = 0u32;
        let mut pid = 1u32;
        let is_exempt = |p: u32| {
            let q = p as i32;
            p == me || q == login_pid || q == logger_pid || q == AUTORUN_PID
                || q == NET_AUTORUN_PID || q == AUTORUN_SND_PID || q == EC2INIT_PID
                || q == AUTORUN_I915_PID || q == SSHD_PID
                || daemon_index(q).is_some()
        };
        while pid <= last {
            // The log writer is spared: it exits by itself on EOF, once the
            // last process holding the chain's stdout is gone, and killing it
            // would lose the dying chain's last lines.
            if !is_exempt(pid) {
                if let Some((state, ppid, _pgid, sid)) = proc_stat(pid) {
                    let protected = match login_sid { Some(s) => s == sid, None => false }
                        || is_vt_session(sid);
                    // A zombie is already dead and waiting for the wait4 loop.
                    // A non-leader thread reports its process's parent as its
                    // own, so sshd's tokio workers looked like init's orphans
                    // and SIGKILL to one took the whole of sshd down (Pi 5 and
                    // every no-GPU QEMU boot: "sshd exited (status 9)" right
                    // after the greeter gave up). Only thread-group leaders are
                    // candidates; their threads die with them.
                    // A thread whose leader is still running is left to the
                    // leader's own verdict (exempt pids are checked first).
                    let owner = proc_tgid(pid).unwrap_or(pid);
                    let leader_decides = owner != pid && is_exempt(owner)
                        || owner != pid && proc_stat(owner).map_or(false, |(st, ..)| st != b'Z');
                    if ppid == me && !protected && state != b'Z'
                        && !leader_decides && !from_ssh(pid) {
                        // Name each victim: a silent kill is undiagnosable.
                        let mut comm = [0u8; 16];
                        let len = proc_comm(pid, &mut comm);
                        write_str("init: killing stray pid ");
                        write_u32(pid);
                        write_str(" (");
                        out_bytes(&comm[..len as usize]);
                        write_str(")\n");
                        syscall2(nr::KILL, pid as usize, SIGKILL);
                        killed_this_pass += 1;
                    }
                }
            }
            pid += 1;
        }
        killed += killed_this_pass;
        if killed_this_pass == 0 { break; }
        usleep(200_000);
        pass += 1;
    }
    if killed > 0 {
        write_str("killed ");
        write_u32(killed);
        write_str(" stray process(es) left by the graphical login\n");
    }
}

/// `pid` runs on behalf of an ssh login: sshd puts SSH_CONNECTION into the
/// environment of every session it starts, and children inherit it. Such a
/// process is no part of the graphical login even after the kernel has
/// reparented it to init: `nohup job &` over ssh is orphaned as soon as its
/// session closes, and `sweep_strays` used to SIGKILL it (with nothing in
/// klog) the next time greetd exited, e.g. a migration script that stops the
/// desktop and then runs a long `dd` (openbugs #89, lane ddkill). Only good for
/// that sweep: a process chooses its own environment (see `spared_for_sshd`).
unsafe fn from_ssh(pid: u32) -> bool {
    static mut ENV_BUF: [u8; 16384] = [0; 16384];
    let mut path = [0u8; 32];
    let mut p = 0;
    for &b in b"/proc/" { path[p] = b; p += 1; }
    p += fmt_u32(&mut path[p..], pid);
    for &b in b"/environ\0" { path[p] = b; p += 1; }
    let buf = &mut *core::ptr::addr_of_mut!(ENV_BUF);
    let n = read_file(&path[..p], buf);
    buf[..n].split(|&b| b == 0).any(|e| e.starts_with(b"SSH_CONNECTION="))
}

/// `/proc/loadavg`'s last field: the highest pid allocated so far.
unsafe fn proc_last_pid() -> u32 {
    let mut buf = [0u8; 128];
    let n = read_file(b"/proc/loadavg\0", &mut buf);
    if n == 0 { return 0; }
    let line = &buf[..n];
    let end = line.iter().position(|&b| b == b'\n').unwrap_or(line.len());
    let line = &line[..end];
    let start = line.iter().rposition(|&b| b == b' ').map(|i| i + 1).unwrap_or(0);
    parse_u32(&line[start..]).unwrap_or(0)
}

/// `(state, ppid, pgid, sid)` from `/proc/<pid>/stat`, or `None` if `pid` is
/// not a live process.
unsafe fn proc_stat(pid: u32) -> Option<(u8, u32, u32, u32)> {
    let mut path = [0u8; 32];
    let mut p = 0;
    for &b in b"/proc/" { path[p] = b; p += 1; }
    p += fmt_u32(&mut path[p..], pid);
    for &b in b"/stat\0" { path[p] = b; p += 1; }
    let mut buf = [0u8; 256];
    let n = read_file(&path[..p], &mut buf);
    if n == 0 { return None; }
    // "pid (comm) state ppid pgid sid ..." — skip past the comm's closing paren.
    let line = &buf[..n];
    let close = line.iter().rposition(|&b| b == b')')?;
    let mut fields = line[close + 1..].split(|&b| b == b' ').filter(|f| !f.is_empty());
    let state = *fields.next()?.first()?;
    let ppid = parse_u32(fields.next()?)?;
    let pgid = parse_u32(fields.next()?)?;
    let sid = parse_u32(fields.next()?)?;
    Some((state, ppid, pgid, sid))
}

/// The thread-group id from `/proc/<pid>/status` (`Tgid:`), or `None` when
/// the entry is gone or unreadable.
unsafe fn proc_tgid(pid: u32) -> Option<u32> {
    let mut path = [0u8; 32];
    let mut p = 0;
    for &b in b"/proc/" { path[p] = b; p += 1; }
    p += fmt_u32(&mut path[p..], pid);
    for &b in b"/status\0" { path[p] = b; p += 1; }
    let mut buf = [0u8; 256];
    let n = read_file(&path[..p], &mut buf);
    let line = buf[..n].split(|&b| b == b'\n').find(|l| l.starts_with(b"Tgid:"))?;
    let v: &[u8] = &line[5..];
    let start = v.iter().position(|&b| b != b'\t' && b != b' ')?;
    parse_u32(&v[start..])
}

/// The real uid from `/proc/<pid>/status` (`Uid:`).
unsafe fn proc_uid(pid: u32) -> Option<u32> {
    let mut path = [0u8; 32];
    let mut p = 0;
    for &b in b"/proc/" { path[p] = b; p += 1; }
    p += fmt_u32(&mut path[p..], pid);
    for &b in b"/status\0" { path[p] = b; p += 1; }
    let mut buf = [0u8; 512];
    let n = read_file(&path[..p], &mut buf);
    let line = buf[..n].split(|&b| b == b'\n').find(|l| l.starts_with(b"Uid:"))?;
    parse_u32(line[4..].split(|b| b.is_ascii_whitespace()).find(|f| !f.is_empty())?)
}

/// `/proc/nvrm_state` (absent | probing | ready | failed) equals `want`.
unsafe fn nvrm_state_is(want: &[u8]) -> bool {
    let mut buf = [0u8; 16];
    let n = read_file(b"/proc/nvrm_state\0", &mut buf);
    buf[..n].starts_with(want)
}

/// Quick graphical-login exits whose greetd.log tail goes to the console.
const DM_LOG_TAIL_DUMPS: u32 = 3;
/// Bytes of greetd.log each dump shows (whole lines only).
const DM_LOG_TAIL_BYTES: usize = 3072;

/// Copy the last `DM_LOG_TAIL_BYTES` of greetd.log to the console, each line
/// prefixed `greetd.log| `. The logger child may still be draining the pipe;
/// a short wait lets the dying chain's last lines land first.
unsafe fn dump_dm_log_tail() {
    static mut TAIL: [u8; DM_LOG_TAIL_BYTES] = [0; DM_LOG_TAIL_BYTES];
    usleep(300_000);
    let fd = open(DM_LOG.as_ptr(), O_RDONLY, 0);
    if fd < 0 { write_str("greetd.log| (cannot open /var/log/greetd.log)\n"); return; }
    const SEEK_SET: usize = 0;
    const SEEK_END: usize = 2;
    let end = syscall3(nr::LSEEK, fd as usize, 0, SEEK_END) as isize;
    let start = if end > DM_LOG_TAIL_BYTES as isize { end - DM_LOG_TAIL_BYTES as isize } else { 0 };
    syscall3(nr::LSEEK, fd as usize, start as usize, SEEK_SET);
    let buf = &mut *core::ptr::addr_of_mut!(TAIL);
    let mut total = 0usize;
    while total < buf.len() {
        let n = read(fd, buf.as_mut_ptr().add(total), buf.len() - total);
        if n <= 0 { break; }
        total += n as usize;
    }
    close(fd);
    let mut data = &buf[..total];
    // Start at a line boundary unless the file is shorter than the window.
    if start > 0 {
        if let Some(i) = data.iter().position(|&b| b == b'\n') { data = &data[i + 1..]; }
    }
    write_str("---- last lines of /var/log/greetd.log ----\n");
    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() { continue; }
        // ANSI colour sequences (ESC [ ... final byte) are dropped, other
        // control bytes masked: they would garble the console.
        let mut clean = [0u8; 200];
        let mut k = 0;
        let mut i = 0;
        while i < line.len() && k < clean.len() {
            let b = line[i];
            if b == 0x1b && line.get(i + 1) == Some(&b'[') {
                i += 2;
                while i < line.len() && !(0x40..0x7f).contains(&line[i]) { i += 1; }
                i += 1;
                continue;
            }
            clean[k] = if b == b'\t' || (0x20..0x7f).contains(&b) { b } else { b'.' };
            k += 1;
            i += 1;
        }
        if k == 0 { continue; }
        write_str("greetd.log| ");
        out_bytes(&clean[..k as usize]);
        write_str("\n");
    }
    write_str("---- end of greetd.log ----\n");
}

unsafe fn read_file(path: &[u8], buf: &mut [u8]) -> usize {
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 { return 0; }
    let mut total = 0usize;
    while total < buf.len() {
        let n = read(fd, buf.as_mut_ptr().add(total), buf.len() - total);
        if n <= 0 { break; }
        total += n as usize;
    }
    close(fd);
    total
}

fn fmt_u32(out: &mut [u8], mut n: u32) -> usize {
    let mut tmp = [0u8; 10];
    let mut i = 0;
    if n == 0 { tmp[0] = b'0'; i = 1; }
    while n > 0 { tmp[i] = b'0' + (n % 10) as u8; n /= 10; i += 1; }
    for j in 0..i { out[j] = tmp[i - 1 - j]; }
    i
}

/// Fork the serial getty: a fresh session running /bin/login. Returns the
/// child's pid, or -1 if the fork failed.
unsafe fn spawn_login() -> i32 {
    console_hangup();
    let pid = fork();
    if pid == 0 {
        run_session();
        // run_session only returns if it could start nothing.
        exit(1);
    } else if pid < 0 {
        write_str("ERROR: fork failed in getty loop\n");
    }
    pid
}

fn exists(path: &[u8]) -> bool {
    unsafe {
        let fd = open(path.as_ptr(), O_RDONLY, 0);
        if fd < 0 { return false; }
        close(fd);
        true
    }
}

/// The loud console banner for "no hardware GL renderer".
unsafe fn print_no_gpu_banner() {
    write_str("\n");
    write_str("################################################################\n");
    write_str("## NO GPU RENDERER: the graphical login (COSMIC) was NOT started.\n");
    write_str("## COSMIC renders on the host GPU only (zink/Venus or virgl);\n");
    write_str("## this VM has no GL-capable virtio-gpu, or its GPU stack failed.\n");
    write_str("## Details: /var/log/greetd.log. Software rendering is opt-in:\n");
    write_str("##   touch /etc/leandros/allow-software-render\n");
    write_str("################################################################\n");
}

/// Run the renderer decision of /bin/gpu-env (sourced, exactly as greeter-real
/// does) without starting anything. Returns true only for a definite "no
/// hardware GL renderer" (exit 78); a timeout, a failure to run or any other
/// status is "unknown" and keeps the old path (start greetd).
unsafe fn gpu_precheck_refused() -> bool {
    if cmdline_has(b"dm.precheck=0") || !exists(b"/bin/gpu-env\0") || !exists(b"/bin/sh\0") {
        return false;
    }
    // A booting/ready NVIDIA card is handled by gpu-env's own wait and init's
    // retry; do not hold up the serial getty for it.
    if exists(b"/proc/nvrm_state\0") && !nvrm_state_is(b"absent") { return false; }
    let pid = fork();
    if pid < 0 { return false; }
    if pid == 0 {
        let null = open(b"/dev/null\0".as_ptr(), O_RDONLY, 0);
        if null >= 0 {
            dup3(null, 0, 0);
            if null > 2 { close(null); }
        }
        let argv: [*const u8; 4] = [
            b"/bin/sh\0".as_ptr(),
            b"-c\0".as_ptr(),
            b". /bin/gpu-env; [ \"$LEANDROS_RENDERER_PATH\" = refused ] && exit 78; exit 0\0".as_ptr(),
            core::ptr::null(),
        ];
        let env = b"PATH=/usr/sbin:/usr/bin:/sbin:/bin\0";
        let envp: [*const u8; 2] = [env.as_ptr(), core::ptr::null()];
        execve(b"/bin/sh\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    const WNOHANG: i32 = 1;
    let mut waited_ms = 0u32;
    loop {
        let mut status: i32 = 0;
        let r = wait4(pid, &mut status, WNOHANG, core::ptr::null_mut());
        if r == pid {
            return status & 0x7f == 0 && (status >> 8) & 0xff == DM_EXIT_NO_GPU;
        }
        if r < 0 { return false; }
        if waited_ms >= 120_000 {
            syscall2(nr::KILL, pid as usize, 9);
            wait4(pid, &mut status, 0, core::ptr::null_mut());
            write_str("gpu precheck timed out; starting the graphical login anyway\n");
            return false;
        }
        usleep(50_000);
        waited_ms += 50;
    }
}

/// The three-way decision: the daemon and its config are staged, and nobody
/// asked for a text login.
unsafe fn graphical_login_wanted() -> bool {
    if exists(DM_TEXT_LOGIN_MARKER) {
        write_str("graphical login disabled by /etc/leandros/text-login\n");
        return false;
    }
    // The NVIDIA stick's autotest boot (`nvrm.vktest=1`) is a text-console
    // boot: its KMS test needs DRM master on card0 (a compositor holding it
    // turned boot6's nvkmstest into SET_MASTER EBUSY / SETCRTC EACCES), and
    // its log needs the console. `nvrm.desktop=1` asks for both. Decided
    // here, before greetd exists, rather than in /bin/gpu-env, which runs
    // inside the greeter long before the NVIDIA card is up (lane nvstall).
    if cmdline_has(b"nvrm.vktest=1") && !cmdline_has(b"nvrm.desktop=1") {
        write_str("graphical login off: nvrm.vktest=1 (autotest boot; add nvrm.desktop=1 to start COSMIC anyway)\n");
        return false;
    }
    if cmdline_has(b"nvrm.desktop=0") {
        write_str("graphical login off: nvrm.desktop=0\n");
        return false;
    }
    if !exists(DM_DAEMON) || !exists(DM_CONFIG) {
        write_str("no greetd in this image; text login only\n");
        return false;
    }
    if gpu_precheck_refused() {
        print_no_gpu_banner();
        return false;
    }
    true
}

/// Fork the graphical login chain. Returns `(chain pid, logger pid)`; either
/// is -1 (chain) or 0 (logger) when it could not be started.
///
/// The child becomes a session leader with no controlling tty (greetd runs with
/// `vt = "none"`, and the compositor takes the display through DRM, not through
/// a tty), reads nothing (stdin is /dev/null) and writes its stdout/stderr to
/// a pipe drained by a logger child (`run_dm_logger`) into `DM_LOG`. It then
/// execs `/bin/sh /bin/greeter-real` with the minimal environment the launcher
/// itself completes.
///
/// WHY A PIPE, not the file itself: the log has to be bounded, and nothing in
/// the chain can bound it. Every COSMIC component's output reaches the file
/// through cosmic-session, whose launch-pad forwards each child line through
/// an unbounded channel. A child that spins printing an error therefore grows
/// cosmic-session's heap as well as the file whenever the file writes lag
/// behind (2026-09-25, virgl: ~110 MiB/min of user pages, guest OOM at
/// ~13.5 min). The logger reads the pipe in 64 KiB chunks and rotates the file
/// at `DM_LOG_CAP`. The memory side is `mem_guard`'s job.
unsafe fn spawn_display_manager() -> (i32, i32) {
    mkdir(b"/var\0".as_ptr(), 0o755);
    mkdir(b"/var/log\0".as_ptr(), 0o755);
    mkdir(b"/etc/leandros\0".as_ptr(), 0o755);

    // Log pipe. The read end goes to the logger, the write end becomes the
    // chain's stdout/stderr. init keeps neither end, or the logger could never
    // see EOF.
    let mut fds = [-1i32; 2];
    let have_pipe = syscall2(nr::PIPE2, fds.as_mut_ptr() as usize, O_CLOEXEC) == 0;
    let mut logger: i32 = 0;
    if have_pipe {
        let lp = fork();
        if lp == 0 {
            close(fds[1]);
            run_dm_logger(fds[0]);
        }
        if lp > 0 { logger = lp; } else { write_str("ERROR: fork failed for the greetd logger\n"); }
    }

    let pid = fork();
    if pid < 0 {
        write_str("ERROR: fork failed for the graphical login\n");
        if have_pipe { close(fds[0]); close(fds[1]); }
        return (pid, logger);
    }
    if pid > 0 {
        if have_pipe { close(fds[0]); close(fds[1]); }
        write_str("graphical login started (greetd, pid ");
        write_u32(pid as u32);
        write_str("), log at /var/log/greetd.log\n");
        write_pid_file(pid as u32);
        return (pid, logger);
    }
    // Child.
    setsid();
    let devnull = open(b"/dev/null\0".as_ptr(), O_RDONLY, 0);
    if devnull >= 0 {
        dup3(devnull, 0, 0);
        if devnull != 0 { close(devnull); }
    }
    if have_pipe && logger > 0 {
        // dup3 with no flags clears O_CLOEXEC on 1 and 2; the originals
        // close here (and on exec anyway).
        dup3(fds[1], 1, 0);
        dup3(fds[1], 2, 0);
        close(fds[0]);
        close(fds[1]);
    } else {
        // No pipe or no logger: the old direct file, unbounded but working.
        if have_pipe { close(fds[0]); close(fds[1]); }
        let log = open(DM_LOG.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0o644);
        if log >= 0 {
            dup3(log, 1, 0);
            dup3(log, 2, 0);
            if log > 2 { close(log); }
        }
    }
    let argv: [*const u8; 3] = [DM_SHELL.as_ptr(), DM_LAUNCHER.as_ptr(), core::ptr::null()];
    let envp: [*const u8; 3] = [
        b"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\0".as_ptr(),
        b"HOME=/root\0".as_ptr(),
        core::ptr::null(),
    ];
    execve(DM_SHELL.as_ptr(), argv.as_ptr(), envp.as_ptr());
    // Only reached if the exec failed; the supervisor sees the exit and
    // applies its ceiling.
    write_str("ERROR: execve /bin/sh /bin/greeter-real failed\n");
    exit(1);
}

/// The logger child: drain the chain's pipe into `DM_LOG`, rotating to
/// `DM_LOG_OLD` at `DM_LOG_CAP`, and exit on EOF, which comes when the last
/// process holding the chain's stdout/stderr is gone. Never returns.
unsafe fn run_dm_logger(rfd: i32) -> ! {
    static mut BUF: [u8; 65536] = [0; 65536];
    const AT_FDCWD: usize = -100isize as usize;
    // Leave the serial console alone: nothing here should print there except
    // a failure to open the log.
    let open_log = || open(DM_LOG.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0o644);
    // Keep four boots: .2 -> .3, .1 -> .2, current -> .1. Rotation happens
    // here, once per logger start (a respawned chain within one boot is a new
    // logger too, so a crash-looping greeter still ages the oldest out).
    syscall4(nr::RENAMEAT, AT_FDCWD, DM_LOG_OLD2.as_ptr() as usize,
             AT_FDCWD, DM_LOG_OLD3.as_ptr() as usize);
    syscall4(nr::RENAMEAT, AT_FDCWD, DM_LOG_OLD.as_ptr() as usize,
             AT_FDCWD, DM_LOG_OLD2.as_ptr() as usize);
    syscall4(nr::RENAMEAT, AT_FDCWD, DM_LOG.as_ptr() as usize,
             AT_FDCWD, DM_LOG_OLD.as_ptr() as usize);
    let mut log = open_log();
    if log < 0 {
        write_str("ERROR: greetd logger cannot open /var/log/greetd.log\n");
    }
    let mut size = 0usize;
    if log >= 0 {
        let mut line = [0u8; 48];
        let head = b"=== boot (uptime ";
        let mut p = head.len();
        line[..p].copy_from_slice(head);
        p += fmt_u32(&mut line[p..], monotonic_secs() as u32);
        let t = b" s) ===";
        line[p..p + t.len()].copy_from_slice(t);
        p += t.len();
        line[p] = b'\n';
        p += 1;
        write(log, line.as_ptr(), p);
        size += p;
    }
    let mut rotations = 0u32;
    let buf = &mut *core::ptr::addr_of_mut!(BUF);
    loop {
        let n = read(rfd, buf.as_mut_ptr(), buf.len());
        if n == 0 { break; }
        if n < 0 {
            if leandros_libc::errno::get_errno() == 4 { continue; } // EINTR
            break;
        }
        let n = n as usize;
        if log >= 0 && size + n > DM_LOG_CAP {
            // Past the cap within one logger life: start the file over
            // (O_TRUNC) instead of renaming, so the kept boots .1-.3 survive.
            close(log);
            log = open_log();
            size = 0;
            rotations = rotations.saturating_add(1);
            if log >= 0 {
                let mut line = [0u8; 96];
                let head = b"[init] greetd.log rotated (generation ";
                let mut p = head.len();
                line[..p].copy_from_slice(head);
                p += fmt_u32(&mut line[p..], rotations);
                let tail = b"; earlier output of this boot dropped)\n";
                line[p..p + tail.len()].copy_from_slice(tail);
                p += tail.len();
                write(log, line.as_ptr(), p);
                size += p;
            }
        }
        if log < 0 { continue; } // keep draining so the writers never block
        let mut off = 0usize;
        while off < n {
            let w = write(log, buf.as_ptr().add(off), n - off);
            if w <= 0 { break; }
            off += w as usize;
        }
        size += n;
    }
    exit(0);
}

/// Single-process kills per low-memory episode before the guard gives up on
/// picking and kills the whole graphical login.
const MEM_GUARD_MAX_VICTIMS: u32 = 3;

/// Executables killed only when nothing else in the session is left to
/// pick: the compositor (every client dies with it) and greetd's own
/// processes (the session worker; killing it ends the whole login).
const MEM_GUARD_LAST: &[&[u8]] = &[b"cosmic-comp", b"greetd"];

/// The program a remote login starts (its shell) is spared up to this size, so that the login stays
/// usable; what the shell starts is not.
const MEM_GUARD_SHELL_KIB: u64 = 64 << 10;

/// Relieve memory pressure before the kernel's allocator fails under
/// everything, the way the kernel OOM killer and systemd-oomd do.
///
/// When MemAvailable stays below the floor for a second (`memguard`),
/// the guard SIGKILLs the one process with the largest resident set
/// (`/proc/<pid>/statm`) and page tables among those that belong to the graphical side:
/// everything except init, the serial and VT logins' sessions, the log writer,
/// sshd and the shells it starts, and greetd itself, with the compositor and greetd's session worker taken
/// only if nothing else is left. It names the victim on the console and in
/// greetd.log. If memory is still low after `MEM_GUARD_MAX_VICTIMS` such
/// kills (or there is nothing to pick), it falls back to killing greetd,
/// whose exit path sweeps the rest of the tree and respawns the login under
/// the usual backoff.
///
/// Until 2026-09-26 the fallback was the only action: `/proc/<pid>/status`
/// reported a constant VmRSS, so there was no way to choose a victim.
///
/// Sampling is adaptive: every 2 s while memory is
/// plentiful, every 250 ms once MemAvailable is within reach of
/// the floor at the rate it last fell. A fixed 2 s x 2 checks let a hog
/// allocating ~160 MiB/s exhaust the guest before the second check (x86_64
/// and aarch64 alike), which is what the fast mode is for.
unsafe fn mem_guard(g: &mut memguard::MemGuard, dm_pid: i32, login_pid: i32, logger_pid: i32) {
    let now = monotonic_ms();
    if !g.due(now) { return; }
    let (total, avail) = match meminfo_kib() { Some(v) => v, None => return };
    let memguard::Low { floor, falling } = match g.sample(now, total, avail, || kernel_oom_kills()) { Some(l) => l, None => return };

    let mut line = [0u8; 224];
    let mut p = 0;
    let put = |line: &mut [u8; 224], p: &mut usize, s: &[u8]| {
        let n = s.len().min(line.len() - *p);
        line[*p..*p + n].copy_from_slice(&s[..n]);
        *p += n;
    };
    put(&mut line, &mut p, b"[init] MEMORY PRESSURE: MemAvailable ");
    let mut num = [0u8; 10];
    let n = fmt_u32(&mut num, (avail / 1024) as u32); put(&mut line, &mut p, &num[..n]);
    put(&mut line, &mut p, b" MiB < floor ");
    let n = fmt_u32(&mut num, (floor / 1024) as u32); put(&mut line, &mut p, &num[..n]);
    put(&mut line, &mut p, b" MiB");
    if falling > 0 {
        put(&mut line, &mut p, b", falling ");
        let n = fmt_u32(&mut num, (falling / 1024) as u32); put(&mut line, &mut p, &num[..n]);
        put(&mut line, &mut p, b" MiB/s");
    }
    put(&mut line, &mut p, b"; ");

    let victim = if g.victims < MEM_GUARD_MAX_VICTIMS {
        pick_victim(dm_pid, login_pid, logger_pid)
    } else { None };
    match victim {
        Some(v) => {
            g.victims += 1;
            put(&mut line, &mut p, b"killed pid ");
            let n = fmt_u32(&mut num, v.pid); put(&mut line, &mut p, &num[..n]);
            put(&mut line, &mut p, b" (");
            put(&mut line, &mut p, &v.comm[..v.comm_len]);
            put(&mut line, &mut p, b"), RSS ");
            let n = fmt_u32(&mut num, (v.rss_kib / 1024) as u32); put(&mut line, &mut p, &num[..n]);
            put(&mut line, &mut p, b" MiB");
            if v.tables_kib >= 1024 {
                put(&mut line, &mut p, b" + page tables ");
                let n = fmt_u32(&mut num, (v.tables_kib / 1024) as u32); put(&mut line, &mut p, &num[..n]);
                put(&mut line, &mut p, b" MiB");
            }
            put(&mut line, &mut p, b", the largest outside the text logins\n");
            syscall2(nr::KILL, v.pid as usize, 9);
        }
        None => {
            g.victims = 0;
            put(&mut line, &mut p, b"killing the graphical login (greetd pid ");
            let n = fmt_u32(&mut num, dm_pid as u32); put(&mut line, &mut p, &num[..n]);
            put(&mut line, &mut p, b") and its session\n");
            syscall2(nr::KILL, dm_pid as usize, 9);
        }
    }
    write_str("\n################################################################\n## ");
    write(STDOUT_FILENO, line.as_ptr().add(7), p - 7); // without the "[init] " prefix
    write_str("################################################################\n");
    // The serial console is not always being read (a driver socket with no
    // client drops it), so leave the same fact in the log the chain wrote.
    let fd = open(DM_LOG.as_ptr(), O_WRONLY | O_APPEND, 0);
    if fd >= 0 {
        write(fd, line.as_ptr(), p);
        close(fd);
    }
}

struct Victim { pid: u32, rss_kib: u64, tables_kib: u64, comm: [u8; 16], comm_len: usize }

/// The process with the most resident memory and page tables on the graphical side (see `mem_guard`), with
/// `MEM_GUARD_LAST` executables considered only when nothing else is.
unsafe fn pick_victim(dm_pid: i32, login_pid: i32, logger_pid: i32) -> Option<Victim> {
    let me = getpid() as u32;
    let login_sid = if login_pid > 0 { proc_stat(login_pid as u32).map(|(_, _, _, s)| s) } else { None };
    let last = proc_last_pid();
    let mut best: Option<Victim> = None;
    let mut best_last: Option<Victim> = None;
    let mut pid = 2u32;
    while pid <= last {
        let cur = pid;
        pid += 1;
        if cur == me || cur as i32 == login_pid || cur as i32 == logger_pid || cur as i32 == dm_pid {
            continue;
        }
        let (state, ppid, _pgid, sid) = match proc_stat(cur) { Some(v) => v, None => continue };
        if state == b'Z' || login_sid == Some(sid) || is_vt_session(sid) { continue; }
        let rss_kib = match proc_rss_kib(cur) { Some(r) if r > 0 => r, _ => continue };
        if spared_for_sshd(cur, ppid, rss_kib) { continue; }
        let mut v = Victim { pid: cur, rss_kib, tables_kib: proc_status_num(cur, b"VmPTE:").unwrap_or(0) as u64, comm: [0; 16], comm_len: 0 };
        v.comm_len = proc_comm(cur, &mut v.comm);
        let is_last = MEM_GUARD_LAST.iter().any(|n| &v.comm[..v.comm_len] == *n) && is_system_program(cur);
        let slot = if is_last { &mut best_last } else { &mut best };
        if slot.as_ref().map_or(true, |b| v.rss_kib + v.tables_kib > b.rss_kib + b.tables_kib) { *slot = Some(v); }
    }
    best.or(best_last)
}

/// sshd itself, or the shell of a remote login. Decided by the executable, the owner and the parent:
/// environment and name are the process's own choice.
unsafe fn spared_for_sshd(pid: u32, ppid: u32, rss_kib: u64) -> bool {
    let root_sshd = |p: u32| p > 1 && is_sshd(p) && proc_ruid(p) == Some(0);
    root_sshd(pid) || (root_sshd(ppid) && (is_sshd(pid) || rss_kib <= MEM_GUARD_SHELL_KIB))
}

unsafe fn is_sshd(pid: u32) -> bool {
    let mut buf = [0u8; 128];
    let n = proc_exe(pid, &mut buf);
    // The kernel adds " (deleted)" after an update replaced the file.
    buf[..n] == *b"/usr/sbin/sshd" || buf[..n].starts_with(b"/usr/sbin/sshd (")
}

/// The executable is in a directory only root can write to, or cannot be told.
unsafe fn is_system_program(pid: u32) -> bool {
    let mut buf = [0u8; 128];
    let n = proc_exe(pid, &mut buf);
    n == 0 || [&b"/bin/"[..], b"/sbin/", b"/usr/bin/", b"/usr/sbin/", b"/usr/libexec/"].iter().any(|d| buf[..n].starts_with(d))
}

/// The target of `/proc/<pid>/exe`; 0 when it cannot be read.
unsafe fn proc_exe(pid: u32, out: &mut [u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    const READLINKAT: usize = 267;
    #[cfg(not(target_arch = "x86_64"))]
    const READLINKAT: usize = 78;
    const AT_FDCWD: usize = -100isize as usize;
    let mut path = [0u8; 32];
    let mut p = 0;
    for &b in b"/proc/" { path[p] = b; p += 1; }
    p += fmt_u32(&mut path[p..], pid);
    for &b in b"/exe\0" { path[p] = b; p += 1; }
    let r = syscall4(READLINKAT, AT_FDCWD, path.as_ptr() as usize, out.as_mut_ptr() as usize, out.len());
    if r > 0 { r as usize } else { 0 }
}

/// The real uid from `/proc/<pid>/status` (`Uid:`).
unsafe fn proc_ruid(pid: u32) -> Option<u32> { proc_status_num(pid, b"Uid:") }

/// The first number of the line `key` of `/proc/<pid>/status`.
unsafe fn proc_status_num(pid: u32, key: &[u8]) -> Option<u32> {
    let mut path = [0u8; 32];
    let mut p = 0;
    for &b in b"/proc/" { path[p] = b; p += 1; }
    p += fmt_u32(&mut path[p..], pid);
    for &b in b"/status\0" { path[p] = b; p += 1; }
    let mut buf = [0u8; 2048];
    let n = read_file(&path[..p], &mut buf);
    let line = buf[..n].split(|&b| b == b'\n').find(|l| l.starts_with(key))?;
    parse_u32(line[key.len()..].split(|&b| b == b' ' || b == b'\t').find(|f| !f.is_empty())?)
}

/// How many processes the kernel has ended for memory since boot: `oom_kills`, among the first lines of `/proc/kmemstat`.
unsafe fn kernel_oom_kills() -> Option<u64> {
    let mut buf = [0u8; 1024];
    let n = read_file(b"/proc/kmemstat\0", &mut buf);
    let line = buf[..n].split(|&b| b == b'\n').find(|l| l.starts_with(b"oom_kills "))?;
    Some(parse_u32(&line[10..])? as u64)
}

/// Resident set of `pid` in KiB (`/proc/<pid>/statm` field 2, pages).
unsafe fn proc_rss_kib(pid: u32) -> Option<u64> {
    let mut path = [0u8; 32];
    let mut p = 0;
    for &b in b"/proc/" { path[p] = b; p += 1; }
    p += fmt_u32(&mut path[p..], pid);
    for &b in b"/statm\0" { path[p] = b; p += 1; }
    let mut buf = [0u8; 128];
    let n = read_file(&path[..p], &mut buf);
    if n == 0 { return None; }
    let mut f = buf[..n].split(|&b| b == b' ' || b == b'\n').filter(|f| !f.is_empty());
    let _size = f.next()?;
    Some(parse_u32(f.next()?)? as u64 * 4)
}

/// The comm (executable name) from `/proc/<pid>/stat`, into `out`.
unsafe fn proc_comm(pid: u32, out: &mut [u8; 16]) -> usize {
    let mut path = [0u8; 32];
    let mut p = 0;
    for &b in b"/proc/" { path[p] = b; p += 1; }
    p += fmt_u32(&mut path[p..], pid);
    for &b in b"/stat\0" { path[p] = b; p += 1; }
    let mut buf = [0u8; 128];
    let n = read_file(&path[..p], &mut buf);
    let line = &buf[..n];
    let open = match line.iter().position(|&b| b == b'(') { Some(i) => i + 1, None => return 0 };
    let close = match line.iter().rposition(|&b| b == b')') { Some(i) => i, None => return 0 };
    if close < open { return 0; }
    let len = (close - open).min(out.len());
    out[..len].copy_from_slice(&line[open..open + len]);
    len
}

/// `(MemTotal, MemAvailable)` in KiB from /proc/meminfo.
unsafe fn meminfo_kib() -> Option<(u64, u64)> {
    let mut buf = [0u8; 512];
    let n = read_file(b"/proc/meminfo\0", &mut buf);
    if n == 0 { return None; }
    let mut total = None;
    let mut avail = None;
    for line in buf[..n].split(|&b| b == b'\n') {
        let key_end = match line.iter().position(|&b| b == b':') { Some(i) => i, None => continue };
        let val = line[key_end + 1..].split(|&b| b == b' ').find(|f| !f.is_empty());
        let v = match val.and_then(parse_u32) { Some(v) => v as u64, None => continue };
        match &line[..key_end] {
            b"MemTotal" => total = Some(v),
            b"MemAvailable" => avail = Some(v),
            _ => {}
        }
    }
    Some((total?, avail?))
}

/// Record the supervised greetd pid so a root shell can `kill` the chain
/// (`kill $(cat /run/greetd-init.pid)`); with /etc/leandros/text-login in
/// place first, the supervisor then leaves it down.
unsafe fn write_pid_file(pid: u32) {
    let fd = open(DM_PID_FILE.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 { return; }
    let mut buf = [0u8; 11];
    let mut n = pid;
    let mut i = buf.len() - 1;
    buf[i] = b'\n';
    if n == 0 { i -= 1; buf[i] = b'0'; }
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    write(fd, buf.as_ptr().add(i), buf.len() - i);
    close(fd);
}

/// Runs in the forked child: become a session leader, claim the console as
/// the controlling tty, then exec login. `init.shell=1` on the kernel command
/// line starts a root shell instead when that fails, to repair an image without
/// a working login; without it nobody gets in unasked.
unsafe fn run_session() {
    setsid();
    ioctl(0, TIOCSCTTY, 1);

    let path = b"/bin/login\0";
    let argv: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
    let envp: [*const u8; 1] = [core::ptr::null()];
    execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());

    if !cmdline_has(b"init.shell=1") {
        write_str("ERROR: execve /bin/login failed (init.shell=1 on the kernel command line gives a root shell)\n");
        usleep(5_000_000);
        return;
    }
    write_str("ERROR: execve /bin/login failed, starting /bin/shell (init.shell=1)\n");
    let path = b"/bin/shell\0";
    let argv: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
    execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());

    write_str("ERROR: execve /bin/shell failed!\n");
}

/// Create `/run/user/<uid>` (0700, owned uid:gid) for every account in
/// /etc/passwd except root, whose `/run/user/0` the VFS seeds at boot.
///
/// This is the job pam_systemd/logind does per login on Linux. Here it has to
/// happen in init, as root, because `/run/user` is a 0755 root tmpfs mount and
/// the VFS enforces that: the `mkdir -p "$XDG_RUNTIME_DIR"` in /etc/profile and
/// start-cosmic-leandros runs as the session user and is EACCES there. Without
/// this a uid-1000 session has nowhere to bind its wayland-N and session-bus
/// sockets and never reaches a desktop; the greeter account (uid 990) needs
/// its own for the greeter phase's sockets (see /etc/profile).
///
/// tmpfs is volatile, so this runs on every boot. The parse is deliberately
/// tolerant: a malformed line is skipped, and a directory that already exists
/// is simply re-owned.
///
/// Also seeds `/run/cosmic-greeter` for the `cosmic-greeter` account while
/// it is here reading /etc/passwd for exactly this reason. Upstream ships it
/// via tmpfiles.d (`debian/cosmic-greeter.tmpfiles`):
///   d /run/cosmic-greeter 0755 cosmic-greeter cosmic-greeter -
/// cosmic-config's system-scope store (used by the a11y/settings-daemon
/// glue linked into the greeter binary) lands there; without it the greeter
/// logs a missing-directory complaint every boot.
unsafe fn seed_runtime_dirs() {
    let fd = open(b"/etc/passwd\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 {
        write_str("no /etc/passwd; skipping /run/user seeding\n");
        return;
    }
    let mut buf = [0u8; 8192];
    let mut total = 0usize;
    loop {
        if total >= buf.len() { break; }
        let n = read(fd, buf.as_mut_ptr().add(total), buf.len() - total);
        if n <= 0 { break; }
        total += n as usize;
    }
    close(fd);

    for line in buf[..total].split(|&b| b == b'\n') {
        if line.is_empty() || line[0] == b'#' { continue; }
        let mut fields = line.split(|&b| b == b':');
        let name = fields.next();
        let _pw = fields.next();
        let uid = match fields.next().and_then(parse_u32) { Some(u) => u, None => continue };
        let gid = match fields.next().and_then(parse_u32) { Some(g) => g, None => continue };
        if uid == 0 { continue; }

        if name == Some(&b"cosmic-greeter"[..]) {
            // Mode and ownership mirror upstream's tmpfiles.d line exactly
            // (0755, cosmic-greeter:cosmic-greeter) — see this function's
            // doc comment. uid/gid come from /etc/passwd rather than a
            // hardcoded 990 so a re-staged account still gets this right.
            mkdir(b"/run/cosmic-greeter\0".as_ptr(), 0o755);
            if chown(b"/run/cosmic-greeter\0".as_ptr(), uid, gid) != 0 {
                write_str("WARNING: chown of /run/cosmic-greeter failed\n");
            }
        }

        // "/run/user/" + decimal uid + NUL.
        let mut path = [0u8; 32];
        let prefix = b"/run/user/";
        path[..prefix.len()].copy_from_slice(prefix);
        let mut digits = [0u8; 10];
        let mut n = uid;
        let mut i = digits.len();
        if n == 0 { i -= 1; digits[i] = b'0'; }
        while n > 0 { i -= 1; digits[i] = b'0' + (n % 10) as u8; n /= 10; }
        let dl = digits.len() - i;
        path[prefix.len()..prefix.len() + dl].copy_from_slice(&digits[i..]);
        // path is NUL-terminated by the zeroed buffer.

        mkdir(path.as_ptr(), 0o700);
        if chown(path.as_ptr(), uid, gid) != 0 {
            write_str("WARNING: chown of /run/user/");
            write_u32(uid);
            write_str(" failed\n");
        }

        let _gecos = fields.next();
        if let Some(home) = fields.next() { seed_home_dir(home, uid, gid); }
    }
}

/// Create a missing `/home/<name>` for a passwd account: 0700, owned by the
/// account, with the XDG base dirs (.config, .cache, .local) the COSMIC
/// session `create_dir_all`s under. Runs after /etc/fstab is mounted, so on
/// the persistent home volume (LABEL=leandros-home) an account added to the
/// image after the volume was created still gets a home. An existing home is
/// never touched: not its mode, not its owner, not its contents.
unsafe fn seed_home_dir(home: &[u8], uid: u32, gid: u32) {
    const PFX: &[u8] = b"/home/";
    if home.len() <= PFX.len() || home.len() > 64 || !home.starts_with(PFX)
        || home[PFX.len()..].contains(&b'/') { return; }
    let mut path = [0u8; 80];
    path[..home.len()].copy_from_slice(home);
    if mkdir(path.as_ptr(), 0o700) != 0 { return; } // exists (or no /home)
    chown(path.as_ptr(), uid, gid);
    chmod(path.as_ptr(), 0o700);
    for sub in [&b"/.config"[..], b"/.cache", b"/.local"] {
        let mut p = [0u8; 80];
        p[..home.len()].copy_from_slice(home);
        p[home.len()..home.len() + sub.len()].copy_from_slice(sub);
        mkdir(p.as_ptr(), 0o700);
        chown(p.as_ptr(), uid, gid);
    }
    write_str("init: created ");
    out_bytes(&home[..]);
    write_str("\n");
}

fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() || s.len() > 10 { return None; }
    let mut v: u32 = 0;
    for &b in s {
        if !b.is_ascii_digit() { return None; }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(v)
}

/// The initrd's files are not openable by path once the disk root is "/", so
/// when /mnt has no /lib/modules/<this kernel's build-id>, copy the initrd's
/// /lib/modules/<id>/ (regular files only, a few MB) into /run/modules/<id>/.
/// /run is a VFS tmpfs that shadows the disk and survives the pivot; nothing
/// is written to the disk root. kmodctl searches both places.
unsafe fn stage_modules() {
    let mut id = [0u8; 80];
    let n = read_file(b"/proc/kmod_buildid\0", &mut id);
    let mut il = 0;
    while il < n && il < 64 && id[il].is_ascii_hexdigit() { il += 1; }
    if il == 0 { return; }
    let idv = &id[..il];
    let mk = |pre: &[u8], tail: &[u8], out: &mut [u8; 256]| -> usize {
        let mut l = 0;
        for part in [pre, idv, tail] {
            out[l..l + part.len()].copy_from_slice(part);
            l += part.len();
        }
        out[l] = 0;
        l
    };
    let mut p = [0u8; 256];
    mk(b"/mnt/lib/modules/", b"", &mut p);
    let fd = open(p.as_ptr(), O_RDONLY, 0);
    if fd >= 0 {
        close(fd);
        // Test knob kmod.stage=1 stages anyway, to exercise the no-modules-on-root path.
        let mut cl = [0u8; 2048];
        let m = read_file(b"/proc/cmdline\0", &mut cl);
        if !cl[..m].windows(12).any(|w| w == b"kmod.stage=1") { return; }
    }
    mk(b"/lib/modules/", b"", &mut p);
    let mut q = [0u8; 256];
    mkdir(b"/run/modules\0".as_ptr(), 0o755);
    mk(b"/run/modules/", b"", &mut q);
    mkdir(q.as_ptr(), 0o755);
    static mut LIST: [u8; 61440] = [0; 61440];
    static mut CHUNK: [u8; 32768] = [0; 32768];
    let list = &mut *core::ptr::addr_of_mut!(LIST);
    let chunk = &mut *core::ptr::addr_of_mut!(CHUNK);
    let ll = read_file(b"/proc/kmod_initrd\0", list);
    if ll == 0 { write_str("modules: no initrd /lib/modules/<id>; nothing to stage\n"); return; }
    // CONFIG_MODULES_ON_ROOT: the initrd has only the modules of the start, and the root is of another build.
    if list[..ll].split(|&b| b == b'\n').any(|n| n == b"modules.root") && fd < 0 {
        write_str("modules: WARNING: the root file system has no /lib/modules/");
        out_bytes(idv);
        write_str(": drivers that are not in the initrd are missing until it is updated to this kernel's build\n");
    }
    let (mut total, mut files) = (0usize, 0u32);
    for name in list[..ll].split(|&b| b == b'\n') {
        let nl = name.len();
        if nl == 0 || nl > 100 || name[0] == b'.' { continue; }
        let (mut sp, mut dp) = ([0u8; 256], [0u8; 256]);
        let l = mk(b"/lib/modules/", b"/", &mut sp);
        sp[l..l + nl].copy_from_slice(name); sp[l + nl] = 0;
        let l = mk(b"/run/modules/", b"/", &mut dp);
        dp[l..l + nl].copy_from_slice(name); dp[l + nl] = 0;
        let sfd = open(sp.as_ptr(), O_RDONLY, 0);
        if sfd < 0 { continue; }
        let ofd = open(dp.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o644);
        if ofd >= 0 {
            loop {
                let got = read(sfd, chunk.as_mut_ptr(), chunk.len());
                if got <= 0 { break; }
                write(ofd, chunk.as_ptr(), got as usize);
                total += got as usize;
            }
            close(ofd);
            files += 1;
        }
        close(sfd);
    }
    write_str("modules: staged ");
    write_u32(files);
    write_str(" files (");
    write_u32((total / 1024) as u32);
    write_str(" KiB) from the initrd into /run/modules/<build-id> (disk root has none)\n");
}

/// Raw mount(2): the negative errno, or 0.
unsafe fn mount_raw(src: &[u8], dst: &[u8], fstype: &[u8], flags: usize) -> isize {
    syscall5(nr::MOUNT, src.as_ptr() as usize, dst.as_ptr() as usize,
             fstype.as_ptr() as usize, flags, 0)
}

/// The kernel command line (empty when /proc/cmdline is unreadable, which is
/// logged: root=/rootwait=/root.fail= are then silently at their defaults).
unsafe fn read_cmdline(buf: &mut [u8; 4096]) -> &[u8] {
    let n = read_file(b"/proc/cmdline\0", buf);
    if n == 0 {
        write_str("[init] warning: /proc/cmdline unreadable or empty; root=, rootwait= and root.fail= use their defaults\n");
    }
    &buf[..n]
}

/// Flush filesystems in a forked child, waiting at most 5 s: a stuck disk
/// must not be able to block the reboot (the child is abandoned on timeout).
unsafe fn bounded_sync() {
    const WNOHANG: i32 = 1;
    let pid = fork();
    if pid < 0 { return; }
    if pid == 0 {
        syscall0(nr::SYNC);
        exit(0);
    }
    let start = monotonic_ms();
    loop {
        let mut status = 0i32;
        let r = wait4(pid, &mut status, WNOHANG, core::ptr::null_mut());
        if r == pid || r < 0 { return; }
        if monotonic_ms().saturating_sub(start) > 5_000 {
            write_str("[init] sync did not finish in 5 s; rebooting anyway\n");
            syscall2(nr::KILL, pid as usize, 9);
            return;
        }
        usleep(20_000);
    }
}

/// The root could not be mounted or pivoted. With `root.fail=reboot` on the
/// command line (opt-in, meant for trial boot entries that must fall back to
/// the previous entry; never set on a default entry): say so, wait 10 s (time
/// to read the console) and restart. Without it, return and let the caller
/// park (the default). Only after a failed pivot (`mounted`) is there a
/// filesystem to flush, and then the sync is time-bounded.
unsafe fn root_failed(mounted: bool) {
    let mut cl = [0u8; 4096];
    if !rootspec::fail_reboot(read_cmdline(&mut cl)) { return; }
    write_str("[init] root.fail=reboot: restarting in 10 s\n");
    usleep(10_000_000);
    if mounted { bounded_sync(); }
    let r = syscall4(nr::REBOOT, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, LINUX_REBOOT_CMD_RESTART, 0);
    write_str("[init] ERROR: reboot(2) failed: ");
    write_u32((-r) as u32);
    write_str("\n");
}

/// The live root (`leandros.live=1`, the release ISO): `/dev/root` read-only on /run/live/ro, a tmpfs on /run/live/rw,
/// and on /mnt an overlay of the two. The medium may be one that cannot be written (an optical disc), and one that
/// can (a USB stick) stays as it was made: the installer copies the root from it block by block. Everything the
/// session writes is in memory and gone at power off. /run is the VFS tmpfs that survives the pivot, so both layers
/// stay where they are mounted.
unsafe fn mount_live_root() -> bool {
    const MS_RDONLY: usize = 1;
    for d in [&b"/run/live\0"[..], b"/run/live/ro\0", b"/run/live/rw\0"] { mkdir(d.as_ptr(), 0o755); }
    if !mount_root(b"/run/live/ro\0", MS_RDONLY) { return false; }
    if mount(b"tmpfs\0".as_ptr(), b"/run/live/rw\0".as_ptr(), b"tmpfs\0".as_ptr(), 0, b"mode=0755\0".as_ptr()) < 0 {
        write_str("live root: mounting the tmpfs for changes failed\n");
        return false;
    }
    mkdir(b"/run/live/rw/upper\0".as_ptr(), 0o755);
    mkdir(b"/run/live/rw/work\0".as_ptr(), 0o755);
    let r = mount(b"overlay\0".as_ptr(), b"/mnt\0".as_ptr(), b"overlay\0".as_ptr(), 0,
                  b"lowerdir=/run/live/ro,upperdir=/run/live/rw/upper,workdir=/run/live/rw/work\0".as_ptr());
    if r < 0 {
        write_str("live root: mounting the overlay failed\n");
        return false;
    }
    true
}

/// `/usr/lib/leandros/live-setup` of a release image: what only the live session has (the account without a
/// password, the automatic login, no mount of a home volume of the machine). It writes into the overlay, so an
/// installed system has none of it. Waited for, at most 30 s.
unsafe fn live_hook() {
    const PATH: &[u8] = b"/usr/lib/leandros/live-setup\0";
    if !exists(PATH) {
        write_str("live root: no /usr/lib/leandros/live-setup in this image\n");
        return;
    }
    let pid = fork();
    if pid == 0 {
        let null = open(b"/dev/null\0".as_ptr(), O_RDONLY, 0);
        if null >= 0 {
            dup3(null, 0, 0);
            if null > 2 { close(null); }
        }
        let argv: [*const u8; 2] = [PATH.as_ptr(), core::ptr::null()];
        let path = b"PATH=/usr/sbin:/usr/bin:/sbin:/bin\0";
        let envp: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
        execve(PATH.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    if pid < 0 { return; }
    let start = monotonic_ms();
    loop {
        let mut status = 0i32;
        let r = wait4(pid, &mut status, 1, core::ptr::null_mut());
        if r == pid || r < 0 {
            if r == pid && status != 0 {
                write_str("live-setup exited with status ");
                write_u32(status as u32);
                write_str("\n");
            }
            return;
        }
        if monotonic_ms().saturating_sub(start) > 30_000 {
            syscall2(nr::KILL, pid as usize, 9);
            wait4(pid, &mut status, 0, core::ptr::null_mut());
            write_str("live-setup timed out; killed\n");
            return;
        }
        usleep(20_000);
    }
}

/// Mount `/dev/root` on `dst` (/mnt).
///
/// ENODEV means "no root device yet": a USB stick can finish enumerating
/// well after init starts, so retry every 100 ms for `rootwait=<seconds>`
/// (default 30), saying so once a second.
///
/// With `root=` on the command line the named device is the only candidate:
/// a root that never appears (or a kernel that cannot resolve it) fails,
/// printing the wanted id; it never falls back to another disk. Without
/// `root=` a missing root or a kernel that does not know `/dev/root`
/// (EINVAL) falls back to the historical `/dev/vdb`, QEMU's root disk.
unsafe fn mount_root(dst: &[u8], flags: usize) -> bool {
    const ENODEV: isize = 19;
    const EINVAL: isize = 22;
    const ENOTUNIQ: isize = 76;
    const STEP_MS: u32 = 100;
    let mut cl = [0u8; 4096];
    let cmdline = read_cmdline(&mut cl);
    let wanted = rootspec::root_spec(cmdline);
    let limit_ms = rootspec::rootwait_secs(cmdline).saturating_mul(1000);
    const EIO: isize = 5;
    let mut waited_ms: u32 = 0;
    let mut transient_retries = 0u32;
    loop {
        let r = mount_raw(b"/dev/root\0", dst, b"f2fs\0", flags);
        if r == 0 { return true; }
        // A named root that answers EINVAL/EIO may be a stick still settling:
        // retry 3 times, 500 ms apart, before giving up.
        if wanted.is_some() && (r == -EINVAL || r == -EIO) && transient_retries < 3 {
            transient_retries += 1;
            write_str("mount /dev/root: transient error, retrying\n");
            usleep(500_000);
            continue;
        }
        if r == -ENODEV && waited_ms < limit_ms {
            if waited_ms % 1000 == 0 {
                write_str("Waiting for the root device");
                if let Some(w) = wanted {
                    write_str(" root=");
                    out_bytes(w);
                }
                write_str(" (");
                write_u32(waited_ms / 1000);
                write_str(" s)...\n");
            }
            usleep(STEP_MS * 1000);
            waited_ms += STEP_MS;
            continue;
        }
        write_str("mount /dev/root failed (errno ");
        write_u32((-r) as u32);
        write_str(")");
        if let Some(w) = wanted {
            write_str(": root=");
            out_bytes(w);
            write_str(" is not available; not falling back to another disk\n");
            if r == -ENOTUNIQ { write_str("(more than one candidate matched)\n"); }
            return false;
        }
        if r == -ENODEV || r == -EINVAL {
            write_str(", falling back to /dev/vdb\n");
            return mount_raw(b"/dev/vdb\0", dst, b"f2fs\0", flags) == 0;
        }
        write_str("\n");
        if r == -ENOTUNIQ {
            // Two or more removable f2fs volumes, none singled out by the boot
            // disk or the partition type (the kernel log lists them). Mounting
            // a guess read-write could damage someone else's stick: stop.
            write_str("More than one disk could be the root filesystem (see the [BLK] line above).\n");
            write_str("Remove the extra USB disks, or put root=PARTUUID=<id>, root=LABEL=<label> or root=/dev/<name>\n");
            write_str("in the boot entry's cmdline (write-usb.sh does this by default).\n");
        }
        return false;
    }
}

/// Mount what `/etc/fstab` lists, with its options, in the order of the lines as `mount -a` does: a bind mount or an
/// overlay may need any earlier one, which its own mount point does not show. The root is mounted already (see the
/// bootstrap mount above): when its entry asks for more than `rw`, it is remounted with that. Left out: `noauto`, swap, and `_netdev` (there is no network yet: `mount -a -O _netdev`
/// once there is). A failed mount only warns (whether or not it says `nofail`): init must reach a login prompt with or
/// without the data disk. Helpers (`/sbin/mount.<type>`) are not run here.
unsafe fn mount_from_fstab() {
    use leandros_libc::fstab::{self, ms, user, Line, Parsed};
    static mut TEXT: [u8; 65536] = [0; 65536];
    let content = match fstab::read_text(b"/etc/fstab\0".as_ptr(), &mut *core::ptr::addr_of_mut!(TEXT)) {
        Some(t) => t,
        None => {
            // ENOENT: no table, nothing to do.
            if leandros_libc::get_errno() != 2 { write_str("WARNING: /etc/fstab cannot be used (unreadable, not text, or over 64 KiB)\n"); }
            return;
        }
    };
    for (line, entry) in fstab::entries(content) {
        let entry = match entry {
            Line::Entry(e) => e,
            Line::Skip => continue,
            Line::Bad(why) => { write_str("WARNING: /etc/fstab: "); write_str(why); write_str(": "); write_str(line); write_str("\n"); continue; }
        };
        let mut p = Parsed::default();
        if let Err(e) = p.add(entry.options.bytes()) {
            write_str("WARNING: /etc/fstab: "); write_str(entry.mountpoint.as_str()); write_str(": "); write_str(e.text()); write_str(", not mounted\n");
            continue;
        }
        if entry.mountpoint.bytes() == b"/" {
            if p.flags == 0 { continue; }
            p.flags = (p.flags & !ms::BIND) | ms::REMOUNT;
            write_str("Remounting / with the options of /etc/fstab (");
            write_str(entry.options.as_str());
            write_str(")\n");
        } else {
            if p.user & (user::NOAUTO | user::NETDEV) != 0 { continue; }
            write_str("Mounting ");
            write_str(entry.device.as_str());
            write_str(" at ");
            write_str(entry.mountpoint.as_str());
            write_str(" (");
            write_str(entry.fstype.as_str());
            write_str(")...\n");
            mkdir(entry.mountpoint.as_ptr(), 0o755);
        }
        // `loop`: a loop device on the file, open until the mount is done.
        let root = entry.mountpoint.bytes() == b"/";
        let file = if root { Ok(None) } else { leandros_libc::loopdev::for_mount(entry.device.as_ptr(), &mut p) };
        let source = match &file { Ok(Some(a)) => a.dev.as_ptr(), _ => entry.device.as_ptr() };
        if file.is_err() || fstab::mount_steps(source, entry.mountpoint.as_ptr(), entry.fstype.bytes(), &p) != 0 {
            write_str(if p.user & user::NOFAIL != 0 { "  WARNING: mount failed (nofail, continuing)\n" }
                      else { "  WARNING: mount failed\n" });
        }
    }
}

/// Write `data` to the (NUL-terminated) cgroupfs control file `path`.
unsafe fn cg_write(path: &[u8], data: &[u8]) -> bool {
    let fd = open(path.as_ptr(), O_WRONLY, 0);
    if fd < 0 { return false; }
    let r = write(fd, data.as_ptr(), data.len());
    close(fd);
    r == data.len() as isize
}

// Console output is line-buffered: pieces accumulate here and go out in ONE
// write() per completed line, so a kernel console line cannot splice into the
// middle of an "[init] ..." line (the harnesses match whole lines). init is
// single-threaded; fork() below flushes any partial line first.
static mut OUT_BUF: [u8; 512] = [0u8; 512];
static mut OUT_LEN: usize = 0;

unsafe fn out_flush_upto(n: usize) {
    let buf = &mut *core::ptr::addr_of_mut!(OUT_BUF);
    if n == 0 { return; }
    write(STDOUT_FILENO, buf.as_ptr(), n);
    let len = OUT_LEN;
    buf.copy_within(n..len, 0);
    OUT_LEN = len - n;
}

/// Flush a trailing partial line too (before fork/exit, or on overflow).
unsafe fn out_flush() {
    out_flush_upto(OUT_LEN);
}

unsafe fn fork() -> i32 {
    out_flush();
    let pid = libc_fork();
    if pid == 0 { requests_unblock(); } // children must not inherit init's blocked signals
    pid
}

unsafe fn out_bytes(b: &[u8]) {
    let buf = &mut *core::ptr::addr_of_mut!(OUT_BUF);
    for &c in b {
        if OUT_LEN == buf.len() { out_flush(); }
        buf[OUT_LEN] = c;
        OUT_LEN += 1;
        if c == b'\n' { out_flush(); }
    }
}

unsafe fn write_str(s: &str) {
    out_bytes(s.as_bytes());
}

unsafe fn write_u32(mut n: u32) {
    let mut buf = [0u8; 10];
    if n == 0 {
        out_bytes(b"0");
        return;
    }
    let mut i = 10usize;
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out_bytes(&buf[i..]);
}
