//! Every broadcast TLB invalidation of the kernel goes through here (boot/memmap-tests refuses a `tlbi ...is` elsewhere).
//!
//! On the cores of `boot::tlbi_errata` the `dsb ish` after a broadcast TLBI may complete too early: an access of another
//! CPU through the old translation can still be under way. One more TLBI + DSB after the first closes that, whatever
//! address it names (Linux `ARM64_WORKAROUND_REPEAT_TLBI_SYNC`, `__repeat_tlbi_sync`): once per flush, not per page.
//! A CPU's own (non-IS) invalidations are not concerned.
//!
//! The switch is off until `init`; before that only the boot CPU runs. A single affected CPU turns it on for all.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};

/// [`STATE`]: one TLBI + DSB is enough.
pub const OFF: u8 = 0;
/// [`STATE`]: a second one follows.
pub const ON: u8 = 1;
/// [`STATE`]: as `ON`, and [`repeats`] counts them (`ktest=tlbirepeat`).
pub const ON_COUNT: u8 = 2;

static STATE: AtomicU8 = AtomicU8::new(OFF);
/// `a64.tlbirepeat=` on the command line: 0 not given, 1 off, 2 on.
static OPTION: AtomicU8 = AtomicU8::new(0);
static REPEATS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn midr() -> u64 {
    let m: u64;
    unsafe { asm!("mrs {}, midr_el1", out(reg) m, options(nomem, nostack, preserves_flags)); }
    m
}

/// Boot CPU, before any other runs: the option, else this CPU's MIDR.
pub fn init(cmdline: Option<&str>) {
    let opt = cmdline.and_then(|c| c.split_ascii_whitespace().find_map(|t| t.strip_prefix("a64.tlbirepeat=")));
    match opt {
        Some("0") => { OPTION.store(1, Relaxed); }
        Some("1") => { OPTION.store(2, Relaxed); STATE.store(ON, Relaxed); }
        _ => { detect(); }
    }
}

/// Turn the repeat on if this CPU needs it. True if that changed the state.
fn detect() -> bool {
    boot::tlbi_errata::repeat_tlbi(midr()).is_some() && STATE.compare_exchange(OFF, ON, Relaxed, Relaxed).is_ok()
}

/// A secondary CPU, before it counts as online: it may be of another kind than the boot CPU.
pub fn init_ap() {
    if OPTION.load(Relaxed) == 0 && detect() { report(); }
}

/// Boot line.
pub fn report() {
    use crate::uart::{print_hex, serial_print_str as p};
    let (m, opt) = (midr(), OPTION.load(Relaxed));
    let erratum = boot::tlbi_errata::repeat_tlbi(m);
    p(if active() { "[tlbi] repeat on" } else { "[tlbi] repeat off" });
    if opt != 0 { p(" (a64.tlbirepeat)"); }
    p(": MIDR 0x");
    print_hex(m as usize);
    match erratum {
        Some(e) => { p(" has erratum "); p(e); p("\n"); }
        None => p(" not affected\n"),
    }
}

/// Is the second TLBI + DSB on?
pub fn active() -> bool { STATE.load(Relaxed) != OFF }

/// `ktest=tlbirepeat`: set the state, returns the one before.
pub fn test_set(state: u8) -> u8 { STATE.swap(state, Relaxed) }

/// Second TLBI + DSB pairs issued in state [`ON_COUNT`].
pub fn repeats() -> u64 { REPEATS.load(Relaxed) }

#[cold]
#[inline(never)]
unsafe fn repeat(state: u8) {
    asm!("tlbi vale1is, xzr", "dsb ish", options(nostack, preserves_flags));
    if state == ON_COUNT { REPEATS.fetch_add(1, Relaxed); }
}

#[cold]
#[inline(never)]
unsafe fn repeat_el2(state: u8) {
    asm!("tlbi vale2is, xzr", "dsb ish", options(nostack, preserves_flags));
    if state == ON_COUNT { REPEATS.fetch_add(1, Relaxed); }
}

