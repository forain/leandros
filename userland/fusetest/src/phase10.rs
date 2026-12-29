//! Phase 10: what a daemon must never see or get away with. A FORGET of a node with a request in flight, replies that
//! name the root or the directory itself, a new object of the wrong type, a malformed attribute list, ioctl RETRY; modes
//! and flags it does not know are refused by the kernel after one ENOSYS; poll carries the wanted events; a mount without
//! `allow_other` looks at all three user ids but lets a passed descriptor work; a connection slot that is used again; and
//! `fuseblk` claims its block device.
use super::*;
use leandros_libc::syscall::{syscall3, syscall5};

#[cfg(target_arch = "x86_64")] mod nr10 { pub const FALLOCATE: usize = 285; pub const LISTXATTR: usize = 194; pub const IOCTL: usize = 16; pub const PPOLL: usize = 271; pub const CLONE: usize = 56; pub const WRITEV: usize = 20; pub const STATFS: usize = 137; }
#[cfg(target_arch = "aarch64")] mod nr10 { pub const FALLOCATE: usize = 47; pub const LISTXATTR: usize = 11; pub const IOCTL: usize = 29; pub const PPOLL: usize = 73; pub const CLONE: usize = 220; pub const WRITEV: usize = 66; pub const STATFS: usize = 43; }

const M10: &[u8] = b"/tmp/fusemnt10\0";
const M10B: &[u8] = b"/tmp/fusemnt10b\0";
// Nodes: 2 "f", 4 "ctl", 5 "d" (its entry "self" is node 5 again; the LOOKUP of "d/wait" waits for a write to "ctl").
const F10: u64 = 2; const CTL10: u64 = 4; const D10: u64 = 5;
/// Shared with the daemons: 0 = LOOKUPs of "d/wait", 1 = FORGETs of "d" while one waited, 2 = FALLOCATEs, 3 = RENAME2s,
/// 4 = the events of the last POLL, 5 = what the device said to wrong writes (bits, see `wrong_writes`), 6 = FORGETs of "d"
/// while no LOOKUP waited, 7 = answers to INTERRUPT that were taken: bit 0 EAGAIN, bit 1 ENOSYS to the one that came again,
/// bit 2 one with a body was not, 8 = how long DESTROY takes, in 100 ms, 9 = answered DESTROYs, 10 = taken ones,
/// 20 to 24 see `mounts_at_once`.
static mut SH: *mut u32 = core::ptr::null_mut();
unsafe fn sh(i: usize) -> u32 { SH.add(i).read_volatile() }
unsafe fn add(i: usize) { SH.add(i).write_volatile(sh(i) + 1); }

fn attr10(b: &mut [u8], n: u64) {
    p64(b, 0, n); p64(b, 8, 1); p32(b, 60, if n == 1 || n == D10 { 0o040755 } else { 0o100666 }); p32(b, 64, 1); p32(b, 80, 4096);
}

/// The reply `m[..len]` in wrong ways, each EINVAL, then whole with one writev: bit 0 = only the header, 1 = only the rest,
/// 2 = one byte too many, 3 = less than a header, 4 = the writev took it all; 5 = an error number that is none is EINVAL,
/// 6 = a second answer and 7 = one that nobody asked for are ENOENT.
unsafe fn wrong_writes(fd: i32, m: &mut [u8], len: usize) -> u32 {
    let mut got = 0;
    for (bit, (from, n)) in [(0, 16), (16, len - 16), (0, len + 1), (0, 8)].into_iter().enumerate() {
        if write(fd, m[from..].as_ptr(), n) == -1 && get_errno() == 22 { got |= 1 << bit; }
    }
    p32(m, 4, -512i32 as u32);
    if write(fd, m.as_ptr(), len) == -1 && get_errno() == 22 { got |= 32; }
    p32(m, 4, 0);
    let iov = [m.as_ptr() as usize, 16, m[16..].as_ptr() as usize, len - 16];
    if syscall3(nr10::WRITEV, fd as usize, iov.as_ptr() as usize, 2) == len as isize { got |= 16; }
    if write(fd, m.as_ptr(), len) == -1 && get_errno() == 2 { got |= 64; }
    p64(m, 8, u64::MAX / 2 - 1);
    if write(fd, m.as_ptr(), len) == -1 && get_errno() == 2 { got |= 128; }
    got
}

