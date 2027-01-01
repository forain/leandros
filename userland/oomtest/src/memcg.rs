//! `oomtest memcg` (runtests suite `memcg`, booted with memcg=1): memory.max of a cgroup v2 hierarchy. Every expected value is
//! Linux behaviour: memory.current follows what the processes touch, the limit ends a process of the cgroup and nobody else,
//! page cache makes room before anybody is ended, the limit of a parent counts for its children, a moved process leaves its charge behind, memory.oom.group ends all.

use crate::{errno, fork, kmem, mmap, munmap, reap, signaled, _exit};
use std::fs;

const ROOT: &str = "/sys/fs/cgroup";
const MIB: usize = 1 << 20;

fn put(f: &str, v: &str) -> Result<(), String> { fs::write(f, v).map_err(|e| format!("write {v:?} to {f}: {e}")) }
fn num(f: &str) -> i64 { fs::read_to_string(f).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(-1) }
fn event(cg: &str, name: &str) -> i64 {
    fs::read_to_string(format!("{cg}/memory.events")).unwrap_or_default().lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.trim().parse().ok()).unwrap_or(-1)
}

fn stat(cg: &str, name: &str) -> i64 {
    fs::read_to_string(format!("{cg}/memory.stat")).unwrap_or_default().lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.trim().parse().ok()).unwrap_or(-1)
}

fn touch(mib: usize) -> *mut u8 { touch_as(mib, 0x22) }
fn touch_as(mib: usize, flags: i32) -> *mut u8 {
    let p = unsafe { mmap(std::ptr::null_mut(), mib * MIB, 3, flags, -1, 0) };
    if p as isize == -1 { unsafe { _exit(20) } }
    for o in (0..mib * MIB).step_by(4096) { unsafe { p.add(o).write_volatile(1); } }
    p
}

/// A cgroup directory, removed at the end of the test (its processes have ended by then).
struct Cg(String);
impl Cg {
    fn new(parent: &str, name: &str) -> Result<Cg, String> {
        put(&format!("{parent}/cgroup.subtree_control"), "+memory")?;
        let d = format!("{parent}/{name}");
        let _ = fs::remove_dir(&d);
        fs::create_dir(&d).map_err(|e| format!("mkdir {d}: {e}"))?;
        Ok(Cg(d))
    }
    fn f(&self, n: &str) -> String { format!("{}/{n}", self.0) }
    fn current(&self) -> i64 { num(&self.f("memory.current")) }
    /// `name` of memory.stat in bytes, -1 without it.
    fn stat(&self, name: &str) -> i64 { stat(&self.0, name) }
    /// memory.current without the page cache: what a program read from disk (its own code too) stays charged after its end.
    fn held(&self) -> i64 { self.current() - (self.stat("file") - self.stat("shmem")) }
    /// Run `f` in a child that is a member of this cgroup; its exit code is what `f` returns.
    fn child(&self, f: impl FnOnce() -> i32) -> i32 {
        let pid = unsafe { fork() };
        if pid == 0 {
            if put(&self.f("cgroup.procs"), "0").is_err() { unsafe { _exit(21) } }
            let r = f();
            unsafe { _exit(r) }
        }
        pid
    }
    /// [`held`](Self::held) once it is at most `most` bytes, or after two seconds.
    fn settled(&self, most: i64) -> i64 {
        for _ in 0..200 { if self.held() <= most { break; } std::thread::sleep(std::time::Duration::from_millis(10)); }
        self.held()
    }
}
impl Drop for Cg {
    fn drop(&mut self) {
        for _ in 0..200 { if fs::remove_dir(&self.0).is_ok() { break; } std::thread::sleep(std::time::Duration::from_millis(10)); }
    }
}

fn want(ok: bool, what: impl FnOnce() -> String) -> Result<(), String> { if ok { Ok(()) } else { Err(what()) } }
const M: i64 = MIB as i64;

fn counts() -> Result<(), String> {
    let g = Cg::new(ROOT, "oomt1")?;
    let me = g.f("memory.current");
    let st = reap(g.child(|| {
        let base = num(&me);
        let p = touch(16);
        let full = num(&me);
        unsafe { munmap(p, 16 * MIB); }
        let after = num(&me);
        if full - base < 16 * M || full - base > 18 * M { return 1; }
        if after - base > M { return 2; }
        0
    }));
    want(st == 0, || format!("status {st:#x} (1: 16 MiB touched are not in memory.current, 2: they stay after munmap)"))?;
    want(num(&g.f("memory.peak")) >= 16 * M, || "memory.peak below what was touched".into())?;
    let left = g.settled(0);
    want(left == 0, || format!("{left} bytes charged after the last process ended"))
}

fn limit_kills() -> Result<(), String> {
    let g = Cg::new(ROOT, "oomt2")?;
    put(&g.f("memory.max"), "32M")?;
    want(num(&g.f("memory.max")) == 32 * M, || "memory.max does not read back".into())?;
    let kills = |k: &crate::Kmem| k.ctr.get("oom_kills").copied().unwrap_or(0);
    let global = kills(&kmem());
    let st = reap(g.child(|| { touch(24); 0 }));
    want(st == 0, || format!("24 MiB under a limit of 32 MiB: status {st:#x}"))?;
    let st = reap(g.child(|| { touch(64); 0 }));
    want(signaled(st) == Some(9), || format!("64 MiB under a limit of 32 MiB: status {st:#x}, wanted SIGKILL"))?;
    // The same through the kernel: read(2) into memory that was never touched.
    let st = reap(g.child(|| {
        let p = unsafe { mmap(std::ptr::null_mut(), 64 * MIB, 3, 0x22, -1, 0) };
        let buf = unsafe { std::slice::from_raw_parts_mut(p, 64 * MIB) };
        use std::io::Read;
        let _ = fs::File::open("/dev/zero").and_then(|mut f| f.read_exact(buf));
        0
    }));
    want(signaled(st) == Some(9), || format!("read of 64 MiB from /dev/zero: status {st:#x}, wanted SIGKILL"))?;
    let (max, oom, killed) = (event(&g.0, "max"), event(&g.0, "oom"), event(&g.0, "oom_kill"));
    want(max >= 2 && oom >= 2 && killed == 2, || format!("memory.events max {max} oom {oom} oom_kill {killed}, wanted oom_kill 2"))?;
    let now = kills(&kmem());
    want(now == global, || format!("{} kills for the whole machine", now - global))?;
    want(num(&g.f("memory.peak")) <= 34 * M, || format!("memory.peak {} above the limit", num(&g.f("memory.peak"))))
}

