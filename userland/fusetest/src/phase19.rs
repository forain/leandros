//! Phase 19: a reader that ends in the middle of the copy leaves no page of the file allocated. Each reader has the file "src"
//! in the page cache and reads it into a mapping of the file "slow", whose first page the daemon does not send; there it is
//! killed. The next open drops the cached pages of "src", so what a reader had left behind would be lost each time.
//! (FUSE as a module takes the path for file systems in modules: `fusemodtest.py` runs this too.)
use super::*;
use super::phase8::wait_ms;

const M19: &[u8] = b"/tmp/fusemnt19\0";
const LEN: usize = 65536;
const ROUNDS: usize = 256;
/// What `ROUNDS` readers would leave behind is 16 MiB: 16 pages each.
const LIMIT_KIB: i64 = 8 << 10;

/// What the daemon and the test tell each other: a READ of "slow" waits; it may be answered; READs of "src" so far.
const HELD: usize = 0;
const GO: usize = 1;
const READS: usize = 2;
static mut SH: *mut u32 = core::ptr::null_mut();
unsafe fn get(i: usize) -> u32 { core::ptr::read_volatile(SH.add(i)) }
unsafe fn set(i: usize, v: u32) { core::ptr::write_volatile(SH.add(i), v) }

/// A root with "src" (node 2) and "slow" (node 3), both `LEN` long. A READ of "slow" is answered, with an error, by the first
/// request that comes after `GO` was set.
pub unsafe fn daemon19(fd: i32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 16 + LEN] = [0; 16 + LEN];
    let at = |b: &mut [u8], n: u64| { p64(b, 0, n); p64(b, 8, if n == 1 { 0 } else { LEN as u64 }); p32(b, 60, if n == 1 { 0o040755 } else { 0o100644 }); p32(b, 64, 1); p32(b, 80, 4096); };
    let (mut held, mut nheld) = ([0u64; 8], 0usize);
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let out = &mut *(&raw mut OUT);
        if nheld != 0 && get(GO) != 0 {
            for &u in &held[..nheld] {
                p32(out, 0, 16); p32(out, 4, -5i32 as u32); p64(out, 8, u);
                write(fd, out.as_ptr(), 16);
            }
            nheld = 0;
            set(HELD, 0); set(GO, 0);
        }
        for x in out[..256].iter_mut() { *x = 0; }
        let (mut err, mut blen) = (0i32, 0usize);
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 36 | 42 => continue,
            1 => {
                let to = if node != 1 { 0 } else if &rq[40..] == b"src\0" { 2 } else if &rq[40..] == b"slow\0" { 3 } else { 0 };
                if to != 0 { p64(&mut out[16..], 0, to); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000); at(&mut out[56..], to); blen = 128; } else { err = -2; }
            }
            3 => { p64(&mut out[16..], 0, 1000); at(&mut out[32..], node); blen = 104; }
            // "src" is cached, and an open drops what the cache has of it; "slow" is read from here each time (FOPEN_DIRECT_IO).
            14 => { p64(&mut out[16..], 0, 1); p32(&mut out[16..], 8, if node == 3 { 1 } else { 0 }); blen = 16; }
            27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            15 if node == 3 && nheld < held.len() => { held[nheld] = uniq; nheld += 1; set(HELD, 1); continue; }
            15 if node == 2 => {
                blen = (LEN as u64).saturating_sub(u64at(rq, 48)).min(u32at(rq, 56) as u64) as usize;
                out[16..16 + blen].fill(0x5a);
                set(READS, get(READS) + 1);
            }
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 | 25 | 18 | 29 | 38 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

unsafe fn mem_free_kib() -> i64 {
    let mut b = [0u8; 512];
    let n = slurp(b"/proc/meminfo\0", &mut b).max(0) as usize;
    let Some(i) = b[..n].windows(8).position(|w| w == b"MemFree:") else { return -1 };
    b[i + 8..n].iter().skip_while(|c| **c == b' ').take_while(|c| c.is_ascii_digit()).fold(0, |v, c| v * 10 + (*c - b'0') as i64)
}

unsafe fn there_is_none() { let f = open(b"/tmp/fusemnt19/none\0".as_ptr(), O_RDONLY, 0); if f >= 0 { close(f); } }

/// One reader, killed while the daemon has its request for the page it copies to. Exit codes of the reader: a step before failed.
unsafe fn round() -> bool {
    let p = fork();
    if p == 0 {
        static mut BUF: [u8; LEN] = [0; LEN];
        let f = open(b"/tmp/fusemnt19/src\0".as_ptr(), O_RDONLY, 0);
        let s = open(b"/tmp/fusemnt19/slow\0".as_ptr(), O_RDONLY, 0);
        if f < 0 || s < 0 { exit(2); }
        if read(f, (&raw mut BUF).cast::<u8>(), LEN) != LEN as isize || BUF[LEN - 1] != 0x5a || lseek(f, 0, 0) != 0 { exit(3); }
        let to = mmap(core::ptr::null_mut(), LEN, 3, 2, s, 0) as *mut u8; // MAP_PRIVATE
        if to as isize <= 0 { exit(4); }
        read(f, to, LEN);
        exit(5);
    }
    let (mut waits, mut early) = (false, -1);
    for _ in 0..5000 {
        if get(HELD) != 0 { waits = true; break; }
        early = wait_ms(p, 10);
        if early != -1 { break; }
    }
    if early == -1 { syscall2(SYS_KILL, p as usize, 9); }
    let gone = early != -1 || wait_ms(p, 5000) != -1;
    // A name that is not there: the daemon answers the reader's request first, then this one.
    if waits { set(GO, 1); there_is_none(); }
    if !waits || !gone { say(b"  reader waits="); num(waits as i64); say(b" ended early="); num(early as i64); say(b" gone="); num(gone as i64); say(b"\n"); }
    waits && gone
}

pub unsafe fn phase19() {
    let sh = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0); // MAP_SHARED | MAP_ANONYMOUS
    if sh as isize <= 0 { verdict(b"killed_reader_leaves_no_page", false); return; }
    SH = sh.cast();
    mkdir(M19.as_ptr(), 0o755);
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon19(dev); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (dev / 100 % 10) as u8; opts[4] = b'0' + (dev / 10 % 10) as u8; opts[5] = b'0' + (dev % 10) as u8;
    let m = mount(b"pins19\0".as_ptr(), M19.as_ptr(), b"fuse.pins19\0".as_ptr(), 0, opts.as_ptr());
    close(dev);
    if m != 0 { say(b"  mount errno="); num(get_errno() as i64); say(b"\n"); }
    let mut ok = m == 0;
    // What the first ones allocate stays.
    for _ in 0..8 { ok = ok && round(); }
    let (reads, before) = (get(READS), mem_free_kib());
    for _ in 0..ROUNDS { ok = ok && round(); }
    // Each reader had pages of its own.
    let fresh = get(READS) - reads;
    let mut lost = before - mem_free_kib();
    for _ in 0..30 { if lost < LIMIT_KIB { break; } usleep(100_000); lost = before - mem_free_kib(); }
    say(b"  reads by the daemon="); num(fresh as i64); say(b" MemFree before="); num(before); say(b" KiB, less after="); num(lost); say(b" KiB\n");
    verdict(b"killed_reader_leaves_no_page", ok && before > 0 && fresh as usize >= ROUNDS && lost < LIMIT_KIB);
    kill_child(dp);
    for _ in 0..40 { if umount2(M19.as_ptr(), 0) == 0 { break; } usleep(100_000); }
    munmap(sh, 4096);
}
