//! Phase 16: what the daemon is asked, and what it is told to forget. A file used through an overlay is still there after drop_caches.
//! truncate(2) asks for the new size alone, mmap(2) for nothing. sync(2) beside an unmount.
use super::*;

#[cfg(target_arch = "x86_64")] const TRUNCATE: usize = 76;
#[cfg(target_arch = "aarch64")] const TRUNCATE: usize = 45;
#[cfg(target_arch = "x86_64")] const SYNC: usize = 162;
#[cfg(target_arch = "aarch64")] const SYNC: usize = 81;

const M16: &[u8] = b"/tmp/fusemnt16\0";
const O16: &[u8] = b"/tmp/fuseovl16\0";
/// Shared with the daemon: 0 to 63 = requests read, by opcode; the sizes from word 64 on; from byte 4096 on a page of content for each of the nodes 0 to 7.
static mut SH: *mut u32 = core::ptr::null_mut();
unsafe fn asked(op: usize) -> u32 { SH.add(op).read_volatile() }
/// Word 72: while it is set the daemon answers nothing.
const QUIET: usize = 72;
/// Word 73: a child may go on.
const GO: usize = 73;
unsafe fn content(node: u64) -> *mut u8 { SH.cast::<u8>().add(4096 * (1 + node as usize)) }

/// The size of file `n` is word 64 + n.
unsafe fn size(n: u64) -> usize { asked(64 + n as usize) as usize }

/// The root holds the file "f" (node 2) and the directory "d" (3) with the file "g" (4). Files have a page, names and
/// attributes stay valid.
unsafe fn daemon16(fd: i32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 8192] = [0; 8192];
    let at = |b: &mut [u8], n: u64| {
        let dir = n == 1 || n == 3;
        p64(b, 0, n); p64(b, 8, if dir { 0 } else { size(n) as u64 }); p32(b, 60, if dir { 0o040755 } else { 0o100644 }); p32(b, 64, 1); p32(b, 80, 4096);
    };
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let body = &rq[40..];
        if op < 64 { SH.add(op as usize).write_volatile(asked(op as usize) + 1); }
        while asked(QUIET) != 0 { usleep(1000); }
        let out = &mut *(&raw mut OUT);
        for x in out[..256].iter_mut() { *x = 0; }
        let (mut err, mut blen) = (0i32, 0usize);
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 40); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 36 | 42 => continue,
            1 => {
                let t = match (node, body) { (1, b"f\0") => 2, (1, b"d\0") => 3, (3, b"g\0") => 4, _ => 0 };
                if t == 0 { err = -2; } else { p64(&mut out[16..], 0, t); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000); at(&mut out[56..], t); blen = 128; }
            }
            4 => {
                if u32at(body, 0) & 8 != 0 && node < 8 { SH.add(64 + node as usize).write_volatile(u64at(body, 16) as u32); }
                p64(&mut out[16..], 0, 1000); at(&mut out[32..], node); blen = 104;
            }
            3 => { p64(&mut out[16..], 0, 1000); at(&mut out[32..], node); blen = 104; }
            14 | 27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            15 => {
                let (off, sz) = (u64at(body, 8) as usize, u32at(body, 16) as usize);
                if node < 8 && off < size(node).min(4096) { blen = sz.min(size(node).min(4096) - off); core::ptr::copy_nonoverlapping(content(node).add(off), out.as_mut_ptr().add(16), blen); }
            }
            16 => { p32(&mut out[16..], 0, u32at(body, 16)); blen = 8; }
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 | 25 | 18 | 20 | 29 | 38 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

unsafe fn first(path: &[u8]) -> i32 {
    let f = open(path.as_ptr(), O_RDONLY, 0);
    if f < 0 { return -(get_errno() as i32); }
    let mut b = [0u8; 1];
    let r = if read(f, b.as_mut_ptr(), 1) == 1 { b[0] as i32 } else { -1000 };
    close(f);
    r
}

