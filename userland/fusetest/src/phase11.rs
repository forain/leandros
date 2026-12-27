//! Phase 11: written pages of a daemon that takes its time. Nothing is lost however long a WRITE is not answered; sync(2), a
//! killed process, a thread whose process ends or runs execve, umount -l and umount -f do not wait for it; of two mounts on one name
//! an umount takes the upper one, also when two come at once; an error answer reaches every descriptor once. A lazily unmounted
//! mount lives until its last file is closed.
use super::*;
use leandros_libc::syscall::{syscall0, syscall1, syscall3, syscall5};

#[cfg(target_arch = "x86_64")] pub mod nr { pub const MSYNC: usize = 26; pub const FSYNC: usize = 74; pub const SYNC: usize = 162; pub const PPOLL: usize = 271; }
#[cfg(target_arch = "aarch64")] pub mod nr { pub const MSYNC: usize = 227; pub const FSYNC: usize = 82; pub const SYNC: usize = 81; pub const PPOLL: usize = 73; }

const M11: &[u8] = b"/tmp/fusemnt11\0";
const F11: &[u8] = b"/tmp/fusemnt11/f\0";
const FSZ: usize = 8192;
/// Shared with the daemon. Words: 0 = keep WRITEs without an answer, 1 = the errno to answer them with, 2 = WRITEs that wait,
/// 3 = RELEASEs, 4 = FLUSHes, 5 = FLUSHes that came while a WRITE waited. From byte 4096 on: the bytes of "f".
static mut SH: *mut u32 = core::ptr::null_mut();
unsafe fn sh(i: usize) -> u32 { SH.add(i).read_volatile() }
unsafe fn set(i: usize, v: u32) { SH.add(i).write_volatile(v); }
unsafe fn byte(i: usize) -> u8 { SH.cast::<u8>().add(4096 + i).read_volatile() }

unsafe fn attr11(b: &mut [u8], n: u64) {
    p64(b, 0, n); p64(b, 8, if n == 1 { 4096 } else { FSZ as u64 }); p32(b, 60, if n == 1 { 0o040755 } else { 0o100666 }); p32(b, 64, 1); p32(b, 80, 4096);
}

unsafe fn daemon11(fd: i32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 16384] = [0; 16384];
    static mut KEPT: [(u64, u32, u32); 64] = [(0, 0, 0); 64];
    let mut kept = 0usize;
    let answer = |out: &mut [u8], uniq: u64, err: i32, blen: usize| {
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    };
    loop {
        let out = &mut *(&raw mut OUT);
        if sh(0) == 0 && kept != 0 {
            for i in 0..kept {
                let (uniq, off, sz) = KEPT[i];
                let e = -(sh(1) as i32);
                p64(&mut out[16..], 0, sz as u64);
                if e != 0 { answer(out, uniq, e, 0); } else {
                    // Only now does the file have the bytes.
                    let from = (&raw const HELD).cast::<u8>().add(i * 4096);
                    core::ptr::copy_nonoverlapping(from, SH.cast::<u8>().add(4096 + off as usize), sz as usize);
                    answer(out, uniq, 0, 8);
                }
            }
            kept = 0;
            set(2, 0);
        }
        let mut pf = [0u8; 8];
        pf[0..4].copy_from_slice(&fd.to_le_bytes()); pf[4] = 1;
        let ts = [0i64, 20_000_000];
        if syscall5(nr::PPOLL, pf.as_mut_ptr() as usize, 1, ts.as_ptr() as usize, 0, 0) <= 0 { continue; }
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let body = &rq[40..];
        for x in out[..256].iter_mut() { *x = 0; }
        let (mut err, mut blen) = (0i32, 0usize);
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 20, 4096); blen = 64; }
            2 | 36 | 42 => continue,
            1 if body == b"f\0" => { p64(&mut out[16..], 0, 2); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000); attr11(&mut out[56..], 2); blen = 128; }
            1 => err = -2,
            3 | 4 => { p64(&mut out[16..], 0, 1000); attr11(&mut out[32..], node); blen = 104; }
            14 => { p64(&mut out[16..], 0, 1); p32(&mut out[16..], 8, 2); blen = 16; } // FOPEN_KEEP_CACHE
            27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            15 => {
                let (off, sz) = (u64at(body, 8) as usize, u32at(body, 16) as usize);
                let e = FSZ.min(off + sz);
                for i in off..e { out[16 + i - off] = byte(i); }
                blen = e.saturating_sub(off);
            }
            16 => {
                let (off, sz) = (u64at(body, 8) as usize, u32at(body, 16) as usize);
                if off + sz > FSZ || sz > 4096 || kept == 64 { err = -27; } else {
                    core::ptr::copy_nonoverlapping(body[40..].as_ptr(), (&raw mut HELD).cast::<u8>().add(kept * 4096), sz);
                    KEPT[kept] = (uniq, off as u32, sz as u32);
                    kept += 1;
                    set(2, kept as u32);
                    continue;
                }
            }
            18 => set(3, sh(3) + 1),
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            25 => { set(4, sh(4) + 1); if kept != 0 { set(5, sh(5) + 1); } }
            20 | 28 | 29 | 38 => {}
            _ => err = -38,
        }
        answer(out, uniq, err, blen);
    }
}
static mut HELD: [u8; 64 * 4096] = [0; 64 * 4096];

