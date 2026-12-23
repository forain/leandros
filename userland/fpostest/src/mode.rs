//! What a descriptor allows follows from how it was opened: every call that reads or changes contents, for every mode.
use super::*;

extern "C" {
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn fallocate(fd: i32, mode: i32, off: i64, len: i64) -> i32;
    fn setgroups(n: usize, g: *const u32) -> i32;
    fn setgid(g: u32) -> i32;
    fn setuid(u: u32) -> i32;
    fn chmod(p: *const std::ffi::c_char, mode: u32) -> i32;
    fn getuid() -> u32;
    fn epoll_create1(flags: i32) -> i32;
    fn mkfifo(p: *const std::ffi::c_char, mode: u32) -> i32;
    fn inotify_init1(flags: i32) -> i32;
    fn inotify_add_watch(fd: i32, p: *const std::ffi::c_char, mask: u32) -> i32;
}
const O_WRONLY: i32 = 1;
/// Needs read and write permission, and allows neither: for ioctl only.
const O_NOACCESS: i32 = 3;
const O_PATH: i32 = 0o10000000;
const EBADF: i32 = 9;
const EACCES: i32 = 13;
const EINVAL: i32 = 22;
const IN_CLOSE_WRITE: u32 = 8;
const IN_CLOSE_NOWRITE: u32 = 0x10;
const O_NONBLOCK: i32 = 0o4000;
const LEN: usize = 8192;

const WRITES: [&str; 10] = ["write", "writev", "pwrite", "pwritev", "pwritev2", "sendfile to", "splice to", "copy_file_range to", "fallocate", "ftruncate"];
const READS: [&str; 7] = ["read", "readv", "pread", "preadv", "sendfile from", "splice from", "copy_file_range from"];

/// The call `what` on `fd`; `other` is a file of LEN bytes open for reading and writing. 0 or the error.
fn call(what: &str, fd: i32, other: i32) -> i32 {
    let mut b = [b'n'; 16];
    let iov = Iov { base: b.as_mut_ptr(), len: b.len() };
    let mut p = [-1i32; 2];
    let (mut a, mut z) = (0i64, 0i64);
    let r = unsafe {
        lseek(other, 0, 0);
        match what {
            "write" => write(fd, b.as_ptr(), b.len()),
            "writev" => writev(fd, &iov, 1),
            "pwrite" => pwrite(fd, b.as_ptr(), b.len(), 0),
            "pwritev" => pwritev(fd, &iov, 1, 0),
            "pwritev2" => syscall(SYS_PWRITEV2, fd as i64, &iov as *const Iov, 1i64, 0i64, 0i64, 0i64) as isize,
            "sendfile to" => sendfile(fd, other, &mut a, 16),
            "copy_file_range to" => syscall(SYS_COPY_FILE_RANGE, other as i64, &mut a as *mut i64, fd as i64, &mut z as *mut i64, 16i64, 0i64) as isize,
            "fallocate" => fallocate(fd, 0, 0, 2 * LEN as i64) as isize,
            "ftruncate" => ftruncate(fd, 100) as isize,
            "read" => read(fd, b.as_mut_ptr(), b.len()),
            "readv" => readv(fd, &iov, 1),
            "pread" => pread(fd, b.as_mut_ptr(), b.len(), 0),
            "preadv" => preadv(fd, &iov, 1, 0),
            "sendfile from" => sendfile(other, fd, &mut a, 16),
            "copy_file_range from" => syscall(SYS_COPY_FILE_RANGE, fd as i64, &mut a as *mut i64, other as i64, &mut z as *mut i64, 16i64, 0i64) as isize,
            _ => {
                assert!(pipe(p.as_mut_ptr()) == 0);
                let r = if what == "splice to" {
                    assert!(write(p[1], b.as_ptr(), b.len()) == 16);
                    splice(p[0], std::ptr::null_mut(), fd, &mut a, 16, 0)
                } else { splice(fd, &mut a, p[1], std::ptr::null_mut(), 16, 0) };
                let e = errno();
                close(p[0]);
                close(p[1]);
                return if r < 0 { e } else if r == 0 { -1 } else { 0 };
            }
        }
    };
    if r < 0 { errno() } else if r == 0 && !matches!(what, "fallocate" | "ftruncate") { -1 } else { 0 }
}