/// The overlay keeps the numbers of the files it has shown; the daemon's file system must not forget them.
unsafe fn overlay_after_drop() {
    mkdir(O16.as_ptr(), 0o755);
    let o = mount(b"overlay\0".as_ptr(), O16.as_ptr(), b"overlay\0".as_ptr(), 0, b"lowerdir=/tmp/fusemnt16:/usr/lib\0".as_ptr());
    if o != 0 { say(b"  overlay mount errno="); num(get_errno() as i64); say(b"\n"); }
    let dir = open(b"/tmp/fuseovl16/d\0".as_ptr(), O_RDONLY, 0);
    let before = first(b"/tmp/fuseovl16/d/g\0");
    let (mut after, mut dropped) = ([0i32; 2], true);
    for a in after.iter_mut() {
        let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
        dropped &= d >= 0 && write(d, b"3".as_ptr(), 1) == 1;
        close(d);
        *a = first(b"/tmp/fuseovl16/d/g\0");
    }
    if dir >= 0 { close(dir); }
    let u = umount2(O16.as_ptr(), 0);
    say(b"  before="); num(before as i64); say(b" after="); num(after[0] as i64); say(b" "); num(after[1] as i64); say(b" umount="); num(u as i64); say(b"\n");
    verdict(b"fuse16_overlay_file_after_drop_caches", o == 0 && dropped && before == b'g' as i32 && after == [b'g' as i32; 2] && u == 0);
    // Without an overlay the daemon is told to forget as before.
    let fg = asked(2) + asked(42);
    first(b"/tmp/fusemnt16/d/g\0");
    let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
    write(d, b"2".as_ptr(), 1); close(d);
    let mut told = false;
    for _ in 0..200 { if asked(2) + asked(42) > fg { told = true; break; } usleep(10_000); }
    verdict(b"fuse16_forget_without_overlay", told && first(b"/tmp/fusemnt16/d/g\0") == b'g' as i32);
}

/// Reads of an open file of an overlay over the daemon's files: one OPEN for all of them.
unsafe fn overlay_reads() {
    mkdir(O16.as_ptr(), 0o755);
    let o = mount(b"overlay\0".as_ptr(), O16.as_ptr(), b"overlay\0".as_ptr(), 0, b"lowerdir=/tmp/fusemnt16:/usr/lib\0".as_ptr());
    if o != 0 { say(b"  overlay mount errno="); num(get_errno() as i64); say(b"\n"); }
    let (o1, r1) = (asked(14), asked(15));
    let f = open(b"/tmp/fuseovl16/d/g\0".as_ptr(), O_RDONLY, 0);
    let mut good = f >= 0;
    for _ in 0..5 {
        let d = open(b"/proc/sys/vm/drop_caches\0".as_ptr(), O_RDWR, 0);
        write(d, b"1".as_ptr(), 1); close(d);
        let mut b = [0u8; 1];
        good &= lseek(f, 0, 0) == 0 && read(f, b.as_mut_ptr(), 1) == 1 && b[0] == b'g';
    }
    close(f);
    say(b"  opens="); num((asked(14) - o1) as i64); say(b" reads="); num((asked(15) - r1) as i64); say(b"\n");
    verdict(b"fuse16_overlay_reads_by_one_open", good && asked(14) - o1 == 1 && asked(15) > r1);
    if o == 0 { umount2(O16.as_ptr(), 0); }
}

unsafe fn truncate(path: &[u8], len: usize) -> isize { syscall2(TRUNCATE, path.as_ptr() as usize, len) }

/// By path: one SETATTR and no OPEN. A mapping loses the pages past the new end at once.
unsafe fn truncate_by_path() {
    const F: &[u8] = b"/tmp/fusemnt16/f\0";
    let rel = asked(18);
    let f = open(F.as_ptr(), O_RDONLY, 0);
    let p = mmap(core::ptr::null_mut(), 4096, 1, 2, f, 0); // PROT_READ, MAP_PRIVATE
    let had = p as isize != -1 && *p == b'f';
    let (o, s) = (asked(14), asked(4));
    let r = truncate(F, 100);
    let (o2, s2) = (asked(14) - o, asked(4) - s);
    say(b"  truncate="); num(r as i64); say(b" opens="); num(o2 as i64); say(b" setattrs="); num(s2 as i64); say(b" size="); num(size(2) as i64); say(b"\n");
    verdict(b"fuse16_truncate_sends_no_open", r == 0 && o2 == 0 && s2 == 1 && size(2) == 100 && stat_mode_size(F).map(|x| x.1) == Some(100));
    let cut = if had { p.add(50).read_volatile() == b'f' && p.add(200).read_volatile() == 0 } else { false };
    verdict(b"fuse16_truncate_cuts_the_mapping", cut);
    verdict(b"fuse16_truncate_errors", truncate(b"/tmp/fusemnt16/d\0", 0) == -21 && truncate(b"/tmp/fusemnt16/none\0", 0) == -2
        && truncate(F, usize::MAX) == -22 && size(2) == 100);
    if p as isize != -1 { munmap(p, 4096); }
    close(f);
    truncate(F, 4096);
    released(rel); // it comes a moment after the munmap: not among those the next test counts
}

