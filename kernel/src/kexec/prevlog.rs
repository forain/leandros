//! The old kernel's final kexec log, handed to the next kernel.
//!
//! Everything `reboot(KEXEC)` prints after the kernel log's final flush
//! (xHCI halt, driver hooks, the per-function device resets, the CPU stop)
//! used to reach the serial port only; a machine without one (the laptop)
//! lost it. Now, from the start of `kernel_kexec` until just before the
//! purgatory jump, every kernel console line is also copied into a 16 KiB
//! buffer that `kexec_file_load` allocated with the image (outside every
//! destination range, so neither the copy nor the new kernel's image
//! overwrites it).
//!
//! Hand-over: its `(phys, size)` goes in the boot info built at load time,
//! a private multiboot2 tag on x86_64 and `/chosen/leandros,kexec-prevlog`
//! on aarch64 (`boot::kexec_prevlog`). Neither touches the command line, so
//! nothing accumulates across generations or under `--reuse-cmdline`. The
//! range stays plain RAM in the map: the next kernel keeps it out of its
//! allocator ([`reserve_early`], before `mm` starts), prints it as
//! `[prevkexec] ...` lines once memory is up ([`replay`]) and frees it.
//!
//! Buffer layout: magic u64, text length u32, capacity u32, then the text.
//!
//! The same buffer at a fixed address ([`reset_area`], Linux's ramoops) keeps
//! the last lines of a restart. They come after the kernel log's final flush:
//! the device hooks that stop the disk's own DMA cannot be logged to that disk.
//! A reset leaves the RAM as it is, so the next LeandrOS boot prints them as
//! `[prevreset] ...`. Every line is written back to RAM at once, so a restart
//! that hangs until the watchdog ends it shows how far it came. A power cut, or
//! another system booted in between, loses them.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Buffer size (an order-2 buddy block).
pub const SIZE: usize = 16 * 1024;
pub const ORDER: usize = 2;
const MAGIC: u64 = u64::from_le_bytes(*b"LOSPRVLG");
const HDR: usize = 16;
const CAP: usize = SIZE - HDR;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static VA: AtomicUsize = AtomicUsize::new(0);
static POS: AtomicUsize = AtomicUsize::new(0);

// ── the old kernel ──────────────────────────────────────────────────────────

/// Start capturing into the buffer at `phys` (0 = no buffer).
pub fn start(phys: u64) {
    if phys == 0 { return; }
    let va = mm::phys_to_virt(phys as usize);
    unsafe {
        core::ptr::write_volatile(va as *mut u64, MAGIC);
        core::ptr::write_volatile((va + 8) as *mut u32, 0);
        core::ptr::write_volatile((va + 12) as *mut u32, CAP as u32);
    }
    POS.store(0, Ordering::Relaxed);
    VA.store(va, Ordering::Release);
    ACTIVE.store(true, Ordering::Release);
}

/// Lines go to the reset area: write each back to RAM (nothing cleans it later).
static TO_RAM: AtomicBool = AtomicBool::new(false);
/// The reset area this boot has reserved; 0 = none.
static RESET_PHYS: AtomicU64 = AtomicU64::new(0);

/// `ramlog=<phys>` moves the reset area, `0` turns it off. Default: Pi 5 only,
/// where the Raspberry Pi kernel's own ramoops overlay puts it; on other
/// machines nobody promises that the firmware leaves an address alone.
fn reset_area() -> u64 {
    crate::cmdline_knob("ramlog").and_then(crate::parse_num)
        .unwrap_or(if cfg!(feature = "rpi5") { 0x0b00_0000 } else { 0 })
}

/// A restart, power-off or halt begins: capture into the reset area.
pub fn start_reset() {
    let p = RESET_PHYS.load(Ordering::Acquire);
    if p == 0 { return; }
    TO_RAM.store(true, Ordering::Relaxed);
    start(p);
    clean(mm::phys_to_virt(p as usize), HDR);
}

/// Write `[va, va + n)` back to RAM. x86 keeps its caches coherent up to the
/// reset of a virtual machine; there this does nothing.
fn clean(va: usize, n: usize) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let mut p = va & !63;
        while p < va + n {
            core::arch::asm!("dc cvac, {}", in(reg) p, options(nostack));
            p += 64;
        }
        core::arch::asm!("dsb sy", options(nostack));
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = (va, n);
}

/// Stop without handing anything over (the kexec failed before shutdown).
pub fn cancel() { ACTIVE.store(false, Ordering::Release); }

/// Copy console bytes while capturing. Lock-free (any CPU, any context);
/// bytes past the capacity are dropped.
#[inline]
pub fn tee(b: &[u8]) {
    if !ACTIVE.load(Ordering::Relaxed) || b.is_empty() { return; }
    let va = VA.load(Ordering::Acquire);
    let p = POS.fetch_add(b.len(), Ordering::Relaxed);
    if p >= CAP { return; }
    let n = b.len().min(CAP - p);
    unsafe {
        core::ptr::copy_nonoverlapping(b.as_ptr(), (va + HDR + p) as *mut u8, n);
        // Another CPU may have written a later piece already: the length only grows.
        (*((va + 8) as *const AtomicU32)).fetch_max((p + n) as u32, Ordering::Relaxed);
    }
    if TO_RAM.load(Ordering::Relaxed) {
        clean(va + HDR + p, n);
        clean(va, HDR);
    }
}

/// Last thing before the purgatory jump (one CPU left): stop, write the
/// final length and (aarch64) clean the buffer to the point of coherency so
/// the next kernel reads it whatever the caches did in between.
pub fn seal() {
    if !ACTIVE.swap(false, Ordering::AcqRel) { return; }
    let va = VA.load(Ordering::Acquire);
    let len = POS.load(Ordering::Relaxed).min(CAP);
    unsafe { core::ptr::write_volatile((va + 8) as *mut u32, len as u32); }
    clean(va, SIZE);
}

