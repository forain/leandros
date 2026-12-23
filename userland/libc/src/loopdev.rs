//! `mount -o loop[=/dev/loopN][,offset=N][,sizelimit=N]`: give a file a loop device, as mount(8) does.

use crate::{close, get_errno, ioctl, open, O_CLOEXEC, O_RDONLY, O_RDWR};

const LOOP_CONFIGURE: usize = 0x4C0A;
const LOOP_CTL_GET_FREE: usize = 0x4C82;
const LO_FLAGS_READ_ONLY: u32 = 1;
const LO_FLAGS_AUTOCLEAR: u32 = 4;
const EBUSY: i32 = 16;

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
    let r = bind(file, o, ro);
    close(file);
    r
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
            dev[..9].copy_from_slice(b"/dev/loop");
            let (mut at, mut div) = (9, 1);
            while n / div >= 10 { div *= 10; }
            while div > 0 { dev[at] = b'0' + (n / div % 10) as u8; at += 1; div /= 10; }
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
