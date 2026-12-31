//! fpostest -- the position of an open file, used by several threads or processes at once.
//!
//! dup, fork and threads share one open file description and so one position. Linux holds a lock (`f_pos_lock`)
//! over every call that uses it: two reads never return the same bytes, two writes never land on each other, no
//! seek is lost. Each case starts the workers together, once as threads and once as forked processes, and then
//! accounts for every record.
//!
//!   read, readv      every record of a file is returned exactly once; one readv is one contiguous piece
//!   write, writev    every record written is in the file exactly once; one writev is one contiguous piece
//!   append, appendv  the same with O_APPEND, one description
//!   appendpv         the same with pwritev2 at an offset, which O_APPEND overrules
//!   appendsep        the same with O_APPEND, one description per worker
//!   appendmix        the same, every worker with another call: pwrite64, pwritev2 with RWF_NOWAIT or RWF_APPEND, write
//!   appendrules      where RWF_APPEND and RWF_NOAPPEND write at the file position; sendfile and splice to a file opened
//!                    with O_APPEND are EINVAL
//!   seek             lseek(+n, SEEK_CUR) from every worker: every result different, none lost
//!   seekread         half the workers seek, half read: the ranges do not overlap and add up
//!   mapread          one worker reads with read(2) while the others map the file through the same descriptor
//!   pread, pwrite    at offsets of their own, all on one descriptor: the right bytes, and the position stays
//!   pwritesync       the same with O_DSYNC, which takes another way through the kernel (few records)
//!   closerace        a thread closes the descriptor and opens another file while a second one reads or writes with it:
//!                    the late call neither moves the position of the new file nor reads or writes the new file
//!   closevec         the same for calls that work in several steps (writev, readv, pwritev, preadv, sendfile): a call that
//!                    began on the old file does all of it there
//!   closewait        a third thread is in a long call on the same descriptor, the second one waits for the position; then
//!                    the descriptor is closed and its number goes to another file: the waiting call still uses the old file
//!   moved            a thread waits in write, writev (full pipe) or read (empty pipe) and another one does dup2 onto that
//!                    descriptor, which is thereby never closed: no error, and every byte is in exactly one place
//!   setappend        a writer waits for the position while O_APPEND is turned on and a second description appends: it
//!                    appends too (Linux reads the flag after the wait), and no byte lands on another one
//!   killcopy         SIGKILL ends a sendfile of a huge file in a process with threads at once
//!   forkstall        clone() waits for a FUSE server to store the child's number; a seal asked for meanwhile gets an answer
//!   seekneg          lseek to before the start or past the largest offset: EINVAL, and the position stays
//!                    (the close cases print in how many rounds the call was really running at the close, and fail when
//!                    that was hardly ever so in five series)
//!   dupclose         a descriptor is copied (dup, dup2, fork, recvmsg, open of /dev/stdin and /proc/self/fd/N) while another thread closes it and opens something
//!                    else: the copy names the old file or pipe, whole, and shares nothing with the new one
//!   closechange      a thread closes the descriptor and opens another file while a second one does ftruncate, fallocate,
//!                    fchmod, fchown, futimens, fsetxattr or fremovexattr with it: the new file stays as it is
//!   mapswap          a thread maps a descriptor whose number goes to another file (dup2) meanwhile: the mapping, its access
//!                    rights and the checks (open mode, seals, noexec mount) are all of the one file or all of the other
//!   mapaccess        mmap by descriptors opened O_RDONLY, O_WRONLY, O_RDWR, O_PATH: refused or not, as on Linux
//!   pipename         the inode number of a pipe is the one in its name in /proc/self/fd, and no later pipe gets it
//!   openmode         every call that reads or changes contents, by descriptors opened O_RDONLY, O_WRONLY, O_RDWR, with access
//!                    mode 3 and O_PATH, each with and without O_CREAT, by root and by uid 1000: done or refused as on
//!                    Linux, and a refused call changes nothing
//!   punchmap         a range of a mapped file is punched out or zeroed, also by a process that is killed half way: the
//!                    mapping shows what the file holds, and a private page that was written stays
//!   pipefail         pipe() fails (no number free, one free, bad address) more often than there are pipes in the system:
//!                    nothing stays behind, and the next one works
//!   sealexec         F_SEAL_EXEC of a memfd: no chmod changes its execute bits, an executable one can no longer be
//!                    written, and MFD_NOEXEC_SEAL makes one that never becomes executable
//!   lockowner        flock and F_OFD_SETLK locks belong to the open file description (dup, fork, last close), and flock and
//!                    fcntl locks do not see each other
//!   lockrange        POSIX locks on parts of a file: an unlock or another type in the middle splits a lock, neighbours become
//!                    one, l_whence counts from the position or the end, and what Linux refuses is refused
//!   lockclose        the first close of any descriptor of the file (another open, dup, dup2, a hard link) releases the
//!                    process's POSIX locks on it, and no others; truncate, stat and execve by path release none; two
//!                    processes with one descriptor table (CLONE_FILES) share them
//!   flockany         flock on directories, pipes, sockets, devices and eventfds
//!   locksignal       a signal ends the wait for a lock with EINTR, SIGKILL ends a process with threads that waits for one
//!   lockwait         the descriptor is closed and its number given to another file while the call waits for the lock: no
//!                    lock is left on either file; the POSIX call says EBADF
//!   lockrace         the same for calls that lock without waiting, and fstat, fgetxattr and flistxattr never answer for the
//!                    file that was opened later
//!   splicewait       splice and tee wait on a pipe whose ends are closed meanwhile: the call ends, and a pipe made right
//!                    after that is not touched
//!   splicekill       processes killed while they wait in splice leave no buffer behind in the kernel; splice and tee into a
//!                    FIFO opened O_RDWR
//!   lockdb           processes change a counter in a file under the locks SQLite takes: no change is lost, no reader sees half
//!   lockwaits        a thread waits in fcntl(F_SETLKW), F_OFD_SETLKW or flock: a signal ends the wait (EINTR, or it goes on with
//!                    SA_RESTART), so does SIGKILL; when the descriptor is closed meanwhile, no lock stays behind
//!   sendwait         sendfile to a terminal, a pipe and a stream socket that take no more: it waits, or says how much went and
//!                    then EAGAIN with O_NONBLOCK; a signal, SIGKILL and an exit in another thread end the wait
//!   getdents         every name of a directory exactly once
//!   sendfile, splice, copyrange   without offsets, from the shared description. Linux takes no lock for these,
//!                    so they are run and counted (`INFO`), not judged
//!
//! usage: fpostest <dir>...          all cases in each directory (writable)
//!        fpostest -r <file>...      only the reading cases, on a file of any content (read-only file systems)
//!        fpostest -d <dir>...       only getdents, on an existing directory
//!        fpostest -l <dir>...       pread and pwrite on a loop device whose file is in the directory, copies of a device
//!                                   descriptor (loop, /dev/fb0, /dev/mem) share the position; which file the device uses,
//!                                   what it allows, and binding it from two threads or under writes (root)
//!        fpostest -t <dir>...       discard: FITRIM on the volume of the directory under writes, BLKDISCARD on its disk (refused) and on a loop device (root)
//!        fpostest -T <dir>...       the volume of the directory is mounted with the option discard: deleted files reach the disk without FITRIM (root)
//!        fpostest -L <dir>...       the file of a loop device taken away, changed or cut short while the device is in use (root)
//!        fpostest -M <dir>...       file systems mounted from loop devices, one in a file on the other (root)
//!        fpostest -b <dir>          cost of read, write, lseek, dup, close, fork, mmap, pipe, signals with nobody else at it (`BENCH alone_read1=...`, ns)
//!        fpostest -x <file|fd> [how [ready]]  read it once from every thread and end (fusetest: a file that never answers).
//!                                     `ready`: a descriptor that gets one byte when every thread is in its read, before the end.
//!                                   how: after 0.3 s, with the threads still in read, the first thread does `exit`
//!                                   (status 7), `exec` (the new program ends with 9) or `close` (of the descriptor,
//!                                   then it sleeps; `pclose`: the same with pread); `texec`: another thread does the exec
//!        fpostest -c <case> <dir>   one case
//! Prints `<dir> <case> <threads|procs>: PASS|FAIL ...`, then `FPOSTEST: PASS` or `FPOSTEST: FAIL n`.

mod card;
mod dup;
mod lock;
mod lockwait;
mod loopmnt;
mod loops;
mod map;
mod mode;
mod seal;
mod sealexec;
mod sendf;
mod stall;
mod trim;

