//! leandros-pk-helper: the part of the PackageKit facade (`leandros-sysbus packagekit`, which runs
//! as the session user) that runs as root.
//!
//!   leandros-pk-helper <update|add|del|upgrade> [--] [names...]
//!
//! It has no set-user-ID bit and refuses to run for anybody but root (exit 77): sudo starts it, for
//! each change after it has asked for the password. /etc/sudoers says who may. It checks the
//! operation and runs /usr/sbin/apk (the LeandrOS wrapper that refuses to remove
//! leandros-base/musl) with fixed flags and a clean environment.
//!
//! A change must not stop half way because its caller goes: this process is apk's parent, in a
//! session of its own, ignores the signals of a closing session, reads all of apk's output into
//! /var/log/leandros-packages.log and passes it on only as long as somebody takes it. One change
//! runs at a time (exit 75 otherwise). `PENDING` exists while apk works; when it is found at the
//! next start, apk was interrupted, and `apk fix` runs first. It stays until an `apk fix` succeeds.
//!
//! With a socket as standard output it speaks the protocol of src/pkop.rs.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "../pkop.rs"]
mod pkop;

const APK: &str = "/usr/sbin/apk";
const LOCK: &str = "/run/leandros-packages.lock";
const STATE_DIR: &str = "/var/lib/leandros";
const PENDING: &str = "/var/lib/leandros/packages.pending";
const LOG: &str = "/var/log/leandros-packages.log";
const LOG_MAX: u64 = 1 << 20;
/// How long the output is read on after apk's end: a program that a package script left running may
/// keep the pipe open, silently or not.
const DRAIN_SILENCE: Duration = Duration::from_millis(300);
const DRAIN_MAX: Duration = Duration::from_secs(2);
const IGNORED: [i32; 5] = [libc::SIGHUP, libc::SIGPIPE, libc::SIGTERM, libc::SIGINT, libc::SIGQUIT];

/// The caller, on standard output. After the first line it does not take in time it gets no more.
struct Caller {
    socket: bool,
    gone: bool,
}

impl Caller {
    fn new() -> Caller {
        // SAFETY: an all-zero stat is valid, and fstat fills it.
        let socket = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            libc::fstat(1, &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFSOCK
        };
        Caller { socket, gone: false }
    }

