//! Which user page tables this CPU walks (`TTBR0_EL1`).
//!
//! `a64.zeroroot=0` (the default): a CPU keeps the root of the last user task until the next user dispatch, which writes
//! the new one and flushes the whole local TLB; `ret_to_user` writes the root again if the frame names another.
//!
//! `a64.zeroroot=1`: a CPU that leaves a user task walks [`ZERO_ROOT`], a page that is zero for ever, before anybody can
//! free the task's tables (dispatch loop, exec, exit). So the hardware never walks a freed table, not even speculatively:
//! such a walk could leave any entry behind. `TTBR0_EL1` is written only here, and `ret_to_user` leaves it alone.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// `TTBR0_EL1` without the ASID and CnP.
const ROOT: u64 = 0x0000_FFFF_FFFF_F000;

#[repr(C, align(4096))]
struct Page([u64; 512]);
/// Nothing is ever mapped here.
static ZERO_ROOT: Page = Page([0; 512]);
/// Physical address of [`ZERO_ROOT`]; 0 = `a64.zeroroot=0`.
static ZERO_PA: AtomicU64 = AtomicU64::new(0);
/// Test boots: a way out of a task that kept its root is a panic at the next load.
static CHECK: AtomicBool = AtomicBool::new(false);

fn live() -> u64 {
    let r: u64;
    unsafe { asm!("mrs {}, ttbr0_el1", out(reg) r, options(nomem, nostack, preserves_flags)); }
    r
}

/// The zero root is in use.
#[inline(always)]
pub fn on() -> bool { ZERO_PA.load(Relaxed) != 0 }

/// This CPU walks the zero root.
pub fn detached() -> bool { on() && live() & ROOT == ZERO_PA.load(Relaxed) }

/// Boot CPU, before the others start and before the first user root: read the option and leave the loader's root.
pub fn init(cmdline: Option<&str>) {
    let has = |o: &str| cmdline.map_or(false, |c| c.split_ascii_whitespace().any(|t| t == o));
    if has("a64.zeroroot=1") {
        if let Some(pa) = unsafe { crate::smp::kvirt_to_phys(core::ptr::addr_of!(ZERO_ROOT) as usize) } {
            ZERO_PA.store(pa as u64, Relaxed);
            crate::exception::ret_opt(crate::exception::RET_KEEP);
            // Test boots check every load and every return to user space.
            if has("ksync.atomic_sleep=strict") {
                CHECK.store(true, Relaxed);
                crate::exception::ret_opt(crate::exception::RET_CHECK);
            }
            unsafe { init_cpu(); }
        }
    }
    crate::uart::serial_print_str(if on() { "[MMU] user root: zero root between tasks, full local flush at dispatch (a64.zeroroot=1)\n" }
        else { "[MMU] user root: kept until the next task, full local flush at dispatch (a64.zeroroot=0)\n" });
}

/// Every CPU, before it takes an interrupt or runs a task: leave the root it started with, and what that one put in the TLB.
///
/// # Safety
/// Nothing on this CPU uses the lower half of the address space.
pub unsafe fn init_cpu() {
    if !on() { return; }
    leave();
    asm!("dsb nshst", "tlbi vmalle1", "dsb nsh", "isb", options(nostack, preserves_flags));
}

/// Walk no user table from here on. Before the tables of the task that ran can be freed: under the hold or claim that keeps
/// them. Does nothing with `a64.zeroroot=0`.
///
/// # Safety
/// The caller needs no user mapping afterwards.
#[inline(always)]
pub unsafe fn leave() {
    let z = ZERO_PA.load(Relaxed);
    if z != 0 { asm!("msr ttbr0_el1, {}", "isb", in(reg) z, options(nostack, preserves_flags)); }
}

/// Make `root` (0: none) the user page tables of this CPU, with nothing of an earlier space in its TLB.
///
/// # Safety
/// `root` is a complete top-level table that stays allocated until this CPU has left it.
#[inline]
pub unsafe fn load(root: usize) {
    let zero = ZERO_PA.load(Relaxed);
    if zero == 0 {
        asm!("msr ttbr0_el1, {r}", "isb", "tlbi vmalle1", "dsb nsh", "isb", r = in(reg) root as u64, options(nostack));
        return;
    }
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
    if root != 0 {
        // `dsb ish`, not `nsh`: membarrier(2) counts on a full barrier in every switch.
        asm!("msr ttbr0_el1, {r}", "isb", "tlbi vmalle1", "dsb ish", "isb", r = in(reg) root as u64, options(nostack));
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