unsafe fn mount11() -> i32 {
    mkdir(M11.as_ptr(), 0o755);
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { return -1; }
    for i in 0..4 { set(i, 0); }
    let pid = fork();
    if pid == 0 { daemon11(fd); }
    let mut o = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    o[3] = b'0' + (fd / 100 % 10) as u8; o[4] = b'0' + (fd / 10 % 10) as u8; o[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"t11\0".as_ptr(), M11.as_ptr(), b"fuse.t11\0".as_ptr(), 0, o.as_ptr());
    close(fd);
    if r != 0 { kill_child(pid); return -1; }
    pid
}
/// Two mounts on one name, "a" below "b", each with a daemon. `b_first`: the connection of the upper one is the older one.
unsafe fn mount_two(b_first: bool) -> Option<(i32, i32)> { mount_two_with(b_first, 0, 0) }
/// `fa`, `fb`: their mount(2) flags.
unsafe fn mount_two_with(b_first: bool, fa: usize, fb: usize) -> Option<(i32, i32)> {
    for i in 0..4 { set(i, 0); }
    let (x, y) = (open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0), open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0));
    if x < 0 || y < 0 { return None; }
    let (a, b) = if b_first { (y, x) } else { (x, y) };
    let pa = fork();
    if pa == 0 { close(b); daemon11(a); }
    let pb = fork();
    if pb == 0 { close(a); daemon11(b); }
    let mut ok = true;
    for (fd, src, fl) in [(a, &b"t11a\0"[..], fa), (b, b"t11b\0", fb)] {
        let mut o = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
        o[3] = b'0' + (fd / 100 % 10) as u8; o[4] = b'0' + (fd / 10 % 10) as u8; o[5] = b'0' + (fd % 10) as u8;
        ok &= mount(src.as_ptr(), M11.as_ptr(), b"fuse.t11\0".as_ptr(), fl as _, o.as_ptr()) == 0;
        close(fd);
    }
    if !ok { umount2(M11.as_ptr(), 1); umount2(M11.as_ptr(), 1); kill_child(pa); kill_child(pb); return None; }
    Some((pa, pb))
}
/// Which of the two /proc/mounts lists: bit 0 "a", bit 1 "b".
unsafe fn listed() -> i32 {
    static mut B: [u8; 32768] = [0; 32768];
    let b = &mut *(&raw mut B);
    let n = slurp(b"/proc/mounts\0", b).max(0) as usize;
    let has = |w: &[u8]| b[..n].windows(w.len()).any(|x| x == w) as i32;
    has(b"t11a /tmp/fusemnt11 ") | has(b"t11b /tmp/fusemnt11 ") << 1
}
/// The flags /proc/mounts shows for the mount of `src` ("t11a"), as mount(2) bits: 2 nosuid, 4 nodev, 8 noexec. -1: not listed.
unsafe fn flags_of(src: &[u8]) -> i32 {
    static mut B: [u8; 32768] = [0; 32768];
    let b = &mut *(&raw mut B);
    let n = slurp(b"/proc/mounts\0", b).max(0) as usize;
    let Some(l) = b[..n].split(|&c| c == b'\n').find(|l| l.starts_with(src) && l.get(src.len()) == Some(&b' ')) else { return -1 };
    let has = |w: &[u8]| l.split(|&c| c == b' ' || c == b',').any(|x| x == w) as i32;
    has(b"nosuid") << 1 | has(b"nodev") << 2 | has(b"noexec") << 3
}
/// Can "f" be mapped to run code? 0, or the errno.
unsafe fn map_exec() -> i32 {
    let f = open(F11.as_ptr(), O_RDONLY, 0);
    if f < 0 { return -1; }
    let m = mmap(core::ptr::null_mut(), 4096, 5, 2, f, 0);
    let e = if m as isize == -1 { get_errno() } else { munmap(m, 4096); 0 };
    close(f);
    e
}
/// Each of two mounts on one name has its own flags, through mount, remount and umount of the upper one.
unsafe fn flags_on_one_name() {
    let mut ok = true;
    for (below, above, again) in [(2 | 8, 0, 4), (0, 2 | 8, 0), (4, 8, 2 | 8)] {
        let Some((pa, pb)) = mount_two_with(false, below, above) else { verdict(b"fuse11_flags_of_two_mounts", false); return };
        let exec = |f: usize| if f & 8 != 0 { 1 } else { 0 };
        let new = [flags_of(b"t11a"), flags_of(b"t11b"), map_exec()];
        let rem = mount(b"none\0".as_ptr(), M11.as_ptr(), b"none\0".as_ptr(), (32 | again) as _, core::ptr::null());
        let then = [flags_of(b"t11a"), flags_of(b"t11b"), map_exec()];
        let gone = ended(umounter(0));
        let left = [flags_of(b"t11a"), flags_of(b"t11b"), map_exec()];
        let last = ended(umounter(0));
        for v in [new, then, left] { say(b"  "); for x in v { num(x as i64); say(b" "); } }
        say(b"\n");
        ok &= rem == 0 && gone == 0 && last == 0 && new == [below as i32, above as i32, exec(above)] && then == [below as i32, again as i32, exec(again)]
            && left == [below as i32, -1, exec(below)];
        kill_child(pa); kill_child(pb);
    }
    verdict(b"fuse11_flags_of_two_mounts", ok);
}
/// A process that calls umount2; its exit status is the errno (0: done).
unsafe fn umounter(flags: i32) -> i32 {
    let p = fork();
    if p == 0 { exit(if umount2(M11.as_ptr(), flags) == 0 { 0 } else { get_errno() }); }
    p
}
unsafe fn ended(p: i32) -> i32 { let r = phase8::wait_ms(p, 10_000); if r == -1 { kill_child(p); } r }

