//! clone() that waits for a FUSE server while it stores the child's number, and F_SEAL_WRITE meanwhile.
use super::*;
use crate::seal::{clone_exit, memfd, ADD_SEALS, CHILD_SETTID, PARENT_SETTID, WRITE};
use std::ffi::c_char;

extern "C" {
    fn mount(src: *const c_char, dir: *const c_char, fs: *const c_char, fl: u64, data: *const u8) -> i32;
    fn umount2(dir: *const c_char, fl: i32) -> i32;
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn poll(p: *mut u64, n: u64, ms: i32) -> i32;
    fn madvise(p: *mut u8, len: usize, how: i32) -> i32;
}

const PG: usize = 4096;
/// The file `f`: the word of the parent is in its last page, that of the child in the first one, too far for read-ahead.
const LAST: usize = 256;
const SIZE: usize = (LAST + 1) * PG;

/// What the server and the test tell each other, in shared memory.
#[repr(C)]
struct Ctl { up: AtomicU32, go: AtomicU32, hold: [AtomicU32; 2], held: [AtomicU32; 2] }
static HOW: [&str; 2] = ["first page", "last page"];

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}
/// Wait until `f`, at most `ms`.
fn until(ms: u64, f: impl Fn() -> bool) -> bool {
    let end = now() + ms;
    while !f() {
        if now() > end { return false; }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    true
}

fn put(b: &mut Vec<u8>, v: &[u64]) { for x in v { b.extend_from_slice(&x.to_le_bytes()); } }
fn attr(b: &mut Vec<u8>, node: u64, size: u64) {
    let (mode, size) = if node == 1 { (0o040755u64, 0) } else { (0o100666, size) };
    put(b, &[node, size, size / 512, 0, 0, 0, 0, mode << 32, 1, 0, (PG as u64) << 32]);
}

/// The server: one file of zeros. A read of the first or the last page gets its answer when `hold` of it is 0, or after 10 s,
/// so that no kernel waits for ever. Other requests are answered meanwhile.
fn serve(dir: &std::ffi::CStr, c: &Ctl) -> i32 {
    let fd = unsafe { open(c"/dev/fuse".as_ptr(), O_RDWR, 0) };
    if fd < 0 { return errno(); }
    let opt = CString::new(format!("fd={fd},rootmode=40000,user_id=0,group_id=0")).unwrap();
    if unsafe { mount(c"fpos".as_ptr(), dir.as_ptr(), c"fuse.fpos".as_ptr(), 0, opt.as_ptr().cast()) } != 0 { return errno(); }
    c.up.store(1, SeqCst);
    let (mut size, mut late, mut req) = (SIZE as u64, [(0u64, 0usize, 0u64); 2], vec![0u8; 0x21000]);
    let answer = |uniq: u64, err: i32, body: &[u8]| {
        let mut m = Vec::with_capacity(16 + body.len());
        put(&mut m, &[(16 + body.len()) as u64 | (-err as u32 as u64) << 32, uniq]);
        m.extend_from_slice(body);
        unsafe { write(fd, m.as_ptr(), m.len()); }
    };
    loop {
        for (i, l) in late.iter_mut().enumerate() {
            if l.0 != 0 && (c.hold[i].load(SeqCst) == 0 || now() > l.2) { answer(l.0, 0, &vec![0; l.1]); l.0 = 0; }
        }
        let mut p = fd as u32 as u64 | 1 << 32; // struct pollfd, POLLIN
        if unsafe { poll(&mut p, 1, 5) } <= 0 { continue; }
        let n = unsafe { read(fd, req.as_mut_ptr(), req.len()) };
        if n < 40 { if n < 0 && matches!(errno(), 2 | 4 | 11) { continue; } return 0; }
        let r = &req[..n as usize];
        let (d, q) = (|o: usize| u32::from_le_bytes(r[o..o + 4].try_into().unwrap()), |o: usize| u64::from_le_bytes(r[o..o + 8].try_into().unwrap()));
        let (op, uniq, node, mut b) = (d(4), q(8), q(16), Vec::new());
        let err = match op {
            2 | 36 | 42 => continue, // FORGET, INTERRUPT, BATCH_FORGET have no answer
            26 => { put(&mut b, &[7 | 31 << 32, 0x10000, 0, 0x10000, 1, 0, 0, 0]); 0 } // INIT
            1 if &r[40..] == b"f\0" => { put(&mut b, &[2, 0, 1000, 1000, 0]); attr(&mut b, 2, size); 0 } // LOOKUP
            1 => 2,
            4 | 3 => { // SETATTR, GETATTR
                if op == 4 && d(40) & 8 != 0 { size = q(56); }
                put(&mut b, &[1000, 0]); attr(&mut b, node, size); 0
            }
            14 | 27 => { put(&mut b, &[0, 0]); 0 } // OPEN, OPENDIR
            15 => { // READ
                let (off, len) = (q(48), d(56) as u64);
                let len = len.min(size.saturating_sub(off));
                let hit = |pg: usize| off <= (pg * PG) as u64 && ((pg * PG) as u64) < off + len;
                if let Some(i) = (0..2).find(|&i| hit([0, LAST][i]) && c.hold[i].load(SeqCst) != 0) {
                    late[i] = (uniq, len as usize, now() + 10_000);
                    c.held[i].store(1, SeqCst);
                    continue;
                }
                b.resize(len as usize, 0); 0
            }
            16 => { put(&mut b, &[d(56) as u64]); 0 } // WRITE
            18 | 20 | 25 | 29 | 38 => 0, // RELEASE, FSYNC, FLUSH, RELEASEDIR, DESTROY
            _ => 38,
        };
        answer(uniq, err, if err == 0 { &b } else { &[] });
    }
}

/// The page for the child's number is gone when clone() wants to store it, and its server does not answer. Meanwhile this
/// process and another one seal a file and make new shared mappings as ever. A file that the parent had mapped when the
/// child got its copy cannot be sealed, though the parent's own mapping is gone: the child has it. clone() ends with both
/// numbers stored when the server answers.
pub fn fork_stall(o: &mut Out) {
    let what = "forkstall seal while a fork waits for a page";
    let ctl = map_shared();
    let c = unsafe { &*(ctl as *const Ctl) };
    let dir = CString::new(format!("/tmp/fpos-stall{}", std::process::id())).unwrap();
    let path = dir.to_str().unwrap().to_string();
    let _ = std::fs::create_dir(&path);
    let server = unsafe { fork() };
    if server == 0 { let e = serve(&dir, c); c.up.store(0x1000 | e as u32, SeqCst); unsafe { _exit(0) } }
    let up = until(5000, || c.up.load(SeqCst) != 0) && c.up.load(SeqCst) == 1;
    let r = if up { stalled(c, &format!("{path}/f")) } else { Err(format!("no server: errno {}", c.up.load(SeqCst) & 0xfff)) };
    for h in &c.hold { h.store(0, SeqCst); }
    unsafe { umount2(dir.as_ptr(), 2); kill(server, 9); waitpid(server, std::ptr::null_mut(), 0); munmap(ctl, PG); }
    let _ = std::fs::remove_dir(&path);
    let (ok, m) = match r { Ok(m) => (true, m), Err(m) => (false, m) };
    o.say(ok, what, "copy", m);
}

fn map_shared() -> *mut u8 {
    let p = unsafe { mmap(std::ptr::null_mut(), PG, 3, 0x21, -1, 0) };
    assert!(p as isize != -1, "mmap: errno {}", errno());
    p
}

/// Seal the memfd `a`, and map the memfd `b` to write to it.
fn seal_and_map(who: &str, a: i32, b: i32) -> Result<String, String> {
    let t = now();
    let e = if unsafe { fcntl(a, ADD_SEALS, WRITE) } == 0 { 0 } else { errno() };
    let seal = now() - t;
    let q = unsafe { mmap(std::ptr::null_mut(), PG, 3, 1, b, 0) };
    let mapped = now() - t - seal;
    if q as isize == -1 { return Err(format!("{who}: mmap of another file: errno {}", errno())); }
    unsafe { munmap(q, PG); }
    let text = format!("{who}: seal: errno {e} after {seal} ms, mapping after {mapped} ms");
    if e != 0 || seal > 4000 || mapped > 4000 { Err(text) } else { Ok(text) }
}

fn stalled(c: &Ctl, path: &str) -> Result<String, String> {
    let f = opn(path, O_RDWR);
    let p = unsafe { mmap(std::ptr::null_mut(), SIZE, 3, 1, f, 0) };
    if p as isize == -1 { return Err(format!("mmap: errno {}", errno())); }
    unsafe { madvise(p, SIZE, 1); } // MADV_RANDOM: one page at a time
    let (a, b) = (p as usize + LAST * PG + 8, p as usize + 8);
    let word = |at: usize| unsafe { (at as *const u32).read_volatile() };
    let m = [memfd(&[0; PG]), memfd(&[0; PG]), memfd(&[0; PG])];
    let k = unsafe { fork() };
    if k == 0 {
        if !until(30_000, || c.go.load(SeqCst) != 0) { unsafe { _exit(2) } }
        let r = seal_and_map("another process", m[0], m[2]);
        if let Err(e) = &r { println!("{e}"); }
        unsafe { _exit(r.is_err() as i32) }
    }
    if k < 0 { return Err(format!("fork: errno {}", errno())); }
    let kept = memfd(&[0; PG]);
    let q = unsafe { mmap(std::ptr::null_mut(), PG, 3, 1, kept, 0) };
    if q as isize == -1 { return Err(format!("mmap of a memfd: errno {}", errno())); }
    let (done, pid) = (AtomicU32::new(0), AtomicU32::new(0));
    let held = |i: usize| until(5000, || c.held[i].load(SeqCst) != 0 || done.load(SeqCst) != 0) && done.load(SeqCst) == 0;
    let r = std::thread::scope(|s| {
        // LeandrOS brings in both pages before it copies anything, the last one first. So the last page is taken away
        // while clone() waits for the first one. Linux asks for the last page only when it stores the number.
        let early = std::fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|r| r.contains("leandros"));
        c.hold[!early as usize].store(1, SeqCst);
        s.spawn(|| {
            let n = unsafe { clone_exit(false, PARENT_SETTID | CHILD_SETTID, a, b) };
            pid.store(n as u32, SeqCst);
            done.store(1, SeqCst);
        });
        let r = (|| {
            if early {
                if !held(0) { return Err(format!("clone() did not wait for the {}", HOW[0])); }
                // it will not come back soon
                c.hold[1].store(1, SeqCst);
                for n in [LAST * PG, SIZE] { if unsafe { ftruncate(f, n as i64) } != 0 { return Err(format!("ftruncate: errno {}", errno())); } }
                c.hold[0].store(0, SeqCst);
            }
            if !held(1) { return Err(format!("clone() did not wait for the {}", HOW[1])); }
            // the parent's mapping goes, the copy in the child stays
            unsafe { munmap(q, PG); }
            // another process first: it has nothing to do with the fork that waits
            c.go.store(1, SeqCst);
            let mut st = -1;
            if unsafe { waitpid(k, &mut st, 0) } != k || st != 0 { return Err(format!("another process: status {st:#x}")); }
            let text = seal_and_map("this process", m[1], m[2])?;
            let busy = if unsafe { fcntl(kept, ADD_SEALS, WRITE) } == 0 { 0 } else { errno() };
            if busy != 16 { return Err(format!("{text}; the seal of the file the child has mapped: errno {busy}, not EBUSY")); }
            if done.load(SeqCst) != 0 { return Err("clone() ended too early".into()); }
            Ok(text)
        })();
        for h in &c.hold { h.store(0, SeqCst); }
        c.go.store(1, SeqCst);
        r
    });
    unsafe { waitpid(k, std::ptr::null_mut(), 0); } // unless that was done
    let n = pid.load(SeqCst) as i32;
    if n > 0 { unsafe { waitpid(n, std::ptr::null_mut(), 0); } }
    let text = r?;
    let words = (word(a), word(b));
    unsafe { munmap(p, SIZE); close(f); }
    if n <= 0 || words != (n as u32, n as u32) { return Err(format!("{text}; child {n}, stored {words:?}")); }
    // the child is gone, and its mapping with it
    if unsafe { fcntl(kept, ADD_SEALS, WRITE) } != 0 { return Err(format!("{text}; the seal afterwards: errno {}", errno())); }
    for d in [m[0], m[1], m[2], kept] { unsafe { close(d); } }
    Ok(text)
}
