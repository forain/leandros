//! Phase 12: signals and the dirty share. A signal with a handler does not end the wait for a request, read by the daemon (it
//! gets one INTERRUPT) or not; a signal that ends the process ends the wait and takes back a request that was not read; a daemon
//! that answers no WRITE holds a writer at the mount's share of dirty pages. A page fault waits for its READ like that too, and the
//! daemon hears nothing; a process that is ended there reports the signal, not SIGBUS. No FORGET names a file that is open.
//! A reader that waits for a page another one's READ will bring can be ended. A request that hands out nodes or a handle and is
//! answered after its caller has ended leaves the daemon no lookup and no open handle.
use super::*;
use leandros_libc::syscall::{syscall4, syscall5};

#[cfg(target_arch = "x86_64")] mod nr { pub const SIGACTION: usize = 13; pub const PREAD64: usize = 17; pub const PPOLL: usize = 271; pub const MKNODAT: usize = 259; pub const SYMLINKAT: usize = 266; pub const LINKAT: usize = 265; pub const GETDENTS: usize = 217; }
#[cfg(target_arch = "aarch64")] mod nr { pub const SIGACTION: usize = 134; pub const PREAD64: usize = 67; pub const PPOLL: usize = 73; pub const MKNODAT: usize = 33; pub const SYMLINKAT: usize = 36; pub const LINKAT: usize = 37; pub const GETDENTS: usize = 61; }
#[cfg(target_arch = "x86_64")] core::arch::global_asm!(".globl fuse12_restorer", "fuse12_restorer:", "mov eax, 15", "syscall");
#[cfg(target_arch = "aarch64")] core::arch::global_asm!(".globl fuse12_restorer", "fuse12_restorer:", "mov x8, #139", "svc #0");
extern "C" { fn fuse12_restorer(); }

const M12: &[u8] = b"/tmp/fusemnt12\0";
const F12: &[u8] = b"/tmp/fusemnt12/f\0";
const R12: &[u8] = b"/tmp/fusemnt12/r\0"; // node 3, one page of 'R'
const D12: &[u8] = b"/tmp/fusemnt12/new\0";
const L12: &[u8] = b"/tmp/fusemnt12/l\0";
const C12: &[u8] = b"/tmp/fusemnt12/c\0";
const N12: &[u8] = b"/tmp/fusemnt12/n\0";
const SHARE: usize = 0x400_0000; // the most the writer tries, 4 KiB at a time, over and over in a file of that size
/// Shared with the daemon: 0 = answer MKDIR and WRITE only when this is 0, 1 = MKDIRs read, 2 = INTERRUPTs of the held MKDIR,
/// 3 = read nothing while this is 1, 4 = it reads nothing now, 5 = handler runs, 6 = 4 KiB blocks written, 7 = WRITEs read,
/// 8 = READs held while 0 is not 0, 9 = INTERRUPTs of one, 10 = times node 3 was open without a lookup left, 19 = FORGETs
/// of more lookups of it than there were, 20 = FORGETs that came while it was open and left it some, 21 = "p..." looked up,
/// 11 = the opcode to hold for "l" (node 20), "c" and "n" (node 21) and the list of the root ("l") until this is 0, 12 = held ones, 13 and 14 = lookups and open handles
/// of node 20, 15 and 16 = those of node 21, 17 = an open one of these was forgotten,
/// 18 = late answers sent.
static mut SH: *mut u32 = core::ptr::null_mut();
unsafe fn sh(i: usize) -> u32 { SH.add(i).read_volatile() }
unsafe fn set(i: usize, v: u32) { SH.add(i).write_volatile(v); }
unsafe extern "C" fn on_usr1(_: i32) { set(5, sh(5) + 1); }
unsafe fn catch_usr1() { handle(10, on_usr1); }
/// Set the handler of `sig`.
pub unsafe fn handle(sig: usize, handler: unsafe extern "C" fn(i32)) -> bool {
    let act = [handler as *const () as usize, 0x0400_0000, fuse12_restorer as *const () as usize, 0]; // SA_RESTORER, no SA_RESTART
    syscall4(nr::SIGACTION, sig, act.as_ptr() as usize, 0, 8) == 0
}

