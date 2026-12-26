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
//!
//! `klog.keep=1` puts something better at that address: the last 32 KiB of the kernel log itself ([`save`], record format in
//! `keptlog.rs`), after a panic too. The next boot reads it once ([`take_kept`]), wipes the RAM and shows the text in
//! `/proc/klog_prev`, for root; `klogpersist` makes `/var/log/klog.persist.reset` of it.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use crate::keptlog::{self, Kind};
use crate::klog;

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
    KEEP_LINES.store(false, Ordering::Relaxed);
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
fn reset_area() -> u64 { ramlog().unwrap_or(if cfg!(feature = "rpi5") { 0x0b00_0000 } else { 0 }) }

fn ramlog() -> Option<u64> { crate::cmdline_knob("ramlog").and_then(crate::parse_num) }

/// Where `klog.keep=1` puts its area without `ramlog=`: the first of these that is free. The best one comes first, so that a
/// boot by the firmware and one by kexec, which see different maps, normally take the same. All lie clear of the images; the
/// first ones also have room below them for the initrd of a direct boot or a kexec (from 0x1000_0000, aarch64 0x4800_0000).
/// The last aarch64 one is for machines with little RAM: a UEFI firmware may keep the first 128 MiB to itself.
const KEEP_AT: &[u64] = if cfg!(feature = "rpi5") { &[0x0b00_0000] }
    else if cfg!(target_arch = "x86_64") { &[0x0b00_0000, 0x3000_0000] }
    else { &[0x6000_0000, 0x5800_0000, 0x4700_0000] };

/// `klog.keep=1`.
fn keep_on() -> bool { crate::cmdline_knob("klog.keep") == Some("1") }

/// A restart, power-off or halt begins: capture into the reset area.
pub fn start_reset() {
    if keeping() {
        KEEP_LINES.store(true, Ordering::Relaxed);
        ACTIVE.store(true, Ordering::Release);
        return;
    }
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
/// bytes past the capacity are dropped. True: [`save`] once these bytes are in the kernel log.
#[inline]
pub fn tee(b: &[u8]) -> bool {
    if !ACTIVE.load(Ordering::Relaxed) || b.is_empty() { return false; }
    if KEEP_LINES.load(Ordering::Relaxed) { return b.contains(&b'\n'); }
    let va = VA.load(Ordering::Acquire);
    let p = POS.fetch_add(b.len(), Ordering::Relaxed);
    if p >= CAP { return false; }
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
    false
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

// ── klog.keep=1 ─────────────────────────────────────────────────────────────

/// The areas this boot has reserved, not read yet; 0 = none. Every free one of [`KEEP_AT`], in that order: the boot before may
/// have had another choice. The first is ours, the others go to the allocator once they were read.
static KEPT_PHYS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
const _: () = assert!(KEEP_AT.len() <= KEPT_PHYS.len());
/// The area once it was read and wiped: from here on it is ours to write.
static KEPT_VA: AtomicUsize = AtomicUsize::new(0);
static KEPT_SEQ: AtomicU32 = AtomicU32::new(0);
/// A shutdown saves after every line ([`tee`]).
static KEEP_LINES: AtomicBool = AtomicBool::new(false);
/// What the boot before left, behind a line about it.
static KEPT_TEXT: spin::Once<alloc::vec::Vec<u8>> = spin::Once::new();

pub fn keeping() -> bool { KEPT_VA.load(Ordering::Acquire) != 0 }

/// The end of the kernel log goes into the area's older slot and from the caches to RAM. No lock, no allocation, any context.
/// Does nothing without `klog.keep=1`.
pub fn save(kind: Kind) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    static PANIC: AtomicBool = AtomicBool::new(false);
    static PANIC_BUSY: AtomicBool = AtomicBool::new(false);
    let va = KEPT_VA.load(Ordering::Acquire);
    if va == 0 { return; }
    // Two at a time would write into one slot in the end. A panic does not wait for a CPU that was stopped in here; it leaves
    // only when this is what faulted.
    let busy = if kind == Kind::Panic {
        PANIC.store(true, Ordering::SeqCst);
        &PANIC_BUSY
    } else {
        if PANIC.load(Ordering::SeqCst) { return; }
        &BUSY
    };
    if busy.swap(true, Ordering::AcqRel) { return; }
    let seq = KEPT_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    // SAFETY: the area is reserved, mapped and used by nothing else.
    let slot = unsafe {
        core::slice::from_raw_parts_mut((va + (seq as usize & 1) * keptlog::SLOT) as *mut u8, keptlog::SLOT)
    };
    let at = slot.as_ptr() as usize;
    keptlog::open(slot);
    to_ram(at, keptlog::HDR);
    // `head`, not `stable_head`: a CPU that was stopped inside a write must not hide what came after it.
    let head = klog::head();
    let n = head.min(keptlog::CAP);
    klog::copy_at(head - n, &mut slot[keptlog::HDR..keptlog::HDR + n]);
    keptlog::seal(slot, seq, kind, n, klog::crc_update);
    to_ram(at, keptlog::HDR + n);
    busy.store(false, Ordering::Release);
}

/// [`clean`], on x86 too: a real reset there may drop what is only in the caches.
fn to_ram(va: usize, n: usize) {
    clean(va, n);
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let mut p = va & !63;
        while p < va + n {
            core::arch::asm!("clflush [{}]", in(reg) p, options(nostack, preserves_flags));
            p += 64;
        }
        core::arch::asm!("mfence", options(nostack, preserves_flags));
    }
}

/// `/proc/klog_prev`.
pub fn kept_text(f: &mut dyn FnMut(&[u8]) -> bool) -> bool { KEPT_TEXT.get().map_or(true, |t| f(t)) }

