//! Opt-in kernel profile counters (lane lockprof): page faults by kind and
//! syscall on-CPU time as a log2 histogram per syscall number.
//!
//! WHY. selfbuild32 measured `cargo build -j32` in a 32-vCPU guest at 12x the
//! Linux host's wall time with 24 min of sys time. `/proc/lockstat` names a
//! handful of locks and `/proc/sysstat` has per-process syscall totals, but
//! nothing said how much of that time is page faults (and of which kind) or
//! what the distribution of one syscall's cost looks like.
//!
//! KNOB. Off by default; `sched.prof=1` on the kernel command line turns it on
//! (`set_enabled`). Off, every hook is one relaxed load of [`ON`] and a not
//! taken branch. On, a hook is one or two relaxed adds to the calling CPU's own
//! row (no shared cache line), and the clock reads the fault path pays for.
//!
//! OUTPUT. `/proc/lockstat` appends `prof_fault`, `prof_sys` and `prof_sys_nr`
//! lines (see [`fmt`]); diff two reads around a workload. The lock counters,
//! the TLB shootdown counters and the scheduler's steal counters it prints next
//! to them are always on.

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

pub static ON: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub fn on() -> bool { ON.load(Relaxed) }

pub fn set_enabled(v: bool) { ON.store(v, Relaxed); mm::lockprof::ON.store(v, Relaxed); }

/// Page-fault kinds, by what the fault path did.
pub const F_ANON: usize = 0;   // resolved under `busy`: zero-fill, CoW, stack growth
pub const F_FILE: usize = 1;   // file-backed: page read outside the lock
pub const F_VMO: usize = 2;    // shared-memory object window
pub const F_USER: usize = 3;   // taken from user mode (not inside a syscall), any kind
pub const F_KERN: usize = 4;   // taken inside a syscall (prefault / uaccess), any kind
pub const F_FAIL: usize = 5;   // refused (SIGSEGV / SIGBUS / EFAULT)
pub const NF: usize = 6;
pub static FNAMES: [&str; NF] = ["anon", "file", "vmo", "user", "kernel", "fail"];

const MC: usize = super::MAX_CPUS;
static FN: [[AtomicU64; NF]; MC] = [const { [const { AtomicU64::new(0) }; NF] }; MC];
static FNS: [[AtomicU64; NF]; MC] = [const { [const { AtomicU64::new(0) }; NF] }; MC];

#[inline]
pub fn fault(kind: usize, ns: u64) {
    let c = unsafe { super::cpu_id() }.min(MC - 1);
    FN[c][kind].fetch_add(1, Relaxed);
    FNS[c][kind].fetch_add(ns, Relaxed);
}

/// Syscall numbers covered by the histogram (higher ones count as one row).
pub const NSYS: usize = 512;
/// Buckets: b0 <= 1 us, bk <= 2^(k+9) ns, the last open-ended (>= 8 ms).
pub const NB: usize = 15;
static SH: [[[AtomicU64; NB]; NSYS + 1]; MC] =
    [const { [const { [const { AtomicU64::new(0) }; NB] }; NSYS + 1] }; MC];
static SNS: [[AtomicU64; NSYS + 1]; MC] = [const { [const { AtomicU64::new(0) }; NSYS + 1] }; MC];

#[inline]
fn bucket(ns: u64) -> usize {
    let b = (64 - ns.max(1).leading_zeros()) as usize; // ceil-ish log2
    b.saturating_sub(10).min(NB - 1)
}

/// A syscall `nr` finished having used `ns` of on-CPU time (blocked time excluded).
#[inline]
pub fn sys(nr: u32, ns: u64) {
    let c = unsafe { super::cpu_id() }.min(MC - 1);
    let n = (nr as usize).min(NSYS);
    SH[c][n][bucket(ns)].fetch_add(1, Relaxed);
    SNS[c][n].fetch_add(ns, Relaxed);
}

/// Append the profile lines to `s` (empty when never enabled).
pub fn fmt(s: &mut alloc::string::String) {
    let _ = writeln!(s, "prof {}", if on() { "on" } else { "off" });
    for i in 0..mm::lockprof::N {
        let (c, ns) = (mm::lockprof::CONT[i].load(Relaxed), mm::lockprof::CONT_NS[i].load(Relaxed));
        let _ = writeln!(s, "prof_mmlock {} contended {} spin_us {}", mm::lockprof::NAMES[i], c, ns / 1000);
    }
    let _ = writeln!(s, "# prof_fault kind count total_us");
    for k in 0..NF {
        let (mut n, mut ns) = (0u64, 0u64);
        for c in 0..MC { n += FN[c][k].load(Relaxed); ns += FNS[c][k].load(Relaxed); }
        if n != 0 { let _ = writeln!(s, "prof_fault {} {} {}", FNAMES[k], n, ns / 1000); }
    }
    let _ = writeln!(s, "# prof_sys nr calls total_us hist(<=1us,2,4,...,>=8ms)");
    let mut rows: alloc::vec::Vec<(u64, usize, u64, [u64; NB])> = alloc::vec::Vec::new();
    for nr in 0..=NSYS {
        let mut h = [0u64; NB];
        let mut ns = 0u64;
        for c in 0..MC {
            ns += SNS[c][nr].load(Relaxed);
            for b in 0..NB { h[b] += SH[c][nr][b].load(Relaxed); }
        }
        let n: u64 = h.iter().sum();
        if n != 0 { rows.push((ns, nr, n, h)); }
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    for (ns, nr, n, h) in rows.into_iter().take(24) {
        let _ = write!(s, "prof_sys {} {} {}", nr, n, ns / 1000);
        for b in 0..NB { let _ = write!(s, " {}", h[b]); }
        let _ = writeln!(s);
    }
}
