//! Phase 8: overlays with FUSE layers. umount of one whose lower layer hangs. syncfs(2) on an overlay reaches the mounts of its layers (lane xfsw3). A /tmp directory is a layer without a mount
//! server (port 0): syncfs failed with ENOTCONN. A FUSE layer took the sync for the fsync of its open file 0: EBADF.
//! Runs while the phase-1 daemon serves /tmp/fusemnt with no file open on it.
use super::*;

#[cfg(target_arch = "x86_64")] const SYS_SYNCFS8: usize = 306;
#[cfg(target_arch = "aarch64")] const SYS_SYNCFS8: usize = 267;
const OVL: &[u8] = b"/tmp/ovs_m\0";

/// Mount the overlay, syncfs(2) an open directory of it, unmount. The answer of syncfs, or -1000 when a step before it failed.
unsafe fn ovl_syncfs(opts: &[u8]) -> isize {
    if mount(b"overlay\0".as_ptr(), OVL.as_ptr(), b"overlay\0".as_ptr(), 0, opts.as_ptr()) != 0 {
        say(b"  overlay mount errno="); num(get_errno() as i64); say(b"\n");
        return -1000;
    }
    let d = open(OVL.as_ptr(), O_RDONLY, 0);
    let r = if d >= 0 { syscall1(SYS_SYNCFS8, d as usize) } else { -1000 };
    if d >= 0 { close(d); }
    if umount2(OVL.as_ptr(), 0) != 0 { say(b"  overlay umount errno="); num(get_errno() as i64); say(b"\n"); return -1000; }
    if r != 0 { say(b"  syncfs="); num(r as i64); say(b"\n"); }
    r
}

/// Shared with the daemons of `daemon8` once `count8` ran: 0 = opens of "rhang" to "trunc" that were answered, 1 = their RELEASEs.
static mut CNT: *mut u32 = core::ptr::null_mut();
pub(super) unsafe fn count8() -> bool {
    let p = mmap(core::ptr::null_mut(), 4096, 3, 0x21, -1, 0); // MAP_SHARED | MAP_ANONYMOUS
    if p as isize == -1 { return false; }
    CNT = p as *mut u32;
    true
}
unsafe fn count(i: usize) { if !CNT.is_null() { CNT.add(i).write_volatile(CNT.add(i).read_volatile() + 1); } }
/// Open files that the daemon has not been told the end of.
pub(super) unsafe fn unreleased() -> i32 { CNT.read_volatile() as i32 - CNT.add(1).read_volatile() as i32 }

/// A daemon whose root holds the files "hang" (node 2: its OPEN is never answered), "rhang" (3: its READs are never
/// answered), "stream" (4: the same, opened with FOPEN_STREAM; WRITEs are answered) and "page" (5: like 3, but a page
/// long, so that a mapping of it has something to wait for) and "trunc" (6: only an OPEN with O_TRUNC is never answered).
/// Answered OPENs and RELEASEs of 3 to 6 are counted (`unreleased`). `init`: the flags the daemon answers INIT with.
pub(super) unsafe fn daemon8(fd: i32, init: u32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 256] = [0; 256];
    let at = |b: &mut [u8], n: u64| { p64(b, 0, n); p64(b, 8, if n == 5 { 4096 } else { 0 }); p32(b, 60, if n == 1 { 0o040755 } else { 0o100644 }); p32(b, 64, 1); p32(b, 80, 4096); };
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let out = &mut *(&raw mut OUT);
        for x in out.iter_mut() { *x = 0; }
        let (mut err, mut blen) = (0i32, 0usize);
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 12, init); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 36 | 42 => continue,
            1 => if let (1, Some(i)) = (node, [&b"hang\0"[..], b"rhang\0", b"stream\0", b"page\0", b"trunc\0"].iter().position(|x| *x == &rq[40..])) { p64(&mut out[16..], 0, 2 + i as u64); p64(&mut out[16..], 16, 1000); p64(&mut out[16..], 24, 1000); at(&mut out[56..], 2 + i as u64); blen = 128; } else { err = -2; },
            3 => { p64(&mut out[16..], 0, 1000); at(&mut out[32..], node); blen = 104; }
            14 if node == 2 || node == 6 && u32at(rq, 40) & O_TRUNC as u32 != 0 => continue,
            15 => continue,
            16 => { p32(&mut out[16..], 0, u32at(rq, 40 + 16)); blen = 8; }
            14 if node >= 3 => { count(0); p64(&mut out[16..], 0, 1); p32(&mut out[16..], 8, if node == 4 { 1 | 16 } else { 1 }); blen = 16; }
            14 | 27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            18 if node >= 3 => count(1),
            28 | 25 | 18 | 29 | 38 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

/// Wait for a child for at most `ms`; its exit status, or -1 (still running).
pub(super) unsafe fn wait_ms(pid: i32, ms: u32) -> i32 {
    let mut st = 0i32;
    for _ in 0..ms / 10 { if wait4(pid, &mut st, 1, core::ptr::null_mut()) == pid { return (st >> 8) & 0xff; } usleep(10_000); }
    -1
}

/// A time limit in which the time that a disk stalls does not count, up to 60 s of it: a host whose disk hangs keeps every
/// process that reads or writes, and cannot be told from a slow kernel by the clock. A disk stalls while it has a request in
/// flight and completes none, looked at every 100 ms; a disk that is merely busy completes some, and counts.
pub(super) struct Limit { left: u32, off: u32, n: u32, seen: [(u64, u64); 32] }
impl Limit {
    pub(super) fn new(ms: u32) -> Self { Limit { left: ms / 10, off: 6000, n: 0, seen: [(0, 0); 32] } }