unsafe fn two_on_one_name(b_first: bool) {
    let fail = |w: &[u8]| verdict(w, false);
    // the upper one has an open file: EBUSY, and neither goes; without it only the upper one goes
    let Some((pa, pb)) = mount_two(b_first) else { fail(b"fuse11_umount_takes_the_upper_mount"); return };
    let f = open(F11.as_ptr(), O_RDONLY, 0);
    let busy = ended(umounter(0));
    let both = listed();
    close(f);
    let r = ended(umounter(0));
    let one = listed();
    let last = ended(umounter(0));
    say(b"  busy="); num(busy as i64); say(b" listed="); num(both as i64); say(b" then="); num(r as i64); say(b" listed="); num(one as i64); say(b" last="); num(last as i64); say(b"\n");
    verdict(b"fuse11_umount_takes_the_upper_mount", f >= 0 && busy == 16 && both == 3 && r == 0 && one == 1 && last == 0 && listed() == 0);
    kill_child(pa); kill_child(pb);

    // the lower one has an open file; two umounts wait for the upper one's page together, or one is forced: the lower one stays
    for force in [false, true] {
        let what: &[u8] = if force { b"fuse11_forced_umount_of_the_upper_mount" } else { b"fuse11_two_umounts_of_the_upper_mount" };
        // (the file is opened between the two mounts)
        let Some((pa, pb)) = mount_two(b_first) else { fail(what); return };
        if ended(umounter(0)) != 0 { fail(what); umount2(M11.as_ptr(), 1); kill_child(pa); kill_child(pb); return; }
        let f = open(F11.as_ptr(), O_RDONLY, 0);
        kill_child(pb);
        let up = mount11();
        if f < 0 || up <= 0 { fail(what); close(f); umount2(M11.as_ptr(), 1); kill_child(pa); return; }
        set(0, 1);
        let w = storer(80, b'H', |_, _| 0);
        // (with `sched.killunwind=1` its exit waits up to 10 s for the WRITE)
        let wrote = phase8::wait_ms(w, 30_000) == 0;
        if !wrote { kill_child(w); }
        let u = [umounter(force as i32), if force { 0 } else { umounter(0) }];
        let sent = force || until(20_000, || sh(2) >= 1);
        usleep(300_000);
        set(0, 0);
        let r = [ended(u[0]), if force { 22 } else { ended(u[1]) }];
        let left = listed();
        let mut c = [0u8; 1];
        let answers = read(f, c.as_mut_ptr(), 1) == 1;
        let still = ended(umounter(0));
        // (its daemon has a copy of the descriptor)
        kill_child(up);
        close(f);
        let last = ended(umounter(0));
        say(b"  wrote="); num(wrote as i64); say(b" sent="); num(sent as i64); say(b" umounts="); num(r[0] as i64); say(b","); num(r[1] as i64);
        say(b" listed="); num(left as i64); say(b" lower answers="); num(answers as i64); say(b" its umount="); num(still as i64); say(b","); num(last as i64); say(b"\n");
        // (the second one finds its mount gone, or comes late and finds the lower one busy)
        let one = r == [0, 22] || r == [22, 0] || r == [0, 16] || r == [16, 0];
        verdict(what, wrote && sent && one && left == 1 && answers && still == 16 && last == 0);
        kill_child(pa);
    }
}