/// O_PATH names a place: ioctl and epoll_ctl are EBADF, poll says POLLNVAL, and select does not wait.
fn path_only(o: &mut Out, dir: &str) {
    const POLLNVAL: u64 = 0x20;
    let (nr_ppoll, nr_pselect, nr_epoll_ctl) = if cfg!(target_arch = "aarch64") { (73, 72, 21) } else { (271, 270, 233) };
    let file = format!("{dir}/fpos-opath");
    fresh(&file, 0o600);
    for p in [file.as_str(), dir, "/dev/null", "/dev/tty"] {
        let fd = opn(p, O_PATH);
        let mut n = 0i32;
        let io = [0x541Bu64, 0x5421, 0x5401].map(|c| if unsafe { ioctl(fd, c, &mut n as *mut i32 as usize) } < 0 { errno() } else { 0 });
        let t = [1i64, 0];
        // struct pollfd: the number, POLLIN | POLLOUT, the answer
        let mut pf = fd as u32 as u64 | 5 << 32;
        let r = unsafe { syscall(nr_ppoll, &mut pf as *mut u64, 1i64, t.as_ptr(), 0i64, 8i64) } as i64;
        let mut set = [0u64; 16];
        set[fd as usize / 64] = 1 << (fd % 64);
        let sel = unsafe { syscall(nr_pselect, fd as i64 + 1, set.as_mut_ptr(), 0i64, 0i64, t.as_ptr(), 0i64) } as i64;
        let ep = unsafe { epoll_create1(0) };
        let ev = [1u32, 0, 0, 0];
        // EPOLL_CTL_ADD, DEL and MOD
        let ctl = [1i64, 2, 3].map(|op| if unsafe { syscall(nr_epoll_ctl, ep as i64, op, fd as i64, ev.as_ptr()) } < 0 { errno() } else { 0 });
        o.say(io == [EBADF; 3] && r == 1 && pf >> 48 == POLLNVAL && sel == 1 && ctl == [EBADF; 3], &format!("O_PATH {p}"), "ioctl and poll",
              format!("ioctl errno {io:?}, poll {r} with {:#x}, select {sel}, epoll_ctl errno {ctl:?}", pf >> 48));
        unsafe { close(ep); close(fd); }
    }
    let _ = std::fs::remove_file(file);
}

/// `pipe:[N]` in /proc/self/fd is the pipe's inode number, both ends have it, and no later pipe does.
pub fn pipe_names(o: &mut Out) {
    let (mut seen, mut twice, mut wrong) = (std::collections::HashSet::new(), 0, 0);
    for _ in 0..500 {
        let mut p = [-1i32; 2];
        assert!(unsafe { pipe(p.as_mut_ptr()) } == 0);
        let ino = p.map(|fd| {
            let file = std::mem::ManuallyDrop::new(unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) });
            let ino = std::os::unix::fs::MetadataExt::ino(&file.metadata().unwrap());
            let link = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();
            if link.to_str() != Some(format!("pipe:[{ino}]").as_str()) { wrong += 1; }
            ino
        });
        if ino[0] != ino[1] { wrong += 1; }
        if !seen.insert(ino[0]) { twice += 1; }
        unsafe { close(p[0]); close(p[1]); }
    }
    o.say(twice == 0 && wrong == 0, "pipe names", "500 pipes", format!("{twice} had the number of an earlier one, {wrong} differ between fstat, readlink and the other end"));
}

fn fresh(p: &str, mode: u32) {
    let _ = std::fs::remove_file(p);
    std::fs::write(p, [b'o'; LEN]).unwrap();
    unsafe { chmod(CString::new(p).unwrap().as_ptr(), mode); }
}
fn try_open(p: &str, fl: i32) -> Result<i32, i32> {
    let fd = unsafe { open(CString::new(p).unwrap().as_ptr(), fl, 0o600) };
    if fd < 0 { Err(errno()) } else { Ok(fd) }
}

