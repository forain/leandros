//! pcachetest — coherency of the unified page cache (lane pagecache).
//!
//! Every read below may be served from cached pages, so each case checks
//! that what read(2)/pread(2)/a mapping returns is what the file holds after
//! every kind of change:
//!
//!   write_read      write, read (fills the cache), pwrite into the middle,
//!                   read again; plus a cold re-open
//!   mmap_coherent   MAP_SHARED + pwrite → the mapping sees it; a store
//!                   through the mapping → pread sees it; msync(MS_SYNC),
//!                   munmap, re-open: the store is in the file
//!   mmap_clean      msync, a second msync without stores writes nothing,
//!                   a later store is written by the next one (L4.6)
//!   mmap_fork       a forked child stores through its MAP_SHARED copy; the
//!                   parent's mapping and pread see it
//!   truncate        shrink (cached pages past EOF go, the new tail reads
//!                   zero, also through a mapping) and grow (the gap reads
//!                   zero)
//!   unlink_open     unlink while open: the descriptor keeps reading and
//!                   writing the data; the name is gone
//!   two_procs       parent and child alternate pwrite/pread of one page
//!                   through separate descriptors, 32 versions each way
//!   append          O_APPEND writes seen by a reader descriptor, lseek(END)
//!   big_evict       file larger than the cache cap (when /proc/pcache says
//!                   the cap is small) or than free memory pressure allows:
//!                   read twice, compare checksums, eviction counter moved
//!   fsync_durable   write + fsync, msync(MS_SYNC) of a mapping: both return
//!                   0 and the bytes read back (the reboot half of the
//!                   crash check is host-driven)
//!
//!   fork_writeback  another process writes the file back while a fork has copied
//!                   the address space but its child is not in the run queue yet
//!                   (`forkhold` widens that window): the child's store after it
//!                   reaches the disk (read back after drop_caches)
//!   fork_truncate   the same window, the file is truncated: the child's touch of
//!                   a page past the new end is SIGBUS
//!   fork_sealed     the same window with write-back and with a truncate of a file: a memfd that
//!                   was mapped writable before F_SEAL_FUTURE_WRITE stays writable in the child
//!   memfd_future_seal  F_SEAL_FUTURE_WRITE: the old mapping writes on, also to a page it never
//!                   touched; a new writable shared mapping is EPERM, mprotect of a new
//!                   read-only one is EACCES, write(2) is EPERM
//!   mprotect_wb     written back while the mapping is read-only (mprotect): a
//!                   store after it is writable again reaches the disk
//!   mprotect_wb_large  a large mapping goes read-only and back again and again while another process
//!                   writes the file back and a third one, in the same address space, stores: no store is lost
//!   sync_hot_pages  sync(2) while a process keeps dirtying the pages of a file
//!                   that sorts first: a page of a later file is on the disk
//!   truncate_race   readers, faults and stores through a mapping run beside a loop of
//!                   truncates and regrowths, on f2fs and tmpfs: past the new end a page
//!                   is never there, after the regrowth it reads zeros
//!                   (`pcachetest truncrace`: this case alone, see trunc.rs)
//!
//! Prints `<case>: PASS|FAIL` lines, exit status = number of failures.

#![no_std]
#![no_main]

extern crate leandros_libc;
use leandros_libc::*;
use leandros_libc::syscall::{syscall2, syscall3, syscall4};

mod trunc;

#[cfg(target_arch = "aarch64")]
mod nr {
    pub const PREAD64: usize = 67;
    pub const PWRITE64: usize = 68;
    pub const FTRUNCATE: usize = 46;
    pub const FSYNC: usize = 82;
    pub const MSYNC: usize = 227;
    pub const MPROTECT: usize = 226;
    pub const KILL: usize = 129;
    pub const EXIT: usize = 93;
}
#[cfg(not(target_arch = "aarch64"))]
mod nr {
    pub const PREAD64: usize = 17;
    pub const PWRITE64: usize = 18;
    pub const FTRUNCATE: usize = 77;
    pub const FSYNC: usize = 74;
    pub const MSYNC: usize = 26;
    pub const MPROTECT: usize = 10;
    pub const KILL: usize = 62;
    pub const EXIT: usize = 60;
}

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;
const MS_SYNC: usize = 4;
const PS: usize = 4096;

static mut BUF: [u8; 1 << 20] = [0; 1 << 20];
static mut BUF2: [u8; 1 << 20] = [0; 1 << 20];

unsafe fn buf() -> &'static mut [u8] { &mut *core::ptr::addr_of_mut!(BUF) }
unsafe fn buf2() -> &'static mut [u8] { &mut *core::ptr::addr_of_mut!(BUF2) }

unsafe fn pread(fd: i32, b: *mut u8, n: usize, off: usize) -> isize {
    syscall4(nr::PREAD64, fd as usize, b as usize, n, off)
}
unsafe fn pwrite(fd: i32, b: *const u8, n: usize, off: usize) -> isize {
    syscall4(nr::PWRITE64, fd as usize, b as usize, n, off)
}
unsafe fn ftruncate(fd: i32, len: usize) -> isize { syscall2(nr::FTRUNCATE, fd as usize, len) }
unsafe fn fsync(fd: i32) -> isize { syscall2(nr::FSYNC, fd as usize, 0) }
unsafe fn msync(p: *mut u8, len: usize, flags: usize) -> isize {
    syscall3(nr::MSYNC, p as usize, len, flags)
}

/// The byte at offset `off` of version `v` of a test file.
fn pat(v: u32, off: usize) -> u8 {
    let x = (off as u32).wrapping_mul(2654435761).wrapping_add(v.wrapping_mul(40503));
    (x >> 13) as u8 ^ (v as u8)
}

unsafe fn fill(b: &mut [u8], v: u32, base: usize) {
    for (i, c) in b.iter_mut().enumerate() { *c = pat(v, base + i); }
}

unsafe fn say(s: &[u8]) { write(STDOUT_FILENO, s.as_ptr(), s.len()); }
unsafe fn say_num(n: u64) {
    let mut d = [0u8; 20]; let mut i = d.len(); let mut x = n;
    loop { i -= 1; d[i] = b'0' + (x % 10) as u8; x /= 10; if x == 0 { break; } }
    say(&d[i..]);
}

unsafe fn report(name: &[u8], ok: bool) -> bool {
    { // One write: a kernel console line must not splice into the verdict.
        let mut vline = [0u8; 160];
        let vn = name.len().min(140);
        vline[..vn].copy_from_slice(&name[..vn]);
        let vsuf: &[u8] = if ok { b": PASS\n" } else { b": FAIL\n" };
        vline[vn..vn + 7].copy_from_slice(vsuf);
        say(&vline[..vn + 7]); }
    ok
}

unsafe fn why(name: &[u8], what: &[u8], v: u64) -> bool {
    say(name); say(b": FAIL ("); say(what); say(b" "); say_num(v); say(b")\n");
    false
}

/// MAP_SHARED of a file goes through the page cache only with the cache
/// on; with `pcache=0` a writable shared mapping is the old private copy,
/// so the shared-mapping cases are skipped.
unsafe fn shared_maps_cached(name: &[u8]) -> bool {
    if pcache_val(b"enabled") == Some(0) {
        say(name); say(b": SKIP (pcache=0)\n");
        return false;
    }
    true
}

/// Read the whole of `path` (at most `cap` bytes) into `b`.
unsafe fn slurp(fd: i32, b: &mut [u8]) -> usize {
    let mut got = 0usize;
    while got < b.len() {
        let n = read(fd, b.as_mut_ptr().add(got), b.len() - got);
        if n <= 0 { break; }
        got += n as usize;
    }
    got
}

unsafe fn check_file(fd: i32, len: usize, model: &[u8]) -> Option<usize> {
    let b = buf2();
    let n = pread(fd, b.as_mut_ptr(), len + 100, 0);
    if n != len as isize { return Some(usize::MAX - 1); }
    (0..len).find(|&i| b[i] != model[i])
}

// ── write_read ────────────────────────────────────────────────────────────────
unsafe fn t_write_read() -> bool {
    let name = b"write_read";
    let path = b"/root/pc_wr.bin\0";
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    let len = 16 * PS + 777;
    let m = buf();
    fill(&mut m[..len], 1, 0);
    if write(fd, m.as_ptr(), len) != len as isize { close(fd); return why(name, b"write", 0); }
    // First read fills the cache, second is a hit; both must match.
    for round in 0..2 {
        if let Some(i) = check_file(fd, len, m) { close(fd); return why(name, b"read mismatch at", i as u64 + round * 1_000_000_000); }
    }
    // Overwrite across a page boundary and into the partial last page.
    for &(off, n, v) in &[(5000usize, 3000usize, 2u32), (len - 500, 400, 3), (PS * 3, PS * 2, 4)] {
        let mut tmp = [0u8; 2 * PS];
        fill(&mut tmp[..n], v, off);
        if pwrite(fd, tmp.as_ptr(), n, off) != n as isize { close(fd); return why(name, b"pwrite", off as u64); }
        m[off..off + n].copy_from_slice(&tmp[..n]);
        if let Some(i) = check_file(fd, len, m) { close(fd); return why(name, b"after pwrite mismatch at", i as u64); }
    }
    // read(2) with the descriptor offset: seek, read a span crossing pages.
    lseek(fd, 4000, SEEK_SET);
    let mut tmp = [0u8; 9000];
    if read(fd, tmp.as_mut_ptr(), 9000) != 9000 { close(fd); return why(name, b"read at offset", 0); }
    if tmp[..] != m[4000..13000] { close(fd); return why(name, b"read(2) span mismatch", 0); }
    if lseek(fd, 0, SEEK_CUR) as i64 != 13000 { close(fd); return why(name, b"offset after read", 0); }
    close(fd);
    // A fresh descriptor sees the same (cached) bytes.
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    let b = buf2();
    let n = slurp(fd, &mut b[..len + 50]);
    close(fd);
    unlink(path.as_ptr());
    if n != len || b[..len] != m[..len] { return why(name, b"reopen mismatch", n as u64); }
    report(name, true)
}

