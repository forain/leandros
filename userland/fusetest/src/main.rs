//! fusetest -- FUSE end to end, raw protocol (no libfuse).
//!
//! A forked daemon serves a tiny in-memory filesystem ("hello" plus whatever
//! gets created) over /dev/fuse; the parent mounts it on /tmp/fusemnt and
//! drives ls / cat / write / create / stat / unlink through it, then kills the
//! daemon and expects ENOTCONN. Prints "<name>: PASS|FAIL".
#![no_std]
#![no_main]

use leandros_libc::*;
use leandros_libc::syscall::{syscall1, syscall2, syscall4};
mod phase4;
mod phase5;
mod phase6;
mod phase7;
mod phase8;
mod phase9;
mod phase10;
mod phase11;
mod phase12;
mod phase13;
mod phase14;
mod phase15;
mod phase16;
mod phase17;
mod phase18;
mod phase19;
mod phase20;
mod phase21;

#[cfg(target_arch = "aarch64")] const SYS_NEWFSTATAT: usize = 79;
#[cfg(target_arch = "x86_64")]  const SYS_NEWFSTATAT: usize = 262;
#[cfg(target_arch = "aarch64")] const SYS_KILL: usize = 129;
#[cfg(target_arch = "x86_64")]  const SYS_KILL: usize = 62;
#[cfg(target_arch = "aarch64")] const MODE_OFF: usize = 16;
#[cfg(target_arch = "x86_64")]  const MODE_OFF: usize = 24;
const AT_FDCWD: isize = -100;
const MNT: &[u8] = b"/tmp/fusemnt\0";

fn say(s: &[u8]) { unsafe { write(1, s.as_ptr(), s.len()); } }
static mut FAILS: u32 = 0;
fn verdict(name: &[u8], ok: bool) {
    if !ok { unsafe { FAILS += 1; } }
    { // One write: a kernel console line must not splice into the verdict.
        let mut vline = [0u8; 160];
        let vn = name.len().min(140);
        vline[..vn].copy_from_slice(&name[..vn]);
        let vsuf: &[u8] = if ok { b": PASS\n" } else { b": FAIL\n" };
        vline[vn..vn + 7].copy_from_slice(vsuf);
        say(&vline[..vn + 7]); }
}
fn num(mut n: i64) {
    let mut b = [0u8; 24]; let mut i = 24; let neg = n < 0; if neg { n = -n; }
    loop { i -= 1; b[i] = b'0' + (n % 10) as u8; n /= 10; if n == 0 { break; } }
    if neg { i -= 1; b[i] = b'-'; }
    say(&b[i..]);
}

// ── the daemon ────────────────────────────────────────────────────────────────

const NF: usize = 8;
struct F { used: bool, name: [u8; 32], nlen: usize, data: [u8; 512], len: usize }
static mut FILES: [F; NF] = [const { F { used: false, name: [0; 32], nlen: 0, data: [0; 512], len: 0 } }; NF];

fn u32at(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o+1], b[o+2], b[o+3]]) }
fn u64at(b: &[u8], o: usize) -> u64 { let mut a = [0u8; 8]; a.copy_from_slice(&b[o..o+8]); u64::from_le_bytes(a) }
fn p32(b: &mut [u8], o: usize, v: u32) { b[o..o+4].copy_from_slice(&v.to_le_bytes()); }
fn p64(b: &mut [u8], o: usize, v: u64) { b[o..o+8].copy_from_slice(&v.to_le_bytes()); }

fn attr(b: &mut [u8], node: u64) {
    // fuse_attr at b[0..88]
    unsafe {
        p64(b, 0, node);
        if node == 1 { p32(b, 60, 0o040755); p32(b, 64, 2); }
        else {
            let f = &FILES[node as usize - 2];
            p64(b, 8, f.len as u64); p64(b, 16, 1); p32(b, 60, 0o100644); p32(b, 64, 1);
        }
        p32(b, 80, 4096);
    }
}

fn find(name: &[u8]) -> Option<usize> {
    unsafe { (0..NF).find(|&i| FILES[i].used && &FILES[i].name[..FILES[i].nlen] == name) }
}