fn parent_limit() -> Result<(), String> {
    let p = Cg::new(ROOT, "oomt3")?;
    put(&p.f("memory.max"), "32M")?;
    let c = Cg::new(&p.0, "sub")?;
    want(fs::read_to_string(c.f("memory.max")).unwrap_or_default().trim() == "max", || "memory.max of a new cgroup".into())?;
    let st = reap(c.child(|| { touch(64); 0 }));
    want(signaled(st) == Some(9), || format!("limit of the parent: status {st:#x}, wanted SIGKILL"))?;
    want(event(&p.0, "oom") >= 1 && event(&c.0, "oom_kill") == 1, || "events: the parent met its limit, the child lost a process".into())
}

fn moved() -> Result<(), String> {
    let g = Cg::new(ROOT, "oomt4")?;
    let cur = g.f("memory.current");
    let st = reap(g.child(|| {
        touch(8);
        if put(&format!("{ROOT}/cgroup.procs"), "0").is_err() { return 1; }
        if num(&cur) < 8 * M { return 2; }
        // New memory belongs to the cgroup the process is in now.
        let was = num(&cur);
        touch(8);
        if num(&cur) > was + M { 3 } else { 0 }
    }));
    want(st == 0, || format!("status {st:#x} (2: the charge left with the process, 3: new pages still charged)"))?;
    let left = g.settled(0);
    want(left == 0, || format!("{left} bytes charged after exit"))
}

fn group() -> Result<(), String> {
    let g = Cg::new(ROOT, "oomt5")?;
    put(&g.f("memory.max"), "32M")?;
    put(&g.f("memory.oom.group"), "1")?;
    let idle = g.child(|| loop { std::thread::sleep(std::time::Duration::from_secs(1)); });
    let st = reap(g.child(|| { touch(64); 0 }));
    want(signaled(st) == Some(9), || format!("the large process: status {st:#x}"))?;
    let st = reap(idle);
    want(signaled(st) == Some(9), || format!("the other process of the group: status {st:#x}"))
}

/// The pages of a memfd are `shmem` in memory.stat and in `Shmem:` of /proc/meminfo.
fn memfd_counts() -> Result<(), String> {
    extern "C" { fn memfd_create(n: *const std::ffi::c_char, fl: u32) -> i32; }
    let g = Cg::new(ROOT, "oomt9m")?;
    let d = g.0.clone();
    let st = reap(g.child(|| {
        use std::io::Write;
        let shmem = || fs::read_to_string("/proc/meminfo").unwrap_or_default().lines()
            .find_map(|l| l.strip_prefix("Shmem:")?.split_whitespace().next()?.parse::<i64>().ok()).unwrap_or(-1) * 1024;
        let was = shmem();
        // SAFETY: a new descriptor that only this File owns.
        let mut f: fs::File = unsafe { std::os::fd::FromRawFd::from_raw_fd(memfd_create(c"memcg".as_ptr(), 0)) };
        if f.write_all(&vec![1u8; 8 * M as usize]).is_err() { return 1; }
        if stat(&d, "shmem") < 8 * M { return 2; }
        if stat(&d, "file") < stat(&d, "shmem") { return 3; }
        // Others may free a little meanwhile.
        if shmem() - was < 7 * M { return 4; }
        0
    }));
    want(st == 0, || format!("status {st:#x} (1: no memfd of 8 MiB, 2: it is not in `shmem`, 3: not in `file`, 4: not in Shmem: of meminfo)"))?;
    let left = g.settled(0);
    want(left == 0, || format!("{left} bytes charged after exit"))
}

/// Shared anonymous memory counts, as `shmem`, and meets the limit.
fn shared_counts() -> Result<(), String> {
    let g = Cg::new(ROOT, "oomt8")?;
    let d = g.0.clone();
    let st = reap(g.child(|| {
        touch_as(8, 0x21);
        if stat(&d, "shmem") < 8 * M { return 1; }
        if stat(&d, "file") < stat(&d, "shmem") { return 2; }
        0
    }));
    want(st == 0, || format!("status {st:#x} (1: 8 MiB of shared memory are not in memory.stat, 2: `file` without the shared memory)"))?;
    let left = g.settled(0);
    want(left == 0, || format!("{left} bytes charged after exit"))?;
    put(&g.f("memory.max"), "32M")?;
    let st = reap(g.child(|| { touch_as(64, 0x21); 0 }));
    want(signaled(st) == Some(9), || format!("64 MiB shared under a limit of 32 MiB: status {st:#x}, wanted SIGKILL"))
}