/// `tag`: the one byte every file holds.
unsafe fn daemon10(fd: i32, tag: u8) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 4096] = [0; 4096];
    let mut parked: u64 = 0;
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let body = &rq[40..];
        let out = &mut *(&raw mut OUT);
        for x in out.iter_mut() { *x = 0; }
        let (mut err, mut blen) = (0i32, 0usize);
        let mut release = false;
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 => { if node == D10 { add(if parked != 0 { 1 } else { 6 }); } continue }
            42 => {
                for i in 0..u32at(body, 0) as usize { if u64at(body, 8 + 16 * i) == D10 { add(if parked != 0 { 1 } else { 6 }); } }
                continue
            }
            36 => {
                if uniq != u64at(body, 0) | 1 { continue }
                let again = sh(7) & 1 == 0;
                p32(out, 0, 17); p32(out, 4, 0); p64(out, 8, uniq);
                let mut got = if write(fd, out.as_ptr(), 17) == -1 && get_errno() == 22 { 4 } else { 0 };
                p32(out, 0, 16); p32(out, 4, if again { -11i32 } else { -38 } as u32);
                if write(fd, out.as_ptr(), 16) == 16 { got |= if again { 1 } else { 2 }; }
                SH.add(7).write_volatile(sh(7) | got);
                continue
            }
            1 if body == b"wait\0" => { parked = uniq; add(0); continue }
            1 => {
                let id = match &body[..body.len() - 1] { b"f" | b"split" => F10, b"ctl" => CTL10, b"d" => D10, b"root" => 1, b"self" => D10, _ => 0 };
                if id == 0 { err = -2; } else {
                    p64(&mut out[16..], 0, id); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000);
                    attr10(&mut out[56..], id); blen = 128;
                }
            }
            // MKDIR that makes a file
            9 => { p64(&mut out[16..], 0, 77); attr10(&mut out[56..], F10); blen = 128; }
            3 => { p64(&mut out[16..], 0, 1000); attr10(&mut out[32..], node); blen = 104; }
            14 => { p64(&mut out[16..], 0, 1); p32(&mut out[16..], 8, 1); blen = 16; }
            27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            15 => { if u64at(body, 8) == 0 { out[16] = tag; blen = 1; } }
            16 => { release = node == CTL10; p32(&mut out[16..], 0, u32at(body, 16)); blen = 8; }
            23 => { out[16..21].copy_from_slice(b"a\0\0b\0"); blen = 5; }
            39 => { p32(&mut out[16..], 4, 4); blen = 16; }
            40 => { SH.add(4).write_volatile(u32at(body, 20)); blen = 8; }
            43 => { add(2); err = -38; }
            45 => { add(3); err = -38; }
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 | 25 | 18 | 29 => {}
            38 => { add(10); usleep(sh(8) * 100_000); add(9); }
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        if op == 1 && body == b"split\0" { SH.add(5).write_volatile(wrong_writes(fd, out, 16 + blen)); continue; }
        write(fd, out.as_ptr(), 16 + blen);
        if release && parked != 0 {
            p32(out, 0, 16); p32(out, 4, -2i32 as u32); p64(out, 8, parked);
            parked = 0;
            write(fd, out.as_ptr(), 16);
        }
    }
}

/// Mount a daemon; (pid, result of mount(2)).
unsafe fn mount10(at: &[u8], tag: u8, tail: &[u8], fstype: &[u8], src: &[u8]) -> (i32, i32) { mount10_flags(at, tag, tail, fstype, src, 0) }
unsafe fn mount10_flags(at: &[u8], tag: u8, tail: &[u8], fstype: &[u8], src: &[u8], flags: u64) -> (i32, i32) {
    mkdir(at.as_ptr(), 0o755);
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    if fd < 0 { return (-1, -1); }
    let pid = fork();
    if pid == 0 { daemon10(fd, tag); }
    let mut o = [0u8; 128];
    let head = b"fd=000,rootmode=40000,";
    o[..head.len()].copy_from_slice(head);
    o[head.len()..head.len() + tail.len()].copy_from_slice(tail);
    o[3] = b'0' + (fd / 100 % 10) as u8; o[4] = b'0' + (fd / 10 % 10) as u8; o[5] = b'0' + (fd % 10) as u8;
    let r = mount(src.as_ptr(), at.as_ptr(), fstype.as_ptr(), flags as _, o.as_ptr());
    let r = if r == 0 { 0 } else { -get_errno() };
    close(fd);
    if r == 0 {
        // The answer comes after the daemon's to INIT. DESTROY goes only to a daemon that has answered INIT (on Linux too),
        // so an unmount before that would find the device free at once.
        let mut st = [0u64; 32];
        syscall3(nr10::STATFS, at.as_ptr() as usize, st.as_mut_ptr() as usize, 0);
    }
    (pid, r)
}
unsafe fn umount10(at: &[u8]) -> bool {
    for _ in 0..40 { if umount2(at.as_ptr(), 0) == 0 { return true; } usleep(100_000); }
    umount2(at.as_ptr(), 2);
    false
}
unsafe fn stat_err(p: &[u8]) -> i32 { let f = open(p.as_ptr(), O_RDONLY, 0); if f >= 0 { close(f); 0 } else { get_errno() } }

const ALL: &[u8] = b"user_id=0,group_id=0,allow_other\0";
/// Mount the device `src` as soon as it is free, for at most 20 s. The last result, and whether `n` DESTROYs were answered then.
unsafe fn free_again(src: &[u8], n: u32) -> (i32, bool) {
    let mut last = (-16, false);
    for _ in 0..200 {
        let (dp, r) = mount10(M10B, b'L', ALL, b"fuseblk\0", src);
        last = (r, sh(9) >= n);
        if r == 0 { umount10(M10B); }
        if dp > 0 { kill_child(dp); }
        if r != -16 { break; }
        usleep(100_000);
    }
    last
}