unsafe fn until(ms: u32, f: impl Fn() -> bool) -> bool {
    for _ in 0..ms / 10 { if f() { return true; } usleep(10_000); }
    f()
}
/// A process that stores `c` at `at` through a shared mapping of "f", then runs `end` (its result is the exit status).
unsafe fn storer(at: usize, c: u8, end: impl FnOnce(i32, *mut u8) -> i32) -> i32 {
    let p = fork();
    if p != 0 { return p; }
    let f = open(F11.as_ptr(), O_RDWR, 0);
    let m = mmap(core::ptr::null_mut(), FSZ, 3, 1, f, 0);
    if f < 0 || m as isize == -1 { exit(99); }
    *m.add(at) = c;
    exit(end(f, m))
}
// A thread that runs `f` on the stack below `top` (16 bytes aligned). `f` must not return.
#[cfg(target_arch = "x86_64")] core::arch::global_asm!(".globl fuse11_thread", "fuse11_thread:",
    "sub rdi, 16", "mov [rdi], rsi", "mov rsi, rdi", "mov edi, 0x50f00", "xor edx, edx", "xor r10d, r10d", "xor r8d, r8d", "mov eax, 56", "syscall",
    "test rax, rax", "jnz 2f", "mov rax, [rsp]", "call rax", "ud2", "2:", "ret");
#[cfg(target_arch = "aarch64")] core::arch::global_asm!(".globl fuse11_thread", "fuse11_thread:",
    "str x1, [x0, #-16]!", "mov x1, x0", "mov x0, #0x0f00", "movk x0, #5, lsl #16", "mov x2, xzr", "mov x3, xzr", "mov x4, xzr", "mov x8, #220", "svc #0",
    "cbnz x0, 2f", "ldr x1, [sp]", "blr x1", "brk #1", "2:", "ret");
// CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM
extern "C" { fn fuse11_thread(top: *mut u8, f: extern "C" fn() -> !) -> isize; }
static mut MAP: *mut u8 = core::ptr::null_mut();
extern "C" fn msync_thread() -> ! { unsafe { msync11(MAP); loop { usleep(1_000_000); } } }
/// Runs `end` while another thread of this process waits in msync.
unsafe fn with_waiter(m: *mut u8, end: impl FnOnce()) -> i32 {
    let st = mmap(core::ptr::null_mut(), 65536, 3, 0x22, -1, 0);
    if st as isize == -1 { return 98; }
    MAP = m;
    if fuse11_thread(st.add(65536), msync_thread) <= 0 { return 97; }
    if !until(5000, || sh(2) == 1) { return 96; }
    end();
    95
}
unsafe fn msync11(m: *mut u8) -> i32 { -syscall3(nr::MSYNC, m as usize, FSZ, 4) as i32 }