/// Once memory is up: what did the boot before leave? Its text goes to [`KEPT_TEXT`], the end of it to the console and the log.
/// Then the areas are wiped, whatever was in them.
fn take_kept() {
    /// So much of it is printed: the report of a panic.
    const SHOWN: usize = 4096;
    let areas = || KEPT_PHYS.iter().map(|p| p.load(Ordering::Acquire)).filter(|&p| p != 0);
    let Some(ours) = areas().next() else { return };
    // SAFETY: reserved for us before the allocator started, and in the map as RAM.
    let area = |phys: u64| unsafe {
        core::slice::from_raw_parts_mut(mm::phys_to_virt(phys as usize) as *mut u8, keptlog::AREA)
    };
    let mut v = alloc::vec::Vec::new();
    // Every boot wipes all it can reach, so two areas with a record are rare; nothing tells which is younger.
    match areas().find_map(|p| keptlog::newest(area(p), klog::crc_update).map(|r| (p, r))) {
        Some((at, r)) => {
            if at != ours {
                crate::serial_print_str(&alloc::format!("[klog.keep] the boot before wrote to {:#x}, this one takes {:#x}\n", at, ours));
            }
            // A full record begins inside a line.
            let from = if r.text.len() < keptlog::CAP { 0 } else { r.text.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1) };
            let text = &r.text[from..];
            let head = alloc::format!("[klog.keep] {}, record {}: the last {} bytes of the kernel log before the reset\n",
                if r.kind == Kind::Panic { "panic" } else { "shutdown" }, r.seq, text.len());
            crate::serial_print_str("[prevreset] ");
            crate::serial_print_str(&head);
            let tail = &text[text.len().saturating_sub(SHOWN)..];
            for l in tail.split(|&b| b == b'\n') { if !l.is_empty() { print_line("[prevreset] ", l); } }
            print_line("[prevreset] ", b"end");
            if v.try_reserve_exact(head.len() + text.len()).is_ok() {
                v.extend_from_slice(head.as_bytes());
                v.extend(text.iter().map(|&b| keptlog::printable(b)));
            }
        }
        None => crate::serial_print_str("[prevreset] [klog.keep] no record\n"),
    }
    for p in areas() {
        let a = area(p);
        a.fill(0);
        to_ram(a.as_ptr() as usize, keptlog::AREA);
        if p != ours { mm::buddy::release_reserved(p as usize, p as usize + keptlog::AREA); }
    }
    KEPT_TEXT.call_once(|| v);
    KEPT_VA.store(mm::phys_to_virt(ours as usize), Ordering::Release);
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

/// Before the allocator: may `klog.keep=1` have its area at `r`? If not, say why.
fn keep_free(bi: &boot::BootInfo, r: u64) -> bool {
    use crate::{serial_print_hex as hex, serial_print_str as put};
    let size = keptlog::AREA as u64;
    let refused = || { put("[early] klog.keep: "); hex(r as usize); put(" refused: "); };
    let Some(e) = r.checked_add(size).filter(|_| r & 0xfff == 0) else {
        refused();
        put("not page-aligned, or past the end of memory\n");
        return false;
    };
    if !in_available_union(bi, r, e) {
        refused();
        // Limine's own types say more than the kernel's: 5 = boot loader or firmware boot services, 6 = kernel and modules.
        let raw = boot::limine::raw_regions().iter().map(|m| (m.base, m.length, m.raw_type, m.raw_type == 0));
        let map = bi.memory_regions().iter().map(|m| (m.base, m.length, m.kind as u32, m.kind == boot::MemoryType::Available));
        let there = |m: &(u64, u64, u32, bool)| !m.3 && m.0 < e && r < m.0.saturating_add(m.1);
        match raw.map(|m| (m, "Limine")).find(|m| there(&m.0)).or_else(|| map.map(|m| (m, "kernel")).find(|m| there(&m.0))) {
            Some((m, whose)) => {
                put("in the memory map "); hex(m.0 as usize); put(" +"); hex(m.1 as usize);
                put(" is not free, "); put(whose); put(" type "); hex(m.2 as usize); put("\n");
            }
            None => put("no RAM there\n"),
        }
        return false;
    }
    // The map alone does not say it: a direct boot reserves its image, device tree and initrd with the allocator only.
    if mm::buddy::overlaps_reserved(r as usize, size as usize) {
        refused();
        put("an image, device tree, initrd or other boot reservation is there\n");
        return false;
    }
    // Reserved only after this. We would wipe it before it is read.
    if boot::kexec_prevlog().map_or(false, |(p, s)| p < e && r < p.saturating_add(s)) {
        refused();
        put("the last log of the kernel before a kexec is there\n");
        return false;
    }
    true
}

pub fn reserve_early(bi: &boot::BootInfo) {
    let r = reset_area();
    if keep_on() {
        let one = [r];
        // An explicit address is the only one, and `ramlog=0` is off.
        let list = match ramlog() { Some(0) => &[][..], Some(_) => &one[..], None => KEEP_AT };
        let mut n = 0;
        for &p in list {
            if !keep_free(bi, p) { continue; }
            mm::buddy::reserve_range(p as usize, p as usize + keptlog::AREA);
            KEPT_PHYS[n].store(p, Ordering::Release);
            if n == 0 {
                crate::serial_print_str("[early] klog.keep: area at ");
                crate::serial_print_hex(p as usize);
                crate::serial_print_str("\n");
            }
            n += 1;
        }
        if n == 0 { crate::serial_print_str("[early] klog.keep: no area, off\n"); }
    } else if r != 0 {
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
    take_kept();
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
