//! `mount -o loop[=/dev/loopN][,offset=N][,sizelimit=N]`: give a file a loop device, as mount(8) does.

use crate::syscall::{nr, syscall2};
use crate::{close, flock, get_errno, ioctl, open, LOCK_EX, O_CLOEXEC, O_CREAT, O_RDONLY, O_RDWR};

const LOOP_CONFIGURE: usize = 0x4C0A;
const LOOP_GET_STATUS64: usize = 0x4C05;
const LOOP_CTL_GET_FREE: usize = 0x4C82;
const MAX_LOOPS: i32 = 256;
const LO_FLAGS_READ_ONLY: u32 = 1;
const LO_FLAGS_AUTOCLEAR: u32 = 4;
const ENOENT: i32 = 2;
const EINTR: i32 = 4;
const ENXIO: i32 = 6;
const EBUSY: i32 = 16;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const EROFS: i32 = 30;

/// The words of `-o` that are for the loop device and not for the file system.
#[derive(Clone, Copy, Default)]
pub struct LoopOpts<'a> { pub wanted: bool, pub dev: &'a [u8], pub offset: u64, pub sizelimit: u64, /** a word that makes no sense */ pub bad: bool }

/// Bytes, with the suffix K, M or G if any.
fn number(s: &[u8]) -> Option<u64> {
    let (d, shift) = match s.split_last()? { (b'K', d) => (d, 10), (b'M', d) => (d, 20), (b'G', d) => (d, 30), _ => (s, 0) };
    if d.is_empty() { return None; }
    d.iter().try_fold(0u64, |n, c| if c.is_ascii_digit() { n.checked_mul(10)?.checked_add((c - b'0') as u64) } else { None })?.checked_mul(1 << shift)
}

impl<'a> LoopOpts<'a> {
    /// Take the option `w`; false when it is none of these.
    pub fn take(&mut self, w: &'a [u8]) -> bool {
        let mut num = |v: &[u8]| number(v).unwrap_or_else(|| { self.bad = true; 0 });
        if w == b"loop" { self.wanted = true; }
        else if let Some(d) = w.strip_prefix(b"loop=") { self.wanted = true; self.dev = d; }
        else if let Some(v) = w.strip_prefix(b"offset=") { let v = num(v); self.offset = v; self.wanted = true; }
        else if let Some(v) = w.strip_prefix(b"sizelimit=") { let v = num(v); self.sizelimit = v; self.wanted = true; }
        else { return false; }
        true
    }
}

/// A loop device with a file. It lets go of the file with the last use: keep this until mount(2) is done, the mount counts then.
pub struct Attached { fd: i32, /** NUL-terminated */ pub dev: [u8; 32], /** the file or the device can only be read */ pub ro: bool }
impl Drop for Attached { fn drop(&mut self) { unsafe { close(self.fd); } } }

/// Give the file `path` (NUL-terminated) a loop device. Err: the errno.
pub unsafe fn attach(path: *const u8, o: &LoopOpts, want_ro: bool) -> Result<Attached, i32> {
    let mut ro = want_ro;
    let mut file = if ro { -1 } else { open(path, O_RDWR | O_CLOEXEC, 0) };
    // As mount(8): a file that can only be read is mounted read-only.
    if file < 0 {
        if !ro && !matches!(get_errno(), 13 | 30) { return Err(get_errno()); }
        ro = true;
        file = open(path, O_RDONLY | O_CLOEXEC, 0);
        if file < 0 { return Err(get_errno()); }
    }
    let r = alone().and_then(|_turn| match in_use(file, o, ro)? { Some(a) => Ok(a), None => bind(file, o, ro) });
    close(file);
    r
}

/// The loop device that the options `p` ask for, on the file `source`: mount its `dev` instead and keep it open until mount(2) is
/// done; it goes away with the last use. None: no such options. A file that can only be read makes the mount read-only, and is
/// EROFS when `rw` was asked for by name. EINVAL: a number that is none.
pub unsafe fn for_mount(source: *const u8, p: &mut mntopts::Parsed) -> Result<Option<Attached>, i32> {
    if p.loopdev.is_empty() { return Ok(None); }
    let words = p.loopdev;
    let mut o = LoopOpts::default();
    for w in mntopts::words(words.bytes()) { o.take(w); }
    if o.bad { return Err(EINVAL); }
    let a = attach(source, &o, p.flags & mntopts::ms::RDONLY != 0)?;
    if a.ro && p.flags & mntopts::ms::RDONLY == 0 {
        if p.rw { return Err(EROFS); }
        p.flags |= mntopts::ms::RDONLY;
    }
    Ok(Some(a))
}

struct Turn(i32);
impl Drop for Turn { fn drop(&mut self) { if self.0 >= 0 { unsafe { close(self.0); } } } }