/// `a` and `b`, a disk and its partition, mounted at the same moment by two processes, `rounds` times: how often exactly one of
/// them got it and the other one EBUSY. Shared words: 20 = the round that may go, 21 and 22 = the round each is ready for, 23 and 24 =
/// what mount(2) said (negated errno + 1000).
unsafe fn mounts_at_once(a: &[u8], b: &[u8], rounds: u32) -> u32 {
    let mut one = 0;
    let mut odd = 0;
    mkdir(M10.as_ptr(), 0o755); mkdir(M10B.as_ptr(), 0o755);
    SH.add(20).write_volatile(0); SH.add(21).write_volatile(0); SH.add(22).write_volatile(0);
    for round in 1..=rounds {
        let mut pids = [0; 2];
        for (i, (src, at)) in [(a, M10), (b, M10B)].into_iter().enumerate() {
            pids[i] = fork();
            if pids[i] == 0 {
                let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
                let mut o = [0u8; 128];
                let head = b"fd=000,rootmode=40000,";
                o[..head.len()].copy_from_slice(head);
                o[head.len()..head.len() + ALL.len()].copy_from_slice(ALL);
                o[3] = b'0' + (fd / 100 % 10) as u8; o[4] = b'0' + (fd / 10 % 10) as u8; o[5] = b'0' + (fd % 10) as u8;
                SH.add(21 + i).write_volatile(round);
                while sh(20) != round { core::hint::spin_loop(); }
                let r = mount(src.as_ptr(), at.as_ptr(), b"fuseblk\0".as_ptr(), 0, o.as_ptr());
                SH.add(23 + i).write_volatile((1000 + if r == 0 { 0 } else { -get_errno() }) as u32);
                exit(0); // and with it the connection: the umount waits for nobody
            }
        }
        if pids[0] < 0 || pids[1] < 0 { for p in pids { if p > 0 { kill_child(p); } } break; }
        SH.add(23).write_volatile(0); SH.add(24).write_volatile(0);
        for _ in 0..1000 { if sh(21) == round && sh(22) == round { break; } usleep(1000); }
        SH.add(20).write_volatile(round);
        for p in pids { let mut st = 0i32; wait4(p, &mut st, 0, core::ptr::null_mut()); }
        let got = [sh(23) as i32 - 1000, sh(24) as i32 - 1000];
        if got[0] == 0 { umount10(M10); }
        if got[1] == 0 { umount10(M10B); }
        if got == [0, -16] || got == [-16, 0] { one += 1; } else if odd == 0 {
            odd = round;
            say(b"  round "); num(round as i64); say(b": "); num(got[0] as i64); say(b" "); num(got[1] as i64); say(b"\n");
        }
    }
    one
}

/// A partition of a loop device is the same bytes as the whole one, as with any disk.
unsafe fn loop_disk_or_partition(whole: &[u8]) {
    let mut part = [0u8; 40];
    let n = whole.iter().position(|&c| c == 0).unwrap_or(0);
    part[..n].copy_from_slice(&whole[..n]);
    part[n] = b'p'; part[n + 1] = b'1';
    // BLKPG_ADD_PARTITION: start, length, number, two names
    let mut pa = [0u64; 19];
    pa[0] = 65536; pa[1] = 524288; pa[2] = 1;
    let arg = [1u64, 152, pa.as_ptr() as u64]; // op and flags, datalen, data
    let fd = open(whole.as_ptr(), O_RDWR, 0);
    let added = fd >= 0 && ioctl(fd, 0x1269, arg.as_ptr() as usize) == 0;
    if fd >= 0 { close(fd); }
    if !added { say(b"  BLKPG: errno "); num(get_errno() as i64); say(b"\n"); }
    let mut got = [0; 4];
    for (i, (x, y)) in [(whole, &part[..]), (&part[..], whole)].into_iter().enumerate() {
        let (dp, r) = mount10(M10, b'W', ALL, b"fuseblk\0", x);
        let (dq, r2) = mount10(M10B, b'X', ALL, b"fuseblk\0", y);
        if r2 == 0 { umount10(M10B); }
        if dq > 0 { kill_child(dq); }
        if r == 0 { umount10(M10); }
        if dp > 0 { kill_child(dp); }
        got[2 * i] = r; got[2 * i + 1] = r2;
    }
    say(b"  whole="); num(got[0] as i64); say(b" partition then="); num(got[1] as i64);
    say(b" partition="); num(got[2] as i64); say(b" whole then="); num(got[3] as i64); say(b"\n");
    verdict(b"fuse10_loop_disk_or_partition", added && got == [0, -16, 0, -16]);
    let one = if added { mounts_at_once(whole, &part, 60) } else { 0 };
    say(b"  one of two="); num(one as i64); say(b" of 60\n");
    verdict(b"fuse10_loop_mounts_at_once", one == 60);
}