pub unsafe fn phase11() {
    let p = mmap(core::ptr::null_mut(), 4096 + FSZ, 3, 0x21, -1, 0); // MAP_SHARED | MAP_ANONYMOUS
    if p as isize == -1 { verdict(b"fuse11_shared_page", false); return; }
    SH = p as *mut u32;
    let dp = mount11();
    verdict(b"fuse11_mount", dp > 0);
    if dp <= 0 { return; }

    // msync waits longer than the 30 s after which the page used to be thrown away; sync(2) does not wait for it
    set(0, 1);
    let w = storer(10, b'A', |_, m| unsafe { msync11(m) });
    let sent = until(5000, || sh(2) == 1);
    let s = fork();
    if s == 0 { syscall0(nr::SYNC); exit(0); }
    // It writes the disks too, and one can stall for many seconds. The WRITE is not answered before this has ended.
    let t = now_ns();
    let synced = phase8::wait_live(s, 25_000) == 0;
    say(b"  sync ms="); num((now_ns() - t) / 1_000_000); say(b"\n");
    if !synced { kill_child(s); }
    let waits = phase8::wait_ms(w, 35_000) == -1 && byte(10) == 0;
    set(0, 0);
    let r = if waits { phase8::wait_ms(w, 5000) } else { -2 };
    if r == -1 { kill_child(w); }
    say(b"  sent="); num(sent as i64); say(b" msync="); num(r as i64); say(b" byte="); num(byte(10) as i64); say(b"\n");
    verdict(b"fuse11_slow_answer_loses_nothing", sent && waits && r == 0 && byte(10) == b'A');
    verdict(b"fuse11_sync_does_not_wait", synced);

    // a process that is killed while it waits ends; its page arrives, and its handle is released after that
    set(0, 1);
    let w = storer(20, b'B', |_, m| unsafe { msync11(m) });
    let sent = until(5000, || sh(2) == 1);
    let rel = sh(3);
    syscall2(SYS_KILL, w as usize, 9);
    let died = phase8::wait_ms(w, 8000) != -1;
    let early = sh(3) != rel || byte(20) != 0;
    set(0, 0);
    let came = until(20_000, || byte(20) == b'B');
    let released = until(20_000, || sh(3) != rel);
    say(b"  died="); num(died as i64); say(b" early="); num(early as i64); say(b" came="); num(came as i64); say(b" released="); num(released as i64); say(b"\n");
    verdict(b"fuse11_killed_writer_loses_nothing", sent && died && !early && came && released);

    // one thread waits like that, another ends the process or runs execve: no wait either, and later WRITEs of the page go out
    for (what, at, c, exec) in [(&b"fuse11_exit_beside_a_waiting_thread"[..], 60usize, b'F', false), (b"fuse11_execve_beside_a_waiting_thread", 70, b'G', true)] {
        set(0, 1);
        let w = storer(at, c, |_, m| unsafe {
            with_waiter(m, || {
                if !exec { exit(0); }
                let av: [*const u8; 3] = [b"fusetest\0".as_ptr(), b"nothing\0".as_ptr(), core::ptr::null()];
                execve(b"/bin/fusetest\0".as_ptr(), av.as_ptr(), [core::ptr::null()].as_ptr());
            })
        });
        // (as above, and 1 s for the other thread)
        let r = phase8::wait_ms(w, 30_000);
        if r == -1 { kill_child(w); }
        let held = byte(at) == 0;
        set(0, 0);
        let came = until(20_000, || byte(at) == c);
        let w = storer(at + 1, c, |_, m| unsafe { msync11(m) });
        let again = phase8::wait_ms(w, 10_000);
        if again == -1 { kill_child(w); }
        say(b"  status="); num(r as i64); say(b" held="); num(held as i64); say(b" came="); num(came as i64); say(b" next msync="); num(again as i64); say(b"\n");
        verdict(what, r == 0 && held && came && again == 0 && byte(at + 1) == c);
    }

    // a late error: fsync of each descriptor that was open says so once
    let (a, b) = (open(F11.as_ptr(), O_RDWR, 0), open(F11.as_ptr(), O_RDWR, 0));
    set(0, 1); set(1, 28);
    let w = storer(30, b'C', |_, m| unsafe { syscall3(nr::MSYNC, m as usize, FSZ, 1) as i32 }); // MS_ASYNC
    let sent = until(20_000, || sh(2) == 1);
    set(0, 0);
    until(5000, || sh(2) == 0);
    let e = [syscall1(nr::FSYNC, a as usize), syscall1(nr::FSYNC, a as usize), syscall1(nr::FSYNC, b as usize), syscall1(nr::FSYNC, b as usize)];
    set(1, 0);
    if phase8::wait_ms(w, 5000) == -1 { kill_child(w); }
    close(a); close(b);
    say(b"  fsync="); for x in e { num(x as i64); say(b" "); } say(b"\n");
    verdict(b"fuse11_late_error_once_per_descriptor", sent && e == [-28, 0, -28, 0]);

    // umount -l comes back at once, and the page still reaches the daemon
    set(0, 1);
    let w = storer(40, b'D', |_, m| unsafe { syscall3(nr::MSYNC, m as usize, FSZ, 1) as i32 });
    let sent = until(20_000, || sh(2) == 1);
    let u = fork();
    if u == 0 { exit(if umount2(M11.as_ptr(), 2) == 0 { 0 } else { 1 }); }
    let quick = phase8::wait_ms(u, 5000);
    if quick == -1 { kill_child(u); }
    let gone = stat_mode_size(F11).is_none();
    set(0, 0);
    let came = until(10_000, || byte(40) == b'D');
    if phase8::wait_ms(w, 5000) == -1 { kill_child(w); }
    say(b"  umount -l="); num(quick as i64); say(b" gone="); num(gone as i64); say(b" came="); num(came as i64); say(b"\n");
    verdict(b"fuse11_lazy_umount_writes_the_rest", sent && quick == 0 && gone && came);
    usleep(500_000);
    kill_child(dp);

    // umount -f ends the waits with an error
    let dp = mount11();
    if dp <= 0 { verdict(b"fuse11_forced_umount_ends_waits", false); return; }
    set(0, 1);
    let w = storer(50, b'E', |_, m| unsafe { msync11(m) });
    let sent = until(5000, || sh(2) == 1);
    let u = fork();
    if u == 0 { exit(umount_err(1)); }
    let quick = phase8::wait_ms(u, 5000);
    if quick == -1 { kill_child(u); }
    let r = phase8::wait_ms(w, 5000);
    if r == -1 { kill_child(w); }
    // The writer has the file open, so the mount is busy, unless the writer was quicker.
    let last = if quick == 16 { umount_err(0) } else { 0 };
    say(b"  umount -f="); num(quick as i64); say(b" msync="); num(r as i64); say(b" umount="); num(last as i64); say(b"\n");
    verdict(b"fuse11_forced_umount_ends_waits", sent && (quick == 0 || quick == 16) && r > 0 && last == 0);
    if last != 0 { umount2(M11.as_ptr(), 2); }
    kill_child(dp);
    forced_busy();
    lazy_open_file();
}

