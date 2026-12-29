//! Which user page tables this CPU walks (`TTBR0_EL1`).
//!
//! A CPU that leaves a user task walks [`ZERO_ROOT`], a page that is zero for ever, before anybody can free the task's tables
//! (dispatch loop, exec, exit). So the hardware never walks a freed table, not even speculatively: such a walk could leave any
//! entry behind. While tasks run, `TTBR0_EL1` is loaded here, with interrupts masked. The boot code, the start of a CPU and
//! kexec write roots of their own.
//!
//! What the TLB still holds of the tables after that, table entries included, goes with the broadcast flush at the start of a
//! teardown (`AddressSpace::release_contents`), when no CPU is on them any more and none can cache them again.
//!
//! `a64.zeroroot=0`: `ret_to_user` still compares the root of a frame that goes to EL0 with the one in use,
//! and writes and flushes if they differ. A return to EL1 never writes it: the frame may name tables that are gone.
//!
//! `a64.zeroroot=1`: no return writes `TTBR0_EL1`. Which of the two holds without the option: [`DEFAULT`].
//!
//! `a64.asid=1` (includes the above): user leaves are not global (nG) and user spaces run under [`SHARED_ASID`], the zero
//! root under ASID 0. A dispatch flushes that one ASID and the kernel's entries stay. The zero root is what makes this safe: an
//! entry walked from a freed table may lack nG, and a flush by ASID would leave it.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// `TTBR0_EL1` without the ASID and CnP.
const ROOT: u64 = 0x0000_FFFF_FFFF_F000;

#[repr(C, align(4096))]
struct Page([u64; 512]);
/// Nothing is ever mapped here.
static ZERO_ROOT: Page = Page([0; 512]);
/// Physical address of [`ZERO_ROOT`]; 0 only before [`init`].
static ZERO_PA: AtomicU64 = AtomicU64::new(0);
/// `a64.zeroroot` when the command line does not say.
const DEFAULT: bool = false;
/// `a64.zeroroot=1`, or `a64.asid=1`, which includes it.
static ALONE: AtomicBool = AtomicBool::new(false);
/// The ASID of all user spaces, so far. ASID 0 is the zero root's.
const SHARED_ASID: u64 = 1;
/// `a64.asid=1`: user leaves carry nG. Fixed before the first user space is made, and never taken back: a space with both
/// kinds of leaves would be flushed by halves.
static NG: AtomicBool = AtomicBool::new(false);
/// Dispatch flushes by ASID. Off as well if a CPU that started later cannot do it; then all flush everything, nG or not.
static BY_ASID: AtomicBool = AtomicBool::new(false);
/// `a64.asid=1` was asked for and a CPU cannot do it.
static REFUSED: AtomicBool = AtomicBool::new(false);
/// Test boots: a way out of a task that kept its root is a panic at the next load.
static CHECK: AtomicBool = AtomicBool::new(false);

fn live() -> u64 {
    let r: u64;
    unsafe { asm!("mrs {}, ttbr0_el1", out(reg) r, options(nomem, nostack, preserves_flags)); }
    r
}

/// Only this file writes the root while tasks run, `ret_to_user` does not (`a64.zeroroot=1`).
pub fn alone() -> bool { ALONE.load(Relaxed) }

/// User leaves are made with nG (`a64.asid=1` on a core that can).
#[inline(always)]
pub fn ng() -> bool { NG.load(Relaxed) }

/// Does a leaf at `va` get nG? Bit 55 selects the table: never one of the kernel's, below `TTBR1_EL1`.
#[inline(always)]
pub fn leaf_ng(va: usize) -> bool { ng() && va & (1 << 55) == 0 }

/// Dispatch flushes one ASID, not the whole TLB.
#[inline(always)]
pub fn by_asid() -> bool { BY_ASID.load(Relaxed) }