use std::ffi::CString;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(code: i32) -> !;
    fn open(path: *const std::ffi::c_char, flags: i32, mode: u32) -> i32;
    fn close(fd: i32) -> i32;
    fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn readv(fd: i32, iov: *const Iov, cnt: i32) -> isize;
    fn writev(fd: i32, iov: *const Iov, cnt: i32) -> isize;
    fn pread(fd: i32, buf: *mut u8, n: usize, off: i64) -> isize;
    fn pwrite(fd: i32, buf: *const u8, n: usize, off: i64) -> isize;
    fn preadv(fd: i32, iov: *const Iov, cnt: i32, off: i64) -> isize;
    fn pwritev(fd: i32, iov: *const Iov, cnt: i32, off: i64) -> isize;
    fn lseek(fd: i32, off: i64, whence: i32) -> i64;
    fn pipe(fds: *mut i32) -> i32;
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    fn sendfile(out: i32, inp: i32, off: *mut i64, n: usize) -> isize;
    fn splice(fd_in: i32, off_in: *mut i64, fd_out: i32, off_out: *mut i64, len: usize, flags: u32) -> isize;
    fn syscall(n: i64, ...) -> i64;
    fn dup(fd: i32) -> i32;
    fn dup2(from: i32, to: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn socketpair(domain: i32, ty: i32, proto: i32, fds: *mut i32) -> i32;
    fn ioctl(fd: i32, req: u64, ...) -> i32;
    fn alarm(s: u32) -> u32;
    fn setuid(uid: u32) -> i32;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Iov { base: *mut u8, len: usize }

const O_RDONLY: i32 = 0;
const O_RDWR: i32 = 2;
const O_CREAT: i32 = 0o100;
const O_TRUNC: i32 = 0o1000;
const O_APPEND: i32 = 0o2000;
const O_DSYNC: i32 = 0o10000;
#[cfg(target_arch = "x86_64")]
const SYS_GETDENTS64: i64 = 217;
#[cfg(target_arch = "aarch64")]
const SYS_GETDENTS64: i64 = 61;
#[cfg(target_arch = "x86_64")]
const SYS_GETTID: i64 = 186;
#[cfg(target_arch = "aarch64")]
const SYS_GETTID: i64 = 178;
#[cfg(target_arch = "x86_64")]
const SYS_COPY_FILE_RANGE: i64 = 326;
#[cfg(target_arch = "aarch64")]
const SYS_COPY_FILE_RANGE: i64 = 285;
#[cfg(target_arch = "x86_64")]
const SYS_PWRITEV2: i64 = 328;
#[cfg(target_arch = "aarch64")]
const SYS_PWRITEV2: i64 = 287;
#[cfg(target_arch = "x86_64")]
const SYS_PWRITE64: i64 = 18;
#[cfg(target_arch = "aarch64")]
const SYS_PWRITE64: i64 = 68;
const RWF_NOWAIT: i64 = 0x8;
const RWF_APPEND: i64 = 0x10;
const RWF_NOAPPEND: i64 = 0x20;

const WORKERS: usize = 4;
/// One record: 64 bytes, the first 8 its number, the rest derived from it.
const REC: usize = 64;
const RECS: usize = 48 * 1024; // 3 MiB
const WRECS: usize = 6000; // per worker
const SEEKS: usize = 20000; // per worker
const NAMES: usize = 3000;

fn errno() -> i32 { std::io::Error::last_os_error().raw_os_error().unwrap_or(0) }

fn rec(n: u64) -> [u8; REC] {
    let mut r = [0u8; REC];
    r[..8].copy_from_slice(&(n + 1).to_le_bytes());
    for i in 8..REC { r[i] = (n as u8).wrapping_mul(31).wrapping_add(i as u8); }
    r
}
/// The number of the record in `b`, None if it is not a whole one.
fn rec_no(b: &[u8]) -> Option<u64> {
    let n = u64::from_le_bytes(b[..8].try_into().unwrap()).checked_sub(1)?;
    (rec(n)[..] == b[..REC]).then_some(n)
}

/// Memory all workers see, also after a fork.
struct Shared { p: *mut u8, len: usize }
unsafe impl Sync for Shared {}
impl Shared {
    fn new(counts: usize) -> Shared {
        let len = 4096 + counts * 4;
        let p = unsafe { mmap(std::ptr::null_mut(), len, 3, 0x21, -1, 0) };
        assert!(p as isize != -1, "mmap shared: errno {}", errno());
        Shared { p, len }
    }
    /// 0: workers ready, 1: go, 2: broken records, 3: first errno, 4: calls, 5 to 7: free for the case
    fn ctl(&self, i: usize) -> &AtomicU64 { unsafe { &*(self.p as *const AtomicU64).add(i) } }
    /// Two of them, for workers that may be processes (zeros = `Turn::new()`).
    fn turn(&self, i: usize) -> &Turn { unsafe { &*(self.p.add(1024 * (i + 1)) as *const Turn) } }
    /// How often record `i` was seen.
    fn seen(&self, i: usize) -> &AtomicU32 { assert!(4096 + i * 4 < self.len); unsafe { &*(self.p.add(4096) as *const AtomicU32).add(i) } }
    fn count(&self, n: usize) -> (usize, usize) {
        let (mut missing, mut twice) = (0, 0);
        for i in 0..n { match self.seen(i).load(SeqCst) { 0 => missing += 1, 1 => {} _ => twice += 1 } }
        (missing, twice)
    }
    fn broken(&self) { self.ctl(2).fetch_add(1, SeqCst); }
    fn err(&self) { let _ = self.ctl(3).compare_exchange(0, errno().max(1) as u64, SeqCst, SeqCst); }
    /// Account for the whole records in `b`; a run must be consecutive when `run` is set.
    fn take(&self, b: &[u8], n: usize, run: bool) {
        self.ctl(4).fetch_add(1, SeqCst);
        if b.len() % REC != 0 { self.broken(); }
        let mut prev = None;
        for c in b.chunks_exact(REC) {
            match rec_no(c) {
                Some(r) if (r as usize) < n => {
                    if run && prev.map_or(false, |p| p + 1 != r) { self.broken(); }
                    prev = Some(r);
                    self.seen(r as usize).fetch_add(1, SeqCst);
                }
                _ => self.broken(),
            }
        }
    }
}
impl Drop for Shared { fn drop(&mut self) { unsafe { munmap(self.p, self.len); } } }

/// Run `f(worker)` in WORKERS threads or processes that start together.
fn together(sh: &Shared, procs: bool, f: &(dyn Fn(usize) + Sync)) {
    let start = |w: usize| {
        sh.ctl(0).fetch_add(1, SeqCst);
        while sh.ctl(1).load(SeqCst) == 0 { std::thread::yield_now(); }
        f(w);
    };
    let go = || {
        while sh.ctl(0).load(SeqCst) < WORKERS as u64 { std::thread::yield_now(); }
        sh.ctl(1).store(1, SeqCst);
    };
    if procs {
        let mut pids = Vec::new();
        for w in 0..WORKERS {
            let p = unsafe { fork() };
            assert!(p >= 0, "fork: errno {}", errno());
            if p == 0 { unsafe { alarm(120); } start(w); unsafe { _exit(0) } }
            pids.push(p);
        }
        go();
        for p in pids {
            let mut st = 0;
            if unsafe { waitpid(p, &mut st, 0) } != p || st != 0 { sh.broken(); println!("  worker {p}: status {st:#x}"); }
        }
    } else {
        std::thread::scope(|s| {
            for w in 0..WORKERS { let start = &start; s.spawn(move || start(w)); }
            go();
        });
    }
}

fn opn(p: &str, fl: i32) -> i32 {
    let c = CString::new(p).unwrap();
    let fd = unsafe { open(c.as_ptr(), fl, 0o600) };
    assert!(fd >= 0, "open {p}: errno {}", errno());
    fd
}
fn write_all(fd: i32, mut b: &[u8]) {
    while !b.is_empty() {
        let n = unsafe { write(fd, b.as_ptr(), b.len()) };
        assert!(n > 0, "write: {n} errno {}", errno());
        b = &b[n as usize..];
    }
}
fn slurp(p: &str) -> Vec<u8> { std::fs::read(p).unwrap_or_else(|e| panic!("read {p}: {e}")) }

/// `once`: a race case is said as it is, however few rounds of it count. `again`: see [`Out::judge`].
struct Out { bad: u32, once: bool, again: bool }
impl Out {
    /// The verdict of a race case. A series in which too `few` rounds had the overlap proves nothing, neither way: up to
    /// [`repeated`] it is not measured and comes again. A wrong result is one at once, however few they were.
    fn judge(&mut self, few: bool, sound: bool, what: &str, how: &str, m: String) {
        if few && sound && !self.once { println!("{what} {how}: not measured, {m}; once more"); self.again = true; return; }
        self.say(!few && sound, what, how, m);
    }
    fn say(&mut self, ok: bool, what: &str, how: &str, m: String) {
        println!("{what} {how}: {} {m}", if ok { "PASS" } else { self.bad += 1; "FAIL" });
    }
    /// The verdict of a record case: nothing missing, nothing twice, nothing broken, no error.
    fn records(&mut self, judge: bool, what: &str, how: &str, sh: &Shared, n: usize) {
        let (missing, twice) = sh.count(n);
        let (broken, err) = (sh.ctl(2).load(SeqCst), sh.ctl(3).load(SeqCst));
        let ok = missing == 0 && twice == 0 && broken == 0 && err == 0;
        let m = format!("{n} records, {} calls: {missing} missing, {twice} more than once, {broken} broken, errno {err}", sh.ctl(4).load(SeqCst));
        if judge || err != 0 { self.say(ok, what, how, m); } else { println!("{what} {how}: INFO {m}"); }
    }
}

/// A race case, `case`, up to five times with new threads until enough of its rounds count ([`Out::judge`]). Whether they do is
/// up to where the threads run and how fast the machine is. Five in a row are no chance, and after a minute there is no other.
fn repeated(o: &mut Out, mut case: impl FnMut(&mut Out)) {
    let t = std::time::Instant::now();
    for series in 1..=5 {
        (o.once, o.again) = (series == 5 || t.elapsed().as_secs() >= 60, false);
        case(o);
        if !o.again { break; }
    }
    o.once = true;
}

fn iovs(b: &mut [u8], parts: &[usize]) -> Vec<Iov> {
    let mut o = 0;
    parts.iter().map(|&l| { let v = Iov { base: b[o..].as_mut_ptr(), len: l }; o += l; v }).collect()
}

const PARTS: [usize; 3] = [40, 200, 80]; // 5 records, the borders inside records

fn read_case(o: &mut Out, dir: &str, case: &str, procs: bool, how: &str) {
    let p = format!("{dir}/fpos-src");
    let sh = Shared::new(RECS);
    let fd = opn(&p, O_RDONLY);
    together(&sh, procs, &|w| {
        let mut b = vec![0u8; 8192];
        if case == "mapread" && w > 0 {
            // mmap reads (part of) the file at its own offsets
            for i in 0..200 {
                let len = 4096 * (1 + i % 16);
                let p = unsafe { mmap(std::ptr::null_mut(), len, 3, 2, fd, (4096 * (i % 7)) as i64) };
                if p as isize == -1 { sh.err(); break; }
                let first = unsafe { std::slice::from_raw_parts(p, REC) };
                if rec_no(first) != Some((4096 / REC * (i % 7)) as u64) { sh.broken(); }
                unsafe { munmap(p, len); }
            }
            return;
        }
        let out = format!("{dir}/fpos-out{w}");
        let ofd = if case == "sendfile" || case == "copyrange" { opn(&out, O_RDWR | O_CREAT | O_TRUNC) } else { -1 };
        let mut pp = [-1i32; 2];
        if case == "splice" { unsafe { pipe(pp.as_mut_ptr()); } }
        loop {
            let n = unsafe { match case {
                "read" | "mapread" => read(fd, b.as_mut_ptr(), 8 * REC),
                "readv" => { let v = iovs(&mut b, &PARTS); readv(fd, v.as_ptr(), 3) }
                "sendfile" => sendfile(ofd, fd, std::ptr::null_mut(), 4096),
                "copyrange" => syscall(SYS_COPY_FILE_RANGE, fd as i64, 0i64, ofd as i64, 0i64, 4096i64, 0i64) as isize,
                "splice" => splice(fd, std::ptr::null_mut(), pp[1], std::ptr::null_mut(), 4096, 0),
                _ => unreachable!(),
            } };
            if n < 0 { sh.err(); break; }
            if n == 0 { break; }
            let n = n as usize;
            match case {
                "read" | "readv" | "mapread" => sh.take(&b[..n], RECS, true),
                "splice" => {
                    let mut got = 0;
                    while got < n { let r = unsafe { read(pp[0], b[got..].as_mut_ptr(), n - got) }; if r <= 0 { sh.err(); return; } got += r as usize; }
                    sh.take(&b[..n], RECS, true);
                }
                _ => {}
            }
        }
        if ofd >= 0 { unsafe { close(ofd); } sh.take(&slurp(&out), RECS, false); let _ = std::fs::remove_file(&out); }
        if pp[0] >= 0 { unsafe { close(pp[0]); close(pp[1]); } }
    });
    unsafe { close(fd); }
    o.records(matches!(case, "read" | "readv" | "mapread"), &format!("{dir} {case}"), how, &sh, RECS);
}

fn write_case(o: &mut Out, dir: &str, case: &str, procs: bool, how: &str) {
    let p = format!("{dir}/fpos-dst");
    let total = WORKERS * WRECS;
    let sh = Shared::new(total);
    let app = if case.starts_with("append") { O_APPEND } else { 0 };
    let fd = opn(&p, O_RDWR | O_CREAT | O_TRUNC | app);
    let vec = matches!(case, "writev" | "appendv" | "appendpv");
    let k = if vec { 5 } else { 1 }; // records per call
    together(&sh, procs, &|w| {
        let fd = if case == "appendsep" { opn(&p, O_RDWR | O_APPEND) } else { fd };
        let mut i = 0;
        while i < WRECS {
            let mut b: Vec<u8> = (0..k).flat_map(|j| rec((w * WRECS + i + j) as u64)).collect();
            let n = unsafe { if vec { let v = iovs(&mut b, &PARTS); if case == "appendpv" { syscall(SYS_PWRITEV2, fd as i64, v.as_ptr(), 3i64, 0i64, 0i64, 0i64) as isize } else { writev(fd, v.as_ptr(), 3) } } else { write(fd, b.as_ptr(), b.len()) } };
            if n != b.len() as isize { sh.err(); break; }
            i += k;
        }
    });
    unsafe { close(fd); }
    let all = slurp(&p);
    sh.take(&all, total, false);
    if vec {
        // one writev, one piece
        for c in all.chunks_exact(REC * k) {
            let n: Vec<_> = c.chunks_exact(REC).map(rec_no).collect();
            if n.windows(2).any(|x| x[0].map(|v| v + 1) != x[1]) { sh.broken(); }
        }
    }
    let what = format!("{dir} {case}");
    if all.len() != total * REC { println!("  {what} {how}: file has {} bytes, written {}", all.len(), total * REC); sh.broken(); }
    o.records(true, &what, how, &sh, total);
    let _ = std::fs::remove_file(&p);
}

fn seek_case(o: &mut Out, dir: &str, case: &str, procs: bool, how: &str) {
    let total = WORKERS * SEEKS;
    let sh = Shared::new(total + 1);
    let fd = opn(&format!("{dir}/fpos-src"), O_RDONLY);
    let mix = case == "seekread";
    together(&sh, procs, &|w| {
        let mut b = [0u8; REC];
        for _ in 0..if mix { RECS / WORKERS / 2 } else { SEEKS } {
            if mix && w % 2 == 0 {
                let n = unsafe { read(fd, b.as_mut_ptr(), REC) };
                if n < 0 { sh.err(); break; }
                match rec_no(&b) { Some(r) if n as usize == REC => { sh.seen(r as usize).fetch_add(1, SeqCst); } _ => sh.broken() }
            } else {
                let r = unsafe { lseek(fd, REC as i64, 1) };
                if r < 0 { sh.err(); break; }
                // the seek went from r - REC to r: it owns that record
                let i = r as usize / REC;
                if i == 0 || i > total { sh.broken(); } else { sh.seen(i - 1).fetch_add(1, SeqCst); }
            }
            sh.ctl(4).fetch_add(1, SeqCst);
        }
    });
    let n = if mix { RECS / WORKERS / 2 * WORKERS } else { total };
    let end = unsafe { lseek(fd, 0, 1) };
    unsafe { close(fd); }
    if end != (n * REC) as i64 { println!("  {dir} {case} {how}: position {end}, expected {}", n * REC); sh.broken(); }
    o.records(true, &format!("{dir} {case}"), how, &sh, n);
}

/// pread/pwrite need no position: every worker does its own records on the one descriptor, and the
/// position is where it was afterwards.
/// `dev`: do it on this block device of at least RECS records instead of a file.
fn at_case(o: &mut Out, dir: &str, case: &str, dev: Option<&str>, procs: bool, how: &str) {
    let sh = Shared::new(RECS);
    let wr = case != "pread";
    let sync = case == "pwritesync";
    let n = if sync { 400 } else { RECS };
    let p = dev.map_or_else(|| format!("{dir}/{}", if wr { "fpos-dst" } else { "fpos-src" }), String::from);
    let fd = if dev.is_some() { opn(&p, O_RDWR) } else if wr { opn(&p, O_RDWR | O_CREAT | O_TRUNC | if sync { O_DSYNC } else { 0 }) } else { opn(&p, O_RDONLY) };
    let start = unsafe { lseek(fd, 777 * REC as i64, 0) };
    together(&sh, procs, &|w| {
        let mut b = [0u8; REC];
        for i in (w..n).step_by(WORKERS) {
            let r = if wr { b = rec(i as u64); unsafe { pwrite(fd, b.as_ptr(), REC, (i * REC) as i64) } }
                    else { unsafe { pread(fd, b.as_mut_ptr(), REC, (i * REC) as i64) } };
            sh.ctl(4).fetch_add(1, SeqCst);
            if r < 0 { sh.err(); break; }
            if !wr { if r as usize == REC && rec_no(&b) == Some(i as u64) { sh.seen(i).fetch_add(1, SeqCst); } else { sh.broken(); } }
        }
    });
    let end = unsafe { lseek(fd, 0, 1) };
    unsafe { close(fd); }
    if wr {
        let all = slurp(&p);
        if all.len() != n * REC { println!("  {dir} {case} {how}: file has {} bytes, written {}", all.len(), n * REC); sh.broken(); }
        for (i, c) in all.chunks_exact(REC).enumerate() { if i < n && rec_no(c) == Some(i as u64) { sh.seen(i).fetch_add(1, SeqCst); } else { sh.broken(); } }
        if dev.is_none() { let _ = std::fs::remove_file(&p); }
    }
    if end != start { println!("  {dir} {case} {how}: position {end}, was {start}"); sh.broken(); }
    o.records(true, &format!("{dir} {case}"), how, &sh, n);
}

fn dents(fd: i32, sh: &Shared, name: &(dyn Fn(&str) -> Option<usize> + Sync), size: usize) {
    let mut b = vec![0u64; size / 8];
    loop {
        let n = unsafe { syscall(SYS_GETDENTS64, fd as i64, b.as_mut_ptr(), size) };
        if n < 0 { sh.err(); return; }
        if n == 0 { return; }
        sh.ctl(4).fetch_add(1, SeqCst);
        let v = unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u8, n as usize) };
        let mut o = 0;
        while o < v.len() {
            let l = u16::from_le_bytes([v[o + 16], v[o + 17]]) as usize;
            let nm = &v[o + 19..o + l];
            let nm = &nm[..nm.iter().position(|&c| c == 0).unwrap_or(nm.len())];
            match std::str::from_utf8(nm).ok().and_then(|s| name(s)) { Some(i) => { sh.seen(i).fetch_add(1, SeqCst); } None => sh.broken() }
            o += l;
        }
    }
}

