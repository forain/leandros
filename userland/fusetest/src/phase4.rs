//! Phase 4: the FUSE data path (lane fuse2). A counting daemon with data files that exercises the page
//! cache (KEEP_CACHE / DIRECT_IO / readahead / write-through / WRITEBACK_CACHE), mmap and exec, notify
//! STORE / RETRIEVE / INVAL_INODE ranges, LSEEK, FALLOCATE and O_APPEND races. Mount A has no
//! writeback cache, mount B negotiates it (and is mounted noexec).
use super::*;
use leandros_libc::syscall::syscall3;

#[cfg(target_arch = "x86_64")] mod nr4 { pub const GETPID: usize = 39; pub const PWRITE64: usize = 18; pub const FSYNC: usize = 74; pub const FALLOCATE: usize = 285; pub const FSTAT: usize = 5; pub const PREAD64: usize = 17; }
#[cfg(target_arch = "aarch64")] mod nr4 { pub const GETPID: usize = 172; pub const PWRITE64: usize = 68; pub const FSYNC: usize = 82; pub const FALLOCATE: usize = 47; pub const FSTAT: usize = 80; pub const PREAD64: usize = 67; }

#[cfg(target_arch = "x86_64")] const ODIRECT4: i32 = 0o40000;
#[cfg(target_arch = "aarch64")] const ODIRECT4: i32 = 0o200000;
const MA: &[u8] = b"/tmp/fusemnt4a";
const MB: &[u8] = b"/tmp/fusemnt4b";
const SZ: u64 = 65536;
// Node ids.
const NOKEEP: u64 = 2; const KEEP: u64 = 3; const DIO: u64 = 4; const WB: u64 = 5; const APP: u64 = 6; const SPARSE: u64 = 7;
const HUGE: u64 = 16; const HUGEDIO: u64 = 17; const PERF: u64 = 15; const T0: u64 = 13; const BIG: u64 = 14; const NOLSEEK: u64 = 8; const FA: u64 = 9; const STATS: u64 = 10; const CTL: u64 = 11; const BIN: u64 = 12;

static mut GEN: u8 = 0;
static mut BINBUF: [u8; 1 << 20] = [0; 1 << 20];
static mut BINLEN: usize = 0;
static mut WBBUF: [u8; 65536] = [0; 65536];
static mut APPBUF: [u8; 65536] = [0; 65536];
static mut WBSZ: u64 = 0;
static mut BIGSZ: u64 = 0;
static mut FAILW: bool = false;
static mut APPSZ: u64 = 0;
static mut PUNCH: (u64, u64) = (0, 0);
/// Shared with the daemons: 1 = the hole of a FALLOCATE on "wb" is made and the answer waits, 2 = go on.
static mut STEP: *mut u32 = core::ptr::null_mut();
static mut D4: [u32; 24] = [0; 24];
const READS: usize = 0; const WRITES: usize = 1; const OPENS: usize = 2; const WCACHE: usize = 3; const WUID: usize = 4; const LSEEKS: usize = 5;
const FAS: usize = 6; const FAMODE: usize = 7; const FAOFF: usize = 8; const FALEN: usize = 9; const RETLEN: usize = 10; const RETB0: usize = 11;
const SETM: usize = 12; const FSYNCS: usize = 13; const APPOVL: usize = 14; const RDMAX: usize = 15; const WBPOP: usize = 16;

fn pat(i: u64) -> u8 { (((i * 7 + 13) & 0xff) as u8) ^ unsafe { GEN } }
fn node_of(name: &[u8]) -> u64 {
    match name { b"nokeep" => NOKEEP, b"keep" => KEEP, b"dio" => DIO, b"wb" => WB, b"app" => APP, b"sparse" => SPARSE,
                 b"nolseek" => NOLSEEK, b"fa" => FA, b"stats" => STATS, b"ctl" => CTL, b"bin" => BIN, b"t0" => T0, b"perf" => PERF, b"huge" => HUGE, b"hugedio" => HUGEDIO, b"big" => BIG, _ => 0 }
}
unsafe fn size_of(n: u64) -> u64 {
    match n { 1 => 4096, NOKEEP | KEEP | DIO | FA => SZ, WB => WBSZ, APP => APPSZ, SPARSE | NOLSEEK => 16384, STATS => 512, CTL => 0, BIN => BINLEN as u64, HUGE | HUGEDIO => 1u64 << 41, T0 => 65536, PERF => 1 << 20, BIG => BIGSZ, _ => 0 }
}
fn mode_of(n: u64) -> u32 { match n { 1 => 0o040755, BIN | HUGE | HUGEDIO => 0o100755, WB | APP | CTL | BIG => 0o100666, _ => 0o100644 } }
unsafe fn attr4(b: &mut [u8], n: u64) {
    p64(b, 0, n); p64(b, 8, size_of(n)); p64(b, 16, (size_of(n) + 511) / 512);
    p32(b, 60, mode_of(n)); p32(b, 64, if n == 1 { 2 } else { 1 }); p32(b, 80, 4096);
}
unsafe fn ent4(b: &mut [u8], n: u64) {
    for x in b[..128].iter_mut() { *x = 0; }
    p64(b, 0, n); p64(b, 16, 1000); p64(b, 24, if n == STATS || n == CTL || n == T0 { 0 } else { 1000 });
    attr4(&mut b[40..], n);
}
unsafe fn open_flags4(n: u64) -> u32 { match n { KEEP | FA => 2, DIO | STATS | CTL | HUGEDIO => 1, _ => 0 } }
unsafe fn content(n: u64, off: u64, dst: &mut [u8]) {
    for (k, d) in dst.iter_mut().enumerate() {
        let i = off + k as u64;
        *d = match n {
            BIN => BINBUF[i as usize],
            HUGE | HUGEDIO => if (i as usize) < BINLEN { BINBUF[i as usize] } else { 0 },
            FA => if i >= PUNCH.0 && i < PUNCH.1 { 0 } else { pat(i) },
            WB => WBBUF[i as usize],
            APP => APPBUF[i as usize],
            SPARSE | NOLSEEK => if (4096..8192).contains(&i) { pat(i) } else { 0 },
            _ => pat(i),
        };
    }
}
fn put_num(out: &mut [u8], o: usize, k: &[u8], v: u32) -> usize { crate::kv(out, o, k, v) }
unsafe fn stats4(out: &mut [u8]) -> usize {
    let mut o = 0;
    let names: [(&[u8], usize); 17] = [(b"reads=", READS), (b"writes=", WRITES), (b"opens=", OPENS), (b"wcache=", WCACHE), (b"wuid=", WUID), (b"lseeks=", LSEEKS),
        (b"fas=", FAS), (b"famode=", FAMODE), (b"faoff=", FAOFF), (b"falen=", FALEN), (b"retlen=", RETLEN), (b"retb0=", RETB0), (b"setm=", SETM),
        (b"fsyncs=", FSYNCS), (b"appovl=", APPOVL), (b"rdmax=", RDMAX), (b"wbpop=", WBPOP)];
    for (k, i) in names { o = put_num(out, o, k, D4[i]); }
    let (mut a, mut b) = (0u32, 0u32);
    let mut i = 0usize;
    while i + 16 <= APPSZ as usize { match APPBUF[i] { b'A' => a += 1, b'B' => b += 1, _ => {} } i += 16; }
    o = put_num(out, o, b"appa=", a); o = put_num(out, o, b"appb=", b); o = put_num(out, o, b"appsz=", APPSZ as u32);
    o = put_num(out, o, b"wbsz=", WBSZ as u32); o = put_num(out, o, b"wb0=", WBBUF[0] as u32);
    out[o] = b'\n'; o + 1
}
unsafe fn num_at(s: &[u8], i: &mut usize) -> u64 {
    while *i < s.len() && s[*i] == b' ' { *i += 1; }
    let mut v = 0u64;
    while *i < s.len() && s[*i].is_ascii_digit() { v = v * 10 + (s[*i] - b'0') as u64; *i += 1; }
    v
}
unsafe fn notify4(fd: i32, code: i32, head: &[u8], data: &[u8]) {
    static mut M: [u8; 70000] = [0; 70000];
    let n = 16 + head.len() + data.len();
    let m = &mut *(&raw mut M);
    p32(m, 0, n as u32); p32(m, 4, code as u32); p64(m, 8, 0);
    m[16..16 + head.len()].copy_from_slice(head);
    m[16 + head.len()..n].copy_from_slice(data);
    write(fd, m.as_ptr(), n);
}
/// "S n off len" store, "R n off len" retrieve, "I n off len" inval, "M" content change.
unsafe fn ctl(fd: i32, cmd: &[u8]) {
    let mut i = 1usize;
    match cmd[0] {
        b'M' => GEN ^= 0x40,
        b'F' => FAILW = true,
        b'f' => FAILW = false,
        c => {
            let (n, off, len) = (num_at(cmd, &mut i), num_at(cmd, &mut i), num_at(cmd, &mut i));
            let mut h = [0u8; 24];
            match c {
                b'S' => {
                    p64(&mut h, 0, n); p64(&mut h, 8, off); p32(&mut h, 16, len as u32);
                    let mut d = [0u8; 8192];
                    for k in 0..(len as usize).min(d.len()) { d[k] = pat(off + k as u64) ^ 0x55; }
                    notify4(fd, 4, &h, &d[..(len as usize).min(d.len())]);
                }
                b'R' => { let mut r = [0u8; 32]; p64(&mut r, 0, 0x1234); p64(&mut r, 8, n); p64(&mut r, 16, off); p32(&mut r, 24, len as u32); notify4(fd, 5, &r, &[]); }
                b'I' => { p64(&mut h, 0, n); p64(&mut h, 8, off); p64(&mut h, 16, len); notify4(fd, 2, &h, &[]); }
                _ => {}
            }
        }
    }
}