    /// Sleep 10 ms; false when the time is over.
    pub(super) unsafe fn tick(&mut self) -> bool {
        if self.left == 0 { return false; }
        usleep(10_000);
        self.left -= 1;
        self.n += 1;
        if self.n % 10 == 0 && self.stalled() && self.off >= 10 { self.off -= 10; self.left += 10; }
        true
    }

    /// Some disk had the same requests in flight at the last look, and has them still. (`/proc/diskstats`: one line a disk.)
    unsafe fn stalled(&mut self) -> bool {
        static mut BUF: [u8; 8192] = [0; 8192];
        let buf = &mut *(&raw mut BUF);
        let n = slurp(b"/proc/diskstats\0", buf);
        if n <= 0 { return false; }
        let mut any = false;
        for (line, seen) in buf[..n as usize].split(|c| *c == b'\n').zip(self.seen.iter_mut()) {
            let (mut done, mut flying) = (0u64, 0u64);
            for (i, w) in line.split(|c| *c == b' ').filter(|w| !w.is_empty()).enumerate() {
                let v = w.iter().fold(0u64, |v, c| v.wrapping_mul(10).wrapping_add(c.wrapping_sub(b'0') as u64));
                // completed reads, writes, discards and flushes; requests in flight
                match i { 3 | 7 | 14 | 18 => done = done.wrapping_add(v), 11 => flying = v, _ => {} }
            }
            any |= flying > 0 && seen.1 > 0 && seen.0 == done;
            *seen = (done, flying);
        }
        any
    }
}
impl Drop for Limit {
    fn drop(&mut self) {
        if self.off < 6000 { say(b"  (the disk stalled: "); num(((6000 - self.off) * 10) as i64); say(b" ms not counted)\n"); }
    }
}

/// `wait_ms` for a child that must end in time: see `Limit`.
pub(super) unsafe fn wait_live(pid: i32, ms: u32) -> i32 {
    let mut st = 0i32;
    let mut t = Limit::new(ms);
    loop {
        if wait4(pid, &mut st, 1, core::ptr::null_mut()) == pid { return (st >> 8) & 0xff; }
        if !t.tick() { return -1; }
    }
}

/// umount(2) of a writable overlay returns while an open of a file on a hung FUSE lower layer is stuck in the overlay: with and
/// without MNT_DETACH. It used to wait for that open, and could not be killed.
unsafe fn umount_with_hung_lower(name: &[u8], how: i32) {
    const M8: &[u8] = b"/tmp/fusemnt8\0";
    mkdir(M8.as_ptr(), 0o755);
    let fd = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon8(fd, 0); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (fd / 100 % 10) as u8; opts[4] = b'0' + (fd / 10 % 10) as u8; opts[5] = b'0' + (fd % 10) as u8;
    let m = mount(b"hang8\0".as_ptr(), M8.as_ptr(), b"fuse.hang8\0".as_ptr(), 0, opts.as_ptr());
    close(fd);
    let o = mount(b"overlay\0".as_ptr(), OVL.as_ptr(), b"overlay\0".as_ptr(), 0, b"lowerdir=/tmp/fusemnt8,upperdir=/tmp/ovs_u,workdir=/tmp/ovs_w\0".as_ptr());
    if m != 0 || o != 0 { say(b"  mount errno="); num(get_errno() as i64); say(b"\n"); }
    let op = fork();
    if op == 0 { let f = open(b"/tmp/ovs_m/hang\0".as_ptr(), O_RDONLY, 0); exit(if f >= 0 { 0 } else { 1 }); }
    let stuck = wait_ms(op, 500) == -1; // control: the open really hangs
    let up = fork();
    if up == 0 { exit(if umount2(OVL.as_ptr(), how) == 0 { 0 } else { get_errno() as i32 }); }
    let r = wait_ms(up, 10_000);
    say(b"  open stuck="); num(stuck as i64); say(b" umount="); num(r as i64); say(b"\n");
    // the daemon's end answers the open, whatever happened
    kill_child(dp);
    let ended = wait_ms(op, 10_000) != -1;
    if r == -1 { wait_ms(up, 10_000); }
    if r != 0 { umount2(OVL.as_ptr(), 2); }
    for _ in 0..40 { if umount2(M8.as_ptr(), 0) == 0 { break; } usleep(100_000); }
    verdict(name, m == 0 && o == 0 && stuck && r == 0 && ended);
}

pub unsafe fn phase8() {
    for d in [OVL, b"/tmp/ovs_l\0", b"/tmp/ovs_u\0", b"/tmp/ovs_w\0"] { mkdir(d.as_ptr(), 0o755); }
    verdict(b"syncfs_overlay_tmpfs_layers", ovl_syncfs(b"lowerdir=/tmp/ovs_l,upperdir=/tmp/ovs_u,workdir=/tmp/ovs_w\0") == 0);
    // /usr is on the root volume (its own port, synced through its message handler): only the FUSE layer can fail
    verdict(b"syncfs_overlay_root_layer_control", ovl_syncfs(b"lowerdir=/usr/bin:/usr/lib\0") == 0);
    verdict(b"syncfs_overlay_fuse_layer", ovl_syncfs(b"lowerdir=/tmp/fusemnt:/usr/lib\0") == 0);
    umount_with_hung_lower(b"overlay_umount_hung_fuse_lower", 0);
    umount_with_hung_lower(b"overlay_umount_detach_hung_fuse_lower", 2);
}