// ── mmap_coherent ─────────────────────────────────────────────────────────────
unsafe fn t_mmap_coherent() -> bool {
    let name = b"mmap_coherent";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_mm.bin\0";
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    let len = 8 * PS + 1234;
    let m = buf();
    fill(&mut m[..len], 10, 0);
    if write(fd, m.as_ptr(), len) != len as isize { close(fd); return why(name, b"write", 0); }
    let map = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap errno", get_errno() as u64); }
    // Mapping reads what was written.
    for i in 0..len { if *map.add(i) != m[i] { close(fd); return why(name, b"map read mismatch at", i as u64); } }
    // write(2) → mapping.
    let mut tmp = [0u8; PS];
    fill(&mut tmp[..300], 11, 2 * PS + 100);
    pwrite(fd, tmp.as_ptr(), 300, 2 * PS + 100);
    for i in 0..300 {
        if *map.add(2 * PS + 100 + i) != tmp[i] { close(fd); return why(name, b"pwrite not seen by mapping at", i as u64); }
    }
    m[2 * PS + 100..2 * PS + 400].copy_from_slice(&tmp[..300]);
    // Mapping store → pread.
    for i in 0..500 { let b = pat(12, 5 * PS + 7 + i); *map.add(5 * PS + 7 + i) = b; m[5 * PS + 7 + i] = b; }
    // Store into the partial last page, inside EOF.
    *map.add(len - 1) = 0x5a; m[len - 1] = 0x5a;
    if let Some(i) = check_file(fd, len, m) { close(fd); return why(name, b"store not seen by pread at", i as u64); }
    if msync(map, len, MS_SYNC) != 0 { close(fd); return why(name, b"msync", 0); }
    munmap(map, len);
    close(fd);
    // Re-open: the stores are in the file (through the cache, and after
    // write-back through the filesystem).
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    let ok = check_file(fd, len, m);
    close(fd);
    if let Some(i) = ok { return why(name, b"reopen mismatch at", i as u64); }
    // A writable MAP_SHARED of an O_RDONLY descriptor is EACCES.
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    let bad = mmap(core::ptr::null_mut(), PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    unlink(path.as_ptr());
    if bad as isize != -1 { return why(name, b"rw MAP_SHARED of O_RDONLY fd succeeded", 0); }
    report(name, true)
}

// ── mmap_clean ────────────────────────────────────────────────────────────────
/// After msync a shared page is clean until it is stored to again (L4.6):
/// the write-back write-protects it, so a second msync without stores writes
/// nothing and a later store is noticed (and written) by the next one.
unsafe fn t_mmap_clean() -> bool {
    let name = b"mmap_clean";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_clean.bin\0";
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    const N: usize = 32;
    let len = N * PS;
    let m = buf();
    fill(&mut m[..len], 21, 0);
    if write(fd, m.as_ptr(), len) != len as isize { close(fd); return why(name, b"write", 0); }
    if fsync(fd) != 0 { close(fd); return why(name, b"fsync", 0); }
    let map = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap errno", get_errno() as u64); }
    for i in 0..N { let b = pat(22, i * PS); *map.add(i * PS) = b; m[i * PS] = b; }
    let wb = || pcache_val(b"written_back").unwrap_or(0);
    let w0 = wb();
    if msync(map, len, MS_SYNC) != 0 { munmap(map, len); close(fd); return why(name, b"msync 1", 0); }
    let w1 = wb();
    if w1 - w0 < N as u64 { munmap(map, len); close(fd); return why(name, b"msync 1 wrote only", w1 - w0); }
    if msync(map, len, MS_SYNC) != 0 { munmap(map, len); close(fd); return why(name, b"msync 2", 0); }
    let w2 = wb();
    if w2 - w1 >= 8 { munmap(map, len); close(fd); return why(name, b"clean msync rewrote pages:", w2 - w1); }
    // A store after write-back must be noticed again.
    *map.add(7 * PS + 9) = 0xa5; m[7 * PS + 9] = 0xa5;
    if msync(map, len, MS_SYNC) != 0 { munmap(map, len); close(fd); return why(name, b"msync 3", 0); }
    let w3 = wb();
    if w3 - w2 < 1 { munmap(map, len); close(fd); return why(name, b"store after msync not written back", 0); }
    if w3 - w2 >= 8 { munmap(map, len); close(fd); return why(name, b"one-store msync wrote", w3 - w2); }
    munmap(map, len);
    let r = check_file(fd, len, m);
    close(fd);
    unlink(path.as_ptr());
    if let Some(i) = r { return why(name, b"file mismatch at", i as u64); }
    report(name, true)
}

// ── mmap_fork ─────────────────────────────────────────────────────────────────
unsafe fn t_mmap_fork() -> bool {
    let name = b"mmap_fork";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_mf.bin\0";
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    let len = 4 * PS;
    let m = buf();
    fill(&mut m[..len], 20, 0);
    write(fd, m.as_ptr(), len);
    let map = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap", 0); }
    let _ = *map; // fault page 0 in before the fork (shared, not CoW)
    let pid = fork();
    if pid == 0 {
        for i in 0..len { *map.add(i) = pat(21, i); }
        exit(0);
    }
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    fill(&mut m[..len], 21, 0);
    for i in 0..len { if *map.add(i) != m[i] { munmap(map, len); close(fd); return why(name, b"child store not in parent mapping at", i as u64); } }
    let r = check_file(fd, len, m);
    munmap(map, len);
    close(fd);
    unlink(path.as_ptr());
    if let Some(i) = r { return why(name, b"child store not seen by pread at", i as u64); }
    report(name, true)
}

// ── truncate ──────────────────────────────────────────────────────────────────
unsafe fn t_truncate() -> bool {
    let name = b"truncate";
    let path = b"/root/pc_tr.bin\0";
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    let len = 3 * PS;
    let m = buf();
    fill(&mut m[..len], 30, 0);
    write(fd, m.as_ptr(), len);
    if check_file(fd, len, m).is_some() { close(fd); return why(name, b"initial", 0); }
    let map = mmap(core::ptr::null_mut(), 2 * PS, PROT_READ, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap", 0); }
    let _ = *map.add(PS + 10);
    // Shrink into page 1.
    let cut = PS + 904;
    if ftruncate(fd, cut) != 0 { close(fd); return why(name, b"ftruncate shrink", 0); }
    if check_file(fd, cut, m).is_some() { close(fd); return why(name, b"after shrink", 0); }
    // The mapping's page 1 past the new EOF reads zeros.
    for i in cut..2 * PS { if *map.add(i) != 0 { close(fd); return why(name, b"mapping tail not zero at", i as u64); } }
    // Grow: [cut, grown) must read zeros.
    let grown = 5 * PS + 17;
    if ftruncate(fd, grown) != 0 { close(fd); return why(name, b"ftruncate grow", 0); }
    for i in cut..grown { m[i] = 0; }
    if let Some(i) = check_file(fd, grown, m) { close(fd); return why(name, b"after grow mismatch at", i as u64); }
    // Write past EOF leaves a hole that reads zeros.
    let far = 7 * PS + 100;
    let mut tmp = [0u8; 50];
    fill(&mut tmp, 31, far);
    pwrite(fd, tmp.as_ptr(), 50, far);
    for i in grown..far { m[i] = 0; }
    m[far..far + 50].copy_from_slice(&tmp);
    if let Some(i) = check_file(fd, far + 50, m) { close(fd); return why(name, b"after write past EOF mismatch at", i as u64); }
    // Truncate to zero via O_TRUNC.
    munmap(map, 2 * PS);
    close(fd);
    let fd = open(path.as_ptr(), O_RDWR | O_TRUNC, 0);
    let mut one = [0u8; 16];
    let n = read(fd, one.as_mut_ptr(), 16);
    close(fd);
    unlink(path.as_ptr());
    if n != 0 { return why(name, b"O_TRUNC read", n as u64); }
    report(name, true)
}

// ── unlink_open ───────────────────────────────────────────────────────────────
unsafe fn t_unlink_open() -> bool {
    let name = b"unlink_open";
    let path = b"/root/pc_ul.bin\0";
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    let len = 6 * PS + 5;
    let m = buf();
    fill(&mut m[..len], 40, 0);
    write(fd, m.as_ptr(), len);
    if check_file(fd, len, m).is_some() { close(fd); return why(name, b"initial", 0); }
    if unlink(path.as_ptr()) != 0 { close(fd); return why(name, b"unlink", 0); }
    if open(path.as_ptr(), O_RDONLY, 0) >= 0 { close(fd); return why(name, b"name still there", 0); }
    if let Some(i) = check_file(fd, len, m) { close(fd); return why(name, b"after unlink mismatch at", i as u64); }
    let mut tmp = [0u8; 100];
    fill(&mut tmp, 41, 2 * PS);
    pwrite(fd, tmp.as_ptr(), 100, 2 * PS);
    m[2 * PS..2 * PS + 100].copy_from_slice(&tmp);
    let r = check_file(fd, len, m);
    close(fd);
    if let Some(i) = r { return why(name, b"write after unlink mismatch at", i as u64); }
    report(name, true)
}

// ── two_procs ─────────────────────────────────────────────────────────────────
unsafe fn t_two_procs() -> bool {
    let name = b"two_procs";
    let path = b"/root/pc_2p.bin\0";
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    let len = 2 * PS;
    let mut page = [0u8; 2 * PS];
    fill(&mut page, 0, 0);
    write(fd, page.as_ptr(), len);
    close(fd);
    let mut p2c = [0i32; 2];
    let mut c2p = [0i32; 2];
    if pipe(p2c.as_mut_ptr()) != 0 || pipe(c2p.as_mut_ptr()) != 0 { return why(name, b"pipe", 0); }
    let pid = fork();
    if pid == 0 {
        let fd = open(path.as_ptr(), O_RDWR, 0);
        let mut bad = 0u8;
        let mut v = [0u8; 1];
        for k in 1..=32u32 {
            // Parent wrote version k: verify, then write k+100 for it.
            if read(p2c[0], v.as_mut_ptr(), 1) != 1 { bad = 1; break; }
            let mut b = [0u8; 2 * PS];
            pread(fd, b.as_mut_ptr(), len, 0);
            if (0..len).any(|i| b[i] != pat(k, i)) { bad = 2; }
            fill(&mut b, k + 100, 0);
            pwrite(fd, b.as_ptr(), len, 0);
            write(c2p[1], v.as_ptr(), 1);
        }
        close(fd);
        exit(bad as i32);
    }
    let fd = open(path.as_ptr(), O_RDWR, 0);
    let mut ok = true;
    let mut v = [0u8; 1];
    for k in 1..=32u32 {
        fill(&mut page, k, 0);
        pwrite(fd, page.as_ptr(), len, 0);
        write(p2c[1], v.as_ptr(), 1);
        if read(c2p[0], v.as_mut_ptr(), 1) != 1 { ok = false; break; }
        let mut b = [0u8; 2 * PS];
        // Through the descriptor's offset this time (read(2)).
        lseek(fd, 0, SEEK_SET);
        read(fd, b.as_mut_ptr(), len);
        if (0..len).any(|i| b[i] != pat(k + 100, i)) { ok = false; }
    }
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    close(fd);
    unlink(path.as_ptr());
    for f in [p2c[0], p2c[1], c2p[0], c2p[1]] { close(f); }
    if !ok { return why(name, b"parent saw a stale version", 0); }
    if st != 0 { return why(name, b"child status", st as u64); }
    report(name, true)
}


// ── shared-mapping semantics (lane sharedmap) ────────────────────────────────
const MAP_PRIVATE: i32 = 2;
const SEEK_DATA_: i64 = 3;
const SEEK_HOLE_: i64 = 4;
#[cfg(target_arch = "aarch64")]
const NR_FSTAT: usize = 80;
#[cfg(not(target_arch = "aarch64"))]
const NR_FSTAT: usize = 5;

/// st_blocks (512-byte units) of `fd`.
unsafe fn blocks_of(fd: i32) -> Option<u64> {
    let mut st = [0u8; 256];
    if syscall2(NR_FSTAT, fd as usize, st.as_mut_ptr() as usize) < 0 { return None; }
    Some(u64::from_le_bytes(st[64..72].try_into().unwrap()))
}

unsafe fn sig_of(st: i32) -> i32 { if st & 0x7f != 0 && st & 0x7f != 0x7f { st & 0x7f } else { 0 } }

unsafe fn mkfile(path: &[u8], pages: usize, seed: u32) -> i32 {
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return -1; }
    let m = buf();
    fill(&mut m[..pages * PS], seed, 0);
    if write(fd, m.as_ptr(), pages * PS) != (pages * PS) as isize { close(fd); return -1; }
    fd
}

/// Two processes MAP_SHARED the same file: stores are seen across them with no syscall in
/// between (parent and child poll the mapping), and by read(2) at once.
unsafe fn t_shared_two_procs() -> bool {
    let name = b"shared_two_procs";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_s2.bin\0";
    let fd = mkfile(path, 2, 50);
    if fd < 0 { return why(name, b"create", 0); }
    let map = mmap(core::ptr::null_mut(), 2 * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap", get_errno() as u64); }
    let _ = core::ptr::read_volatile(map);
    let pid = fork();
    if pid == 0 {
        // Independent mapping (own open + mmap): wait for the parent's flag, answer in page 1.
        let fd2 = open(path.as_ptr(), O_RDWR, 0);
        let m2 = mmap(core::ptr::null_mut(), 2 * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd2, 0);
        if m2 as isize == -1 { exit(3); }
        let mut spin = 0u64;
        while core::ptr::read_volatile(m2.add(100)) != 0xA1 { spin += 1; if spin > 400_000_000 { exit(4); } }
        core::ptr::write_volatile(m2.add(PS + 7), 0xB2);
        exit(0);
    }
    core::ptr::write_volatile(map.add(100), 0xA1);
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    if st != 0 { munmap(map, 2 * PS); close(fd); return why(name, b"child status", st as u64); }
    let seen = core::ptr::read_volatile(map.add(PS + 7));
    let mut b = [0u8; 1];
    pread(fd, b.as_mut_ptr(), 1, PS + 7);
    let mut a = [0u8; 1];
    pread(fd, a.as_mut_ptr(), 1, 100);
    munmap(map, 2 * PS);
    close(fd);
    unlink(path.as_ptr());
    if seen != 0xB2 { return why(name, b"parent mapping missed child store", seen as u64); }
    if b[0] != 0xB2 || a[0] != 0xA1 { return why(name, b"pread missed a mapping store", b[0] as u64); }
    report(name, true)
}

/// munmap with no msync, then fsync: the store is durable (the file read back through a fresh
/// descriptor holds it) and a MAP_PRIVATE store is not.
unsafe fn t_munmap_fsync_private() -> bool {
    let name = b"munmap_fsync_private";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_mu.bin\0";
    let fd = mkfile(path, 3, 60);
    if fd < 0 { return why(name, b"create", 0); }
    let map = mmap(core::ptr::null_mut(), 3 * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap", get_errno() as u64); }
    *map.add(PS + 33) = 0x5c;
    munmap(map, 3 * PS);
    if fsync(fd) != 0 { close(fd); return why(name, b"fsync", 0); }
    close(fd);
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    let mut b = [0u8; 1];
    pread(fd, b.as_mut_ptr(), 1, PS + 33);
    if b[0] != 0x5c { close(fd); return why(name, b"munmap+fsync store lost", b[0] as u64); }
    // MAP_PRIVATE: a store stays in the mapping; the file and a shared mapping keep the old byte.
    let fdw = open(path.as_ptr(), O_RDWR, 0);
    let sh = mmap(core::ptr::null_mut(), PS, PROT_READ | PROT_WRITE, MAP_SHARED, fdw, 0);
    let pv = mmap(core::ptr::null_mut(), PS, PROT_READ | PROT_WRITE, MAP_PRIVATE, fdw, 0);
    if sh as isize == -1 || pv as isize == -1 { close(fd); close(fdw); return why(name, b"mmap pair", get_errno() as u64); }
    let old = core::ptr::read_volatile(pv.add(5));
    core::ptr::write_volatile(pv.add(5), old ^ 0xff);
    core::ptr::write_volatile(pv.add(6), 0x11);
    let mut c = [0u8; 2];
    pread(fd, c.as_mut_ptr(), 2, 5);
    let sv = core::ptr::read_volatile(sh.add(5));
    // A later write(2) to a page the private mapping never stored to is seen; to a stored page it is not.
    let w = [0x44u8];
    pwrite(fdw, w.as_ptr(), 1, 5);
    let after = core::ptr::read_volatile(pv.add(5));
    let ok1 = c[0] == old && c[1] == pat(60, 6) && sv == old && after == old ^ 0xff;
    munmap(sh, PS); munmap(pv, PS);
    close(fd); close(fdw); unlink(path.as_ptr());
    if !ok1 { return why(name, b"MAP_PRIVATE leaked or lost its store", c[0] as u64); }
    report(name, true)
}

/// A page wholly past EOF of a shared mapping is SIGBUS (after ftruncate and at map time), the
/// partial EOF page is zeros, and growing the file again makes the page usable.
unsafe fn t_truncate_sigbus() -> bool {
    let name = b"truncate_sigbus";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_sb.bin\0";
    let fd = mkfile(path, 4, 70);
    if fd < 0 { return why(name, b"create", 0); }
    let map = mmap(core::ptr::null_mut(), 4 * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap", get_errno() as u64); }
    for i in 0..4 { *map.add(i * PS) = 1; } // fault + dirty every page
    if ftruncate(fd, PS + 100) != 0 { close(fd); return why(name, b"ftruncate", 0); }
    let mut bad = 0u32;
    for (page, write) in [(2usize, false), (3, true)] {
        let pid = fork();
        if pid == 0 {
            if write { core::ptr::write_volatile(map.add(page * PS), 9); }
            else { let _ = core::ptr::read_volatile(map.add(page * PS)); }
            exit(0);
        }
        let mut st = 0i32;
        wait4(pid, &mut st, 0, core::ptr::null_mut());
        if sig_of(st) != 7 { bad |= 1 << page; }
    }
    let tail_zero = (PS + 100..2 * PS).all(|i| *map.add(i) == 0);
    // Grow back: the former pages read zeros through the mapping and stores land in the file.
    if ftruncate(fd, 4 * PS) != 0 { close(fd); return why(name, b"grow", 0); }
    let z = *map.add(2 * PS + 5);
    *map.add(3 * PS + 1) = 0x66;
    let mut b = [0u8; 1];
    pread(fd, b.as_mut_ptr(), 1, 3 * PS + 1);
    // mmap past EOF at map time: the page beyond is SIGBUS too.
    if ftruncate(fd, PS) != 0 { close(fd); return why(name, b"shrink2", 0); }
    let m2 = mmap(core::ptr::null_mut(), 2 * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    let pid = fork();
    if pid == 0 { let _ = core::ptr::read_volatile(m2.add(PS)); exit(0); }
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    let s2 = sig_of(st);
    munmap(map, 4 * PS); munmap(m2, 2 * PS);
    close(fd); unlink(path.as_ptr());
    if bad != 0 { return why(name, b"no SIGBUS past EOF (page mask)", bad as u64); }
    if !tail_zero { return why(name, b"EOF page tail not zero", 0); }
    if z != 0 || b[0] != 0x66 { return why(name, b"after regrow", z as u64); }
    if s2 != 7 { return why(name, b"no SIGBUS past EOF at map time", s2 as u64); }
    report(name, true)
}

/// A sparse file filled through a shared mapping: reading a hole through the mapping allocates
/// nothing; stores make exactly their pages data (SEEK_DATA / SEEK_HOLE / st_blocks).
unsafe fn t_seek_after_mmap() -> bool {
    let name = b"seek_after_mmap";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_sk.bin\0";
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    if ftruncate(fd, 16 * PS) != 0 { close(fd); return why(name, b"ftruncate", 0); }
    // f2fs counts the inode's own node block in st_blocks (Linux does too): compare against it.
    let base = blocks_of(fd).unwrap_or(999);
    let map = mmap(core::ptr::null_mut(), 16 * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap", get_errno() as u64); }
    let hole_read = *map.add(5 * PS) | *map.add(12 * PS);
    let d0 = lseek(fd, 0, SEEK_DATA_ as i32) as i64;
    let b0 = blocks_of(fd).unwrap_or(999);
    *map.add(3 * PS + 1) = 7;
    *map.add(10 * PS) = 8;
    if msync(map, 16 * PS, MS_SYNC) != 0 { close(fd); return why(name, b"msync", 0); }
    let d1 = lseek(fd, 0, SEEK_DATA_ as i32) as i64;
    let h1 = lseek(fd, (3 * PS) as i64 as _, SEEK_HOLE_ as i32) as i64;
    let d2 = lseek(fd, (4 * PS) as i64 as _, SEEK_DATA_ as i32) as i64;
    let b1 = blocks_of(fd).unwrap_or(0);
    munmap(map, 16 * PS);
    close(fd); unlink(path.as_ptr());
    if hole_read != 0 { return why(name, b"hole not zero", hole_read as u64); }
    if d0 != -1 || b0 != base { return why(name, b"hole read allocated: blocks", b0); }
    if d1 != (3 * PS) as i64 || h1 != (4 * PS) as i64 || d2 != (10 * PS) as i64 { return why(name, b"seek data/hole", d1 as u64); }
    if b1 != base + 16 { return why(name, b"st_blocks after 2 stored pages", b1); }
    report(name, true)
}


/// A MAP_SHARED mapping of a descriptor opened O_RDONLY can never become writable (Linux clears VM_MAYWRITE):
/// mprotect(PROT_WRITE) is EACCES and the file is untouched; a MAP_PRIVATE one may (copy on write, file unchanged).
/// Run on the f2fs root and on tmpfs (memfs).
unsafe fn t_mprotect_eacces() -> bool {
    let name = b"mprotect_eacces";
    let mut ok = true;
    for path in [&b"/root/pc_mp.bin\0"[..], &b"/tmp/pc_mp.bin\0"[..]] {
        let fd = mkfile(path, 1, 77);
        if fd < 0 { ok = why(name, b"create", 0); continue; }
        close(fd);
        let ro = open(path.as_ptr(), O_RDONLY, 0);
        let map = mmap(core::ptr::null_mut(), PS, PROT_READ, MAP_SHARED, ro, 0);
        if map as isize == -1 { close(ro); unlink(path.as_ptr()); ok = why(name, b"mmap", get_errno() as u64); continue; }
        let r = syscall3(nr::MPROTECT, map as usize, PS, (PROT_READ | PROT_WRITE) as usize);
        let keep = syscall3(nr::MPROTECT, map as usize, PS, PROT_READ as usize);
        let want = pat(77, 5);
        let seen = core::ptr::read_volatile(map.add(5));
        munmap(map, PS);
        let pm = mmap(core::ptr::null_mut(), PS, PROT_READ, MAP_PRIVATE, ro, 0);
        let mut pr = -1isize; let mut priv_ok = false;
        if pm as isize != -1 {
            pr = syscall3(nr::MPROTECT, pm as usize, PS, (PROT_READ | PROT_WRITE) as usize);
            if pr == 0 { core::ptr::write_volatile(pm.add(5), want ^ 0xff); priv_ok = core::ptr::read_volatile(pm.add(5)) == want ^ 0xff; }
            munmap(pm, PS);
        }
        let mut b = [0u8; 1];
        pread(ro, b.as_mut_ptr(), 1, 5);
        close(ro); unlink(path.as_ptr());
        if r != -13 { ok = why(name, b"shared PROT_WRITE mprotect result", r as u64); }
        if keep != 0 || seen != want { ok = why(name, b"read-only mapping broken", keep as u64); }
        if pr != 0 || !priv_ok || b[0] != want { ok = why(name, b"private mprotect(PROT_WRITE)", pr as u64); }
    }
    if ok { report(name, true) } else { false }
}

// ── append ────────────────────────────────────────────────────────────────────
unsafe fn t_append() -> bool {
    let name = b"append";
    let path = b"/root/pc_ap.bin\0";
    unlink(path.as_ptr());
    let w = open(path.as_ptr(), O_CREAT | O_WRONLY | O_APPEND | O_TRUNC, 0o644);
    let r = open(path.as_ptr(), O_RDONLY, 0);
    if w < 0 || r < 0 { return why(name, b"open", 0); }
    let m = buf();
    let mut len = 0usize;
    for k in 0..24usize {
        let n = 700 + k * 97;
        let mut tmp = [0u8; 4096];
        fill(&mut tmp[..n], 50, len);
        // The descriptor's offset is irrelevant to O_APPEND.
        lseek(w, 0, SEEK_SET);
        if write(w, tmp.as_ptr(), n) != n as isize { close(w); close(r); return why(name, b"write", k as u64); }
        m[len..len + n].copy_from_slice(&tmp[..n]);
        len += n;
        if let Some(i) = check_file(r, len, m) { close(w); close(r); return why(name, b"reader mismatch at", i as u64); }
        if lseek(r, 0, SEEK_END) as i64 != len as i64 { close(w); close(r); return why(name, b"SEEK_END", k as u64); }
    }
    close(w); close(r);
    unlink(path.as_ptr());
    report(name, true)
}

// ── big_evict ─────────────────────────────────────────────────────────────────
/// `/proc/pcache` value of `key`.
unsafe fn pcache_val(key: &[u8]) -> Option<u64> {
    let fd = open(b"/proc/pcache\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 { return None; }
    let mut b = [0u8; 2048];
    let n = slurp(fd, &mut b);
    close(fd);
    let t = &b[..n];
    let mut i = 0;
    while i < t.len() {
        let e = t[i..].iter().position(|&c| c == b'\n').map_or(t.len(), |p| i + p);
        let line = &t[i..e];
        if line.len() > key.len() && &line[..key.len()] == key && line[key.len()] == b' ' {
            let mut v = 0u64;
            for &c in &line[key.len() + 1..] { if c.is_ascii_digit() { v = v * 10 + (c - b'0') as u64; } }
            return Some(v);
        }
        i = e + 1;
    }
    None
}

unsafe fn file_sum(path: &[u8]) -> Option<(u64, u64)> {
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 { return None; }
    let b = buf2();
    let mut sum = 0xcbf29ce484222325u64;
    let mut total = 0u64;
    loop {
        let n = read(fd, b.as_mut_ptr(), b.len());
        if n <= 0 { break; }
        for &c in &b[..n as usize] { sum = (sum ^ c as u64).wrapping_mul(0x100000001b3); }
        total += n as u64;
    }
    close(fd);
    Some((sum, total))
}

unsafe fn t_big_evict() -> bool {
    let name = b"big_evict";
    let (Some(cap), Some(ev0)) = (pcache_val(b"cap_pages"), pcache_val(b"evicted")) else {
        return why(name, b"no /proc/pcache", 0);
    };
    let em0 = pcache_val(b"emergency_evicted").unwrap_or(0);
    let cap_bytes = cap * PS as u64;
    // A file bigger than the cap when it is small (`pcache.max_mb=`);
    // otherwise big existing files under memory pressure from this process.
    let files: [&[u8]; 6] = [b"/usr/lib/firefox/libxul.so\0", b"/bin/cosmic-settings\0",
        b"/bin/cosmic-files-applet\0", b"/bin/cosmic-term\0", b"/bin/cosmic-greeter-login\0",
        b"/bin/cosmic-launcher\0"];
    let mut sums = [(0u64, 0u64); 6];
    let mut total = 0u64;
    for (i, f) in files.iter().enumerate() {
        match file_sum(f) { Some(s) => { sums[i] = s; total += s.1; } None => {} }
    }
    let mut pressure: *mut u8 = core::ptr::null_mut();
    let mut plen = 0usize;
    if total <= cap_bytes {
        // Make the cache give pages back: take most of what is free plus
        // what it could give back, touch it, and keep it while re-reading.
        let free = pcache_val(b"free_pages").unwrap_or(0) * PS as u64;
        let cached = pcache_val(b"cached_pages").unwrap_or(0) * PS as u64;
        let low = pcache_val(b"low_watermark_pages").unwrap_or(0) * PS as u64;
        let want = (free + cached / 2).saturating_sub(low + (64 << 20)) as usize & !(PS - 1);
        if want > 0 {
            pressure = mmap(core::ptr::null_mut(), want, PROT_READ | PROT_WRITE, 0x22, -1, 0);
            if pressure as isize != -1 {
                // Touch in steps and stop once the cache has given pages back
                // (plus a margin): the goal is to force eviction, not to take
                // every last frame; other consumers make the free count at
                // sampling time an overestimate, which let the OOM killer fire.
                let mut i = 0;
                let mut after = 0usize;
                while i < want {
                    *pressure.add(i) = 1; i += PS;
                    if i % (16 << 20) == 0 {
                        let e = pcache_val(b"evicted").unwrap_or(0) + pcache_val(b"emergency_evicted").unwrap_or(0);
                        if e > ev0 + em0 { after += 16 << 20; if after >= (64 << 20) { break; } }
                    }
                }
                plen = want;
            } else { pressure = core::ptr::null_mut(); }
        }
    }
    let mut ok = true;
    for (i, f) in files.iter().enumerate() {
        if sums[i].1 == 0 { continue; }
        match file_sum(f) {
            Some(s) if s == sums[i] => {}
            _ => { ok = false; why(name, b"checksum changed for file", i as u64); }
        }
    }
    if !pressure.is_null() { munmap(pressure, plen); }
    let ev = pcache_val(b"evicted").unwrap_or(0) + pcache_val(b"emergency_evicted").unwrap_or(0);
    say(name); say(b": read "); say_num(total >> 20); say(b" MiB twice, cap "); say_num(cap_bytes >> 20);
    say(b" MiB, pressure "); say_num((plen >> 20) as u64); say(b" MiB, evicted "); say_num(ev - ev0 - em0);
    say(b" pages\n");
    if ev <= ev0 + em0 { ok = false; why(name, b"nothing was evicted", 0); }
    report(name, ok)
}

// ── fsync_durable ─────────────────────────────────────────────────────────────
unsafe fn t_fsync_durable() -> bool {
    let name = b"fsync_durable";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_dur.bin\0";
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    let len = 4 * PS;
    let m = buf();
    fill(&mut m[..len], 60, 0);
    write(fd, m.as_ptr(), len);
    if fsync(fd) != 0 { close(fd); return why(name, b"fsync", 0); }
    let map = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap", 0); }
    for i in 0..PS { let b = pat(61, PS + i); *map.add(PS + i) = b; m[PS + i] = b; }
    if msync(map, len, MS_SYNC) != 0 { close(fd); return why(name, b"msync", 0); }
    munmap(map, len);
    let r = check_file(fd, len, m);
    close(fd);
    // The file stays for the host's reboot check (pcachetest verify).
    if let Some(i) = r { return why(name, b"mismatch at", i as u64); }
    report(name, true)
}

/// A store through a long-lived MAP_SHARED mapping must be written back by the
/// background flusher (no msync, mapping kept), the PTE write-protected so the
/// next store re-dirties the page (Linux's periodic writeback + page_mkclean).
unsafe fn t_bg_writeback_mapped() -> bool {
    let name = b"bg_writeback_mapped";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_bgwb.bin\0";
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 { return why(name, b"open", 0); }
    if ftruncate(fd, PS) != 0 { close(fd); return why(name, b"ftruncate", 0); }
    let map = mmap(core::ptr::null_mut(), PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap", 0); }
    let wb0 = pcache_val(b"written_back").unwrap_or(0);
    let mk0 = pcache_val(b"mkclean_ptes").unwrap_or(0);
    *map = 0x5a;
    let ts = timespec { tv_sec: 1, tv_nsec: 0 };
    let mut got = false;
    for _ in 0..30 {
        nanosleep(&ts, core::ptr::null_mut());
        if pcache_val(b"written_back").unwrap_or(0) > wb0 { got = true; break; }
    }
    if !got { munmap(map, PS); close(fd); unlink(path.as_ptr()); return why(name, b"never written back while mapped", 0); }
    let mk1 = pcache_val(b"mkclean_ptes").unwrap_or(0);
    // Re-dirty: a store after the write-back must fault and mark the page dirty.
    let d0 = pcache_val(b"dirty_pages").unwrap_or(0);
    *map = 0xa5;
    let d1 = pcache_val(b"dirty_pages").unwrap_or(0);
    let wb1 = pcache_val(b"written_back").unwrap_or(0);
    let ok_re = d1 > d0 || wb1 > wb0 + 1;
    msync(map, PS, MS_SYNC);
    munmap(map, PS);
    let mut b = [0u8; 1];
    let n = pread(fd, b.as_mut_ptr(), 1, 0);
    close(fd);
    unlink(path.as_ptr());
    if mk1 <= mk0 { return why(name, b"no PTE write-protected", 0); }
    if !ok_re { return why(name, b"store after write-back not re-dirtied", 0); }
    if n != 1 || b[0] != 0xa5 { return why(name, b"final byte wrong", b[0] as u64); }
    report(name, true)
}

// ── write-back against fork, mprotect and a busy writer ─────────────────────────
/// Write `s` to `/proc` file `path`. False: refused.
unsafe fn poke(path: &[u8], s: &[u8]) -> bool {
    let fd = open(path.as_ptr(), O_RDWR, 0);
    if fd < 0 { return false; }
    let ok = write(fd, s.as_ptr(), s.len()) == s.len() as isize;
    let c = close(fd) == 0;
    ok && c
}
/// Arm `forkhold` for this process: its next fork sleeps `us` before the child exists for the rest of the kernel.
unsafe fn arm_forkhold(us: u64) -> bool {
    let mut b = [0u8; 48];
    let mut n = 0;
    for &c in b"forkhold " { b[n] = c; n += 1; }
    for (v, sep) in [(getpid() as u64, b' '), (us, b'\n')] {
        let mut d = [0u8; 20];
        let mut i = 20;
        let mut v = v;
        loop { i -= 1; d[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
        for &c in &d[i..] { b[n] = c; n += 1; }
        b[n] = sep; n += 1;
    }
    poke(b"/proc/leandros_asfree\0", &b[..n])
}
unsafe fn msleep(ms: i64) {
    let ts = timespec { tv_sec: (ms / 1000) as _, tv_nsec: ((ms % 1000) * 1_000_000) as _ };
    nanosleep(&ts, core::ptr::null_mut());
}
/// Byte `off` of `path` as the disk has it: no mapping may be left, the clean pages are dropped first.
unsafe fn disk_byte(path: &[u8], off: usize) -> Option<u8> {
    if !poke(b"/proc/sys/vm/drop_caches\0", b"1") { return None; }
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 { return None; }
    let mut b = [0u8; 1];
    let n = pread(fd, b.as_mut_ptr(), 1, off);
    close(fd);
    if n == 1 { Some(b[0]) } else { None }
}

/// A process with a written page of a shared file mapping forks; `op` runs in a third process while the fork
/// is between its copy and the child's enqueue. Then the child runs `child` with the mapping. Returns its status.
unsafe fn fork_window(path: &[u8], op: unsafe fn(i32) -> isize, child: unsafe fn(*mut u8)) -> Result<i32, (&'static [u8], u64)> {
    let fd = mkfile(path, 1, 70);
    if fd < 0 { return Err((b"create", 0)); }
    if fsync(fd) != 0 { return Err((b"first fsync", 0)); }
    // The third process has no mapping of the file: only the forking one and its child do.
    let mut go = [0i32; 2];
    if pipe(go.as_mut_ptr()) != 0 { return Err((b"pipe", 0)); }
    let helper = fork();
    if helper == 0 {
        let mut c = [0u8; 1];
        if read(go[0], c.as_mut_ptr(), 1) != 1 { exit(9); }
        msleep(300);
        exit(if op(fd) == 0 { 0 } else { 8 });
    }
    let map = mmap(core::ptr::null_mut(), PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { return Err((b"mmap", get_errno() as u64)); }
    core::ptr::write_volatile(map.add(8), 0xA6); // the PTE is writable, the page dirty
    if !arm_forkhold(1_000_000) { return Err((b"forkhold refused", 0)); }
    let mut t0 = timespec { tv_sec: 0, tv_nsec: 0 };
    let mut t1 = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(1, &mut t0);
    write(go[1], b"g".as_ptr(), 1);
    let pid = fork();
    if pid == 0 {
        child(map);
        exit(0);
    }
    clock_gettime(1, &mut t1);
    let ms = (t1.tv_sec as i64 - t0.tv_sec as i64) * 1000 + (t1.tv_nsec as i64 - t0.tv_nsec as i64) / 1_000_000;
    let (mut st, mut hs) = (0i32, 0i32);
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    wait4(helper, &mut hs, 0, core::ptr::null_mut());
    munmap(map, PS);
    close(go[0]); close(go[1]); close(fd);
    if hs != 0 { return Err((b"helper status", hs as u64)); }
    if ms < 900 { return Err((b"the fork was not held (ms)", ms as u64)); }
    Ok(st)
}

unsafe fn store_b7(map: *mut u8) { core::ptr::write_volatile(map.add(9), 0xB7); }

unsafe fn t_fork_writeback() -> bool {
    let name = b"fork_writeback";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_fwb.bin\0";
    match fork_window(path, |fd| fsync(fd), store_b7) {
        Err((w, v)) => return why(name, w, v),
        Ok(0) => {}
        Ok(st) => return why(name, b"child status", st as u64),
    }
    let fd = open(path.as_ptr(), O_RDWR, 0);
    let r = fsync(fd);
    close(fd);
    let (a, b) = (disk_byte(path, 8), disk_byte(path, 9));
    unlink(path.as_ptr());
    if r != 0 { return why(name, b"fsync", 0); }
    if a != Some(0xA6) { return why(name, b"parent's store not on disk", a.unwrap_or(0) as u64); }
    if b != Some(0xB7) { return why(name, b"child's store lost, disk has", b.unwrap_or(0) as u64); }
    report(name, true)
}

unsafe fn t_fork_truncate() -> bool {
    let name = b"fork_truncate";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_ftr.bin\0";
    let r = fork_window(path, |fd| ftruncate(fd, 0), store_b7);
    unlink(path.as_ptr());
    match r {
        Err((w, v)) => why(name, w, v),
        Ok(st) if sig_of(st) == 7 => report(name, true),
        Ok(st) => why(name, b"the child kept a page past the end of the file, status", st as u64),
    }
}

#[cfg(target_arch = "aarch64")]
const NR_MEMFD_CREATE: usize = 279;
#[cfg(not(target_arch = "aarch64"))]
const NR_MEMFD_CREATE: usize = 319;
#[cfg(target_arch = "aarch64")]
const NR_FCNTL: usize = 25;
#[cfg(not(target_arch = "aarch64"))]
const NR_FCNTL: usize = 72;

static mut SEALED: *mut u8 = core::ptr::null_mut();

/// A two-page memfd mapped shared and writable, page 0 stored to, then sealed against future writes. (fd, mapping)
unsafe fn sealed_memfd() -> Option<(i32, *mut u8)> {
    let fd = syscall2(NR_MEMFD_CREATE, b"pcseal\0".as_ptr() as usize, 2) as i32; // MFD_ALLOW_SEALING
    if fd < 0 || ftruncate(fd, 2 * PS) != 0 { return None; }
    let m = mmap(core::ptr::null_mut(), 2 * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if m as isize == -1 { return None; }
    core::ptr::write_volatile(m, 1);
    if syscall3(NR_FCNTL, fd as usize, 1033, 0x10) != 0 { return None; } // F_ADD_SEALS, F_SEAL_FUTURE_WRITE
    Some((fd, m))
}

unsafe fn t_fork_sealed() -> bool {
    let name = b"fork_sealed";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_fsl.bin\0";
    let ops: [(&[u8], unsafe fn(i32) -> isize); 2] = [(b"write-back: child status", |fd| fsync(fd)), (b"truncate: child status", |fd| ftruncate(fd, 0))];
    for (what, op) in ops {
        let Some((fd, m)) = sealed_memfd() else { return why(name, b"sealed memfd", get_errno() as u64) };
        SEALED = m;
        let r = fork_window(path, op, |_| core::ptr::write_volatile(SEALED.add(1), 0xC8));
        unlink(path.as_ptr());
        let seen = core::ptr::read_volatile(m.add(1));
        munmap(m, 2 * PS);
        close(fd);
        match r {
            Err((w, v)) => return why(name, w, v),
            Ok(0) => {}
            Ok(st) => return why(name, what, st as u64),
        }
        if seen != 0xC8 { return why(name, b"child's store not seen by the parent", seen as u64); }
    }
    report(name, true)
}

unsafe fn t_memfd_future_seal() -> bool {
    let name = b"memfd_future_seal";
    let Some((fd, m)) = sealed_memfd() else { return why(name, b"sealed memfd", get_errno() as u64) };
    // In a child: a refused store is SIGBUS.
    let pid = fork();
    if pid == 0 { core::ptr::write_volatile(m.add(PS + 3), 0xD9); exit(0); }
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    if st != 0 { return why(name, b"store through the old mapping to a new page, status", st as u64); }
    if core::ptr::read_volatile(m.add(PS + 3)) != 0xD9 { return why(name, b"the store is not in the file", 0); }
    let w = mmap(core::ptr::null_mut(), PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if w as isize != -1 || get_errno() != 1 { return why(name, b"a new writable mapping is not EPERM", get_errno() as u64); }
    let r = mmap(core::ptr::null_mut(), PS, PROT_READ, MAP_SHARED, fd, 0);
    if r as isize == -1 { return why(name, b"a new read-only mapping", get_errno() as u64); }
    let e = syscall3(nr::MPROTECT, r as usize, PS, (PROT_READ | PROT_WRITE) as usize);
    if e != -13 { return why(name, b"mprotect of it to writable is not EACCES", (-e) as u64); }
    if pwrite(fd, b"x".as_ptr(), 1, 0) != -1 { return why(name, b"write(2) accepted", 0); }
    munmap(r, PS);
    munmap(m, 2 * PS);
    close(fd);
    report(name, true)
}

unsafe fn t_mprotect_wb() -> bool {
    let name = b"mprotect_wb";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_mpw.bin\0";
    let fd = mkfile(path, 1, 71);
    if fd < 0 { return why(name, b"create", 0); }
    let map = mmap(core::ptr::null_mut(), PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { close(fd); return why(name, b"mmap", get_errno() as u64); }
    core::ptr::write_volatile(map.add(8), 0xA6);
    syscall3(nr::MPROTECT, map as usize, PS, PROT_READ as usize);
    let r1 = fsync(fd);
    let r2 = syscall3(nr::MPROTECT, map as usize, PS, (PROT_READ | PROT_WRITE) as usize);
    core::ptr::write_volatile(map.add(9), 0xB7);
    let r3 = fsync(fd);
    munmap(map, PS);
    close(fd);
    let b = disk_byte(path, 9);
    unlink(path.as_ptr());
    if r1 != 0 || r2 != 0 || r3 != 0 { return why(name, b"fsync or mprotect", 0); }
    if b != Some(0xB7) { return why(name, b"store after mprotect lost, disk has", b.unwrap_or(0) as u64); }
    report(name, true)
}

const WB_PAGES: usize = 6144;
static mut WB_SRC: i32 = -1;
static mut WB_MAP: *mut u8 = core::ptr::null_mut();
static WB_STOP: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[repr(align(16))]
#[allow(dead_code)] // used by address
struct WbStack([u8; 32768]);
static mut WB_STACK: WbStack = WbStack([0; 32768]);

/// The storing process of `t_mprotect_wb_large`. It stores with pread(2), which fails while the page is read-only and raises no
/// signal; each page gets the same byte in the file and in `BUF`, the model.
unsafe extern "C" fn wb_storer() -> ! {
    let mut round = 0usize;
    while WB_STOP.load(core::sync::atomic::Ordering::Acquire) == 0 {
        round += 1;
        for pg in (0..WB_PAGES).rev().step_by(61) {
            let v = (round * 7 + pg) as u8 | 1;
            if pwrite(WB_SRC, &v, 1, 0) != 1 { syscall2(nr::EXIT, 1, 0); }
            if pread(WB_SRC, WB_MAP.add(pg * PS + 5), 1, 0) == 1 { buf()[pg] = v; }
        }
    }
    syscall2(nr::EXIT, 0, 0);
    loop {}
}

/// clone(CLONE_VM | SIGCHLD): `wb_storer` on `WB_STACK`.
unsafe fn wb_start() -> isize {
    let top = (&raw mut WB_STACK as *mut u8).add(32768);
    let r: isize;
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!("syscall", "test rax, rax", "jnz 2f", "xor ebp, ebp", "call r12", "ud2", "2:",
        in("r12") wb_storer as *const () as usize, inout("rax") 56isize => r, in("rdi") 0x111, in("rsi") top, in("rdx") 0, in("r10") 0, in("r8") 0,
        out("rcx") _, out("r11") _, options(nostack));
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!("svc #0", "cbnz x0, 2f", "blr x9", "brk #1", "2:",
        in("x9") wb_storer as *const () as usize, in("x8") 220, inout("x0") 0x111isize => r, in("x1") top, in("x2") 0, in("x3") 0, in("x4") 0, options(nostack));
    r
}

unsafe fn t_mprotect_wb_large() -> bool {
    let name = b"mprotect_wb_large";
    if !shared_maps_cached(name) { return true; }
    let path = b"/root/pc_mpl.bin\0";
    let len = WB_PAGES * PS;
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), O_CREAT | O_RDWR | O_TRUNC, 0o644);
    if fd < 0 || ftruncate(fd, len) != 0 { return why(name, b"create", 0); }
    WB_SRC = syscall2(NR_MEMFD_CREATE, b"pcsrc\0".as_ptr() as usize, 0) as i32;
    if WB_SRC < 0 { close(fd); return why(name, b"memfd", 0); }
    let syncer = fork();
    if syncer == 0 { loop { fsync(fd); } }
    let map = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { syscall2(nr::KILL, syncer as usize, 9); close(fd); return why(name, b"mmap", get_errno() as u64); }
    WB_MAP = map;
    for pg in 0..WB_PAGES { core::ptr::write_volatile(map.add(pg * PS + 5), 1); buf()[pg] = 1; }
    WB_STOP.store(0, core::sync::atomic::Ordering::Release);
    let storer = wb_start();
    let mut bad = 0isize;
    if storer > 0 {
        for i in 0..120 {
            // PROT_READ and PROT_NONE in turn, then writable.
            let r = syscall3(nr::MPROTECT, map as usize, len, (i & 1) as usize) | syscall3(nr::MPROTECT, map as usize, len, 3);
            if r != 0 { bad = r; break; }
            msleep(5);
        }
        WB_STOP.store(1, core::sync::atomic::Ordering::Release);
        let mut st = 0;
        wait4(storer as i32, &mut st, 0, core::ptr::null_mut());
        if st != 0 && bad == 0 { bad = st as isize; }
    }
    syscall2(nr::KILL, syncer as usize, 9);
    let mut st = 0;
    wait4(syncer, &mut st, 0, core::ptr::null_mut());
    let synced = fsync(fd);
    munmap(map, len);
    close(fd);
    close(WB_SRC);
    let mut lost = 0u64;
    let dropped = poke(b"/proc/sys/vm/drop_caches\0", b"1");
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    for pg in 0..WB_PAGES {
        let mut b = [0u8; 1];
        if pread(fd, b.as_mut_ptr(), 1, pg * PS + 5) != 1 || b[0] != buf()[pg] { lost += 1; }
    }
    close(fd);
    unlink(path.as_ptr());
    if storer <= 0 { return why(name, b"clone", (-storer) as u64); }
    if bad != 0 || synced != 0 || !dropped { return why(name, b"mprotect, storer, fsync or drop_caches", bad as u64); }
    if lost != 0 { return why(name, b"pages whose last store is not on the disk:", lost); }
    report(name, true)
}

/// Stores through fresh shared mappings while another process keeps dropping the clean pages: a write fault that finds its
/// page and then loses it to the drop must read it again, never let the store go to a page the cache has forgotten.
unsafe fn t_write_fault_dropped() -> bool {
    let name = b"write_fault_dropped";
    if !shared_maps_cached(name) { return true; }
    const N: usize = 64;
    let path = b"/root/pc_wfd.bin\0";
    let fd = mkfile(path, N, 81);
    if fd < 0 { return why(name, b"create", 0); }
    fsync(fd);
    let dfd = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_WRONLY, 0);
    if dfd < 0 { close(fd); unlink(path.as_ptr()); return why(name, b"open drop_caches", get_errno() as u64); }
    let dropper = fork();
    if dropper == 0 { loop { if write(dfd, b"1".as_ptr(), 1) != 1 { exit(1); } } }
    let now = || { let mut t = timespec { tv_sec: 0, tv_nsec: 0 }; clock_gettime(1, &mut t); t.tv_sec as i64 * 1000 + t.tv_nsec as i64 / 1_000_000 };
    let t0 = now();
    let (mut round, mut lost) = (0u64, None);
    while now() - t0 < 4000 && lost.is_none() {
        round += 1;
        let m = mmap(core::ptr::null_mut(), N * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if m as isize == -1 { lost = Some((0, get_errno() as u64)); break; }
        for i in 0..N {
            // Every other page is read first, so that both a first fault and a read-only one turned writable are raced.
            if i % 2 == 0 { let _ = core::ptr::read_volatile(m.add(i * PS)); }
            core::ptr::write_volatile(m.add(i * PS + 24) as *mut u64, round);
        }
        munmap(m, N * PS);
        // Clean and unmapped: the next drop may take them, also while the check below reads.
        if fsync(fd) != 0 { lost = Some((0, get_errno() as u64)); break; }
        for i in 0..N {
            let mut v = [0u8; 8];
            pread(fd, v.as_mut_ptr(), 8, (i * PS + 24) as _);
            if u64::from_le_bytes(v) != round { lost = Some((i, u64::from_le_bytes(v))); break; }
        }
    }
    syscall2(nr::KILL, dropper as usize, 9);
    let mut st = 0i32;
    wait4(dropper, &mut st, 0, core::ptr::null_mut());
    close(dfd);
    close(fd);
    unlink(path.as_ptr());
    say(name); say(b": rounds "); say_num(round); say(b"\n");
    if dropper < 0 || sig_of(st) != 9 { return why(name, b"the dropper ended early, status", st as u64); }
    match lost {
        None => report(name, true),
        Some((i, v)) => { say(name); say(b": page "); say_num(i as u64); say(b" round "); say_num(round); say(b"\n"); why(name, b"store lost, the file holds", v) }
    }
}

unsafe fn t_sync_hot_pages() -> bool {
    let name = b"sync_hot_pages";
    if !shared_maps_cached(name) { return true; }
    #[cfg(target_arch = "aarch64")]
    const SYS_SYNC: usize = 81;
    #[cfg(not(target_arch = "aarch64"))]
    const SYS_SYNC: usize = 162;
    const HOT: usize = 200; // pages; both write-back batch sizes (64 and 8) fit several times
    const COLD: usize = 600;
    let hot = b"/root/pc_hot.bin\0";
    let cold = b"/root/pc_cold.bin\0";
    // The page cache walks the files by inode number: the hot one must have the lower number.
    let ino = |fd: i32| { let mut st = [0u8; 256]; syscall2(NR_FSTAT, fd as usize, st.as_mut_ptr() as usize); u64::from_le_bytes(st[8..16].try_into().unwrap()) };
    let a = mkfile(hot, 1, 72);
    let b = mkfile(cold, 1, 73);
    if a < 0 || b < 0 { return why(name, b"create", 0); }
    let (hfd, cfd, cpath) = if ino(a) < ino(b) { (a, b, &cold[..]) } else { (b, a, &hot[..]) };
    if ftruncate(hfd, HOT * PS) != 0 || ftruncate(cfd, COLD * PS) != 0 { return why(name, b"ftruncate", 0); }
    let m = mmap(core::ptr::null_mut(), HOT * PS, PROT_READ | PROT_WRITE, MAP_SHARED, hfd, 0);
    let c = mmap(core::ptr::null_mut(), COLD * PS, PROT_READ | PROT_WRITE, MAP_SHARED, cfd, 0);
    if m as isize == -1 || c as isize == -1 { return why(name, b"mmap", get_errno() as u64); }
    let w = hot_writers(m, HOT);
    msleep(50);
    let (mut left, mut slow) = (0u64, 0u64);
    for round in 0..5u8 {
        for i in 0..COLD { core::ptr::write_volatile(c.add(i * PS + 5), 0x40 + round); }
        let mut t0 = timespec { tv_sec: 0, tv_nsec: 0 };
        let mut t1 = timespec { tv_sec: 0, tv_nsec: 0 };
        clock_gettime(1, &mut t0);
        syscall2(SYS_SYNC, 0, 0);
        clock_gettime(1, &mut t1);
        left = left.max(pcache_val(b"dirty_pages").unwrap_or(u64::MAX));
        slow = slow.max(((t1.tv_sec as i64 - t0.tv_sec as i64) * 1000 + (t1.tv_nsec as i64 - t0.tv_nsec as i64) / 1_000_000) as u64);
    }
    // fsync of the busy file itself ends, and says it worked.
    let hr = fsync(hfd);
    for w in w { syscall2(nr::KILL, w as usize, 9); let mut st = 0i32; wait4(w, &mut st, 0, core::ptr::null_mut()); }
    munmap(m, HOT * PS); munmap(c, COLD * PS);
    fsync(cfd);
    close(a); close(b);
    let d = disk_byte(cpath, (COLD - 1) * PS + 5);
    unlink(hot.as_ptr()); unlink(cold.as_ptr());
    say(name); say(b": slowest sync "); say_num(slow); say(b" ms, dirty pages after a sync "); say_num(left); say(b"\n");
    // The writers can have their own HOT pages dirty again (and the system a few); the COLD ones must be written.
    if left >= (HOT + 200) as u64 { return why(name, b"sync left the cold pages dirty, dirty pages", left); }
    if hr != 0 { return why(name, b"fsync of the busy file", 0); }
    if d != Some(0x44) { return why(name, b"cold page on disk", d.unwrap_or(0) as u64); }
    report(name, true)
}

/// Two processes that dirty the `pages` pages at `m` for ever, so that one is running while a sync works.
unsafe fn hot_writers(m: *mut u8, pages: usize) -> [i32; 2] {
    let mut w = [0i32; 2];
    for (k, w) in w.iter_mut().enumerate() {
        *w = fork();
        if *w == 0 {
            let mut v = 0u8;
            loop { v = v.wrapping_add(1); for i in 0..pages { core::ptr::write_volatile(m.add(i * PS + 16 + k), v); } }
        }
    }
    w
}

/// `pcachetest mmaphot <path> <secs>`: the pages of `path` stay dirty through a mapping for that long (crash-test helper:
/// a remount read-only meanwhile must fail, not lose them). Says how many of the writers a SIGBUS ended: a forced remount.
unsafe fn hot_helper(argc: i32, argv: *const *const u8) -> i32 {
    if argc < 4 { say(b"usage: pcachetest mmaphot <path> <secs>\n"); return 2; }
    const N: usize = 200;
    let fd = open(*argv.add(2), O_CREAT | O_RDWR, 0o644);
    if fd < 0 || ftruncate(fd, N * PS) != 0 { say(b"mmaphot: open failed\n"); return 1; }
    let m = mmap(core::ptr::null_mut(), N * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if m as isize == -1 { say(b"mmaphot: mmap failed\n"); return 1; }
    let a = *argv.add(3);
    let (mut secs, mut i) = (0i64, 0);
    while (*a.add(i)).is_ascii_digit() { secs = secs * 10 + (*a.add(i) - b'0') as i64; i += 1; }
    let w = hot_writers(m, N);
    say(b"MMAPHOT_READY\n");
    msleep(secs * 1000);
    let mut bus = 0;
    for w in w {
        syscall2(nr::KILL, w as usize, 9);
        let mut st = 0i32;
        wait4(w, &mut st, 0, core::ptr::null_mut());
        if st & 0x7f == 7 { bus += 1; }
    }
    say(b"MMAPHOT_SIGBUS "); say_num(bus); say(b"\nMMAPHOT_DONE\n");
    0
}

/// `pcachetest directcmp <path>`: is what the page cache holds of `path` also on the disk? Each block is read through the cache
/// and with O_DIRECT into an aligned buffer (dd's is not: EINVAL). Prints `DIRECTCMP_SAME <bytes>`, or what differs or fails.
unsafe fn direct_cmp(path: *const u8) -> i32 {
    #[cfg(target_arch = "aarch64")]
    const O_DIRECT: i32 = 0o200000;
    #[cfg(not(target_arch = "aarch64"))]
    const O_DIRECT: i32 = 0o40000;
    #[repr(align(4096))]
    struct Block([u8; PS]);
    let (mut c, mut d) = (Block([0; PS]), Block([0; PS]));
    let (cfd, dfd) = (open(path, O_RDONLY, 0), open(path, O_RDONLY | O_DIRECT, 0));
    if cfd < 0 || dfd < 0 { return !why(b"directcmp", b"open, errno", get_errno() as u64) as i32; }
    let mut off = 0usize;
    loop {
        let n = pread(cfd, c.0.as_mut_ptr(), PS, off);
        if n < 0 { return !why(b"directcmp", b"cached read, errno", get_errno() as u64) as i32; }
        let k = pread(dfd, d.0.as_mut_ptr(), PS, off);
        if k < 0 { return !why(b"directcmp", b"direct read, errno", get_errno() as u64) as i32; }
        if k != n { return !why(b"directcmp", b"direct read is shorter or longer at", off as u64) as i32; }
        let n = n as usize;
        if let Some(i) = (0..n).find(|&i| c.0[i] != d.0[i]) { return !why(b"directcmp", b"the disk differs at", (off + i) as u64) as i32; }
        off += n;
        if n < PS { break; }
    }
    close(cfd); close(dfd);
    say(b"DIRECTCMP_SAME "); say_num(off as u64); say(b"\n");
    0
}

/// `pcachetest verify`: after a hard reset, the fsync'd/msync'd file of
/// `fsync_durable` must hold exactly what was committed.
unsafe fn verify_durable() -> i32 {
    let path = b"/root/pc_dur.bin\0";
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 { say(b"verify: no file\n"); return 1; }
    let len = 4 * PS;
    let m = buf();
    fill(&mut m[..len], 60, 0);
    for i in 0..PS { m[PS + i] = pat(61, PS + i); }
    let r = check_file(fd, len, m);
    close(fd);
    match r {
        None => { say(b"verify_durable: PASS\n"); 0 }
        Some(i) => { why(b"verify_durable", b"mismatch at", i as u64); 1 }
    }
}

/// Crash-test helpers (host-driven, see the lane notes): store `tag` into
/// page 1 of `path` through a MAP_SHARED mapping, so the bytes exist only as
/// a dirty page-cache page, then
///   mmapsync <path> <tag> fsync|fdatasync|syncfs|sfr|sync — sync while still
///       mapped and print MMAPSYNC_DONE;
///   mmaphold <path> <tag> <secs> — keep the mapping for <secs> (an outside
///       `sync -d <path>` meanwhile must commit the store).
unsafe fn mmap_helper(argc: i32, argv: *const *const u8, hold: bool) -> i32 {
    #[cfg(target_arch = "aarch64")]
    const SYS_FDATASYNC: usize = 83;
    #[cfg(not(target_arch = "aarch64"))]
    const SYS_FDATASYNC: usize = 75;
    #[cfg(target_arch = "aarch64")]
    const SYS_SYNCFS: usize = 267;
    #[cfg(not(target_arch = "aarch64"))]
    const SYS_SYNCFS: usize = 306;
    #[cfg(target_arch = "aarch64")]
    const SYS_SYNC: usize = 81;
    #[cfg(not(target_arch = "aarch64"))]
    const SYS_SYNC: usize = 162;
    #[cfg(target_arch = "aarch64")]
    const SYS_SYNC_FILE_RANGE: usize = 84;
    #[cfg(not(target_arch = "aarch64"))]
    const SYS_SYNC_FILE_RANGE: usize = 277;
    if argc < 5 { say(b"usage: pcachetest mmapsync|mmaphold <path> <tag> <how|secs>\n"); return 2; }
    let arg = |i: usize| { let a = *argv.add(i); let mut n = 0; while *a.add(n) != 0 { n += 1; } core::slice::from_raw_parts(a, n) };
    let path = *argv.add(2);
    let tag = arg(3);
    let how = arg(4);
    let fd = open(path, O_CREAT | O_RDWR, 0o644);
    if fd < 0 { say(b"mmap helper: open failed\n"); return 1; }
    if ftruncate(fd, 2 * PS) != 0 { say(b"mmap helper: ftruncate failed\n"); return 1; }
    let map = mmap(core::ptr::null_mut(), 2 * PS, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if map as isize == -1 { say(b"mmap helper: mmap failed\n"); return 1; }
    for (i, &b) in tag.iter().enumerate() { *map.add(PS + i) = b; }
    *map.add(PS + tag.len()) = b'\n';
    if hold {
        let mut secs = 0u64;
        for &c in how { if c.is_ascii_digit() { secs = secs * 10 + (c - b'0') as u64; } }
        say(b"MMAPHOLD_READY\n");
        let ts = timespec { tv_sec: secs as _, tv_nsec: 0 };
        nanosleep(&ts, core::ptr::null_mut());
        return 0;
    }
    let r = match how {
        b"fsync" => fsync(fd),
        b"fdatasync" => syscall2(SYS_FDATASYNC, fd as usize, 0),
        b"syncfs" => syscall2(SYS_SYNCFS, fd as usize, 0),
        b"sfr" => syscall4(SYS_SYNC_FILE_RANGE, fd as usize, 0, 0, 7), // WAIT_BEFORE | WRITE | WAIT_AFTER
        _ => syscall2(SYS_SYNC, 0, 0),
    };
    if r != 0 { say(b"mmap helper: sync failed\n"); return 1; }
    say(b"MMAPSYNC_DONE\n");
    // Still mapped here; the kill comes before any unmap write-back.
    let ts = timespec { tv_sec: 30, tv_nsec: 0 };
    nanosleep(&ts, core::ptr::null_mut());
    0
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, _envp: *const *const u8) -> i32 {
    if argc > 1 {
        let a = *argv.add(1);
        let mut n = 0; while *a.add(n) != 0 { n += 1; }
        let arg = core::slice::from_raw_parts(a, n);
        if arg == b"verify" { return verify_durable(); }
        if arg == b"truncrace" { return if trunc::t_truncate_race() { 0 } else { 1 }; }
        if arg == b"mmapsync" { return mmap_helper(argc, argv, false); }
        if arg == b"directcmp" && argc > 2 { return direct_cmp(*argv.add(2)); }
        if arg == b"mmaphot" { return hot_helper(argc, argv); }
        if arg == b"mmaphold" { return mmap_helper(argc, argv, true); }
        if arg == b"quick" {
            let mut f = 0;
            for t in [t_write_read, t_mmap_coherent, t_mmap_clean, t_mmap_fork, t_truncate, t_unlink_open,
                      t_two_procs, t_append, t_fsync_durable, t_bg_writeback_mapped,
                      t_shared_two_procs, t_munmap_fsync_private, t_truncate_sigbus, t_seek_after_mmap, t_mprotect_eacces,
                      t_fork_writeback, t_fork_truncate, t_fork_sealed, t_memfd_future_seal, t_mprotect_wb, t_mprotect_wb_large, t_write_fault_dropped, t_sync_hot_pages, trunc::t_truncate_race] {
                if !t() { f += 1; }
            }
            say(b"--- pcachetest done ---\n");
            return f;
        }
    }
    let mut failures = 0;
    for t in [t_write_read, t_mmap_coherent, t_mmap_clean, t_mmap_fork, t_truncate, t_unlink_open,
              t_two_procs, t_append, t_fsync_durable, t_bg_writeback_mapped,
              t_shared_two_procs, t_munmap_fsync_private, t_truncate_sigbus, t_seek_after_mmap, t_mprotect_eacces,
              t_fork_writeback, t_fork_truncate, t_fork_sealed, t_memfd_future_seal, t_mprotect_wb, t_mprotect_wb_large, t_write_fault_dropped, t_sync_hot_pages, trunc::t_truncate_race, t_big_evict] {
        if !t() { failures += 1; }
    }
    let (a, c) = (pcache_val(b"cache_lock_acq").unwrap_or(0), pcache_val(b"cache_lock_contended").unwrap_or(0));
    say(b"CACHE lock acquisitions "); say_num(a); say(b" contended "); say_num(c); say(b"\n");
    say(b"--- pcachetest done ---\n");
    failures
}