fn dir_case(o: &mut Out, d: &str, procs: bool, how: &str) {
    let mut names: Vec<String> = std::fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.push(".".into()); names.push("..".into());
    names.sort();
    let sh = Shared::new(names.len());
    let fd = opn(d, O_RDONLY);
    together(&sh, procs, &|_| dents(fd, &sh, &|s| names.binary_search_by(|x| x.as_str().cmp(s)).ok(), 512));
    unsafe { close(fd); }
    o.records(true, &format!("{d} getdents"), how, &sh, names.len());
}

/// The reading cases on a file of any content: compare the pieces with what one reader gets.
fn any_file(o: &mut Out, p: &str, procs: bool, how: &str) {
    let want = slurp(p);
    const PIECE: usize = 512;
    let n = want.len().div_ceil(PIECE);
    let sh = Shared::new(n);
    let fd = opn(p, O_RDONLY);
    // The number of the piece is not in the data: the sum over all pieces tells whether each came once.
    let hash = |b: &[u8]| b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &c| (h ^ c as u64).wrapping_mul(0x100_0000_01b3)) >> 8;
    together(&sh, procs, &|_| {
        let mut b = [0u8; PIECE];
        loop {
            let r = unsafe { read(fd, b.as_mut_ptr(), PIECE) };
            if r < 0 { sh.err(); break; }
            if r == 0 { break; }
            sh.ctl(4).fetch_add(1, SeqCst);
            sh.ctl(5).fetch_add(r as u64, SeqCst);
            sh.ctl(6).fetch_add(hash(&b[..r as usize]), SeqCst);
        }
    });
    unsafe { close(fd); }
    let sum = want.chunks(PIECE).fold(0u64, |s, c| s.wrapping_add(hash(c)));
    let (got, gsum, err) = (sh.ctl(5).load(SeqCst), sh.ctl(6).load(SeqCst), sh.ctl(3).load(SeqCst));
    o.say(got == want.len() as u64 && gsum == sum && err == 0, &format!("{p} read"), how,
          format!("{} calls returned {got} bytes of {}, content {}, errno {err}", sh.ctl(4).load(SeqCst), want.len(), if gsum == sum { "equal" } else { "DIFFERENT" }));
}

/// The verdict line of a close case. `hit`: rounds in which the call was in the kernel, on the old file, at the close.
fn close_say(o: &mut Out, what: String, n: usize, hit: usize, bad: &[(usize, &str)]) {
    let few = hit * 100 < n;
    let v: Vec<String> = bad.iter().map(|(c, t)| format!("{c} {t}")).collect();
    o.judge(few, bad.iter().all(|b| b.0 == 0), &what, "threads",
          format!("{n} rounds, {hit} with the call running at the close{}: {}", if few { " (TOO FEW)" } else { "" }, v.join(", ")));
}

/// The time one read or write of `len` bytes of 'A' takes.
fn call_ns(fd: i32, wr: bool, len: usize) -> u64 {
    let mut b = vec![b'A'; len];
    dup::cost(|| { unsafe { if wr { pwrite(fd, b.as_ptr(), len, 0) } else { pread(fd, b.as_mut_ptr(), len, 0) }; } 0 })
}

/// One thread reads (or writes) with a descriptor while another closes it and opens a second file, which may get the
/// same descriptor number and the same places in the kernel's tables. With `plug` something else takes the number, so
/// the late call can never rightly touch the new file.
fn close_race(o: &mut Out, dir: &str, wr: bool, plug: bool) {
    const N: usize = 4000;
    const LEN: usize = 256 * 1024;
    let (pa, pb) = (format!("{dir}/fpos-a"), format!("{dir}/fpos-b"));
    std::fs::write(&pa, vec![b'A'; LEN]).unwrap();
    std::fs::write(&pb, vec![b'B'; LEN]).unwrap();
    let keep = opn(&pa, O_RDWR); // to see and undo what a write did to the old file
    let ns = call_ns(keep, wr, LEN); // the closes come at any time during the call, however slow the machine is
    let (turn, done, shared_fd, wrong) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU32::new(0), AtomicU32::new(0));
    let (mut moved, mut hit) = (0, 0);
    let late = AtomicU32::new(0); // did the call work on the old file
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut b = vec![b'a'; LEN];
            for i in 1..=N as u64 {
                while turn.load(SeqCst) < i { std::hint::spin_loop(); }
                let fd = shared_fd.load(SeqCst) as i32;
                let r = unsafe { if wr { write(fd, b.as_ptr(), LEN) } else { read(fd, b.as_mut_ptr(), LEN) } };
                // the new file's bytes through the old descriptor: wrong only if the number was not given out again
                let got_b = !wr && r > 0 && b[..r as usize].contains(&b'B');
                if got_b && plug { wrong.fetch_add(1, SeqCst); }
                let mut c = [0u8];
                let old = if wr { unsafe { pread(keep, c.as_mut_ptr(), 1, 0) == 1 && c[0] == b'a' && pwrite(keep, b"A".as_ptr(), 1, 0) == 1 } } else { r > 0 && !got_b };
                late.store(old as u32, SeqCst);
                done.store(i, SeqCst);
            }
        });
        for i in 1..=N as u64 {
            let fd = opn(&pa, O_RDWR);
            shared_fd.store(fd as u32, SeqCst);
            turn.store(i, SeqCst);
            dup::spin(i % 97 * ns / 97);
            unsafe { close(fd); }
            let running = done.load(SeqCst) < i;
            let hold = if plug { opn("/dev/null", O_RDWR) } else { -1 };
            let nfd = opn(&pb, O_RDWR);
            while done.load(SeqCst) < i { std::hint::spin_loop(); }
            // Without the plug the late call may rightly have used the new file (the same number): then it is no evidence.
            let old = late.load(SeqCst) == 1;
            if running && old { hit += 1; }
            if (plug || old) && unsafe { lseek(nfd, 0, 1) } != 0 { moved += 1; }
            unsafe { close(nfd); if hold >= 0 { close(hold); } }
        }
    });
    let spoiled = (plug && slurp(&pb).iter().any(|&c| c != b'B')) as usize;
    close_say(o, format!("{dir} closerace {}{}", if wr { "write" } else { "read" }, if plug { "" } else { " same number" }), N, hit,
              &[(moved, "moved the new file's position"), (wrong.load(SeqCst) as usize, "read the new file"), (spoiled, "wrote it")]);
    unsafe { close(keep); }
    let _ = (std::fs::remove_file(&pa), std::fs::remove_file(&pb));
}

/// Two threads that take turns with the main one: `go(i)` starts round i, `running` tells whether its call is not back yet.
struct Turn { go: AtomicU64, inside: AtomicU64, done: AtomicU64, tid: AtomicU64 }
impl Turn {
    const fn new() -> Turn { Turn { go: AtomicU64::new(0), inside: AtomicU64::new(0), done: AtomicU64::new(0), tid: AtomicU64::new(0) } }
    fn serve(&self, n: u64, mut f: impl FnMut()) {
        self.tid.store(unsafe { syscall(SYS_GETTID) } as u64, SeqCst);
        for i in 1..=n {
            while self.go.load(SeqCst) < i { std::hint::spin_loop(); }
            if self.go.load(SeqCst) == u64::MAX { return; }
            self.inside.store(i, SeqCst);
            f();
            self.done.store(i, SeqCst);
        }
    }
    fn start(&self, i: u64) { self.go.store(i, SeqCst); while self.inside.load(SeqCst) < i { std::hint::spin_loop(); } }
    /// No round comes any more: `serve` returns.
    fn finish(&self) { self.go.store(u64::MAX, SeqCst); }
    fn running(&self, i: u64) -> bool { self.done.load(SeqCst) < i }
    fn wait(&self, i: u64) { while self.running(i) { std::thread::yield_now(); } }
    /// The thread sleeps in the kernel (its own code never does).
    fn asleep(&self) -> bool {
        let tid = self.tid.load(SeqCst);
        let t = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")).or_else(|_| std::fs::read_to_string(format!("/proc/{tid}/stat"))).unwrap_or_default();
        t.rsplit(") ").next().map_or(false, |r| r.starts_with('S') || r.starts_with('D'))
    }
}

/// The numbers from 1 to `n`, but on a slow machine (one that is emulated) no more than fit into four seconds; never less
/// than 30, as a race that was hardly run proves nothing.
struct Rounds { i: u64, n: u64, since: std::time::Instant }
impl Rounds { fn new(n: u64) -> Rounds { Rounds { i: 0, n, since: std::time::Instant::now() } } }
impl Iterator for Rounds {
    type Item = u64;
    fn next(&mut self) -> Option<u64> {
        if self.i == self.n || (self.i >= 30 && self.since.elapsed().as_secs() >= 4) { return None; }
        self.i += 1;
        Some(self.i)
    }
}

/// `n` pieces of `len` bytes each in `b`.
fn pieces(b: &mut [u8], len: usize) -> Vec<Iov> { b.chunks_mut(len).map(|c| Iov { base: c.as_mut_ptr(), len: c.len() }).collect() }

/// A call in many steps on a descriptor that is closed meanwhile; its number goes to another file at once.
fn close_vec(o: &mut Out, dir: &str, what: &str) {
    const N: u64 = 400;
    const LEN: usize = 1 << 20;
    let (pa, pb, ps) = (format!("{dir}/fpos-a"), format!("{dir}/fpos-b"), format!("{dir}/fpos-s"));
    let wr = matches!(what, "writev" | "pwritev" | "sendfile to");
    std::fs::write(&pa, vec![b'A'; LEN]).unwrap();
    std::fs::write(&pb, vec![b'B'; LEN]).unwrap();
    std::fs::write(&ps, vec![b'a'; LEN]).unwrap(); // sendfile's other end
    let ns = { let f = opn(&pa, O_RDWR); let v = call_ns(f, wr, LEN); unsafe { close(f); } v };
    let (t, fdn, ret) = (Turn::new(), AtomicU32::new(0), AtomicU64::new(0));
    let (mut hit, mut split, mut short, mut moved) = (0, 0, 0, 0);
    let mut buf = vec![b'a'; LEN];
    let bp = buf.as_mut_ptr() as usize;
    let mem = || unsafe { std::slice::from_raw_parts_mut(bp as *mut u8, LEN) }; // the main thread looks at it only between the rounds
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| {
            let other = opn(&ps, O_RDWR);
            let iov = pieces(mem(), 16 * 1024);
            let cnt = iov.len() as i32;
            t.serve(N, || {
                let fd = fdn.load(SeqCst) as i32;
                unsafe { lseek(other, 0, 0); }
                let r = unsafe {
                    match what {
                        "writev" => writev(fd, iov.as_ptr(), cnt),
                        "readv" => readv(fd, iov.as_ptr(), cnt),
                        "pwritev" => pwritev(fd, iov.as_ptr(), cnt, 0),
                        "preadv" => preadv(fd, iov.as_ptr(), cnt, 0),
                        "sendfile to" => sendfile(fd, other, std::ptr::null_mut(), LEN),
                        _ => sendfile(other, fd, std::ptr::null_mut(), LEN),
                    }
                };
                ret.store(r as u64, SeqCst);
            });
            unsafe { close(other); }
        });
        for i in &mut rnd {
            if !wr { mem().fill(0); if what == "sendfile from" { std::fs::write(&ps, vec![0u8; LEN]).unwrap(); } }
            let fd = opn(&pa, O_RDWR);
            fdn.store(fd as u32, SeqCst);
            t.start(i);
            dup::spin(i % 97 * ns / 97);
            unsafe { close(fd); }
            let nfd = opn(&pb, O_RDWR);
            let running = t.running(i);
            t.wait(i);
            // `own`: the old file's mark in what the call moved; `b`: everything it moved
            let (a, b) = if wr { (slurp(&pa), slurp(&pb)) } else if what == "readv" || what == "preadv" { (mem().to_vec(), Vec::new()) } else { (slurp(&ps), Vec::new()) };
            let own = if wr { b'a' } else { b'A' };
            // Began on the old file: then all of it belongs there. Else the number was looked up after the close, which is right too.
            if a[0] == own {
                if running { hit += 1; }
                if b.contains(&b'a') || a.contains(&b'B') { split += 1; }
                if ret.load(SeqCst) != LEN as u64 || a.iter().any(|&c| c != own) { short += 1; }
                if unsafe { lseek(nfd, 0, 1) } != 0 { moved += 1; }
            }
            unsafe { close(nfd); }
            if wr { std::fs::write(&pa, vec![b'A'; LEN]).unwrap(); if b.contains(&b'a') { std::fs::write(&pb, vec![b'B'; LEN]).unwrap(); } }
        }
        t.finish();
    });
    close_say(o, format!("{dir} closevec {what}"), rnd.i as usize, hit,
              &[(split, "went on in the new file"), (short, "did not do all of it on the old file"), (moved, "moved the new file's position")]);
    for p in [&pa, &pb, &ps] { let _ = std::fs::remove_file(p); }
}