/// Page tables count: one page in each of many ranges of 2 MiB costs as much again in tables.
fn tables_count() -> Result<(), String> {
    let g = Cg::new(ROOT, "oomt10")?;
    let d = g.0.clone();
    // One touched page in every 2 MiB of `n` such ranges.
    let sparse = |n: usize| {
        let p = unsafe { mmap(std::ptr::null_mut(), n << 21, 3, 0x4022, -1, 0) }; // MAP_NORESERVE
        if p as isize == -1 { unsafe { _exit(20) } }
        for i in 0..n { unsafe { p.add(i << 21).write_volatile(1); } }
        p
    };
    let st = reap(g.child(|| {
        let was = stat(&d, "pagetables");
        if was < 0 { return 1; }
        let p = sparse(1024);
        if stat(&d, "pagetables") - was < 4 * M - (64 << 10) { return 2; }
        unsafe { munmap(p, 1024 << 21); }
        if stat(&d, "pagetables") - was > M { return 3; }
        0
    }));
    want(st == 0, || format!("status {st:#x} (1: no pagetables in memory.stat, 2: the tables of 1024 ranges are not in it, 3: they stay after munmap)"))?;
    let left = g.settled(0);
    want(left == 0, || format!("{left} bytes charged after exit"))?;
    // 12 MiB of pages and 12 MiB of tables.
    put(&g.f("memory.max"), "18M")?;
    let st = reap(g.child(|| { sparse(3072); 0 }));
    want(signaled(st) == Some(9), || format!("page tables over the limit: status {st:#x}, wanted SIGKILL"))
}

/// A UDP socket on a port of the kernel's choice, which gives it its buffers; -1 without.
pub fn udp_socket() -> i32 { udp_socket_at([127, 0, 0, 1]) }
fn udp_socket_at(ip: [u8; 4]) -> i32 {
    extern "C" { fn socket(d: i32, t: i32, p: i32) -> i32; fn bind(fd: i32, a: *const u8, n: u32) -> i32; }
    let at = [2u8, 0, 0, 0, ip[0], ip[1], ip[2], ip[3], 0, 0, 0, 0, 0, 0, 0, 0];
    unsafe {
        let fd = socket(2, 2, 0);
        if fd >= 0 && bind(fd, at.as_ptr(), 16) != 0 { let e = errno(); crate::close(fd); *crate::__errno_location() = e; return -1; }
        fd
    }
}

/// The buffers of sockets count, as `sock`, until the socket is closed, and meet the limit.
fn sockets_count() -> Result<(), String> {
    use std::io::Write;
    let g = Cg::new(ROOT, "oomt12")?;
    let d = g.0.clone();
    let st = reap(g.child(|| {
        if stat(&d, "sock") != 0 { return 1; }
        let fds: Vec<i32> = (0..8).map(|_| udp_socket()).collect();
        if fds.iter().any(|&f| f < 0) { return 2; }
        // The least that a socket gets is 64 KiB each way.
        if stat(&d, "sock") < 8 * (128 << 10) { return 3; }
        for f in fds { unsafe { crate::close(f); } }
        if stat(&d, "sock") != 0 { return 4; }
        let Ok((mut a, b)) = std::os::unix::net::UnixStream::pair() else { return 5 };
        if a.write_all(&[1u8; 60000]).is_err() || stat(&d, "sock") < 60000 { return 6; }
        drop((a, b));
        if stat(&d, "sock") != 0 { return 7; }
        // What waits for a closed end goes with it, although the other end stays.
        let Ok((mut a, b)) = std::os::unix::net::UnixStream::pair() else { return 5 };
        if a.write_all(&[1u8; 60000]).is_err() { return 6; }
        drop(b);
        if stat(&d, "sock") != 0 { 8 } else { 0 }
    }));
    want(st == 0, || format!("status {st:#x} (1: `sock` is missing or not 0, 2: no socket, 3: UDP buffers are not in it, 4: they stay after close, 5 to 7: the same for a pair of AF_UNIX sockets, 8: they stay while the other end is open)"))?;
    put(&g.f("memory.max"), "16M")?;
    let st = reap(g.child(|| { unsafe { crate::alarm(60) }; for _ in 0..400 { if udp_socket() < 0 { return errno(); } } 0 }));
    want(signaled(st) == Some(9), || format!("400 sockets under a limit of 16 MiB: status {st:#x}, wanted SIGKILL (0xe: it hung, 0: no limit, 0xNN00: refused with errno 0xNN)"))?;
    let peak = num(&g.f("memory.peak"));
    want(peak <= 18 * M, || format!("memory.peak {peak} above the limit"))?;
    let left = g.settled(0);
    want(left == 0, || format!("{left} bytes charged after the end"))
}

/// memory.max of `dir`: what it holds now and `slack` bytes.
fn close_in(dir: &str, slack: i64) -> bool {
    let now = num(&format!("{dir}/memory.current"));
    now >= 0 && put(&format!("{dir}/memory.max"), &(now + slack).to_string()).is_ok()
}