    fn send(&mut self, line: &str) {
        if self.gone {
            return;
        }
        let mut b: Vec<u8> = line.bytes().take(1024).collect();
        b.push(b'\n');
        let mut p = libc::pollfd { fd: 1, events: libc::POLLOUT, revents: 0 };
        // SAFETY: valid pointers and lengths.
        let n = unsafe {
            if libc::poll(&mut p, 1, 2000) != 1 {
                -1
            } else if self.socket {
                libc::send(1, b.as_ptr().cast(), b.len(), libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
            } else {
                libc::write(1, b.as_ptr().cast(), b.len())
            }
        };
        self.gone = n != b.len() as isize;
    }

    fn output(&mut self, line: &str) {
        if self.socket {
            self.send(&format!("o {line}"));
        } else {
            self.send(line);
        }
    }

    fn exit(&mut self, code: i32) -> ! {
        if self.socket {
            self.send(&format!("x {code}"));
        }
        std::process::exit(code)
    }

    fn die(&mut self, code: i32, msg: &str) -> ! {
        self.output(&format!("leandros-pk-helper: {msg}"));
        self.exit(code)
    }

    /// The facade is still there and has not given up the question.
    fn confirmed(&mut self) -> bool {
        self.send("start");
        let mut got = Vec::new();
        while !self.gone && got.len() < 3 {
            let mut p = libc::pollfd { fd: 1, events: libc::POLLIN, revents: 0 };
            let mut b = [0u8; 1];
            // SAFETY: valid pointers and lengths.
            if unsafe { libc::poll(&mut p, 1, 15_000) != 1 || libc::recv(1, b.as_mut_ptr().cast(), 1, 0) != 1 } {
                break;
            }
            got.push(b[0]);
        }
        got == b"go\n"
    }
}

fn log(f: &mut Option<File>, line: &str) {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Some(f) = f {
        let _ = f.write_all(format!("[{t}] {line}\n").as_bytes());
    }
}

fn open_log() -> Option<File> {
    if std::fs::symlink_metadata(LOG).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = std::fs::rename(LOG, format!("{LOG}.1"));
    }
    OpenOptions::new().create(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(LOG).ok()
}

/// Run apk to its end: the exit status, or `None` when a signal ended it. `lock` stays open in apk,
/// so the lock holds even if this process is killed.
fn apk(args: &[&str], lock: &File, caller: &mut Caller, out: &mut Option<File>) -> std::io::Result<Option<i32>> {
    let (rd, wr) = std::io::pipe()?;
    let lock = lock.as_raw_fd();
    let mut cmd = Command::new(APK);
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", "/root")
        .stdin(Stdio::null())
        .stdout(OwnedFd::from(wr.try_clone()?))
        .stderr(OwnedFd::from(wr));
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            for s in IGNORED {
                libc::signal(s, libc::SIG_DFL);
            }
            libc::fcntl(lock, libc::F_SETFD, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    drop(cmd); // our copies of the writing end
    let (tx, rx) = channel::<String>();
    std::thread::spawn(move || {
        let mut rd = BufReader::new(rd);
        let mut l = Vec::new();
        // At most 64 KiB for a line without an end.
        while matches!(rd.by_ref().take(65536).read_until(b'\n', &mut l), Ok(n) if n > 0) {
            if tx.send(String::from_utf8_lossy(&l).trim_end().to_string()).is_err() {
                return;
            }
            l.clear();
        }
    });
    let mut status = None;
    let mut ended = Instant::now();
    loop {
        let got = rx.recv_timeout(DRAIN_SILENCE);
        if let Ok(l) = &got {
            log(out, l);
            caller.output(l);
        }
        match got {
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) if status.is_some() => break,
            _ if status.is_some() && ended.elapsed() >= DRAIN_MAX => break,
            _ => {}
        }
        if status.is_none() {
            status = child.try_wait()?;
            ended = Instant::now();
        }
    }
    let status = match status {
        Some(s) => s,
        None => child.wait()?,
    };
    if let Some(s) = status.signal() {
        log(out, &format!("apk was ended by signal {s}"));
    }
    Ok(status.code())
}

/// The end of a run that holds the lock. Programs that package scripts left running have inherited
/// the lock, so closing it is not enough.
fn finish(lock: &File, caller: &mut Caller, code: i32) -> ! {
    // SAFETY: a valid descriptor.
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
    caller.exit(code)
}

/// A session of its own. A process group leader cannot have one: its child goes on then.
fn new_session() {
    // SAFETY: plain calls; this process has one thread.
    unsafe {
        if libc::setsid() >= 0 {
            return;
        }
        match libc::fork() {
            0 => {
                libc::setsid();
            }
            -1 => {}
            pid => {
                let mut st = 0;
                while libc::waitpid(pid, &mut st, 0) < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {}
                std::process::exit(if libc::WIFEXITED(st) { libc::WEXITSTATUS(st) } else { 1 });
            }
        }
    }
}

fn main() {
    let mut args = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned());
    // SAFETY: plain getters. The real uid counts: a set-user-ID bit would not help.
    if unsafe { libc::getuid() != 0 || libc::geteuid() != 0 } {
        eprintln!("leandros-pk-helper: not authorised: run it with sudo");
        std::process::exit(pkop::EXIT_DENIED);
    }
    // SAFETY: plain calls.
    unsafe {
        for s in IGNORED {
            libc::signal(s, libc::SIG_IGN);
        }
        libc::umask(0o022);
    }
    new_session();
    let _ = writeln!(std::io::stderr(), "{}", pkop::ACCEPTED); // the reader may be gone
    let mut caller = Caller::new();
    let Some(op) = args.next() else { caller.die(2, "usage: leandros-pk-helper <update|add|del|upgrade> [--] names...") };
    let mut names: Vec<String> = args.collect();
    if names.first().map(String::as_str) == Some("--") {
        names.remove(0);
    }
    if caller.socket && !caller.confirmed() {
        std::process::exit(1);
    }
    if let Err(e) = pkop::check(&op, &names) {
        caller.die(2, &e);
    }
    // SAFETY: plain calls, as root.
    if unsafe { libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(0) != 0 } {
        caller.die(1, "cannot drop the groups of the caller");
    }
    let lock = match OpenOptions::new().create(true).write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(LOCK) {
        Ok(f) => f,
        Err(e) => caller.die(1, &format!("{LOCK}: {e}")),
    };
    // SAFETY: a valid descriptor.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        caller.die(pkop::EXIT_BUSY, "another package operation is running");
    }
    let mut out = open_log();
    let line = pkop::to_line(&op, &names);
    let uid = std::env::var("SUDO_UID").ok().and_then(|u| u.parse::<u32>().ok()).unwrap_or(0);
    log(&mut out, &format!("{line} (for uid {uid})"));

    // Refreshing the lists changes no package.
    let change = op != "update";
    let mut repaired = true;
    if change {
        if std::path::Path::new(PENDING).exists() {
            log(&mut out, "the last change was interrupted: apk fix");
            caller.output("Repairing an interrupted change");
            match apk(&["fix"], &lock, &mut caller, &mut out) {
                Ok(Some(c)) => {
                    log(&mut out, &format!("apk fix: exit {c}"));
                    repaired = c == 0;
                    if !repaired {
                        caller.output("The repair failed; it is tried again before the next change");
                    }
                }
                Ok(None) => {
                    caller.output("leandros-pk-helper: the repair of an interrupted change was itself interrupted; run \"sudo apk fix\" in a terminal");
                    finish(&lock, &mut caller, 1);
                }
                Err(e) => {
                    caller.output(&format!("leandros-pk-helper: {APK}: {e}"));
                    finish(&lock, &mut caller, 1);
                }
            }
        }
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o755).create(STATE_DIR);
        let mark = File::create(PENDING).and_then(|mut f| f.write_all(line.as_bytes()).and_then(|()| f.sync_all()));
        if let Err(e) = mark {
            caller.output(&format!("leandros-pk-helper: {PENDING}: {e}"));
            finish(&lock, &mut caller, 1);
        }
    }
    // Names cannot start with "-", so no "--" is needed; stdin is no tty, so apk never prompts.
    let mut argv = vec![op.as_str()];
    argv.extend(names.iter().map(String::as_str));
    let code = match apk(&argv, &lock, &mut caller, &mut out) {
        Ok(c) => c,
        Err(e) => {
            log(&mut out, &format!("{APK}: {e}"));
            caller.output(&format!("leandros-pk-helper: {APK}: {e}"));
            Some(1)
        }
    };
    if code.is_none() {
        caller.output("leandros-pk-helper: apk was interrupted; the next change repairs the packages first");
    }
    // Ended by a signal, or still not repaired: the mark stays for the next start.
    if change && code.is_some() && repaired {
        let _ = std::fs::remove_file(PENDING);
    }
    log(&mut out, &format!("{op}: {}", code.map_or("interrupted".into(), |c| format!("exit {c}"))));
    finish(&lock, &mut caller, code.unwrap_or(1));
}