/// Wait until the broadcast TLBIs before it are complete on every CPU.
#[inline(always)]
unsafe fn sync() {
    asm!("dsb ish", options(nostack, preserves_flags));
    let s = STATE.load(Relaxed);
    if s != OFF { repeat(s); }
}

/// [`sync`] for invalidations of a guest's regime, at EL2.
#[inline(always)]
unsafe fn sync_el2() {
    asm!("dsb ish", options(nostack, preserves_flags));
    let s = STATE.load(Relaxed);
    if s != OFF { repeat_el2(s); }
}

/// The operand of a by-address TLBI.
#[inline(always)]
fn page_arg(addr: u64) -> u64 { (addr >> 12) & 0x0000_0FFF_FFFF_FFFF }

/// Invalidate everything of the kernel's own regime (user and kernel) on every CPU.
///
/// # Safety
/// The page-table change is written; nothing relies on the old entries.
#[inline]
pub unsafe fn all() {
    asm!("dsb ishst", "tlbi vmalle1is", options(nostack, preserves_flags));
    sync();
    asm!("isb", options(nostack, preserves_flags));
}

/// Invalidate `pages` pages from `va`, whatever their ASID, on every CPU.
///
/// # Safety
/// As [`all`].
#[inline]
pub unsafe fn range(va: usize, pages: usize) {
    asm!("dsb ishst", options(nostack, preserves_flags));
    for i in 0..pages {
        asm!("tlbi vaae1is, {a}", a = in(reg) page_arg((va + i * 4096) as u64), options(nostack, preserves_flags));
    }
    sync();
    asm!("isb", options(nostack, preserves_flags));
}

/// Break-before-make: clear `slot`, invalidate everything, write `d`. No memory is accessed between the two writes, since
/// the entry may map this very state.
///
/// # Safety
/// `slot` is a live descriptor, and it maps neither the running code, the stack nor `slot` itself.
#[inline(always)]
pub unsafe fn break_before_make(slot: *mut u64, d: u64) {
    let again = active() as u64;
    asm!(
        "mrs {f}, daif",
        "msr daifset, #0xf",
        "str xzr, [{s}]",
        "dsb ishst",
        "tlbi vmalle1is",
        "dsb ish",
        "cbz {r}, 2f",
        "tlbi vale1is, xzr",
        "dsb ish",
        "2:",
        "isb",
        "str {d}, [{s}]",
        "dsb ishst",
        "isb",
        "msr daif, {f}",
        s = in(reg) slot, d = in(reg) d, r = in(reg) again, f = out(reg) _, options(nostack));
}

/// Invalidate all stage-1 and stage-2 entries of the current VMID on every CPU.
///
/// # Safety
/// EL2 with E2H set, in the guest's regime (`kvm::tlb::in_guest_regime`).
#[inline]
pub unsafe fn guest_all() {
    asm!("tlbi vmalls12e1is", options(nostack, preserves_flags));
    sync_el2();
}

/// Invalidate the stage-2 entries of `pages` pages from `ipa` of the current VMID on every CPU, then its combined ones.
///
/// # Safety
/// As [`guest_all`].
#[inline]
pub unsafe fn guest_range(ipa: u64, pages: u64) {
    for i in 0..pages {
        asm!("tlbi ipas2e1is, {a}", a = in(reg) page_arg(ipa + i * 4096), options(nostack, preserves_flags));
    }
    asm!("dsb ish", "tlbi vmalle1is", options(nostack, preserves_flags));
    sync_el2();
}

/// Invalidate every VMID's stage-1 and stage-2 entries on every CPU.
///
/// # Safety
/// EL2 with E2H set.
#[inline]
pub unsafe fn all_vmids() {
    asm!("dsb ishst", "tlbi alle1is", options(nostack, preserves_flags));
    sync_el2();
    asm!("isb", options(nostack, preserves_flags));
}