/// Every call through a descriptor of `p` opened with `fl` does what the mode allows, and a refused one changes nothing.
fn all_calls(p: &str, other: i32, fl: i32, bad: &mut Vec<String>) {
    let (rd, wr) = match fl & (O_PATH | 3) { O_RDONLY => (true, false), O_WRONLY => (false, true), O_RDWR => (true, true), _ => (false, false) };
    for (list, may) in [(&READS[..], rd), (&WRITES[..], wr)] {
        for w in list {
            let fd = match try_open(p, fl) { Ok(f) => f, Err(e) => { bad.push(format!("open: errno {e}")); return; } };
            let want = if may { 0 } else if *w == "ftruncate" && fl & O_PATH == 0 { EINVAL } else { EBADF };
            let got = call(w, fd, other);
            unsafe { close(fd); }
            if got != want { bad.push(format!("{w}: {got} instead of {want}")); }
        }
    }
    let now = std::fs::read(p).unwrap_or_default();
    if !wr && (now.len() != LEN || now.iter().any(|&c| c != b'o')) { bad.push(format!("the file changed ({} bytes)", now.len())); }
}

pub fn modes(o: &mut Out, dir: &str) {
    path_only(o, dir);
    let (p, q) = (format!("{dir}/fpos-m"), format!("{dir}/fpos-m2"));
    fresh(&q, 0o600);
    let other = opn(&q, O_RDWR);
    for (fl, name) in [(O_RDONLY, "rdonly"), (O_RDONLY | O_CREAT, "rdonly creat"), (O_WRONLY, "wronly"), (O_WRONLY | O_CREAT, "wronly creat"), (O_RDWR, "rdwr"),
        (O_RDWR | O_CREAT, "rdwr creat"), (O_NOACCESS, "mode 3"), (O_NOACCESS | O_CREAT, "mode 3 creat"), (O_PATH, "path")] {
        fresh(&p, 0o600);
        let mut bad = Vec::new();
        all_calls(&p, other, fl, &mut bad);
        o.say(bad.is_empty(), &format!("{dir} openmode {name}"), "threads", bad.join(", "));
    }
    // A descriptor that made its file has the mode it asked for as well.
    let mut bad = Vec::new();
    for (fl, w) in [(O_RDONLY, EBADF), (O_WRONLY, 0), (O_RDWR, 0), (O_NOACCESS, EBADF)] {
        let _ = std::fs::remove_file(&p);
        match try_open(&p, fl | O_CREAT) {
            Ok(fd) => {
                let (got, len) = (call("write", fd, other), std::fs::metadata(&p).map_or(0, |m| m.len()));
                if got != w || (len == 0) != (w != 0) { bad.push(format!("mode {fl}: write {got} instead of {w}, {len} bytes")); }
                unsafe { close(fd); }
            }
            Err(e) => bad.push(format!("mode {fl}: errno {e}")),
        }
    }
    o.say(bad.is_empty(), &format!("{dir} openmode new file"), "threads", bad.join(", "));
    // O_TRUNC empties the file in every mode; with O_PATH it means nothing.
    let mut bad = Vec::new();
    for (fl, want) in [(O_RDONLY, 0), (O_WRONLY, 0), (O_RDWR, 0), (O_NOACCESS, 0), (O_PATH, LEN as u64)] {
        fresh(&p, 0o600);
        match try_open(&p, fl | O_TRUNC) { Ok(fd) => unsafe { close(fd); }, Err(e) => bad.push(format!("mode {fl:o}: errno {e}")) }
        let len = std::fs::metadata(&p).map_or(u64::MAX, |m| m.len());
        if len != want { bad.push(format!("mode {fl:o}: {len} bytes left instead of {want}")); }
    }
    o.say(bad.is_empty(), &format!("{dir} openmode truncate"), "threads", bad.join(", "));
    // Mode 3 is neither end of a FIFO, and closes as a descriptor that did not write.
    let mut bad = Vec::new();
    let _ = std::fs::remove_file(&p);
    if unsafe { mkfifo(CString::new(&p[..]).unwrap().as_ptr(), 0o600) } == 0 {
        match try_open(&p, O_NOACCESS | O_NONBLOCK) { Err(EINVAL) => {} r => bad.push(format!("FIFO: {r:?}")) }
    } else { bad.push(format!("mkfifo: errno {}", errno())); }
    fresh(&p, 0o600);
    unsafe {
        let i = inotify_init1(O_NONBLOCK);
        let w = inotify_add_watch(i, CString::new(&p[..]).unwrap().as_ptr(), IN_CLOSE_WRITE | IN_CLOSE_NOWRITE);
        match try_open(&p, O_NOACCESS) { Ok(fd) => { close(fd); } Err(e) => bad.push(format!("open: errno {e}")) }
        let mut ev = [0u8; 256];
        let n = read(i, ev.as_mut_ptr(), ev.len());
        let mask = u32::from_ne_bytes(ev[4..8].try_into().unwrap());
        if w < 0 || n < 16 || mask != IN_CLOSE_NOWRITE { bad.push(format!("close event {mask:#x} (watch {w}, read {n})")); }
        close(i);
    }
    o.say(bad.is_empty(), &format!("{dir} openmode mode 3 elsewhere"), "threads", bad.join(", "));
    unsafe { close(other); }
    if unsafe { getuid() } == 0 { unprivileged(o, dir); }
    for f in [p, q] { let _ = std::fs::remove_file(f); }
}

