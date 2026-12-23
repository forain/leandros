//! `truncate_race`: truncates and regrowths of a mapped file while other processes read it (each read begins with a look
//! at the file's size), fault its mapping in and store through it. The cache drops the pages of a big truncate in several
//! steps, so a reader that still believes the old size could fill a page behind it: a mapping would then find data past
//! the end of the file. Every touch of the mapping is made by the kernel for a system call: past the end that is EFAULT
//! where the program's own access is SIGBUS.
//!
//! With `mm.failinj=1` (suite `oomfail`) each truncate runs once more with every large kernel allocation refused.
use super::*;

/// More than twice what one step of the page cache's walk drops.
const PAGES: usize = 700;
const ROUNDS: usize = 40;

unsafe fn full_write(fd: i32, v: u8) -> bool {
    let b = buf();
    b[..64 * PS].fill(v);
    let mut off = 0;
    while off < PAGES * PS {
        let n = (PAGES * PS - off).min(64 * PS);
        if pwrite(fd, b.as_ptr(), n, off) != n as isize { return false; }
        off += n;
    }
    true
}

unsafe fn worker(kind: usize, path: &[u8], src: i32, sink: i32) -> ! {
    let fd = open(path.as_ptr(), O_RDWR, 0);
    let map = mmap(core::ptr::null_mut(), PAGES * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if fd < 0 || map as isize == -1 { exit(3); }
    let mut i = kind * 97;
    loop {
        i = (i * 31 + 17) % PAGES;
        match kind {
            0 => { pread(fd, buf2().as_mut_ptr(), 128 * PS, i * PS); }
            1 => { pwrite(sink, map.add(i * PS), 1, 0); }
            // A store at offset 7 of the page.
            _ => { pread(src, map.add(i * PS + 7), 1, 0); }
        }
    }
}

/// Arms (or disarms) the refusal of every large allocation made for this process.
unsafe fn inject(on: bool) -> bool {
    let fd = open(b"/proc/sys/vm/failnth\0".as_ptr(), O_WRONLY, 0);
    if fd < 0 { return false; }
    let s: &[u8] = if on { b"1+ heap\n" } else { b"0\n" };
    let r = write(fd, s.as_ptr(), s.len());
    close(fd);
    r == s.len() as isize
}

unsafe fn rounds(path: &[u8], fd: i32, map: *mut u8, sink: i32) -> Result<(), (&'static [u8], u64)> {
    for r in 0..ROUNDS {
        if !full_write(fd, 0x5A) { return Err((b"write", r as u64)); }
        let len = (r * 173 % (PAGES - 1)) * PS + if r % 3 == 0 { 0 } else { 100 };
        let armed = r % 2 == 1 && inject(true);
        let t = ftruncate(fd, len);
        if armed { inject(false); }
        if t != 0 { return Err((b"ftruncate", r as u64)); }
        let gone = (len + PS - 1) / PS;
        // The workers go on: none of them may bring a page back.
        for _ in 0..3 {
            for pg in gone..PAGES {
                // The raw result of the system call: -errno.
                let n = pwrite(sink, map.add(pg * PS), 1, 0);
                if n >= 0 { return Err((b"a page past the end is mapped", pg as u64)); }
                if n != -(EFAULT as isize) { return Err((b"errno past the end", -n as u64)); }
            }
        }
        if pread(fd, buf().as_mut_ptr(), 1, gone * PS) != 0 { return Err((b"a read past the end returns data", r as u64)); }
        if ftruncate(fd, PAGES * PS) != 0 { return Err((b"grow", r as u64)); }
        for pg in len / PS..PAGES {
            let from = if pg * PS < len { len % PS } else { 0 };
            if pread(fd, buf().as_mut_ptr(), PS, pg * PS) != PS as isize { return Err((b"read after the regrowth", pg as u64)); }
            for (i, &b) in buf()[..PS].iter().enumerate().skip(from) {
                if b != 0 && i != 7 { return Err((b"old data after the regrowth, page", pg as u64)); }
            }
            if pwrite(sink, map.add(pg * PS + PS - 1), 1, 0) != 1 { return Err((b"the regrown page does not fault in", pg as u64)); }
            if core::ptr::read_volatile(map.add(pg * PS + PS - 1)) != 0 { return Err((b"old data in the mapping, page", pg as u64)); }
        }
    }
    let _ = path;
    Ok(())
}

pub unsafe fn t_truncate_race() -> bool {
    let name = b"truncate_race";
    if !shared_maps_cached(name) { return true; }
    let (sinkp, srcp) = (b"/tmp/pc_tr.sink\0", b"/tmp/pc_tr.src\0");
    for path in [&b"/root/pc_tr.bin\0"[..], &b"/tmp/pc_tr.bin\0"[..]] {
        let sink = open(sinkp.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        let src = open(srcp.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
        if sink < 0 || src < 0 || fd < 0 { return why(name, b"open", get_errno() as u64); }
        if pwrite(src, b"\x33".as_ptr(), 1, 0) != 1 || !full_write(fd, 0x5A) { return why(name, b"prepare", get_errno() as u64); }
        let map = mmap(core::ptr::null_mut(), PAGES * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if map as isize == -1 { return why(name, b"mmap", get_errno() as u64); }
        let mut pids = [0i32; 4];
        for (k, p) in pids.iter_mut().enumerate() {
            *p = fork();
            if *p == 0 { worker(k % 3, path, src, sink); }
        }
        let r = rounds(path, fd, map, sink);
        let mut early = false;
        for &p in &pids {
            if p <= 0 { early = true; continue; }
            syscall2(nr::KILL, p as usize, 9);
            let mut st = 0i32;
            wait4(p, &mut st, 0, core::ptr::null_mut());
            if sig_of(st) != 9 { early = true; }
        }
        munmap(map, PAGES * PS);
        close(fd); close(src); close(sink);
        unlink(path.as_ptr()); unlink(sinkp.as_ptr()); unlink(srcp.as_ptr());
        if let Err((w, v)) = r { say(&path[..path.len() - 1]); say(b": "); return why(name, w, v); }
        if early { return why(name, b"a worker ended by itself", 0); }
    }
    report(name, true)
}