unsafe fn attr12(b: &mut [u8], n: u64) {
    p64(b, 0, n); p64(b, 8, if n == 2 { SHARE as u64 } else { 4096 }); p32(b, 60, match n { 2 => 0o100666, 3 | 20 | 21 => 0o100644, _ => 0o040755 }); p32(b, 64, 1); p32(b, 80, 4096);
}

/// The node (20, 21) a request hands out or opens. 0: another request.
unsafe fn gives(op: u32, node: u64, body: &[u8]) -> u64 {
    match op {
        14 if node >= 20 => node,
        1 if body == b"l\0" => 20,
        35 if body.ends_with(b"c\0") => 21,
        8 | 9 if body.ends_with(b"n\0") => 21,
        6 if body.starts_with(b"n\0") => 21,
        13 if body.ends_with(b"n\0") => u64at(body, 0),
        44 if u64at(body, 8) == 0 => 20,
        _ => 0,
    }
}

/// The answer to such a request, counted; its length.
unsafe fn give(out: &mut [u8], op: u32, n: u64) -> usize {
    let i = 13 + (n as usize - 20) * 2;
    for x in out.iter_mut() { *x = 0; }
    if op != 14 { set(i, sh(i) + 1); p64(&mut out[16..], 0, n); attr12(&mut out[56..], n); }
    match op { 9 => p32(&mut out[56..], 60, 0o040755), 6 => p32(&mut out[56..], 60, 0o120777), 8 => p32(&mut out[56..], 60, 0o100644), _ => {} }
    if op == 14 || op == 35 { set(i + 1, sh(i + 1) + 1); }
    match op {
        1 | 6 | 8 | 9 | 13 => 128,
        // one entry: ino, off, namelen, type (DT_REG), name
        44 => { p64(&mut out[144..], 0, n); p64(&mut out[144..], 8, 1); p32(&mut out[144..], 16, 1); p32(&mut out[144..], 20, 8); out[168] = b'l'; 160 }
        14 => { p64(&mut out[16..], 0, 5); 16 }
        _ => { p64(&mut out[144..], 0, 5); 144 }
    }
}
unsafe fn forgot(n: u64, by: u64) {
    if n != 20 && n != 21 { return; }
    let i = 13 + (n as usize - 20) * 2;
    set(i, sh(i).wrapping_sub(by as u32));
    if sh(i) == 0 && sh(i + 1) != 0 { set(17, 1); }
}

/// The daemon was told to forget `by` lookups of node 3 of the `have` it gave out; what is left. While the file is open that may be
/// some, but not all: a FORGET of the lookups before can come after a new LOOKUP and OPEN, as on Linux.
unsafe fn forgot3(have: u64, by: u64, open: bool) -> u64 {
    if by > have { set(19, sh(19) + 1); }
    let left = have.saturating_sub(by);
    if open { let i = if left == 0 { 10 } else { 20 }; set(i, sh(i) + 1); }
    left
}