/// [`mode`]: zero root between tasks, and `ret_to_user` may load the root of a frame that goes to EL0.
pub const RETURNS: u8 = 0;
/// [`mode`]: zero root, no return writes the root, full local flush at dispatch.
pub const ZERO: u8 = 1;
/// [`mode`]: as [`ZERO`], but flush by ASID at dispatch.
pub const ASID: u8 = 2;
/// [`mode`]: as [`ZERO`], because a CPU refused `a64.asid=1`.
pub const ASID_REFUSED: u8 = 3;

/// What this kernel does, whatever the command line asked for. `user_root` in `/proc/leandros_asfree`.
pub fn mode() -> u8 {
    if !alone() { RETURNS } else if by_asid() { ASID } else if REFUSED.load(Relaxed) { ASID_REFUSED } else { ZERO }
}

#[no_mangle]
extern "C" fn arch_user_root_mode() -> u8 { mode() }

/// An ASID where `TTBR0_EL1` and the operand of `tlbi aside1` have it.
const fn field(asid: u64) -> u64 { asid << 48 }

/// Why this CPU cannot use ASIDs for user spaces, if it cannot.
fn no_asid() -> Option<&'static str> {
    let ctr: u64;
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)); }
    boot::tlbi_errata::no_asid(crate::tlbi::midr(), ctr)
}

/// This CPU walks the zero root.
pub fn detached() -> bool { live() & ROOT == ZERO_PA.load(Relaxed) }

/// Boot CPU, before the others start and before the first user root: read the options and leave the loader's root.
pub fn init(cmdline: Option<&str>) {
    let has = |o: &str| cmdline.map_or(false, |c| c.split_ascii_whitespace().any(|t| t == o));
    let p = crate::uart::serial_print_str;
    for t in cmdline.unwrap_or("").split_ascii_whitespace() {
        let v = t.strip_prefix("a64.asid=").or_else(|| t.strip_prefix("a64.zeroroot="));
        if v.map_or(false, |v| v != "0" && v != "1") { p("[MMU] unknown value ignored (0 or 1): "); p(t); p("\n"); }
    }
    let asid = has("a64.asid=1");
    let Some(pa) = (unsafe { crate::smp::kvirt_to_phys(core::ptr::addr_of!(ZERO_ROOT) as usize) }) else {
        panic!("the zero root has no physical address");
    };
    ZERO_PA.store(pa as u64, Relaxed);
    // Test boots check every load, and every return to user space that writes no root.
    let strict = has("ksync.atomic_sleep=strict");
    if strict {
        CHECK.store(true, Relaxed);
        crate::exception::check_user_root();
    }
    if asid || has("a64.zeroroot=1") || DEFAULT && !has("a64.zeroroot=0") {
        ALONE.store(true, Relaxed);
        crate::exception::ret_opt(crate::exception::RET_KEEP | if strict { crate::exception::RET_CHECK } else { 0 });
    }
    if asid {
        match no_asid() {
            None => {
                // The ASID comes from TTBR0 (A1 = 0) and has 8 bits (AS = 0). The other CPUs start with a copy of this
                // register; `init_cpu` flushes what was cached under the old value.
                unsafe { asm!("mrs {t}, tcr_el1", "bic {t}, {t}, #(1 << 22)", "bic {t}, {t}, #(1 << 36)", "msr tcr_el1, {t}", "isb",
                              t = out(reg) _, options(nostack, preserves_flags)); }
                NG.store(true, Relaxed);
                BY_ASID.store(true, Relaxed);
            }
            Some(why) => { REFUSED.store(true, Relaxed); p("[MMU] a64.asid=1 refused on this core: "); p(why); p("\n"); }
        }
    }
    unsafe { init_cpu(); }
    p(if by_asid() { "[MMU] user root: zero root between tasks, flush by ASID at dispatch (a64.asid=1)\n" }
        else if alone() { "[MMU] user root: zero root between tasks, full local flush at dispatch (a64.zeroroot=1)\n" }
        else { "[MMU] user root: zero root between tasks, full local flush at dispatch, checked at each return (a64.zeroroot=0)\n" });
}