unsafe fn daemon(fd: i32) -> ! {
    static mut REQ: [u8; 8192] = [0; 8192];
    static mut OUT: [u8; 8192] = [0; 8192];
    // "hello" lives at slot 0.
    let h = &mut FILES[0];
    h.used = true; h.name[..5].copy_from_slice(b"hello"); h.nlen = 5;
    let msg = b"Hello, FUSE!\n"; h.data[..msg.len()].copy_from_slice(msg); h.len = msg.len();
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 8192);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let op = u32at(rq, 4); let uniq = u64at(rq, 8); let node = u64at(rq, 16);
        let body = &rq[40..];
        let out = &mut *(&raw mut OUT);
        let mut err: i32 = 0; let mut blen = 0usize;
        match op {
            26 => { // INIT: major, minor, max_readahead, flags, ..., max_write at +20
                p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536);
                p32(&mut out[16..], 20, 65536); blen = 64;
            }
            2 => continue, // FORGET
            1 => { // LOOKUP
                let nm = &body[..body.len() - 1];
                if node != 1 { err = -2; }
                else if let Some(i) = find(nm) { p64(&mut out[16..], 0, i as u64 + 2); attr(&mut out[16 + 40..], i as u64 + 2); blen = 128; }
                else { err = -2; }
            }
            3 => { p64(&mut out[16..], 0, 3600); attr(&mut out[16 + 16..], node); blen = 104; } // GETATTR
            4 => { // SETATTR: size
                if node >= 2 { let valid = u32at(body, 0); if valid & 8 != 0 { let sz = u64at(body, 16) as usize; FILES[node as usize - 2].len = sz.min(512); } }
                attr(&mut out[16 + 16..], node); blen = 104;
            }
            14 | 27 => { p64(&mut out[16..], 0, node); blen = 16; } // OPEN / OPENDIR
            15 => { // READ
                let off = u64at(body, 8) as usize; let sz = u32at(body, 16) as usize;
                let f = &FILES[node as usize - 2];
                if off < f.len { let l = (f.len - off).min(sz); out[16..16 + l].copy_from_slice(&f.data[off..off + l]); blen = l; }
            }
            16 => { // WRITE
                let off = u64at(body, 8) as usize; let sz = u32at(body, 16) as usize;
                let f = &mut FILES[node as usize - 2];
                if off + sz > 512 { err = -27; } else {
                    f.data[off..off + sz].copy_from_slice(&body[40..40 + sz]);
                    if off + sz > f.len { f.len = off + sz; }
                    p32(&mut out[16..], 0, sz as u32); blen = 8;
                }
            }
            28 => { // READDIR from offset
                let off = u64at(body, 8) as usize; let mut o = 0usize; let mut idx = 0usize;
                let names: [&[u8]; 2] = [b".", b".."];
                for nm in names.iter() {
                    idx += 1;
                    if idx <= off { continue; }
                    p64(&mut out[16..], o, 1); p64(&mut out[16..], o + 8, idx as u64); p32(&mut out[16..], o + 16, nm.len() as u32); p32(&mut out[16..], o + 20, 4);
                    out[16 + o + 24..16 + o + 24 + nm.len()].copy_from_slice(nm); o += (24 + nm.len() + 7) & !7;
                }
                for i in 0..NF {
                    if !FILES[i].used { continue; }
                    idx += 1;
                    if idx <= off { continue; }
                    let nl = FILES[i].nlen;
                    p64(&mut out[16..], o, i as u64 + 2); p64(&mut out[16..], o + 8, idx as u64); p32(&mut out[16..], o + 16, nl as u32); p32(&mut out[16..], o + 20, 8);
                    out[16 + o + 24..16 + o + 24 + nl].copy_from_slice(&FILES[i].name[..nl]); o += (24 + nl + 7) & !7;
                }
                blen = o;
            }
            18 | 29 | 25 | 38 => {} // RELEASE / RELEASEDIR / FLUSH / DESTROY
            35 => { // CREATE: create_in 16 bytes then name
                let nm = &body[16..body.len() - 1];
                match (0..NF).find(|&i| !FILES[i].used) {
                    Some(i) if nm.len() < 32 => {
                        let f = &mut FILES[i]; f.used = true; f.nlen = nm.len(); f.name[..nm.len()].copy_from_slice(nm); f.len = 0;
                        p64(&mut out[16..], 0, i as u64 + 2); attr(&mut out[16 + 40..], i as u64 + 2);
                        p64(&mut out[16..], 128, 0); blen = 144;
                    }
                    _ => err = -28,
                }
            }
            10 => { // UNLINK
                match find(&body[..body.len() - 1]) { Some(i) => FILES[i].used = false, None => err = -2 }
            }
            12 => { // RENAME: newdir u64, oldname\0, newname\0
                let names = &body[8..];
                let z = names.iter().position(|&c| c == 0).unwrap_or(0);
                let (on, nn) = (&names[..z], &names[z + 1..names.len() - 1]);
                match find(on) {
                    Some(i) if nn.len() < 32 => { FILES[i].nlen = nn.len(); FILES[i].name[..nn.len()].copy_from_slice(nn); }
                    _ => err = -2,
                }
            }
            17 => { p64(&mut out[16..], 0, 100); p64(&mut out[16..], 8, 50); p64(&mut out[16..], 16, 50); p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

// ── the tests ─────────────────────────────────────────────────────────────────

unsafe fn stat_mode_size(path: &[u8]) -> Option<(u32, u64)> {
    let mut st = [0u8; 256];
    let r = syscall4(SYS_NEWFSTATAT, AT_FDCWD as usize, path.as_ptr() as usize, st.as_mut_ptr() as usize, 0);
    if r < 0 { return None; }
    Some((u32::from_le_bytes([st[MODE_OFF], st[MODE_OFF+1], st[MODE_OFF+2], st[MODE_OFF+3]]), u64at(&st, 48)))
}

unsafe fn slurp(path: &[u8], buf: &mut [u8]) -> isize {
    let fd = open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 { return -(get_errno() as isize); }
    let mut tot = 0isize;
    loop {
        let n = read(fd, buf.as_mut_ptr().add(tot as usize), buf.len() - tot as usize);
        if n <= 0 { if n < 0 && tot == 0 { tot = -(get_errno() as isize); } break; }
        tot += n;
    }
    close(fd);
    tot
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, _envp: *const *const u8) -> i32 {
    if let Some(c) = phase4::exec_child_main(argc, argv) { return c; }
    if argc >= 2 && **argv.add(1) == b'n' { return 0; } // "nothing" (phase 11)
    if argc >= 2 { let p = *argv.add(1); if *p == b'b' && *p.add(1) == b'e' { bench(); return 0; } }
    if argc >= 2 && { let p = *argv.add(1); *p == b'o' && *p.add(1) == b'o' } { return phase4::oom_write(); }
    if argc >= 2 && **argv.add(1) == b'k' { phase18::phase18(); return if FAILS != 0 { 1 } else { 0 }; } // "killunwind"
    if argc >= 2 && { let p = *argv.add(1); *p == b'o' && *p.add(1) == b'w' } { phase21::phase21(); return if FAILS != 0 { 1 } else { 0 }; } // "owner"
    // FUSE_FS=m: /dev/fuse does not exist before the module's first load; the first open of a 10:229 node loads it.
    #[cfg(target_arch = "x86_64")] const SYS_MKNODAT: usize = 259;
    #[cfg(target_arch = "aarch64")] const SYS_MKNODAT: usize = 33;
    syscall4(SYS_MKNODAT, AT_FDCWD as usize, b"/dev/fuse\0".as_ptr() as usize, 0o20666, (10 << 8) | 229);
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    verdict(b"open_dev_fuse", fd >= 0);
    if fd < 0 { return 1; }
    mkdir(MNT.as_ptr(), 0o755);
    let pid = fork();
    if pid == 0 { daemon(fd); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"hellofs\0".as_ptr(), MNT.as_ptr(), b"fuse.hellofs\0".as_ptr(), 2, opts.as_ptr());
    verdict(b"mount_fuse_subtype", r == 0);
    if r != 0 { say(b"  mount errno="); num(get_errno() as i64); say(b"\n"); kill_child(pid); return 1; }
    close(fd);

    // ls
    let d = open(MNT.as_ptr(), O_RDONLY, 0);
    let mut db = [0u8; 1024];
    let mut seen_hello = false;
    let mut n = 0isize;
    loop {
        let k = if d >= 0 { getdents64(d, db.as_mut_ptr(), db.len()) } else { -1 };
        if k <= 0 { if n == 0 { n = k; } break; }
        n += k;
        let mut o = 0usize;
        while o < k as usize {
            let rl = u16::from_le_bytes([db[o + 16], db[o + 17]]) as usize;
            if &db[o + 19..o + 24] == b"hello" && db[o + 24] == 0 { seen_hello = true; }
            o += rl;
        }
    }
    if !seen_hello { say(b"  ls d="); num(d as i64); say(b" n="); num(n as i64); say(b" errno="); num(get_errno() as i64); say(b"\n"); }
    verdict(b"ls_lists_hello", seen_hello);
    if d >= 0 { close(d); }

    // cat
    let mut buf = [0u8; 512];
    let n = slurp(b"/tmp/fusemnt/hello\0", &mut buf);
    if n != 13 { say(b"  cat n="); num(n as i64); say(b"\n"); }
    verdict(b"cat_hello", n == 13 && &buf[..13] == b"Hello, FUSE!\n");

    // stat
    let st = stat_mode_size(b"/tmp/fusemnt/hello\0");
    verdict(b"stat_hello", st == Some((0o100644, 13)));
    let st = stat_mode_size(b"/tmp/fusemnt\0");
    verdict(b"stat_root_is_dir", matches!(st, Some((m, _)) if m & 0o170000 == 0o040000));
    verdict(b"stat_missing_enoent", stat_mode_size(b"/tmp/fusemnt/nope\0").is_none());

    // write (truncate + write), read back
    let w = open(b"/tmp/fusemnt/hello\0".as_ptr(), O_WRONLY | O_TRUNC, 0);
    let wn = if w >= 0 { write(w, b"rewritten".as_ptr(), 9) } else { -1 };
    if w >= 0 { close(w); }
    let n = slurp(b"/tmp/fusemnt/hello\0", &mut buf);
    if !(n == 9) { say(b"  wtc w="); num(w as i64); say(b" wn="); num(wn as i64); say(b" n="); num(n as i64); say(b"\n"); }
    verdict(b"write_then_cat", wn == 9 && n == 9 && &buf[..9] == b"rewritten");

    // create + write + read back
    let c = open(b"/tmp/fusemnt/new.txt\0".as_ptr(), O_WRONLY | O_CREAT, 0o644);
    let cn = if c >= 0 { write(c, b"created!".as_ptr(), 8) } else { -1 };
    if c >= 0 { close(c); }
    let n = slurp(b"/tmp/fusemnt/new.txt\0", &mut buf);
    verdict(b"create_write_read", cn == 8 && n == 8 && &buf[..8] == b"created!");

    // unlink
    let u = unlink(b"/tmp/fusemnt/new.txt\0".as_ptr());
    verdict(b"unlink", u == 0 && stat_mode_size(b"/tmp/fusemnt/new.txt\0").is_none());

    phase8::phase8();
    phase9::phase9();

    // An open file's /proc/self/fd/N link follows rename and unlink.
    let c = open(b"/tmp/fusemnt/mv.txt\0".as_ptr(), O_WRONLY | O_CREAT, 0o644);
    let mut lb = [0u8; 128];
    let l1 = fdlink(c, &mut lb);
    verdict(b"fd_link_opened_path", l1 == b"/tmp/fusemnt/mv.txt");
    let rr = rename(b"/tmp/fusemnt/mv.txt\0".as_ptr(), b"/tmp/fusemnt/mv2.txt\0".as_ptr());
    let l2 = fdlink(c, &mut lb);
    verdict(b"fd_link_follows_rename", rr == 0 && l2 == b"/tmp/fusemnt/mv2.txt");
    unlink(b"/tmp/fusemnt/mv2.txt\0".as_ptr());
    let l3 = fdlink(c, &mut lb);
    verdict(b"fd_link_deleted_suffix", l3 == b"/tmp/fusemnt/mv2.txt (deleted)");
    if c >= 0 { close(c); }

    // Without allow_other only the mounting user may use the mount (root is no exception for others).
    verdict(b"allow_other_off_eacces", as_user(1000, || stat_mode_size(b"/tmp/fusemnt/hello\0").is_none()));
    // Nor by a descriptor that was handed over.
    let h = open(b"/tmp/fusemnt/hello\0".as_ptr(), O_RDONLY, 0);
    let mut p = [0u8; 32];
    let link = phase21::fd_path(&mut p, b"/proc/self/fd/", h);
    let reopen = || { let f = open(link, O_RDONLY, 0); if f >= 0 { close(f); } f >= 0 }; // (left open it would keep the mount busy)
    verdict(b"allow_other_off_reopen", h >= 0 && reopen() && as_user(1000, || !reopen() && get_errno() == 13));
    if h >= 0 { close(h); }

    // statfs-free sanity: mount shows up
    let mut listed = false;
    let cnt = devinfo::mounts_count().max(0) as usize;
    for i in 0..cnt { if let Some(m) = devinfo::mounts_info(i) { if m.mountpoint() == b"/tmp/fusemnt" { listed = true; } } }
    verdict(b"mount_listed", listed);

    // daemon death -> ENOTCONN
    kill_child(pid);
    let n = slurp(b"/tmp/fusemnt/hello\0", &mut buf);
    say(b"  kill n="); num(n as i64); say(b"\n");
    verdict(b"daemon_kill_read_enotconn", n == -107);
    verdict(b"daemon_kill_stat_fails", stat_mode_size(b"/tmp/fusemnt/hello\0").is_none());

    let r = umount2(MNT.as_ptr(), 0);
    verdict(b"umount", r == 0);
    verdict(b"umount_gone", stat_mode_size(b"/tmp/fusemnt/hello\0").is_none());
    phase2();
    phase3();
    phase4::phase4();
    phase5::phase5();
    phase5::phase5_dio_mmap();
    phase6::phase6();
    phase7::phase7();
    phase10::phase10();
    phase11::phase11();
    phase12::phase12();
    phase13::phase13();
    phase14::phase14();
    phase15::phase15();
    phase16::phase16();
    phase17::phase17();
    phase19::phase19();
    phase20::phase20();
    phase21::phase21();
    if unsafe { FAILS } != 0 { 1 } else { 0 }
}

#[cfg(target_arch = "aarch64")] const SYS_READLINKAT: usize = 78;
#[cfg(target_arch = "x86_64")]  const SYS_READLINKAT: usize = 267;
/// readlink("/proc/self/fd/<fd>") into `out`; the link text (empty on error).
unsafe fn fdlink(fd: i32, out: &mut [u8]) -> &[u8] {
    let mut p = *b"/proc/self/fd/\0\0\0\0\0\0\0\0";
    let mut n = 14; let mut d = [0u8; 8]; let mut di = 0; let mut v = fd.max(0) as usize;
    if v == 0 { d[0] = b'0'; di = 1; }
    while v > 0 { d[di] = b'0' + (v % 10) as u8; di += 1; v /= 10; }
    while di > 0 { di -= 1; p[n] = d[di]; n += 1; }
    let r = syscall4(SYS_READLINKAT, AT_FDCWD as usize, p.as_ptr() as usize, out.as_mut_ptr() as usize, out.len());
    if r < 0 { &out[..0] } else { &out[..r as usize] }
}

unsafe fn kill_child(pid: i32) {
    syscall2(SYS_KILL, pid as usize, 9);
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
}

// ═════════════════════════════════════════════════════════════════════════════
// Phase 2: the richer daemon (counters, TTLs, READDIRPLUS, notify, hostile replies)
// ═════════════════════════════════════════════════════════════════════════════

const MNT2: &[u8] = b"/tmp/fusemnt2\0";
const STAT_FILE: &[u8] = b"/tmp/fuse2.stat\0";

// Node ids of the phase-2 filesystem.
const N_A: u64 = 2; const N_B: u64 = 3; const N_STATS: u64 = 4; const N_CTL: u64 = 5; const N_ELINK: u64 = 6;
const N_ETYPE: u64 = 7; const N_EDIR: u64 = 8; const N_EREAD: u64 = 9; const N_PLUS1: u64 = 10; const N_PLUS2: u64 = 11;
const N_EBADMODE: u64 = 12; const N_EGEN: u64 = 13;

#[derive(Clone, Copy)]
struct Ctr { lk_a: u32, lk_b: u32, lk_plus1: u32, lk_missing: u32, lk_enoent: u32, gattr: u32, rdplus: u32, rd: u32,
             fsum: u32, bforget: u32, lsum: u32, a_uid: u32, a_gid: u32, a_pid: u32, etype: u32, egen: u32, release: u32 }
static mut C: Ctr = Ctr { lk_a: 0, lk_b: 0, lk_plus1: 0, lk_missing: 0, lk_enoent: 0, gattr: 0, rdplus: 0, rd: 0,
                          fsum: 0, bforget: 0, lsum: 0, a_uid: 0, a_gid: 0, a_pid: 0, etype: 0, egen: 0, release: 0 };
static mut LN: [u32; 32] = [0; 32];
// READDIRPLUS-vs-unlink race: victims vic0..vic7 (node ids 40+i, outside the forget-balance table). `hold` parks the next
// READDIRPLUS of the root (its reply is built now, with every victim still listed) until an UNLINK arrives, so the unlink
// completes while the listing request is in flight and the stale reply follows it.
const VICN: [&[u8]; 8] = [b"vic0", b"vic1", b"vic2", b"vic3", b"vic4", b"vic5", b"vic6", b"vic7"];
static mut VICON: bool = false; static mut GONE: u32 = 0; static mut HOLD: bool = false;
static mut PEND: [u8; 8192] = [0; 8192]; static mut PEND_LEN: usize = 0; static mut PEND_UNIQ: u64 = 0;

static mut FN: [u32; 32] = [0; 32];

fn put_attr(b: &mut [u8], node: u64, mode: u32, size: u64) {
    p64(b, 0, node); p64(b, 8, size); p64(b, 16, 1); p32(b, 60, mode); p32(b, 64, if mode & 0o170000 == 0o040000 { 2 } else { 1 }); p32(b, 80, 4096);
}
fn node_mode(n: u64) -> u32 {
    match n { 1 | N_EDIR => 0o040755, N_ELINK => 0o120777, _ => 0o100644 }
}
/// Fill a fuse_entry_out at `b` (128 bytes) for `n`.
unsafe fn put_entry(b: &mut [u8], n: u64, ev: u64, av: u64, mode: u32) {
    for x in b[..128].iter_mut() { *x = 0; }
    p64(b, 0, n); p64(b, 16, ev); p64(b, 24, av);
    put_attr(&mut b[40..], n, mode, if n == N_STATS { 512 } else { 4 });
    if n < 32 { LN[n as usize] += 1; C.lsum += 1; }
}
fn itoa(out: &mut [u8], mut o: usize, mut v: u32) -> usize {
    let mut t = [0u8; 12]; let mut i = 12;
    loop { i -= 1; t[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    out[o..o + 12 - i].copy_from_slice(&t[i..]); o += 12 - i; o
}
fn kv(out: &mut [u8], mut o: usize, k: &[u8], v: u32) -> usize {
    out[o..o + k.len()].copy_from_slice(k); o += k.len(); o = itoa(out, o, v); out[o] = b' '; o + 1
}
unsafe fn stats_text(out: &mut [u8]) -> usize {
    let c = C; let mut o = 0;
    o = kv(out, o, b"lk_a=", c.lk_a); o = kv(out, o, b"lk_b=", c.lk_b); o = kv(out, o, b"lk_plus1=", c.lk_plus1);
    o = kv(out, o, b"lk_missing=", c.lk_missing); o = kv(out, o, b"lk_enoent=", c.lk_enoent); o = kv(out, o, b"gattr=", c.gattr);
    o = kv(out, o, b"rdplus=", c.rdplus); o = kv(out, o, b"rd=", c.rd); o = kv(out, o, b"a_uid=", c.a_uid); o = kv(out, o, b"a_gid=", c.a_gid);
    o = kv(out, o, b"a_pid=", c.a_pid); o = kv(out, o, b"release=", c.release);
    out[o] = b'\n'; o + 1
}
unsafe fn send_notify(fd: i32, code: i32, payload: &[u8]) {
    let mut m = [0u8; 256];
    p32(&mut m, 0, (16 + payload.len()) as u32); p32(&mut m, 4, code as u32); p64(&mut m, 8, 0);
    m[16..16 + payload.len()].copy_from_slice(payload);
    write(fd, m.as_ptr(), 16 + payload.len());
}
unsafe fn notify_inval_entry(fd: i32, parent: u64, name: &[u8], declared: u32) {
    let mut p = [0u8; 128];
    p64(&mut p, 0, parent); p32(&mut p, 8, declared);
    p[16..16 + name.len()].copy_from_slice(name);
    send_notify(fd, 3, &p[..16 + name.len() + 1]);
}

/// Do the FORGETs balance the LOOKUPs? Written to `STAT_FILE` after each.
unsafe fn books(refused: u32) {
    let mut ok = true; let mut l = 0u32; let mut f = 0u32; let mut bad = 0u32;
    for i in 2..32 { l += LN[i]; f += FN[i]; if LN[i] != FN[i] { ok = false; if bad == 0 { bad = i as u32; } } }
    let mut t = [0u8; 120]; let mut o = 0;
    o = kv(&mut t, o, b"bad=", bad); o = kv(&mut t, o, b"bl=", LN[bad as usize]); o = kv(&mut t, o, b"bf=", FN[bad as usize]);
    o = kv(&mut t, o, b"ok=", ok as u32); o = kv(&mut t, o, b"nl=", l); o = kv(&mut t, o, b"nf=", f); o = kv(&mut t, o, b"batch=", C.bforget); o = kv(&mut t, o, b"refused=", refused);
    let w = open(STAT_FILE.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o644);
    if w >= 0 { write(w, t.as_ptr(), o); close(w); }
}

unsafe fn daemon2(fd: i32) -> ! {
    let mut refused = 0u32; // replies with an error number that is none: EINVAL, and the request waits for a proper one
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 70000] = [0; 70000];
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let op = u32at(rq, 4); let uniq = u64at(rq, 8); let node = u64at(rq, 16);
        let (uid, gid, pid) = (u32at(rq, 24), u32at(rq, 28), u32at(rq, 32));
        let body = &rq[40..];
        let out = &mut *(&raw mut OUT);
        let mut err: i32 = 0; let mut blen = 0usize;
        match op {
            26 => { // INIT: accept READDIRPLUS only
                let fl = u32at(body, 12) & (1 << 13);
                p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 40); p32(&mut out[16..], 8, 65536);
                p32(&mut out[16..], 12, fl); p32(&mut out[16..], 20, 65536); blen = 64;
            }
            2 => { // FORGET
                let k = u64at(body, 0) as u32;
                if node < 32 { FN[node as usize] += k; C.fsum += k; }
                books(refused);
                continue;
            }
            42 => { // BATCH_FORGET
                let cnt = u32at(body, 0) as usize; C.bforget += 1;
                for i in 0..cnt { let id = u64at(body, 8 + i * 16); let k = u64at(body, 16 + i * 16) as u32; if id < 32 { FN[id as usize] += k; C.fsum += k; } }
                books(refused);
                continue;
            }
            1 => { // LOOKUP
                let nm = &body[..body.len() - 1];
                let e = &mut out[16..];
                if node != 1 { err = -2; }
                else if nm == b"a" { C.lk_a += 1; C.a_uid = uid; C.a_gid = gid; C.a_pid = pid; put_entry(e, N_A, 0, 0, 0o100644); blen = 128; }
                else if nm == b"b" { C.lk_b += 1; put_entry(e, N_B, 1000, 1000, 0o100644); blen = 128; }
                else if nm == b"stats" { put_entry(e, N_STATS, 0, 0, 0o100644); blen = 128; }
                else if nm == b"ctl" { put_entry(e, N_CTL, 1000, 1000, 0o100644); blen = 128; }
                else if nm == b"elink" { put_entry(e, N_ELINK, 0, 0, 0o120777); blen = 128; }
                else if nm == b"etype" { C.etype += 1; put_entry(e, N_ETYPE, 0, 0, if C.etype == 1 { 0o100644 } else { 0o040755 }); blen = 128; }
                else if nm == b"edir" { put_entry(e, N_EDIR, 0, 0, 0o040755); blen = 128; }
                else if nm == b"eread" { put_entry(e, N_EREAD, 0, 0, 0o100644); blen = 128; }
                else if nm == b"plus1" { C.lk_plus1 += 1; put_entry(e, N_PLUS1, 1000, 1000, 0o100644); blen = 128; }
                else if nm == b"plus2" { put_entry(e, N_PLUS2, 1000, 1000, 0o100644); blen = 128; }
                else if nm == b"ebadmode" { put_entry(e, N_EBADMODE, 0, 0, 0); blen = 128; }
                else if nm == b"egen" { C.egen += 1; put_entry(e, N_EGEN, 0, 0, 0o100644); p64(e, 8, C.egen as u64); blen = 128; }
                else if let Some(i) = VICN.iter().position(|v| *v == nm) {
                    if VICON && GONE & (1 << i) == 0 { put_entry(e, 40 + i as u64, 1000, 1000, 0o100644); blen = 128; } else { err = -2; }
                }
                else if nm == b"missing" { C.lk_missing += 1; for x in e[..128].iter_mut() { *x = 0; } p64(e, 16, 1000); blen = 128; }
                else if nm == b"eerr" { err = 5; }
                else if nm == b"eerr2" { err = -100000; }
                else { C.lk_enoent += 1; err = -2; }
            }
            3 => { // GETATTR
                C.gattr += 1;
                let av = if node == N_B || node == 1 { 1000 } else { 0 };
                p64(&mut out[16..], 0, av);
                put_attr(&mut out[16 + 16..], node, node_mode(node), if node == N_STATS { 512 } else { 4 }); blen = 104;
            }
            4 => { p64(&mut out[16..], 0, 0); put_attr(&mut out[16 + 16..], node, node_mode(node), 4); blen = 104; }
            14 | 27 => { p64(&mut out[16..], 0, node); blen = 16; }
            15 => { // READ
                let off = u64at(body, 8) as usize; let sz = u32at(body, 16) as usize;
                if node == N_STATS {
                    let mut t = [0u8; 400]; let l = stats_text(&mut t);
                    if off < l { let k = (l - off).min(sz); out[16..16 + k].copy_from_slice(&t[off..off + k]); blen = k; }
                } else if node == N_EREAD { blen = (sz + 4096).min(65000); for i in 0..blen { out[16 + i] = b'x'; } }
                else if off < 4 { let k = (4 - off).min(sz); for i in 0..k { out[16 + i] = if node == N_A { b'A' } else { b'B' }; } blen = k; }
            }
            16 => { // WRITE: ctl commands
                let sz = u32at(body, 16) as usize;
                let data = &body[40..40 + sz.min(body.len() - 40)];
                if node == N_CTL {
                    if data.starts_with(b"vicon") { VICON = true; GONE = 0; }
                    else if data.starts_with(b"vicoff") { VICON = false; }
                    else if data.starts_with(b"hold") { HOLD = true; }
                    else if data.starts_with(b"inval b") { notify_inval_entry(fd, 1, b"b", 1); }
                    else if data.starts_with(b"garbage") {
                        send_notify(fd, 2, &[0x42, 0x42, 0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // INVAL_INODE of an unknown node
                        notify_inval_entry(fd, 1, b"b", 60000);                  // name length far beyond the message
                        notify_inval_entry(fd, 1, b"x/y", 3);                    // name with a slash
                        notify_inval_entry(fd, 99999, b"b", 1);                  // unknown parent
                        send_notify(fd, 6, &[1, 0, 0, 0, 0, 0, 0, 0]);          // truncated DELETE
                        send_notify(fd, 99, &[0u8; 24]);                         // unknown code
                    }
                }
                p32(&mut out[16..], 0, sz as u32); blen = 8;
            }
            10 => { // UNLINK (victims only); the parked READDIRPLUS reply follows it
                let nm = &body[..body.len().saturating_sub(1)];
                match VICN.iter().position(|v| *v == nm) { Some(i) if node == 1 && GONE & (1 << i) == 0 => GONE |= 1 << i, _ => err = -2 }
                p32(out, 0, 16); p32(out, 4, err as u32); p64(out, 8, uniq);
                write(fd, out.as_ptr(), 16);
                if PEND_LEN > 0 { p64(&mut *(&raw mut PEND), 8, PEND_UNIQ); write(fd, (&raw const PEND).cast::<u8>(), PEND_LEN); PEND_LEN = 0; }
                continue;
            }
            5 => { // READLINK of elink: a NUL inside the target
                out[16..21].copy_from_slice(b"ab\0cd"); blen = 5;
            }
            28 | 44 => { // READDIR / READDIRPLUS of root or edir
                let off = u64at(body, 8) as usize; let plus = op == 44;
                if plus { C.rdplus += 1; } else { C.rd += 1; }
                let mut o = 0usize; let mut idx = 0usize;
                let root: [(&[u8], u64, u32); 8] = [(b".", 1, 4), (b"..", 1, 4), (b"a", N_A, 8), (b"b", N_B, 8), (b"stats", N_STATS, 8),
                                                     (b"ctl", N_CTL, 8), (b"plus1", N_PLUS1, 8), (b"plus2", N_PLUS2, 8)];
                let evil: [(&[u8], u64, u32); 2] = [(b"ok", 20, 8), (b"bad/name", 21, 8)];
                let mut full: [(&[u8], u64, u32); 16] = [(b"", 0, 0); 16];
                let mut nfull = 0;
                for r in root.iter() { full[nfull] = *r; nfull += 1; }
                if VICON { for (i, v) in VICN.iter().enumerate() { if GONE & (1 << i) == 0 { full[nfull] = (*v, 40 + i as u64, 8); nfull += 1; } } }
                let list: &[(&[u8], u64, u32)] = if node == N_EDIR { &evil } else { &full[..nfull] };
                for (nm, id, ty) in list.iter() {
                    idx += 1; if idx <= off { continue; }
                    if plus {
                        let dot = *nm == b"." || *nm == b"..";
                        if dot || node == N_EDIR { for x in out[16 + o..16 + o + 128].iter_mut() { *x = 0; } }
                        else { put_entry(&mut out[16 + o..], *id, 1000, 1000, 0o100644); }
                        o += 128;
                    }
                    p64(&mut out[16..], o, *id); p64(&mut out[16..], o + 8, idx as u64); p32(&mut out[16..], o + 16, nm.len() as u32); p32(&mut out[16..], o + 20, *ty);
                    out[16 + o + 24..16 + o + 24 + nm.len()].copy_from_slice(nm); o += (24 + nm.len() + 7) & !7;
                }
                blen = o;
            }
            18 => { C.release += 1; }
            29 | 25 => {}
            38 => {}
            17 => { p64(&mut out[16..], 0, 100); p64(&mut out[16..], 8, 50); p64(&mut out[16..], 16, 50); p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        if op == 44 && node == 1 && HOLD && 16 + blen <= 8192 {
            HOLD = false; PEND[..16 + blen].copy_from_slice(&out[..16 + blen]); PEND_LEN = 16 + blen; PEND_UNIQ = uniq;
            continue;
        }
        if write(fd, out.as_ptr(), 16 + blen) == -1 && get_errno() == 22 && (err > 0 || err <= -512) {
            refused += 1;
            p32(out, 0, 16); p32(out, 4, -5i32 as u32);
            write(fd, out.as_ptr(), 16);
        }
    }
}

unsafe fn kvget(buf: &[u8], key: &[u8]) -> i64 {
    let mut i = 0;
    while i + key.len() <= buf.len() {
        if &buf[i..i + key.len()] == key {
            let mut j = i + key.len(); let mut v = 0i64; let mut any = false;
            while j < buf.len() && buf[j].is_ascii_digit() { v = v * 10 + (buf[j] - b'0') as i64; j += 1; any = true; }
            return if any { v } else { -1 };
        }
        i += 1;
    }
    -1
}
unsafe fn stats2(key: &[u8]) -> i64 {
    let mut b = [0u8; 512];
    let n = slurp(b"/tmp/fusemnt2/stats\0", &mut b);
    if n <= 0 { return -1000; }
    kvget(&b[..n as usize], key)
}

/// Run `f` as `uid`/`uid` in a forked child; true when it returned true.
unsafe fn as_user(uid: usize, f: impl FnOnce() -> bool) -> bool {
    let pid = fork();
    if pid == 0 {
        syscall4(leandros_libc::syscall::nr::SETRESGID, uid, uid, uid, 0);
        syscall4(leandros_libc::syscall::nr::SETRESUID, uid, uid, uid, 0);
        exit(if f() { 0 } else { 1 });
    }
    let mut st = 0i32;
    wait4(pid, &mut st, 0, core::ptr::null_mut());
    (st >> 8) & 0xff == 0
}

unsafe fn readlink_errno(path: &[u8]) -> isize {
    let mut b = [0u8; 64];
    syscall4(SYS_READLINKAT, AT_FDCWD as usize, path.as_ptr() as usize, b.as_mut_ptr() as usize, b.len())
}

/// A name unlinked while a READDIRPLUS of its directory is in flight must stay gone: the listing was requested before the
/// unlink and answered after it, so the fill (read-only reply) has to lose against the unlink's invalidation. The stale
/// reply still names the victim and carries its entry with a long TTL; if the kernel cached it, stat would succeed.
/// Runs under FUSE built in and as a module (the fusemod suite reruns the whole binary).
unsafe fn rdplus_unlink_race() {
    let ctlw = |cmd: &[u8]| { let c = open(b"/tmp/fusemnt2/ctl\0".as_ptr(), O_WRONLY, 0); let w = if c >= 0 { write(c, cmd.as_ptr(), cmd.len()) } else { -1 }; if c >= 0 { close(c); } w };
    verdict(b"fuse2_rdplus_race_setup", ctlw(b"vicon\n") == 6);
    let (mut resurrected, mut listed, mut unlinked) = (0u32, 0u32, 0u32);
    let mut db = [0u8; 4096];
    for i in 0..8usize {
        let mut path = *b"/tmp/fusemnt2/vic0\0"; path[17] = b'0' + i as u8;
        if ctlw(b"hold\n") != 5 { continue; }
        let pid = fork();
        if pid == 0 { usleep(100_000); exit(if unlink(path.as_ptr()) == 0 { 0 } else { 1 }); }
        // The listing request goes out first (the child waits); the daemon answers it after the unlink.
        let d = open(MNT2.as_ptr(), O_RDONLY, 0);
        let mut seen = false;
        if d >= 0 {
            loop {
                let k = getdents64(d, db.as_mut_ptr(), db.len());
                if k <= 0 { break; }
                let name = &path[14..18];
                if db[..k as usize].windows(4).any(|w| w == name) { seen = true; }
            }
            close(d);
        }
        let mut sts = 0i32; wait4(pid, &mut sts, 0, core::ptr::null_mut());
        if sts == 0 { unlinked += 1; }
        if seen { listed += 1; }
        // Whatever the stale listing said, the name is gone: stat must be ENOENT, and so must a second, fresh listing.
        if stat_mode_size(&path).is_some() { resurrected += 1; }
        let d = open(MNT2.as_ptr(), O_RDONLY, 0);
        if d >= 0 {
            loop { let k = getdents64(d, db.as_mut_ptr(), db.len()); if k <= 0 { break; } if db[..k as usize].windows(4).any(|w| w == &path[14..18]) { resurrected += 1; } }
            close(d);
        }
    }
    say(b"  rdplus race: unlinked="); num(unlinked as i64); say(b" stale-listed="); num(listed as i64); say(b" resurrected="); num(resurrected as i64); say(b"\n");
    verdict(b"fuse2_rdplus_unlink_race", unlinked == 8 && resurrected == 0);
    let _ = ctlw(b"vicoff\n");
}

unsafe fn phase2() {
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { verdict(b"fuse2_open_dev", false); return; }
    mkdir(MNT2.as_ptr(), 0o755);
    unlink(STAT_FILE.as_ptr());
    let pid = fork();
    if pid == 0 { daemon2(fd); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"fuse2fs\0".as_ptr(), MNT2.as_ptr(), b"fuse.fuse2fs\0".as_ptr(), 2, opts.as_ptr());
    verdict(b"fuse2_mount", r == 0);
    if r != 0 { kill_child(pid); return; }
    close(fd);
    let st = |p: &[u8]| stat_mode_size(p);

    // FUSE INIT 7.40 negotiated: the READDIRPLUS the daemon accepted is used for a listing.
    let a0 = stats2(b"lk_a="); let b0 = stats2(b"lk_b=");
    for _ in 0..3 { let _ = st(b"/tmp/fusemnt2/a\0"); }
    verdict(b"fuse2_ttl_zero_relookup", stats2(b"lk_a=") - a0 == 3);
    for _ in 0..3 { let _ = st(b"/tmp/fusemnt2/b\0"); }
    verdict(b"fuse2_ttl_long_cached", stats2(b"lk_b=") - b0 == 1);
    let c = open(b"/tmp/fusemnt2/ctl\0".as_ptr(), O_WRONLY, 0);
    let w = if c >= 0 { write(c, b"inval b\n".as_ptr(), 8) } else { -1 };
    if c >= 0 { close(c); }
    let _ = st(b"/tmp/fusemnt2/b\0");
    verdict(b"fuse2_notify_inval_entry", w == 8 && stats2(b"lk_b=") - b0 == 2);
    let m0 = stats2(b"lk_missing="); let e0 = stats2(b"lk_enoent=");
    for _ in 0..2 { let _ = st(b"/tmp/fusemnt2/missing\0"); let _ = st(b"/tmp/fusemnt2/nosuch\0"); }
    verdict(b"fuse2_negative_ttl_from_reply", stats2(b"lk_missing=") - m0 == 1);
    let ed = stats2(b"lk_enoent=") - e0;
    if ed != 2 { say(b"  enoent delta="); num(ed); say(b"\n"); }
    verdict(b"fuse2_enoent_error_not_cached", ed >= 2);

    // Credentials of the caller reach the daemon (uid, gid, pid of the calling task).
    let mut cpid = 0i32;
    let pidw = fork();
    if pidw == 0 {
        syscall4(leandros_libc::syscall::nr::SETRESGID, 1234, 1234, 1234, 0);
        syscall4(leandros_libc::syscall::nr::SETRESUID, 1000, 1000, 1000, 0);
        let r = st(b"/tmp/fusemnt2/a\0").is_some();
        exit(if r { 0 } else { get_errno() as i32 });
    }
    cpid = cpid.max(pidw);
    let mut sts = 0i32; wait4(pidw, &mut sts, 0, core::ptr::null_mut());
    say(b"  child status="); num(sts as i64); say(b"\n");
    say(b"  creds uid="); num(stats2(b"a_uid=")); say(b" gid="); num(stats2(b"a_gid=")); say(b" pid="); num(stats2(b"a_pid=")); say(b" want pid="); num(cpid as i64); say(b"\n");
    verdict(b"fuse2_creds_uid_gid_pid", stats2(b"a_uid=") == 1000 && stats2(b"a_gid=") == 1234 && stats2(b"a_pid=") == cpid as i64);
    verdict(b"fuse2_allow_other_user_ok", as_user(1000, || stat_mode_size(b"/tmp/fusemnt2/b\0").is_some()));

    // READDIRPLUS seeds the dentry cache: stat of a listed name needs no LOOKUP.
    let d = open(MNT2.as_ptr(), O_RDONLY, 0);
    let mut db = [0u8; 1024];
    let k = if d >= 0 { getdents64(d, db.as_mut_ptr(), db.len()) } else { -1 };
    if d >= 0 { close(d); }
    let p0 = stats2(b"lk_plus1=");
    let ok = st(b"/tmp/fusemnt2/plus1\0").is_some() && st(b"/tmp/fusemnt2/plus2\0").is_some();
    verdict(b"fuse2_readdirplus", k > 0 && stats2(b"rdplus=") >= 1 && stats2(b"rd=") == 0 && ok && stats2(b"lk_plus1=") == p0);
    if d >= 0 { close(d); }
    rdplus_unlink_race();


    // A malicious server must not crash or fool the kernel.
    verdict(b"fuse2_evil_symlink_nul_eio", readlink_errno(b"/tmp/fusemnt2/elink\0") == -5);
    let _ = st(b"/tmp/fusemnt2/etype\0");
    verdict(b"fuse2_evil_type_change_eio", st(b"/tmp/fusemnt2/etype\0").is_none());
    let mut bb = [0u8; 256];
    verdict(b"fuse2_evil_overlong_read_eio", slurp(b"/tmp/fusemnt2/eread\0", &mut bb) == -5);
    verdict(b"fuse2_evil_bad_dirent_eio", {
        let d = open(b"/tmp/fusemnt2/edir\0".as_ptr(), O_RDONLY, 0);
        let k = if d >= 0 { getdents64(d, db.as_mut_ptr(), db.len()) } else { 0 };
        if d >= 0 { close(d); }
        d >= 0 && k < 0
    });
    verdict(b"fuse2_evil_bad_errno_eio", st(b"/tmp/fusemnt2/eerr\0").is_none() && st(b"/tmp/fusemnt2/eerr2\0").is_none()
        && { let mut t = [0u8; 1]; let _ = &mut t; true });
    verdict(b"fuse2_evil_attr_no_type_eio", st(b"/tmp/fusemnt2/ebadmode\0").is_none());
    let gen_ok = st(b"/tmp/fusemnt2/egen\0").is_some() && st(b"/tmp/fusemnt2/egen\0").is_some();
    verdict(b"fuse2_gen_change_accepted", gen_ok);
    let c = open(b"/tmp/fusemnt2/ctl\0".as_ptr(), O_WRONLY, 0);
    let w = if c >= 0 { write(c, b"garbage\n".as_ptr(), 8) } else { -1 };
    if c >= 0 { close(c); }
    let mut sb = [0u8; 512];
    verdict(b"fuse2_evil_notify_ignored", w == 8 && slurp(b"/tmp/fusemnt2/b\0", &mut sb) == 4 && &sb[..4] == b"BBBB");

    // drop_caches sends FORGET for everything looked up (BATCH_FORGET), and the daemon balances the books. (An umount sends them, too,
    // but as on Linux the end of the connection may come before the daemon has read them.)
    let mut fb = [0u8; 128];
    let mut n = 0;
    for _ in 0..500 {
        let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
        if d >= 0 { write(d, b"3".as_ptr(), 1); close(d); }
        n = slurp(STAT_FILE, &mut fb);
        if n > 0 && kvget(&fb[..n as usize], b"ok=") == 1 && kvget(&fb[..n as usize], b"batch=") >= 1 { break; }
        usleep(10_000);
    }
    let r = umount2(MNT2.as_ptr(), 0);
    verdict(b"fuse2_umount", r == 0);
    if n > 0 { say(b"  "); say(&fb[..n as usize]); }
    verdict(b"fuse2_lookup_count_forget_balanced", n > 0 && kvget(&fb[..n as usize], b"ok=") == 1 && kvget(&fb[..n as usize], b"nl=") > 10);
    verdict(b"fuse2_batch_forget_used", n > 0 && kvget(&fb[..n as usize], b"batch=") >= 1);
    verdict(b"fuse2_evil_bad_errno_refused", n > 0 && kvget(&fb[..n as usize], b"refused=") >= 2);
    kill_child(pid);
}

unsafe fn now_ns() -> i64 {
    let mut ts = timespec { tv_sec: 0, tv_nsec: 0 };
    clock_gettime(1, &mut ts);
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

/// `fusetest bench`: stat / open+read+close of a long-TTL file through the counting daemon.
/// Prints ns per operation.
unsafe fn bench() {
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { return; }
    mkdir(MNT2.as_ptr(), 0o755);
    let pid = fork();
    if pid == 0 { daemon2(fd); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"fuse2fs\0".as_ptr(), MNT2.as_ptr(), b"fuse.fuse2fs\0".as_ptr(), 2, opts.as_ptr());
    if r != 0 { kill_child(pid); return; }
    close(fd);
    let _ = stat_mode_size(b"/tmp/fusemnt2/b\0");
    let n = 3000;
    let t0 = now_ns();
    for _ in 0..n { let _ = stat_mode_size(b"/tmp/fusemnt2/b\0"); }
    let t1 = now_ns();
    let mut buf = [0u8; 16];
    for _ in 0..1000 { let f = open(b"/tmp/fusemnt2/b\0".as_ptr(), O_RDONLY, 0); if f >= 0 { read(f, buf.as_mut_ptr(), 4); close(f); } }
    let t2 = now_ns();
    say(b"bench stat_ns=");
    num((t1 - t0) / n); say(b" open_read_close_ns="); num((t2 - t1) / 1000); say(b"\n");
    umount2(MNT2.as_ptr(), 0);
    kill_child(pid);
}


// ═════════════════════════════════════════════════════════════════════════════
// Phase 3: permission / creation / rename semantics of the generic write path, against a daemon that
// keeps modes and owners (default mount: no default_permissions, allow_other).
// ═════════════════════════════════════════════════════════════════════════════

const MNT3: &[u8] = b"/tmp/fusemnt3\0";
const NN: usize = 24;
#[derive(Clone, Copy)]
struct N3 { used: bool, parent: u64, name: [u8; 16], nlen: usize, mode: u32, uid: u32, gid: u32, size: u64 }
const N3Z: N3 = N3 { used: false, parent: 0, name: [0; 16], nlen: 0, mode: 0, uid: 0, gid: 0, size: 0 };
static mut T3: [N3; NN] = [N3Z; NN];
#[derive(Clone, Copy)]
struct S3 { cfh: u32, wfh: u32, relfh: u32, rel: u32, acc: u32, fhc: u32, creates: u32 }
static mut ST3: S3 = S3 { cfh: 0, wfh: 0, relfh: 0, rel: 0, acc: 0, fhc: 100, creates: 0 };
const N3_STATS: usize = 11;

unsafe fn t3set(i: usize, parent: u64, name: &[u8], mode: u32, uid: u32, gid: u32, used: bool) {
    let n = &mut T3[i];
    n.used = used; n.parent = parent; n.nlen = name.len(); n.name[..name.len()].copy_from_slice(name);
    n.mode = mode; n.uid = uid; n.gid = gid; n.size = 0;
}
unsafe fn t3init() {
    t3set(1, 0, b"", 0o040755, 0, 0, true);
    t3set(2, 1, b"plain", 0o100644, 0, 0, true);
    t3set(3, 1, b"sticky", 0o041777, 0, 0, true);
    t3set(4, 3, b"owned", 0o100644, 1000, 1000, true);
    t3set(5, 1, b"sg", 0o100644, 1000, 50, true);
    t3set(6, 1, b"suid", 0o104755, 1000, 1000, true);
    t3set(7, 1, b"d", 0o040755, 0, 0, true);
    t3set(8, 7, b"b", 0o040755, 0, 0, true);
    t3set(9, 8, b"c", 0o040755, 0, 0, true);
    t3set(10, 1, b"exe", 0o100755, 0, 0, true);
    t3set(N3_STATS, 1, b"stats", 0o100644, 0, 0, true);
    t3set(12, 1, b"ghost", 0o100644, 0, 0, false);
    t3set(13, 1, b"ghost2", 0o100644, 0, 0, false);
}
unsafe fn t3find(parent: u64, name: &[u8]) -> Option<usize> {
    (1..NN).find(|&i| T3[i].used && T3[i].parent == parent && &T3[i].name[..T3[i].nlen] == name)
}
unsafe fn t3attr(b: &mut [u8], i: usize) {
    let n = T3[i];
    p64(b, 0, i as u64); p64(b, 8, if i == N3_STATS { 128 } else { n.size }); p64(b, 16, 1);
    p32(b, 60, n.mode); p32(b, 64, if n.mode & 0o170000 == 0o040000 { 2 } else { 1 });
    p32(b, 68, n.uid); p32(b, 72, n.gid); p32(b, 80, 4096);
}
unsafe fn t3entry(b: &mut [u8], i: usize) {
    for x in b[..128].iter_mut() { *x = 0; }
    p64(b, 0, i as u64); t3attr(&mut b[40..], i);
}

unsafe fn daemon3(fd: i32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 70000] = [0; 70000];
    t3init();
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let op = u32at(rq, 4); let uniq = u64at(rq, 8); let node = u64at(rq, 16);
        let body = &rq[40..];
        let out = &mut *(&raw mut OUT);
        let mut err: i32 = 0; let mut blen = 0usize;
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 40); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 42 => continue,
            1 => { // LOOKUP
                let nm = &body[..body.len() - 1];
                match t3find(node, nm) {
                    Some(i) => { t3entry(&mut out[16..], i); blen = 128; }
                    None if node == 1 && (nm == b"ghost" || nm == b"ghost2") => {
                        // A negative entry the kernel may cache for a long time.
                        for x in out[16..16 + 128].iter_mut() { *x = 0; }
                        p64(&mut out[16..], 16, 1000); blen = 128;
                    }
                    None => err = -2,
                }
            }
            3 => { p64(&mut out[16..], 0, 0); t3attr(&mut out[16 + 16..], node as usize); blen = 104; }
            4 => { // SETATTR: mode, uid, gid, size
                let v = u32at(body, 0); let i = node as usize;
                if v & 1 != 0 { T3[i].mode = (T3[i].mode & !0o7777) | (u32at(body, 68) & 0o7777); }
                if v & 2 != 0 { T3[i].uid = u32at(body, 76); }
                if v & 4 != 0 { T3[i].gid = u32at(body, 80); }
                if v & 8 != 0 { T3[i].size = u64at(body, 16); }
                p64(&mut out[16..], 0, 0); t3attr(&mut out[16 + 16..], i); blen = 104;
            }
            14 | 27 => { ST3.fhc += 1; p64(&mut out[16..], 0, ST3.fhc as u64); blen = 16; }
            15 => { // READ (stats only)
                if node as usize == N3_STATS {
                    let c = ST3; let mut t = [0u8; 160]; let mut o = 0;
                    o = kv(&mut t, o, b"cfh=", c.cfh); o = kv(&mut t, o, b"wfh=", c.wfh); o = kv(&mut t, o, b"relfh=", c.relfh);
                    o = kv(&mut t, o, b"rel=", c.rel); o = kv(&mut t, o, b"acc=", c.acc); o = kv(&mut t, o, b"creates=", c.creates);
                    let off = u64at(body, 8) as usize; let sz = u32at(body, 16) as usize;
                    if off < o { let k = (o - off).min(sz); out[16..16 + k].copy_from_slice(&t[off..off + k]); blen = k; }
                }
            }
            16 => { // WRITE
                let off = u64at(body, 8); let sz = u32at(body, 16);
                ST3.wfh = u64at(body, 0) as u32;
                let i = node as usize;
                if off + sz as u64 > T3[i].size { T3[i].size = off + sz as u64; }
                p32(&mut out[16..], 0, sz); blen = 8;
            }
            18 => { ST3.relfh = u64at(body, 0) as u32; ST3.rel += 1; }
            25 | 29 | 38 => {}
            34 => { ST3.acc += 1; } // ACCESS: allowed
            35 => { // CREATE: flags, mode, umask, pad, name
                let nm = &body[16..body.len() - 1];
                ST3.creates += 1;
                if node == 1 && (nm == b"ghost" || nm == b"ghost2") {
                    let i = if nm == b"ghost" { 12 } else { 13 };
                    T3[i].used = true; err = -17; // it exists now: the kernel's negative entry was stale
                } else if nm.len() < 16 {
                    match (14..NN).find(|&i| !T3[i].used) {
                        Some(i) => {
                            t3set(i, node, nm, 0o100000 | (u32at(body, 4) & 0o7777), 0, 0, true);
                            t3entry(&mut out[16..], i);
                            ST3.fhc += 1; ST3.cfh = ST3.fhc;
                            p64(&mut out[16..], 128, ST3.fhc as u64); p32(&mut out[16..], 136, 0);
                            blen = 144;
                        }
                        None => err = -28,
                    }
                } else { err = -36; }
            }
            10 | 11 => { // UNLINK / RMDIR
                match t3find(node, &body[..body.len() - 1]) { Some(i) => T3[i].used = false, None => err = -2 }
            }
            12 | 45 => {} // RENAME / RENAME2: accepted, nothing moves
            17 => { p64(&mut out[16..], 0, 100); p64(&mut out[16..], 8, 50); p64(&mut out[16..], 16, 50); p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

#[cfg(target_arch = "aarch64")] const SYS_FACCESSAT: usize = 48;
#[cfg(target_arch = "x86_64")]  const SYS_FACCESSAT: usize = 269;
#[cfg(target_arch = "aarch64")] const SYS_RENAMEAT2: usize = 276;
#[cfg(target_arch = "x86_64")]  const SYS_RENAMEAT2: usize = 316;

unsafe fn access_rc(path: &[u8], mode: usize) -> isize {
    syscall4(SYS_FACCESSAT, AT_FDCWD as usize, path.as_ptr() as usize, mode, 0)
}
unsafe fn renameat2_rc(old: &[u8], new: &[u8], flags: usize) -> isize {
    leandros_libc::syscall::syscall5(SYS_RENAMEAT2, AT_FDCWD as usize, old.as_ptr() as usize, AT_FDCWD as usize, new.as_ptr() as usize, flags)
}
/// errno of the last failed libc call, 0 when `r >= 0`.
unsafe fn en(r: i32) -> i32 { if r >= 0 { 0 } else { get_errno() } }
unsafe fn stats3(key: &[u8]) -> i64 {
    let mut b = [0u8; 160];
    let n = slurp(b"/tmp/fusemnt3/stats\0", &mut b);
    if n <= 0 { return -1000; }
    kvget(&b[..n as usize], key)
}

unsafe fn phase3() {
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { verdict(b"fuse3_open_dev", false); return; }
    mkdir(MNT3.as_ptr(), 0o755);
    let pid = fork();
    if pid == 0 { daemon3(fd); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    let r = mount(b"fuse3fs\0".as_ptr(), MNT3.as_ptr(), b"fuse.fuse3fs\0".as_ptr(), 2, opts.as_ptr());
    verdict(b"fuse3_mount", r == 0);
    if r != 0 { kill_child(pid); return; }
    close(fd);
    let m = |p: &[u8]| stat_mode_size(p).map(|x| x.0);

    // X_OK on a 0644 file is refused even though the daemon does the permission checking; a 0755
    // file asks the daemon (FUSE_ACCESS).
    let a0 = stats3(b"acc=");
    verdict(b"fuse3_access_x_0644_eacces", access_rc(b"/tmp/fusemnt3/plain\0", 1) == -13);
    verdict(b"fuse3_access_r_ok", access_rc(b"/tmp/fusemnt3/plain\0", 4) == 0);
    verdict(b"fuse3_access_x_0755_asks_daemon", access_rc(b"/tmp/fusemnt3/exe\0", 1) == 0 && stats3(b"acc=") > a0);

    // Sticky directory: another user cannot unlink a file they do not own, even with no kernel permission checks.
    verdict(b"fuse3_sticky_unlink_eperm", as_user(2000, || { let r = unlink(b"/tmp/fusemnt3/sticky/owned\0".as_ptr()); r < 0 && get_errno() == 1 }));
    verdict(b"fuse3_sticky_owner_may_unlink", as_user(1000, || unlink(b"/tmp/fusemnt3/sticky/owned\0".as_ptr()) == 0));

    // chmod g+s by a non-member of the file's group clears S_ISGID.
    let c = as_user(1000, || chmod(b"/tmp/fusemnt3/sg\0".as_ptr(), 0o2755) == 0);
    verdict(b"fuse3_chmod_sgid_cleared", c && m(b"/tmp/fusemnt3/sg\0").map_or(false, |x| x & 0o7777 == 0o755));

    // A write by anyone drops S_ISUID.
    let w = as_user(1000, || {
        let f = open(b"/tmp/fusemnt3/suid\0".as_ptr(), O_WRONLY, 0);
        let n = if f >= 0 { write(f, b"x".as_ptr(), 1) } else { -1 };
        if f >= 0 { close(f); }
        n == 1
    });
    verdict(b"fuse3_write_clears_suid", w && m(b"/tmp/fusemnt3/suid\0").map_or(false, |x| x & 0o4000 == 0 && x & 0o777 == 0o755));

    // O_EXCL against a stale negative entry: the server says it exists -> EEXIST. Without O_EXCL the name is just opened.
    let _ = m(b"/tmp/fusemnt3/ghost\0");
    let x = open(b"/tmp/fusemnt3/ghost\0".as_ptr(), O_WRONLY | 0o100 | 0o200, 0o644);
    verdict(b"fuse3_excl_stale_negative_eexist", x < 0 && get_errno() == 17);
    let _ = m(b"/tmp/fusemnt3/ghost2\0");
    let y = open(b"/tmp/fusemnt3/ghost2\0".as_ptr(), O_WRONLY | 0o100, 0o644);
    verdict(b"fuse3_creat_stale_negative_opens", y >= 0);
    if y >= 0 { close(y); }

    // CREATE hands the handle straight back: the write and the release carry it.
    let f = open(b"/tmp/fusemnt3/cf1\0".as_ptr(), O_RDWR | O_CREAT, 0o644);
    let wn = if f >= 0 { write(f, b"abc".as_ptr(), 3) } else { -1 };
    if f >= 0 { close(f); }
    let mut sb = [0u8; 160];
    let sn = slurp(b"/tmp/fusemnt3/stats\0", &mut sb);
    let snap = if sn > 0 { &sb[..sn as usize] } else { &sb[..0] };
    let (cfh, wfh, rfh) = (kvget(snap, b"cfh="), kvget(snap, b"wfh="), kvget(snap, b"relfh="));
    verdict(b"fuse3_create_fh_used_for_io", wn == 3 && cfh > 0 && wfh == cfh && rfh == cfh);

    // rename: loops, type mismatches, flags. (Trailing slashes never reach the filesystem: the VFS strips
    // them before dispatch; fscore's handling of them is for when it stops doing that.)
    verdict(b"fuse3_rename_into_self_einval", { let r = rename(b"/tmp/fusemnt3/d\0".as_ptr(), b"/tmp/fusemnt3/d/b/c\0".as_ptr()); en(r) == 22 });
    verdict(b"fuse3_rename_over_ancestor_enotempty", { let r = rename(b"/tmp/fusemnt3/d/b/c\0".as_ptr(), b"/tmp/fusemnt3/d\0".as_ptr()); en(r) == 39 });
    verdict(b"fuse3_rename_dir_over_file_enotdir", { let r = rename(b"/tmp/fusemnt3/d\0".as_ptr(), b"/tmp/fusemnt3/plain\0".as_ptr()); en(r) == 20 });
    verdict(b"fuse3_rename_file_over_dir_eisdir", { let r = rename(b"/tmp/fusemnt3/plain\0".as_ptr(), b"/tmp/fusemnt3/d\0".as_ptr()); en(r) == 21 });
    verdict(b"fuse3_rename_bad_flags_einval", renameat2_rc(b"/tmp/fusemnt3/plain\0", b"/tmp/fusemnt3/zz\0", 0x80) == -22
        && renameat2_rc(b"/tmp/fusemnt3/plain\0", b"/tmp/fusemnt3/zz\0", 3) == -22);

    kill_child(pid);
    umount2(MNT3.as_ptr(), 0);
}
