//! Phase 5: shared file mappings of a FUSE file (lane fusemmap). One daemon with two writable data files
//! ("mm" without KEEP_CACHE, "keep" with it), a DIRECT_IO file, and "peek"/"peekk" windows onto the daemon's
//! own buffers, so every test can ask what really reached the daemon. Stores through MAP_SHARED must be seen
//! by other mappers and by read(2), reach the daemon on msync / close / the background flusher, survive an
//! open of the same file by another process, and go away with a truncate (SIGBUS) or a notify INVAL_INODE;
//! MAP_PRIVATE stays private; a DIRECT_IO file cannot be shared-mapped (ENODEV).
use super::*;
use leandros_libc::syscall::syscall3;

#[cfg(target_arch = "x86_64")] mod nr5 { pub const MSYNC: usize = 26; pub const MPROTECT: usize = 10; pub const FTRUNCATE: usize = 77; pub const PREAD64: usize = 17; }
#[cfg(target_arch = "aarch64")] mod nr5 { pub const MSYNC: usize = 227; pub const MPROTECT: usize = 226; pub const FTRUNCATE: usize = 46; pub const PREAD64: usize = 67; }

const M5: &[u8] = b"/tmp/fusemnt5";
const SZ5: usize = 16384;
const N_MM: u64 = 2; const N_KEEP: u64 = 3; const N_DIO: u64 = 4; const N_PEEK: u64 = 5; const N_CTL5: u64 = 6; const N_PEEKK: u64 = 7; const N_PEEKD: u64 = 8;

static mut BUF5: [[u8; SZ5]; 3] = [[0; SZ5]; 3];
static mut SIZE5: [usize; 3] = [SZ5; 3];

fn pat5(i: usize, which: usize) -> u8 { (((i * 5 + 3) & 0xff) as u8) ^ (which as u8 * 0x11) }

fn size5(n: u64) -> u64 {
    unsafe { match n { 1 => 4096, N_MM => SIZE5[0] as u64, N_KEEP => SIZE5[1] as u64, N_DIO => SIZE5[2] as u64, N_PEEK => SIZE5[0] as u64, N_PEEKK => SIZE5[1] as u64, N_PEEKD => SIZE5[2] as u64, _ => 0 } }
}
fn node5(name: &[u8]) -> u64 {
    match name { b"mm" => N_MM, b"keep" => N_KEEP, b"dio" => N_DIO, b"peek" => N_PEEK, b"ctl" => N_CTL5, b"peekk" => N_PEEKK, b"peekd" => N_PEEKD, _ => 0 }
}
fn mode5(n: u64) -> u32 { if n == 1 { 0o040755 } else { 0o100666 } }
/// Attribute validity: the windows must always show the daemon's current size.
fn avalid(n: u64) -> u64 { if n >= N_PEEK { 0 } else { 1000 } }
unsafe fn attr5(b: &mut [u8], n: u64) {
    p64(b, 0, n); p64(b, 8, size5(n)); p64(b, 16, (size5(n) + 511) / 512);
    p32(b, 60, mode5(n)); p32(b, 64, if n == 1 { 2 } else { 1 }); p32(b, 80, 4096);
}
unsafe fn buf_of(n: u64) -> Option<usize> {
    match n { N_MM | N_PEEK => Some(0), N_KEEP | N_PEEKK => Some(1), N_DIO | N_PEEKD => Some(2), _ => None }
}
unsafe fn notify5(fd: i32, code: i32, payload: &[u8]) {
    let mut m = [0u8; 64];
    let n = 16 + payload.len();
    p32(&mut m, 0, n as u32); p32(&mut m, 4, code as u32); p64(&mut m, 8, 0);
    m[16..n].copy_from_slice(payload);
    write(fd, m.as_ptr(), n);
}

static mut FAILW5: bool = false;