unsafe fn daemon12(fd: i32) -> ! {
    static mut REQ: [u8; 140000] = [0; 140000];
    static mut OUT: [u8; 8192] = [0; 8192];
    static mut KEPT: [(u64, u32); 4096] = [(0, 0); 4096];
    let (mut kept, mut mk) = (0usize, 0u64);
    let (mut rd, mut open3, mut looked3) = (0u64, 0i32, 0u64);
    let mut late = (0u64, 0u32, 0u64);
    let answer = |out: &mut [u8], uniq: u64, err: i32, blen: usize| {
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    };
    let page = |out: &mut [u8]| for x in out[16..16 + 4096].iter_mut() { *x = b'R'; };
    let made = |out: &mut [u8]| { for x in out.iter_mut() { *x = 0; } p64(&mut out[16..], 0, 9); attr12(&mut out[56..], 9); };
    loop {
        let out = &mut *(&raw mut OUT);
        set(4, sh(3));
        if sh(3) != 0 { usleep(5_000); continue; }
        if sh(11) == 0 && late.0 != 0 { let n = give(out, late.1, late.2); answer(out, late.0, 0, n); late.0 = 0; set(18, sh(18) + 1); }
        if sh(0) == 0 {
            if mk != 0 { made(out); answer(out, mk, 0, 128); mk = 0; }
            if rd != 0 { page(out); answer(out, rd, 0, 4096); rd = 0; }
            for i in 0..kept { let (u, n) = KEPT[i]; p64(&mut out[16..], 0, n as u64); answer(out, u, 0, 8); }
            kept = 0;
        }
        let mut pf = [0u8; 8];
        pf[0..4].copy_from_slice(&fd.to_le_bytes()); pf[4] = 1;
        let ts = [0i64, 10_000_000];
        if syscall5(nr::PPOLL, pf.as_mut_ptr() as usize, 1, ts.as_ptr() as usize, 0, 0) <= 0 || sh(3) != 0 { continue; }
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 140000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let body = &rq[40..];
        for x in out[..256].iter_mut() { *x = 0; }
        let (mut err, mut blen) = (0i32, 0usize);
        match op {
            // INIT: FUSE_WRITEBACK_CACHE, FUSE_DO_READDIRPLUS
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 12, 1 << 16 | 1 << 13); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 => { forgot(node, u64at(body, 0)); if node == 3 { looked3 = forgot3(looked3, u64at(body, 0), open3 > 0); } continue }
            42 => {
                for i in 0..(u32at(body, 0) as usize).min((body.len() - 8) / 16) {
                    let (n, by) = (u64at(body, 8 + i * 16), u64at(body, 16 + i * 16));
                    forgot(n, by);
                    if n == 3 { looked3 = forgot3(looked3, by, open3 > 0); }
                }
                continue
            }
            // (a READ that is interrupted fails, as a daemon may let it)
            36 => { let u = u64at(body, 0); if u == mk { set(2, sh(2) + 1); } if u == rd && rd != 0 { set(9, sh(9) + 1); rd = 0; answer(out, u, -4, 0); } continue }
            _ if gives(op, node, body) != 0 => {
                let n = gives(op, node, body);
                if sh(11) == op { late = (uniq, op, n); set(12, sh(12) + 1); continue; }
                blen = give(out, op, n);
            }
            // "p" and five digits: directories from node 1000 on
            1 if body.len() == 7 && body[0] == b'p' => {
                let n = 1000 + body[1..6].iter().fold(0u64, |n, c| n * 10 + c.wrapping_sub(b'0') as u64);
                set(21, sh(21) + 1);
                p64(&mut out[16..], 0, n); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000); attr12(&mut out[56..], n); blen = 128;
            }
            1 if body == b"r\0" => { looked3 += 1; p64(&mut out[16..], 0, 3); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000); attr12(&mut out[56..], 3); blen = 128; }
            1 if body == b"f\0" => { p64(&mut out[16..], 0, 2); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000); attr12(&mut out[56..], 2); blen = 128; }
            1 => err = -2,
            9 => { set(1, sh(1) + 1); mk = uniq; if sh(0) != 0 { continue; } made(out); mk = 0; blen = 128; }
            3 | 4 => { p64(&mut out[16..], 0, 1000); attr12(&mut out[32..], node); blen = 104; }
            14 | 27 => { if node == 3 { open3 += 1; if looked3 == 0 { set(10, sh(10) + 1); } } p64(&mut out[16..], 0, 1); blen = 16; }
            15 if node == 3 && u64at(body, 8) < 4096 => { if sh(0) != 0 { rd = uniq; set(8, sh(8) + 1); continue; } page(out); blen = 4096; }
            15 => {}
            18 if node == 3 => open3 -= 1,
            18 if node >= 20 => { let i = 14 + (node as usize - 20) * 2; set(i, sh(i).wrapping_sub(1)); }
            16 => {
                let n = u32at(body, 16);
                set(7, sh(7) + 1);
                if sh(0) != 0 && kept < 4096 { KEPT[kept] = (uniq, n); kept += 1; continue; }
                p64(&mut out[16..], 0, n as u64); blen = 8;
            }
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            25 | 18 | 20 | 28 | 29 | 38 | 44 => {}
            _ => err = -38,
        }
        answer(out, uniq, err, blen);
    }
}

unsafe fn mount12() -> i32 {
    mkdir(M12.as_ptr(), 0o755);
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { return -1; }
    let pid = fork();
    if pid == 0 { daemon12(fd); }
    let mut o = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    o[3] = b'0' + (fd / 100 % 10) as u8; o[4] = b'0' + (fd / 10 % 10) as u8; o[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"t12\0".as_ptr(), M12.as_ptr(), b"fuse.t12\0".as_ptr(), 0, o.as_ptr());
    close(fd);
    if r != 0 { kill_child(pid); return -1; }
    pid
}
unsafe fn until(ms: u32, mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..ms / 10 { if f() { return true; } usleep(10_000); }
    f()
}
/// A process that makes a directory; its exit status is the errno (0: made).
unsafe fn maker(handler: bool) -> i32 {
    let p = fork();
    if p != 0 { return p; }
    if handler { catch_usr1(); }
    exit(if mkdir(D12.as_ptr(), 0o755) == 0 { 0 } else { get_errno() });
}