/// A listener of a cgroup that is full of page cache still gets connections: the cache goes for their sockets.
fn listener_at_limit() -> Result<(), String> {
    const FILE: &str = "/root/oommemcgl.bin";
    let g = Cg::new(ROOT, "oomt14")?;
    let (mut port, mut go) = ([0i32; 2], [0i32; 2]);
    if unsafe { crate::pipe(port.as_mut_ptr()) != 0 || crate::pipe(go.as_mut_ptr()) != 0 } { return Err(format!("pipe: errno {}", errno())); }
    let pid = g.child(|| {
        use std::io::Read;
        unsafe { crate::close(go[1]); crate::alarm(120); }
        let mut buf = vec![5u8; MIB];
        if fs::write(FILE, vec![5u8; 16 * MIB]).is_err() { return 1; }
        let Ok(mut f) = fs::File::open(FILE) else { return 1 };
        if f.sync_all().is_err() { return 1; }
        // Reading the file is what brings it into the page cache.
        for _ in 0..16 { if f.read_exact(&mut buf).is_err() { return 1; } }
        let Ok(l) = std::net::TcpListener::bind("127.0.0.1:0") else { return 2 };
        let p = l.local_addr().map_or(0, |a| a.port()).to_ne_bytes();
        let mut b = 0u8;
        unsafe { if crate::write(port[1], p.as_ptr(), 2) != 2 { return 3; } crate::read(go[0], &mut b, 1); }
        0
    });
    unsafe { crate::close(port[1]); crate::close(go[0]); }
    let mut p = [0u8; 2];
    let told = unsafe { crate::read(port[0], p.as_mut_ptr(), 2) } == 2;
    let cache = g.stat("file");
    let full = told && close_in(&g.0, 64 << 10);
    let at = std::net::SocketAddr::from(([127, 0, 0, 1], u16::from_ne_bytes(p)));
    let mut open = Vec::new();
    let mut err = String::new();
    while full && open.len() < 8 {
        match std::net::TcpStream::connect_timeout(&at, std::time::Duration::from_secs(10)) { Ok(s) => open.push(s), Err(e) => { err = e.to_string(); break } }
    }
    let killed = event(&g.0, "oom_kill");
    unsafe { crate::close(go[1]); crate::close(port[0]); }
    let st = reap(pid);
    let _ = fs::remove_file(FILE);
    want(st == 0 && full, || format!("status {st:#x} (1: no file, 2: no listener)"))?;
    want(cache >= 8 * M, || format!("only {cache} bytes of page cache"))?;
    want(open.len() == 8 && killed == 0, || format!("{} of 8 connections to a listener at the limit ({err}), oom_kill {killed}", open.len()))
}

/// AF_UNIX pairs at the limit: a buffer with data stops growing and poll says so, and empty ones do not pass the limit.
fn unix_at_limit() -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    let g = Cg::new(ROOT, "oomt15")?;
    let d = g.0.clone();
    let pair = || std::os::unix::net::UnixStream::pair().ok().filter(|(a, b)| a.set_nonblocking(true).is_ok() && b.set_nonblocking(true).is_ok());
    let fill = |mut a: &std::os::unix::net::UnixStream, buf: &[u8]| { let mut n = 0; while let Ok(k) = a.write(buf) { if k == 0 { break; } n += k; } n };
    let writable = |a: &std::os::unix::net::UnixStream| {
        #[repr(C)]
        struct P(i32, i16, i16);
        let mut p = P(a.as_raw_fd(), 4, 0);
        unsafe { crate::poll((&mut p as *mut P).cast(), 1, 0) == 1 && p.2 & 4 != 0 }
    };
    let st = reap(g.child(|| {
        unsafe { crate::alarm(60) };
        let mut buf = vec![1u8; 64 << 10];
        let Some((a, mut b)) = pair() else { return 1 };
        let mut most = 0;
        // Once without a limit: everything this program touches is there afterwards.
        for round in 0..2 {
            if !close_in(&d, if round == 0 { 64 * M } else { 48 << 10 }) { return 2; }
            if !writable(&a) { return 3; }
            let n = fill(&a, &buf);
            if round == 0 { most = n; } else if n == 0 || n >= most { return 4; }
            if writable(&a) { return 5; }
            if b.read(&mut buf[..8192]).unwrap_or(0) == 0 || !writable(&a) { return 6; }
            if fill(&a, &buf) == 0 { return 7; }
            while b.read(&mut buf).unwrap_or(0) != 0 {}
        }
        0
    }));
    want(st == 0, || format!("status {st:#x} (3: an empty pair is not writable, 4: the limit does not stop the buffer, or nothing went in, 5: writable although a write fails with EAGAIN, 6, 7: not writable after a read)"))?;
    let g = Cg::new(ROOT, "oomt16")?;
    put(&g.f("memory.max"), "16M")?;
    let st = reap(g.child(|| {
        unsafe { crate::alarm(60) };
        let buf = vec![1u8; 200_000];
        let mut open = Vec::new();
        for _ in 0..300 { let Some(p) = pair() else { return 1 }; if fill(&p.0, &buf) == 0 { return 2; } open.push(p); }
        0
    }));
    want(signaled(st) == Some(9), || format!("300 pairs with 200 kB each under a limit of 16 MiB: status {st:#x}, wanted SIGKILL (0: no limit, 0xe: it hung)"))?;
    let peak = num(&g.f("memory.peak"));
    want(peak <= 18 * M, || format!("memory.peak {peak} above the limit"))
}

/// A UDP server on every address, bound with room for its first socket only: nobody ends for the others.
fn udp_server_at_limit() -> Result<(), String> {
    let g = Cg::new(ROOT, "oomt17")?;
    let d = g.0.clone();
    let st = reap(g.child(|| {
        // Where the first socket takes all depends on how the buffers are halved: one of these leaves too little for the next.
        for slack in std::iter::once(64 * M).chain((240 << 10..=640 << 10).step_by(16 << 10)) {
            if !close_in(&d, slack) { return 1; }
            let fd = udp_socket_at([0; 4]);
            if fd < 0 { return 2; }
            unsafe { crate::close(fd); }
        }
        0
    }));
    let killed = event(&g.0, "oom_kill");
    want(st == 0 && killed == 0, || format!("status {st:#x} (2: bind failed), oom_kill {killed}"))
}