unsafe fn daemon5(fd: i32, allow_mmap: bool) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 70000] = [0; 70000];
    for w in 0..3 { for i in 0..SZ5 { BUF5[w][i] = pat5(i, w); } }
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let op = u32at(rq, 4); let uniq = u64at(rq, 8); let node = u64at(rq, 16);
        let body = &rq[40..];
        let out = &mut *(&raw mut OUT);
        let mut err: i32 = 0; let mut blen = 0usize;
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 40); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 12, if allow_mmap { 1 << 30 } else { 0 }); p32(&mut out[16..], 20, 65536); if allow_mmap { p32(&mut out[16..], 32, 1 << 4); } blen = 64; }
            2 | 36 | 42 => continue,
            1 => {
                let nm = &body[..body.len() - 1];
                let t = node5(nm);
                if node != 1 || t == 0 { err = -2; } else {
                    for x in out[16..16 + 128].iter_mut() { *x = 0; }
                    p64(&mut out[16..], 0, t); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, avalid(t));
                    attr5(&mut out[16 + 40..], t); blen = 128;
                }
            }
            3 => { p64(&mut out[16..], 0, avalid(node)); attr5(&mut out[32..], node); blen = 16 + 88; }
            4 => {
                let valid = u32at(body, 0);
                if valid & 8 != 0 {
                    if let Some(w) = buf_of(node) {
                        let s = (u64at(body, 16) as usize).min(SZ5);
                        if s > SIZE5[w] { for i in SIZE5[w]..s { BUF5[w][i] = 0; } }
                        SIZE5[w] = s;
                    }
                }
                p64(&mut out[16..], 0, avalid(node)); attr5(&mut out[32..], node); blen = 16 + 88;
            }
            14 => {
                p64(&mut out[16..], 0, 50 + node);
                p32(&mut out[16..], 8, match node { N_KEEP => 2, N_DIO | N_PEEK | N_PEEKK | N_PEEKD | N_CTL5 => 1, _ => 0 });
                blen = 16;
            }
            27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            15 => {
                let (off, sz) = (u64at(body, 8) as usize, u32at(body, 16) as usize);
                if let Some(w) = buf_of(node) {
                    let e = SIZE5[w].min(off + sz);
                    if off < e { out[16..16 + e - off].copy_from_slice(&BUF5[w][off..e]); blen = e - off; }
                }
            }
            16 => {
                let (off, sz) = (u64at(body, 8) as usize, u32at(body, 16) as usize);
                let data = &body[40..40 + sz];
                if node == N_CTL5 {
                    match data.first() {
                        Some(b'M') => { for i in 0..SZ5 { BUF5[1][i] ^= 0x40; } }
                        Some(b'F') => FAILW5 = true,
                        Some(b'f') => FAILW5 = false,
                        Some(b'I') => { let mut h = [0u8; 24]; p64(&mut h, 0, N_KEEP); notify5(fd, 2, &h); }
                        _ => {}
                    }
                } else if FAILW5 && node == N_MM { err = -5;
                } else if let Some(w) = buf_of(node) {
                    if off + sz <= SZ5 {
                        BUF5[w][off..off + sz].copy_from_slice(data);
                        if off + sz > SIZE5[w] { SIZE5[w] = off + sz; }
                    } else { err = -27; }
                }
                if err == 0 { p32(&mut out[16..], 0, sz as u32); blen = 8; }
            }
            17 => { p64(&mut out[16..], 0, 100); p64(&mut out[16..], 8, 50); p64(&mut out[16..], 16, 50); p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 => {}
            25 | 18 | 20 | 29 | 30 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

unsafe fn path5(buf: &mut [u8; 80], name: &[u8]) -> *const u8 {
    buf[..M5.len()].copy_from_slice(M5); buf[M5.len()] = b'/';
    buf[M5.len() + 1..M5.len() + 1 + name.len()].copy_from_slice(name); buf[M5.len() + 1 + name.len()] = 0;
    buf.as_ptr()
}
unsafe fn open5(name: &[u8], fl: i32) -> i32 { let mut p = [0u8; 80]; open(path5(&mut p, name), fl, 0) }
/// One byte of the daemon's own buffer ("peek" = mm's, "peekk" = keep's), -errno on error.
unsafe fn peek(name: &[u8], off: usize) -> i32 {
    let f = open5(name, O_RDONLY);
    if f < 0 { return -get_errno(); }
    let mut b = [0u8; 1];
    let n = syscall4(nr5::PREAD64, f as usize, b.as_mut_ptr() as usize, 1, off);
    close(f);
    match n { 1 => b[0] as i32, 0 => -1, e => e as i32 }
}
unsafe fn pread1(f: i32, off: usize) -> i32 {
    let mut b = [0u8; 1];
    if syscall4(nr5::PREAD64, f as usize, b.as_mut_ptr() as usize, 1, off) == 1 { b[0] as i32 } else { -1 }
}
unsafe fn msync5(p: *mut u8, len: usize, fl: usize) -> isize { syscall3(nr5::MSYNC, p as usize, len, fl) }
/// ppoll of one descriptor (fd, events) without waiting.
unsafe fn poll0(p: *mut i32) -> isize {
    #[cfg(target_arch = "x86_64")] const PPOLL: usize = 271;
    #[cfg(target_arch = "aarch64")] const PPOLL: usize = 73;
    let zero = [0u64; 2];
    syscall4(PPOLL, p as usize, 1, zero.as_ptr() as usize, 0)
}
unsafe fn ctl5(c: u8) -> bool {
    let f = open5(b"ctl", O_WRONLY);
    if f < 0 { return false; }
    let n = write(f, [c].as_ptr(), 1);
    close(f);
    n == 1
}
unsafe fn read1(fd: i32) -> i32 { let mut b = [0u8; 1]; if read(fd, b.as_mut_ptr(), 1) == 1 { b[0] as i32 } else { -1 } }
unsafe fn ok_map(p: *mut u8) -> bool { p as isize != -1 && p as usize != 0 }
unsafe fn pat_ok5(p: *mut u8, off: usize, n: usize, which: usize) -> bool {
    (0..n).all(|k| *p.add(off + k) == pat5(off + k, which))
}

pub unsafe fn phase5() {
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { verdict(b"fuse5_open_dev", false); return; }
    let mut mp = [0u8; 80]; mp[..M5.len()].copy_from_slice(M5);
    mkdir(mp.as_ptr(), 0o755);
    let dpid = fork();
    if dpid == 0 { daemon5(fd, false); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"fuse5fs\0".as_ptr(), mp.as_ptr(), b"fuse.fuse5fs\0".as_ptr(), 2, opts.as_ptr());
    close(fd);
    verdict(b"fuse5_mount", r == 0);
    if r != 0 { kill_child(dpid); return; }

    // A shared writable mapping shows the file's bytes (the fault reads through the FUSE_READ path).
    {
        let f = open5(b"mm", O_RDWR);
        let p = mmap(core::ptr::null_mut(), SZ5, 3, 1, f, 0);
        verdict(b"fuse5_shared_map_reads_file", ok_map(p) && pat_ok5(p, 0, 64, 0) && pat_ok5(p, 4090, 16, 0) && pat_ok5(p, 12000, 64, 0));
        // A store is what read(2) sees, through the same descriptor and through a second open of the file
        // (which, without KEEP_CACHE, drops and re-reads the cache: the dirty page must be written, not lost).
        if ok_map(p) {
            *p.add(300) = b'R';
            let a = pread1(f, 300);
            let f2 = open5(b"mm", O_RDONLY);
            let b = pread1(f2, 300);
            close(f2);
            verdict(b"fuse5_store_visible_to_read", a == b'R' as i32 && b == b'R' as i32);
            // store + msync(MS_SYNC): the daemon's own buffer has it
            *p.add(400) = b'S';
            let rc = msync5(p, SZ5, 4);
            verdict(b"fuse5_msync_reaches_daemon", rc == 0 && peek(b"peek", 400) == b'S' as i32);
            munmap(p, SZ5);
        } else { verdict(b"fuse5_store_visible_to_read", false); verdict(b"fuse5_msync_reaches_daemon", false); }
        close(f);
    }

    // store + munmap + close: the data reaches the daemon (FLUSH writes the dirty page back)
    {
        let f = open5(b"mm", O_RDWR);
        let q = mmap(core::ptr::null_mut(), SZ5, 3, 1, f, 0);
        let ok = ok_map(q);
        if ok { *q.add(500) = b'U'; munmap(q, SZ5); }
        close(f);
        verdict(b"fuse5_munmap_close_reaches_daemon", ok && peek(b"peek", 500) == b'U' as i32);
    }

    // store + munmap, descriptor kept open: the background flusher writes the dirty page back
    {
        let f = open5(b"mm", O_RDWR);
        let q = mmap(core::ptr::null_mut(), SZ5, 3, 1, f, 0);
        let mut ok = false;
        if ok_map(q) {
            *q.add(700) = b'F';
            munmap(q, SZ5);
            let mut waited = 0;
            while waited < 16_000 { if peek(b"peek", 700) == b'F' as i32 { ok = true; break; } usleep(250_000); waited += 250; }
        }
        verdict(b"fuse5_flusher_writes_unmapped_dirty", ok);
        close(f);
    }

    // two processes map the same file and see each other's stores (also across an open of the file by the second one)
    {
        let f = open5(b"mm", O_RDWR);
        let p = mmap(core::ptr::null_mut(), SZ5, 3, 1, f, 0);
        let mut ok = ok_map(p);
        if ok {
            *p.add(50) = b'Q';
            let (mut a, mut b) = ([0i32; 2], [0i32; 2]);
            pipe(a.as_mut_ptr()); pipe(b.as_mut_ptr());
            let pid = fork();
            if pid == 0 {
                let f2 = open5(b"mm", O_RDWR);
                let p2 = mmap(core::ptr::null_mut(), SZ5, 3, 1, f2, 0);
                if !ok_map(p2) { exit(1); }
                if *p2.add(50) != b'Q' { exit(2); }
                write(b[1], b"1".as_ptr(), 1);
                if read1(a[0]) < 0 { exit(3); }
                if *p2.add(60) != b'Z' { exit(4); }
                *p2.add(70) = b'Y';
                write(b[1], b"3".as_ptr(), 1);
                exit(0);
            }
            if read1(b[0]) < 0 { ok = false; }
            *p.add(60) = b'Z';
            write(a[1], b"2".as_ptr(), 1);
            if read1(b[0]) < 0 { ok = false; }
            let seen = *p.add(70) == b'Y' && *p.add(50) == b'Q';
            let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
            say(b"  fuse5 two-proc child status="); num(st as i64); say(b"\n");
            ok = ok && seen && st == 0;
            close(a[0]); close(a[1]); close(b[0]); close(b[1]);
            munmap(p, SZ5);
        }
        close(f);
        verdict(b"fuse5_two_processes_see_each_others_stores", ok);
    }

    // A process that stores all the time while another one opens the file (no KEEP_CACHE: each open drops the cached
    // pages) and drops the caches: no store may go back to what the daemon had before.
    for (what, drop) in [(&b"fuse5_store_survives_opens"[..], false), (&b"fuse5_store_survives_drop_caches"[..], true)] {
        let f = open5(b"mm", O_RDWR);
        let p = mmap(core::ptr::null_mut(), SZ5, 3, 1, f, 0);
        let mut ok = ok_map(p);
        if ok {
            let mut s = [0i32; 2];
            pipe(s.as_mut_ptr());
            let pid = fork();
            if pid == 0 {
                let w = p.add(4096) as *mut u32;
                let mut fds = [s[0], 1]; // struct pollfd { fd, events = POLLIN, revents }
                let mut v = 0u32;
                loop {
                    for _ in 0..500 {
                        v = v.wrapping_add(1);
                        core::ptr::write_volatile(w, v);
                        for _ in 0..50 { if core::ptr::read_volatile(w) != v { exit(5); } }
                    }
                    fds[1] = 1;
                    if poll0(fds.as_mut_ptr()) > 0 { break; }
                }
                core::ptr::write_volatile(p.add(900), b'W');
                exit(if msync5(p, SZ5, 4) == 0 { 0 } else { 6 });
            }
            for _ in 0..if drop { 30 } else { 400 } {
                if drop {
                    let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
                    ok = ok && d >= 0 && write(d, b"3".as_ptr(), 1) == 1;
                    close(d);
                    usleep(2_000);
                } else { close(open5(b"mm", O_RDONLY)); }
            }
            write(s[1], b"x".as_ptr(), 1);
            let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
            say(b"  fuse5 storing child status="); num(st as i64); say(b"\n");
            ok = ok && st == 0 && peek(b"peek", 900) == b'W' as i32;
            close(s[0]); close(s[1]);
            munmap(p, SZ5);
        }
        close(f);
        verdict(what, ok);
    }

    // drop_caches all the time while a file is opened, mapped, written through the mapping and closed again and again:
    // the drop finds it closed and must not take the page that is written a moment later. Each store reaches the daemon.
    {
        let pid = fork();
        if pid == 0 {
            loop {
                let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
                if d < 0 || write(d, b"3".as_ptr(), 1) != 1 { exit(1); }
                close(d);
            }
        }
        let (mut done, mut lost, mut first) = (0, 0, (0, 0));
        for i in 0..400u32 {
            let f = open5(b"mm", O_RDWR);
            let p = mmap(core::ptr::null_mut(), SZ5, 3, 1, f, 0);
            if !ok_map(p) { close(f); break; }
            let v = i as u8 ^ 0xa5;
            *p.add(8192 + 77) = v;
            munmap(p, SZ5);
            close(f);
            let got = peek(b"peek", 8192 + 77);
            if got != v as i32 { if lost == 0 { first = (i, got); } lost += 1; }
            done += 1;
        }
        let mut st = 0i32;
        let runs = wait4(pid, &mut st, 1, core::ptr::null_mut()) == 0;
        kill_child(pid);
        say(b"  fuse5 stores="); num(done); say(b" lost="); num(lost);
        // The store before it (round - 1, xor 165): an older WRITE came after the newer one.
        if lost != 0 { say(b" first: round "); num(first.0 as i64); say(b" found "); num(first.1 as i64); }
        say(b"\n");
        verdict(b"fuse5_open_store_close_vs_drop_caches", runs && done == 400 && lost == 0);
    }

    // The inodes are dropped between the steps of a call by path (LOOKUP, then GETATTR, ACCESS or OPEN): the name is looked up
    // again, and nobody sees ESTALE for a file that is there. Three that drop, so that one drop comes right after the other.
    {
        let mut dr = [0i32; 3];
        for d in dr.iter_mut() {
            *d = fork();
            if *d == 0 {
                loop {
                    let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
                    if d < 0 || write(d, b"3".as_ptr(), 1) != 1 { exit(1); }
                    close(d);
                }
            }
        }
        let (mut bad, mut first) = ([0i64; 3], 0);
        let mut p = [0u8; 80];
        path5(&mut p, b"peek");
        for _ in 0..3000 {
            let mut st = [0u8; 256];
            let r = syscall4(SYS_NEWFSTATAT, AT_FDCWD as usize, p.as_ptr() as usize, st.as_mut_ptr() as usize, 0);
            if r != 0 { if first == 0 { first = -r as i32; } bad[0] += 1; }
            let r = access_rc(&p, 4);
            if r != 0 { if first == 0 { first = -r as i32; } bad[1] += 1; }
            let f = open5(b"peek", O_RDONLY);
            if f < 0 { if first == 0 { first = get_errno(); } bad[2] += 1; } else { close(f); }
        }
        let mut runs = true;
        for d in dr { let mut st = 0i32; runs &= wait4(d, &mut st, 1, core::ptr::null_mut()) == 0; kill_child(d); }
        say(b"  of 3000 failed: stat="); num(bad[0]); say(b" access="); num(bad[1]); say(b" open="); num(bad[2]);
        say(b" first errno="); num(first as i64); say(b"\n");
        verdict(b"fuse5_by_path_vs_drop_caches", runs && bad == [0; 3]);
    }

    // MAP_PRIVATE stays private: the store is local, read(2) and shared mappers see the file's byte, and nothing is written back
    {
        let f = open5(b"mm", O_RDWR);
        let q = mmap(core::ptr::null_mut(), 8192, 3, 2, f, 0);
        let s = mmap(core::ptr::null_mut(), 8192, 3, 1, f, 0);
        let mut ok = ok_map(q) && ok_map(s);
        if ok {
            let exp = pat5(600, 0);
            *q.add(600) = exp ^ 0xff;
            ok = *q.add(600) == exp ^ 0xff && *s.add(600) == exp && pread1(f, 600) == exp as i32;
            msync5(s, 8192, 4);
            ok = ok && peek(b"peek", 600) == exp as i32;
        }
        if ok_map(q) { munmap(q, 8192); }
        if ok_map(s) { munmap(s, 8192); }
        close(f);
        verdict(b"fuse5_private_mapping_stays_private", ok);
    }

    // truncate below a mapped page: SIGBUS in a process that had it resident
    {
        let f = open5(b"mm", O_RDWR);
        let p = mmap(core::ptr::null_mut(), 8192, 3, 1, f, 0);
        let mut ok = ok_map(p);
        if ok {
            let _ = *p.add(4096);
            let (mut a, mut b) = ([0i32; 2], [0i32; 2]);
            pipe(a.as_mut_ptr()); pipe(b.as_mut_ptr());
            let pid = fork();
            if pid == 0 {
                let _ = core::ptr::read_volatile(p.add(4096));
                write(b[1], b"1".as_ptr(), 1);
                if read1(a[0]) < 0 { exit(3); }
                let v = core::ptr::read_volatile(p.add(4096));
                exit(if v == 0 { 5 } else { 6 });
            }
            read1(b[0]);
            let r = syscall2(nr5::FTRUNCATE, f as usize, 4096);
            write(a[1], b"2".as_ptr(), 1);
            let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
            say(b"  fuse5 truncate child status="); num(st as i64); say(b"\n");
            ok = r == 0 && (st & 0x7f) == 7;
            close(a[0]); close(a[1]); close(b[0]); close(b[1]);
            syscall2(nr5::FTRUNCATE, f as usize, SZ5);
            munmap(p, 8192);
        }
        close(f);
        verdict(b"fuse5_truncate_sigbus", ok);
    }

    // DIRECT_IO: MAP_SHARED is ENODEV, MAP_PRIVATE reads the file
    {
        let f = open5(b"dio", O_RDONLY);
        let s = mmap(core::ptr::null_mut(), 4096, 1, 1, f, 0);
        verdict(b"fuse5_direct_io_shared_enodev", !ok_map(s) && get_errno() == 19);
        let q = mmap(core::ptr::null_mut(), 4096, 1, 2, f, 0);
        verdict(b"fuse5_direct_io_private_reads", ok_map(q) && pat_ok5(q, 0, 64, 2) && pat_ok5(q, 4000, 90, 2));
        if ok_map(q) { munmap(q, 4096); }
        close(f);
    }

    // a read-only descriptor's MAP_SHARED mapping can never be made writable (VM_MAYWRITE cleared)
    {
        let f = open5(b"mm", O_RDONLY);
        let p = mmap(core::ptr::null_mut(), 4096, 1, 1, f, 0);
        let mut ok = ok_map(p);
        if ok { ok = syscall3(nr5::MPROTECT, p as usize, 4096, 3) == -13; munmap(p, 4096); }
        close(f);
        verdict(b"fuse5_mprotect_write_on_rdonly_shared_eacces", ok);
    }

    // FUSE_NOTIFY_INVAL_INODE: a KEEP_CACHE file's mapped page is replaced when the daemon says its data changed
    {
        let f = open5(b"keep", O_RDONLY);
        let p = mmap(core::ptr::null_mut(), 4096, 1, 1, f, 0);
        let mut ok = ok_map(p);
        if ok {
            let v0 = *p.add(0);
            ok = v0 == pat5(0, 1);
            ctl5(b'M');
            let stale = *p.add(0) == v0;
            ctl5(b'I');
            ok = ok && stale && *p.add(0) == v0 ^ 0x40 && pread1(f, 0) == (v0 ^ 0x40) as i32;
            munmap(p, 4096);
        }
        close(f);
        verdict(b"fuse5_notify_inval_replaces_mapped_page", ok);
    }

    // msync(MS_ASYNC) starts write-back: the daemon sees the WRITE with no fsync/MS_SYNC
    {
        let f = open5(b"mm", O_RDWR);
        let p = mmap(core::ptr::null_mut(), 4096, 3, 1, f, 0);
        let mut ok = ok_map(p);
        if ok {
            let old = peek(b"peek", 100);
            *p.add(100) = (old as u8) ^ 0x5a;
            ok = old >= 0 && msync5(p, 4096, 1) == 0 && peek(b"peek", 100) == (old as u8 ^ 0x5a) as i32;
            munmap(p, 4096);
        }
        close(f);
        verdict(b"fuse5_msync_async_starts_writeback", ok);
    }

    // msync(MS_ASYNC) over a failing write-back reports nothing and leaves the error for the next MS_SYNC
    {
        let f = open5(b"mm", O_RDWR);
        let p = mmap(core::ptr::null_mut(), 4096, 3, 1, f, 0);
        let mut ok = ok_map(p);
        if ok {
            ctl5(b'F'); // before the store: the 5 s flusher must not write the page out first
            *p.add(120) = b'E';
            let a = msync5(p, 4096, 1);
            ctl5(b'f');
            let s = msync5(p, 4096, 4);
            let s2 = msync5(p, 4096, 4);
            // the failed page is clean (Linux): MS_ASYNC reports nothing, the first MS_SYNC reports the EIO once
            ok = a == 0 && s == -5 && s2 == 0;
            munmap(p, 4096);
        }
        close(f);
        verdict(b"fuse5_msync_async_keeps_error_for_sync", ok);
    }

    // every mapping gone: the mount can go (the handles the mappings kept are released)
    let mut um = -1;
    for _ in 0..40 { um = umount2(mp.as_ptr(), 0); if um == 0 { break; } usleep(100_000); }
    verdict(b"fuse5_umount_after_unmap", um == 0);
    kill_child(dpid);
}

#[cfg(target_arch = "aarch64")] const SYS_GETPPID5: usize = 173;
#[cfg(target_arch = "x86_64")]  const SYS_GETPPID5: usize = 110;

/// A watchdog child: kills its parent after `secs` seconds, so a hang (a fault that never completes) fails fast
/// instead of running into the harness timeout. Stop it with `kill_child`.
unsafe fn watchdog5(secs: u32) -> i32 {
    let w = fork();
    if w == 0 {
        for _ in 0..secs * 10 { usleep(100_000); }
        let pp = syscall1(SYS_GETPPID5, 0);
        syscall2(crate::SYS_KILL, pp as usize, 9);
        exit(0);
    }
    w
}

/// A second mount whose daemon negotiates FUSE_DIRECT_IO_ALLOW_MMAP: a DIRECT_IO file may be shared-mapped.
pub unsafe fn phase5_dio_mmap() {
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { verdict(b"fuse5_dio_open_dev", false); return; }
    let mut mp = [0u8; 80]; mp[..M5.len()].copy_from_slice(M5);
    let dpid = fork();
    if dpid == 0 { daemon5(fd, true); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"fuse5fs\0".as_ptr(), mp.as_ptr(), b"fuse.fuse5fs\0".as_ptr(), 2, opts.as_ptr());
    close(fd);
    verdict(b"fuse5_dio_mount", r == 0);
    if r != 0 { kill_child(dpid); return; }
    {
        let wd = watchdog5(30);
        let f = open5(b"dio", O_RDWR);
        let p = mmap(core::ptr::null_mut(), 4096, 3, 1, f, 0);
        let mut ok = ok_map(p) && pat_ok5(p, 0, 64, 2) && pat_ok5(p, 4000, 90, 2);
        verdict(b"fuse5_dio_allow_mmap_shared_reads", ok);
        if ok_map(p) {
            let old = peek(b"peekd", 7);
            *p.add(7) = (old as u8) ^ 0x33;
            ok = old >= 0 && msync5(p, 4096, 4) == 0 && peek(b"peekd", 7) == (old as u8 ^ 0x33) as i32;
            munmap(p, 4096);
        } else { ok = false; }
        verdict(b"fuse5_dio_allow_mmap_store_msync", ok);
        // A store through a shared mapping, no msync: a direct pread of the same fd sees it.
        let p = mmap(core::ptr::null_mut(), 4096, 3, 1, f, 0);
        let mut ok2 = false;
        if ok_map(p) {
            let old = pread1(f, 11);
            *p.add(11) = (old as u8) ^ 0x5a;
            ok2 = old >= 0 && pread1(f, 11) == (old as u8 ^ 0x5a) as i32;
            munmap(p, 4096);
        }
        verdict(b"fuse5_dio_pread_sees_mmap_store", ok2);
        // The daemon's data changes behind the cache: a new shared mapping shows it.
        let p = mmap(core::ptr::null_mut(), 4096, 3, 1, f, 0);
        let mut ok3 = false;
        if ok_map(p) {
            let old = p.add(500).read_volatile();
            munmap(p, 4096);
            let w = open5(b"peekd", O_RDWR);
            let new = [old ^ 0x11];
            ok3 = w >= 0 && lseek(w, 500, 0) == 500 && write(w, new.as_ptr(), 1) == 1;
            if w >= 0 { close(w); }
            let p = mmap(core::ptr::null_mut(), 4096, 3, 1, f, 0);
            ok3 = ok3 && ok_map(p) && p.add(500).read_volatile() == new[0];
            if ok_map(p) { munmap(p, 4096); }
        }
        verdict(b"fuse5_dio_new_shared_map_is_fresh", ok3);
        close(f);
        if wd > 0 { kill_child(wd); }
    }
    let mut um = -1;
    for _ in 0..40 { um = umount2(mp.as_ptr(), 0); if um == 0 { break; } usleep(100_000); }
    verdict(b"fuse5_dio_umount", um == 0);
    kill_child(dpid);
}
