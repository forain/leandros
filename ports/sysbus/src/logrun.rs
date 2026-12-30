//! `leandros-sysbus logrun FILE MAXBYTES -- PROGRAM [ARG...]`: run a program with its standard output and error kept in a
//! file of limited size. The desktop session is started through it (start-cosmic-leandros).
//!
//! FILE (mode 0600) holds at most MAXBYTES; when it is full it becomes FILE.1, which replaces the one before, and a new
//! FILE is begun, so a session keeps at most twice MAXBYTES. A FILE already there at the start becomes FILE.1.
//!
//! A MAXBYTES that is no number means `DEFAULT_BYTES`: a mistake in a setting must not keep the session from starting.
//!
//! The program is exec'd in this process (its pid stays the caller's child). A process of its own, not a child of the
//! program, reads the pipe until every holder of it is gone. It goes on reading whatever happens to the file: a full file
//! system must not block or kill the programs of the session.
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const MIN_BYTES: u64 = 4096;
const DEFAULT_BYTES: u64 = 4 << 20;

struct Capped {
    path: PathBuf,
    old: PathBuf,
    max: u64,
    file: Option<File>,
    len: u64,
}

impl Capped {
    fn new(path: PathBuf, max: u64) -> Self {
        let mut old = path.clone().into_os_string();
        old.push(".1");
        let mut c = Capped { path, old: old.into(), max: max.max(MIN_BYTES), file: None, len: 0 };
        c.begin();
        c
    }

    /// Move what is there to `.1` and begin an empty file.
    fn begin(&mut self) {
        let _ = std::fs::rename(&self.path, &self.old);
        self.file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)
            .ok();
        self.len = 0;
    }

    /// The name still means our file: a later session takes the name for its own, and then this one is over.
    fn owns_name(&self) -> bool {
        let ours = self.file.as_ref().and_then(|f| f.metadata().ok()).map(|m| (m.dev(), m.ino()));
        ours.is_some() && ours == std::fs::symlink_metadata(&self.path).ok().map(|m| (m.dev(), m.ino()))
    }

    fn write(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let room = (self.max - self.len) as usize;
            // Whole lines: cut after the last one that fits; a line longer than a file is cut where the file is full.
            let take = if data.len() <= room {
                data.len()
            } else {
                match data[..room].iter().rposition(|&b| b == b'\n') {
                    Some(at) => at + 1,
                    None if self.len == 0 => room,
                    None => 0,
                }
            };
            if take == 0 {
                if !self.owns_name() {
                    return;
                }
                self.begin();
                continue;
            }
            if let Some(f) = self.file.as_mut() {
                let _ = f.write_all(&data[..take]);
            }
            self.len += take as u64;
            data = &data[take..];
        }
    }
}

fn keep(mut from: File, mut log: Capped) {
    let mut buf = [0u8; 8192];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => log.write(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Start the reader and make its pipe our standard output and error. Single-threaded callers only (it forks).
fn capture(path: PathBuf, max: u64) -> std::io::Result<()> {
    let mut fds = [0i32; 2];
    // SAFETY: fds is room for two descriptors, which are ours from here on.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both were just made by pipe2 and have no other owner.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // Opened here, so that the file exists when the program starts.
    let log = Capped::new(path, max);
    if log.file.is_none() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the process has one thread; the children only call async-signal-safe functions or run our own code.
    match unsafe { libc::fork() } {
        -1 => Err(std::io::Error::last_os_error()),
        0 => {
            // A process group of its own, so that the end of the session does not end the reader before the last line.
            // SAFETY: plain system calls; _exit does not run the parent's handlers.
            unsafe {
                libc::setsid();
                if libc::fork() != 0 {
                    libc::_exit(0);
                }
                for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGPIPE] {
                    libc::signal(signal, libc::SIG_IGN);
                }
            }
            drop(write); // or the end of the file never comes
            if let Ok(null) = OpenOptions::new().read(true).write(true).open("/dev/null") {
                for fd in 0..3 {
                    // SAFETY: both descriptors are open.
                    unsafe { libc::dup2(null.as_raw_fd(), fd) };
                }
            }
            // Nothing else that the program was given stays open in the reader (a seat's socket among it).
            let keeps = [read.as_raw_fd(), log.file.as_ref().map_or(-1, |f| f.as_raw_fd())];
            for fd in (3..1024).filter(|fd| !keeps.contains(fd)) {
                // SAFETY: nothing in this process uses these descriptors any more.
                unsafe { libc::close(fd) };
            }
            keep(File::from(read), log);
            // SAFETY: see above.
            unsafe { libc::_exit(0) }
        }
        child => {
            // SAFETY: waits for the intermediate child made above; dup2 on open descriptors (1 and 2 lose O_CLOEXEC).
            unsafe {
                libc::waitpid(child, std::ptr::null_mut(), 0);
                libc::dup2(write.as_raw_fd(), 1);
                libc::dup2(write.as_raw_fd(), 2);
            }
            Ok(())
        }
    }
}

pub fn main(args: Vec<String>) -> ExitCode {
    let (path, max, program, rest) = match &args[..] {
        [path, max, dashes, program, rest @ ..] if dashes == "--" => (path, max, program, rest),
        _ => {
            eprintln!("usage: leandros-sysbus logrun FILE MAXBYTES -- PROGRAM [ARG...]");
            return ExitCode::from(2);
        }
    };
    let max = max.parse().unwrap_or_else(|_| {
        eprintln!("logrun: {max:?} is no number of bytes, the limit is {DEFAULT_BYTES}");
        DEFAULT_BYTES
    });
    if let Err(e) = capture(path.into(), max) {
        // The session matters more than its log: run the program with what it was given.
        eprintln!("logrun: no log in {path}: {e}");
    }
    let e = Command::new(program).args(rest).exec();
    eprintln!("logrun: {program}: {e}");
    ExitCode::from(127)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_is_limited_and_lines_stay_whole() {
        let dir = std::env::temp_dir().join(format!("logrun-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log");
        std::fs::write(&path, "earlier\n").unwrap();
        let mut log = Capped::new(path.clone(), MIN_BYTES);
        assert_eq!(std::fs::read_to_string(dir.join("log.1")).unwrap(), "earlier\n");
        let line = |i: u32| format!("line {i:05} {}\n", "x".repeat(88));
        for i in 0..200 {
            log.write(line(i).as_bytes());
        }
        let (new, old) = (std::fs::read_to_string(&path).unwrap(), std::fs::read_to_string(dir.join("log.1")).unwrap());
        assert!(new.len() as u64 <= MIN_BYTES && old.len() as u64 <= MIN_BYTES);
        assert!(new.ends_with(&line(199)));
        assert!(new.lines().chain(old.lines()).all(|l| l.len() == 99 && l.starts_with("line ")));
        // A line longer than a file.
        log.write(&[b'y'; 10000]);
        assert!(std::fs::metadata(&path).unwrap().len() <= MIN_BYTES);
        // Another session has taken the name: its file is left alone.
        std::fs::rename(&path, dir.join("mine")).unwrap();
        std::fs::write(&path, "theirs\n").unwrap();
        log.write(&[b'z'; 10000]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