/// A removed cgroup whose pipe is still open elsewhere is counted, and its number with it.
fn dying_counted() -> Result<(), String> {
    let p = Cg::new(ROOT, "oomt18")?;
    let c = Cg::new(&p.0, "sub")?;
    let (mut ready, mut go) = ([0i32; 2], [0i32; 2]);
    if unsafe { crate::pipe(ready.as_mut_ptr()) != 0 || crate::pipe(go.as_mut_ptr()) != 0 } { return Err(format!("pipe: errno {}", errno())); }
    let pid = c.child(|| {
        let (mut own, mut b) = ([0i32; 2], 0u8);
        unsafe { crate::close(go[1]); if crate::pipe(own.as_mut_ptr()) != 0 { return 1; } }
        if put(&format!("{ROOT}/cgroup.procs"), "0").is_err() { return 2; }
        unsafe { crate::write(ready[1], &b, 1); crate::read(go[0], &mut b, 1); }
        0
    });
    unsafe { crate::close(ready[1]); crate::close(go[0]); }
    let mut b = 0u8;
    let up = unsafe { crate::read(ready[0], &mut b, 1) } == 1;
    let dying = || fs::read_to_string(p.f("cgroup.stat")).unwrap_or_default().lines().find_map(|l| l.strip_prefix("nr_dying_descendants ")?.parse::<i64>().ok()).unwrap_or(-1);
    let d = c.0.clone();
    let gone = fs::remove_dir(&d);
    let n = dying();
    let capped = put(&p.f("cgroup.max.descendants"), "1").is_ok();
    let second = fs::create_dir(&d);
    unsafe { crate::close(go[1]); crate::close(ready[0]); }
    let st = reap(pid);
    want(up && st == 0 && capped, || format!("status {st:#x} (1: no pipe, 2: it could not leave)"))?;
    want(gone.is_ok() && n == 1, || format!("rmdir {gone:?}, nr_dying_descendants {n}, wanted 1"))?;
    want(second.is_err(), || "mkdir past cgroup.max.descendants".into())?;
    for _ in 0..200 { if dying() == 0 { break; } std::thread::sleep(std::time::Duration::from_millis(10)); }
    want(dying() == 0, || format!("nr_dying_descendants {} after the pipe was closed", dying()))?;
    fs::create_dir(&d).map_err(|e| format!("mkdir after the pipe was closed: {e}"))
}