// ── the new kernel ──────────────────────────────────────────────────────────

/// The range kept out of the allocator by [`reserve_early`] (start, end).
static HELD: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// The range lies in RAM this kernel manages, so it can be freed.
static FREEABLE: AtomicBool = AtomicBool::new(false);

/// Before `mm::init_with_map`: keep the previous kernel's buffer out of the
/// buddy allocator. Only a page-aligned range of plausible size that lies
/// wholly inside one Available region is accepted (anything else would be
/// unmapped or not ours to free).
/// Is `[s, e)` covered by the union of Available regions (adjacent regions
/// count as one)? Walks forward from `s` through regions that touch.
pub(super) fn in_available_union(bi: &boot::BootInfo, s: u64, e: u64) -> bool {
    let mut cur = s;
    while cur < e {
        match bi.memory_regions().iter().find(|r| r.kind == boot::MemoryType::Available
            && cur >= r.base && cur < r.base + r.length) {
            Some(r) => cur = r.base + r.length,
            None => return false,
        }
    }
    true
}

pub fn reserve_early(bi: &boot::BootInfo) {
    let r = reset_area();
    if r != 0 {
        if r & 0xfff == 0 && r.checked_add(SIZE as u64).map_or(false, |e| in_available_union(bi, r, e)) {
            mm::buddy::reserve_range(r as usize, r as usize + SIZE);
            RESET_PHYS.store(r, Ordering::Release);
        } else {
            crate::serial_print_str("[early] ramlog: not page-aligned usable RAM, off\n");
        }
    }
    let Some((p, s)) = boot::kexec_prevlog() else { return };
    let ok = p & 0xfff == 0 && s >= 4096 && s <= 64 * 1024 && s & 0xfff == 0
        && in_available_union(bi, p, p + s);
    crate::serial_print_str("[early] kexec prevlog: ");
    crate::serial_print_hex(p as usize);
    crate::serial_print_str(", ");
    crate::serial_print_hex(s as usize);
    if !ok {
        crate::serial_print_str(" B: not in usable RAM, ignored\n");
        for r in bi.memory_regions().iter().filter(|r| r.base < p + s && p < r.base + r.length) {
            crate::serial_print_str(&alloc::format!("[early]   overlapping map entry {:#x}-{:#x} kind {}\n",
                r.base, r.base + r.length, r.kind as u32));
        }
        return;
    }
    crate::serial_print_str(" B reserved until read\n");
    mm::buddy::reserve_range(p as usize, (p + s) as usize);
    HELD[0].store(p, Ordering::Relaxed);
    HELD[1].store(p + s, Ordering::Relaxed);
    FREEABLE.store(true, Ordering::Relaxed);
}

/// Print the text in the `size`-byte buffer at `va`; false without the magic.
fn print_buffer(tag: &str, va: usize, size: usize, what: &str) -> bool {
    let magic = unsafe { core::ptr::read_volatile(va as *const u64) };
    let len = unsafe { core::ptr::read_volatile((va + 8) as *const u32) } as usize;
    if magic != MAGIC { return false; }
    let len = len.min(size - HDR);
    let text = unsafe { core::slice::from_raw_parts((va + HDR) as *const u8, len) };
    let lines = text.split(|&b| b == b'\n').filter(|l| !l.is_empty()).count();
    print_line(tag, alloc::format!("{} bytes, {} lines from the previous kernel's {}:", len, lines, what).as_bytes());
    for l in text.split(|&b| b == b'\n') {
        if !l.is_empty() { print_line(tag, l); }
    }
    print_line(tag, b"end");
    true
}

/// After `mm` is up: print the previous kernel's lines as `[prevkexec] ...`
/// or `[prevreset] ...` (console + kernel log, so they reach the persistent
/// log). The kexec buffer then goes to the allocator, the reset area stays.
pub fn replay() {
    let r = RESET_PHYS.load(Ordering::Acquire);
    if r != 0 {
        let va = mm::phys_to_virt(r as usize);
        // After a kexec there was no reset: what is there is older than the last boot.
        if boot::kexec_prevlog().is_none() { print_buffer("[prevreset] ", va, SIZE, "restart"); }
        // Once only: a later reset that writes nothing (panic, watchdog) must not show it again.
        unsafe { core::ptr::write_volatile(va as *mut u64, 0); }
        clean(va, HDR);
    }
    if !FREEABLE.swap(false, Ordering::AcqRel) { return; }
    let (s, e) = (HELD[0].load(Ordering::Relaxed) as usize, HELD[1].load(Ordering::Relaxed) as usize);
    if !print_buffer("[prevkexec] ", mm::phys_to_virt(s), e - s, "kexec") {
        crate::serial_print_str("[prevkexec] no log in the handed-over buffer (bad magic)\n");
    }
    let pages = mm::buddy::release_reserved(s, e);
    crate::serial_print_str(&alloc::format!("[prevkexec] buffer {:#x}-{:#x} freed ({} pages)\n", s, e, pages));
}

/// One line after the 12-byte `tag`, non-printable bytes as `?`, split at 200 bytes.
fn print_line(tag: &str, l: &[u8]) {
    for chunk in l.chunks(200) {
        let mut b = [0u8; 200 + 13];
        b[..12].copy_from_slice(tag.as_bytes());
        let mut n = 12;
        for &c in chunk {
            b[n] = if c == b'\t' || (0x20..0x7f).contains(&c) { c } else { b'?' };
            n += 1;
        }
        b[n] = b'\n';
        n += 1;
        if let Ok(s) = core::str::from_utf8(&b[..n]) { crate::serial_print_str(s); }
    }
}