/// Every CPU, before it takes an interrupt or runs a task: leave the root it started with, and what that one put in the TLB.
///
/// # Safety
/// Nothing on this CPU uses the lower half of the address space.
pub unsafe fn init_cpu() {
    if by_asid() {
        if let Some(why) = no_asid() {
            REFUSED.store(true, Relaxed);
            BY_ASID.store(false, Relaxed);
            let p = crate::uart::serial_print_str;
            p("[MMU] a64.asid=1: a CPU cannot do it ("); p(why); p("), full local flush at dispatch on all\n");
        }
    }
    leave();
    asm!("dsb nshst", "tlbi vmalle1", "dsb nsh", "isb", options(nostack, preserves_flags));
}

/// Walk no user table from here on. Before the tables of the task that ran can be freed: under the hold or claim that keeps
/// them. No flush: see the top of this file.
///
/// # Safety
/// The caller needs no user mapping afterwards.
#[inline(always)]
pub unsafe fn leave() {
    let z = ZERO_PA.load(Relaxed);
    if z != 0 { asm!("msr ttbr0_el1, {}", "isb", in(reg) z, options(nostack, preserves_flags)); }
}

/// From the zero root to `root`, under `asid`, which another space may have used on this CPU.
///
/// The flush comes first. Nothing uses the ASID while the zero root is loaded, so it is empty when the new root arrives. The other
/// way round, a walk from the new root could still go through a cached table entry of the old one, and a leaf found
/// that way may be global: no flush by ASID removes it.
#[inline(always)]
unsafe fn enter(root: usize, asid: u64) {
    let a = field(asid);
    // `tlbi aside1` acts on this CPU only, and also on the table entries cached for the ASID (Arm ARM, TLBI ASIDE1), so `dsb nsh`
    // completes it. membarrier(2) needs no barrier here: it interrupts every online CPU, whatever that one runs.
    asm!("tlbi aside1, {a}", "dsb nsh", "isb", "msr ttbr0_el1, {r}", "isb",
         a = in(reg) a, r = in(reg) root as u64 | a, options(nostack, preserves_flags));
}

/// Make `root` (0: none) the user page tables of this CPU, with nothing of an earlier space in its TLB.
///
/// # Safety
/// `root` is a complete top-level table that stays allocated until this CPU has left it.
#[inline]
pub unsafe fn load(root: usize) {
    let zero = ZERO_PA.load(Relaxed);
    // Exec and exit come here with interrupts on: a switch in the middle would load a root of its own.
    let daif: u64;
    asm!("mrs {}, daif", "msr daifset, #0xf", out(reg) daif, options(nostack, preserves_flags));
    let was = live() & ROOT;
    if was != zero {
        // The same root: exec was preempted before it came here, and dispatch has loaded the new one.
        if root != 0 && was != root as u64 && CHECK.load(Relaxed) {
            panic!("user root {:#x} loaded over {:#x}, which nobody left", root, was);
        }
        leave();
    }
    if root != 0 && by_asid() {
        enter(root, SHARED_ASID);
    } else if root != 0 {
        asm!("msr ttbr0_el1, {r}", "isb", "tlbi vmalle1", "dsb nsh", "isb", r = in(reg) root as u64, options(nostack));
    }
    asm!("msr daif, {}", in(reg) daif, options(nostack));
}

/// `ret_to_user` in a test boot: a return to EL0 (`spsr`) goes to the tables the frame came from (`pt`).
#[no_mangle]
extern "C" fn a64_check_return(spsr: u64, pt: u64) {
    let now = live();
    if spsr & 0xF == 0 && ((now ^ pt) & ROOT != 0 || now & ROOT == ZERO_PA.load(Relaxed)) {
        panic!("return to user space on root {:#x}, the frame has {:#x}", now, pt);
    }
}