/// One thread is in a long writev or readv; a second one waits for the position with `what`; the descriptor is closed and
/// its number goes to another file. Judged are the rounds in which the second thread was seen asleep before the close.
/// Whether there are any is up to where the threads run: with both on one CPU the second one can't even begin before the
/// first one is done.
fn close_wait(o: &mut Out, dir: &str, what: &str) {
    let (n, hit, bad, why) = close_wait_series(dir, what);
    close_say(o, format!("{dir} closewait {what}"), n, hit, &bad);
    if o.again { println!("  {why}"); }
}

fn close_wait_series(dir: &str, what: &str) -> (usize, usize, [(usize, &'static str); 3], String) {
    const N: u64 = 200;
    const BIG: usize = 4 << 20;
    const LEN: usize = 4096;
    let (pa, pb, ps) = (format!("{dir}/fpos-a"), format!("{dir}/fpos-b"), format!("{dir}/fpos-s"));
    let wr = matches!(what, "write" | "writev" | "sendfile to");
    std::fs::write(&pa, vec![b'A'; BIG + LEN]).unwrap();
    std::fs::write(&pb, vec![b'B'; LEN]).unwrap();
    std::fs::write(&ps, vec![b'a'; LEN]).unwrap();
    let (long, t, fdn, ret, lret) = (Turn::new(), Turn::new(), AtomicU32::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let (mut hit, mut lost, mut wrong, mut moved) = (0, 0, 0, 0);
    let (mut late, mut first) = (0, 0); // rounds without a sleeper, and why
    let mut buf = vec![b'a'; LEN];
    let bp = buf.as_mut_ptr() as usize;
    let mem = || unsafe { std::slice::from_raw_parts_mut(bp as *mut u8, LEN) };
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut c = vec![b'c'; BIG];
            let iov = pieces(&mut c, 64 * 1024);
            long.serve(N, || {
                let fd = fdn.load(SeqCst) as i32;
                let r = unsafe { if wr { writev(fd, iov.as_ptr(), iov.len() as i32) } else { readv(fd, iov.as_ptr(), iov.len() as i32) } };
                lret.store(r as u64, SeqCst);
            });
        });
        s.spawn(|| {
            let other = opn(&ps, O_RDWR);
            let iov = pieces(mem(), LEN / 2);
            t.serve(N, || {
                let fd = fdn.load(SeqCst) as i32;
                unsafe { lseek(other, 0, 0); }
                let r = unsafe {
                    match what {
                        "write" => write(fd, bp as *const u8, LEN),
                        "read" => read(fd, bp as *mut u8, LEN),
                        "writev" => writev(fd, iov.as_ptr(), 2),
                        "readv" => readv(fd, iov.as_ptr(), 2),
                        "sendfile to" => sendfile(fd, other, std::ptr::null_mut(), LEN),
                        _ => sendfile(other, fd, std::ptr::null_mut(), LEN),
                    }
                };
                ret.store(r as u64, SeqCst);
            });
            unsafe { close(other); }
        });
        while long.tid.load(SeqCst) == 0 || t.tid.load(SeqCst) == 0 { std::thread::yield_now(); }
        for i in &mut rnd {
            if !wr { mem().fill(0); if what == "sendfile from" { std::fs::write(&ps, vec![0u8; LEN]).unwrap(); } }
            let fd = opn(&pa, O_RDWR);
            fdn.store(fd as u32, SeqCst);
            long.start(i);
            for _ in 0..200 { std::hint::spin_loop(); }
            t.start(i);
            let mut slept = false;
            let begun_late = !long.running(i);
            while !slept && long.running(i) && t.running(i) { slept = t.asleep(); }
            if begun_late { late += 1; } else if !slept && !t.running(i) { first += 1; }
            unsafe { close(fd); }
            let nfd = opn(&pb, O_RDWR);
            let held = long.running(i);
            t.wait(i); long.wait(i);
            // The long call's thread may have lost its CPU just before the call. Then the call begins after the close, on
            // the new file (which has the number now) or on none: rightly so, and the round shows nothing. It left the old
            // file without a 'c', or it read less than the old file has.
            let astray = if wr { !slurp(&pa).contains(&b'c') } else { lret.load(SeqCst) != BIG as u64 };
            if astray { late += 1; }
            if slept && !astray {
                if held { hit += 1; }
                let old = if wr { slurp(&pa).contains(&b'a') } else if what.starts_with("read") { mem().iter().all(|&c| c == b'A') } else { slurp(&ps).iter().all(|&c| c == b'A') };
                if !old || ret.load(SeqCst) != LEN as u64 { lost += 1; }
                let new = if wr { slurp(&pb).iter().any(|&c| c != b'B') } else if what.starts_with("read") { mem().contains(&b'B') } else { slurp(&ps).contains(&b'B') };
                if new { wrong += 1; }
                if unsafe { lseek(nfd, 0, 1) } != 0 { moved += 1; }
            }
            unsafe { close(nfd); }
            if wr { std::fs::write(&pa, vec![b'A'; BIG + LEN]).unwrap(); std::fs::write(&pb, vec![b'B'; LEN]).unwrap(); }
        }
        long.finish();
        t.finish();
    });
    for p in [&pa, &pb, &ps] { let _ = std::fs::remove_file(p); }
    (rnd.i as usize, hit, [(lost, "not done on the old file"), (wrong, "done on the new file"), (moved, "moved the new file's position")],
     format!("the second call began after the long one, or the long one after the close, in {late}; done without a wait in {first}"))
}

/// A call waits on a pipe under a number that dup2 gives to something else meanwhile. Linux finishes on the old pipe,
/// LeandrOS starts the call again on the new object when it has moved nothing yet: both are right for a descriptor that
/// was open all the time, an error or a lost byte is not.
fn moved(o: &mut Out, dir: &str, what: &str, len: usize) {
    const N: u64 = 100;
    const O_NONBLOCK: i32 = 0o4000;
    let p = format!("{dir}/fpos-moved");
    let rd = what == "read";
    let (t, fdn, ret) = (Turn::new(), AtomicU32::new(0), AtomicU64::new(0));
    let (mut hit, mut fail, mut lost, mut last) = (0, 0, 0, 0i64);
    let mut rnd = Rounds::new(N);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut b = vec![b'w'; len];
            t.serve(N, || {
                let fd = fdn.load(SeqCst) as i32;
                let r = unsafe {
                    match what {
                        "read" => read(fd, b.as_mut_ptr(), len),
                        "write" => write(fd, b.as_ptr(), len),
                        // at the descriptor's position (-1), RWF_DSYNC
                        "pwritev2 dsync" => { let iov = pieces(&mut b, len / 2); syscall(SYS_PWRITEV2, fd as i64, iov.as_ptr(), 2i64, -1i64, -1i64, 2i64) as isize }
                        _ => { let iov = pieces(&mut b, len / 2); writev(fd, iov.as_ptr(), 2) }
                    }
                };
                ret.store(if r < 0 { -(errno() as i64) } else { r as i64 } as u64, SeqCst);
            });
        });
        while t.tid.load(SeqCst) == 0 { std::thread::yield_now(); }
        for i in &mut rnd {
            let mut pi = [0i32; 2];
            assert!(unsafe { pipe(pi.as_mut_ptr()) } == 0, "pipe: errno {}", errno());
            let (old, other) = if rd { (pi[0], pi[1]) } else { (pi[1], pi[0]) };
            std::fs::write(&p, if rd { vec![b'n'; len] } else { Vec::new() }).unwrap();
            let new = opn(&p, O_RDWR);
            if !rd { // fill the pipe
                unsafe { fcntl(old, 4, O_NONBLOCK); }
                for n in [4096usize, 1] { while unsafe { write(old, vec![b'f'; n].as_ptr(), n) } > 0 {} }
                unsafe { fcntl(old, 4, 0); }
            }
            fdn.store(old as u32, SeqCst);
            t.start(i);
            let end = std::time::Instant::now() + std::time::Duration::from_millis(500);
            let mut slept = false;
            while !slept && t.running(i) && std::time::Instant::now() < end { slept = t.asleep(); }
            // a copy keeps the old pipe's end open, so that nobody sees its other end vanish
            let keep = unsafe { dup(old) };
            assert!(unsafe { dup2(new, old) } == old, "dup2: errno {}", errno());
            if slept && t.running(i) { hit += 1; }
            let mut marks = 0; // 'w' found in the old pipe
            if rd { assert!(unsafe { write(other, vec![b'o'; len].as_ptr(), len) } == len as isize); t.wait(i); }
            else {
                unsafe { fcntl(other, 4, O_NONBLOCK); }
                let mut b = vec![0u8; 4096];
                loop {
                    let over = !t.running(i); // asked before the read: what the call wrote is in the pipe then
                    let n = unsafe { read(other, b.as_mut_ptr(), b.len()) };
                    if n > 0 { marks += b[..n as usize].iter().filter(|&&c| c == b'w').count(); }
                    else if over { break; } else { std::thread::yield_now(); }
                }
                marks += slurp(&p).iter().filter(|&&c| c == b'w').count();
            }
            let r = ret.load(SeqCst) as i64;
            if r <= 0 { fail += 1; last = r; } else if !rd && marks != r as usize { lost += 1; }
            unsafe { close(old); close(keep); close(other); close(new); }
        }
        t.finish();
    });
    close_say(o, format!("{dir} moved {what} {len}"), rnd.i as usize, hit, &[(fail, "failed"), (lost, "with bytes lost or doubled")]);
    if fail > 0 { println!("  last failure: errno {}", -last); }
    let _ = std::fs::remove_file(&p);
}