/// One at a time, or two of us find the file free and give it a device each. Without a writable /run (early at boot) nobody
/// else is there.
unsafe fn alone() -> Result<Turn, i32> {
    let t = Turn(open(b"/run/mount-loop.lock\0".as_ptr(), O_RDWR | O_CREAT | O_CLOEXEC, 0o600));
    if t.0 < 0 { return match get_errno() { ENOENT | EROFS => Ok(t), e => Err(e) }; }
    while flock(t.0, LOCK_EX) != 0 { let e = get_errno(); if e != EINTR { return Err(e); } }
    Ok(t)
}

/// `/dev/loop<n>`, NUL-terminated.
fn node(n: i32) -> [u8; 32] {
    let mut dev = [0u8; 32];
    dev[..9].copy_from_slice(b"/dev/loop");
    let (mut at, mut div) = (9, 1);
    while n / div >= 10 { div *= 10; }
    while div > 0 { dev[at] = b'0' + (n / div % 10) as u8; at += 1; div /= 10; }
    dev
}

/// The device that shows this part of the file already. Two devices on the same bytes would be two file systems that write one
/// volume, so another part that overlaps, or another device than the one asked for, is EBUSY, as with mount(8).
unsafe fn in_use(file: i32, o: &LoopOpts, ro: bool) -> Result<Option<Attached>, i32> {
    let mut st = [0u64; 20]; // struct stat starts with st_dev and st_ino
    let r = syscall2(nr::FSTAT, file as usize, st.as_mut_ptr() as usize);
    if r < 0 { return Err(-r as i32); }
    let end = |off: u64, limit: u64| if limit == 0 { u64::MAX } else { off.saturating_add(limit) };
    for n in 0..MAX_LOOPS {
        let dev = node(n);
        // Open, the device keeps its file. Read-only does for that, and a read-only device can be opened, too.
        let fd = open(dev.as_ptr(), O_RDONLY | O_CLOEXEC, 0);
        if fd < 0 { match get_errno() { ENOENT | ENXIO | ENODEV => continue, e => return Err(e) } }
        let mut a = Attached { fd, dev, ro };
        let mut i = [0u64; 29]; // struct loop_info64: lo_device, lo_inode, lo_rdevice, lo_offset, lo_sizelimit, ..., lo_flags at byte 52
        if ioctl(fd, LOOP_GET_STATUS64, i.as_mut_ptr() as usize) != 0 {
            match get_errno() { ENXIO | ENODEV => continue, e => return Err(e) } // ENXIO: it has no file
        }
        if i[..2] != st[..2] { continue; }
        if (i[3], i[4]) == (o.offset, o.sizelimit) {
            let len = dev.iter().position(|&c| c == 0).unwrap_or(dev.len());
            if !o.dev.is_empty() && o.dev != &dev[..len] { return Err(EBUSY); }
            a.ro |= (i[6] >> 32) as u32 & LO_FLAGS_READ_ONLY != 0;
            return Ok(Some(a));
        }
        if i[3] < end(o.offset, o.sizelimit) && o.offset < end(i[3], i[4]) { return Err(EBUSY); }
    }
    Ok(None)
}

unsafe fn bind(file: i32, o: &LoopOpts, ro: bool) -> Result<Attached, i32> {
    // Somebody else may take the free device first: ask for the next one.
    for _ in 0..64 {
        let mut dev = [0u8; 32];
        if o.dev.is_empty() {
            let c = open(b"/dev/loop-control\0".as_ptr(), O_RDWR | O_CLOEXEC, 0);
            if c < 0 { return Err(get_errno()); }
            let n = ioctl(c, LOOP_CTL_GET_FREE, 0);
            let e = get_errno();
            close(c);
            if n < 0 { return Err(e); }
            dev = node(n);
        } else {
            if o.dev.len() >= dev.len() { return Err(36); }
            dev[..o.dev.len()].copy_from_slice(o.dev);
        }
        let fd = open(dev.as_ptr(), if ro { O_RDONLY } else { O_RDWR } | O_CLOEXEC, 0);
        if fd < 0 { return Err(get_errno()); }
        let a = Attached { fd, dev, ro };
        // struct loop_config { u32 fd; u32 block_size; struct loop_info64 info; u64 reserved[8]; }
        let mut c = [0u64; 38];
        c[0] = file as u32 as u64;
        c[1 + 3] = o.offset;
        c[1 + 4] = o.sizelimit;
        c[1 + 6] = ((LO_FLAGS_AUTOCLEAR | if ro { LO_FLAGS_READ_ONLY } else { 0 }) as u64) << 32; // lo_flags is at byte 52
        if ioctl(fd, LOOP_CONFIGURE, c.as_ptr() as usize) == 0 { return Ok(a); }
        let e = get_errno();
        drop(a);
        if e != EBUSY || !o.dev.is_empty() { return Err(e); }
    }
    Err(EBUSY)
}