/// What a `fuseblk` mount holds, and for how long.
unsafe fn fuseblk_device() {
    const VDA: &[u8] = b"/dev/vda\0";
    const BLK: &[u8] = b"fuseblk\0";
    // an umount that is killed while the daemon handles DESTROY: the device stays taken
    for (sig, name) in [(9, &b"fuse10_umount_killed_in_destroy_keeps_device"[..]), (15, b"fuse10_umount_ended_in_destroy_keeps_device")] {
        let (dp, r) = mount10(M10, b'M', ALL, BLK, VDA);
        SH.add(8).write_volatile(30);
        let (taken, n) = (sh(10), sh(9));
        let p = fork();
        if p == 0 { umount2(M10.as_ptr(), 0); exit(0); }
        for _ in 0..500 { if sh(10) != taken { break; } usleep(10_000); }
        let begun = sh(10) != taken;
        syscall2(SYS_KILL, p as usize, sig);
        let ended = { let mut st = 0i32; let mut e = false; for _ in 0..200 { if wait4(p, &mut st, 1, core::ptr::null_mut()) == p { e = true; break; } usleep(10_000); } e };
        let before = sh(9) == n;
        let (dq, busy) = mount10(M10B, b'N', ALL, BLK, VDA);
        let still = sh(9) == n;
        if busy == 0 { umount10(M10B); }
        if dq > 0 { kill_child(dq); }
        if !ended { kill_child(p); }
        let (again, answered) = free_again(VDA, n + 1);
        if dp > 0 { kill_child(dp); }
        say(b"  begun="); num(begun as i64); say(b" ended="); num(ended as i64); say(b" before the answer="); num(before as i64); say(b" mount meanwhile="); num(busy as i64); say(b" later="); num(again as i64); say(b"\n");
        verdict(name, r == 0 && begun && ended && (busy == -16 || !still) && again == 0 && answered);
    }

    // sync(2) of others does not wait for a daemon that is silent in DESTROY, and its end frees the device
    // What the cases before have left to write goes out first, with no limit: the timed sync below then has next to nothing to
    // read and write, and a slow disk does not count against it.
    syscall3(phase11::nr::SYNC, 0, 0, 0);
    let (dp, r) = mount10(M10, b'O', ALL, BLK, VDA);
    SH.add(8).write_volatile(1200); // longer than the sync below may take, with a disk that stalls
    let (taken, n) = (sh(10), sh(9));
    let um = umount2(M10.as_ptr(), 2);
    for _ in 0..500 { if sh(10) != taken { break; } usleep(10_000); }
    let begun = sh(10) != taken;
    let p = fork();
    if p == 0 { syscall3(phase11::nr::SYNC, 0, 0, 0); exit(0); }
    let synced = phase8::wait_live(p, 25_000);
    if synced == -1 { kill_child(p); }
    let silent = sh(9) == n;
    say(b"  begun="); num(begun as i64); say(b" sync="); num(synced as i64); say(b" still silent="); num(silent as i64); say(b"\n");
    verdict(b"fuse10_sync_passes_silent_destroy", r == 0 && um == 0 && begun && synced == 0 && silent);
    if dp > 0 { kill_child(dp); }
    SH.add(8).write_volatile(0);
    let (again, _) = free_again(VDA, 0);
    say(b"  after the daemon's end="); num(again as i64); say(b"\n");
    verdict(b"fuse10_dead_daemon_frees_device", again == 0);

    // a disk and its partition are the same bytes
    let (dp, r) = mount10(M10, b'P', ALL, BLK, VDA);
    let (dq, part) = mount10(M10B, b'Q', ALL, BLK, b"/dev/vda1\0");
    if part == 0 { umount10(M10B); }
    if dq > 0 { kill_child(dq); }
    umount10(M10);
    if dp > 0 { kill_child(dp); }
    if part == -6 { say(b"  no /dev/vda1 here\n"); } else {
        let (dp, r1) = mount10(M10, b'R', ALL, BLK, b"/dev/vda1\0");
        let (dq, whole) = mount10(M10B, b'S', ALL, BLK, VDA);
        if whole == 0 { umount10(M10B); }
        if dq > 0 { kill_child(dq); }
        umount10(M10);
        if dp > 0 { kill_child(dp); }
        say(b"  partition="); num(part as i64); say(b" whole disk="); num(whole as i64); say(b"\n");
        verdict(b"fuse10_fuseblk_disk_or_partition", r == 0 && part == -16 && r1 == 0 && whole == -16);
        let one = mounts_at_once(VDA, b"/dev/vda1\0", 60);
        say(b"  one of two="); num(one as i64); say(b" of 60\n");
        verdict(b"fuse10_fuseblk_mounts_at_once", one == 60);
    }

    // a loop device and its file are let go when the lazily unmounted file system is through
    use leandros_libc::loopdev::{attach, LoopOpts};
    const IMG: &[u8] = b"/tmp/fuse10.img\0";
    let f = open(IMG.as_ptr(), O_RDWR | O_CREAT, 0o600);
    static ZERO: [u8; 65536] = [0; 65536];
    let sized = (0..16).all(|_| write(f, ZERO.as_ptr(), 65536) == 65536);
    close(f);
    match attach(IMG.as_ptr(), &LoopOpts { wanted: true, ..LoopOpts::default() }, false) {
        Err(e) => { say(b"  loop device: errno "); num(e as i64); say(b"\n"); verdict(b"fuse10_loop_released_after_lazy_umount", false); }
        Ok(a) => {
            let dev = a.dev;
            let (dp, r) = mount10(M10, b'T', ALL, BLK, &dev);
            drop(a);
            SH.add(8).write_volatile(10);
            let n = sh(9);
            let um = umount2(M10.as_ptr(), 2);
            for _ in 0..500 { if sh(9) != n { break; } usleep(10_000); }
            let answered = sh(9) != n;
            SH.add(8).write_volatile(0);
            if dp > 0 { kill_child(dp); } // (it has the device open, too)
            // ENXIO: no file any more. Nothing here mounts or unmounts meanwhile.
            let mut errno = 0;
            for _ in 0..50 {
                let l = open(dev.as_ptr(), O_RDONLY, 0);
                let mut info = [0u64; 29];
                errno = if l < 0 || ioctl(l, 0x4C05, info.as_mut_ptr() as usize) != 0 { get_errno() } else { 0 };
                if l >= 0 { close(l); }
                if errno != 0 { break; }
                usleep(100_000);
            }
            say(b"  loop mount="); num(r as i64); say(b" status later="); num(errno as i64); say(b"\n");
            verdict(b"fuse10_loop_released_after_lazy_umount", sized && r == 0 && um == 0 && answered && errno == 6);
        }
    }

    match attach(IMG.as_ptr(), &LoopOpts { wanted: true, ..LoopOpts::default() }, false) {
        Err(e) => { say(b"  loop device: errno "); num(e as i64); say(b"\n"); verdict(b"fuse10_loop_disk_or_partition", false); }
        Ok(a) => loop_disk_or_partition(&a.dev),
    }

    // a device that can only be read: EROFS, also for a remount
    match attach(IMG.as_ptr(), &LoopOpts { wanted: true, ..LoopOpts::default() }, true) {
        Err(e) => { say(b"  loop device: errno "); num(e as i64); say(b"\n"); verdict(b"fuse10_fuseblk_read_only_device", false); }
        Ok(a) => {
            let (dq, rw) = mount10(M10, b'U', ALL, BLK, &a.dev);
            if rw == 0 { umount10(M10); }
            if dq > 0 { kill_child(dq); }
            let (dp, ro) = mount10_flags(M10, b'V', ALL, BLK, &a.dev, 1);
            let nul = core::ptr::null();
            let re = if mount(nul, M10.as_ptr(), nul, 32, nul) == 0 { 0 } else { -get_errno() };
            let um = umount10(M10);
            if dp > 0 { kill_child(dp); }
            say(b"  read-write="); num(rw as i64); say(b" read-only="); num(ro as i64); say(b" remount="); num(re as i64); say(b"\n");
            verdict(b"fuse10_fuseblk_read_only_device", a.ro && rw == -30 && ro == 0 && re == -30 && um);
        }
    }
    unlink(IMG.as_ptr());
}

