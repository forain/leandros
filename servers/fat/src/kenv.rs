//! `kenv`: the kernel services the fat server uses, and the only file of this crate that names a kernel crate
//! (`drivers`, `mm`). Everything else sees the kernel through these few functions, so the same sources build as the
//! loadable module `modules/fat` over a `kmod-kapi` implementation of the same set. There is no write, flush or discard
//! call here on purpose: the server cannot change the device.

#[cfg(feature = "kernel")]
mod imp {
    /// Read `buf.len()` bytes at byte offset `byte` of block device `dev` (a registry index; sector multiples). False on I/O error.
    #[inline]
    pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool { drivers::blkdev::raw_read(dev, byte, buf) }
    /// (logical sector size, length in bytes) of block device `dev`.
    #[inline]
    pub fn blk_geometry(dev: usize) -> Option<(u32, u64)> { drivers::blkdev::raw_geometry(dev) }
    /// Free physical memory in bytes.
    #[inline]
    pub fn free_bytes() -> usize { mm::buddy::free_pages().saturating_mul(4096) }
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
    use kmod_fs::abi::KBlkInfo;
    /// Read `buf.len()` bytes at byte offset `byte` of block device `dev` (a registry index; sector multiples). False on I/O error.
    #[inline]
    pub fn blk_read(dev: usize, byte: u64, buf: &mut [u8]) -> bool {
        if buf.is_empty() { return true; }
        unsafe { kmod_fs::abi::sys_fs::kapi_blk_raw_read(dev as u64, byte, buf.as_mut_ptr(), buf.len()) == 0 }
    }
    /// (logical sector size, length in bytes) of block device `dev`.
    pub fn blk_geometry(dev: usize) -> Option<(u32, u64)> {
        let mut i = KBlkInfo::default();
        if unsafe { kmod_fs::abi::sys_fs::kapi_blk_info(dev as u64, &mut i) } != 0 { return None; }
        Some((i.sector_size, i.bytes))
    }
    /// Free physical memory in bytes.
    #[inline]
    pub fn free_bytes() -> usize { unsafe { kmod_fs::abi::sys_fs::kapi_free_bytes() as usize } }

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
