//! polkit-agent-helper-1: what the session's authentication agent (the password dialog of
//! cosmic-osd) starts to check a password. Name, arguments and dialogue are polkit's:
//!
//!   polkit-agent-helper-1 USER
//!   stdin:   the cookie, then the password, one line each
//!   stdout:  `PAM_TEXT_INFO <text>`, `PAM_PROMPT_ECHO_OFF <text>`, then `SUCCESS` or `FAILURE`
//!
//! It is installed where Alpine's polkit has it, /usr/lib/polkit-1: that path is compiled into
//! cosmic-osd.
//!
//! Unlike polkit's it has no privileges and checks nothing itself: sudo does. The only questions
//! asked on LeandrOS are those of the PackageKit facade (src/packagekit.rs). The cookie leads to
//! the facade's socket and says which operation the question is about (src/pkop.rs). The operation
//! is read and checked before the prompt, the prompt is made from it, and exactly that is given to
//! sudo with the password: one password, one operation. `sudo -k` neither uses nor leaves an
//! authentication for later.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[path = "../pkop.rs"]
mod pkop;

const MAX_LINE: usize = 1024;
/// For the user, and for sudo (a wrong password is answered after a delay).
const ANSWER: Duration = Duration::from_secs(300);
const CHECK: Duration = Duration::from_secs(60);

/// Wait until `fd` can be read; `false` at the deadline.
fn readable(fd: i32, until: Instant) -> bool {
    loop {
        let ms = until.saturating_duration_since(Instant::now()).as_millis() as i32;
        let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        match unsafe { libc::poll(&mut p, 1, ms) } {
            1 => return true,
            -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => return false,
        }
    }
}

/// A line from `fd`, without the newline. Read byte by byte: nothing may stay in a buffer.
fn line(fd: i32, until: Instant) -> Option<Vec<u8>> {
    let mut line = Vec::with_capacity(MAX_LINE); // never grows, so no copy of a password is left behind
    let mut b = [0u8; 1];
    while readable(fd, until) {
        // SAFETY: one byte into a one-byte buffer.
        match unsafe { libc::read(fd, b.as_mut_ptr().cast(), 1) } {
            1 if b[0] == b'\n' => return Some(line),
            1 if line.len() < MAX_LINE => line.push(b[0]),
            _ => break,
        }
    }
    wipe(&mut line);
    None
}

fn wipe(b: &mut [u8]) {
    for x in b.iter_mut() {
        // SAFETY: a valid reference; volatile, so the store is not optimised away.
        unsafe { std::ptr::write_volatile(x, 0) };
    }
}

fn say(line: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(line.as_bytes()).and_then(|()| o.write_all(b"\n")).and_then(|()| o.flush());
}

fn peer_uid(s: &UnixStream) -> Option<u32> {
    let mut c = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut n = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a ucred and its size.
    let r = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut c as *mut libc::ucred).cast(), &mut n) };
    (r == 0).then_some(c.uid)
}

fn ask() -> Option<()> {
    let user = std::ffi::CString::new(std::env::args().nth(1)?).ok()?;
    // SAFETY: a valid C string; the result is read before any other call. This program has one thread.
    let uid = unsafe {
        let pw = libc::getpwnam(user.as_ptr());
        // sudo asks for the password of the user who runs it, never for somebody else's.
        if pw.is_null() || (*pw).pw_uid != libc::getuid() {
            return None;
        }
        (*pw).pw_uid
    };
    let soon = Instant::now() + Duration::from_secs(10);
    let cookie = String::from_utf8(line(0, soon)?).ok()?;
    let sock = UnixStream::connect(pkop::socket_path(&cookie).ok()?).ok()?;
    if peer_uid(&sock) != Some(uid) {
        return None;
    }
    // The operation, once: nothing the facade sends later can change it.
    let mut op = String::new();
    sock.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    BufReader::with_capacity(1, sock.try_clone().ok()?).take(16 * 1024).read_line(&mut op).ok()?;
    let op = op.strip_suffix('\n')?;
    if !pkop::cookie_is_for(&cookie, op) {
        return None;
    }
    let (verb, names) = pkop::from_line(op)?;
    sock.set_read_timeout(None).ok()?;

    let what = pkop::describe(&verb, &names);
    // For the body of the dialog, whatever its caller wrote there.
    say(&format!("PAM_TEXT_INFO Your password is needed to {what}."));
    say(&format!("PAM_PROMPT_ECHO_OFF Password to {what}"));
    let mut password = line(0, Instant::now() + ANSWER)?;
    // sudo and what it runs write to the facade; sudo's words about the password stay here.
    let child = Command::new(pkop::SUDO)
        .args(["-k", "-S", "-p", "", "--", pkop::HELPER, &verb])
        .args(&names)
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(sock))
        .stderr(Stdio::piped())
        .spawn();
    let written = child.ok().and_then(|mut c| {
        let mut i = c.stdin.take()?;
        i.write_all(&password).and_then(|()| i.write_all(b"\n")).ok()?;
        Some(c) // closes the pipe: one try, and nothing to read for the command
    });
    wipe(&mut password);
    let mut child = written?;
    let err = child.stderr.take()?;
    let until = Instant::now() + CHECK;
    // sudo ends without the line when it refuses.
    while let Some(l) = line(err.as_raw_fd(), until) {
        if l == pkop::ACCEPTED.as_bytes() {
            return Some(());
        }
    }
    let _ = child.kill();
    None
}

fn main() {
    // SAFETY: plain call. No other program of the user may read the password from this one.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    match ask() {
        Some(()) => say("SUCCESS"),
        None => {
            say("FAILURE");
            std::process::exit(1);
        }
    }
}
