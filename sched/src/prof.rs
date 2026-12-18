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


// ── Stamp profile of the switch path (lane ctxsw) ───────────────────────────
//
// `stamp(label)` charges the cycles since this CPU's previous stamp to the
// pair (previous label, label). Labels sit along the block/wake/switch path;
// the table shows where one context switch spends its time. Needs
// `sched.prof=1`; off it is one relaxed load.
pub const NSL: usize = 60;
pub static SL_NAMES: [&str; NSL] = [
    "sys_enter", "bu_prep", "bu_prepd", "bu_commit", "yield_out", "sched_in", "sched_kpt",
    "sb_locked", "sb_done", "pick_locked", "picked", "pre_switch", "yield_in", "wake_in",
    "wake_locked", "wake_done", "wake_kicked", "sys_exit", "scan_done", "flush_done", "note_done", "ex_in", "op_in", "op_out",
    "pw_in", "pw_locked", "pw_placed", "pw_inserted", "pw_dropped", "sk_in", "sk_done", "sk_bump",
    "nb_in", "nb_first", "nb_info", "ex_hdr", "ex_load", "ex_args", "ex_stack", "ex_sweep",
    "ex_commit", "ex_deth", "ex_fd", "ex_vfsc", "ex_epc", "fk_in", "fk_as", "fk_tabs",
    "fk_task", "fk_enq", "fk_ret", "dt_claim", "dt_kill", "ra_rq", "ra_close", "ex_ids",
    "ex_rob", "ex_pre_as", "ex_as_new", "ex_lazy",
];
static SL_LAST: [AtomicU64; MC] = [const { AtomicU64::new(0) }; MC];
static SL_LBL: [AtomicU64; MC] = [const { AtomicU64::new(0) }; MC];
static SL_N: [[AtomicU64; NSL * NSL]; MC] = [const { [const { AtomicU64::new(0) }; NSL * NSL] }; MC];
static SL_C: [[AtomicU64; NSL * NSL]; MC] = [const { [const { AtomicU64::new(0) }; NSL * NSL] }; MC];

#[inline(always)]
pub fn cyc() -> u64 {
    #[cfg(target_arch = "x86_64")]
    unsafe { core::arch::x86_64::_rdtsc() }
    #[cfg(target_arch = "aarch64")]
    { let v: u64; unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) v); } v }
}

#[inline(always)]
pub fn stamp(l: usize) {
    if !on() { return; }
    let c = unsafe { super::cpu_id() }.min(MC - 1);
    let now = cyc();
    let pl = SL_LBL[c].load(Relaxed) as usize;
    let pt = SL_LAST[c].load(Relaxed);
    if pt != 0 && now.wrapping_sub(pt) < 200_000 {
        let i = pl * NSL + l;
        SL_N[c][i].fetch_add(1, Relaxed);
        SL_C[c][i].fetch_add(now - pt, Relaxed);
    }
    SL_LBL[c].store(l as u64, Relaxed);
    SL_LAST[c].store(now, Relaxed);
}

pub static CTR: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
#[inline(always)]
pub fn ctr(i: usize) { if on() { CTR[i].fetch_add(1, Relaxed); } }

/// Network lo-path counters (lane lop4prof), global, `sched.prof=1` only.
pub const NN: usize = 16;
pub static NET_NAMES: [&str; NN] = [
    "stk_lo_acq", "stk_lo_cont", "stk_lo_spin_cyc", "stk_lo_hold_cyc", "tx_copy_cyc", "tx_copy_bytes",
    "rx_copy_cyc", "rx_copy_bytes", "lo_poll_cyc", "lo_poll_n", "lo_frames", "lo_frame_bytes",
    "wake_keys", "wake_tagged", "emit_copy_cyc", "ingress_copy_cyc",
];
pub static NET: [AtomicU64; NN] = [const { AtomicU64::new(0) }; NN];
#[inline(always)]
pub fn nadd(i: usize, v: u64) { if on() { NET[i].fetch_add(v, Relaxed); } }

pub fn fmt_stamps(s: &mut alloc::string::String) {
    for i in 0..16 { let v = CTR[i].load(Relaxed); if v != 0 { let _ = writeln!(s, "prof_ctr {} {}", i, v); } }
    if on() {
        for i in 0..NN { let _ = writeln!(s, "prof_net {} {}", NET_NAMES[i], NET[i].load(Relaxed)); }
        let _ = writeln!(s, "prof_net tsc {}", cyc());
    }
    let _ = writeln!(s, "# prof_stamp cpu from to count cycles");
    for c in 0..MC { for i in 0..NSL * NSL {
        let n = SL_N[c][i].load(Relaxed);
        if n != 0 {
            let _ = writeln!(s, "prof_stamp {} {} {} {} {}", c, SL_NAMES[i / NSL], SL_NAMES[i % NSL], n, SL_C[c][i].load(Relaxed));
        }
    } }
}