unsafe fn daemon4(fd: i32, wb: bool) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 70000] = [0; 70000];
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let op = u32at(rq, 4); let uniq = u64at(rq, 8); let node = u64at(rq, 16); let uid = u32at(rq, 24);
        let body = &rq[40..];
        let out = &mut *(&raw mut OUT);
        let mut err: i32 = 0; let mut blen = 0usize;
        match op {
            26 => {
                let fl = u32at(body, 12) & if wb { 1 << 16 } else { 0 };
                p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 40); p32(&mut out[16..], 8, 65536);
                p32(&mut out[16..], 12, fl); p32(&mut out[16..], 20, 65536); blen = 64;
            }
            2 | 36 => continue,
            42 => continue,
            41 => { D4[RETLEN] = u32at(body, 16); D4[RETB0] = if body.len() > 40 { body[40] as u32 } else { 999 }; continue; }
            1 => {
                let nm = &body[..body.len() - 1];
                let t = node_of(nm);
                if node != 1 || t == 0 { err = -2; } else { ent4(&mut out[16..], t); blen = 128; }
            }
            3 => { p64(&mut out[16..], 0, if node == STATS || node == CTL || node == T0 { 0 } else { 1000 }); attr4(&mut out[32..], node); blen = 16 + 88; }
            4 => {
                let valid = u32at(body, 0);
                if valid & 8 != 0 { let s = u64at(body, 16); if node == BIG { BIGSZ = s; } if node == WB { WBSZ = s; } if node == APP { APPSZ = s; } }
                if valid & 32 != 0 { D4[SETM] += 1; }
                p64(&mut out[16..], 0, 1000); attr4(&mut out[32..], node); blen = 16 + 88;
            }
            14 => { D4[OPENS] += 1; p64(&mut out[16..], 0, 50 + node); p32(&mut out[16..], 8, open_flags4(node)); blen = 16; }
            27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            15 => {
                let (off, sz) = (u64at(body, 8), u32at(body, 16) as usize);
                if node != STATS { D4[READS] += 1; if sz as u32 > D4[RDMAX] { D4[RDMAX] = sz as u32; } }
                if node == STATS {
                    let mut t = [0u8; 512]; let l = stats4(&mut t);
                    let s = (off as usize).min(l); let e = (s + sz).min(l);
                    out[16..16 + e - s].copy_from_slice(&t[s..e]); blen = e - s;
                } else {
                    let total = size_of(node);
                    let e = total.min(off + sz as u64);
                    if off < e { content(node, off, &mut out[16..16 + (e - off) as usize]); blen = (e - off) as usize; }
                }
            }
            16 => {
                let (off, sz, wf) = (u64at(body, 8), u32at(body, 16) as usize, u32at(body, 20));
                let data = &body[40..40 + sz];
                if FAILW && node == WB { err = -5; p32(&mut out[16..], 0, 0); p32(out, 0, 16); p32(out, 4, err as u32); p64(out, 8, uniq); write(fd, out.as_ptr(), 16); continue; }
                if node == CTL { ctl(fd, data); } else if node == BIG { if off + sz as u64 > BIGSZ { BIGSZ = off + sz as u64; } } else {
                    D4[WRITES] += 1; D4[WUID] = uid; if wf & 1 != 0 { D4[WCACHE] += 1; }
                    let (buf, sizep): (&mut [u8], &mut u64) = if node == WB { (&mut WBBUF[..], &mut *(&raw mut WBSZ)) } else { (&mut APPBUF[..], &mut *(&raw mut APPSZ)) };
                    if node == APP && off < *sizep && !wb { D4[APPOVL] += 1; }
                    if node == WB && wb && off == 0 { D4[WBPOP] += 1; }
                    if (off as usize) + sz <= buf.len() && (node == WB || node == APP) {
                        buf[off as usize..off as usize + sz].copy_from_slice(data);
                        if off + sz as u64 > *sizep { *sizep = off + sz as u64; }
                    }
                }
                p32(&mut out[16..], 0, sz as u32); blen = 8;
            }
            43 => {
                let (off, len, mode) = (u64at(body, 8), u64at(body, 16), u32at(body, 24));
                D4[FAS] += 1; D4[FAMODE] = mode; D4[FAOFF] = off as u32; D4[FALEN] = len as u32;
                if mode & 2 != 0 { PUNCH = (off, off + len); }
                if mode & 2 != 0 && node == WB {
                    WBBUF[off as usize..(off + len) as usize].fill(0);
                    // The hole is made, the caller still waits: now the test's child stores through its mapping.
                    if !STEP.is_null() { STEP.write_volatile(1); for _ in 0..300 { if STEP.read_volatile() == 2 { break; } usleep(10_000); } }
                }
            }
            46 => {
                D4[LSEEKS] += 1;
                let (off, wh) = (u64at(body, 8), u32at(body, 16));
                if node != SPARSE { err = -38; }
                else if wh == 3 { if off < 4096 { p64(&mut out[16..], 0, 4096); blen = 8; } else if off < 8192 { p64(&mut out[16..], 0, off); blen = 8; } else { err = -6; } }
                else { if off < 4096 { p64(&mut out[16..], 0, off); blen = 8; } else if off < 8192 { p64(&mut out[16..], 0, 8192); blen = 8; } else if off < 16384 { p64(&mut out[16..], 0, off); blen = 8; } else { err = -6; } }
            }
            20 => { D4[FSYNCS] += 1; }
            25 | 18 | 29 => {}
            17 => { p64(&mut out[16..], 0, 100); p64(&mut out[16..], 8, 50); p64(&mut out[16..], 16, 50); p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

/// A number of /proc/kmemstat ("name value" lines), -1 if it cannot be read.
unsafe fn kmemstat(name: &[u8]) -> i64 {
    static mut T: [u8; 16384] = [0; 16384];
    let t = &mut *(&raw mut T);
    let n = slurp(b"/proc/kmemstat\0", t);
    if n <= 0 { return -1; }
    for l in t[..n as usize].split(|&c| c == b'\n') {
        if l.len() > name.len() && l.starts_with(name) && l[name.len()] == b' ' {
            let mut i = name.len() + 1;
            return num_at(l, &mut i) as i64;
        }
    }
    -1
}

/// `fusetest oom` (runtests suite "fuseoom", 1G guest): 64 MiB are written to a file of a write-back mount, and synced, while
/// another process holds all memory but 8 MiB. Every write has to land: by writing back and reclaiming, or, when that gives
/// nothing, by waiting for the OOM killer to stop the holder. Never ENOMEM, and no deadlock with the daemon.
pub unsafe fn oom_write() -> i32 {
    let Some(pb) = mount4(MB, true, 0) else { verdict(b"fuseoom_mount", false); return 1 };
    let (rsv, mut fds) = (kmemstat(b"reserve_pages"), [0i32; 2]);
    if rsv < 0 || pipe(fds.as_mut_ptr()) != 0 { verdict(b"fuseoom_setup", false); kill_child(pb); return 1; }
    let hog = fork();
    if hog == 0 {
        close(fds[0]);
        loop {
            let free = kmemstat(b"free_pages");
            if free >= 0 && free <= rsv + 2048 { break; }
            let p = mmap(core::ptr::null_mut(), 1 << 20, 3, 0x22, -1, 0);
            if p as isize == -1 { break; }
            let mut o = 0; while o < 1 << 20 { p.cast::<u8>().add(o).write_volatile(1); o += 4096; }
        }
        write(fds[1], b"h".as_ptr(), 1);
        loop { usleep(1_000_000); }
    }
    close(fds[1]);
    let mut b = [0u8; 1];
    let held = read(fds[0], b.as_mut_ptr(), 1) == 1;
    close(fds[0]);
    static BLOCK: [u8; 65536] = [0x3c; 65536];
    let f = open_in(MB, b"big", O_RDWR);
    let (mut done, mut e) = (0usize, 0);
    while f >= 0 && done < 64 << 20 {
        let n = write(f, BLOCK.as_ptr(), BLOCK.len());
        if n != BLOCK.len() as isize { e = get_errno(); break; }
        done += BLOCK.len();
    }
    let s = syscall1(nr4::FSYNC, f as usize);
    let mut st = 0;
    let killed = wait4(hog, &mut st, 1, core::ptr::null_mut()) == hog;
    if !killed { kill_child(hog); }
    say(b"  fuseoom: KiB="); num((done >> 10) as i64); say(b" errno="); num(e as i64); say(b" fsync="); num(s as i64);
    say(if killed { b" holder stopped by the OOM killer\n" } else { b" holder still there\n" });
    let ok = held && f >= 0 && done == 64 << 20 && s == 0;
    verdict(b"fuseoom_writes_land", ok);
    if f >= 0 { close(f); }
    umount2(b"/tmp/fusemnt4b\0".as_ptr(), 0);
    kill_child(pb);
    if ok { 0 } else { 1 }
}

// ── test helpers ─────────────────────────────────────────────────────────────

fn pth(buf: &mut [u8; 80], mnt: &[u8], name: &[u8]) -> *const u8 {
    buf[..mnt.len()].copy_from_slice(mnt); buf[mnt.len()] = b'/';
    buf[mnt.len() + 1..mnt.len() + 1 + name.len()].copy_from_slice(name); buf[mnt.len() + 1 + name.len()] = 0;
    buf.as_ptr()
}
unsafe fn st4(mnt: &[u8], key: &[u8]) -> i64 {
    let mut p = [0u8; 80]; let mut b = [0u8; 512];
    let f = open(pth(&mut p, mnt, b"stats"), O_RDONLY, 0);
    if f < 0 { return -1000; }
    let mut tot = 0usize;
    loop { let n = read(f, b.as_mut_ptr().add(tot), 512 - tot); if n <= 0 { break; } tot += n as usize; }
    close(f);
    kvget(&b[..tot], key)
}
unsafe fn ctl4(mnt: &[u8], cmd: &[u8]) -> bool {
    let mut p = [0u8; 80];
    let f = open(pth(&mut p, mnt, b"ctl"), O_WRONLY, 0);
    if f < 0 { return false; }
    let n = write(f, cmd.as_ptr(), cmd.len());
    close(f);
    n as usize == cmd.len()
}
unsafe fn fstat_size_mtime(fd: i32) -> (u64, u64) {
    let mut st = [0u8; 256];
    if syscall2(nr4::FSTAT, fd as usize, st.as_mut_ptr() as usize) < 0 { return (u64::MAX, 0); }
    (u64at(&st, 48), u64at(&st, 88))
}
unsafe fn rd_at(fd: i32, off: u64, buf: &mut [u8]) -> isize { syscall4(nr4::PREAD64, fd as usize, buf.as_mut_ptr() as usize, buf.len(), off as usize) }
unsafe fn pat_ok(buf: &[u8], off: u64, xor: u8) -> bool { buf.iter().enumerate().all(|(k, b)| *b == pat(off + k as u64) ^ xor) }
unsafe fn open_in(mnt: &[u8], name: &[u8], fl: i32) -> i32 { let mut p = [0u8; 80]; open(pth(&mut p, mnt, name), fl, 0) }

unsafe fn mount4(mnt: &[u8], wb: bool, mflags: usize) -> Option<i32> { mount4_for(mnt, wb, mflags, true) }
/// `others`: with `allow_other`.
pub(super) unsafe fn mount4_for(mnt: &[u8], wb: bool, mflags: usize, others: bool) -> Option<i32> {
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { return None; }
    let mut mp = [0u8; 80]; mp[..mnt.len()].copy_from_slice(mnt);
    mkdir(mp.as_ptr(), 0o755);
    let pid = fork();
    if pid == 0 { daemon4(fd, wb); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    if !others { opts[42] = 0; } // before ",allow_other"
    let r = mount(b"fuse4fs\0".as_ptr(), mp.as_ptr(), b"fuse.fuse4fs\0".as_ptr(), mflags, opts.as_ptr());
    close(fd);
    if r != 0 { kill_child(pid); return None; }
    Some(pid)
}

/// This program is the content of "bin".
pub(super) unsafe fn load_bin() {
    let n = slurp(b"/proc/self/exe\0", &mut *(&raw mut BINBUF));
    BINLEN = if n > 0 { n as usize } else { 0 };
}

pub unsafe fn exec_child_main(argc: i32, argv: *const *const u8) -> Option<i32> {
    if argc >= 2 { let p = *argv.add(1); if *p == b'f' && *p.add(1) == b'4' && *p.add(2) == b'x' { return Some(77); } }
    if argc >= 2 { let p = *argv.add(1); if *p == b'f' && *p.add(1) == b'4' && *p.add(2) == b'o' { return Some(phase21::exe_child()); } }
    None
}

/// Prints open+read+close and a 1 MiB sequential read, twice.
unsafe fn perf4() {
    const MP: &[u8] = b"/tmp/fusemnt4p";
    for _ in 0..2 {
        let Some(pp) = mount4(MP, false, 2) else { continue };
        let mut buf = [0u8; 4096];
        let t0 = now_ns();
        for _ in 0..300 { let f = open_in(MP, b"nokeep", O_RDONLY); if f >= 0 { let _ = read(f, buf.as_mut_ptr(), 4096); close(f); } }
        let t1 = now_ns();
        static mut MB1: [u8; 65536] = [0; 65536];
        let mut tot = 0isize;
        let t2 = now_ns();
        for _ in 0..8 { let f = open_in(MP, b"perf", O_RDONLY); if f >= 0 { loop { let n = read(f, (&raw mut MB1).cast::<u8>(), 65536); if n <= 0 { break; } tot += n; } close(f); } }
        let t3 = now_ns();
        say(b"  perf:");
        say(b" open+read+close ns/op="); num((t1 - t0) / 300);
        say(b" 1MiB seq read us="); num((t3 - t2) / 8000); say(b" bytes="); num(tot as i64); say(b"\n");
        kill_child(pp);
        umount2(b"/tmp/fusemnt4p\0".as_ptr(), 0);
    }
}

/// `Cached:` of /proc/meminfo in kB (page cache of every file system).
unsafe fn cached_kb() -> i64 {
    let mut b = [0u8; 2048];
    let n = slurp(b"/proc/meminfo\0", &mut b).max(0) as usize;
    let k = b"\nCached:";
    let Some(at) = b[..n].windows(k.len()).position(|w| w == k) else { return -1 };
    let mut i = at + k.len();
    while i < n && b[i] == b' ' { i += 1; }
    num_at(&b, &mut i) as i64
}

/// The pages of a file that is open when its mount is detached, or whose daemon is dead, go with the mount.
unsafe fn umount_frees_cache() {
    // Filled here: in .data it would make this program too big for the exec tests' `BINBUF`.
    static mut CH: [u8; 1 << 20] = [0; 1 << 20];
    (*(&raw mut CH)).fill(0x5a);
    for (name, dead) in [(&b"fuse4_detach_open_file_frees_cache"[..], false), (&b"fuse4_umount_dead_daemon_frees_cache"[..], true)] {
        let Some(p) = mount4(MB, true, 2) else { verdict(name, false); continue };
        let c0 = cached_kb();
        let f = open_in(MB, b"big", O_RDWR);
        let mut ok = f >= 0;
        for _ in 0..32 { ok &= write(f, (&raw const CH).cast::<u8>(), 1 << 20) == 1 << 20; }
        ok &= syscall1(nr4::FSYNC, f as usize) == 0;
        let c1 = cached_kb();
        if dead { kill_child(p); }
        let u = umount2(b"/tmp/fusemnt4b\0".as_ptr(), 2);
        close(f);
        if !dead { kill_child(p); }
        let mut c2 = cached_kb();
        for _ in 0..50 { if c2 < c0 + 8192 { break; } usleep(100_000); c2 = cached_kb(); }
        say(b"  cached kB before="); num(c0); say(b" written="); num(c1); say(b" after umount="); num(c2); say(b"\n");
        verdict(name, ok && u == 0 && c1 > c0 + 24576 && c2 < c0 + 8192);
    }
}

/// remount,ro of a FUSE mount: EBUSY with a file open for writing, then no change gets through until remount,rw. It used to answer 0
/// and leave the mount writable. Also of a mount that began read-only, and of one whose daemon is dead.
unsafe fn remount_ro() {
    const MZ: &[u8] = b"/tmp/fusemnt4b\0";
    let again = |fl: usize| { let r = mount(core::ptr::null(), MZ.as_ptr(), core::ptr::null(), 32 | fl, core::ptr::null()); if r == 0 { 0 } else { get_errno() } };
    for wb in [false, true] {
        let Some(p) = mount4(MB, wb, 2) else { verdict(b"fuse4_remount_ro", false); return };
        let f = open_in(MB, b"wb", O_RDWR);
        let mut b = [b'r'; 100];
        let w = write(f, b.as_ptr(), 100) == 100;
        let busy = again(1 | 2);
        let w2 = write(f, b.as_ptr(), 100) == 100; // refused: still read-write
        close(f);
        let ro = again(1 | 2);
        let g = open_in(MB, b"wb", O_RDWR);
        let ge = get_errno();
        if g >= 0 { close(g); }
        let h = open_in(MB, b"wb", O_RDONLY);
        let rd = read(h, b.as_mut_ptr(), 100) == 100 && b[0] == b'r';
        close(h);
        let rw = again(2);
        let f = open_in(MB, b"wb", O_RDWR);
        let w3 = write(f, b.as_ptr(), 100) == 100;
        close(f);
        kill_child(p);
        let dead = again(1 | 2); // nothing is dirty or open: no call to the daemon is needed
        umount2(MZ.as_ptr(), 2);
        say(b"  open for writing="); num(busy as i64); say(b" ro="); num(ro as i64); say(b" open="); num(ge as i64);
        say(b" rw="); num(rw as i64); say(b" dead="); num(dead as i64); say(b"\n");
        verdict(if wb { b"fuse4_remount_ro_writeback" } else { b"fuse4_remount_ro" },
                w && busy == 16 && w2 && ro == 0 && g < 0 && ge == 30 && rd && rw == 0 && w3 && dead == 0);
    }
    // A mount that began read-only can be made writable.
    let Some(p) = mount4(MB, false, 1 | 2) else { verdict(b"fuse4_remount_rw_after_ro_mount", false); return };
    let g = open_in(MB, b"wb", O_RDWR);
    let ge = get_errno();
    let rw = again(2);
    let f = open_in(MB, b"wb", O_RDWR);
    if f >= 0 { close(f); }
    kill_child(p);
    umount2(MZ.as_ptr(), 2);
    verdict(b"fuse4_remount_rw_after_ro_mount", g < 0 && ge == 30 && rw == 0 && f >= 0);
}

/// umount -f ends the connection first (the daemon reads ENODEV, calls get ENOTCONN) and then follows the rule of every umount:
/// EBUSY while a file is open. Also by way of a bind mount of the file system.
unsafe fn umount_force_busy() {
    const MZ: &[u8] = b"/tmp/fusemnt4b\0"; const BZ: &[u8] = b"/tmp/fusebind4\0"; const B: &[u8] = b"/tmp/fusebind4";
    mkdir(BZ.as_ptr(), 0o755);
    for bind in [false, true] {
        let Some(p) = mount4(MB, false, 2) else { verdict(b"fuse4_umount_force_busy", false); return };
        let b = if bind { mount(MZ.as_ptr(), BZ.as_ptr(), core::ptr::null(), 4096, core::ptr::null()) } else { 0 };
        let (at, dir) = if bind { (BZ, B) } else { (MZ, MB) };
        let f = open_in(dir, b"nokeep", O_RDONLY);
        let mut x = [0u8; 16];
        let ok = f >= 0 && rd_at(f, 0, &mut x) == 16;
        let plain = if umount2(at.as_ptr(), 0) == 0 { 0 } else { get_errno() };
        let alive = rd_at(f, 16, &mut x) == 16; // a plain one leaves the daemon alone
        let force = if umount2(at.as_ptr(), 1) == 0 { 0 } else { get_errno() };
        let rd = if rd_at(f, 32768, &mut x) >= 0 { 0 } else { get_errno() };
        // The daemon ends by itself: its read of /dev/fuse failed.
        let mut st = -1;
        let mut gone = false;
        for _ in 0..50 { if wait4(p, &mut st, 1, core::ptr::null_mut()) == p { gone = true; break; } usleep(100_000); }
        if !gone { kill_child(p); }
        close(f);
        let last = umount2(at.as_ptr(), 0);
        if bind { umount2(MZ.as_ptr(), 2); }
        say(b"  plain="); num(plain as i64); say(b" force="); num(force as i64); say(b" read="); num(rd as i64);
        say(b" daemon ended="); num(gone as i64); say(b" last="); num(last as i64); say(b"\n");
        verdict(if bind { b"fuse4_umount_force_busy_bind" } else { b"fuse4_umount_force_busy" },
                b == 0 && ok && plain == 16 && alive && force == 16 && rd != 0 && gone && last == 0);
        if last != 0 { umount2(at.as_ptr(), 2); umount2(MZ.as_ptr(), 2); }
    }
}

/// Four umounts at once of a mount whose daemon is dead: one does it, for the others there is no mount (EINVAL). The kernel once
/// stopped when the slower one found the connection gone.
unsafe fn umount_dead_daemon_race() {
    let mut ok = true;
    for _ in 0..40 {
        let Some(p) = mount4(MB, false, 2) else { ok = false; break };
        kill_child(p);
        let at = now_ns() + 20_000_000;
        let mut kids = [0i32; 4];
        for k in kids.iter_mut() {
            *k = fork();
            if *k == 0 {
                while now_ns() < at {}
                let r = umount2(b"/tmp/fusemnt4b\0".as_ptr(), 2);
                exit(if r == 0 { 0 } else { get_errno() });
            }
        }
        let (mut done, mut none) = (0, 0);
        for k in kids {
            let mut st = -1;
            if k > 0 { wait4(k, &mut st, 0, core::ptr::null_mut()); }
            match st { 0 => done += 1, 0x1600 => none += 1, _ => { say(b"  umount status "); num(st as i64); say(b"\n"); } }
        }
        if (done, none) != (1, 3) { ok = false; umount2(b"/tmp/fusemnt4b\0".as_ptr(), 2); break; }
    }
    verdict(b"fuse4_umount_race_dead_daemon", ok);
}

/// A store through a mapping while the daemon punches a hole: no byte from before the hole comes back, neither in the
/// mapping nor (written back with the page) in the daemon's file. What lies next to the hole in its first and last
/// page stays, a store there too.
unsafe fn punch_and_mapped_store() {
    const N: usize = 5 * 4096;
    const LO: usize = 2048; const HI: usize = 4 * 4096 + 1024;
    static mut BUF: [u8; N] = [0; N];
    let buf = &mut *(&raw mut BUF);
    let f = open_in(MB, b"wb", O_RDWR);
    buf.fill(b'O');
    let mut ok = f >= 0 && !STEP.is_null() && syscall4(nr4::PWRITE64, f as usize, buf.as_ptr() as usize, N, 0) == N as isize
        && syscall1(nr4::FSYNC, f as usize) == 0;
    let p = mmap(core::ptr::null_mut(), N, 3, 1, f, 0);
    ok &= p as isize != -1;
    if ok {
        for i in 0..5 { ok &= core::ptr::read_volatile(p.add(i * 4096)) == b'O'; }
        STEP.write_volatile(0);
        let pid = fork();
        if pid == 0 {
            for _ in 0..300 { if STEP.read_volatile() == 1 { break; } usleep(10_000); }
            if STEP.read_volatile() != 1 { exit(1); }
            for at in [0, 4096 + 5, 3 * 4096 + 7, N - 1] { core::ptr::write_volatile(p.add(at), b'n'); }
            STEP.write_volatile(2);
            exit(0);
        }
        let r = syscall4(nr4::FALLOCATE, f as usize, 3, LO, HI - LO);
        let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
        let good = |b: &[u8]| b.iter().enumerate().all(|(i, &c)| if i >= LO && i < HI { c == 0 } else { c == if i == 0 || i == N - 1 { b'n' } else { b'O' } });
        let mapped = good(core::slice::from_raw_parts(p, N));
        let y = syscall1(nr4::FSYNC, f as usize);
        munmap(p, N);
        close(f);
        // no KEEP_CACHE: this open drops the cached pages, the bytes are the daemon's
        let g = open_in(MB, b"wb", O_RDONLY);
        let n = rd_at(g, 0, buf);
        let stored = n == N as isize && good(buf);
        close(g);
        say(b"  punch="); num(r as i64); say(b" child="); num(st as i64); say(b" fsync="); num(y as i64); say(b" mapping ok="); num(mapped as i64); say(b" daemon ok="); num(stored as i64); say(b"\n");
        ok = ok && r == 0 && st == 0 && y == 0 && mapped && stored;
    } else if f >= 0 { close(f); }
    verdict(b"fuse4_punch_hole_during_mapped_store", ok);
}

pub unsafe fn phase4() {
    let step = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0); // MAP_SHARED | MAP_ANONYMOUS
    if step as isize != -1 { STEP = step as *mut u32; }
    // The binary the daemon serves for the exec tests (this very program).
    load_bin();

    // ═══ mount A: write-through page cache ═══
    let Some(pa) = mount4(MA, false, 2) else { verdict(b"fuse4_mount_a", false); return };
    verdict(b"fuse4_mount_a", true);
    let mut buf = [0u8; 4096];

    // mmap read (demand-free private copy) of a FUSE file: bytes match, offsets inside the file.
    let f = open_in(MA, b"nokeep", O_RDONLY);
    let p = mmap(core::ptr::null_mut(), SZ as usize, 1, 2, f, 0);
    let ok = p as isize != -1 && { let s = core::slice::from_raw_parts(p, SZ as usize); pat_ok(&s[0..64], 0, 0) && pat_ok(&s[4093..4101], 4093, 0) && pat_ok(&s[65500..65536], 65500, 0) };
    verdict(b"fuse4_mmap_read", ok);
    if p as isize != -1 { munmap(p, SZ as usize); } // a live mapping keeps the mount busy (as on Linux)
    // MAP_SHARED + PROT_WRITE on a descriptor opened read-only is refused (EACCES).
    let q = mmap(core::ptr::null_mut(), 4096, 3, 1, f, 0);
    verdict(b"fuse4_mmap_shared_write_on_rdonly_fd_eacces", q as isize == -1 && get_errno() == 13);
    close(f);
    // MAP_SHARED PROT_READ shows the file bytes; MAP_PRIVATE PROT_WRITE is copy-on-write (the store stays
    // local, a re-read of the file still gives the daemon's bytes). Same on =y and =m (eager private copy).
    {
        let f = open_in(MA, b"nokeep", O_RDWR);
        let p = mmap(core::ptr::null_mut(), 8192, 1, 1, f, 0);
        let ok = p as isize != -1 && pat_ok(core::slice::from_raw_parts(p, 8192), 0, 0);
        verdict(b"fuse4_mmap_shared_read", ok);
        if p as isize != -1 { munmap(p, 8192); }
        let q = mmap(core::ptr::null_mut(), 8192, 3, 2, f, 0);
        let mut ok = q as isize != -1;
        if ok {
            *q.add(100) ^= 0xff;
            let mut b = [0u8; 4];
            let n = rd_at(f, 100, &mut b);
            ok = n == 4 && pat_ok(&b, 100, 0) && *q.add(100) == pat(100) ^ 0xff && pat_ok(core::slice::from_raw_parts(q.add(4096), 64), 4096, 0);
        }
        verdict(b"fuse4_mmap_private_write_cow", ok);
        if q as isize != -1 { munmap(q, 8192); }
        close(f);
    }

    // exec of a FUSE file: x bit honoured, binary runs from the mount.
    if BINLEN > 0 {
        let mut bp = [0u8; 80]; pth(&mut bp, MA, b"bin");
        let pid = fork();
        if pid == 0 { let a: [*const u8; 3] = [bp.as_ptr(), b"f4x\0".as_ptr(), core::ptr::null()]; let e: [*const u8; 1] = [core::ptr::null()]; execve(bp.as_ptr(), a.as_ptr(), e.as_ptr()); exit(99); }
        let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
        verdict(b"fuse4_mmap_exec", (st >> 8) & 0xff == 77);
    } else { verdict(b"fuse4_mmap_exec", false); }
    { let mut bp = [0u8; 80]; pth(&mut bp, MA, b"nokeep");
      let a: [*const u8; 2] = [bp.as_ptr(), core::ptr::null()]; let e: [*const u8; 1] = [core::ptr::null()];
      let pid = fork();
      if pid == 0 { let r = execve(bp.as_ptr(), a.as_ptr(), e.as_ptr()); exit(if r < 0 && get_errno() == 13 { 55 } else { 56 }); }
      let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
      verdict(b"fuse4_exec_without_x_bit_eacces", (st >> 8) & 0xff == 55); }

    // readahead + page cache: a sequential 64 KiB read in 4 KiB steps costs a handful of READs; a second pass none.
    let f = open_in(MA, b"keep", O_RDONLY);
    let r0 = st4(MA, b"reads=");
    let mut good = true;
    for i in 0..16u64 { let n = read(f, buf.as_mut_ptr(), 4096); good &= n == 4096 && pat_ok(&buf, i * 4096, 0); }
    let r1 = st4(MA, b"reads=");
    verdict(b"fuse4_readahead_few_reads", good && r1 - r0 >= 1 && r1 - r0 <= 5);
    for i in 0..16u64 { let n = rd_at(f, i * 4096, &mut buf); good &= n == 4096 && pat_ok(&buf, i * 4096, 0); }
    verdict(b"fuse4_cached_reread_no_reads", good && st4(MA, b"reads=") == r1);
    close(f);
    // KEEP_CACHE: a reopen keeps the pages (no READ); without it the reopen drops them (READ again).
    let f = open_in(MA, b"keep", O_RDONLY);
    let n = rd_at(f, 0, &mut buf); close(f);
    verdict(b"fuse4_keep_cache_survives_reopen", n == 4096 && st4(MA, b"reads=") == r1);
    let f = open_in(MA, b"nokeep", O_RDONLY);
    let _ = rd_at(f, 0, &mut buf); let a = st4(MA, b"reads=");
    let _ = rd_at(f, 0, &mut buf); let same = st4(MA, b"reads=") == a;
    close(f);
    let f = open_in(MA, b"nokeep", O_RDONLY);
    let _ = rd_at(f, 0, &mut buf); close(f);
    verdict(b"fuse4_no_keep_cache_reopen_rereads", same && st4(MA, b"reads=") > a);
    // DIRECT_IO: every read reaches the daemon.
    let f = open_in(MA, b"dio", O_RDONLY);
    let d0 = st4(MA, b"reads=");
    let _ = rd_at(f, 0, &mut buf); let _ = rd_at(f, 0, &mut buf); let _ = rd_at(f, 0, &mut buf);
    verdict(b"fuse4_direct_io_bypasses_cache", st4(MA, b"reads=") - d0 == 3);
    close(f);

    // O_DIRECT on a cached file (no FOPEN_DIRECT_IO): its reads reach the daemon although the pages are cached, and neither
    // fill nor use the cache; its write drops the cached pages of the range, so a plain read asks the daemon again.
    #[repr(align(4096))] struct Al([u8; 4096]);
    static mut AL: Al = Al([0; 4096]);
    let al = &mut *(&raw mut AL);
    let (c, d) = (open_in(MA, b"keep", O_RDONLY), open_in(MA, b"keep", O_RDONLY | ODIRECT4));
    let _ = rd_at(c, 0, &mut buf); // cached
    let r0 = st4(MA, b"reads=");
    let (a, b) = (rd_at(d, 0, &mut al.0), rd_at(d, 0, &mut al.0));
    let got = pat_ok(&al.0, 0, 0);
    let r1 = st4(MA, b"reads=");
    let _ = rd_at(c, 0, &mut buf);
    verdict(b"fuse4_odirect_read_bypasses_cache", c >= 0 && d >= 0 && a == 4096 && b == 4096 && got && r1 - r0 == 2 && st4(MA, b"reads=") == r1);
    close(c); close(d);

    // write-through: the WRITE reaches the daemon at once, plain (no FUSE_WRITE_CACHE), and the cache stays coherent.
    let f = open_in(MA, b"wb", O_RDWR);
    let w0 = st4(MA, b"writes=");
    let ok = write(f, b"hello world".as_ptr(), 11) == 11;
    let mut rb = [0u8; 16];
    let rn = rd_at(f, 0, &mut rb[..11]);
    verdict(b"fuse4_write_through_immediate", ok && st4(MA, b"writes=") - w0 == 1 && st4(MA, b"wcache=") == 0 && rn == 11 && &rb[..11] == b"hello world");
    close(f);
    // The same for a write: the cached pages of the range go.
    #[repr(align(4096))] struct Al2([u8; 4096]);
    static mut AL2: Al2 = Al2([0; 4096]);
    let al = &mut *(&raw mut AL2);
    let (c, d) = (open_in(MA, b"wb", O_RDWR), open_in(MA, b"wb", O_RDWR | ODIRECT4));
    let _ = rd_at(c, 0, &mut buf[..11]); // cached (the file holds "hello world")
    al.0 = [b'z'; 4096];
    let (w0, r0) = (st4(MA, b"writes="), st4(MA, b"reads="));
    let n = syscall4(nr4::PWRITE64, d as usize, al.0.as_ptr() as usize, 4096, 0);
    let (w1, r1) = (st4(MA, b"writes="), st4(MA, b"reads="));
    let m = rd_at(c, 0, &mut buf);
    let fresh = m == 4096 && buf.iter().all(|&x| x == b'z');
    verdict(b"fuse4_odirect_write_drops_cache", c >= 0 && d >= 0 && n == 4096 && w1 - w0 == 1 && r1 == r0 && fresh && st4(MA, b"reads=") > r1);
    close(c); close(d);

    // notify STORE fills the cache: the next read is served without a READ, with the stored bytes.
    let ok = ctl4(MA, b"S 3 8192 4096");
    let f = open_in(MA, b"keep", O_RDONLY);
    let r = st4(MA, b"reads=");
    let n = rd_at(f, 8192, &mut buf);
    verdict(b"fuse4_notify_store", ok && n == 4096 && pat_ok(&buf, 8192, 0x55) && st4(MA, b"reads=") == r);
    // notify RETRIEVE returns cached bytes (the page just stored).
    let ok = ctl4(MA, b"R 3 8192 4096");
    let mut tries = 0; while st4(MA, b"retlen=") <= 0 && tries < 50 { usleep(20000); tries += 1; }
    say(b"  retlen="); num(st4(MA, b"retlen=")); say(b" retb0="); num(st4(MA, b"retb0=")); say(b"\n");
    verdict(b"fuse4_notify_retrieve", ok && st4(MA, b"retlen=") == 4096 && st4(MA, b"retb0=") == (pat(8192) ^ 0x55) as i64);
    // INVAL_INODE data range: change the file silently, invalidate only page 1: page 0 stale, page 1 fresh.
    let _ = rd_at(f, 0, &mut buf); let _ = rd_at(f, 4096, &mut buf);
    ctl4(MA, b"M");
    let ok = ctl4(MA, b"I 3 4096 4096");
    let n0 = rd_at(f, 0, &mut buf); let s0 = n0 == 4096 && pat_ok(&buf, 0, 0);
    let n1 = rd_at(f, 4096, &mut buf); let fresh = n1 == 4096 && pat_ok(&buf, 4096, 0x40);
    verdict(b"fuse4_inval_inode_data_range", ok && s0 && fresh);
    close(f);

    // notify STORE from a single-threaded daemon, attributes never cached (attr_timeout=0): the STORE must
    // not ask the daemon for attributes from inside the daemon's own write() (deadlock).
    { let f = open_in(MA, b"t0", O_RDONLY);
      let ok = ctl4(MA, b"S 13 0 4096");
      let ok2 = ctl4(MA, b"R 13 0 4096");
      verdict(b"fuse4_notify_store_retrieve_attr_timeout0_no_hang", f >= 0 && ok && ok2);
      if f >= 0 { close(f); } }

    // LSEEK: SEEK_DATA / SEEK_HOLE reach the daemon; ENXIO past the last data; a daemon without LSEEK answers generically.
    let f = open_in(MA, b"sparse", O_RDONLY);
    let l0 = st4(MA, b"lseeks=");
    let d = lseek(f, 0, 3); let h = lseek(f, 4096, 4); let x = lseek(f, 8192, 3);
    let xe = get_errno();
    verdict(b"fuse4_lseek_data_hole", d == 4096 && h == 8192 && x < 0 && xe == 6 && st4(MA, b"lseeks=") - l0 == 3);
    close(f);
    let f = open_in(MA, b"nolseek", O_RDONLY);
    let d = lseek(f, 100, 3); let h = lseek(f, 100, 4); let e = lseek(f, 16384, 3);
    verdict(b"fuse4_lseek_enosys_generic", d == 100 && h == 16384 && e < 0 && get_errno() == 6);
    close(f);

    // FALLOCATE: arguments reach the daemon; a hole punch drops the cached range.
    let f = open_in(MA, b"fa", O_RDWR);
    let _ = rd_at(f, 0, &mut buf);
    let r = syscall4(nr4::FALLOCATE, f as usize, 0, 0, 8192);
    verdict(b"fuse4_fallocate_args", r == 0 && st4(MA, b"fas=") == 1 && st4(MA, b"famode=") == 0 && st4(MA, b"faoff=") == 0 && st4(MA, b"falen=") == 8192);
    let r = syscall4(nr4::FALLOCATE, f as usize, 1, 8192, 4096);
    verdict(b"fuse4_fallocate_keep_size_mode", r == 0 && st4(MA, b"famode=") == 1 && st4(MA, b"faoff=") == 8192 && st4(MA, b"fas=") == 2);
    // COLLAPSE_RANGE and INSERT_RANGE are EOPNOTSUPP without asking the daemon (Linux).
    let r = [8usize, 0x20].map(|m| syscall4(nr4::FALLOCATE, f as usize, m, 0, 4096));
    verdict(b"fuse4_fallocate_moving_modes_refused", r == [-95, -95] && st4(MA, b"fas=") == 2);
    close(f);

    // O_APPEND race: two writers, 100 records of 16 bytes each, no lost or overwritten record.
    let pid = fork();
    let me = if pid == 0 { b'B' } else { b'A' };
    let f = open_in(MA, b"app", O_WRONLY | 0o2000);
    let mut rec = [me; 16]; rec[15] = b'\n';
    for _ in 0..100 { write(f, rec.as_ptr(), 16); }
    close(f);
    if pid == 0 { exit(0); }
    let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
    verdict(b"fuse4_append_race_no_lost_bytes", st4(MA, b"appsz=") == 3200 && st4(MA, b"appa=") == 100 && st4(MA, b"appb=") == 100 && st4(MA, b"appovl=") == 0);

    kill_child(pa);
    umount2(b"/tmp/fusemnt4a\0".as_ptr(), 0);

    // ═══ mount B: WRITEBACK_CACHE (and noexec) ═══
    let Some(pb) = mount4(MB, true, 2 | 8) else { verdict(b"fuse4_mount_b", false); return };
    verdict(b"fuse4_mount_b", true);
    // noexec mount: even an x-bit file does not run.
    if BINLEN > 0 {
        let mut bp = [0u8; 80]; pth(&mut bp, MB, b"bin");
        let pid = fork();
        if pid == 0 { let a: [*const u8; 3] = [bp.as_ptr(), b"f4x\0".as_ptr(), core::ptr::null()]; let e: [*const u8; 1] = [core::ptr::null()]; let r = execve(bp.as_ptr(), a.as_ptr(), e.as_ptr()); exit(if r < 0 && get_errno() == 13 { 55 } else { 56 }); }
        let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
        verdict(b"fuse4_noexec_mount_eacces", (st >> 8) & 0xff == 55);
    }
    // mmap(PROT_EXEC) of a file on a noexec mount is EPERM (Linux), private or shared.
    { let f = open_in(MB, b"nokeep", O_RDONLY);
      let p = mmap(core::ptr::null_mut(), 4096, 5, 2, f, 0);
      verdict(b"fuse4_mmap_exec_noexec_eperm", f >= 0 && p as isize == -1 && get_errno() == 1);
      if f >= 0 { close(f); } }
    // Writes land in the page cache: size and mtime are the kernel's at once, the daemon sees nothing until fsync.
    let w = as_user(1000, || {
        let f = open_in(MB, b"wb", O_RDWR);
        if f < 0 { return false; }
        let mut data = [0u8; 5000]; for (i, b) in data.iter_mut().enumerate() { *b = (i % 251) as u8 + 1; }
        let ok = write(f, data.as_ptr(), 5000) == 5000;
        let (sz, mt) = fstat_size_mtime(f);
        let early = st4(MB, b"writes=") == 0 && st4(MB, b"wbsz=") == 0;
        let mut back = [0u8; 5000];
        let rn = rd_at(f, 0, &mut back);
        let ok2 = ok && sz == 5000 && mt != 0 && early && rn == 5000 && back == data;
        let r = syscall1(nr4::FSYNC, f as usize);
        let late = st4(MB, b"writes=") >= 1 && st4(MB, b"wbsz=") == 5000 && st4(MB, b"wb0=") == 1;
        close(f);
        ok2 && r == 0 && late
    });
    verdict(b"fuse4_writeback_cache_size_mtime_deferred", w);
    verdict(b"fuse4_writeback_write_has_cache_flag_and_creds", st4(MB, b"wcache=") >= 1 && st4(MB, b"wuid=") == 1000);
    verdict(b"fuse4_writeback_mtime_pushed_to_daemon", st4(MB, b"setm=") >= 1);
    // Flush on close: a second file written without fsync reaches the daemon at release.
    let f = open_in(MB, b"app", O_WRONLY | 0o2000);
    let rec = [b'A'; 16];
    for _ in 0..10 { write(f, rec.as_ptr(), 16); }
    let before = st4(MB, b"appsz=");
    close(f);
    let after = st4(MB, b"appsz=");
    say(b"  writeback_flush_on_close before="); num(before); say(b" after="); num(after); say(b"\n");
    verdict(b"fuse4_writeback_flush_on_close", before == 0 && after == 160);
    // Append race under writeback cache.
    let pid = fork();
    let me = if pid == 0 { b'B' } else { b'A' };
    let f = open_in(MB, b"app", O_WRONLY | 0o2000);
    let mut rec = [me; 16]; rec[15] = b'\n';
    for _ in 0..100 { write(f, rec.as_ptr(), 16); }
    close(f);
    if pid == 0 { exit(0); }
    let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
    verdict(b"fuse4_append_race_writeback_no_lost_bytes", st4(MB, b"appsz=") == 160 + 3200 && st4(MB, b"appb=") == 100);
    // A fatal signal during the close-time writeback loses no data: the child writes, then SIGTERMs itself.
    { let pid = fork();
      if pid == 0 {
          let f = open_in(MB, b"wb", O_RDWR);
          if f < 0 { exit(2); }
          let d = [b'Z'; 100];
          if syscall4(nr4::PWRITE64, f as usize, d.as_ptr() as usize, 100, 5000) != 100 { exit(3); }
          let me = syscall1(nr4::GETPID, 0);
          syscall2(SYS_KILL, me as usize, 15);
          exit(0);
      }
      let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
      let mut tries = 0; while st4(MB, b"wbsz=") != 5100 && tries < 100 { usleep(20000); tries += 1; }
      verdict(b"fuse4_writeback_sigterm_close_no_data_loss", st4(MB, b"wbsz=") == 5100); }
    // A single file bigger than the dirty limit (and the page cache cap) streams to the daemon, never ENOMEM.
    { let f = open_in(MB, b"big", O_RDWR);
      let mut ok = f >= 0;
      static mut CH: [u8; 1 << 20] = [0; 1 << 20];
      CH[0] = 0x5a; CH[4096] = 0x5a;
      let mut i = 0u32;
      while ok && i < 384 { let n = write(f, (&raw const CH).cast::<u8>(), 1 << 20); ok = n == (1 << 20); if !ok { say(b"  big write n="); num(n as i64); say(b" errno="); num(get_errno() as i64); say(b"\n"); } i += 1; }
      let r = if f >= 0 { syscall1(nr4::FSYNC, f as usize) } else { -1 };
      if f >= 0 { close(f); }
      verdict(b"fuse4_writeback_big_file_no_enomem", ok && r == 0); }
    // close(2) reports the writeback error (Linux fuse_flush).
    { let f = open_in(MB, b"wb", O_RDWR);
      let d = [b'Y'; 100];
      let w = if f >= 0 { syscall4(nr4::PWRITE64, f as usize, d.as_ptr() as usize, 100, 0) } else { -1 };
      let armed = ctl4(MB, b"F");
      let r = if f >= 0 { close(f) } else { 0 };
      let e = get_errno();
      ctl4(MB, b"f");
      verdict(b"fuse4_close_reports_writeback_error", w == 100 && armed && r < 0 && e == 5);
      let f = open_in(MB, b"wb", O_RDWR);
      let r2 = if f >= 0 { syscall1(nr4::FSYNC, f as usize) } else { -1 };
      if f >= 0 { close(f); }
      // Linux semantics: the failed page is clean with the error reported once (to the close), not forever.
      verdict(b"fuse4_close_error_reported_once", r2 == 0); }
    // Every close(2) flushes and reports, not only the last one of the open file (Linux filp_close).
    { let f = open_in(MB, b"wb", O_RDWR);
      let g = if f >= 0 { dup(f) } else { -1 };
      let d = [b'Z'; 100];
      let w = if f >= 0 { syscall4(nr4::PWRITE64, f as usize, d.as_ptr() as usize, 100, 0) } else { -1 };
      let armed = ctl4(MB, b"F");
      let r = if g >= 0 { close(g) } else { 0 };
      let e = get_errno();
      ctl4(MB, b"f");
      let r2 = if f >= 0 { close(f) } else { -1 };
      say(b"  close of the duplicate="); num(r as i64); say(b" errno="); num(e as i64); say(b", of the last one="); num(r2 as i64); say(b"\n");
      verdict(b"fuse4_dup_close_reports_writeback_error", w == 100 && armed && r < 0 && e == 5 && r2 == 0); }
    punch_and_mapped_store();
    kill_child(pb);
    umount2(b"/tmp/fusemnt4b\0".as_ptr(), 0);
    // A 2 TiB executable runs: its pages come on demand. Opened with DIRECT_IO it cannot be mapped and is read whole: the
    // exec is refused, not taken down by the allocation.
    if BINLEN > 0 { if let Some(pc) = mount4(MA, false, 2) {
        for (name, want, what) in [(&b"huge"[..], 77, &b"fuse4_exec_demand_paged"[..]), (b"hugedio", 55, b"fuse4_huge_size_exec_capped")] {
            let mut bp = [0u8; 80]; pth(&mut bp, MA, name);
            let pid = fork();
            if pid == 0 { let a: [*const u8; 3] = [bp.as_ptr(), b"f4x\0".as_ptr(), core::ptr::null()]; let e: [*const u8; 1] = [core::ptr::null()]; let r = execve(bp.as_ptr(), a.as_ptr(), e.as_ptr()); exit(if r < 0 { 55 } else { 56 }); }
            let mut st = 0i32; wait4(pid, &mut st, 0, core::ptr::null_mut());
            verdict(what, (st >> 8) & 0xff == want);
        }
        kill_child(pc);
        umount2(b"/tmp/fusemnt4a\0".as_ptr(), 0);
    } }
    umount_frees_cache();
    umount_dead_daemon_race();
    remount_ro();
    umount_force_busy();
    perf4();
    let _ = syscall3;
}
