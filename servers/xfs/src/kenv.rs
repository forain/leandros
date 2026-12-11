//! `kenv`: the kernel services the xfs server uses, and the only file of this crate that names a
//! kernel crate (`drivers`, `mm`, `vfs-server`). Everything else (`lib.rs`, `fsimpl.rs`) sees the
//! kernel through these few functions, so the same sources can be built as a loadable module over a
//! `kmod-kapi` implementation of this same set (orch/designs/fskmod.md, lane xfsmod).
//!
//! No block write, flush or discard function is reachable from here (`tests/xfs/fence-test.sh`).

#[cfg(feature = "kernel")]
mod imp {
    /// Read `buf.len()` bytes at byte offset `byte` of block device `dev` (a registry index). False on I/O error.
    #[inline]
    pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool { drivers::blkdev::raw_read(dev, byte, buf) }

    /// Does block device `dev` hold an XFS volume (superblock magic)?
    #[inline]
    pub fn blk_has_xfs(dev: usize) -> bool { drivers::blkdev::has_xfs(dev) }

    /// Free physical memory in bytes (sizes the log-replay budget).
    #[inline]
    pub fn free_bytes() -> usize { mm::buddy::free_pages().saturating_mul(4096) }

    /// `dev_t` of a character/block special file (Linux encoding).
    #[inline]
    pub fn makedev(major: u32, minor: u32) -> u64 { vfs_server::makedev(major, minor) }

    /// Console log line (no newline added).
    pub fn log(s: &str) { for b in s.bytes() { unsafe { arch_serial_putc(b); } } }
    /// Decimal number on the console log.
    pub fn log_dec(mut v: u64) {
        let mut b = [0u8; 20];
        let mut i = b.len();
        if v == 0 { i -= 1; b[i] = b'0'; }
        while v > 0 { i -= 1; b[i] = b'0' + (v % 10) as u8; v /= 10; }
        for &c in &b[i..] { unsafe { arch_serial_putc(c); } }
    }
    extern "C" { fn arch_serial_putc(c: u8); }
}
#[cfg(feature = "kernel")]
pub use imp::*;

#[cfg(all(feature = "module", not(feature = "kernel")))]
mod imp {
    /// Read `buf.len()` bytes at byte offset `byte` of block device `dev` (a registry index). False on I/O error.
    #[inline]
    pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool {
        if buf.is_empty() { return true; }
        unsafe { kmod_fs::abi::sys_fs::kapi_blk_raw_read(dev as u64, byte, buf.as_mut_ptr(), buf.len()) == 0 }
    }

    /// Does block device `dev` hold an XFS volume (superblock magic)?
    pub fn blk_has_xfs(dev: usize) -> bool {
        let mut b = [0u8; 512];
        blk_read(dev, 0, &mut b) && &b[0..4] == b"XFSB"
    }

    /// Free physical memory in bytes (sizes the log-replay budget).
    #[inline]
    pub fn free_bytes() -> usize { unsafe { kmod_fs::abi::sys_fs::kapi_free_bytes() as usize } }

    /// `dev_t` of a character/block special file (Linux encoding, as `vfs_server::makedev`).
    #[inline]
    pub fn makedev(major: u32, minor: u32) -> u64 {
        let (ma, mi) = (major as u64, minor as u64);
        ((ma & 0xfff) << 8) | (mi & 0xff) | ((mi & !0xff) << 12)
    }

    static LINE: spin::Mutex<alloc::string::String> = spin::Mutex::new(alloc::string::String::new());

    /// Console log text; the module log is line based, so the text is held until a newline.
    pub fn log(s: &str) {
        let mut l = LINE.lock();
        for c in s.chars() {
            if c == '\n' { kmod_rt::kinfo!("{}", l.as_str()); l.clear(); } else { l.push(c); }
        }
    }
    /// Decimal number on the console log.
    pub fn log_dec(v: u64) { LINE.lock().push_str(&alloc::format!("{}", v)); }
}
#[cfg(all(feature = "module", not(feature = "kernel")))]
pub use imp::*;