pub unsafe fn phase10() {
    let p = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0); // MAP_SHARED | MAP_ANONYMOUS
    if p as isize == -1 { verdict(b"fuse10_shared_page", false); return; }
    SH = p as *mut u32;
    let (dp, r) = mount10(M10, b'A', ALL, b"fuse.t10\0", b"t10\0");
    verdict(b"fuse10_mount", r == 0);
    let mut mb = [0u8; 16384];
    let n = slurp(b"/proc/mounts\0", &mut mb).max(0) as usize;
    verdict(b"fuse10_mounts_show_subtype", mb[..n].windows(24).any(|w| w == b" /tmp/fusemnt10 fuse.t10"));
    // The options Linux shows: fusermount3 looks for `user_id` in /etc/mtab before a user may unmount.
    let mut shown = true;
    for (f, want) in [(&b"/proc/mounts\0"[..], &b" /tmp/fusemnt10 fuse.t10 rw"[..]), (b"/etc/mtab\0", b" /tmp/fusemnt10 fuse.t10 rw"),
                      (b"/proc/self/mountinfo\0", b" - fuse.t10 t10 rw,user_id=")] {
        let n = slurp(f, &mut mb).max(0) as usize;
        let ok = mb[..n].split(|&c| c == b'\n').any(|l| {
            let has = |w: &[u8]| l.windows(w.len()).any(|x| x == w);
            has(want) && has(b",user_id=0,group_id=0,allow_other")
        });
        if !ok { say(b"  not in "); say(&f[..f.len() - 1]); say(b"\n"); }
        shown &= ok;
    }
    verdict(b"fuse10_mounts_show_options", shown);
    if r != 0 { if dp > 0 { kill_child(dp); } return; }

    // drop_caches forgets every node, but not the directory in which a LOOKUP waits
    let st = fork();
    if st == 0 { exit(if stat_err(b"/tmp/fusemnt10/d/wait\0") == 2 { 0 } else { 1 }); }
    for _ in 0..300 { if sh(0) != 0 { break; } usleep(10_000); }
    let waits = sh(0) == 1;
    let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
    let w = write(d, b"3".as_ptr(), 1);
    close(d);
    usleep(300_000);
    let early = sh(1);
    let c = open(b"/tmp/fusemnt10/ctl\0".as_ptr(), O_WRONLY, 0);
    write(c, b"g".as_ptr(), 1);
    close(c);
    let ended = phase8::wait_ms(st, 5000);
    if ended == -1 { kill_child(st); }
    say(b"  lookup waits="); num(waits as i64); say(b" forgotten meanwhile="); num(early as i64); say(b" open="); num(ended as i64); say(b"\n");
    verdict(b"fuse10_no_forget_of_node_in_use", waits && w == 1 && early == 0 && ended == 0);

    // the same with a LOOKUP whose caller was killed: the daemon still works on it, so the directory stays known until the answer
    let st = fork();
    if st == 0 { stat_err(b"/tmp/fusemnt10/d/wait\0"); exit(0); }
    for _ in 0..300 { if sh(0) != 1 { break; } usleep(10_000); }
    let waits = sh(0) == 2;
    kill_child(st);
    let drop_nodes = || {
        let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
        write(d, b"3".as_ptr(), 1);
        close(d);
        usleep(300_000);
    };
    drop_nodes();
    let (early, before) = (sh(1), sh(6));
    let c = open(b"/tmp/fusemnt10/ctl\0".as_ptr(), O_WRONLY, 0);
    write(c, b"g".as_ptr(), 1);
    close(c);
    usleep(300_000);
    drop_nodes();
    let after = sh(6);
    say(b"  killed lookup waits="); num(waits as i64); say(b" forgotten meanwhile="); num(early as i64); say(b" forgotten after="); num(after as i64 - before as i64); say(b"\n");
    verdict(b"fuse10_no_forget_before_late_reply", waits && early == 0);
    verdict(b"fuse10_forget_after_late_reply", waits && after > before);
    say(b"  interrupt answers="); num(sh(7) as i64); say(b"\n");
    verdict(b"fuse10_interrupt_answers", sh(7) == 7);

    let s = stat_err(b"/tmp/fusemnt10/split\0");
    say(b"  wrong writes="); num(sh(5) as i64); say(b" open="); num(s as i64); say(b"\n");
    verdict(b"fuse10_device_takes_whole_messages_only", s == 0 && sh(5) == 255);

    let e = [stat_err(b"/tmp/fusemnt10/root\0"), stat_err(b"/tmp/fusemnt10/d/self\0"), stat_err(b"/tmp/fusemnt10/f\0")];
    verdict(b"fuse10_reply_names_root_eio", e[0] == 5);
    verdict(b"fuse10_directory_in_itself_eloop", e[1] == 40 && e[2] == 0);
    let m = mkdir(b"/tmp/fusemnt10/new\0".as_ptr(), 0o755);
    verdict(b"fuse10_mkdir_made_a_file_eio", m != 0 && get_errno() == 5);
    let mut lb = [0u8; 256];
    let l = syscall3(nr10::LISTXATTR, b"/tmp/fusemnt10/f\0".as_ptr() as usize, lb.as_mut_ptr() as usize, 256);
    verdict(b"fuse10_xattr_list_empty_name_eio", l == -5);

    let f = open(b"/tmp/fusemnt10/f\0".as_ptr(), O_RDWR, 0);
    let mut arg = [0u8; 8];
    let i = syscall3(nr10::IOCTL, f as usize, 0xC008_4601, arg.as_mut_ptr() as usize);
    verdict(b"fuse10_ioctl_retry_eio", i == -5);
    let a = [syscall4(nr10::FALLOCATE, f as usize, 0, 0, 4096), syscall4(nr10::FALLOCATE, f as usize, 0, 0, 4096)];
    verdict(b"fuse10_fallocate_enosys_eopnotsupp_once", a == [-95, -95] && sh(2) == 1);
    let rn = [renameat2_rc(b"/tmp/fusemnt10/f\0", b"/tmp/fusemnt10/g\0", 1), renameat2_rc(b"/tmp/fusemnt10/f\0", b"/tmp/fusemnt10/g\0", 1)];
    verdict(b"fuse10_rename2_enosys_einval_once", rn == [-22, -22] && sh(3) == 1);
    // poll(POLLOUT) and poll(POLLIN): the daemon hears which one, always with POLLERR | POLLHUP
    let mut ev = [0u32; 2];
    for (k, want) in [4u16, 1].into_iter().enumerate() {
        let mut pf = [0u8; 8];
        pf[0..4].copy_from_slice(&f.to_le_bytes()); pf[4..6].copy_from_slice(&want.to_le_bytes());
        let ts = [0i64; 2];
        syscall5(nr10::PPOLL, pf.as_mut_ptr() as usize, 1, ts.as_ptr() as usize, 0, 0);
        ev[k] = sh(4);
    }
    say(b"  poll events="); num(ev[0] as i64); say(b" "); num(ev[1] as i64); say(b"\n");
    verdict(b"fuse10_poll_passes_events", ev == [4 | 0x18, 1 | 0x18]);
    close(f);

    // a second connection takes the slot of the first one: what is left of the first gets errors, never the new daemon
    let old = open(b"/tmp/fusemnt10/f\0".as_ptr(), O_RDWR, 0);
    kill_child(dp);
    let u = umount2(M10.as_ptr(), 2);
    let (dq, r) = mount10(M10B, b'B', ALL, b"fuse.t10b\0", b"t10b\0");
    let mut b = [0u8; 4];
    let o = read(old, b.as_mut_ptr(), 4);
    let ow = write(old, b"x".as_ptr(), 1);
    let nn = slurp(b"/tmp/fusemnt10b/f\0", &mut b);
    say(b"  old read="); num(o as i64); say(b" write="); num(ow as i64); say(b" new read="); num(nn as i64); say(b"\n");
    verdict(b"fuse10_connection_slot_used_again", old >= 0 && u == 0 && r == 0 && o < 0 && ow < 0 && nn == 1 && b[0] == b'B');
    close(old);
    let n2 = slurp(b"/tmp/fusemnt10b/f\0", &mut b);
    verdict(b"fuse10_old_close_leaves_new_connection", n2 == 1 && b[0] == b'B' && umount10(M10B));
    if dq > 0 { kill_child(dq); }

    // without allow_other: all of real, effective and saved id must be the owner's; a descriptor works for whoever has it
    let (dp, r) = mount10(M10, b'C', b"user_id=1000,group_id=1000\0", b"fuse.t10\0", b"t10\0");
    let owner = as_user(1000, || stat_err(b"/tmp/fusemnt10/f\0") == 0);
    let p = fork();
    if p == 0 {
        // effective ids of the owner, real and saved ones root's: a set-id program
        syscall3(leandros_libc::syscall::nr::SETRESGID, 0, 1000, 0);
        syscall3(leandros_libc::syscall::nr::SETRESUID, 0, 1000, 0);
        exit(if stat_err(b"/tmp/fusemnt10/f\0") == 13 { 0 } else { 1 });
    }
    let setid = phase8::wait_ms(p, 5000);
    if setid == -1 { kill_child(p); }
    verdict(b"fuse10_owner_only_checks_all_ids", r == 0 && owner && setid == 0);
    // a child that shares the descriptor table (CLONE_FILES) opens as the owner, root reads
    let p = syscall5(nr10::CLONE, 0x400 | 17, 0, 0, 0, 0) as i32;
    if p == 0 {
        syscall3(leandros_libc::syscall::nr::SETRESGID, 1000, 1000, 1000);
        syscall3(leandros_libc::syscall::nr::SETRESUID, 1000, 1000, 1000);
        let f = open(b"/tmp/fusemnt10/f\0".as_ptr(), O_RDWR, 0);
        exit(if f >= 0 { f } else { 255 });
    }
    let f = phase8::wait_ms(p, 5000);
    let own = stat_err(b"/tmp/fusemnt10/f\0");
    let rd = if f > 2 && f < 255 { read(f, b.as_mut_ptr(), 4) } else { -1 };
    say(b"  passed fd="); num(f as i64); say(b" own open errno="); num(own as i64); say(b" read="); num(rd as i64); say(b"\n");
    verdict(b"fuse10_passed_descriptor_works", own == 13 && rd == 1 && b[0] == b'C');
    if f > 2 && f < 255 { close(f); }
    verdict(b"fuse10_umount", umount10(M10));
    if dp > 0 { kill_child(dp); }

    // a user with 2048 killed requests that the daemon never answers: their next one waits and can be killed, everybody
    // else goes on
    let (dp, r) = mount10(M10, b'H', ALL, b"fuse.t10\0", b"t10\0");
    let held = open(b"/tmp/fusemnt10/f\0".as_ptr(), O_RDWR, 0);
    let mut left = 0;
    while r == 0 && left < 2048 {
        let n = sh(0);
        let p = fork();
        if p == 0 { stat_err(b"/tmp/fusemnt10/d/wait\0"); exit(0); }
        for _ in 0..50_000 { if sh(0) != n { break; } usleep(100); }
        kill_child(p);
        if sh(0) == n { break; }
        left += 1;
    }
    let p = fork();
    if p == 0 { stat_err(b"/tmp/fusemnt10/f\0"); exit(0); }
    let waits = phase8::wait_ms(p, 500) == -1;
    if waits { kill_child(p); }
    let other = as_user(1000, || stat_err(b"/tmp/fusemnt10/f\0") == 0);
    // the FLUSH of root's own handle does not wait
    let p = fork();
    if p == 0 { close(held); exit(0); }
    let closes = phase8::wait_ms(p, 5000) == 0;
    if !closes { kill_child(p); }
    say(b"  left="); num(left as i64); say(b" next waits="); num(waits as i64); say(b" other user="); num(other as i64); say(b" close="); num(closes as i64); say(b"\n");
    verdict(b"fuse10_left_requests_limit_one_user", left == 2048 && waits && other && held >= 0 && closes);
    if dp > 0 { kill_child(dp); }
    close(held);
    umount2(M10.as_ptr(), 2);

    // fuseblk: the source must be a block device that nobody has mounted.
    let mut fb = [0u8; 1024];
    let n = slurp(b"/proc/filesystems\0", &mut fb).max(0) as usize;
    verdict(b"fuse10_fuseblk_listed", fb[..n].windows(9).any(|w| w == b"\tfuseblk\n"));
    let (dp, r) = mount10(M10, b'D', ALL, b"fuseblk\0", b"none\0");
    let not_dev = r;
    if dp > 0 { kill_child(dp); }
    let (dp, r) = mount10(M10, b'D', ALL, b"fuseblk\0", b"/dev/root\0");
    say(b"  fuseblk on no device="); num(not_dev as i64); say(b" on the root volume="); num(r as i64); say(b"\n");
    verdict(b"fuse10_fuseblk_needs_free_device", not_dev < 0 && r == -16);
    if r == 0 { umount10(M10); }
    if dp > 0 { kill_child(dp); }
    // a disk without a mount: the boot disk
    let (dp, r) = mount10(M10, b'E', ALL, b"fuseblk.t10\0", b"/dev/vda\0");
    if r == -6 { say(b"  no /dev/vda here\n"); if dp > 0 { kill_child(dp); } return; }
    let got = slurp(b"/tmp/fusemnt10/f\0", &mut b);
    let (dq, r2) = mount10(M10B, b'F', ALL, b"fuseblk\0", b"/dev/vda\0");
    let um = umount10(M10);
    let (ds, r3) = mount10(M10B, b'G', ALL, b"fuseblk\0", b"/dev/vda\0");
    say(b"  fuseblk mount="); num(r as i64); say(b" second="); num(r2 as i64); say(b" after umount="); num(r3 as i64); say(b"\n");
    verdict(b"fuse10_fuseblk_claims_device", r == 0 && got == 1 && r2 == -16 && um && r3 == 0 && umount10(M10B));
    for p in [dp, dq, ds] { if p > 0 { kill_child(p); } }

    // read-only and back: the kernel has nothing to finish on the device
    let (dp, r) = mount10(M10, b'I', ALL, b"fuseblk\0", b"/dev/vda\0");
    let nul = core::ptr::null();
    let ro = mount(nul, M10.as_ptr(), nul, 32 | 1, nul); // MS_REMOUNT | MS_RDONLY
    let f = open(b"/tmp/fusemnt10/f\0".as_ptr(), O_WRONLY, 0);
    let refused = f < 0 && get_errno() == 30;
    if f >= 0 { close(f); }
    let rw = mount(nul, M10.as_ptr(), nul, 32, nul);
    let f = open(b"/tmp/fusemnt10/f\0".as_ptr(), O_WRONLY, 0);
    if f >= 0 { close(f); }
    verdict(b"fuse10_fuseblk_remount", r == 0 && ro == 0 && refused && rw == 0 && f >= 0);
    // umount waits until the daemon has answered DESTROY, for it writes the device then
    SH.add(8).write_volatile(15);
    let n = sh(9);
    let um = umount10(M10);
    let waited = sh(9) == n + 1;
    if dp > 0 { kill_child(dp); }
    say(b"  umount="); num(um as i64); say(b" answered before="); num(waited as i64); say(b"\n");
    verdict(b"fuse10_fuseblk_umount_waits_for_destroy", r == 0 && um && waited);
    // a lazy one does not wait, and the device is taken until then
    let (dp, r) = mount10(M10, b'J', ALL, b"fuseblk\0", b"/dev/vda\0");
    let n = sh(9);
    let um = umount2(M10.as_ptr(), 2);
    let at_once = sh(9) == n;
    let (dq, busy) = mount10(M10B, b'K', ALL, b"fuseblk\0", b"/dev/vda\0");
    let still = sh(9) == n;
    if busy == 0 { umount10(M10B); }
    if dq > 0 { kill_child(dq); }
    let (again, answered) = free_again(b"/dev/vda\0", n + 1);
    if dp > 0 { kill_child(dp); }
    SH.add(8).write_volatile(0);
    say(b"  lazy umount="); num(um as i64); say(b" at once="); num(at_once as i64); say(b" mount meanwhile="); num(busy as i64); say(b" later="); num(again as i64); say(b"\n");
    // (`still`: a machine that stalled for longer than the daemon takes says nothing about the device.)
    verdict(b"fuse10_fuseblk_lazy_umount_keeps_device", r == 0 && um == 0 && at_once && (busy == -16 || !still) && again == 0 && answered);
    fuseblk_device();
}