/// `sched.killunwind=1` only: a process ends by itself while a WRITE that was sent for it (MS_ASYNC) has no answer for 2 s. It is
/// there until then, and its FLUSH comes after that.
pub unsafe fn exit_keeps_order() {
    let what = b"fuse11_exit_flushes_after_its_writes";
    let dp = if SH.is_null() { -1 } else { mount11() };
    if dp <= 0 { verdict(what, false); return; }
    set(1, 0); set(4, 0); set(5, 0);
    set(0, 1);
    let w = storer(80, b'I', |_, m| unsafe { syscall3(nr::MSYNC, m as usize, FSZ, 1) as i32 });
    let sent = until(20_000, || sh(2) == 1);
    let there = phase8::wait_ms(w, 2000) == -1;
    let early = sh(5);
    set(0, 0);
    let r = if there { phase8::wait_ms(w, 15_000) } else { -2 };
    if r == -1 { kill_child(w); }
    let (came, flushes) = (byte(80) == b'I', sh(4));
    say(b"  sent="); num(sent as i64); say(b" waits="); num(there as i64); say(b" early="); num(early as i64); say(b" status="); num(r as i64);
    say(b" came="); num(came as i64); say(b" flushes="); num(flushes as i64); say(b"\n");
    verdict(what, sent && there && early == 0 && r == 0 && came && flushes > 0);
    umount2(M11.as_ptr(), 2);
    kill_child(dp);
}