/// A long writev holds the position; a second task waits for it with `what`; then O_APPEND is turned on and other
/// descriptions append at the same time. `procs`: writer and waiter are processes without threads that share the
/// description by fork. Judged are the rounds in which the long call had not written its last byte when the fcntl was
/// over: until then it holds the position for sure. A call that merely has not returned may have given the position up
/// already, and then the waiter may rightly write before O_APPEND is on. On a busy machine many rounds don't count, so
/// there are more until N of them did. One read may return less than was appended (1 MiB is the most from /tmp), so the
/// result is read until there is no more; in every tenth round it is longer than that for sure.
fn set_append(o: &mut Out, dir: &str, what: &str, procs: bool, how: &str) {
    const N: u64 = 50;
    const TRIES: u64 = 4 * N;
    const BIG: usize = 16 << 20;
    const LEN: usize = 4096;
    const ADDS: usize = 200;
    const MANY: usize = (1 << 20) / 64 + 200;
    let p = format!("{dir}/fpos-setapp");
    std::fs::write(&p, vec![b'A'; BIG]).unwrap();
    let fd = opn(&p, O_RDWR); // one description for all rounds, as forked workers cannot get a new one
    let add = opn(&p, O_RDWR | O_APPEND);
    let sh = Shared::new(1);
    let ret = sh.ctl(6);
    let work = |w: usize| {
        if w == 0 {
            let mut c = vec![b'c'; 64 * 1024];
            let iov = vec![pieces(&mut c, 64 * 1024)[0]; BIG / (64 * 1024)];
            sh.turn(0).serve(TRIES, || { unsafe { writev(fd, iov.as_ptr(), iov.len() as i32); } });
        } else {
            let mut b = vec![b'w'; LEN];
            let iov = pieces(&mut b, LEN / 2);
            sh.turn(1).serve(TRIES, || {
                let r = unsafe { if what == "write" { write(fd, iov[0].base, LEN) } else { writev(fd, iov.as_ptr(), 2) } };
                ret.store(r as u64, SeqCst);
            });
        }
    };
    let (mut hit, mut lost, mut short) = (0, 0, 0);
    let mut first = String::new(); // of the rounds with lost bytes
    let (mut long_ones, mut cut, mut most) = (0, 0, 0); // rounds of more than 1 MiB, those one read did not return whole, appends
    let at = |off: usize| { let mut b = [0u8]; unsafe { pread(add, b.as_mut_ptr(), 1, off as i64); } b[0] };
    let mut rnd = Rounds::new(TRIES);
    let mut rounds = || {
        let (long, t) = (sh.turn(0), sh.turn(1));
        while long.tid.load(SeqCst) == 0 || t.tid.load(SeqCst) == 0 { std::thread::yield_now(); }
        while hit < N as usize {
            let Some(i) = rnd.next() else { break };
            unsafe { fcntl(fd, 4, 0); lseek(fd, 0, 0); }
            std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(BIG as u64).unwrap();
            for off in [0, BIG - 1] { assert!(unsafe { pwrite(fd, b"A".as_ptr(), 1, off as i64) } == 1, "pwrite: errno {}", errno()); }
            long.start(i);
            // Its first byte is there: it has the position.
            while at(0) == b'A' && long.running(i) { std::hint::spin_loop(); }
            t.start(i);
            let since = std::time::Instant::now(); // Linux spins for the lock before it sleeps
            while since.elapsed().as_micros() < 300 && long.running(i) && !t.asleep() {}
            assert!(unsafe { fcntl(fd, 4, O_APPEND) } == 0, "F_SETFL: errno {}", errno());
            let held = at(BIG - 1) == b'A' && t.running(i);
            let mut n = 0;
            let adds = if i % 10 == 0 { MANY } else { ADDS };
            while n < adds || t.running(i) { // appends before, while and after the waiting call writes
                assert!(unsafe { write(add, [b'x'; 64].as_ptr(), 64) } == 64, "append: errno {}", errno());
                n += 1;
            }
            long.wait(i);
            if !held { continue; }
            hit += 1;
            if ret.load(SeqCst) != LEN as u64 { short += 1; }
            let mut end = vec![0u8; LEN + n * 64 + 1]; // one byte more than there should be
            let mut got = 0;
            while got < end.len() {
                let r = unsafe { pread(add, end[got..].as_mut_ptr(), end.len() - got, (BIG + got) as i64) };
                assert!(r >= 0, "pread: errno {}", errno());
                if got == 0 && end.len() > 1 << 20 { long_ones += 1; if (r as usize) < LEN + n * 64 { cut += 1; } }
                if r == 0 { break; }
                got += r as usize;
            }
            most = most.max(n);
            end.truncate(got);
            let count = |c: u8| end.iter().filter(|&&b| b == c).count();
            let whole = end.windows(LEN).any(|w| w.iter().all(|&b| b == b'w'));
            if got != LEN + n * 64 || count(b'w') != LEN || count(b'x') != n * 64 || !whole {
                if lost == 0 { first = format!("; round {i}: {got} bytes after the long write, want {LEN} + {n} * 64: {} of the waiting call{}, {} appended", count(b'w'), if whole { "" } else { " (not in one piece)" }, count(b'x')); }
                lost += 1;
            }
        }
        long.finish();
        t.finish();
    };
    if procs {
        let mut pids = Vec::new();
        for w in 0..2 {
            let c = unsafe { fork() };
            assert!(c >= 0, "fork: errno {}", errno());
            if c == 0 { unsafe { alarm(300); } work(w); unsafe { _exit(0) } }
            pids.push(c);
        }
        rounds();
        for c in pids { let mut st = 0; if unsafe { waitpid(c, &mut st, 0) } != c || st != 0 { short += 1; } }
    } else {
        std::thread::scope(|s| { for w in 0..2 { let work = &work; s.spawn(move || work(w)); } rounds(); });
    }
    let few = hit * 2 < rnd.i.min(N) as usize;
    o.judge(few, lost == 0 && short == 0, &format!("{dir} setappend {what}"), how,
          format!("{} rounds, {hit} with the position held at the fcntl{}: {lost} with bytes lost or not appended, {short} short; up to {most} appends, {long_ones} rounds of more than 1 MiB, {cut} of them not whole in one read{first}", rnd.i, if few { " (TOO FEW)" } else { "" }));
    unsafe { close(fd); close(add); }
    let _ = std::fs::remove_file(&p);
}

/// Every call that appends, each worker its own one through an open of its own: no record lost or overwritten.
fn append_mix(o: &mut Out, dir: &str, procs: bool, how: &str) {
    const HOW: [&str; WORKERS] = ["pwrite64", "nowait", "rwf_append", "write"];
    let p = format!("{dir}/fpos-dst");
    let total = WORKERS * WRECS;
    let sh = Shared::new(total);
    unsafe { close(opn(&p, O_RDWR | O_CREAT | O_TRUNC)); }
    together(&sh, procs, &|w| {
        let fd = opn(&p, if HOW[w] == "rwf_append" { O_RDWR } else { O_RDWR | O_APPEND });
        for i in 0..WRECS {
            let mut b = rec((w * WRECS + i) as u64);
            let v = Iov { base: b.as_mut_ptr(), len: REC };
            let mut again = 0;
            let n = loop {
                let n = unsafe { match HOW[w] {
                    // not pwrite(): musl's writes at the offset (RWF_NOAPPEND)
                    "pwrite64" => syscall(SYS_PWRITE64, fd as i64, b.as_ptr(), REC, 0i64),
                    "nowait" => syscall(SYS_PWRITEV2, fd as i64, &v as *const Iov, 1i64, if i % 2 == 0 { -1i64 } else { 0 }, 0i64, RWF_NOWAIT),
                    "rwf_append" => syscall(SYS_PWRITEV2, fd as i64, &v as *const Iov, 1i64, if i % 2 == 0 { -1i64 } else { 0 }, 0i64, RWF_APPEND),
                    _ => write(fd, b.as_ptr(), REC) as i64,
                } };
                if HOW[w] != "nowait" || n >= 0 { break n; }
                // 95: tmpfs on Linux; EAGAIN every time: xfs there, when a block must be allocated
                match errno() {
                    11 if again < 50 => { again += 1; std::thread::yield_now(); }
                    11 | 95 => break unsafe { write(fd, b.as_ptr(), REC) } as i64,
                    _ => break n,
                }
            };
            if n != REC as i64 { sh.err(); break; }
        }
        unsafe { close(fd); }
    });
    sh.take(&slurp(&p), total, false);
    o.records(true, &format!("{dir} appendmix"), how, &sh, total);
    let _ = std::fs::remove_file(&p);
}

/// Where the calls put their bytes with O_APPEND and pwritev2's RWF_APPEND and RWF_NOAPPEND; sendfile and splice refuse O_APPEND.
fn append_rules(o: &mut Out, dir: &str) {
    let (p, q) = (format!("{dir}/fpos-dst"), format!("{dir}/fpos-src"));
    let (app, plain, src) = (opn(&p, O_RDWR | O_CREAT | O_TRUNC | O_APPEND), opn(&p, O_RDWR), opn(&q, O_RDONLY));
    let mut pp = [0i32; 2];
    unsafe { pipe(pp.as_mut_ptr()); }
    let e = |r: isize| if r < 0 { -errno() as isize } else { r };
    let v2 = |fd: i32, b: &mut [u8], fl: i64| { let v = Iov { base: b.as_mut_ptr(), len: b.len() }; e(unsafe { syscall(SYS_PWRITEV2, fd as i64, &v as *const Iov, 1i64, -1i64, 0i64, fl) } as isize) };
    let mut say = |ok: bool, m: String| o.say(ok, &format!("{dir} appendrules"), "", m);
    let null = std::ptr::null_mut;
    unsafe {
        write_all(app, b"0123456789");
        let r = e(sendfile(app, src, null(), 5));
        say(r == -22 && lseek(src, 0, 1) == 0, format!("sendfile to an O_APPEND file: {r}"));
        // An empty pipe: the refusal comes before any wait.
        alarm(20);
        let r = e(splice(pp[0], null(), app, null(), 5, 0));
        say(r == -22, format!("splice from an empty pipe to an O_APPEND file: {r}"));
        alarm(600);
        write_all(pp[1], b"abc");
        let mut off = 0i64;
        let r = e(splice(pp[0], null(), app, &mut off, 3, 0));
        say(r == -22 && off == 0, format!("the same with an offset: {r}"));
        let r = e(splice(pp[0], null(), plain, null(), 3, 0));
        say(r == 3 && slurp(&p) == b"abc3456789", format!("splice to the file opened without O_APPEND: {r}"));
        let r = v2(plain, &mut b"XY".to_owned(), RWF_APPEND);
        say(r == 2 && slurp(&p) == b"abc3456789XY" && lseek(plain, 0, 1) == 12, format!("RWF_APPEND at the file position: {r}, position {}", lseek(plain, 0, 1)));
        lseek(app, 1, 0);
        let r = v2(app, &mut b"--".to_owned(), RWF_NOAPPEND);
        // 95: a Linux older than 6.9
        say(r == -95 || r == 2 && slurp(&p) == b"a--3456789XY" && lseek(app, 0, 1) == 3, format!("RWF_NOAPPEND at the file position: {r}, position {}", lseek(app, 0, 1)));
        for fd in [app, plain, src, pp[0], pp[1]] { close(fd); }
    }
    let _ = std::fs::remove_file(&p);
}