/// The permission each mode needs, for uid 1000: root's files of several permissions, and its own.
fn unprivileged(o: &mut Out, dir: &str) {
    let name = |m: u32| format!("{dir}/fpos-u{m:o}");
    for m in [0o444, 0o622, 0o600, 0o666] { fresh(&name(m), m); }
    let own = format!("{dir}/fpos-ud");
    let _ = std::fs::remove_dir_all(&own);
    std::fs::create_dir(&own).unwrap();
    unsafe { chmod(CString::new(&own[..]).unwrap().as_ptr(), 0o777); }
    let pid = unsafe { fork() };
    if pid == 0 {
        let mut bad = Vec::new();
        unsafe { if setgroups(0, std::ptr::null()) != 0 || setgid(1000) != 0 || setuid(1000) != 0 { _exit(100); } }
        for (m, rd, wr) in [(0o444, true, false), (0o622, false, true), (0o600, false, false), (0o666, true, true)] {
            for (fl, may) in [(O_RDONLY, rd), (O_RDONLY | O_CREAT, rd), (O_WRONLY, wr), (O_WRONLY | O_CREAT, wr), (O_RDWR, rd && wr), (O_NOACCESS, rd && wr),
                (O_NOACCESS | O_CREAT, rd && wr), (O_RDONLY | O_TRUNC, false)] {
                if fl & O_TRUNC != 0 && wr { continue; } // it would empty the file
                match try_open(&name(m), fl) {
                    Ok(fd) => {
                        if !may { bad.push(format!("{m:o} opened with {fl:o}")); }
                        let want = if matches!(fl & 3, O_WRONLY | O_RDWR) { 0 } else { EBADF };
                        let w = unsafe { if write(fd, b"o".as_ptr(), 1) == 1 { 0 } else { errno() } };
                        if w != want { bad.push(format!("{m:o} opened with {fl:o}: write {w} instead of {want}")); }
                        unsafe { close(fd); }
                    }
                    Err(e) => if may || e != EACCES { bad.push(format!("{m:o} opened with {fl:o}: errno {e}")); },
                }
            }
        }
        let mine = format!("{own}/f");
        fresh(&mine, 0o600);
        fresh(&format!("{own}/g"), 0o600);
        let other = opn(&format!("{own}/g"), O_RDWR);
        for fl in [O_RDONLY, O_RDWR | O_CREAT, O_WRONLY] { all_calls(&mine, other, fl, &mut bad); fresh(&mine, 0o600); }
        if !bad.is_empty() { eprintln!("uid 1000: {}", bad.join(", ")); }
        unsafe { _exit(bad.len().min(99) as i32) }
    }
    let mut st = -1;
    unsafe { waitpid(pid, &mut st, 0); }
    let kept = std::fs::read(name(0o444)).map_or(false, |b| b.len() == LEN && b.iter().all(|&c| c == b'o'));
    o.say(st == 0 && kept, &format!("{dir} openmode uid 1000"), "procs", format!("status {st:#x}, read-only file {}", if kept { "unchanged" } else { "changed" }));
    for m in [0o444, 0o622, 0o600, 0o666] { let _ = std::fs::remove_file(name(m)); }
    let _ = std::fs::remove_dir_all(&own);
}