/// `n` threads that wait until they are told to end; None: one could not be made.
fn waiting_threads(n: usize, go: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> Option<Vec<std::thread::JoinHandle<()>>> {
    (0..n).map(|_| {
        let go = go.clone();
        std::thread::Builder::new().stack_size(64 << 10).spawn(move || while !go.load(std::sync::atomic::Ordering::Acquire) { std::thread::sleep(std::time::Duration::from_millis(5)); }).ok()
    }).collect()
}

/// The kernel stacks of threads and the buffers of pipes count, and meet the limit.
fn kernel_memory_counts() -> Result<(), String> {
    let g = Cg::new(ROOT, "oomt13")?;
    let d = g.0.clone();
    let st = reap(g.child(|| {
        let was = stat(&d, "kernel_stack");
        if was < 0 { return 1; }
        let go = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let Some(t) = waiting_threads(64, &go) else { return 2 };
        if stat(&d, "kernel_stack") - was < 8 * M { return 3; }
        go.store(true, std::sync::atomic::Ordering::Release);
        for t in t { let _ = t.join(); }
        // A stack goes a moment after its thread.
        for _ in 0..200 { if stat(&d, "kernel_stack") <= was { break; } std::thread::sleep(std::time::Duration::from_millis(10)); }
        if stat(&d, "kernel_stack") > was { return 4; }
        let was = stat(&d, "kernel");
        let mut fds = [[0i32; 2]; 256];
        for f in fds.iter_mut() { if unsafe { crate::pipe(f.as_mut_ptr()) } != 0 { return 5; } }
        let with = stat(&d, "kernel");
        if with - was < 4 * M { return 6; }
        for f in fds { unsafe { crate::close(f[0]); crate::close(f[1]); } }
        if with - stat(&d, "kernel") < 4 * M { 7 } else { 0 }
    }));
    want(st == 0, || format!("status {st:#x} (1: no kernel_stack in memory.stat, 2: no thread, 3: the stacks of 64 threads are not in it, 4: they stay, 5: no pipe, 6: 256 pipes are not in `kernel`, 7: they stay)"))?;
    put(&g.f("memory.max"), "16M")?;
    let st = reap(g.child(|| {
        unsafe { crate::alarm(60) };
        let go = Default::default();
        if waiting_threads(300, &go).is_none() { 1 } else { 0 }
    }));
    want(signaled(st) == Some(9), || format!("300 threads under a limit of 16 MiB: status {st:#x}, wanted SIGKILL (0xe: it hung, 0: no limit, 0x100: refused)"))?;
    let left = g.settled(0);
    want(left == 0, || format!("{left} bytes charged after the end"))
}

/// Whatever the last thing is that finds no room, a page or the page table for it: the process ends, it does not fault for ever.
fn table_at_limit() -> Result<(), String> {
    let g = Cg::new(ROOT, "oomt11")?;
    for k in 0..70 {
        put(&g.f("memory.max"), &(4 * MIB + k * 4096).to_string())?;
        let st = reap(g.child(|| { unsafe { crate::alarm(20) }; touch(8); 0 }));
        want(signaled(st) == Some(9), || format!("8 MiB under a limit of 4 MiB and {k} pages: status {st:#x}, wanted SIGKILL (0xe: it hung)"))?;
    }
    Ok(())
}

/// clone(flags) without a stack of its own, with `word` as the place of the number the flags ask for.
fn raw_clone(flags: i64, word: *mut u32) -> i32 {
    // Argument order: x86_64 has the child's word fourth, aarch64 fifth.
    unsafe { crate::syscall(if cfg!(target_arch = "x86_64") { 56 } else { 220 }, flags, 0usize, word, word, word) as i32 }
}

/// Untouched memory: a page of it needs a table too.
fn untouched() -> *mut u8 {
    let p = unsafe { mmap(std::ptr::null_mut(), 4 * MIB, 3, 0x22, -1, 0) };
    if p as isize == -1 { unsafe { _exit(20) } }
    ((p as usize).next_multiple_of(2 * MIB)) as *mut u8
}

/// A fork at the limit takes page cache away, like every other use of memory, and does not fail. The room left is moved page by page
/// past each step of the fork: the root of the copy, its tables, the page of the child's tid word.
fn fork_in_cache() -> Result<(), String> {
    const FILE: &str = "/root/oommemcgf.bin";
    const TABLES: usize = 96;
    let g = Cg::new(ROOT, "oomt12")?;
    let (max, d) = (g.f("memory.max"), g.0.clone());
    put(&max, "24M")?;
    let st = reap(g.child(|| {
        use std::io::{Read, Seek, Write};
        let mut buf = vec![7u8; MIB];
        let Ok(mut f) = fs::File::create(FILE) else { return 1 };
        for _ in 0..32 { if f.write_all(&buf).is_err() { return 2; } }
        if f.sync_all().is_err() { return 3; }
        drop(f);
        let Ok(mut f) = fs::File::open(FILE) else { return 4 };
        // One page in each of many tables: the copy needs as many.
        let p = unsafe { mmap(std::ptr::null_mut(), TABLES * 2 * MIB, 3, 0x22, -1, 0) };
        if p as isize == -1 { return 5; }
        for i in 0..TABLES { unsafe { p.add(i * 2 * MIB).write_volatile(1); } }
        for k in 0..64usize {
            if put(&max, &(24 * MIB + k * 4096).to_string()).is_err() { return 6; }
            // Fill what is free with cache again: the file is larger than the limit, so what is read next is not there.
            if (k % 8 == 1 || k == 0) && f.rewind().is_err() { return 7; }
            for _ in 0..if k == 0 { 32 } else { 4 } { if f.read_exact(&mut buf).is_err() { return 8; } }
            if stat(&d, "file") < M { return 9; }
            let word = untouched() as *mut u32;
            const CHILD_SETTID: i64 = 0x0100_0000;
            let pid = raw_clone(CHILD_SETTID | 17, word);
            if pid == 0 { unsafe {
                let me = crate::syscall(if cfg!(target_arch = "x86_64") { 39 } else { 172 }) as u32;
                _exit(if word.read_volatile() == me { 0 } else { 1 })
            } }
            if pid < 0 { println!("memcg_fork_cache: {k} pages more: errno {}", errno()); return 10; }
            let st = reap(pid);
            if st != 0 { println!("memcg_fork_cache: {k} pages more: child {st:#x}"); return 11; }
        }
        0
    }));
    let _ = fs::remove_file(FILE);
    let killed = event(&g.0, "oom_kill");
    want(st == 0 && killed == 0, || format!("forks in a cgroup full of page cache: status {st:#x} (9: no page cache, 10: a fork failed, 11: its child has no tid word), oom_kill {killed}"))
}

/// Run `f` in a child that is a member of `g` and may not be ended. When it has written a byte to its pipe, the limit is put to what
/// the cgroup has, and it gets a byte back.
fn squeezed(g: &Cg, f: impl FnOnce(&dyn Fn()) -> i32) -> Result<i32, String> {
    let (mut a, mut b) = ([0i32; 2], [0i32; 2]);
    if unsafe { crate::pipe(a.as_mut_ptr()) != 0 || crate::pipe(b.as_mut_ptr()) != 0 } { return Err(format!("pipe: errno {}", errno())); }
    let pid = g.child(|| {
        if put("/proc/self/oom_score_adj", "-1000").is_err() { return 22; }
        unsafe { crate::alarm(30); crate::close(a[0]); crate::close(b[1]); }
        f(&|| unsafe {
            let mut c = 1u8;
            if crate::write(a[1], &c, 1) != 1 || crate::read(b[0], &mut c, 1) != 1 { _exit(23) }
        })
    });
    let mut c = 0u8;
    unsafe { crate::close(a[1]); crate::close(b[0]); }
    let ready = unsafe { crate::read(a[0], &mut c, 1) } == 1;
    let set = if ready { put(&g.f("memory.max"), &g.current().to_string()) } else { Ok(()) };
    unsafe { crate::write(b[1], &c, 1); crate::close(a[0]); crate::close(b[1]); }
    let st = reap(pid);
    let _ = put(&g.f("memory.max"), "max");
    set.map(|()| st)
}

/// No room and nobody to end: clone says ENOMEM, not that the address of the pidfd is bad.
fn pidfd_at_limit() -> Result<(), String> {
    const PIDFD: i64 = 0x1000;
    let mut last = 0;
    for _ in 0..8 {
        let g = Cg::new(ROOT, "oomt13")?;
        last = squeezed(&g, |squeeze| {
            touch(2);
            let word = untouched() as *mut u32;
            // Also brings in what the call itself needs.
            if raw_clone(PIDFD | 17, 16 as *mut u32) != -1 || errno() != 14 { return 1; }
            squeeze();
            let r = raw_clone(PIDFD | 17, word);
            if r == -1 && errno() == crate::ENOMEM { return 0; }
            if r == -1 { errno() } else { 100 }
        })?;
        // 100: there was still room for the page. A signal: there was, and none for what the program did next.
        if last != 100 << 8 && signaled(last) != Some(crate::SIGSEGV) { break; }
    }
    want(last == 0, || format!("clone with CLONE_PIDFD at the limit: status {last:#x} (0xe00: EFAULT, 0x6400: always room)"))
}

/// The word of a thread that ends is cleared even if that takes a copy of its page and the limit is reached: somebody else goes for
/// it, as long as the process of the thread goes on. A thread that waits for the word would sleep for ever.
fn exit_word_at_limit() -> Result<(), String> {
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    const MODE: &str = "/proc/leandros_killunwind";
    const TID: i64 = if cfg!(target_arch = "x86_64") { 218 } else { 96 };
    const EXIT: i64 = if cfg!(target_arch = "x86_64") { 60 } else { 93 };
    let was_on = fs::read_to_string(MODE).map_or(false, |t| t.starts_with("mode on"));
    let mut seen = 0;
    let mut r = Ok(());
    for mode in ["on", "off"] {
        // Linux has no such file, and ends threads in one way.
        let _ = fs::write(MODE, mode);
        for _ in 0..8 {
            let g = match Cg::new(ROOT, "oomt14") { Ok(g) => g, Err(e) => { r = Err(e); break; } };
            let st = squeezed(&g, |squeeze| {
                let p = unsafe { mmap(std::ptr::null_mut(), 8192, 3, 0x22, -1, 0) };
                if p as isize == -1 { return 1; }
                let (word, go) = unsafe { (&*(p as *const AtomicU32), &*(p.add(4096) as *const AtomicU32)) };
                word.store(1, SeqCst);
                std::thread::spawn(move || {
                    unsafe { crate::syscall(TID, word as *const AtomicU32); }
                    go.store(1, SeqCst);
                    while go.load(SeqCst) != 2 { std::thread::yield_now(); }
                    // This stack is its own again, and the page of the flag.
                    go.store(3, SeqCst);
                    while go.load(SeqCst) != 4 { std::thread::yield_now(); }
                    unsafe { crate::syscall(EXIT, 0); }
                });
                while go.load(SeqCst) != 1 { std::thread::yield_now(); }
                // It shares the page of the word, and is the one to go.
                let hog = unsafe { fork() };
                if hog == 0 {
                    if put("/proc/self/oom_score_adj", "1000").is_err() { unsafe { _exit(24) } }
                    touch(4);
                    go.store(9, SeqCst);
                    loop { std::thread::sleep(std::time::Duration::from_secs(1)); }
                }
                std::thread::sleep(std::time::Duration::from_millis(300)); // for the hog's 4 MiB; short of that the test only sees less
                go.store(2, SeqCst);
                while go.load(SeqCst) != 3 { std::thread::yield_now(); }
                squeeze();
                go.store(4, SeqCst);
                let t0 = std::time::Instant::now();
                while word.load(SeqCst) != 0 && t0.elapsed().as_secs() < 10 { std::thread::yield_now(); }
                let left = word.load(SeqCst);
                unsafe { crate::kill(hog, 9); }
                reap(hog);
                if left == 0 { 0 } else { 2 }
            });
            let ended = event(&g.0, "oom_kill");
            r = st.and_then(|st| want(st == 0, || format!("killunwind {mode}: status {st:#x} (2: the word is not cleared), oom_kill {ended}")));
            if r.is_err() { break; }
            if ended > 0 { seen += 1; break; }
        }
        if r.is_err() { break; }
    }
    let _ = fs::write(MODE, if was_on { "on" } else { "off" });
    r?;
    want(seen == 2, || "the store never met the limit".into())
}

/// The page cache counts, and makes room when the limit is reached: nobody is ended for it.
fn cache_makes_room() -> Result<(), String> {
    const FILE: &str = "/root/oommemcg.bin";
    let g = Cg::new(ROOT, "oomt9")?;
    put(&g.f("memory.max"), "32M")?;
    let d = g.0.clone();
    let st = reap(g.child(|| {
        use std::io::{Read, Write};
        let mut buf = vec![7u8; MIB];
        let Ok(mut f) = fs::File::create(FILE) else { return 1 };
        for _ in 0..64 { if f.write_all(&buf).is_err() { return 2; } }
        if f.sync_all().is_err() { return 3; }
        drop(f);
        let Ok(mut f) = fs::File::open(FILE) else { return 4 };
        for _ in 0..64 { if f.read_exact(&mut buf).is_err() || buf.iter().any(|&b| b != 7) { return 5; } }
        if stat(&d, "file") < M { return 6; }
        touch(24);
        0
    }));
    let _ = fs::remove_file(FILE);
    want(st == 0, || format!("a file of 64 MiB and then 24 MiB of memory under a limit of 32 MiB: status {st:#x} (6: no page cache in memory.stat)"))?;
    let (peak, killed) = (num(&g.f("memory.peak")), event(&g.0, "oom_kill"));
    want(peak <= 34 * M && killed == 0, || format!("memory.peak {peak}, oom_kill {killed}"))
}

/// A program that writes files much larger than its limit for longer than any wait of the policy goes at the speed of the disk; it is
/// not ended.
fn writer_waits() -> Result<(), String> {
    const FILE: &str = "/root/oommemcgw.bin";
    let g = Cg::new(ROOT, "oomt10")?;
    put(&g.f("memory.max"), "16M")?;
    let st = reap(g.child(|| {
        use std::io::{Seek, Write};
        let buf = vec![9u8; MIB];
        let Ok(mut f) = fs::File::create(FILE) else { return 1 };
        let t0 = std::time::Instant::now();
        while t0.elapsed().as_secs() < 6 {
            if f.rewind().is_err() { return 2; }
            for _ in 0..48 { if f.write_all(&buf).is_err() { return 3; } }
        }
        0
    }));
    let _ = fs::remove_file(FILE);
    let killed = event(&g.0, "oom_kill");
    want(st == 0 && killed == 0, || format!("6 s of writes under a limit of 16 MiB: status {st:#x} (3: a write failed), oom_kill {killed}"))
}

/// A process of the cgroup `dir` touches `mib` MiB of private memory and ends; one it forked shares the pages, but has left for
/// the root cgroup. That one ends when the returned pipe is closed.
fn shared_outside(dir: &str, mib: usize) -> Result<[i32; 2], String> {
    let mut fds = [0i32; 2];
    if unsafe { crate::pipe(fds.as_mut_ptr()) } != 0 { return Err(format!("pipe: errno {}", errno())); }
    let path = dir.strip_prefix(ROOT).unwrap_or(dir);
    let pid = unsafe { fork() };
    if pid == 0 {
        if put(&format!("{dir}/cgroup.procs"), "0").is_err() { unsafe { _exit(21) } }
        touch(mib);
        let k = unsafe { fork() };
        if k < 0 { unsafe { _exit(22) } }
        if k == 0 {
            let left = put(&format!("{ROOT}/cgroup.procs"), "0").is_ok();
            let mut b = 0u8;
            unsafe { crate::close(fds[1]); if left { crate::read(fds[0], &mut b, 1); } _exit(0) }
        }
        // End only when the other one has left the cgroup.
        while fs::read_to_string(format!("/proc/{k}/cgroup")).map_or(false, |t| t.contains(path)) { std::thread::yield_now(); }
        unsafe { _exit(0) }
    }
    let st = reap(pid);
    if st != 0 { let_go(fds); return Err(format!("status {st:#x} of the process that shares its memory")); }
    Ok(fds)
}
fn let_go(fds: [i32; 2]) { unsafe { crate::close(fds[0]); crate::close(fds[1]); } }

/// rmdir while a process outside still shares pages that were charged to the cgroup.
fn removed() -> Result<(), String> {
    let p = Cg::new(ROOT, "oomt6")?;
    let c = Cg::new(&p.0, "sub")?;
    let fds = shared_outside(&c.0, 8)?;
    let shared = c.current();
    want(shared >= 7 * M, || format!("{shared} bytes charged while a process shares 8 MiB"))?;
    drop(c);
    let up = p.current();
    let_go(fds);
    want(up >= 7 * M, || format!("the parent holds {up} bytes after rmdir of the child"))?;
    let left = p.settled(0);
    want(left == 0, || format!("{left} bytes charged after the last user ended"))
}

/// A process ends, by itself or by SIGKILL, while one of its threads removes a cgroup that still has pages: the cgroup is there
/// or it is gone, and a parent whose children are gone can be removed.
fn removal_cut() -> Result<(), String> {
    let p = Cg::new(ROOT, "oomt7")?;
    put(&p.f("cgroup.subtree_control"), "+memory")?;
    let d = p.f("sub");
    let mut cut = 0;
    for i in 0..150u64 {
        fs::create_dir(&d).map_err(|e| format!("round {i}: mkdir {d}: {e}"))?;
        let fds = shared_outside(&d, 1).map_err(|e| format!("round {i}: {e}"))?;
        let held = num(&format!("{d}/memory.current"));
        want(held >= M, || format!("round {i}: {held} bytes charged while a process outside shares 1 MiB"))?;
        let by_kill = i % 2 == 1;
        let pid = unsafe { fork() };
        if pid == 0 {
            let dir = d.clone();
            let going = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let g = going.clone();
            std::thread::spawn(move || {
                g.store(true, std::sync::atomic::Ordering::Release);
                let _ = fs::remove_dir(&dir);
            });
            while !going.load(std::sync::atomic::Ordering::Acquire) { std::hint::spin_loop(); }
            let t = std::time::Instant::now();
            while t.elapsed() < std::time::Duration::from_micros(i * 40) { std::hint::spin_loop(); }
            unsafe { if by_kill { crate::kill(std::process::id() as i32, 9); } _exit(0) }
        }
        let st = reap(pid);
        want(if by_kill { signaled(st) == Some(9) } else { st == 0 }, || format!("round {i}: status {st:#x} of the process that ends"))?;
        if fs::metadata(&d).is_ok() { cut += 1; fs::remove_dir(&d).map_err(|e| format!("round {i}: rmdir {d}: {e}"))?; }
        // Removed by the one or the other: the pages are the parent's now, and it gets rid of them.
        let up = p.current();
        want(up >= M, || format!("round {i}: the parent holds {up} bytes after the removal"))?;
        let_go(fds);
        let left = p.settled(0);
        want(left == 0, || format!("round {i}: {left} bytes charged after the last user ended"))?;
    }
    println!("memcg_removal_cut: the end came before the removal in {cut} of 150 rounds");
    // A child that is neither there nor gone would keep its parent.
    fs::remove_dir(&p.0).map_err(|e| format!("rmdir of the parent: {e}"))
}

pub fn run() -> u32 {
    if !std::path::Path::new(ROOT).join("cgroup.controllers").exists() { return crate::fail("memcg", format!("no cgroup2 at {ROOT}")); }
    if !fs::read_to_string("/proc/cmdline").unwrap_or_default().split_whitespace().any(|w| w == "memcg=1") {
        return crate::fail("memcg", "needs a boot with memcg=1".into());
    }
    let mut bad = 0;
    for (name, f) in [("memcg_counts", counts as fn() -> Result<(), String>), ("memcg_limit_kills", limit_kills), ("memcg_parent_limit", parent_limit),
                      ("memcg_shared", shared_counts), ("memcg_memfd", memfd_counts), ("memcg_cache", cache_makes_room), ("memcg_writer", writer_waits), ("memcg_fork_cache", fork_in_cache), ("memcg_pidfd", pidfd_at_limit), ("memcg_exit_word", exit_word_at_limit), ("memcg_tables", tables_count), ("memcg_table_edge", table_at_limit), ("memcg_sockets", sockets_count), ("memcg_listener", listener_at_limit), ("memcg_unix", unix_at_limit), ("memcg_udp_server", udp_server_at_limit), ("memcg_dying", dying_counted), ("memcg_kernel", kernel_memory_counts), ("memcg_moved", moved), ("memcg_group", group), ("memcg_removed", removed), ("memcg_removal_cut", removal_cut)] {
        bad += match f() { Ok(()) => crate::pass(name, String::new()), Err(e) => crate::fail(name, e) };
    }
    bad
}