/// SIGKILL during a sendfile of 64 GiB of holes, in a process with a second thread.
fn kill_copy(o: &mut Out, dir: &str) {
    let p = format!("{dir}/fpos-huge");
    let f = std::fs::File::create(&p).unwrap();
    if let Err(e) = f.set_len(64 << 30) { o.say(true, &format!("{dir} killcopy"), "threads", format!("no file of 64 GiB here: {e}")); let _ = std::fs::remove_file(&p); return; }
    let pid = unsafe { fork() };
    if pid == 0 {
        std::thread::spawn(|| loop { std::thread::sleep(std::time::Duration::from_secs(1)); });
        let (i, n) = (opn(&p, O_RDONLY), opn("/dev/null", O_RDWR));
        while unsafe { sendfile(n, i, std::ptr::null_mut(), 64 << 30) } > 0 {}
        unsafe { _exit(3); }
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    let mut st = 0;
    let early = unsafe { waitpid(pid, &mut st, 1) } != 0;
    let t = std::time::Instant::now();
    unsafe { kill(pid, 9); }
    let mut gone = early;
    while !gone && t.elapsed().as_millis() < 1500 { gone = unsafe { waitpid(pid, &mut st, 1) } == pid; std::thread::sleep(std::time::Duration::from_millis(5)); }
    let ms = t.elapsed().as_millis();
    o.say(!early && gone, &format!("{dir} killcopy"), "threads", if early { format!("the copy ended by itself, status {st:#x}") } else if gone { format!("ended {ms} ms after SIGKILL") } else { "still copying 1500 ms after SIGKILL".into() });
    if !gone { let _ = f.set_len(0); unsafe { waitpid(pid, &mut st, 0); } } // the end of the file ends the copy
    let _ = std::fs::remove_file(&p);
}

/// lseek to an offset that cannot be: EINVAL, and the position stays. A file and a directory.
fn seek_neg(o: &mut Out, dir: &str) {
    let p = format!("{dir}/fpos-neg");
    std::fs::write(&p, vec![b'n'; 1000]).unwrap();
    for (name, is_dir) in [(p.as_str(), false), (dir, true)] {
        let fd = opn(name, O_RDONLY);
        let base = if is_dir { 0 } else { 10 };
        assert!(unsafe { lseek(fd, base, 0) } == base, "lseek {name}: errno {}", errno());
        let mut bad = String::new();
        let mut tries = vec![("SET -1", -1, 0), ("SET min", i64::MIN, 0), ("CUR below 0", -base - 1, 1), ("CUR min", i64::MIN, 1)];
        if !is_dir { tries.extend([("CUR past the end of i64", i64::MAX, 1), ("END below 0", -1001, 2), ("END past the end of i64", i64::MAX, 2), ("whence 9", 0, 9)]); }
        for (t, off, wh) in tries {
            let (r, e) = (unsafe { lseek(fd, off, wh) }, errno());
            let at = unsafe { lseek(fd, 0, 1) };
            if r != -1 || e != 22 || at != base { bad += &format!(" [{t}: {r} errno {e}, position {at}]"); unsafe { lseek(fd, base, 0); } }
        }
        unsafe { close(fd); }
        o.say(bad.is_empty(), &format!("{dir} seekneg {}", if is_dir { "directory" } else { "file" }), "single", if bad.is_empty() { "EINVAL each time, position kept".into() } else { bad });
    }
    let _ = std::fs::remove_file(&p);
}

/// A loop device on a file in `dir`: its reads and writes all go through the one description it holds of that file.
fn loop_dev(o: &mut Out, dir: &str) {
    const LOOP_SET_FD: u64 = 0x4C00;
    const LOOP_CLR_FD: u64 = 0x4C01;
    const LOOP_CTL_GET_FREE: u64 = 0x4C82;
    let img = format!("{dir}/fpos-img");
    let ifd = opn(&img, O_RDWR | O_CREAT | O_TRUNC);
    write_all(ifd, &(0..RECS as u64).flat_map(rec).collect::<Vec<u8>>());
    let ctl = opn("/dev/loop-control", O_RDWR);
    let n = unsafe { ioctl(ctl, LOOP_CTL_GET_FREE, 0usize) };
    assert!(n >= 0, "LOOP_CTL_GET_FREE: errno {}", errno());
    let dev = format!("/dev/loop{n}");
    let lfd = opn(&dev, O_RDWR);
    assert!(unsafe { ioctl(lfd, LOOP_SET_FD, ifd as usize) } == 0, "LOOP_SET_FD: errno {}", errno());
    for (procs, how) in [(false, "threads"), (true, "procs")] {
        at_case(o, "loop", "pread", Some(&dev), procs, how);
        at_case(o, "loop", "pwrite", Some(&dev), procs, how);
    }
    dev_copies(o, &dev, true);
    if std::path::Path::new("/dev/fb0").exists() { dev_copies(o, "/dev/fb0", false); }
    if std::path::Path::new("/dev/mem").exists() { dev_copies(o, "/dev/mem", false); }
    // The device holds its file: without a name and without another descriptor it stays that file, whatever is made next.
    unsafe { close(ifd); }
    std::fs::remove_file(&img).unwrap();
    let new: Vec<String> = (0..16).map(|i| format!("{dir}/fpos-new{i}")).collect();
    for p in &new { std::fs::write(p, vec![b'n'; 4096]).unwrap(); }
    let (w, mut r) = (vec![b'l'; 4096], vec![0u8; 4096]);
    let ok = unsafe { pwrite(lfd, w.as_ptr(), 4096, 0) == 4096 && pread(lfd, r.as_mut_ptr(), 4096, 0) == 4096 } && r == w;
    let kept = new.iter().all(|p| std::fs::read(p).unwrap() == vec![b'n'; 4096]);
    for p in &new { let _ = std::fs::remove_file(p); }
    o.say(ok && kept, "loop unlinked", dir, format!("its file {}, the new files {}", if ok { "kept" } else { "lost" }, if kept { "untouched" } else { "changed" }));
    // Only a regular file can be behind one.
    unsafe { ioctl(lfd, LOOP_CLR_FD, 0usize); }
    let d = opn(dir, 0);
    let refused = unsafe { ioctl(lfd, LOOP_SET_FD, d as usize) } != 0;
    if !refused { unsafe { ioctl(lfd, LOOP_CLR_FD, 0usize); } }
    o.say(refused, "loop directory", dir, String::from("LOOP_SET_FD of a directory"));
    unsafe { close(d); close(lfd); close(ctl); }
}

/// Copies of a descriptor of the device `dev` (dup, a forked child) go on where the other one stopped; a second open has a
/// position of its own. `io`: also with read and write, not only lseek.
fn dev_copies(o: &mut Out, dev: &str, io: bool) {
    const SEEK_SET: i32 = 0;
    const SEEK_CUR: i32 = 1;
    let path = CString::new(dev).unwrap();
    let fd = unsafe { open(path.as_ptr(), if io { O_RDWR } else { O_RDONLY }, 0) };
    if fd < 0 { println!("{dev} copies: SKIP (open: errno {})", errno()); return; }
    let at = |f: i32| unsafe { lseek(f, 0, SEEK_CUR) };
    let in_child = |f: &dyn Fn() -> bool| unsafe {
        let p = fork();
        if p == 0 { _exit(if f() { 0 } else { 1 }); }
        let mut st = 0;
        waitpid(p, &mut st, 0) == p && st == 0
    };
    let mut bad: Vec<String> = Vec::new();
    let mut want = |what: &str, ok: bool| if !ok { bad.push(what.into()); };
    let d = unsafe { dup(fd) };
    want("lseek seen through dup", unsafe { lseek(fd, 4096, SEEK_SET) } == 4096 && at(d) == 4096);
    want("lseek in a child", in_child(&|| at(fd) == 4096 && unsafe { lseek(fd, 8192, SEEK_SET) } == 8192) && at(fd) == 8192 && at(d) == 8192);
    let other = opn(dev, O_RDONLY);
    want("second open has its own", at(other) == 0 && unsafe { lseek(other, 512, SEEK_SET) } == 512 && at(fd) == 8192);
    if io {
        let rd = |f: i32| { let mut b = [0u8; 512]; (unsafe { read(f, b.as_mut_ptr(), 512) } == 512).then_some(b) };
        let direct = |off: i64| { let mut b = [0u8; 512]; (unsafe { pread(other, b.as_mut_ptr(), 512, off) } == 512).then_some(b) };
        unsafe { lseek(fd, 0, SEEK_SET); }
        want("read, then read through dup", rd(fd).is_some() && rd(d).is_some() && rd(fd) == direct(1024) && at(d) == 1536);
        want("read in a child", in_child(&|| rd(fd) == direct(1536)) && at(fd) == 2048);
        let (x, y) = ([0x11u8; 512], [0x22u8; 512]);
        want("write, then write through dup", unsafe { write(fd, x.as_ptr(), 512) == 512 && write(d, y.as_ptr(), 512) == 512 }
            && direct(2048) == Some(x) && direct(2560) == Some(y) && at(fd) == 3072);
    }
    unsafe { close(other); close(d); close(fd); }
    if bad.is_empty() { println!("{dev} copies: PASS"); } else { o.bad += 1; println!("{dev} copies: FAIL {}", bad.join("; ")); }
}

/// A loop device uses the open file it was given, not its name; it is read-only when that file was opened read-only;
/// and the calls that change the device are for the administrator.
fn loop_file(o: &mut Out, dir: &str) {
    const LOOP_SET_FD: u64 = 0x4C00;
    const LOOP_CLR_FD: u64 = 0x4C01;
    const LOOP_GET_STATUS64: u64 = 0x4C05;
    const LOOP_CTL_GET_FREE: u64 = 0x4C82;
    const BLKROGET: u64 = 0x125E;
    const BLKRRPART: u64 = 0x125F;
    const BLKFLSBUF: u64 = 0x1261;
    const BLKPG: u64 = 0x1269;
    const LEN: usize = 64 * 1024;
    let img = format!("{dir}/fpos-loopfile");
    let make = |b: u8| { let fd = opn(&img, O_RDWR | O_CREAT | O_TRUNC); write_all(fd, &vec![b; LEN]); fd };
    let ctl = opn("/dev/loop-control", O_RDWR);
    let n = unsafe { ioctl(ctl, LOOP_CTL_GET_FREE, 0usize) };
    assert!(n >= 0, "LOOP_CTL_GET_FREE: errno {}", errno());
    let lfd = opn(&format!("/dev/loop{n}"), O_RDWR);
    let at = |fd: i32, off: i64| { let mut b = [0u8; 512]; let r = unsafe { pread(fd, b.as_mut_ptr(), 512, off) }; (r, b[0], b[511]) };
    let put = |b: u8, off: i64| { let v = [b; 512]; let r = unsafe { pwrite(lfd, v.as_ptr(), 512, off) }; if r < 0 { -errno() as isize } else { r } };
    let ro = || { let mut v = -1i32; unsafe { ioctl(lfd, BLKROGET, &mut v as *mut i32); } v };
    let flags = || { let mut i = [0u8; 232]; if unsafe { ioctl(lfd, LOOP_GET_STATUS64, i.as_mut_ptr()) } != 0 { return u32::MAX; } u32::from_le_bytes(i[52..56].try_into().unwrap()) };

    // The name goes to another file; the device keeps the first one, also after its descriptor is closed.
    let a = make(b'a');
    let old = opn(&img, O_RDONLY);
    unsafe { lseek(a, 100, 0); }
    std::fs::remove_file(&img).unwrap();
    let b = make(b'b');
    let set = unsafe { ioctl(lfd, LOOP_SET_FD, a as usize) };
    let e = errno();
    let pos = unsafe { lseek(a, 0, 1) };
    unsafe { close(a); }
    let first = at(lfd, 0);
    let wr = put(b'c', 512);
    let (seen, other) = (at(old, 512), at(b, 512));
    o.say(set == 0 && pos == 100 && first == (512, b'a', b'a') && wr == 512 && seen == (512, b'c', b'c') && other == (512, b'b', b'b'),
          &format!("{dir} loopfile the open file"), "single",
          format!("set {set} (errno {e}), position {pos}, read {first:?}, write {wr}, in the file {seen:?}, in the one of that name {other:?}"));
    let busy = (unsafe { ioctl(lfd, LOOP_SET_FD, b as usize) }, errno());
    let rw = (ro(), flags() & 1);
    unsafe { ioctl(lfd, LOOP_CLR_FD, 0usize); close(old); }

    // Opened read-only: the device is, and the next binding is not any more.
    let r = opn(&img, O_RDONLY);
    let set = unsafe { ioctl(lfd, LOOP_SET_FD, r as usize) };
    let is_ro = (ro(), flags() & 1);
    let (wr, rd) = (put(b'd', 0), at(lfd, 0));
    let kept = at(b, 0);
    unsafe { ioctl(lfd, LOOP_CLR_FD, 0usize); close(r); }
    let set2 = unsafe { ioctl(lfd, LOOP_SET_FD, b as usize) };
    let rw2 = (ro(), put(b'e', 0), at(b, 0));
    o.say(busy == (-1, 16) && rw == (0, 0) && set == 0 && is_ro == (1, 1) && wr == -30 && rd == (512, b'b', b'b') && kept == rd && set2 == 0 && rw2 == (0, 512, (512, b'e', b'e')),
          &format!("{dir} loopfile read-only"), "single",
          format!("second bind {busy:?}, flags {rw:?}, then {set} {is_ro:?}, write {wr}, read {rd:?}, file {kept:?}, then {set2} {rw2:?}"));

    // Only regular files.
    let nul = opn("/dev/null", O_RDWR);
    let lfd2 = { let n = unsafe { ioctl(ctl, LOOP_CTL_GET_FREE, 0usize) }; opn(&format!("/dev/loop{n}"), O_RDWR) };
    let bad = (unsafe { ioctl(lfd2, LOOP_SET_FD, nul as usize) }, errno());
    let gone = (unsafe { ioctl(lfd2, LOOP_SET_FD, 1000usize) }, errno());
    o.say(bad == (-1, 22) && gone == (-1, 9), &format!("{dir} loopfile other files"), "single", format!("/dev/null {bad:?}, not open {gone:?}"));
    unsafe { close(lfd2); close(nul); }

    // A process without the capability that was given the descriptor.
    let pid = unsafe { fork() };
    if pid == 0 {
        let arg = [0u64; 8];
        unsafe {
            if setuid(65534) != 0 { _exit(100); }
            for (i, (c, p)) in [(BLKPG, arg.as_ptr() as usize), (BLKRRPART, 0), (BLKFLSBUF, 0)].into_iter().enumerate() {
                if ioctl(lfd, c, p) != -1 || errno() != 13 { _exit(1 + i as i32); }
            }
            _exit(if ro() == 0 { 0 } else { 9 });
        }
    }
    let mut st = -1;
    unsafe { waitpid(pid, &mut st, 0); }
    let root = unsafe { ioctl(lfd, BLKFLSBUF, 0usize) };
    o.say(st == 0 && root == 0, &format!("{dir} loopfile administrator calls"), "single", format!("child status {st:#x}, as root {root}"));

    unsafe { ioctl(lfd, LOOP_CLR_FD, 0usize); close(lfd); close(ctl); close(b); }
    let _ = std::fs::remove_file(&img);
}

/// Binding and unbinding one loop device from two threads, and unbinding it while others write to it.
fn loop_race(o: &mut Out, dir: &str) {
    const LOOP_SET_FD: u64 = 0x4C00;
    const LOOP_CLR_FD: u64 = 0x4C01;
    const LOOP_CTL_GET_FREE: u64 = 0x4C82;
    const BLKGETSIZE64: u64 = 0x8008_1272;
    const ROUNDS: usize = 300;
    let names = [format!("{dir}/fpos-race0"), format!("{dir}/fpos-race1")];
    let lens = [64 * 1024usize, 128 * 1024];
    let f = [0, 1].map(|i| { let fd = opn(&names[i], O_RDWR | O_CREAT | O_TRUNC); write_all(fd, &vec![b'0' + i as u8; lens[i]]); fd });
    let ctl = opn("/dev/loop-control", O_RDWR);
    let n = unsafe { ioctl(ctl, LOOP_CTL_GET_FREE, 0usize) };
    assert!(n >= 0, "LOOP_CTL_GET_FREE: errno {}", errno());
    let lfd = opn(&format!("/dev/loop{n}"), O_RDWR);
    let set = move |fd: i32| if unsafe { ioctl(lfd, LOOP_SET_FD, fd as usize) } == 0 { 0 } else { errno() };
    let clr = move || if unsafe { ioctl(lfd, LOOP_CLR_FD, 0usize) } == 0 { 0 } else { errno() };
    let size = || { let mut v = u64::MAX; unsafe { ioctl(lfd, BLKGETSIZE64, &mut v as *mut u64); } v as usize };

    // Two binds at once: one wins, the other gets EBUSY, and the device is the winner's file.
    let start = std::sync::Barrier::new(2);
    let (mut wins, mut bad) = ([0usize; 2], String::new());
    for _ in 0..ROUNDS {
        let r: Vec<i32> = std::thread::scope(|s| {
            let t = [0, 1].map(|i| { let (start, fd) = (&start, f[i]); s.spawn(move || { start.wait(); set(fd) }) });
            t.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let w = if r == [0, 16] { 0 } else if r == [16, 0] { 1 } else { bad = format!("results {r:?}"); clr(); break };
        wins[w] += 1;
        let mut b = [0u8; 1];
        let got = unsafe { pread(lfd, b.as_mut_ptr(), 1, 0) };
        let (sz, c, after) = (size(), clr(), size());
        if got != 1 || b[0] != b'0' + w as u8 || sz != lens[w] || c != 0 || after != 0 {
            bad = format!("file {w} bound: read {got} {:#x}, size {sz}, unbind {c}, then size {after}", b[0]);
            break;
        }
    }
    o.say(bad.is_empty(), &format!("{dir} looprace bind and bind"), "threads", format!("{ROUNDS} rounds, won {wins:?} {bad}"));

    // One thread binds, one unbinds: in the end the size belongs to the binding.
    let (sets, clrs) = std::thread::scope(|s| {
        let a = s.spawn(|| { start.wait(); (0..ROUNDS * 4).filter(|_| set(f[0]) == 0).count() });
        let b = s.spawn(|| { start.wait(); (0..ROUNDS * 4).filter(|_| clr() == 0).count() });
        (a.join().unwrap(), b.join().unwrap())
    });
    let (bound, sz) = (sets - clrs.min(sets), size());
    let last = clr();
    let after = size();
    o.say(sets > 0 && clrs <= sets && bound <= 1 && sz == bound * lens[0] && last == if bound == 1 { 0 } else { 6 } && after == 0,
          &format!("{dir} looprace bind and unbind"), "threads", format!("{sets} binds, {clrs} unbinds, size {sz}, last unbind {last}, then size {after}"));

    // Writers all the time: once LOOP_CLR_FD has returned, no write of theirs reaches the file.
    let (stop, done) = (AtomicU32::new(0), AtomicU64::new(0));
    let (mut late, mut other, mut busy) = (0usize, 0i32, 0usize);
    std::thread::scope(|s| {
        for _ in 0..WORKERS { s.spawn(|| {
            let v = vec![b'w'; lens[0]];
            while stop.load(SeqCst) == 0 { if unsafe { pwrite(lfd, v.as_ptr(), v.len(), 0) } > 0 { done.fetch_add(1, SeqCst); } }
        }); }
        for _ in 0..ROUNDS {
            let e = set(f[0]);
            if e != 0 { other = e; break; }
            let (d0, t) = (done.load(SeqCst), std::time::Instant::now());
            while done.load(SeqCst) < d0 + 2 && t.elapsed().as_secs() < 5 { std::hint::spin_loop(); }
            if done.load(SeqCst) >= d0 + 2 { busy += 1; }
            let e = clr();
            if e != 0 { other = e; break; }
            let mut b = vec![b'k'; lens[0]];
            if unsafe { pwrite(f[0], b.as_ptr(), b.len(), 0) } != b.len() as isize { other = errno(); break; }
            std::thread::sleep(std::time::Duration::from_millis(1));
            if unsafe { pread(f[0], b.as_mut_ptr(), b.len(), 0) } != b.len() as isize || b.iter().any(|&c| c != b'k') { late += 1; }
        }
        stop.store(1, SeqCst);
    });
    clr();
    let first = (late, other, busy);

    // Writers all the time, and in turn a file open for writing and one open for reading: the second stays as it is.
    let rfd = opn(&names[1], O_RDONLY);
    stop.store(0, SeqCst);
    let (mut errs, writes) = (0i32, done.load(SeqCst));
    std::thread::scope(|s| {
        for _ in 0..WORKERS { s.spawn(|| {
            let v = vec![b'w'; lens[0]];
            while stop.load(SeqCst) == 0 { if unsafe { pwrite(lfd, v.as_ptr(), v.len(), 0) } > 0 { done.fetch_add(1, SeqCst); } }
        }); }
        for i in 0..ROUNDS * 4 {
            let e = set(if i % 2 == 0 { f[0] } else { rfd });
            if e != 0 { errs = e; break; }
            if i % 2 == 0 { std::thread::sleep(std::time::Duration::from_micros(300)); }
            let e = clr();
            if e != 0 { errs = e; break; }
        }
        stop.store(1, SeqCst);
    });
    clr();
    let mut b = vec![0u8; lens[1]];
    let got = unsafe { pread(rfd, b.as_mut_ptr(), b.len(), 0) };
    let changed = b.iter().filter(|&&c| c != b'1').count();
    unsafe { close(rfd); }
    o.say(got == lens[1] as isize && changed == 0 && errs == 0 && done.load(SeqCst) > writes, &format!("{dir} looprace read-only file"), "threads",
          format!("{} binds, {} writes, read {got}, {changed} bytes changed, errno {errs}", ROUNDS * 4, done.load(SeqCst) - writes));
    let (late, other, busy) = first;
    o.say(late == 0 && other == 0 && busy > ROUNDS / 2, &format!("{dir} looprace write and unbind"), "threads",
          format!("{ROUNDS} rounds, {busy} of them under writes, {} writes, {late} rounds with a late one, errno {other}", done.load(SeqCst)));

    unsafe { close(lfd); close(ctl); close(f[0]); close(f[1]); }
    for p in &names { let _ = std::fs::remove_file(p); }
}

/// A loop device that shows a part of its file: offset, size limit, block size and partitions.
fn loop_part(o: &mut Out, dir: &str) {
    const LOOP_SET_FD: u64 = 0x4C00;
    const LOOP_CLR_FD: u64 = 0x4C01;
    const LOOP_SET_STATUS64: u64 = 0x4C04;
    const LOOP_GET_STATUS64: u64 = 0x4C05;
    const LOOP_SET_CAPACITY: u64 = 0x4C07;
    const LOOP_CONFIGURE: u64 = 0x4C0A;
    const LOOP_CTL_GET_FREE: u64 = 0x4C82;
    const BLKGETSIZE64: u64 = 0x8008_1272;
    const BLKSSZGET: u64 = 0x1268;
    const SECTORS: usize = 2048;
    let img = format!("{dir}/fpos-looppart");
    let fd = opn(&img, O_RDWR | O_CREAT | O_TRUNC);
    let mut want: Vec<u8> = (0..SECTORS).flat_map(|n| [(n % 251) as u8; 512]).collect();
    write_all(fd, &want);
    let ctl = opn("/dev/loop-control", O_RDWR);
    let n = unsafe { ioctl(ctl, LOOP_CTL_GET_FREE, 0usize) };
    assert!(n >= 0, "LOOP_CTL_GET_FREE: errno {}", errno());
    let lfd = opn(&format!("/dev/loop{n}"), O_RDWR);
    let call = |c: u64, p: usize| if unsafe { ioctl(lfd, c, p) } == 0 { 0 } else { errno() };
    let info = |off: u64, lim: u64, fl: u32| { let mut i = [0u8; 232]; i[24..32].copy_from_slice(&off.to_le_bytes()); i[32..40].copy_from_slice(&lim.to_le_bytes()); i[52..56].copy_from_slice(&fl.to_le_bytes()); i };
    let status = |off: u64, lim: u64| call(LOOP_SET_STATUS64, info(off, lim, 0).as_ptr() as usize);
    let config = |bs: u32, off: u64, lim: u64, fl: u32| {
        let mut c = [0u8; 304];
        c[..4].copy_from_slice(&fd.to_le_bytes()); c[4..8].copy_from_slice(&bs.to_le_bytes()); c[8..240].copy_from_slice(&info(off, lim, fl));
        call(LOOP_CONFIGURE, c.as_ptr() as usize)
    };
    let back = || { let mut i = [0u8; 232]; let e = call(LOOP_GET_STATUS64, i.as_mut_ptr() as usize); let v = |a: usize| u64::from_le_bytes(i[a..a + 8].try_into().unwrap()); (e, v(24), v(32), i[52]) };
    let size = || { let mut v = u64::MAX; call(BLKGETSIZE64, &mut v as *mut u64 as usize); v };
    let at = |off: i64| { let mut b = [0u8; 512]; let r = unsafe { pread(lfd, b.as_mut_ptr(), 512, off) }; if r == 512 && b.iter().all(|&c| c == b[0]) { b[0] as isize } else if r < 0 { -errno() as isize } else { 1000 + r } };
    let put = |b: u8, off: i64| { let v = [b; 512]; let r = unsafe { pwrite(lfd, v.as_ptr(), 512, off) }; if r < 0 { -errno() as isize } else { r } };
    let file = || { let mut b = vec![0u8; SECTORS * 512]; let r = unsafe { pread(fd, b.as_mut_ptr(), b.len(), 0) }; assert!(r == b.len() as isize, "read of the file: {r}"); b };

    // 8 sectors from sector 100 on: size, content, both ends, and what the calls report.
    let set = (call(LOOP_SET_FD, fd as usize), status(100 * 512, 8 * 512));
    let got = (size(), at(0), at(7 * 512), at(8 * 512), back());
    let wr = (put(0xfe, 0), put(0xfd, 7 * 512), put(0xfc, 8 * 512));
    want[100 * 512..101 * 512].fill(0xfe);
    want[107 * 512..108 * 512].fill(0xfd);
    let sys = ["offset", "sizelimit"].map(|a| std::fs::read_to_string(format!("/sys/class/block/loop{n}/loop/{a}")).unwrap_or_default().trim().to_string());
    let same = file() == want;
    o.say(set == (0, 0) && got == (4096, 100, 107, 1000, (0, 51200, 4096, 0)) && wr == (512, 512, -28) && sys == ["51200", "4096"] && same,
          &format!("{dir} looppart offset and limit"), "single", format!("set {set:?}, size and reads {got:?}, writes {wr:?}, sysfs {sys:?}, file as expected {same}"));

    // Without a limit, a limit past the end, an offset past the end or inside a sector, and values that do not fit.
    let a = (status(2000 * 512, 0), size(), status(2000 * 512, 1 << 40), size(), status(4096 * 512, 0), size(), at(0));
    let b = (status(512 * 10 + 256, 0), size(), call(LOOP_SET_CAPACITY, 0), size(), status(1 << 63, 0), status(0, 1 << 63), back());
    o.say(a == (0, 48 * 512, 0, 48 * 512, 0, 0, 1000) && b == (0, 2037 * 512, 0, 2037 * 512, 75, 75, (0, 5376, 0, 0)),
          &format!("{dir} looppart limits"), "single", format!("{a:?}, {b:?}"));
    call(LOOP_CLR_FD, 0);
    let c = (call(LOOP_SET_FD, fd as usize), size(), back(), call(LOOP_CLR_FD, 0));
    o.say(c == (0, SECTORS as u64 * 512, (0, 0, 0, 0), 0), &format!("{dir} looppart bound again"), "single", format!("{c:?}"));

    // All in one call, with a partition table inside the part.
    let mut mbr = [0u8; 512];
    mbr[446 + 4] = 0x83;
    mbr[446 + 8..446 + 12].copy_from_slice(&64u32.to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&32u32.to_le_bytes());
    mbr[510..].copy_from_slice(&[0x55, 0xaa]);
    assert!(unsafe { pwrite(fd, mbr.as_ptr(), 512, 512 * 512) } == 512, "write of the table: errno {}", errno());
    want[512 * 512..513 * 512].copy_from_slice(&mbr);
    let bad = (config(1000, 0, 0, 0), config(0, 0, 0, 0x100), config(0, 1 << 63, 0, 0));
    let set = config(0, 512 * 512, 512 * 512, 8);
    let p1 = std::fs::OpenOptions::new().read(true).write(true).open(format!("/dev/loop{n}p1"));
    let part = match &p1 {
        Ok(f) => {
            use std::os::unix::fs::FileExt;
            let mut b = [0u8; 512];
            let r = f.read_at(&mut b, 0).unwrap_or(0);
            let w = f.write_at(&[0xfb; 512], 31 * 512).unwrap_or(0);
            want[(512 + 64 + 31) * 512..(512 + 64 + 32) * 512].fill(0xfb);
            (r, b[0], w)
        }
        Err(_) => (0, 0, 0),
    };
    drop(p1);
    let (sz, flags, same) = (size(), back().3, file() == want);
    let busy = config(0, 0, 0, 0);
    call(LOOP_CLR_FD, 0);
    let ro = (config(4096, 4096, 0, 1), { let mut v = 0i32; call(BLKSSZGET, &mut v as *mut i32 as usize); v }, put(1, 0), at(0), back(), call(LOOP_CLR_FD, 0));
    o.say(bad == (22, 22, 75) && set == 0 && part == (512, (576 % 251) as u8, 512) && sz == 512 * 512 && flags == 8 && same && busy == 16
              && ro == (0, 4096, -30, 8, (0, 4096, 0, 1), 0),
          &format!("{dir} looppart in one call"), "single", format!("refused {bad:?}, set {set}, partition {part:?}, size {sz}, flags {flags}, file as expected {same}, again {busy}, read-only {ro:?}"));

    // Writers while the part changes: only the two parts are written.
    let e0 = (call(LOOP_SET_FD, fd as usize), status(256 * 512, 64 * 512));
    let (stop, done) = (AtomicU32::new(0), AtomicU64::new(0));
    let mut errs = 0;
    std::thread::scope(|s| {
        for _ in 0..WORKERS { s.spawn(|| {
            let v = vec![0xeeu8; 64 * 512];
            while stop.load(SeqCst) == 0 { if unsafe { pwrite(lfd, v.as_ptr(), v.len(), 0) } == v.len() as isize { done.fetch_add(1, SeqCst); } }
        }); }
        for i in 0..1000u64 { let e = if i % 2 == 0 { status(1024 * 512, 32 * 512) } else { status(256 * 512, 64 * 512) }; if e != 0 { errs = e; break; } }
        stop.store(1, SeqCst);
    });
    call(LOOP_CLR_FD, 0);
    let b = file();
    let stray = (0..b.len()).filter(|&i| b[i] != want[i] && !(256 * 512..320 * 512).contains(&i) && !(1024 * 512..1056 * 512).contains(&i)).count();
    o.say(e0 == (0, 0) && errs == 0 && stray == 0 && done.load(SeqCst) > 0, &format!("{dir} looppart change under writes"), "threads",
          format!("start {e0:?}, errno {errs}, {} whole writes, {stray} bytes outside", done.load(SeqCst)));

    unsafe { close(lfd); close(ctl); close(fd); }
    let _ = std::fs::remove_file(&img);
}

/// Cost of one call in ns (the fastest of 15 rounds), one user at a time: `alone` one descriptor in a process without
/// threads, `dup` a second descriptor of the same description, `thr` a second thread in the process.
fn bench(dir: &str) {
    let p = format!("{dir}/fpos-bench");
    let fd = opn(&p, O_RDWR | O_CREAT | O_TRUNC);
    write_all(fd, &vec![7u8; 1 << 20]);
    let mut b = vec![0u8; 4096];
    let mut line = String::from("BENCH");
    let (mut pi, mut sk) = ([0i32; 2], [0i32; 2]);
    assert!(unsafe { pipe(pi.as_mut_ptr()) == 0 && socketpair(1, 1, 0, sk.as_mut_ptr()) == 0 }, "pipe or socketpair: errno {}", errno());
    let mut round = |name: &str| {
        for what in ["read1", "read4k", "write1", "write4k", "lseek", "pread1", "pread4k", "pwrite1", "pwrite4k", "pipe", "sock"] {
            let len = if what.ends_with("4k") { 4096 } else { 1 };
            let mut best = f64::MAX;
            for _ in 0..15 {
                let mut ns = 0u128;
                let mut calls = 0u32;
                while calls < 10240 {
                    unsafe { lseek(fd, 0, 0); }
                    let t = std::time::Instant::now();
                    for i in 0..256i64 {
                        let (r, w) = (b.as_mut_ptr(), b.as_ptr());
                        let n = unsafe {
                            match what {
                                "read1" | "read4k" => read(fd, r, len),
                                "write1" | "write4k" => write(fd, w, len),
                                "pread1" | "pread4k" => pread(fd, r, len, i * len as i64),
                                "pwrite1" | "pwrite4k" => pwrite(fd, w, len, i * len as i64),
                                "pipe" => write(pi[1], w, 1).min(read(pi[0], r, 1)),
                                "sock" => write(sk[1], w, 1).min(read(sk[0], r, 1)),
                                _ => lseek(fd, 1, 1) as isize,
                            }
                        };
                        assert!(n > 0, "{what}: {n} errno {}", errno());
                    }
                    ns += t.elapsed().as_nanos();
                    calls += 256;
                }
                best = best.min(ns as f64 / calls as f64);
            }
            line += &format!(" {name}_{what}={best:.1}");
        }
    };
    round("alone");
    let d = unsafe { dup(fd) };
    round("dup");
    unsafe { close(d); }
    let stop = std::sync::Arc::new(std::sync::Barrier::new(2));
    let s2 = stop.clone();
    let t = std::thread::spawn(move || { s2.wait(); });
    round("thr");
    dup::bench(&p, "thr", &mut line);
    map::bench(&p, "thr", &mut line);
    seal::bench(&p, "thr", &mut line);
    stop.wait();
    let _ = t.join();
    dup::bench(&p, "alone", &mut line);
    map::bench(&p, "alone", &mut line);
    seal::bench(&p, "alone", &mut line);
    unsafe { close(fd); }
    let _ = std::fs::remove_file(&p);
    println!("{line}");
}

const CASES: [&str; 55] = ["pipename", "sendwait", "lockwaits", "splicewait", "splicekill", "lockdb", "bufgone", "openmode", "appendmix", "appendrules", "lockrace", "sealexec", "flockany", "lockowner", "locksignal", "lockwait", "lockrange", "lockclose", "kstore", "tidwords", "forkstall", "sealwrite", "sealdio", "pipefault", "punchmap", "pipefail", "mapaccess", "mapswap", "pwritesync", "seekneg", "moved", "setappend", "killcopy", "dupclose", "closechange", "closerace", "closevec", "closewait", "read", "readv", "mapread", "write", "writev", "append", "appendv", "appendpv", "appendsep", "seek", "seekread", "pread", "pwrite", "getdents", "sendfile", "splice", "copyrange"];

fn main() {
    if std::env::var_os("CARD_FOREIGN").is_some() { card::foreign(); }
    let a: Vec<String> = std::env::args().skip(1).collect();
    let mut o = Out { bad: 0, once: true, again: false };
    unsafe { alarm(600); }
    let (mode, rest) = match a.first().map(|s| s.as_str()) {
        Some(m @ ("-r" | "-d" | "-l" | "-t" | "-T" | "-L" | "-M" | "-C" | "-b")) => (m, &a[1..]),
        Some("-c") if a.len() >= 3 => ("-c", &a[2..]),
        _ => ("", &a[..]),
    };
    if let (Some("-x"), Some(f)) = (a.first().map(|s| s.as_str()), a.get(1)) {
        let fd = f.parse().unwrap_or_else(|_| opn(f, O_RDONLY)); // a number: an inherited descriptor
        let at = a.get(2).map_or(false, |h| h == "pclose");
        use std::sync::atomic::{AtomicUsize, Ordering};
        static BEGUN: AtomicUsize = AtomicUsize::new(0);
        static BACK: AtomicUsize = AtomicUsize::new(0);
        let rd = move || {
            let mut b = [0u8; 16];
            BEGUN.fetch_add(1, Ordering::SeqCst);
            let r = unsafe { if at { pread(fd, b.as_mut_ptr(), 16, 0) } else { read(fd, b.as_mut_ptr(), 16) } };
            BACK.fetch_add(1, Ordering::SeqCst);
            r
        };
        let ts: Vec<_> = (0..WORKERS).map(|_| std::thread::spawn(rd)).collect();
        if let Some(how) = a.get(2) {
            let exec = || { use std::os::unix::process::CommandExt; let e = std::process::Command::new("/bin/fpostest").arg("-9").exec(); panic!("exec: {e}"); };
            // The start of a thread can take seconds on a slow disk; from the count to the read it is a few instructions.
            while BEGUN.load(Ordering::SeqCst) < WORKERS { std::thread::sleep(std::time::Duration::from_millis(5)); }
            std::thread::sleep(std::time::Duration::from_millis(300));
            if matches!(how.as_str(), "close" | "pclose") { unsafe { close(fd); } }
            // No byte when a read came back: the caller sees the end of the pipe, or runs out of time.
            if let Some(w) = a.get(3).and_then(|w| w.parse().ok()) {
                if BACK.load(Ordering::SeqCst) == 0 { unsafe { write(w, b"r".as_ptr(), 1); } }
                unsafe { close(w); }
            }
            match how.as_str() {
                "exit" => std::process::exit(7),
                "exec" => exec(),
                "texec" => { let _ = std::thread::spawn(exec).join(); }
                "close" | "pclose" => loop { std::thread::sleep(std::time::Duration::from_secs(60)); },
                _ => {} // wait for the threads; the caller ends the process
            }
        }
        for t in ts { let _ = t.join(); }
        return;
    }
    if a.first().map(|s| s.as_str()) == Some("-9") { std::process::exit(9); }
    if a.first().map(|s| s.as_str()) == Some("-8") { std::process::exit(seal::no_number_busy()); }
    if rest.is_empty() { eprintln!("usage: fpostest [-r file... | -d dir... | -l dir... | -t dir... | -L dir... | -M dir... | -C dir | -c case dir... | dir...]"); std::process::exit(2); }
    if mode == "-c" && !CASES.contains(&a[1].as_str()) { eprintln!("fpostest: no case {}", a[1]); std::process::exit(2); }
    for d in rest {
        if mode == "-b" { bench(d); continue; }
        if mode == "-l" { loop_dev(&mut o, d); loop_file(&mut o, d); loop_part(&mut o, d); loop_race(&mut o, d); continue; }
        if mode == "-T" { trim::online(&mut o, d); continue; }
        if mode == "-t" { trim::fitrim(&mut o, d); trim::mounted(&mut o, d); trim::loop_discard(&mut o, d); continue; }
        if mode == "-L" { loops::all(&mut o, d); continue; }
        if mode == "-C" { card::own(&mut o); continue; }
        if mode == "-M" { loopmnt::all(&mut o, d); continue; }
        for (procs, how) in [(false, "threads"), (true, "procs")] {
            match mode {
                "-r" => any_file(&mut o, d, procs, how),
                "-d" => dir_case(&mut o, d, procs, how),
                _ => {
                    let only = if mode == "-c" { a[1].as_str() } else { "" };
                    let src = format!("{d}/fpos-src");
                    let fd = opn(&src, O_RDWR | O_CREAT | O_TRUNC);
                    let all: Vec<u8> = (0..RECS as u64).flat_map(rec).collect();
                    write_all(fd, &all);
                    unsafe { close(fd); }
                    for c in CASES.iter().filter(|c| only.is_empty() || **c == only) {
                        match *c {
                            "closerace" => if !procs { for wr in [false, true] { for plug in [true, false] { repeated(&mut o, |o| close_race(o, d, wr, plug)); } } },
                            "dupclose" => if !procs {
                                for how in ["dup", "dup2", "fork"] { for pipes in [false, true] { repeated(&mut o, |o| dup::dup_race(o, d, how, pipes)); } }
                                for how in ["std", "procfd"] { repeated(&mut o, |o| dup::dup_race(o, d, how, true)); }
                                repeated(&mut o, |o| dup::recv_race(o, d));
                                for listening in [false, true] { repeated(&mut o, |o| dup::sock_race(o, listening)); }
                            },
                            "closechange" => if !procs { for w in ["ftruncate", "fallocate", "fchmod", "fchown", "futimens", "fsetxattr", "fremovexattr"] { repeated(&mut o, |o| dup::change_race(o, d, w)); } },
                            "bufgone" => if !procs { for wr in [false, true] { map::buffer_goes(&mut o, d, wr); } },
                            "mapswap" => if !procs { map::swaps(&mut o, d); },
                            "mapaccess" => if !procs { map::access(&mut o, d); },
                            "pipename" => if !procs { mode::pipe_names(&mut o); },
                            "openmode" => if !procs { mode::modes(&mut o, d); },
                            "punchmap" => if !procs { map::punch(&mut o, d); map::punch_kill(&mut o, d); },
                            "lockwaits" => if !procs { lockwait::waits(&mut o, d); },
                            "kstore" => if !procs { seal::stores(&mut o); },
                            "tidwords" => if !procs { seal::tid_words(&mut o, d); seal::tid_race(&mut o, d); },
                            "forkstall" => if !procs { stall::fork_stall(&mut o); },
                            "sealwrite" => if !procs { seal::seals(&mut o); },
                            "pipefault" => if !procs { seal::pipe_fault(&mut o); seal::pipe_two_pages(&mut o); seal::pipe_sock(&mut o); seal::pipe_exec(&mut o); },
                            "sealdio" => if !procs { seal::seal_dio(&mut o, d); },
                            "sendwait" => if !procs { sendf::run(&mut o, d); },
                            "sealexec" => if !procs { sealexec::run(&mut o); },
                            "lockrange" => if !procs { lock::ranges(&mut o, d); },
                            "lockclose" => if !procs { lock::posix_close(&mut o, d); },
                            "flockany" => if !procs { lock::any(&mut o, d); },
                            "lockowner" => if !procs { lock::owner(&mut o, d); },
                            "locksignal" => if !procs { lock::signal(&mut o, d); },
                            "lockwait" => if !procs { lock::close_wait(&mut o, d); },
                            "lockrace" => if !procs { for w in ["flock", "ofd", "posix", "fstat", "fgetxattr", "flistxattr"] { repeated(&mut o, |o| lock::close_race(o, d, w)); } },
                            "splicewait" => if !procs { for w in ["out of", "into", "pipe to pipe", "tee"] { repeated(&mut o, |o| dup::splice_wait(o, d, w)); } },
                            "splicekill" => if !procs { sendf::splice_kill(&mut o, d); sendf::splice_fifo(&mut o, d); },
                            "lockdb" => if !procs { lock::database(&mut o, d); },
                            "pipefail" => if !procs { map::pipe_fail(&mut o); },
                            "closevec" => if !procs { for w in ["writev", "readv", "pwritev", "preadv", "sendfile to", "sendfile from"] { repeated(&mut o, |o| close_vec(o, d, w)); } },
                            "closewait" => if !procs { for w in ["write", "read", "writev", "readv", "sendfile to", "sendfile from"] { repeated(&mut o, |o| close_wait(o, d, w)); } },
                            "moved" => if !procs { for (w, n) in [("write", 100), ("write", 100_000), ("writev", 100), ("writev", 20_000), ("pwritev2 dsync", 100), ("pwritev2 dsync", 20_000), ("read", 100)] { repeated(&mut o, |o| moved(o, d, w, n)); } },
                            "setappend" => for w in ["write", "writev"] { repeated(&mut o, |o| set_append(o, d, w, procs, how)); },
                            "killcopy" => if !procs { kill_copy(&mut o, d); },
                            "appendmix" => append_mix(&mut o, d, procs, how),
                            "appendrules" => if !procs { append_rules(&mut o, d); },
                            "seekneg" => if !procs { seek_neg(&mut o, d); },
                            "seek" | "seekread" => seek_case(&mut o, d, c, procs, how),
                            "pread" | "pwrite" | "pwritesync" => at_case(&mut o, d, c, None, procs, how),
                            "getdents" => {
                                let dd = format!("{d}/fpos-dir");
                                let _ = std::fs::remove_dir_all(&dd);
                                std::fs::create_dir(&dd).unwrap();
                                for i in 0..NAMES { std::fs::write(format!("{dd}/name-{i}"), b"").unwrap(); }
                                dir_case(&mut o, &dd, procs, how);
                                let _ = std::fs::remove_dir_all(&dd);
                            }
                            "write" | "writev" | "append" | "appendv" | "appendpv" | "appendsep" => write_case(&mut o, d, c, procs, how),
                            _ => read_case(&mut o, d, c, procs, how),
                        }
                    }
                    let _ = std::fs::remove_file(&src);
                }
            }
        }
    }
    if o.bad == 0 { println!("FPOSTEST: PASS"); } else { println!("FPOSTEST: FAIL {}", o.bad); std::process::exit(1); }
}