/// mmapmt lane: address-space lock census. rows: 0 acquires, 1 contended, 2 spin ns, 3 hold ns,
/// 4 fault hold ns, 5 unmap hold ns, 6 munmap calls, 7 strip/pre-unmap hold ns, 8 mmap hold ns, 9 mmap calls
pub static ASC: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
pub static AS_T0: [AtomicU64; MC] = [const { AtomicU64::new(0) }; MC];
#[inline] pub fn asc(i: usize, v: u64) { ASC[i].fetch_add(v, Relaxed); }

/// Append the profile lines to `s` (empty when never enabled).
pub fn fmt(s: &mut alloc::string::String) {
    if mm::pageref::REFAUDIT.load(Relaxed) { refaudit(s); }
    let _ = writeln!(s, "prof_fagrow {}", mm::vmm::FA_GROWN.load(Relaxed));
    for i in 0..16 { let v = ASC[i].load(Relaxed); if v != 0 { let _ = writeln!(s, "prof_asc {} {}", i, v); } }
    for i in 0..16 { let v = mm::lockprof::SEG[i].load(Relaxed); if v != 0 { let _ = writeln!(s, "prof_seg {} {}", i, v); } }
    let _ = writeln!(s, "prof {}", if on() { "on" } else { "off" });
    fmt_stamps(s);
    for i in 0..mm::lockprof::N {
        let (c, ns) = (mm::lockprof::CONT[i].load(Relaxed), mm::lockprof::CONT_NS[i].load(Relaxed));
        let _ = writeln!(s, "prof_mmlock {} contended {} spin_us {}", mm::lockprof::NAMES[i], c, ns / 1000);
    }
    let _ = writeln!(s, "# prof_stage name calls total_ns pages (cached file fault / unmap / read path)");
    for i in 0..mm::lockprof::NS {
        let n = mm::lockprof::SN[i].load(Relaxed);
        if n != 0 {
            let _ = writeln!(s, "prof_stage {} {} {} {}", mm::lockprof::SNAMES[i], n,
                mm::lockprof::SNS[i].load(Relaxed), mm::lockprof::SPAGES[i].load(Relaxed));
        }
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

/// `mm.refaudit=1`: recount the references the lazily mapped user pages hold (every address space)
/// and compare with `pageref`. `under` = frames whose count is below their PTE count (a use-after-free
/// hazard, a bug); `over` = count above PTE count + 1 cache/owner reference + pins (leak or a kernel
/// holder: informational). A mismatch must persist over two passes (transient installs race the walk).
pub fn refaudit(s: &mut alloc::string::String) {
    use alloc::collections::BTreeMap;
    // frame -> (ptes, owned_by_object)
    let pass = || -> BTreeMap<usize, (u32, u32, u32)> {
        let mut cnt: BTreeMap<usize, (u32, bool)> = BTreeMap::new();
        let mut pids: alloc::vec::Vec<crate::Pid> = alloc::vec![0; crate::runqueue::MAX_TASKS];
        let n = crate::process_pids_from(1, &mut pids);
        for &pid in &pids[..n] {
            crate::with_address_space(pid, |a| a.audit_frames(&mut |p, o| { let e = cnt.entry(p).or_insert((0, false)); e.0 += 1; e.1 |= o; }));
        }
        // value: (kind 1 under, 2 owner_missing, 3 over; ptes; count)
        let mut bad = BTreeMap::new();
        for (&p, &(c, owned)) in cnt.iter() {
            let g = mm::pageref::get(p);
            let pins = mm::pageref::array_pins(p);
            if g < c { bad.insert(p, (1, c, g)); }
            else if owned && g < c + 1 { bad.insert(p, (2, c, g)); }
            else if g > c + 1 + pins { bad.insert(p, (3, c, g)); }
        }
        bad
    };
    let (a, b) = (pass(), pass());
    let (mut under, mut missing, mut over, mut unstable, mut total) = (0usize, 0usize, 0usize, 0usize, 0usize);
    for (p, v) in b.iter() {
        total += 1;
        if a.get(p) != Some(v) { unstable += 1; continue; }
        match v.0 {
            1 => { under += 1; let _ = writeln!(s, "refaudit_under {:#x} ptes {} count {}", p, v.1, v.2); }
            2 => { missing += 1; let _ = writeln!(s, "refaudit_owner_missing {:#x} ptes {} count {}", p, v.1, v.2); }
            _ => over += 1,
        }
    }
    let _ = writeln!(s, "refaudit array {} under {} owner_missing {} over {} unstable {} flagged {}", mm::pageref::array_on() as u8, under, missing, over, unstable, total);
}