/// umount(2) of the test's mount: 0 or the errno.
unsafe fn umount_err(how: i32) -> i32 { if umount2(M11.as_ptr(), how) == 0 { 0 } else { get_errno() as i32 } }

/// umount -f while a written page has no answer and a file is open: EBUSY, but nobody waits for that page any more, neither fsync
/// nor the plain umount after the file is closed.
unsafe fn forced_busy() {
    let dp = mount11();
    if dp <= 0 { verdict(b"fuse11_forced_umount_busy", false); return; }
    let f = open(F11.as_ptr(), O_RDWR, 0);
    set(0, 1);
    let w = storer(60, b'F', |_, m| unsafe { syscall3(nr::MSYNC, m as usize, FSZ, 1) as i32 }); // MS_ASYNC
    let sent = until(20_000, || sh(2) == 1);
    let u = fork();
    if u == 0 { exit(umount_err(1)); }
    let force = phase8::wait_ms(u, 5000);
    if force == -1 { kill_child(u); }
    if phase8::wait_ms(w, 5000) == -1 { kill_child(w); }
    let s = fork();
    if s == 0 { exit(-syscall1(nr::FSYNC, f as usize) as i32); }
    let sync = phase8::wait_ms(s, 5000);
    if sync == -1 { kill_child(s); }
    close(f);
    let u = fork();
    if u == 0 { exit(umount_err(0)); }
    let last = phase8::wait_ms(u, 5000);
    if last == -1 { kill_child(u); }
    say(b"  umount -f="); num(force as i64); say(b" fsync="); num(sync as i64); say(b" umount="); num(last as i64); say(b"\n");
    verdict(b"fuse11_forced_umount_busy", f >= 0 && sent && force == 16 && sync > 0 && last == 0);
    set(0, 0);
    if last != 0 { umount2(M11.as_ptr(), 2); }
    kill_child(dp);

    for b_first in [false, true] { two_on_one_name(b_first); }
    flags_on_one_name();
}

/// umount -l with a file open: the name is gone, the file goes on working, also as a mapping after its descriptor is closed, and
/// the daemon is let go when the last of them goes.
unsafe fn lazy_open_file() {
    set(0, 0);
    let dp = mount11();
    if dp <= 0 { verdict(b"fuse11_lazy_umount_keeps_open_file", false); return; }
    let f = open(F11.as_ptr(), O_RDWR, 0);
    let m = mmap(core::ptr::null_mut(), FSZ, 3, 1, f, 0);
    let u = umount_err(2);
    let gone = stat_mode_size(F11).is_none();
    let mut b = [0u8; 4];
    let rd = f >= 0 && read(f, b.as_mut_ptr(), 4) == 4;
    let mut ok = m as isize != -1;
    if ok {
        *m.add(70) = b'G';
        ok = syscall1(nr::FSYNC, f as usize) == 0 && byte(70) == b'G';
        close(f);
        *m.add(71) = b'H';
        ok &= msync11(m) == 0 && byte(71) == b'H';
        ok &= phase8::wait_ms(dp, 500) == -1;
        munmap(m, FSZ);
    } else { close(f); }
    // The connection ends: the daemon's read fails and it exits.
    let ended = phase8::wait_ms(dp, 10_000) != -1;
    if !ended { kill_child(dp); }
    say(b"  umount -l="); num(u as i64); say(b" gone="); num(gone as i64); say(b" read="); num(rd as i64);
    say(b" mapping="); num(ok as i64); say(b" daemon ended="); num(ended as i64); say(b"\n");
    verdict(b"fuse11_lazy_umount_keeps_open_file", f >= 0 && u == 0 && gone && rd && ok && ended);
}