pub unsafe fn phase12() {
    let p = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0); // MAP_SHARED | MAP_ANONYMOUS
    if p as isize == -1 { verdict(b"fuse12_shared_page", false); return; }
    SH = p as *mut u32;
    let dp = mount12();
    verdict(b"fuse12_mount", dp > 0);
    if dp <= 0 { return; }
    let f = open(F12.as_ptr(), O_RDWR, 0);

    // the daemon has the MKDIR: two signals, one INTERRUPT, and the answer counts
    set(0, 1);
    let m = maker(true);
    let read1 = until(5000, || sh(1) == 1);
    syscall2(SYS_KILL, m as usize, 10);
    let told = until(5000, || sh(2) == 1);
    syscall2(SYS_KILL, m as usize, 10);
    let waits = phase8::wait_ms(m, 500) == -1;
    set(0, 0);
    let r = if waits { phase8::wait_ms(m, 5000) } else { -2 };
    if r == -1 { kill_child(m); }
    say(b"  read="); num(read1 as i64); say(b" waits="); num(waits as i64); say(b" mkdir="); num(r as i64); say(b" interrupts="); num(sh(2) as i64); say(b" handler="); num(sh(5) as i64); say(b"\n");
    verdict(b"fuse12_signal_waits_for_the_answer", read1 && told && waits && r == 0 && sh(2) == 1 && sh(5) >= 1);

    // the daemon has not read it: the wait goes on all the same, and the directory is made
    set(3, 1);
    until(5000, || sh(4) == 1);
    let (n, h) = (sh(1), sh(5));
    let m = maker(true);
    usleep(500_000);
    syscall2(SYS_KILL, m as usize, 10);
    let waits = phase8::wait_ms(m, 500) == -1;
    set(3, 0);
    let r = if waits { phase8::wait_ms(m, 5000) } else { -2 };
    if r == -1 { kill_child(m); }
    say(b"  unread mkdir waits="); num(waits as i64); say(b" result="); num(r as i64); say(b" seen="); num(sh(1) as i64 - n as i64); say(b"\n");
    verdict(b"fuse12_signal_before_the_daemon_reads", waits && r == 0 && sh(1) == n + 1 && sh(5) > h);

    // the process ends: a request that was not read never reaches the daemon
    set(3, 1);
    until(5000, || sh(4) == 1);
    let n = sh(1);
    let m = maker(false);
    usleep(500_000);
    syscall2(SYS_KILL, m as usize, 15);
    let r = phase8::wait_ms(m, 5000);
    if r == -1 { kill_child(m); }
    set(3, 0);
    usleep(300_000);
    verdict(b"fuse12_unread_request_of_a_dead_process", r != -1 && sh(1) == n);

    // SIGTERM without a handler
    set(0, 1);
    let n = sh(1);
    let m = maker(false);
    let read1 = until(5000, || sh(1) == n + 1);
    syscall2(SYS_KILL, m as usize, 15);
    let r = phase8::wait_ms(m, 5000);
    if r == -1 { kill_child(m); }
    set(0, 0);
    usleep(100_000);
    verdict(b"fuse12_deadly_signal_ends_the_wait", read1 && r != -1);

    // a page fault waits for its READ: a signal with a handler neither ends it nor reaches the daemon; one that ends the process
    // is what the process ends by
    for (what, sig, deadly) in [(&b"fuse12_signal_in_a_page_fault"[..], 10usize, false), (b"fuse12_deadly_signal_in_a_page_fault", 15, true)] {
        let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
        write(d, b"1".as_ptr(), 1); close(d);
        set(0, 1);
        let (n, intr, h) = (sh(8), sh(9), sh(5));
        let m = fork();
        if m == 0 {
            if !deadly { catch_usr1(); }
            let f = open(R12.as_ptr(), O_RDONLY, 0);
            let p = mmap(core::ptr::null_mut(), 4096, 1, 2, f, 0);
            if p as isize == -1 { exit(3); }
            exit(if p.read_volatile() == b'R' { 0 } else { 4 });
        }
        let read1 = until(5000, || sh(8) > n);
        syscall2(SYS_KILL, m as usize, sig);
        let mut st = 0i32;
        let ended = until(if deadly { 5000 } else { 500 }, || wait4(m, &raw mut st, 1, core::ptr::null_mut()) == m);
        set(0, 0);
        let ended2 = ended || until(5000, || wait4(m, &raw mut st, 1, core::ptr::null_mut()) == m);
        if !ended2 { kill_child(m); }
        say(b"  fault read="); num(read1 as i64); say(b" ended="); num(ended as i64); say(b" status="); num(st as i64); say(b" interrupts="); num(sh(9) as i64 - intr as i64); say(b"\n");
        verdict(what, read1 && ended == deadly && ended2 && sh(9) == intr && if deadly { st & 0x7f == 15 } else { st == 0 && sh(5) > h });
    }

    // one reader's READ is not answered, another one waits for the same page: a signal that ends that one ends its wait
    // (pread: they share the open file, and a read(2) would wait for its position instead of the page)
    for (what, sig) in [(&b"fuse12_shared_page_wait_killed"[..], 9usize), (b"fuse12_shared_page_wait_terminated", 15)] {
        let f = open(R12.as_ptr(), O_RDONLY, 0);
        let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
        write(d, b"1".as_ptr(), 1); close(d);
        set(0, 1);
        let n = sh(8);
        let reader = || { let p = fork(); if p == 0 { let mut c = [0u8; 1]; exit(if syscall4(nr::PREAD64, f as usize, c.as_mut_ptr() as usize, 1, 0) == 1 && c[0] == b'R' { 0 } else { 4 }); } p };
        let a = reader();
        let read1 = until(5000, || sh(8) > n);
        let b = reader();
        usleep(300_000);
        let mut st = 0i32;
        let waits = wait4(b, &raw mut st, 1, core::ptr::null_mut()) == 0;
        syscall2(SYS_KILL, b as usize, sig);
        let ended = until(5000, || wait4(b, &raw mut st, 1, core::ptr::null_mut()) == b);
        set(0, 0);
        let ra = phase8::wait_ms(a, 5000);
        if ra == -1 { kill_child(a); }
        if !ended { kill_child(b); }
        close(f);
        say(b"  shared page read="); num(read1 as i64); say(b" waits="); num(waits as i64); say(b" ended="); num(ended as i64); say(b" status="); num(st as i64); say(b" first="); num(ra as i64); say(b"\n");
        verdict(what, read1 && waits && ended && st & 0x7f == sig as i32 && ra == 0);
    }

    // the answer comes after its caller was killed: the daemon gets back what it handed out
    for (what, op, path, i) in [(&b"fuse12_late_lookup"[..], 1u32, L12, 13usize), (b"fuse12_late_open", 14, L12, 13), (b"fuse12_late_create", 35, C12, 15),
        (b"fuse12_late_mkdir", 9, N12, 15), (b"fuse12_late_mknod", 8, N12, 15), (b"fuse12_late_symlink", 6, N12, 15), (b"fuse12_late_link", 13, N12, 13),
        (b"fuse12_late_readdirplus", 44, M12, 13)] {
        let (n, sent) = (sh(12), sh(18));
        set(17, 0); set(11, op);
        let m = fork();
        if m == 0 {
            let (at, new) = (-100isize as usize, path.as_ptr() as usize);
            match op {
                9 => { mkdir(path.as_ptr(), 0o755); }
                8 => { syscall4(nr::MKNODAT, at, new, 0o100644, 0); }
                6 => { syscall4(nr::SYMLINKAT, b"f\0".as_ptr() as usize, at, new, 0); }
                13 => { syscall5(nr::LINKAT, at, L12.as_ptr() as usize, at, new, 0); }
                44 => {
                    let mut b = [0u8; 1024];
                    let d = open(path.as_ptr(), O_RDONLY, 0);
                    syscall4(nr::GETDENTS, d as usize, b.as_mut_ptr() as usize, b.len(), 0);
                }
                _ => { open(path.as_ptr(), if op == 35 { O_RDWR | 0x40 } else { O_RDONLY }, 0o644); }
            }
            exit(0);
        }
        let read1 = until(5000, || sh(12) == n + 1);
        syscall2(SYS_KILL, m as usize, 9);
        let r = phase8::wait_ms(m, 5000);
        if r == -1 { kill_child(m); }
        set(11, 0);
        usleep(300_000);
        let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
        write(d, b"3".as_ptr(), 1); close(d);
        let back = until(5000, || sh(18) == sent + 1 && sh(i) == 0 && sh(i + 1) == 0);
        say(b"  held="); num(read1 as i64); say(b" answered="); num(sh(18) as i64 - sent as i64); say(b" lookups="); num(sh(i) as i32 as i64); say(b" handles="); num(sh(i + 1) as i32 as i64); say(b"\n");
        verdict(what, read1 && r != -1 && back && sh(17) == 0);
    }

    // open and close against drop_caches: the node is not forgotten between the answer to OPEN and the handle, nor before RELEASE
    // (A third process looks many names up: a FORGET of many nodes takes longer to put together, and LOOKUP and OPEN get before it.)
    {
        let dr = fork();
        if dr == 0 {
            loop {
                let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
                if d < 0 || write(d, b"3".as_ptr(), 1) != 1 { exit(1); }
                close(d);
            }
        }
        let look = fork();
        if look == 0 {
            loop {
                for i in 0..2000u32 {
                    let mut p = *b"/tmp/fusemnt12/p00000\0";
                    let mut n = i;
                    for c in p[16..21].iter_mut().rev() { *c = b'0' + (n % 10) as u8; n /= 10; }
                    stat_mode_size(&p);
                }
            }
        }
        let mut opened = 0;
        for _ in 0..4000 { let f = open(R12.as_ptr(), O_RDONLY, 0); if f >= 0 { opened += 1; close(f); } }
        let mut st = 0i32;
        let runs = wait4(dr, &mut st, 1, core::ptr::null_mut()) == 0 && wait4(look, &mut st, 1, core::ptr::null_mut()) == 0;
        kill_child(dr);
        kill_child(look);
        say(b"  opened="); num(opened); say(b" others looked up="); num(sh(21) as i64); say(b" forgotten while open: all="); num(sh(10) as i64);
        say(b" a part="); num(sh(20) as i64); say(b" too many="); num(sh(19) as i64); say(b"\n");
        verdict(b"fuse12_no_forget_of_an_open_file", runs && opened == 4000 && sh(21) > 0 && sh(10) == 0 && sh(19) == 0);
    }

    // 1 % of a quarter of the memory, at least 4 MiB, plus what is on its way
    let mut b = [0u8; 64];
    let mi = slurp(b"/proc/meminfo\0", &mut b);
    let mut kib = 0u64;
    for &c in &b[..mi.max(0) as usize] { if c == b'\n' { break; } if c.is_ascii_digit() { kib = kib * 10 + (c - b'0') as u64; } }
    let most = (kib * 1024 / 400).max(4 << 20) + (16 << 20);
    if most < SHARE as u64 && kib != 0 {
        set(0, 1); set(6, 0);
        let w = fork();
        if w == 0 {
            let f = open(F12.as_ptr(), O_RDWR, 0);
            let buf = [b'x'; 4096];
            for _ in 0..SHARE / 4096 { if write(f, buf.as_ptr(), 4096) != 4096 { exit(1); } set(6, sh(6) + 1); }
            exit(0);
        }
        // no progress for a second
        let mut last = 0;
        for _ in 0..60 { usleep(1_000_000); if sh(6) == last { break; } last = sh(6); }
        let held = phase8::wait_ms(w, 100) == -1;
        let at = sh(6) as u64 * 4096;
        say(b"  writer held="); num(held as i64); say(b" at="); num(at as i64); say(b" of at most="); num(most as i64); say(b"\n");
        set(0, 0);
        let r = if held { phase8::wait_ms(w, 60_000) } else { -2 };
        if r == -1 { kill_child(w); }
        verdict(b"fuse12_dirty_share", held && at > 0 && at <= most && r == 0);
    } else { say(b"  too much memory for the dirty share test\n"); }
    close(f);
    set(0, 0); set(3, 0);
    if umount2(M12.as_ptr(), 0) != 0 { umount2(M12.as_ptr(), 1); }
    kill_child(dp);
}