/// A mapping goes on with the handle of its descriptor: no other OPEN, and one RELEASE, after both are gone.
unsafe fn map_shares_the_open() {
    let f = open(b"/tmp/fusemnt16/d/g\0".as_ptr(), O_RDWR, 0);
    let (o, r) = (asked(14), asked(18));
    let p = mmap(core::ptr::null_mut(), 4096, 3, 1, f, 0); // shared, read and write
    let ok = p as isize != -1;
    let opens = asked(14) - o;
    close(f);
    usleep(300_000);
    let early = asked(18) - r;
    let read = ok && p.read_volatile() == b'g';
    if ok { p.write_volatile(b'g'); munmap(p, 4096); }
    let mut late = 0;
    for _ in 0..300 { late = asked(18) - r; if late != 0 { break; } usleep(10_000); }
    usleep(200_000);
    let all = asked(18) - r;
    say(b"  opens="); num(opens as i64); say(b" released: mapped="); num(early as i64); say(b" unmapped="); num(late as i64); say(b" in the end="); num(all as i64); say(b"\n");
    verdict(b"fuse16_mmap_sends_no_open", ok && opens == 0);
    verdict(b"fuse16_mmap_keeps_the_handle", read && early == 0 && late == 1 && all == 1);
}

/// The RELEASEs since `r`, once there is one or after 3 s, and no more come.
unsafe fn released(r: u32) -> u32 {
    for _ in 0..300 { if asked(18) != r { break; } usleep(10_000); }
    usleep(200_000);
    asked(18) - r
}

/// Two mappings of one descriptor share its handle, whichever of the three goes last.
unsafe fn two_maps_share_the_open() {
    const G: &[u8] = b"/tmp/fusemnt16/d/g\0";
    let mut good = true;
    for order in 0..3 {
        let f = open(G.as_ptr(), O_RDWR, 0);
        let (o, r) = (asked(14), asked(18));
        let p = [mmap(core::ptr::null_mut(), 4096, 1, 1, f, 0), mmap(core::ptr::null_mut(), 4096, 1, 2, f, 0)]; // shared, private
        if f < 0 || p.iter().any(|p| *p as isize == -1) { good = false; break; }
        match order {
            0 => { close(f); munmap(p[0], 4096); }
            1 => { close(f); munmap(p[1], 4096); }
            _ => { munmap(p[1], 4096); munmap(p[0], 4096); }
        }
        usleep(300_000);
        let early = asked(18) - r;
        let reads = match order {
            0 => { let x = p[1].read_volatile(); munmap(p[1], 4096); x == b'g' }
            1 => { let x = p[0].read_volatile(); munmap(p[0], 4096); x == b'g' }
            _ => { let mut b = [0u8; 1]; let n = read(f, b.as_mut_ptr(), 1); close(f); n == 1 && b[0] == b'g' }
        };
        let (all, opens) = (released(r), asked(14) - o);
        say(b"  order "); num(order as i64); say(b": opens="); num(opens as i64); say(b" released: early="); num(early as i64); say(b" in the end="); num(all as i64); say(b"\n");
        good &= reads && opens == 0 && early == 0 && all == 1;
    }
    verdict(b"fuse16_two_maps_share_the_handle", good);
}

/// A child has the mapping of its parent, and the handle with it: whichever of the two unmaps last ends it.
unsafe fn fork_shares_the_open() {
    let mut good = true;
    for child_last in [true, false] {
        let f = open(b"/tmp/fusemnt16/d/g\0".as_ptr(), O_RDWR, 0);
        let (o, r) = (asked(14), asked(18));
        let p = mmap(core::ptr::null_mut(), 4096, 1, 1, f, 0);
        close(f);
        if f < 0 || p as isize == -1 { good = false; break; }
        SH.add(GO).write_volatile(0);
        let c = fork();
        if c == 0 {
            if child_last { while asked(GO) == 0 { usleep(1000); } }
            exit(if p.read_volatile() == b'g' { 0 } else { 1 });
        }
        if c < 0 { munmap(p, 4096); good = false; break; }
        let mut st = -1;
        if child_last { munmap(p, 4096); } else { wait4(c, &mut st, 0, core::ptr::null_mut()); }
        usleep(300_000);
        let early = asked(18) - r;
        let mut reads = true;
        if child_last { SH.add(GO).write_volatile(1); wait4(c, &mut st, 0, core::ptr::null_mut()); }
        else { reads = p.read_volatile() == b'g'; munmap(p, 4096); }
        let (all, opens) = (released(r), asked(14) - o);
        say(b"  child last="); num(child_last as i64); say(b": opens="); num(opens as i64); say(b" released: early="); num(early as i64); say(b" in the end="); num(all as i64); say(b"\n");
        good &= reads && st == 0 && opens == 0 && early == 0 && all == 1;
    }
    verdict(b"fuse16_fork_shares_the_handle", good);
}

unsafe fn mount16(dev: i32) -> i32 {
    let mut o = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    o[3] = b'0' + (dev / 100 % 10) as u8; o[4] = b'0' + (dev / 10 % 10) as u8; o[5] = b'0' + (dev % 10) as u8;
    mount(b"t16\0".as_ptr(), M16.as_ptr(), b"fuse.t16\0".as_ptr(), 0, o.as_ptr())
}

/// sync(2) while a mount is taken down whose daemon takes its time: it returns, and the daemon still gets the data and the DESTROY.
unsafe fn sync_beside_an_unmount() {
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon16(dev); }
    let m = mount16(dev);
    close(dev);
    let f = open(b"/tmp/fusemnt16/f\0".as_ptr(), O_RDWR, 0);
    let p = mmap(core::ptr::null_mut(), 4096, 3, 1, f, 0); // shared, read and write
    close(f);
    if m != 0 || f < 0 || p as isize == -1 { verdict(b"fuse16_sync_beside_an_unmount", false); umount2(M16.as_ptr(), 2); kill_child(dp); return; }
    p.write_volatile(b'F');
    let (writes, ends) = (asked(16), asked(38));
    SH.add(QUIET).write_volatile(1);
    let u = umount2(M16.as_ptr(), 2); // MNT_DETACH
    munmap(p, 4096); // the last use: the unmount goes on
    usleep(300_000);
    let t = now_ns();
    let c = fork();
    if c == 0 { syscall1(SYNC, 0); exit(0); }
    let (mut st, mut back) = (-1, false);
    for _ in 0..2500 { if wait4(c, &mut st, 1, core::ptr::null_mut()) == c { back = true; break; } usleep(10_000); } // WNOHANG
    let ms = (now_ns() - t) / 1_000_000;
    SH.add(QUIET).write_volatile(0);
    if !back { kill_child(c); }
    for _ in 0..1000 { if asked(38) != ends { break; } usleep(10_000); }
    say(b"  umount="); num(u as i64); say(b" sync ms="); num(ms); say(b" writes="); num((asked(16) - writes) as i64); say(b" destroys="); num((asked(38) - ends) as i64); say(b"\n");
    verdict(b"fuse16_sync_beside_an_unmount", u == 0 && back && st == 0);
    verdict(b"fuse16_the_unmount_writes_all", asked(16) != writes && asked(38) != ends);
    kill_child(dp);
}

pub unsafe fn phase16() {
    let p = mmap(core::ptr::null_mut(), 9 * 4096, 3, 0x21, -1, 0); // MAP_SHARED | MAP_ANONYMOUS
    if p as isize == -1 { verdict(b"fuse16_shared_pages", false); return; }
    SH = p as *mut u32;
    for (n, c) in [(2, b'f'), (4, b'g')] { core::ptr::write_bytes(content(n), c, 4096); SH.add(64 + n as usize).write_volatile(4096); }
    mkdir(M16.as_ptr(), 0o755);
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon16(dev); }
    // Each of these options has to be there.
    let mut refused = true;
    for t in [&b"fd=000,user_id=0,group_id=0,allow_other\0"[..], b"fd=000,rootmode=40000,group_id=0,allow_other\0", b"fd=000,rootmode=40000,user_id=0,allow_other\0"] {
        let mut o = [0u8; 64];
        o[..t.len()].copy_from_slice(t);
        o[3] = b'0' + (dev / 100 % 10) as u8; o[4] = b'0' + (dev / 10 % 10) as u8; o[5] = b'0' + (dev % 10) as u8;
        let r = mount(b"t16\0".as_ptr(), M16.as_ptr(), b"fuse.t16\0".as_ptr(), 0, o.as_ptr());
        refused &= r != 0 && get_errno() == 22;
        if r == 0 { umount2(M16.as_ptr(), 2); }
    }
    verdict(b"fuse16_mount_needs_its_options", refused);
    let m = mount16(dev);
    close(dev);
    verdict(b"fuse16_mount", m == 0);
    if m == 0 {
        overlay_after_drop();
        overlay_reads();
        truncate_by_path();
        map_shares_the_open();
        two_maps_share_the_open();
        fork_shares_the_open();
        verdict(b"fuse16_umount", umount2(M16.as_ptr(), 0) == 0);
    }
    kill_child(dp);
    sync_beside_an_unmount();
}
